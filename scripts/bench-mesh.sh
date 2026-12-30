#!/usr/bin/env bash
# Compares no mesh, mimic, Istio (sidecars, ambient without and with a waypoint) and Linkerd on Online Boutique (#844).
# Design, limits and how to read the numbers: docs/bench/mesh-comparison.md. Run by hand on a quiet machine, not in CI.
#
#   scripts/bench-mesh.sh all <name>                    everything, in the background, without a hand on it: smoke runs,
#                                                       phase 1, the tiers, phase 2, the report. Again: it goes on
#   scripts/bench-mesh.sh rehearsal <name>              the same with very short runs, on a busy machine: no results
#   scripts/bench-mesh.sh status <name>                 what is done, what runs, what is left, the estimated end
#   scripts/bench-mesh.sh stop <name>                   ends it and removes the cluster
#   scripts/bench-mesh.sh plan                          the order of the runs, the limits, the duration; starts nothing
#   scripts/bench-mesh.sh limits <name>                 phase 1: climb with each configuration until a limit
#   scripts/bench-mesh.sh campaign <name>               phase 2: the tiers that all sustain, several times, order mixed
#   scripts/bench-mesh.sh run <name> <config> <users>   one configuration and one tier, once
#   scripts/bench-mesh.sh smoke <name> <config>         10 users for 1 minute on a busy machine: only proves the harness
#   scripts/bench-mesh.sh tables <name>[/limits]        the tables of the results, in Markdown
#   scripts/bench-mesh.sh view <name>[/limits]          the recorded metrics in Grafana, until Ctrl-C
#
# `all`, `limits` and `campaign` save each run at once: after an interruption the same command measures the rest.
#
# Environment (defaults in brackets):
#   CONFIGS="none mimic-none mimic-discovery istio-sidecar istio-ambient istio-ambient-waypoint linkerd"
#   TIERS=                 campaign: users, one tier after the other; by default from the results of `limits`
#   CLIMB_MAX=2000         limits: the most users of a climb; report.py next chooses each step from the steps before
#   BLOCKS=4               campaign: visits of each configuration, each with a new cluster
#   MEASURE=               seconds measured in each run, 60 to 600, after a warm-up of 45 s; limits: 60, campaign: 180
#   HOURS=                 start no visit after this many hours
#   WAIT_MINUTES=0         wait this long for the machine to be quiet, instead of a refusal
#   IMAGE, INIT_IMAGE      the mimic images under test, both local; built from this checkout by default
#   BENCH_OUT_DIR=docs/bench/mesh-comparison   results: <name>/<block>-<config>-<users>.json
#
# It owns the kind cluster mimic-bench-mesh and the containers mimic-bench-mesh-*, and deletes them on exit. It changes
# nothing else on the machine. Exit: 0 done; 1 a step failed; 2 usage; 3 the machine is not ready; 4 not finished; 5 three
# configurations in a row failed.
set -Eeuo pipefail
trap 'status=$?; echo "FAIL line $LINENO: \"$BASH_COMMAND\" exited with status $status" >&2' ERR
cd "$(dirname "$0")/.."

HERE=scripts/bench-mesh
readonly SELF=$PWD/scripts/bench-mesh.sh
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
REHEARSAL=${REHEARSAL:-} # set by the command rehearsal, for all that it starts
CLIMB_MAX=${CLIMB_MAX:-2000}
if [[ -n $REHEARSAL ]]; then CLIMB_MAX=100 BLOCKS=1 MEASURE=60; fi
CLIMB_STEPS=13 # for the estimate: doubling to the middle, then smaller steps
RELAXED_BUSY=600 # % of one thread that other programs may use when such a run starts: the cluster needs some CPU to start
WARM=45        # seconds: the users arrive over the first 35 s
COOL_C=65      # a run starts at this temperature or below, or after cool_max seconds
COOL_MIN=20
PASSES=3       # how often `all` starts a phase again for the visits that are left
PAUSE_MINUTES=30 # before it does so when three configurations in a row failed
NODE_GIB=10    # memory of the kind node and of all that runs in it
K6_GIB=2
DESKTOP_GIB=6  # stays free for the desktop
SETUP_MINUTES=4
DISK_FLOOR_GIB=20  # the watchdog stops the load here
DISK_VISIT_GIB=8   # a visit uses this for a time: the images and the data in the kind node
DISK_FETCH_GIB=15  # the images in Docker and their archives, once

# relaxed: these runs prove the harness, and accept other programs.
relaxed() { [[ $PHASE == smoke || -n $REHEARSAL ]]; }
# cool_max [<phase>]: the longest wait before a run, in seconds.
cool_max() {
  if [[ ${1:-$PHASE} == smoke ]]; then echo 0; elif [[ -n $REHEARSAL ]]; then echo $COOL_MIN; elif [[ ${1:-$PHASE} == limits ]]; then echo 30; else echo 180; fi
}
log() { echo "$(date +%T) $*"; }
die() { echo "FAIL $2" >&2; exit "$1"; }
usage() { sed -n '5,16s/^# //p' "$SELF" >&2; exit 2; }

