#!/usr/bin/env bash
# Compares no mesh, mimic, Istio (sidecars, ambient without and with a waypoint) and Linkerd on Online Boutique (#844).
# Design, limits and how to read the numbers: docs/bench/mesh-comparison.md. Run by hand on a quiet machine, not in CI.
#
#   scripts/bench-mesh.sh plan                          the order of the runs, the limits, the duration; starts nothing
#   scripts/bench-mesh.sh limits <name>                 phase 1: climb with each configuration until a limit
#   scripts/bench-mesh.sh campaign <name>               phase 2: the tiers that all sustain, several times, order mixed
#   scripts/bench-mesh.sh run <name> <config> <users>   one configuration and one tier, once
#   scripts/bench-mesh.sh smoke <name> <config>         10 users for 1 minute on a busy machine: only proves the harness
#   scripts/bench-mesh.sh tables <name>[/limits]        the tables of the results, in Markdown
#   scripts/bench-mesh.sh view <name>[/limits]          the recorded metrics in Grafana, until Ctrl-C
#
# `limits` and `campaign` save each run at once: after an interruption the same command measures the rest.
#
# Environment (defaults in brackets):
#   CONFIGS="none mimic-none mimic-discovery istio-sidecar istio-ambient istio-ambient-waypoint linkerd"
#   TIERS=                 users, climbed one by one; limits: 10, then 50 to 1000 in steps of 50; campaign: three tiers
#                          from the results of `limits` (report.py tiers)
#   BLOCKS=4               campaign: visits of each configuration, each with a new cluster
#   MEASURE=               seconds measured in each run, 60 to 600, after a warm-up of 45 s; limits: 60, campaign: 180
#   HOURS=                 start no visit after this many hours
#   WAIT_MINUTES=0         wait this long for the machine to be quiet, instead of a refusal
#   IMAGE, INIT_IMAGE      the mimic images under test, both local; built from this checkout by default
#   BENCH_OUT_DIR=docs/bench/mesh-comparison   results: <name>/<block>-<config>-<users>.json
#
# It owns the kind cluster mimic-bench-mesh and the containers mimic-bench-mesh-*, and deletes them on exit. It changes
# nothing else on the machine. Exit: 0 done; 1 a step failed; 2 usage; 3 the machine is not ready; 4 not finished.
set -Eeuo pipefail
trap 'status=$?; echo "FAIL line $LINENO: \"$BASH_COMMAND\" exited with status $status" >&2' ERR
cd "$(dirname "$0")/.."

HERE=scripts/bench-mesh
readonly CLUSTER=mimic-bench-mesh
readonly NODE=$CLUSTER-control-plane K6=$CLUSTER-k6
PHASE=${PHASE:-campaign}
CONFIGS=${CONFIGS:-none mimic-none mimic-discovery istio-sidecar istio-ambient istio-ambient-waypoint linkerd}
TIERS=${TIERS:-}
BLOCKS=${BLOCKS:-4}
MEASURE=${MEASURE:-180}
HOURS=${HOURS:-}
WAIT_MINUTES=${WAIT_MINUTES:-0}
OUT=${BENCH_OUT_DIR:-docs/bench/mesh-comparison}
CACHE=${XDG_CACHE_HOME:-$HOME/.cache}/$CLUSTER
LOCK_DIR=${MIMIC_LOCK_DIR:-${XDG_RUNTIME_DIR:-/tmp}}
CLIMB="10 $(seq -s' ' 50 50 1000)"
WARM=45        # seconds: the users arrive over the first 35 s
COOL_C=65      # a run starts at this temperature or below, or after COOL_MAX seconds
COOL_MIN=20
COOL_MAX=180
[[ $PHASE != smoke ]] || COOL_MAX=0
NODE_GIB=10    # memory of the kind node and of all that runs in it
K6_GIB=2
DESKTOP_GIB=6  # stays free for the desktop
SETUP_MINUTES=8

log() { echo "$(date +%T) $*"; }
die() { echo "FAIL $2" >&2; exit "$1"; }
usage() { sed -n '5,11s/^# //p' "$0" >&2; exit 2; }

if [[ ${1:-} == run || ${1:-} == smoke ]]; then CONFIGS=${3:-}; fi
for config in $CONFIGS; do
  case $config in
    none | mimic-none | mimic-discovery | istio-sidecar | istio-ambient | istio-ambient-waypoint | linkerd) ;;
    *) die 2 "CONFIGS: $config is not a configuration" ;;
  esac
done
[[ $TIERS =~ ^([1-9][0-9]{0,3}(\ [1-9][0-9]{0,3})*)?$ ]] || die 2 "TIERS: '$TIERS' is not a list of 1 to 9999 users"
[[ $BLOCKS =~ ^[1-9]$ ]] || die 2 "BLOCKS: $BLOCKS is not 1 to 9"
if ! [[ $MEASURE =~ ^[1-9][0-9]{1,2}$ ]] || ((MEASURE < 60 || MEASURE > 600)); then die 2 "MEASURE: $MEASURE is not 60 to 600"; fi
[[ $HOURS =~ ^([1-9][0-9]?)?$ ]] || die 2 "HOURS: $HOURS is not 1 to 99"
[[ $WAIT_MINUTES =~ ^(0|[1-9][0-9]{0,2})$ ]] || die 2 "WAIT_MINUTES: $WAIT_MINUTES is not 0 to 999"

