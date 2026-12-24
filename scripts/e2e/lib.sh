# Helpers shared by scripts/e2e.sh, scripts/e2e-load.sh, scripts/e2e-autoscaling.sh, scripts/e2e-gateway.sh and scripts/e2e-vm.sh, sourced from the repository root.
# The cluster and image helpers read CLUSTER, NODE_IMAGE, SKIP_BUILD, IMAGE and INIT_IMAGE and set BUILT; the caller defines log().
# shellcheck shell=bash disable=SC2329,SC2034 # the helpers are called by the scripts that source this file

# sidecar_scrape <namespace> <pod> [path=/metrics]: the Prometheus text of the pod's sidecar, read from its admin port over loopback
# (not captured) through the app container's Python. <pod> is anything kubectl exec takes (deploy/app too). Non-zero on
# any failure.
sidecar_scrape() {
  kubectl -n "$1" exec "$2" -c app -- python3 -c \
    'import sys, urllib.request; sys.stdout.write(urllib.request.urlopen("http://127.0.0.1:15100" + sys.argv[1], timeout=5).read(1048576).decode())' "${3:-/metrics}"
}

# series <file> <series>: the value of the exact series (name and labels, or a bare name), empty when absent. Never a
# prefix match.
series() { awk -v s="$2" '$1 == s { print $2; exit }' "$1"; }

# live_pods <namespace> <selector>: the names of the Running pods of the selector that are not being deleted, one per line.
live_pods() {
  kubectl -n "$1" get pods -l "$2" -o json \
    | jq -r '.items[] | select(.metadata.deletionTimestamp == null and .status.phase == "Running") | .metadata.name'
}

# found <grep args>: 0 on a match, 1 on none; an error of grep stops the script.
found() {
  local status=0
  grep "$@" >/dev/null || status=$?
  if (( status > 1 )); then
    echo "FAIL grep exited with status $status" >&2
    exit 1
  fi
  return "$status"
}

# absent <kubectl get arguments>: the object is NotFound; any other error is not an absence.
absent() {
  local out
  if out=$(kubectl get "$@" -o name 2>&1); then return 1; fi
  [[ $out == *NotFound* ]]
}

# e2e_kubeconfig_init: allocates a private 0600 kubeconfig file and exports KUBECONFIG before any kind/kubectl call.
e2e_kubeconfig_init() {
  if [[ -z ${E2E_KUBECONFIG:-} ]]; then
    E2E_KUBECONFIG=$(mktemp) || { echo "FAIL mktemp failed" >&2; exit 1; }
    chmod 600 "$E2E_KUBECONFIG"
  fi
  export KUBECONFIG=$E2E_KUBECONFIG
}

# e2e_kubeconfig_load: writes the kubeconfig of $CLUSTER into the private 0600 file and exports KUBECONFIG.
e2e_kubeconfig_load() {
  e2e_kubeconfig_init
  kind get kubeconfig --name "$CLUSTER" > "$E2E_KUBECONFIG" || { echo "FAIL kind get kubeconfig failed" >&2; exit 1; }
  e2e_on_cluster || { echo "FAIL kubeconfig for $CLUSTER has unexpected context" >&2; exit 1; }
}

# e2e_kubeconfig_cleanup: removes the temporary kubeconfig created for this run.
e2e_kubeconfig_cleanup() { [[ -z ${E2E_KUBECONFIG:-} ]] || rm -f "$E2E_KUBECONFIG"; }

# e2e_cluster_up: creates the kind cluster $CLUSTER unless it exists (with --image $NODE_IMAGE when that is set). The run
# has its own kubeconfig (E2E_KUBECONFIG, exported as KUBECONFIG, removed by the caller's cleanup): the shared
# ~/.kube/config and its current context are never changed, so another session cannot point this run at another cluster.
e2e_cluster_up() {
  local clusters status=0
  e2e_kubeconfig_init
  clusters=$(kind get clusters) || { echo "FAIL kind get clusters failed" >&2; exit 1; }
  grep -qx "$CLUSTER" <<<"$clusters" || status=$?
  if (( status > 1 )); then
    echo "FAIL grep exited with status $status" >&2
    exit 1
  fi
  if (( status == 1 )); then
    log "create kind cluster $CLUSTER"
    local node_args=()
    [[ -z ${NODE_IMAGE:-} ]] || node_args=(--image "$NODE_IMAGE")
    kind create cluster --name "$CLUSTER" --wait 120s "${node_args[@]}"
  fi
  e2e_kubeconfig_load
}