if [[ ${1:-} == run || ${1:-} == smoke ]]; then CONFIGS=${3:-}; fi
for config in $CONFIGS; do
  case $config in
    none | mimic-none | mimic-discovery | istio-sidecar | istio-ambient | istio-ambient-waypoint | linkerd) ;;
    *) die 2 "CONFIGS: $config is not a configuration" ;;
  esac
done
[[ $TIERS =~ ^([1-9][0-9]{0,3}(\ [1-9][0-9]{0,3})*)?$ ]] || die 2 "TIERS: '$TIERS' is not a list of 1 to 9999 users"
[[ $CLIMB_MAX =~ ^[1-9][0-9]{1,3}$ ]] || die 2 "CLIMB_MAX: $CLIMB_MAX is not 10 to 9999"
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

free_gib() { df --output=avail -BG "$HOME" | tail -1 | tr -dc 0-9; }

# no_disk [<GiB>]: says so when the disk is short for one visit and this much more.
no_disk() {
  local need=$((DISK_FLOOR_GIB + DISK_VISIT_GIB + ${1:-0})) free
  free=$(free_gib)
  ((free >= need)) || echo "$free GiB of disk are free, $need needed"
}

# not_ready: why the machine is not ready for a measurement, one reason per line; nothing when it is. The smoke phase
# and a rehearsal accept other programs, and less memory: the watchdog keeps the share of the desktop.
not_ready() {
  local others heavy busy need=$(((NODE_GIB + K6_GIB + DESKTOP_GIB) * 1024)) most
  if relaxed; then need=$(((6 + DESKTOP_GIB) * 1024)); fi
  others=$(docker ps --filter label=io.x-k8s.kind.cluster --format '{{.Names}}' | grep -vx "$NODE" | paste -sd' ' || true)
  [[ -z $others ]] || echo "other kind clusters run: $others"
  if ! relaxed; then
    heavy=$(pgrep -l '^(rustc|cargo|clang|cc1plus|ld\.lld|qemu-system|trivy|k6|fortio)' | cut -d' ' -f2 | sort | uniq -c | xargs || true)
    [[ -z $heavy ]] || echo "heavy programs run: $heavy"
  fi
  busy=$( (head -1 /proc/stat; sleep 3; head -1 /proc/stat) | awk '{ b = $2+$3+$4+$7+$8 } NR == 1 { a = b } END { printf "%d", (b - a) / 3 }')
  most=$(awk '/^FOREIGN_CORES = / { print $3 * 100 }' $HERE/report.py) # the bound of a run, too
  if relaxed; then most=$RELAXED_BUSY; fi
  ((busy <= most)) || echo "the CPU is busy: $busy % of one thread, $most at most"
  awk -v need=$need '/MemAvailable/ && $2 / 1024 < need { printf "%d MiB of memory are available, %d needed\n", $2 / 1024, need }' /proc/meminfo
  no_disk
  if on_battery; then echo "the machine runs on battery"; fi
}

# wait_ready <minutes>: 0 when the machine is ready, 3 when it is still not after this time.
wait_ready() {
  local reasons said="" deadline=$((SECONDS + $1 * 60))
  while reasons=$(not_ready); [[ -n $reasons ]]; do
    if [[ -z $said ]] && (($1 > 0)); then
      log "wait, $1 min at most: ${reasons//$'\n'/; }"
      said=1
    fi
    if ((SECONDS >= deadline)); then
      printf 'the machine is not ready:\n%s\n' "$reasons" >&2
      return 3
    fi
    sleep 17
  done
}

# preflight: all that can spoil a night, for the person who starts it. It stops and changes nothing.
preflight() {
  local reasons containers idle
  reasons=$(not_ready)
  if on_battery; then echo "power: battery"; else echo "power: mains"; fi
  echo "disk: $(free_gib) GiB free; $((DISK_FLOOR_GIB + DISK_VISIT_GIB)) needed for each visit, and up to $DISK_FETCH_GIB for the first download"
  idle=$(pgrep -l '^(hypridle|swayidle|xautolock|xfce4-power|gsd-power|powerdevil)' | cut -d' ' -f2 | xargs || true)
  idle+=$(cat /etc/systemd/logind.conf /etc/systemd/logind.conf.d/*.conf 2>/dev/null | sed -n 's/^IdleAction=\([^i].*\)/ logind IdleAction=\1/p' || true)
  echo "restart: allowed at any time, but nothing starts again by itself: give the same command again"
  echo "sleep: ${idle:-no program found that suspends an idle machine}${idle:+ can suspend the machine: check it}; the lid is $(awk '{ print $2; exit }' /proc/acpi/button/lid/*/state 2>/dev/null || echo unknown)"
  containers=$(docker ps --format '{{.Names}}' | grep -v "^$CLUSTER-" | paste -sd' ' || true)
  [[ -z $containers ]] || echo "stop these containers yourself, they use CPU and memory during the runs: docker stop $containers"
  if [[ -n $reasons ]]; then echo "NOT READY: ${reasons//$'\n'/$'\n'NOT READY: }"; else echo "ready"; fi
}