# cpu_sets: DESKTOP_CPUS (the first core), GENERATOR_CPUS (the last core) and CLUSTER_CPUS (the cores between).
cpu_sets() {
  local sets
  sets=$(lscpu -p=CPU,CORE | awk -F, '!/^#/ { if (!($2 in c)) order[n++] = $2; c[$2] = c[$2] "," $1 }
    END { if (n < 4) exit 1; for (i = 1; i < n - 1; i++) m = m c[order[i]]
          print substr(c[order[0]], 2), substr(c[order[n-1]], 2), substr(m, 2) }') || die 3 "the machine has less than 4 CPU cores"
  read -r DESKTOP_CPUS GENERATOR_CPUS CLUSTER_CPUS <<<"$sets"
}
count_cpus() { tr ',' '\n' <<<"$1" | wc -l; }

on_battery() {
  local supply mains=0
  for supply in /sys/class/power_supply/*; do
    [[ $(cat "$supply/type" 2>/dev/null) == Mains ]] || continue
    mains=1
    if [[ $(cat "$supply/online") == 1 ]]; then return 1; fi
  done
  ((mains))
}

# not_ready: why the machine is not ready for a measurement, one reason per line; nothing when it is. The smoke phase
# accepts other programs, and less memory: the watchdog keeps the share of the desktop.
not_ready() {
  local others heavy busy need=$(((NODE_GIB + K6_GIB + DESKTOP_GIB) * 1024))
  [[ $PHASE != smoke ]] || need=$(((6 + DESKTOP_GIB) * 1024))
  others=$(docker ps --filter label=io.x-k8s.kind.cluster --format '{{.Names}}' | grep -vx "$NODE" | paste -sd' ' || true)
  [[ -z $others ]] || echo "other kind clusters run: $others"
  if [[ $PHASE != smoke ]]; then
    heavy=$(pgrep -l '^(rustc|cargo|clang|cc1plus|ld\.lld|qemu-system|trivy|k6|fortio)' | cut -d' ' -f2 | sort | uniq -c | xargs || true)
    [[ -z $heavy ]] || echo "heavy programs run: $heavy"
    busy=$( (head -1 /proc/stat; sleep 3; head -1 /proc/stat) | awk '{ b = $2+$3+$4+$7+$8 } NR == 1 { a = b } END { printf "%d", (b - a) / 3 }')
    ((busy < 100)) || echo "the CPU is busy: $busy % of one thread, 100 at most"
  fi
  awk -v need=$need '/MemAvailable/ && $2 / 1024 < need { printf "%d MiB of memory are available, %d needed\n", $2 / 1024, need }' /proc/meminfo
  (($(df --output=avail -BG "$HOME" | tail -1 | tr -dc 0-9) >= 30)) || echo "less than 30 GiB of disk are free"
  if on_battery; then echo "the machine runs on battery"; fi
}

# wait_ready <minutes>: 0 when the machine is ready, 3 when it is still not after this time.
wait_ready() {
  local reasons deadline=$((SECONDS + $1 * 60))
  while reasons=$(not_ready); [[ -n $reasons ]]; do
    if ((SECONDS >= deadline)); then
      printf 'the machine is not ready:\n%s\n' "$reasons" >&2
      return 3
    fi
    sleep 17
  done
}

# lock: one benchmark at a time, together with scripts/bench.sh and scripts/e2e.sh (the same directories).
lock() {
  local name pid
  for name in mimic-e2e mimic-bench; do
    pid=$(cat "$LOCK_DIR/$name.lock/pid" 2>/dev/null || true)
    if [[ $pid =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null; then die 3 "$LOCK_DIR/$name.lock is held by pid $pid"; fi
  done
  rm -rf "$LOCK_DIR/mimic-bench.lock"
  mkdir "$LOCK_DIR/mimic-bench.lock"
  echo $$ >"$LOCK_DIR/mimic-bench.lock/pid"
  trap 'rm -rf "$LOCK_DIR/mimic-bench.lock"' EXIT
}

# ---- pins ---------------------------------------------------------------------------------------------

# pinned_file <name>: the path of a pinned download, fetched once and checked at each use.
pinned_file() {
  local path=$CACHE/files/$1 url sha
  if [[ $1 == gateway-api.yaml ]]; then # its pin is in scripts/e2e.sh
    url=https://github.com/kubernetes-sigs/gateway-api/releases/download/$(sed -n 's/^gw_version=//p' scripts/e2e.sh)/standard-install.yaml
    sha=$(sed -n 's/^gw_sha256=//p' scripts/e2e.sh)
  else
    read -r url sha < <(awk -v n="$1" '$1 == "file" && $2 == n { print $3, $4 }' $HERE/pins.txt)
  fi
  mkdir -p "$CACHE/files"
  if ! sha256sum --status -c <<<"$sha  $path" 2>/dev/null; then
    curl -fsSL --retry 3 --max-time 300 -o "$path" "$url"
    sha256sum --status -c <<<"$sha  $path" || die 1 "$1 is not the pinned $sha"
  fi
  echo "$path"
}

# images_of <config>: "<name:tag> <digest>" of each pinned image that the configuration runs.
images_of() {
  local groups group stage ref
  case $1 in
    none) groups="base app traefik" ;;
    mimic-*) groups="base app" ;;
    istio-sidecar) groups="base app istio" ;;
    istio-ambient*) groups="base app istio ambient" ;;
    linkerd) groups="base app linkerd traefik" ;;
  esac
  for group in $groups; do awk -v g="$group" '$1 == "image" && $2 == g { print $3, $4 }' $HERE/pins.txt; done
  for stage in prometheus grafana; do
    ref=$(scripts/pinned-image.sh "$stage")
    echo "${ref%@*} ${ref#*@}"
  done
  if [[ $1 == mimic-* ]]; then yq '.valkey.image | .repository + ":" + .tag + " " + .digest' deploy/helm/mimic/values.yaml; fi
}

# host_image <name:tag> <digest>: the pinned image in the Docker of the host, under its tag.
host_image() {
  docker image inspect "${1%:*}@$2" >/dev/null 2>&1 || docker pull -q "${1%:*}@$2" >/dev/null
  docker tag "${1%:*}@$2" "$1"
}

k6_image() { awk '$1 == "image" && $2 == "load" { print $3 "@" $4 }' $HERE/pins.txt; }

# mimic_images: IMAGE and INIT_IMAGE, built from this checkout when they are not given.
mimic_images() {
  local tree
  if [[ -z ${IMAGE:-} ]]; then
    [[ -z $(git status --porcelain crates Cargo.toml Cargo.lock Dockerfile) ]] || die 1 "the sources of the image have changes that are not committed"
    tree=$(git rev-parse HEAD:crates HEAD:Cargo.toml HEAD:Cargo.lock HEAD:Dockerfile | sha256sum | cut -c1-12)
    IMAGE=ghcr.io/thaliph/mimic:mesh-$tree INIT_IMAGE=ghcr.io/thaliph/mimic-init:mesh-$tree
    if ! docker image inspect "$IMAGE" "$INIT_IMAGE" >/dev/null 2>&1; then
      log "build $IMAGE"
      docker build -q -t "$IMAGE" . >/dev/null
      docker build -q -t "$INIT_IMAGE" --target init . >/dev/null
    fi
  fi
  [[ -n ${INIT_IMAGE:-} ]] || die 2 "INIT_IMAGE goes with IMAGE"
  export IMAGE INIT_IMAGE
}

# tags_of <config>: the images of the configuration by tag, those of mimic included.
tags_of() {
  images_of "$1" | cut -d' ' -f1
  if [[ $1 == mimic-* ]]; then printf '%s\n' "$IMAGE" "$INIT_IMAGE"; fi
}

# image_archive <config>: the path of an archive of these images, written once: `docker save` is slow, and a visit must
# not load the disk of the host more than it needs.
image_archive() {
  local -a tags
  local path
  mapfile -t tags < <(tags_of "$1")
  path=$CACHE/images/$(docker image inspect -f '{{.Id}} {{.RepoTags}}' "${tags[@]}" | sha256sum | cut -c1-16).tar
  if [[ ! -e $path ]]; then
    mkdir -p "$CACHE/images"
    docker save --platform linux/amd64 -o "$path.part" "${tags[@]}"
    mv "$path.part" "$path"
  fi
  echo "$path"
}

# ---- one visit: a new cluster, one configuration, its tiers ---------------------------------------------

WORK="" WATCHDOG=""

# delete_cluster: deletes the cluster and checks that it is gone. On a loaded machine Docker can give up on a node that
# takes more than 10 s to die, and leave it stopped: then once more.
delete_cluster() {
  local try
  for try in 1 2 3 4 5; do
    kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true
    if ! docker inspect "$NODE" >/dev/null 2>&1; then
      rm -f "$CACHE/node.id"
      return 0
    fi
    sleep $((try * 5))
  done
  echo "FAIL the container $NODE is still there: the next start deletes it" >&2
  return 1
}

# leftover: deletes the node of a visit that did not end well. Only a node that this harness created: its id is recorded.
leftover() {
  local id
  id=$(docker inspect -f '{{.Id}}' "$NODE" 2>/dev/null) || return 0
  [[ $id == "$(cat "$CACHE/node.id" 2>/dev/null)" ]] || die 3 "the container $NODE exists and this harness did not create it"
  log "delete the cluster that an earlier visit left"
  delete_cluster || die 1 "it cannot be deleted"
}

# cleanup: removes what this visit created and nothing else. The watchdog does the same if this process is killed.
cleanup() {
  local status=$?
  trap '' INT TERM HUP
  if [[ -n $WATCHDOG ]]; then kill "$WATCHDOG" 2>/dev/null || true; fi
  docker rm -f "$K6" >/dev/null 2>&1 || true
  if [[ -n $WORK ]]; then
    delete_cluster || true
    rm -rf "$WORK"
  fi
  exit "$status"
}

guarded() { [[ ! -e $WORK/stop.json ]] && kill -0 "$WATCHDOG" 2>/dev/null; }

hot() { [[ $(tail -n 1 "$WORK/host.jsonl" | jq ".temp_c > $COOL_C") == true ]]; }

create_cluster() {
  local kind_pid i image digest
  kind create cluster --name "$CLUSTER" --image "$(scripts/pinned-image.sh kind-node)" --wait 180s >"$WORK/kind.log" 2>&1 &
  kind_pid=$!
  # The limits apply as soon as the container exists. --memory-swap equal to --memory: no swap.
  for ((i = 0; i < 300; i++)); do
    if docker update --cpuset-cpus "$CLUSTER_CPUS" --cpu-shares 128 --memory "${NODE_GIB}g" --memory-swap "${NODE_GIB}g" "$NODE" >/dev/null 2>&1 \
      || ! kill -0 "$kind_pid" 2>/dev/null; then break; fi
    sleep 0.2
  done
  docker inspect -f '{{.Id}}' "$NODE" >"$CACHE/node.id" 2>/dev/null || true
  wait "$kind_pid" || { cat "$WORK/kind.log" >&2; return 1; }
  [[ $(docker inspect -f '{{.HostConfig.CpusetCpus}} {{.HostConfig.Memory}}' "$NODE") == "$CLUSTER_CPUS $((NODE_GIB << 30))" ]] \
    || die 1 "the limits of the kind node are not in force"
  docker inspect -f '{{.Id}}' "$NODE" >"$WORK/id.cluster"
  NODE_IP=$(docker inspect -f '{{.NetworkSettings.Networks.kind.IPAddress}}' "$NODE")

  docker exec -i "$NODE" ctr -n k8s.io images import --platform linux/amd64 - <"$(image_archive "$CONFIG")" >"$WORK/import.log"
  # A pod that names an image by its digest finds it under that name.
  while read -r image digest; do
    docker exec "$NODE" ctr -n k8s.io images tag --force "$image" "${image%:*}@$digest" >/dev/null
  done < <(images_of "$CONFIG")
  tags_of "$CONFIG" >"$WORK/images"
}

install_monitoring() {
  local node_exporter
  node_exporter=$(awk '$3 ~ /node-exporter/ { print $3 "@" $4 }' $HERE/pins.txt)
  sed -e "s|__CONFIG__|$CONFIG|" -e "s|__NODE_EXPORTER_IMAGE__|$node_exporter|" \
    -e "s|__PROMETHEUS_IMAGE__|$(scripts/pinned-image.sh prometheus)|" -e "s|__GRAFANA_IMAGE__|$(scripts/pinned-image.sh grafana)|" \
    $HERE/monitoring.yaml | kubectl apply -f - >/dev/null
  kubectl -n monitoring create configmap dashboards --from-file=$HERE/grafana/mesh-comparison.json \
    --from-file=deploy/helm/mimic/dashboards/mimic-sidecar.json --from-file=deploy/helm/mimic/dashboards/mimic-controller.json >/dev/null
}

chart() { helm install "$@" --wait --timeout 6m >/dev/null; }

install_mimic() {
  local digest log_level=info
  # Istio and Linkerd write no access log by default. The mode none does the same work as they do; the mode discovery is
  # mimic with its defaults, access log included.
  if [[ $CONFIG == mimic-none ]]; then log_level=info,access=off; fi
  # The admission policy of the gateway pins the image by its digest: the digest that the node has (as scripts/bench.sh).
  digest=$(docker exec "$NODE" crictl images --digests -o json \
    | jq -r --arg tag "$IMAGE" '[.images[] | select(.repoTags | index($tag)) | .repoDigests[]][0] // "" | split("@")[1] // ""')
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || die 1 "no digest of $IMAGE on the node (got '$digest')"
  docker exec "$NODE" ctr -n k8s.io images tag --force "$IMAGE" "${IMAGE%:*}@$digest" >/dev/null
  # One controller, as the other control planes. The gateway holds at most 512 connections by default, which less than 100
  # users open: 8000 connections need 3 GiB as the limit (docs/wiki/Gateway.md, "The memory rule").
  cat >"$WORK/mimic.yaml" <<YAML
image: {repository: ${IMAGE%:*}, digest: "$digest"}
inject:
  initImage: {repository: ${INIT_IMAGE%:*}, tag: ${INIT_IMAGE##*:}}
  sidecarLogLevel: "$log_level"
controller: {replicas: 1}
networkPolicy: {metricsNamespaceSelector: {matchLabels: {kubernetes.io/metadata.name: monitoring}}}
gateway:
  enabled: true
  namespaces: [edge]
  serviceType: NodePort
  maxConnections: 8000
  resources: {requests: {cpu: 100m, memory: 128Mi}, limits: {memory: 3Gi}}
YAML
  kubectl create namespace mimic-system >/dev/null
  chart mimic deploy/helm/mimic -n mimic-system -f "$WORK/mimic.yaml"
  kubectl label namespace boutique mimic.platform.io/inject=enabled >/dev/null
  yq -N 'select(.kind == "Deployment") | .metadata.name' "$WORK/app.yaml" | while read -r name; do
    printf -- '---\napiVersion: mimic.platform.io/v1alpha1\nkind: MimicWorkload\nmetadata: {name: %s, namespace: boutique}\nspec: {deployment: %s, mode: %s}\n' \
      "$name" "$name" "${CONFIG#mimic-}"
  done | kubectl apply -f - >/dev/null
}

install_istio() {
  local charts=$WORK/istio-1.32.1/manifests/charts
  local -a profile=()
  tar -xzf "$(pinned_file istio.tgz)" -C "$WORK" istio-1.32.1/manifests/charts
  if [[ $CONFIG == istio-ambient* ]]; then profile=(--set profile=ambient); fi
  kubectl create namespace istio-system >/dev/null
  chart istio-base "$charts/base" -n istio-system
  chart istiod "$charts/istio-control/istio-discovery" -n istio-system "${profile[@]}" --set global.variant=distroless,autoscaleEnabled=false
  if [[ $CONFIG == istio-sidecar ]]; then
    kubectl label namespace boutique istio-injection=enabled >/dev/null
    return
  fi
  chart istio-cni "$charts/istio-cni" -n istio-system "${profile[@]}" --set global.variant=distroless
  chart ztunnel "$charts/ztunnel" -n istio-system --set variant=distroless
  kubectl label namespace boutique istio.io/dataplane-mode=ambient >/dev/null
  if [[ $CONFIG == istio-ambient-waypoint ]]; then
    kubectl apply -f $HERE/waypoint.yaml >/dev/null
    kubectl -n boutique wait --for=condition=Programmed gateway/waypoint --timeout=180s >/dev/null
    # The gateway uses the waypoint too, so the first service gets the same layer 7 work as the others.
    kubectl label namespace boutique istio.io/use-waypoint=waypoint istio.io/ingress-use-waypoint=true >/dev/null
  fi
}

install_linkerd() {
  local dir=$WORK/linkerd
  mkdir "$dir"
  # The two certificates of the installation guide (trust anchor and issuer, ECDSA P-256), for this cluster only.
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$dir/ca.key" -out "$dir/ca.crt" -days 2 \
    -subj /CN=root.linkerd.cluster.local -addext keyUsage=critical,keyCertSign,cRLSign 2>"$dir/log"
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$dir/issuer.key" -out "$dir/issuer.csr" \
    -subj /CN=identity.linkerd.cluster.local 2>>"$dir/log"
  openssl x509 -req -in "$dir/issuer.csr" -CA "$dir/ca.crt" -CAkey "$dir/ca.key" -days 2 -out "$dir/issuer.crt" \
    -extfile <(printf '%s\n' basicConstraints=critical,CA:TRUE,pathlen:0 keyUsage=critical,keyCertSign,cRLSign \
      subjectAltName=DNS:identity.linkerd.cluster.local) 2>>"$dir/log"
  kubectl create namespace linkerd >/dev/null
  chart linkerd-crds "$(pinned_file linkerd-crds.tgz)" -n linkerd --set installGatewayAPI=false
  chart linkerd-control-plane "$(pinned_file linkerd-control-plane.tgz)" -n linkerd --set disableHeartBeat=true \
    --set-file identityTrustAnchorsPEM="$dir/ca.crt" --set-file identity.issuer.tls.crtPEM="$dir/issuer.crt" \
    --set-file identity.issuer.tls.keyPEM="$dir/issuer.key"
  kubectl annotate namespace boutique linkerd.io/inject=enabled >/dev/null
}

# install_traefik: the gateway without a mesh and with Linkerd, which has none of its own. The Linkerd documentation
# meshes Traefik in the ingress mode of its proxy, with the header l5d-dst-override.
install_traefik() {
  cat >"$WORK/traefik.yaml" <<'YAML'
image: {registry: docker.io, repository: library/traefik}
providers:
  kubernetesGateway: {enabled: true, nativeLBByDefault: true}
  kubernetesCRD: {enabled: false}
  kubernetesIngress: {enabled: false}
gateway: {enabled: false}
service: {spec: {type: NodePort}}
global: {checkNewVersion: false, sendAnonymousUsage: false}
YAML
  if [[ $CONFIG == linkerd ]]; then echo 'deployment: {podAnnotations: {linkerd.io/inject: ingress}}' >>"$WORK/traefik.yaml"; fi
  chart traefik "$(pinned_file traefik.tgz)" -n edge -f "$WORK/traefik.yaml" --skip-crds
}

# install_entry: the Gateway and the HTTPRoute of the shop; sets GATEWAY_URL.
install_entry() {
  local class port=80 service node_port i
  case $CONFIG in
    mimic-*) class=mimic service=shop-mimic ;;
    istio-*) class=istio service=shop-istio ;;
    *) class=traefik service=traefik port=8000 ;; # the port of its entry point
  esac
  sed -e "s/__CLASS__/$class/" -e "s/__PORT__/$port/" $HERE/edge.yaml >"$WORK/edge.yaml"
  if [[ $CONFIG == linkerd ]]; then
    cat >>"$WORK/edge.yaml" <<'YAML'
      filters:
        - type: RequestHeaderModifier
          requestHeaderModifier: {set: [{name: l5d-dst-override, value: "frontend.boutique.svc.cluster.local:80"}]}
YAML
  fi
  kubectl apply -f "$WORK/edge.yaml" >/dev/null
  kubectl -n edge wait --for=condition=Programmed gateway/shop --timeout=180s >/dev/null
  node_port=$(kubectl -n edge get service "$service" -o json | jq -r '[.spec.ports[] | select(.port == 80)][0].nodePort')
  GATEWAY_URL=http://$NODE_IP:$node_port
  for ((i = 0; i < 60; i++)); do
    if curl -fsS --max-time 5 "$GATEWAY_URL/" 2>/dev/null | grep 'Hot Products' >/dev/null; then return 0; fi
    sleep 2
  done
  die 1 "$CONFIG: the shop does not answer through the gateway"
}

# check_pods: every pod runs a pinned image, and every application pod has the proxy that its configuration gives it.
check_pods() {
  local unknown sidecar bare
  kubectl get pods -A -o json >"$WORK/pods.json"
  unknown=$(jq -r '.items[] | select(.metadata.namespace | IN("kube-system", "local-path-storage") | not)
    | (.spec.containers + (.spec.initContainers // []))[].image' "$WORK/pods.json" | sort -u \
    | awk 'NR == FNR { known[$0]; n = $0; sub(/:[^:\/]*$/, "", n); names[n]; next }
        { i = $0; digest = sub(/@sha256:.*/, "", i); n = i; sub(/:[^:\/]*$/, "", n)
          if (!(i in known) && !(digest && n in names)) print $0 }' "$WORK/images" -)
  [[ -z $unknown ]] || die 1 "$CONFIG: images that are not pinned: $unknown"
  case $CONFIG in
    mimic-*) sidecar=mimic-sidecar ;;
    istio-sidecar) sidecar=istio-proxy ;;
    linkerd) sidecar=linkerd-proxy ;;
    *) return 0 ;;
  esac
  bare=$(jq -r --arg s "$sidecar" '.items[] | select(.metadata.namespace == "boutique")
    | select([(.spec.containers + (.spec.initContainers // []))[].name] | index($s) | not) | .metadata.name' "$WORK/pods.json")
  [[ -z $bare ]] || die 1 "$CONFIG: pods without $sidecar: $bare"
}

install_all() {
  mkdir -p "$WORK/app"
  cp $HERE/app/kustomization.yaml "$WORK/app/"
  cp "$(pinned_file boutique.yaml)" "$WORK/app/boutique.yaml"
  kubectl kustomize "$WORK/app" >"$WORK/app.yaml"
  install_monitoring
  kubectl apply --server-side -f "$(pinned_file gateway-api.yaml)" >/dev/null
  kubectl wait --for=condition=Established crd/gateways.gateway.networking.k8s.io crd/httproutes.gateway.networking.k8s.io \
    crd/gatewayclasses.gateway.networking.k8s.io crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
  kubectl create namespace boutique >/dev/null
  kubectl create namespace edge >/dev/null
  case $CONFIG in
    none) ;;
    mimic-*) install_mimic ;;
    istio-*) install_istio ;;
    linkerd) install_linkerd ;;
  esac
  kubectl apply -f "$WORK/app.yaml" >/dev/null
  if [[ $CONFIG == none || $CONFIG == linkerd ]]; then install_traefik; fi
  kubectl -n boutique wait --for=condition=Available deployment --all --timeout=400s >/dev/null
  kubectl -n monitoring wait --for=condition=Available deployment --all --timeout=240s >/dev/null
  install_entry
  check_pods
}