# e2e_on_cluster: the current context of this run is the kind cluster $CLUSTER. Checked before a destructive step.
e2e_on_cluster() { [[ $(kubectl config current-context) == "kind-$CLUSTER" ]]; }

# e2e_load_images: builds $IMAGE and $INIT_IMAGE unless SKIP_BUILD=1 (then sets BUILT=1, for the script's cleanup), and
# loads both into the cluster.
e2e_load_images() {
  if [[ ${SKIP_BUILD:-0} != 1 ]]; then
    log "build $IMAGE and $INIT_IMAGE"
    docker build -q -t "$IMAGE" .
    docker build -q -t "$INIT_IMAGE" --target init .
    BUILT=1
  fi
  kind load docker-image --name "$CLUSTER" "$IMAGE" "$INIT_IMAGE"
}

# wait_for <seconds> <command...>: the command succeeds within the time. Its errors are no failure while it polls.
wait_for() {
  local end=$((SECONDS + $1)) err
  shift
  err=$(mktemp)
  until "$@" 2>"$err"; do
    if (( SECONDS >= end )); then
      echo "wait_for timeout: $* (last stderr: $(tail -c 500 "$err"))" >&2
      rm -f "$err"
      return 1
    fi
    sleep 2
  done
  rm -f "$err"
}

# wait_webhook_ready <namespace>: within ${WEBHOOK_WAIT:-60} s the injection webhook has its caBundle ($RELEASE) and answers
# a server-side dry-run of a pod in <namespace> (injected or skipped annotation). A pod created before that starts uninjected:
# the webhook fails open. The namespace must be labelled for injection and PSA privileged. Prints the failed gate.
wait_webhook_ready() {
  local ns=$1 end=$((SECONDS + ${WEBHOOK_WAIT:-60})) ca out
  until ca=$(kubectl get mutatingwebhookconfiguration "$RELEASE-injector" -o jsonpath='{.webhooks[0].clientConfig.caBundle}' 2>/dev/null) && [[ -n $ca ]]; do
    (( SECONDS < end )) || { echo "webhook caBundle of $RELEASE-injector is empty" >&2; return 1; }
    sleep 2
  done
  until out=$(kubectl -n "$ns" create --dry-run=server -o json -f - 2>/dev/null <<'YAML'
apiVersion: v1
kind: Pod
metadata: {name: webhook-probe, labels: {mimic.platform.io/inject: enabled}}
spec: {containers: [{name: probe, image: probe}]}
YAML
  ) && jq -e '.metadata.annotations | has("mimic.platform.io/injected") or has("mimic.platform.io/skipped")' <<<"$out" >/dev/null 2>&1; do
    (( SECONDS < end )) || { echo "webhook did not answer a dry-run pod in $ns" >&2; return 1; }
    sleep 2
  done
}

# e2e_image_digest <tag>: prints the sha256 manifest digest that the kind node's containerd holds for <tag>.
e2e_image_digest() {
  local digest
  digest=$(docker exec "$CLUSTER-control-plane" crictl images --digests -o json \
    | jq -r --arg tag "$1" '.images[] | select(.repoTags | index($tag)) | .repoDigests[]' \
    | sed -n 's/.*@\(sha256:[0-9a-f]\{64\}\)$/\1/p' \
    | head -n 1)
  if [[ -z $digest ]]; then
    digest=$(docker exec "$CLUSTER-control-plane" ctr -n k8s.io images ls \
      | awk -v ref="$1" '$1 == ref { print $3; exit }')
  fi
  printf '%s\n' "$digest"
}