# lock: one benchmark at a time, together with scripts/bench.sh and scripts/e2e.sh (the same directories). The phases of
# `all` run under its lock.
lock() {
  local name pid
  if [[ -n ${ALL_PID:-} && $(cat "$LOCK_DIR/mimic-bench.lock/pid" 2>/dev/null) == "$ALL_PID" ]]; then return; fi
  for name in mimic-e2e mimic-bench; do
    pid=$(cat "$LOCK_DIR/$name.lock/pid" 2>/dev/null || true)
    if [[ $pid =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null; then die 3 "$LOCK_DIR/$name.lock is held by pid $pid"; fi
  done
  rm -rf "${LOCK_DIR:?}/mimic-bench.lock"
  mkdir "$LOCK_DIR/mimic-bench.lock"
  echo $$ >"$LOCK_DIR/mimic-bench.lock/pid"
  trap 'rm -rf "${LOCK_DIR:?}/mimic-bench.lock"' EXIT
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
  mkdir -p "$CACHE/images"
  if [[ -e $path ]]; then
    touch "$path"
  else
    docker save --platform linux/amd64 -o "$path.part" "${tags[@]}"
    mv "$path.part" "$path"
  fi
  echo "$path"
}

# ---- one visit: a new cluster, one configuration, its tiers ---------------------------------------------

WORK="" WATCHDOG="" GUARD="" INSTALLED=""

# delete_cluster: deletes the cluster and checks that it is gone. On a loaded machine Docker can give up on a node that
# takes more than 10 s to die, and leave it stopped: then once more.
delete_cluster() {
  local try
  for try in 1 2 3 4 5; do
    timeout 180 kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true
    if ! timeout 30 docker inspect "$NODE" >/dev/null 2>&1; then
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
  rm -rf "${CACHE:?}"/work.* # after a crash of the machine; the lock is ours
  id=$(docker inspect -f '{{.Id}}' "$NODE" 2>/dev/null) || return 0
  [[ $id == "$(cat "$CACHE/node.id" 2>/dev/null)" ]] || die 3 "the container $NODE exists and this harness did not create it"
  log "delete the cluster that an earlier visit left"
  delete_cluster || die 1 "it cannot be deleted"
}

# cleanup: removes what this visit created and nothing else. The watchdog does the same if this process is killed.
cleanup() {
  local status=$?
  trap '' INT TERM HUP
  if [[ -n $GUARD ]]; then kill "$GUARD" 2>/dev/null || true; fi
  if [[ -n $WATCHDOG ]]; then kill "$WATCHDOG" 2>/dev/null || true; fi
  timeout 60 docker rm -f "$K6" >/dev/null 2>&1 || true
  if [[ -n $WORK ]]; then
    cp "$WORK/host.jsonl" "$CACHE/$NAME/$BLOCK-$CONFIG.host.jsonl" 2>/dev/null || true
    # For the record of the visits: how long the installation took, the disk it used, why it was stopped.
    grep -h '}$' "$WORK/host.jsonl" | jq -sc --argjson installed "${INSTALLED:-null}" --argjson stop "$(cat "$WORK/stop.json" 2>/dev/null || echo null)" \
      --arg why "$(cat "$WORK/why" 2>/dev/null || true)" '{installed_s: $installed, disk_used_gib: ((map(.disk_free_gib) | max - min) // 0),
        reason: (if $stop then "the watchdog: \($stop.limit) \($stop.value)" else $why end)}' >"$CACHE/$NAME/visit.json" 2>/dev/null || true
    delete_cluster || true
    rm -rf "${WORK:?}"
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
  for ((i = 0; i < 4500; i++)); do # minutes, on a busy disk
    if docker update --cpuset-cpus "$CLUSTER_CPUS" --cpu-shares 128 --memory "${NODE_GIB}g" --memory-swap "${NODE_GIB}g" "$NODE" >/dev/null 2>&1 \
      || ! kill -0 "$kind_pid" 2>/dev/null; then break; fi
    sleep 0.2
  done
  docker inspect -f '{{.Id}}' "$NODE" >"$CACHE/node.id" 2>/dev/null || true
  wait "$kind_pid" || { cp "$WORK/kind.log" "$CACHE/$NAME/$BLOCK-$CONFIG.kind.log"; grep -m 3 ERROR "$WORK/kind.log" | cut -c1-300 >&2; die 1 "no cluster: $CACHE/$NAME/$BLOCK-$CONFIG.kind.log"; }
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

chart() { helm install "$@" --wait --timeout 10m >/dev/null; }

install_mimic() {
  local digest log_level=info
  # Istio and Linkerd write no access log by default. The mode none does the same work as they do; the mode discovery is
  # mimic with its defaults, access log included.
  if [[ $CONFIG == mimic-none ]]; then log_level=info,access=off; fi
  # The admission policy of the gateway pins the image by its digest: the digest that the node has.
  digest=$(docker exec "$NODE" ctr -n k8s.io images ls | awk -v image="$IMAGE" '$1 == image { print $3 }')
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || die 1 "no digest of $IMAGE on the node (got '$digest')"
  docker exec "$NODE" ctr -n k8s.io images tag --force "$IMAGE" "${IMAGE%:*}@$digest" >/dev/null
  # One controller, as the other control planes. The gateway holds at most 512 connections by default, which less than 100
  # users open. 2000 users open 12000, which need a limit of 9 GiB (docs/wiki/Gateway.md, "The memory rule").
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
  maxConnections: 13000
  resources: {requests: {cpu: 100m, memory: 128Mi}, limits: {memory: 10Gi}}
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
  kubectl -n boutique wait --for=condition=Available deployment --all --timeout=900s >/dev/null
  kubectl -n monitoring wait --for=condition=Available deployment --all --timeout=600s >/dev/null
  install_entry
  check_pods
}

restarts() { kubectl get pods -n boutique -o json | jq '[.items[].status | ((.containerStatuses // []) + (.initContainerStatuses // []))[].restartCount] | add'; }

cool_down() {
  local start=$SECONDS
  sleep $COOL_MIN
  while ((SECONDS - start < $(cool_max))) && guarded && hot; do sleep 5; done
}

# run_tier <users>: one k6 run, then its result. Returns 0 when the tier is valid.
run_tier() {
  local users=$1 result=$OUT/$NAME/$BLOCK-$CONFIG-$1.json k6_pid i start before after started status
  cool_down
  before=$(restarts)
  rm -f "$WORK/id.generator" "$WORK/summary.json"
  log "$BLOCK $CONFIG: $users users"
  started=$(date -Is)
  # --sysctl: of this container only. 2000 users with six connections, and those that wait 60 s after their end, need 32000 ports.
  # --oom-score-adj: when the memory is short, the kernel kills k6 before a program of the desktop.
  docker run -i --rm --name "$K6" --cidfile "$WORK/id.generator" --network kind --cpuset-cpus "$GENERATOR_CPUS" --cpu-shares 128 \
    --memory "${K6_GIB}g" --memory-swap "${K6_GIB}g" --oom-score-adj 800 --ulimit nofile=65536:65536 --cap-drop ALL \
    --sysctl net.ipv4.ip_local_port_range="1024 65535" \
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
    if ! guarded; then timeout 60 docker stop -t 2 "$K6" >/dev/null 2>&1 || true; fi
    if (($(date +%s) > start + WARM + MEASURE + 120)); then # a Docker client that hangs must not hold the night
      timeout 60 docker kill "$K6" >/dev/null 2>&1 || true
      kill "$k6_pid" 2>/dev/null || true
    fi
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
    --arg cluster "$CLUSTER_CPUS" --arg rehearsal "$REHEARSAL" --argjson memory "{\"cluster\": $((NODE_GIB * 1024)), \"generator\": $((K6_GIB * 1024))}" --argjson generator "$(count_cpus "$GENERATOR_CPUS")" \
    --argjson stop "$(cat "$WORK/stop.json" 2>/dev/null || echo null)" \
    '{campaign: $campaign, phase: $phase, config: $config, block: $block, vus: $users, started: $started, warm_s: $warm, measure_s: $measure,
      window: {start: $start, end: ($start + $measure)}, cluster_cpus: ($cluster | split(",")), generator_cpus: $generator, memory_mib: $memory,
      rehearsal: ($rehearsal != ""), restarts: $restarts, watchdog: $stop}' >"$WORK/meta.json"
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

# next_users: the next step of the climb, nothing at its end.
next_users() { python3 -I $HERE/report.py next "$OUT/$1" "$2" "$CLIMB_MAX"; }

# visit <name> <config> <block> <users>...: these tiers; phase 1: from the first one, the whole climb. 0 when it has ended,
# 4 when something is left to measure on another cluster.
visit() {
  NAME=$1 CONFIG=$2 BLOCK=$3
  shift 3
  local users status left=0 pulled tries=0 deadline=$((3600 + ($# + 2 * CLIMB_STEPS) * 2 * ($(cool_max) + WARM + MEASURE + 200)))
  if relaxed; then export BENCH_LIMITS='{"cpu_percent": [101, 10, 101]}'; fi # other programs may fill the CPU
  cpu_sets
  leftover
  WORK=$(mktemp -d "$CACHE/work.XXXXXX")
  export KUBECONFIG=$WORK/kubeconfig # never the one of the user
  trap cleanup EXIT
  trap 'exit 130' INT TERM HUP
  setsid python3 -I $HERE/watchdog.py "$WORK" "$$,$PPID${ALL_PID:+,$ALL_PID}" "$NODE" "$K6" "$CLUSTER" 2>"$CACHE/$NAME/watchdog.log" &
  WATCHDOG=$!
  sleep 2
  guarded || die 3 "the watchdog refuses: $(cat "$WORK/stop.json" "$CACHE/$NAME/watchdog.log" 2>/dev/null)"
  # The visit ends when its watchdog does, when the watchdog stops the installation, or when it takes far too long.
  (
    while kill -0 "$WATCHDOG" 2>/dev/null && ((SECONDS < deadline)) && [[ -e $WORK/installed || ! -e $WORK/stop.json ]]; do sleep 2; done
    echo "no watchdog, or it stopped the installation, or $deadline s have passed" | tee "$WORK/why" | sed "s/^/FAIL $BLOCK $CONFIG: /" >&2
    kill -TERM -- -$$
  ) &
  GUARD=$!
  log "$BLOCK $CONFIG: new cluster"
  create_cluster
  install_all
  pulled=$(kubectl get events -A --field-selector reason=Pulling -o jsonpath='{range .items[*]}{.message}{"\n"}{end}')
  [[ -z $pulled ]] || die 1 "$CONFIG: a pod used the network: $pulled"
  INSTALLED=$SECONDS
  touch "$WORK/installed"
  log "$BLOCK $CONFIG: installed after $SECONDS s"
  users=${1:-}
  while [[ -n $users ]]; do
    if ! guarded; then
      log "$BLOCK $CONFIG: the watchdog stopped the visit: $(cat "$WORK/stop.json" 2>/dev/null)"
      left=4
      break
    fi
    status=valid
    run_tier "$users" || status=$(jq -r .status "$OUT/$NAME/$BLOCK-$CONFIG-$users.json")
    # A disturbed run says nothing about the configuration: once more, then it stays for the next start.
    if [[ $status == invalid ]]; then
      tries=$((tries + 1))
      if ((tries < 2)); then continue; fi
      left=4
      break
    fi
    tries=0
    if [[ $PHASE == limits ]]; then
      users=$(next_users "$NAME" "$CONFIG")
    else
      if [[ $status == limit ]]; then break; fi # a higher tier has the same limit
      shift
      users=${1:-}
    fi
  done
  if guarded; then save_metrics; fi
  exit $left
}

# ---- the phases -------------------------------------------------------------------------------------------

# todo <name> <config> <block> <users>...: the tiers that are still to measure, on one line; nothing when the climb has ended.
todo() {
  local users status rest="" result=$OUT/$1/$3-$2
  shift 3
  for users in "$@"; do
    status=$(jq -r .status "$result-$users.json" 2>/dev/null || true)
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
  local file=$OUT/$1/machine.json now same='[.mimic_image, .pins_sha256, .limits, .measure_s, .blocks, .no_turbo, .rehearsal, .most_users]'
  now=$(jq -n --arg cpu "$(lscpu | sed -n 's/^Model name: *//p')" --argjson threads "$(nproc --all)" \
    --arg memory "$(awk '/MemTotal/ { printf "%.1f GiB", $2 / 1048576 }' /proc/meminfo)" --arg kernel "$(uname -r)" \
    --arg governor "$(cat /sys/devices/system/cpu/cpufreq/policy0/scaling_governor 2>/dev/null || echo unknown)" \
    --arg docker "$(docker version -f '{{.Server.Version}}')" --arg kind "$(kind version)" --arg node "$(scripts/pinned-image.sh kind-node)" \
    --arg desktop "$DESKTOP_CPUS" --arg cluster "$CLUSTER_CPUS" --arg generator "$GENERATOR_CPUS" --arg nm "$NODE_GIB GiB" --arg km "$K6_GIB GiB" \
    --arg commit "$(git rev-parse HEAD)" --arg image "$(docker image inspect -f '{{.Id}}' "$IMAGE")" --argjson measure "$MEASURE" \
    --argjson blocks "$BLOCKS" --argjson most "$CLIMB_MAX" --arg rehearsal "$REHEARSAL" \
    --arg turbo "$(cat /sys/devices/system/cpu/intel_pstate/no_turbo 2>/dev/null || echo unknown)" \
    --arg pins "$(sha256sum $HERE/pins.txt | cut -d' ' -f1)" \
    '{cpu: $cpu, threads: $threads, memory: $memory, kernel: $kernel, governor: $governor, no_turbo: $turbo, docker: $docker, kind: $kind, node_image: $node,
      limits: {desktop_cpus: $desktop, cluster_cpus: $cluster, cluster_memory: $nm, generator_cpus: $generator, generator_memory: $km},
      commit: $commit, mimic_image: $image, pins_sha256: $pins, measure_s: $measure,
      blocks: $blocks, most_users: $most, rehearsal: ($rehearsal != "")}')
  if [[ ! -e $file ]]; then
    echo "$now" >"$file"
  elif [[ $(jq -c "$same" "$file") != "$(jq -c "$same" <<<"$now")" ]]; then
    die 1 "$file has other images, pins, limits, turbo, or another MEASURE, BLOCKS or CLIMB_MAX: use another name"
  fi
}

# fetch: every build and every download, before the first visit: later nothing needs the network.
fetch() {
  local image digest config file tag
  mkdir -p "$CACHE/images"
  mimic_images
  for config in $CONFIGS; do images_of "$config"; done | sort -u | while read -r image digest; do host_image "$image" "$digest"; done
  for image in "$(k6_image)" "$(scripts/pinned-image.sh kind-node)"; do
    docker image inspect "$image" >/dev/null 2>&1 || docker pull -q "$image" >/dev/null
  done
  for config in $CONFIGS; do image_archive "$config" >/dev/null; done
  for file in gateway-api.yaml $(awk '$1 == "file" { print $2 }' $HERE/pins.txt); do pinned_file "$file" >/dev/null; done
  # What this harness made before and does not use now: its archives after two weeks, and its images of other sources.
  find "${CACHE:?}/images" -type f \( -name '*.part' -o -mtime +14 \) -delete
  docker image ls --filter reference='ghcr.io/thaliph/mimic:mesh-*' --filter reference='ghcr.io/thaliph/mimic-init:mesh-*' --format '{{.Repository}}:{{.Tag}}' \
    | while read -r tag; do [[ $tag == "$IMAGE" || $tag == "$INIT_IMAGE" ]] || docker rmi "$tag" >/dev/null 2>&1 || true; done
}

# visit_ended <name> <config> <block> <status> <start>: one line for each visit, for the times and the failures.
visit_ended() {
  jq -nc --arg phase "$PHASE" --arg config "$2" --argjson block "$3" --argjson status "$4" --argjson start "$5" --argjson end "$(date +%s)" \
    --argjson more "$(cat "$CACHE/$1/visit.json" 2>/dev/null || echo '{"installed_s": null, "disk_used_gib": 0, "reason": ""}')" \
    '{phase: $phase, block: $block, config: $config, start: $start, end: $end, status: $status} + $more' >>"$OUT/${1%%/*}/visits.jsonl"
}

# run_visits <name>: the visits on stdin, "<block> <config> [<users>...]", one after the other. LEFT=1 when one is not finished.
run_visits() {
  local name=$1 block config wanted tiers status visit_pid start short failing=""
  # shellcheck disable=SC2086 # the tiers are words
  while read -r block config wanted <&3; do
    [[ -n $config ]] || continue
    if [[ $PHASE == limits ]]; then tiers=$(next_users "$name" "$config"); else tiers=$(todo "$name" "$config" "$block" ${wanted:-$TIERS}); fi
    [[ -n $tiers ]] || continue
    if [[ -n $HOURS ]] && ((SECONDS >= HOURS * 3600)); then
      log "$HOURS h have passed: the same command measures the rest"
      LEFT=1
      break
    fi
    if [[ -n ${ALL_PID:-} ]] && ! kill -0 "$ALL_PID" 2>/dev/null; then die 3 "the process that started this one is gone"; fi
    short=$(no_disk)
    [[ -z $short ]] || die 3 "stopped before a visit: $short"
    # Another program can start in the night (an update, a backup): wait for its end, 30 minutes at least.
    wait_ready $((WAIT_MINUTES > 30 ? WAIT_MINUTES : 30)) || exit 3
    start=$(date +%s)
    rm -f "${CACHE:?}/${name:?}/visit.json"
    # In its own process group: an interrupt ends the command that the visit waits for, and its cleanup runs at once.
    setsid "$SELF" _visit "$name" "$config" "$block" $tiers 3<&- &
    visit_pid=$!
    trap 'trap "" INT TERM HUP; kill -TERM -- -$visit_pid 2>/dev/null; wait $visit_pid; visit_ended "$name" "$config" "$block" 130 "$start"; exit 130' INT TERM HUP
    status=0
    wait $visit_pid || status=$?
    trap - INT TERM HUP
    visit_ended "$name" "$config" "$block" "$status" "$start"
    if ((status)); then
      log "$block $config: not finished (status $status): measured again later"
      LEFT=1
      [[ " $failing " == *" $config "* ]] || failing+=" $config"
      # Three configurations in a row: the cause is the machine, and the next visits would be lost too.
      if (($(wc -w <<<"$failing") >= 3)); then die 5 "no visit finished for$failing in a row"; fi
    else
      failing=""
    fi
  done 3<&0
}

# measure <name>: the visits that are left, one after the other.
measure() {
  local name=$1 tool visits
  for tool in kind kubectl helm docker jq yq awk openssl curl python3; do command -v $tool >/dev/null || die 1 "$tool is not on PATH"; done
  lock
  cpu_sets
  wait_ready "$WAIT_MINUTES" || exit 3
  mkdir -p "$CACHE/$name" "$OUT/$name"
  fetch
  machine "$name"
  log "$PHASE: users $TIERS"
  LEFT=0
  # shellcheck disable=SC2086 # the configurations are words
  visits=$(python3 -I $HERE/report.py plan "$BLOCKS" $CONFIGS)
  run_visits "$name" <<<"$visits"
  if [[ $PHASE == campaign ]] && ((LEFT == 0 || ${PASS:-1} == PASSES)); then
    visits=$(python3 -I $HERE/report.py again "$OUT/$name" "$BLOCKS")
    [[ -z $visits ]] || log "the CPU frequency of these differed, one more visit: $(paste -sd';' <<<"$visits")"
    run_visits "$name" <<<"$visits"
  fi
  ((LEFT == 0)) || exit 4
  log "done: scripts/bench-mesh.sh tables $name"
}

# ---- everything, without a hand on it ---------------------------------------------------------------------

# all_pid <name>: the process of `all`, when it runs.
all_pid() {
  local pid
  pid=$(cat "$CACHE/$1/all.pid" 2>/dev/null) || return 1
  [[ $(tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline") == *"_all $1 "* ]] 2>/dev/null || return 1
  echo "$pid"
}

# start_all <name>: checks and downloads while somebody looks, then goes on apart from the terminal and its session.
start_all() {
  local name=$1 short log_file=$CACHE/$1/all.log fetch_gib=$DISK_FETCH_GIB i
  if all_pid "$name" >/dev/null; then die 3 "it runs already: scripts/bench-mesh.sh status $name"; fi
  lock
  cpu_sets
  preflight
  [[ -z $(not_ready) ]] || die 3 "the machine is not ready"
  mkdir -p "$CACHE/$name" "$CACHE/images" "$OUT/$name"
  if [[ -s $OUT/$name/visits.jsonl ]]; then echo "$name has begun: it goes on with what is left, also after a restart of the machine"; fi
  if (($(find "$CACHE/images" -name '*.tar' | wc -l) >= $(wc -w <<<"$CONFIGS"))); then fetch_gib=1; fi
  short=$(no_disk "$fetch_gib")
  [[ -z $short ]] || die 3 "$short"
  log "downloads and builds"
  fetch
  rm -rf "${LOCK_DIR:?}/mimic-bench.lock"
  setsid nohup "$SELF" _all "$name" </dev/null >>"$log_file" 2>&1 &
  for ((i = 0; i < 50; i++)); do
    if all_pid "$name" >/dev/null; then
      trap - EXIT # the lock is now that of the process in the background
      echo "it runs, and needs no network and no terminal. Log: $log_file"
      echo "scripts/bench-mesh.sh status $name    scripts/bench-mesh.sh stop $name    report: $OUT/$name/report.md"
      return
    fi
    sleep 0.2
  done
  trap - EXIT
  die 1 "it did not start: $log_file"
}

# attempt <command>...: a phase, started again for what is left, PASSES times at most. Its last status.
attempt() {
  local pass status=0
  for ((pass = 1; pass <= PASSES; pass++)); do
    status=0
    PASS=$pass WAIT_MINUTES=120 CONFIGS=$CONFIGS "$SELF" "$@" || status=$?
    case $status in 0 | 3 | 130 | 143) break ;; esac
    log "$1: something is left after pass $pass of $PASSES (status $status)"
    if ((status == 5 && pass < PASSES)); then
      log "the machine is the likely cause: the next pass starts in $PAUSE_MINUTES min"
      sleep $((PAUSE_MINUTES * 60))
    fi
  done
  return "$status"
}

# run_all <name>: smoke, limits, campaign, report. What does not finish is recorded and the next phase starts; it stops
# only when the machine is not fit, when no configuration works, or by `stop`.
run_all() {
  local name=$1 asked=$CONFIGS phase status incomplete=0
  lock
  export ALL_PID=$$ REHEARSAL
  echo $$ >"$CACHE/$name/all.pid"
  END="stopped by an error"
  # shellcheck disable=SC2064 # expanded now: the trap runs after this function, when its variables are gone
  trap "all_ended '$name'" EXIT
  trap 'END="stopped by hand or by a signal"; exit 130' INT TERM HUP
  log "START $name"
  for phase in smoke limits campaign; do
    status=0
    if [[ $phase == smoke ]]; then attempt smoke "$name/smoke" "$asked" || status=$?; else attempt $phase "$name" || status=$?; fi
    case $status in
      0) ;;
      3 | 5) END="stopped: the machine is not fit, see the lines above. The same command goes on"; exit 3 ;;
      130 | 143) END="stopped by hand or by a signal"; exit 130 ;;
      *) incomplete=1 ;;
    esac
    if [[ $phase == smoke ]]; then
      # shellcheck disable=SC2086 # the configurations are words
      CONFIGS=$(python3 -I $HERE/report.py passed "$OUT/$name/smoke" $asked)
      [[ -n $CONFIGS ]] || { END="stopped: no configuration passed its smoke run"; exit 1; }
      [[ $CONFIGS == "$asked" ]] || log "these work, the others are left out: $CONFIGS"
    fi
    report_all "$name"
  done
  END=finished
  if ((incomplete)); then END="finished, but something is not measured: see the visits in the report"; exit 4; fi
}

report_all() { python3 -I $HERE/report.py tables "$OUT/$1" >"$OUT/$1/report.part" && mv "$OUT/$1/report.part" "$OUT/$1/report.md"; }

all_ended() {
  local status=$?
  trap '' INT TERM HUP
  report_all "$1" || true
  rm -rf "${LOCK_DIR:?}/mimic-bench.lock" "${CACHE:?}/${1:?}/all.pid"
  log "END $1: $END. Report: $OUT/$1/report.md"
  exit "$status"
}

show_status() {
  local name=$1 pid
  [[ -d $OUT/$name ]] || die 2 "$OUT/$name does not exist"
  if [[ -z $REHEARSAL && $(jq -r .rehearsal "$OUT/$name/smoke/machine.json" 2>/dev/null) == true ]]; then REHEARSAL=1 exec "$SELF" status "$name"; fi
  if pid=$(all_pid "$name"); then echo "it runs (pid $pid). Last lines of $CACHE/$name/all.log:"; else echo "it does not run (the command that started it goes on with what is left). Last lines of $CACHE/$name/all.log:"; fi
  tail -n 4 "$CACHE/$name/all.log" 2>/dev/null | cut -c1-300 | sed 's/^/  /' || true
  # shellcheck disable=SC2086 # the configurations are words
  python3 -I $HERE/report.py status "$OUT/$name" "$BLOCKS" "$(visit_minutes smoke 1 60) $(visit_minutes limits "$CLIMB_STEPS" 60) $(visit_minutes campaign 4 "$MEASURE")" $CONFIGS
  echo "disk: $(free_gib) GiB free"
}

stop_all() {
  local pid i
  pid=$(all_pid "$1") || die 2 "$1 does not run"
  kill -TERM -- "-$pid"
  for ((i = 0; i < 600; i++)); do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 1
  done
  tail -n 1 "$CACHE/$1/all.log"
  if docker inspect "$NODE" >/dev/null 2>&1; then die 1 "the cluster is still there: the next start deletes it"; fi
  echo "stopped, the cluster is gone. The same command as before goes on with what is left"
}

# visit_minutes <phase> <number of tiers> <seconds measured>: with the longest cool-down, and 20 s to write a result.
visit_minutes() { echo $((SETUP_MINUTES + $2 * (WARM + $3 + $(cool_max "$1") + 20) / 60)); }

show_plan() {
  local configs smoke climb visit
  cpu_sets
  configs=$(wc -w <<<"$CONFIGS") smoke=$(visit_minutes smoke 1 60) visit=$(visit_minutes campaign 4 "$MEASURE")
  climb=$(visit_minutes limits "$CLIMB_STEPS" 60)
  echo "threads: desktop $DESKTOP_CPUS; cluster $CLUSTER_CPUS, $NODE_GIB GiB; k6 $GENERATOR_CPUS, $K6_GIB GiB"
  echo "watchdog limits (soft, seconds, critical):"
  sed -n '/^LIMITS = {/,/^}/p' $HERE/watchdog.py | sed -n 's/^    "\(.*\)": \((.*)\),.*/  \1 \2/p'
  echo "smoke: $smoke min for a configuration, $((smoke * configs)) min for all"
  echo "phase 1, limits: up to $CLIMB_MAX users in about $CLIMB_STEPS steps; $climb min for a configuration, $((climb * configs)) min for all"
  echo "phase 2, campaign, with 4 tiers: $visit min for a visit, $((visit * BLOCKS * configs)) min for all ($BLOCKS visits each), repeats not counted"
  echo "all: about $((((smoke + climb + visit * BLOCKS) * configs + 59) / 60)) h at most, repeats not counted: less when the CPU cools fast or a climb ends early"
  # shellcheck disable=SC2086 # the configurations are words
  python3 -I $HERE/report.py plan "$BLOCKS" $CONFIGS | sed 's/^/visit /'
  preflight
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

[[ ${2:-x} =~ ^[a-z0-9][a-z0-9.-]*(/limits|/smoke)?$ ]] || die 2 "the name $2 does not match [a-z0-9.-]+"
case ${1:-} in all | rehearsal | status | stop | _all) [[ ${2:-} != */* ]] || die 2 "the name $2 has a /" ;; esac
case ${1:-}/$# in
  all/2) start_all "$2" ;;
  rehearsal/2) REHEARSAL=1 exec "$SELF" all "$2" ;;
  _all/2) run_all "$2" ;;
  status/2) show_status "$2" ;;
  stop/2) stop_all "$2" ;;
  plan/1) show_plan ;;
  limits/2)
    export PHASE=limits MEASURE=60
    BLOCKS=1 TIERS="up to $CLIMB_MAX"
    measure "$2/limits"
    ;;
  campaign/2)
    if [[ -z $TIERS ]]; then
      # Chosen once: a climb that is completed later must not change the tiers of a campaign that has begun.
      if [[ ! -s $OUT/$2/tiers.txt ]]; then
        # shellcheck disable=SC2086 # the configurations are words
        TIERS=$(python3 -I $HERE/report.py tiers "$OUT/$2/limits" "$CLIMB_MAX" $CONFIGS)
        echo "$TIERS" >"$OUT/$2/tiers.txt"
      fi
      TIERS=$(<"$OUT/$2/tiers.txt")
    fi
    export PHASE MEASURE
    measure "$2"
    ;;
  run/4) CONFIGS=$3 TIERS=$4 BLOCKS=1 exec "$SELF" campaign "$2" ;;
  smoke/3)
    export PHASE=smoke MEASURE=60
    CONFIGS=$3 TIERS=10 BLOCKS=1
    measure "$2"
    ;;
  tables/2) python3 -I $HERE/report.py tables "$OUT/$2" ;;
  view/2) view "$2" ;;
  _visit/*) shift; visit "$@" ;;
  *) usage ;;
esac