restarts() { kubectl get pods -n boutique -o json | jq '[.items[].status | ((.containerStatuses // []) + (.initContainerStatuses // []))[].restartCount] | add'; }

cool_down() {
  local start=$SECONDS
  sleep $COOL_MIN
  while ((SECONDS - start < COOL_MAX)) && guarded && hot; do sleep 5; done
}

# run_tier <users>: one k6 run, then its result. Returns 0 when the tier is valid.
run_tier() {
  local users=$1 result=$OUT/$NAME/$BLOCK-$CONFIG-$1.json k6_pid i start before after started status
  cool_down
  before=$(restarts)
  rm -f "$WORK/id.generator" "$WORK/summary.json"
  log "$BLOCK $CONFIG: $users users"
  started=$(date -Is)
  # --oom-score-adj: when the memory is short, the kernel kills k6 before a program of the desktop.
  docker run -i --rm --name "$K6" --cidfile "$WORK/id.generator" --network kind --cpuset-cpus "$GENERATOR_CPUS" --cpu-shares 128 \
    --memory "${K6_GIB}g" --memory-swap "${K6_GIB}g" --oom-score-adj 800 --ulimit nofile=65536:65536 --cap-drop ALL \
    -e BASE="$GATEWAY_URL" -e DIRECT="http://$NODE_IP:30080" -e VUS="$users" -e WARM="$WARM" -e MEASURE="$MEASURE" -e SEED="$BLOCK" \
    -e K6_PROMETHEUS_RW_SERVER_URL="http://$NODE_IP:30090/api/v1/write" -e K6_PROMETHEUS_RW_TREND_STATS="p(50),p(95),p(99)" \
    "$(k6_image)" run --quiet --no-usage-report -o experimental-prometheus-rw --tag config="$CONFIG" --tag users="$users" --tag block="$BLOCK" - \
    <$HERE/journey.js >"$WORK/summary.json" 2>"$WORK/k6.log" &
  k6_pid=$!
  start=$(date +%s)
  for ((i = 0; i < 100; i++)); do
    if [[ $(docker inspect -f '{{.State.Running}}' "$K6" 2>/dev/null) == true ]]; then start=$(date +%s); break; fi
    sleep 0.1
  done
  while kill -0 "$k6_pid" 2>/dev/null; do
    if ! guarded; then docker stop -t 2 "$K6" >/dev/null 2>&1 || true; fi
    sleep 1
  done
  wait "$k6_pid" || true # no threshold of the journey fails: a summary that is missing is the sign of an error
  kill -0 "$WATCHDOG" 2>/dev/null || die 1 "the watchdog is gone"
  after=$before
  if guarded; then
    sleep 3
    after=$(restarts)
  fi
  jq -n --arg campaign "$NAME" --arg phase "$PHASE" --arg config "$CONFIG" --argjson block "$BLOCK" --argjson users "$users" --arg started "$started" \
    --argjson start "$((start + WARM))" --argjson measure "$MEASURE" --argjson warm "$WARM" --argjson restarts "$((after - before))" \
    --argjson cluster "$(count_cpus "$CLUSTER_CPUS")" --argjson generator "$(count_cpus "$GENERATOR_CPUS")" \
    --argjson stop "$(cat "$WORK/stop.json" 2>/dev/null || echo null)" \
    '{campaign: $campaign, phase: $phase, config: $config, block: $block, vus: $users, started: $started, warm_s: $warm, measure_s: $measure,
      window: {start: $start, end: ($start + $measure)}, cluster_cpus: $cluster, generator_cpus: $generator,
      restarts: $restarts, watchdog: $stop}' >"$WORK/meta.json"
  if [[ -s $WORK/k6.log ]]; then tail -n 200 "$WORK/k6.log" >"$CACHE/$NAME/$BLOCK-$CONFIG-$users.k6.log"; fi
  python3 -I $HERE/report.py result "$WORK/summary.json" "$WORK/host.jsonl" "$WORK/meta.json" "http://$NODE_IP:30090" >"$WORK/result.json" \
    || die 1 "$CONFIG, $users users: no result, see $CACHE/$NAME/$BLOCK-$CONFIG-$users.k6.log"
  cp "$WORK/result.json" "$result.part"
  mv "$result.part" "$result"
  status=$(jq -r .status "$result")
  log "$BLOCK $CONFIG: $users users: $status$(jq -r '.reasons | map("; " + .) | join("")' "$result")"
  [[ $status == valid ]]
}