# e2e_helm_install <release> <ns> <image> <init_image> [extra...]: installs or upgrades the mimic chart with local images.
e2e_helm_install() {
  local release=$1 ns=$2 image=$3 init_image=$4
  shift 4
  local repo=${image%:*} tag=${image##*:} init_repo=${init_image%:*} init_tag=${init_image##*:}
  helm upgrade --install "$release" deploy/helm/mimic -n "$ns" \
    --set image.repository="$repo" --set image.tag="$tag" --set image.pullPolicy=Never \
    --set inject.initImage.repository="$init_repo" --set inject.initImage.tag="$init_tag" \
    "$@" --wait --timeout 4m && wait_for 60 controller_settled "$ns"
}

# controller_settled <ns>: no controller pod is stopping. A stopping pod lives for its preStop sleep (HA-15) after
# `--wait` and `rollout status` return: it can still answer the webhook, and a port-forward can take it.
controller_settled() {
  local pods
  pods=$(kubectl -n "$1" get pods -l app.kubernetes.io/name=mimic-controller -o json) \
    && [[ -z $(jq -r '.items[] | select(.metadata.deletionTimestamp) | .metadata.name' <<<"$pods") ]]
}

# e2e_ui_forward <ns> <release> <local_port> [pid_var]: port-forwards controller :8080 and waits for /v1/workloads.
e2e_ui_forward() {
  local ns=$1 release=$2 local_port=$3 pid_var=${4:-E2E_UI_PF_PID} pf_pid
  kubectl -n "$ns" port-forward "deploy/$release-controller" "$local_port:8080" >/dev/null 2>&1 &
  pf_pid=$!
  printf -v "$pid_var" '%s' "$pf_pid"
  local i
  for i in $(seq 30); do
    if curl -fs "http://127.0.0.1:$local_port/v1/workloads" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  kill "$pf_pid" >/dev/null 2>&1 || true
  wait "$pf_pid" >/dev/null 2>&1 || true
  return 1
}

# e2e_ca_init <work_dir> [ca_name]: generates a self-signed ECDSA CA keypair in <work_dir>.
e2e_ca_init() {
  local work_dir=$1 ca_name=${2:-e2e-ca}
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
    -subj "/CN=mimic $ca_name" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -keyout "$work_dir/$ca_name.key" -out "$work_dir/$ca_name.crt" 2>/dev/null
}

# e2e_issue_cert <work_dir> <name> <ca_name> <dns_name>: signs a server certificate for <dns_name> using <ca_name>.
e2e_issue_cert() {
  local work_dir=$1 name=$2 ca_name=$3 dns_name=$4
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$dns_name" \
    -keyout "$work_dir/$name.key" -out "$work_dir/$name.csr" 2>/dev/null
  printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:%s\n' "$dns_name" \
    > "$work_dir/$name.ext"
  openssl x509 -req -in "$work_dir/$name.csr" -CA "$work_dir/$ca_name.crt" -CAkey "$work_dir/$ca_name.key" \
    -CAcreateserial -days 30 -extfile "$work_dir/$name.ext" -out "$work_dir/$name.crt" 2>/dev/null
}

# e2e_derive_python <work_dir> <tag> [ca_name]: builds a pinned Python image trusting <ca_name>.crt and loads it into $CLUSTER.
e2e_derive_python() {
  local work_dir=$1 tag=$2 ca_name=${3:-e2e-ca}
  local base dir="$work_dir/img-python"
  base=$(scripts/pinned-image.sh e2e-python)
  mkdir -p "$dir"
  cp "$work_dir/$ca_name.crt" "$dir/mimic-e2e-ca.crt"
  cat > "$dir/Dockerfile" <<DOCKER
FROM $base
USER root
COPY mimic-e2e-ca.crt /usr/local/share/ca-certificates/mimic-e2e.crt
RUN update-ca-certificates
DOCKER
  docker build -q -t "$tag" "$dir" >/dev/null
  kind load docker-image --name "$CLUSTER" "$tag" >/dev/null
}