# save_metrics: the blocks of Prometheus, all visits in one directory (their times do not overlap), for `view`.
save_metrics() {
  local snapshot
  python3 -I $HERE/report.py panels $HERE/grafana/mesh-comparison.json "http://$NODE_IP:30090" "$CONFIG" >"$CACHE/$NAME/$BLOCK-$CONFIG.panels"
  log "$BLOCK $CONFIG: panels without data in Grafana: $(grep -c 'NO DATA' "$CACHE/$NAME/$BLOCK-$CONFIG.panels" || true)"
  snapshot=$(curl -fsS -XPOST "http://$NODE_IP:30090/api/v1/admin/tsdb/snapshot" | jq -er .data.name)
  mkdir -p "$CACHE/$NAME/tsdb"
  kubectl -n monitoring exec deploy/prometheus -- tar -C "/prometheus/snapshots/$snapshot" -cf - . | tar -C "$CACHE/$NAME/tsdb" -xf -
}

# visit <name> <config> <block> <users>...: 0 when the climb has ended, 4 when a disturbed tier is left to measure.
visit() {
  NAME=$1 CONFIG=$2 BLOCK=$3
  shift 3
  local users status left=0
  cpu_sets
  leftover
  WORK=$(mktemp -d "$CACHE/work.XXXXXX")
  export KUBECONFIG=$WORK/kubeconfig # never the one of the user
  trap cleanup EXIT
  trap 'exit 130' INT TERM HUP
  setsid python3 -I $HERE/watchdog.py "$WORK" "$$,$PPID" "$NODE" "$K6" "$CLUSTER" 2>"$CACHE/$NAME/watchdog.log" &
  WATCHDOG=$!
  sleep 2
  guarded || die 3 "the watchdog refuses: $(cat "$WORK/stop.json" "$CACHE/$NAME/watchdog.log" 2>/dev/null)"
  log "$BLOCK $CONFIG: new cluster"
  create_cluster
  install_all
  log "$BLOCK $CONFIG: installed after $SECONDS s"
  for users in "$@"; do
    guarded || die 1 "the watchdog stopped the visit: $(cat "$WORK/stop.json" 2>/dev/null)"
    if run_tier "$users"; then continue; fi
    status=$(jq -r .status "$OUT/$NAME/$BLOCK-$CONFIG-$users.json")
    # A disturbed run says nothing about the configuration: once more, then it stays for the next start.
    if [[ $status == invalid && $PHASE != smoke ]] && guarded; then
      if run_tier "$users"; then continue; fi
      status=$(jq -r .status "$OUT/$NAME/$BLOCK-$CONFIG-$users.json")
    fi
    if [[ $status == invalid && $PHASE != smoke ]]; then left=4; fi
    break
  done
  cp "$WORK/host.jsonl" "$CACHE/$NAME/$BLOCK-$CONFIG.host.jsonl"
  if guarded; then save_metrics; fi
  exit $left
}

# ---- the phases -------------------------------------------------------------------------------------------

# todo <name> <config> <block>: the tiers that are still to measure, on one line; nothing when the climb has ended.
todo() {
  local users status rest=""
  for users in $TIERS; do
    status=$(jq -r .status "$OUT/$1/$3-$2-$users.json" 2>/dev/null || true)
    case $status in
      valid) ;;
      limit) break ;; # the end of the climb is a result
      *) rest+="$users " ;;
    esac
  done
  echo "$rest"
}

# machine <name>: what is measured on what, written once; a second night must use the same images and limits.
machine() {
  local file=$OUT/$1/machine.json now same='[.mimic_image, .pins_sha256, .limits, .measure_s]'
  now=$(jq -n --arg cpu "$(lscpu | sed -n 's/^Model name: *//p')" --argjson threads "$(nproc --all)" \
    --arg memory "$(awk '/MemTotal/ { printf "%.1f GiB", $2 / 1048576 }' /proc/meminfo)" --arg kernel "$(uname -r)" \
    --arg governor "$(cat /sys/devices/system/cpu/cpufreq/policy0/scaling_governor)" \
    --arg docker "$(docker version -f '{{.Server.Version}}')" --arg kind "$(kind version)" --arg node "$(scripts/pinned-image.sh kind-node)" \
    --arg desktop "$DESKTOP_CPUS" --arg cluster "$CLUSTER_CPUS" --arg generator "$GENERATOR_CPUS" --arg nm "$NODE_GIB GiB" --arg km "$K6_GIB GiB" \
    --arg commit "$(git rev-parse HEAD)" --arg image "$(docker image inspect -f '{{.Id}}' "$IMAGE")" --argjson measure "$MEASURE" \
    --arg pins "$(sha256sum $HERE/pins.txt | cut -d' ' -f1)" \
    '{cpu: $cpu, threads: $threads, memory: $memory, kernel: $kernel, governor: $governor, docker: $docker, kind: $kind, node_image: $node,
      limits: {desktop_cpus: $desktop, cluster_cpus: $cluster, cluster_memory: $nm, generator_cpus: $generator, generator_memory: $km},
      commit: $commit, mimic_image: $image, pins_sha256: $pins, measure_s: $measure}')
  if [[ ! -e $file ]]; then
    echo "$now" >"$file"
  elif [[ $(jq -c "$same" "$file") != "$(jq -c "$same" <<<"$now")" ]]; then
    die 1 "$file has other images, pins, limits or another MEASURE: use another name"
  fi
}

# prepare <name>: every build and every download, before the first measurement.
prepare() {
  local image digest config file
  mkdir -p "$CACHE/$1" "$OUT/$1"
  mimic_images
  for config in $CONFIGS; do images_of "$config"; done | sort -u | while read -r image digest; do host_image "$image" "$digest"; done
  for config in $CONFIGS; do image_archive "$config" >/dev/null; done
  docker image inspect "$(k6_image)" >/dev/null 2>&1 || docker pull -q "$(k6_image)" >/dev/null
  for file in gateway-api.yaml $(awk '$1 == "file" { print $2 }' $HERE/pins.txt); do pinned_file "$file" >/dev/null; done
  machine "$1"
}

# measure <name>: the visits that are left, one after the other.
measure() {
  local name=$1 block config tiers status visit_pid left=0 tool
  for tool in kind kubectl helm docker jq yq awk openssl curl python3; do command -v $tool >/dev/null || die 1 "$tool is not on PATH"; done
  lock
  cpu_sets
  wait_ready "$WAIT_MINUTES" || exit 3
  prepare "$name"
  log "$PHASE: users $TIERS"
  # shellcheck disable=SC2086 # the configurations are words
  while read -r block config <&3; do
    tiers=$(todo "$name" "$config" "$block")
    [[ -n $tiers ]] || continue
    if [[ -n $HOURS ]] && ((SECONDS >= HOURS * 3600)); then
      log "$HOURS h have passed: the same command measures the rest"
      left=1
      break
    fi
    # Another program can start in the night (an update, a backup): wait for its end, 30 minutes at least.
    wait_ready $((WAIT_MINUTES > 30 ? WAIT_MINUTES : 30)) || exit 3
    # In its own process group: an interrupt ends the command that the visit waits for, and its cleanup runs at once.
    # shellcheck disable=SC2086 # the tiers are words
    setsid "$0" _visit "$name" "$config" "$block" $tiers &
    visit_pid=$!
    trap 'trap "" INT TERM HUP; kill -TERM -- -$visit_pid 2>/dev/null; wait $visit_pid; exit 130' INT TERM HUP
    status=0
    wait $visit_pid || status=$?
    trap - INT TERM HUP
    if ((status)); then
      log "$block $config: not finished (status $status): the same command measures the rest"
      left=1
    fi
  done 3< <(python3 -I $HERE/report.py plan "$BLOCKS" $CONFIGS)
  ((left == 0)) || exit 4
  log "done: scripts/bench-mesh.sh tables $name"
}

# visit_minutes <number of tiers> <seconds measured>: 60 s in each tier to cool, to end k6 and to write the result.
visit_minutes() { echo $((SETUP_MINUTES + $1 * (WARM + $2 + 60) / 60)); }

show_plan() {
  local configs climb visit
  cpu_sets
  configs=$(wc -w <<<"$CONFIGS") climb=$(visit_minutes "$(wc -w <<<"$CLIMB")" 60) visit=$(visit_minutes 3 "$MEASURE")
  echo "threads: desktop $DESKTOP_CPUS; cluster $CLUSTER_CPUS, $NODE_GIB GiB; k6 $GENERATOR_CPUS, $K6_GIB GiB"
  echo "watchdog limits (soft, seconds, critical):"
  sed -n '/^LIMITS = {/,/^}/p' $HERE/watchdog.py | sed -n 's/^    "\(.*\)": \((.*)\),.*/  \1 \2/p'
  echo "phase 1, limits: users $CLIMB; $climb min at most for a configuration, $((climb * configs / 60 + 1)) h at most for all"
  echo "phase 2, campaign, with 3 tiers: $visit min for a visit, $((visit * BLOCKS)) min for a configuration ($BLOCKS visits), $((visit * BLOCKS * configs / 60 + 1)) h for all"
  # shellcheck disable=SC2086 # the configurations are words
  python3 -I $HERE/report.py plan "$BLOCKS" $CONFIGS | sed 's/^/visit /'
  echo "now:"
  not_ready | sed 's/^/  not ready: /'
}

view() {
  local dir=$CACHE/$1 net=$CLUSTER-view key
  [[ -d $dir/tsdb ]] || die 2 "no recorded metrics in $dir/tsdb"
  trap 'docker rm -f $CLUSTER-prometheus $CLUSTER-grafana >/dev/null 2>&1 || true; docker network rm $CLUSTER-view >/dev/null 2>&1 || true' EXIT
  mkdir -p "$CACHE/view"
  for key in datasource.yml dashboards.yml; do
    yq -N 'select(.kind == "ConfigMap" and .metadata.name == "grafana") | .data."'$key'"' $HERE/monitoring.yaml >"$CACHE/view/$key"
  done
  docker network create "$net" >/dev/null
  docker run -d --rm --name $CLUSTER-prometheus --network "$net" --network-alias prometheus --memory 2g --user "$(id -u):$(id -g)" \
    -v "$dir/tsdb:/prometheus" "$(scripts/pinned-image.sh prometheus)" \
    --config.file=/etc/prometheus/prometheus.yml --storage.tsdb.path=/prometheus --storage.tsdb.retention.time=10y >/dev/null
  docker run -d --rm --name $CLUSTER-grafana --network "$net" --memory 1g -p 127.0.0.1:3030:3000 \
    -e GF_AUTH_ANONYMOUS_ENABLED=true -e GF_ANALYTICS_REPORTING_ENABLED=false -e GF_ANALYTICS_CHECK_FOR_UPDATES=false -e GF_PLUGINS_PREINSTALL_DISABLED=true \
    -v "$CACHE/view/datasource.yml:/etc/grafana/provisioning/datasources/bench.yml:ro" \
    -v "$CACHE/view/dashboards.yml:/etc/grafana/provisioning/dashboards/bench.yml:ro" \
    -v "$PWD/$HERE/grafana:/dashboards:ro" "$(scripts/pinned-image.sh grafana)" >/dev/null
  echo "http://127.0.0.1:3030/d/mesh-comparison?from=now-2d&to=now   (the field started of a result gives its time; Ctrl-C ends)"
  docker wait $CLUSTER-grafana >/dev/null
}

[[ ${2:-x} =~ ^[a-z0-9][a-z0-9.-]*(/limits)?$ ]] || die 2 "the name $2 does not match [a-z0-9.-]+"
case ${1:-}/$# in
  plan/1) show_plan ;;
  limits/2)
    export PHASE=limits MEASURE=60
    BLOCKS=1 TIERS=${TIERS:-$CLIMB}
    measure "$2/limits"
    ;;
  campaign/2)
    # shellcheck disable=SC2086 # the configurations are words
    TIERS=${TIERS:-$(python3 -I $HERE/report.py tiers "$OUT/$2/limits" $CONFIGS)}
    export PHASE MEASURE
    measure "$2"
    ;;
  run/4) CONFIGS=$3 TIERS=$4 BLOCKS=1 exec "$0" campaign "$2" ;;
  smoke/3)
    # Other programs may fill the CPU, so this limit alone is off; the others stay.
    export PHASE=smoke MEASURE=60 BENCH_LIMITS='{"cpu_percent": [101, 10, 101]}'
    CONFIGS=$3 TIERS=10 BLOCKS=1
    measure "$2"
    ;;
  tables/2) python3 -I $HERE/report.py tables "$OUT/$2" ;;
  view/2) view "$2" ;;
  _visit/*) shift; visit "$@" ;;
  *) usage ;;
esac
