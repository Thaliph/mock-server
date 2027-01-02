#!/usr/bin/env bash
# End-to-end checks on kind (FMM-02, FMM-03, MSH-28, CHT-08, NON-08, MON-02, MON-21, FND-08, FND-09, INJ-11..INJ-17, INJ-23, PRX-14, TLS-24..TLS-26, DSC-20, DSC-22, CTL-19..CTL-21, UI-11, UI-12, UI-14, EGR-19, SHR-19, SHR-20, PUL-19, GRP-28, GRP-35, GRP-46, GRP-63, TRC-06, MCK-19, MTL-36, MTL-49, MTL-59, LDT-16, LDT-19 E, ADM-61 via scripts/e2e-load.sh --suite).
# Idempotent:
# reuses the cluster if it exists; the scenario namespaces are recreated on each run.
#
#   TAG=e2e-<sha>-<pid>                         tag of the images built here (unique per run, so
#                                               another session's image on this daemon is never used)
#   IMAGE=ghcr.io/thaliph/mimic:$TAG            image to test (built here unless SKIP_BUILD=1)
#   INIT_IMAGE=ghcr.io/thaliph/mimic-init:$TAG  mimic-init image (built here unless SKIP_BUILD=1)
#   CLUSTER=mimic-e2e                           kind cluster name
#   NODE_IMAGE=kindest/node:v1.33.12@sha256:…    kind node image (default: kind's own)
#   E2E_SUITE=all                               suite to run: all (default), core, discovery, mock, mesh, or resilience
#   E2E_SECTION=                                optional single sec_* function to run standalone
#   KEEP_CLUSTER=1                              keep the cluster afterwards (default: keep locally, delete in CI)
set -Eeuo pipefail
# A command that fails outside a condition ends the run: name it, so that no exit (141 from a SIGPIPE included) is
# silent. errtrace (-E) carries the trap into functions and command substitutions.
trap 'e2e_status=$?; echo "FAIL line $LINENO: \"$BASH_COMMAND\" exited with status $e2e_status" >&2' ERR
cd "$(dirname "$0")/.."
# shellcheck source=scripts/e2e/lib.sh
source scripts/e2e/lib.sh
# shellcheck source=scripts/e2e/mesh_marks.sh
source scripts/e2e/mesh_marks.sh

E2E_SUITE=${E2E_SUITE:-all}
E2E_SECTION=${E2E_SECTION:-}
LIST_SUITES=0
LIST_SECTIONS=0
USAGE="usage: $0 [--suite all|core|discovery|mock|mesh|resilience] [--section <sec_name>] [--list-suites] [--list-sections]"
while (( $# > 0 )); do
  case "$1" in
    --list-suites)
      LIST_SUITES=1
      shift
      ;;
    --list-sections)
      LIST_SECTIONS=1
      shift
      ;;
    --suite)
      (( $# >= 2 )) || { echo "$USAGE" >&2; exit 2; }
      E2E_SUITE=$2
      shift 2
      ;;
    --suite=*)
      E2E_SUITE=${1#--suite=}
      shift
      ;;
    --section)
      (( $# >= 2 )) || { echo "$USAGE" >&2; exit 2; }
      E2E_SECTION=$2
      shift 2
      ;;
    --section=*)
      E2E_SECTION=${1#--section=}
      shift
      ;;
    -h|--help)
      echo "$USAGE"
      exit 0
      ;;
    *)
      echo "$USAGE" >&2
      exit 2
      ;;
  esac
done

SUITES=(core discovery mock mesh resilience)
SUITE_CORE=(sec_chart_crd sec_inj_proxy sec_ha_failopen sec_mesh_marks sec_tls sec_monitoring_reinstall sec_mwc_03 sec_mtc_09 sec_vm_18 sec_trc_06)
SUITE_DISCOVERY=(sec_discovery_ctl sec_ui_egress)
SUITE_MOCK=(sec_grpc sec_mock_load)
SUITE_MESH=(sec_mesh_lb sec_retries sec_gateway_routes)
SUITE_RESILIENCE=(sec_resilience sec_failure_modes sec_prod_valkey_ha)

ALL_SECTIONS=("${SUITE_CORE[@]}" "${SUITE_DISCOVERY[@]}" "${SUITE_MOCK[@]}" "${SUITE_MESH[@]}" "${SUITE_RESILIENCE[@]}")

if (( LIST_SUITES == 1 )); then
  printf '%s\n' "${SUITES[@]}"
  exit 0
fi

if (( LIST_SECTIONS == 1 )); then
  printf '%s\n' "${ALL_SECTIONS[@]}"
  exit 0
fi

if [[ -n $E2E_SECTION ]]; then
  section_valid=0
  for sec in "${ALL_SECTIONS[@]}"; do
    if [[ $sec == "$E2E_SECTION" ]]; then
      section_valid=1
      break
    fi
  done
  if (( section_valid == 0 )); then
    echo "unknown E2E_SECTION: $E2E_SECTION (run --list-sections to see valid names)" >&2
    exit 2
  fi
fi

case "$E2E_SUITE" in
  all|core|discovery|mock|mesh|resilience) ;;
  *)
    echo "unknown E2E_SUITE: $E2E_SUITE (expected: all, core, discovery, mock, mesh, resilience)" >&2
    exit 2
    ;;
esac


TAG=${TAG:-e2e-$(git rev-parse --short HEAD 2>/dev/null || echo local)-$$}
IMAGE=${IMAGE:-ghcr.io/thaliph/mimic:$TAG}
INIT_IMAGE=${INIT_IMAGE:-ghcr.io/thaliph/mimic-init:$TAG}
CLUSTER=${CLUSTER:-mimic-e2e}
NS=mimic-system
RELEASE=mimic
# Application image for the scenarios: Python with a shell. Pinned in images/Dockerfile (#273).
PY=$(scripts/pinned-image.sh e2e-app)
PY_SLIM=$(scripts/pinned-image.sh e2e-python)
gw_version=v1.7.0
gw_sha256=4e2602c4cbe1afbc394d86f4ac6522e1a5263b01133bba1e40a6d1a549e753a1
DERIVED_PYTHON=0
KEEP_CLUSTER=${KEEP_CLUSTER:-$([[ -n ${CI:-} ]] && echo 0 || echo 1)}
BUILT=0
PIDS=()
DERIVED=()
WORK=""

# found <grep args>: 0 on a match, 1 on none; an error of grep (status 2: unreadable file, bad
# pattern) stops the script instead of reading as "no match". The arguments are not printed.
found() {
  local status=0
  grep "$@" >/dev/null || status=$?
  if (( status > 1 )); then
    echo "FAIL grep exited with status $status" >&2
    exit 1
  fi
  return "$status"
}

# kill_tree <pid>: the process and everything it started.
kill_tree() {
  local children child
  children=$(pgrep -P "$1" 2>/dev/null || true)
  kill "$1" 2>/dev/null || true
  for child in $children; do kill_tree "$child"; done
}
log() { printf '\n== %s\n' "$*"; }
fail() {
  echo "FAIL $*" >&2
  kubectl -n "$NS" get pods -o wide >&2 || true
  kubectl -n "$NS" logs deploy/$RELEASE-controller --tail=50 >&2 || true
  kubectl get events -A --sort-by=.lastTimestamp 2>/dev/null | tail -15 >&2 || true
  exit 1
}
cleanup() {
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  # msh_28 failed (or ended) with its namespaces and the Gateway API CRDs in the cluster: they are only its own.
  if [[ -n ${MSH_28_CLEANUP:-} ]]; then
    kubectl delete namespace msh-28-a msh-28-b --ignore-not-found --wait=false >/dev/null 2>&1 || true
    # Only the CRDs this run installed: a cluster that had them keeps them.
    [[ -z ${MSH_28_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${MSH_41_CLEANUP:-} ]]; then
    kubectl delete namespace msh-41 msh-41-out --ignore-not-found --wait=false >/dev/null 2>&1 || true
    # The controller may be scaled to 0 by the section: back to what the chart says.
    kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="${controller_replicas:-2}" >/dev/null 2>&1 || true
  fi
  if [[ -n ${MSH_55_CLEANUP:-} ]]; then
    kubectl delete namespace msh-55 msh-55-out --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${MSH_70_CLEANUP:-} ]]; then
    kubectl delete namespace msh-70 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${MSH_75_CLEANUP:-} ]]; then
    kubectl delete namespace msh-75 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${MSH_87_CLEANUP:-} ]]; then
    kubectl delete namespace msh-87 --ignore-not-found --wait=false >/dev/null 2>&1 || true
    # The controller may be scaled to 0 by the section: back to what the chart says.
    kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="${controller_replicas:-2}" >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTY_21_CLEANUP:-} ]]; then
    kubectl delete namespace rty-21 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTY_39_CLEANUP:-} ]]; then
    kubectl delete namespace rty-39 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTY_56_CLEANUP:-} ]]; then
    kubectl delete namespace rty-56 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTY_22_CLEANUP:-} ]]; then
    kubectl delete namespace rty-22 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTE_21_CLEANUP:-} ]]; then
    kubectl delete namespace rte-21 rte-21-b --ignore-not-found --wait=false >/dev/null 2>&1 || true
    # Only the CRDs this run installed: a cluster that had them keeps them.
    [[ -z ${RTE_21_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTE_93_CLEANUP:-} ]]; then
    kubectl delete namespace rte-93 --ignore-not-found --wait=false >/dev/null 2>&1 || true
    [[ -z ${RTE_93_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTE_71_CLEANUP:-} ]]; then
    kubectl delete namespace rte-71 --ignore-not-found --wait=false >/dev/null 2>&1 || true
    [[ -z ${RTE_71_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${CBR_32_CLEANUP:-} ]]; then
    kubectl delete namespace cbr-32 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${FLT_27_CLEANUP:-} ]]; then
    kubectl delete namespace flt-27 flt-27-b --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${ADM_31_CLEANUP:-} ]]; then
    kubectl delete namespace adm-31 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${RTE_55_CLEANUP:-} ]]; then
    kubectl delete namespace rte-55 --ignore-not-found --wait=false >/dev/null 2>&1 || true
    [[ -z ${RTE_55_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${HA_05_CLEANUP:-} ]]; then
    # Only on the cluster of this run (#634).
    if e2e_on_cluster; then
      kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="${ha_replicas:-2}" >/dev/null 2>&1 || true
      kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null 2>&1 || true
      kubectl delete namespace ha-05 ha-05-p --ignore-not-found --wait=false >/dev/null 2>&1 || true
    else
      echo "FAIL the current context is not kind-$CLUSTER: the restore of ha_05 is skipped" >&2
    fi
  fi
  if [[ -n ${HA_06_CLEANUP:-} ]]; then
    # mimic-injector may point at the tarpit: back to the recorded services, on the cluster of this run only.
    if e2e_on_cluster; then
      if [[ -s ${ha_06_services:-} ]]; then
        kubectl patch mutatingwebhookconfiguration $RELEASE-injector --type=json \
          -p "$(jq -c '[to_entries[] | {op: "replace", path: "/webhooks/\(.key)/clientConfig/service", value: .value}]' "$ha_06_services")" >/dev/null 2>&1 || true
      fi
      kubectl delete namespace ha-06 ha-06-t --ignore-not-found --wait=false >/dev/null 2>&1 || true
    else
      echo "FAIL the current context is not kind-$CLUSTER: the restore of ha_06 is skipped" >&2
    fi
  fi
  if [[ -n ${MTL_36_CLEANUP:-} ]]; then
    kubectl delete namespace mtl-36 mtl-36-on mtl-59 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${HA_08_CLEANUP:-} ]]; then
    kubectl delete namespace ha-08 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${HA_14_CLEANUP:-} ]]; then
    kubectl delete namespace ha-14 --ignore-not-found --wait=false >/dev/null 2>&1 || true
    kubectl -n "$NS" delete pod ha-14-probe --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${MWC_03_CLEANUP:-} ]]; then
    kubectl delete namespace mwc-03 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${VM_18_CLEANUP:-} ]]; then
    kubectl delete namespace vm-18 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${MTC_09_CLEANUP:-} ]]; then
    kubectl delete namespace mtc-09 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${TRC_06_CLEANUP:-} ]]; then
    kubectl delete namespace trc-06 --ignore-not-found --wait=false >/dev/null 2>&1 || true
  fi
  if [[ -n ${HA_07_CLEANUP:-} ]]; then
    if e2e_on_cluster; then
      kubectl -n "$NS" scale statefulset/$RELEASE-valkey --replicas=1 >/dev/null 2>&1 || true
      kubectl -n "$NS" rollout status statefulset/$RELEASE-valkey --timeout=3m >/dev/null 2>&1 || true
      kubectl delete namespace ha-07 --ignore-not-found --wait=false >/dev/null 2>&1 || true
    else
      echo "FAIL the current context is not kind-$CLUSTER: the restore of ha_07 is skipped" >&2
    fi
  fi
  if [[ -n ${FMM_02_CLEANUP:-} ]]; then
    # The controller may be at 0 and mimic-injector deleted: back to what the release says (the runbook's restore).
    # Only on the cluster of this run: another context means no restore (#634).
    if e2e_on_cluster; then
      kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="${fmm_replicas:-2}" >/dev/null 2>&1 || true
      if ! kubectl get mutatingwebhookconfiguration $RELEASE-injector >/dev/null 2>&1; then
        helm upgrade $RELEASE deploy/helm/mimic -n "$NS" --reuse-values --wait --timeout 4m >/dev/null 2>&1 || true
      fi
      kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null 2>&1 || true
      kubectl delete namespace fmm-02-a fmm-02-b fmm-02-p --ignore-not-found --wait=false >/dev/null 2>&1 || true
    else
      echo "FAIL the current context is not kind-$CLUSTER: the restore of fmm_02 is skipped" >&2
    fi
  fi
  if [[ -n ${FMM_03_CLEANUP:-} ]]; then
    # Valkey and the controller Ready again, whatever the section did to them.
    if e2e_on_cluster; then
      kubectl -n "$NS" rollout status statefulset/$RELEASE-valkey --timeout=3m >/dev/null 2>&1 || true
      kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null 2>&1 || true
      kubectl delete namespace fmm-03 fmm-03-users --ignore-not-found --wait=false >/dev/null 2>&1 || true
    else
      echo "FAIL the current context is not kind-$CLUSTER: the restore of fmm_03 is skipped" >&2
    fi
  fi
  [[ $BUILT == 1 ]] && docker rmi "$IMAGE" "$INIT_IMAGE" >/dev/null 2>&1 || true
  for image in "${DERIVED[@]}"; do docker rmi "$image" >/dev/null 2>&1 || true; done
  [[ -z ${CHROME:-} ]] || docker rm -f "$CHROME" >/dev/null 2>&1 || true
  [[ -z $WORK ]] || rm -rf "$WORK"
  [[ $KEEP_CLUSTER == 1 ]] || kind delete cluster --name "$CLUSTER"
  e2e_kubeconfig_cleanup
}
trap cleanup EXIT

CHART_DIRTY=0
install() {
  # The injector must use the images under test too: otherwise injected pods pull the chart's default
  # mimic-init tag from the registry. Extra arguments are further helm flags. INSTALL_CHART: another chart directory.
  if (( $# > 0 )) || [[ -n ${INSTALL_CHART:-} ]]; then
    CHART_DIRTY=1
  else
    CHART_DIRTY=0
  fi
  helm upgrade --install "$RELEASE" "${INSTALL_CHART:-deploy/helm/mimic}" -n "$NS" \
    --set image.repository="$repo" --set image.tag="$tag" --set image.pullPolicy=Never \
    --set inject.initImage.repository="$init_repo" --set inject.initImage.tag="$init_tag" \
    "$@" --wait --timeout 4m && wait_for 60 controller_settled "$NS"
}

ensure_baseline_chart() {
  if [[ ${CHART_DIRTY:-0} == 1 ]]; then
    install >/dev/null
    kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m >/dev/null
    admin_forward
    ui_forward
  fi
}

# admin_forward: (re)starts the port-forward to the controller's admin port on localhost:18081.
admin_forward() {
  if [[ -n ${ADMIN_PF:-} ]]; then kill "$ADMIN_PF" 2>/dev/null || true; wait "$ADMIN_PF" 2>/dev/null || true; fi
  kubectl -n "$NS" port-forward svc/$RELEASE-controller 18081:8081 >/dev/null 2>&1 &
  ADMIN_PF=$!
  PIDS+=("$ADMIN_PF")
  for _ in $(seq 30); do curl -fs localhost:18081/healthz >/dev/null && return 0; sleep 1; done
  fail "admin port-forward to the controller"
}

# ns_fresh <namespace> [key=value...]: the namespace recreated with the given labels.
ns_fresh() {
  kubectl delete namespace "$1" --ignore-not-found --wait=true --timeout=2m >/dev/null
  # The kept cluster's Valkey outlives the namespace: drop what an earlier run stored for its
  # deployments, or merged counts (ctl_20) add up across runs. No Valkey yet: nothing to drop.
  kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- sh -c \
    'valkey-cli --raw --scan --pattern "mimic:v1:{$0/*" | xargs -r valkey-cli DEL' "$1" \
    >/dev/null 2>&1 || true
  kubectl create namespace "$1" >/dev/null
  if [[ $# -gt 1 ]]; then kubectl label namespace "$1" "${@:2}" >/dev/null; fi
}

# secret_key <key>: the base64 value of a key of the webhook Secret.
secret_key() { kubectl -n "$NS" get secret $RELEASE-webhook-tls -o jsonpath="{.data.$1}"; }

# serving_fp <pod>: SHA-256 fingerprint of the certificate the pod serves on its webhook port.
serving_fp() {
  local port=$((28000 + RANDOM % 1000)) fp="" pf
  kubectl -n "$NS" port-forward "$1" "$port:8443" >/dev/null 2>&1 &
  pf=$!
  for _ in $(seq 30); do
    fp=$(openssl s_client -connect "127.0.0.1:$port" -servername "$RELEASE-controller.$NS.svc" </dev/null 2>/dev/null \
      | openssl x509 -noout -fingerprint -sha256 2>/dev/null) || true
    [[ -n $fp ]] && break
    sleep 1
  done
  kill "$pf" 2>/dev/null || true
  wait "$pf" 2>/dev/null || true
  printf '%s\n' "$fp"
}

# wait_controller_pods <n>: waits until exactly <n> controller pods exist (terminating ones are gone).
wait_controller_pods() {
  for _ in $(seq 120); do
    [[ $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o name | wc -l) == "$1" ]] && return 0
    sleep 1
  done
  fail "inj_11: controller pods did not settle at $1"
}

# can <yes|no> <description> <verb and resource...>: `kubectl auth can-i` as the controller account.
can() {
  local want=$1 desc=$2 got
  shift 2
  got=$(kubectl auth can-i --as="$sa" "$@" 2>/dev/null) || true
  [[ $got == "$want" ]] || fail "${CAN_ID:-inj_12}: $desc (want $want, got '$got')"
}

accepted() { local desc=$1; shift; "$@" >/dev/null 2>&1 || fail "inj_12: $desc was rejected"; }

denied() { local desc=$1; shift; if "$@" >/dev/null 2>&1; then fail "inj_12: $desc was accepted"; fi; }

# The CRD: spec.deployment is required, DNS-1123, immutable; spec.mode defaults to none (M0).
workload() {
  printf 'apiVersion: mimic.platform.io/v1alpha1\nkind: MimicWorkload\nmetadata: {name: %s, namespace: default}\n%s\n' "$1" "$2" \
    | kubectl apply -f - >/dev/null
}

mimicconfig() {
  printf 'apiVersion: mimic.platform.io/v1alpha1\nkind: MimicConfig\nmetadata: {name: %s, namespace: default}\nspec:\n%s\n' "$1" "$2" \
    | kubectl apply -f - >/dev/null
}

jp() { kubectl -n "$1" get pod "$2" -o jsonpath="$3"; }

# deploy_sleeper <namespace> <name> [pod label]: a Deployment of one sleeping Python container.
deploy_sleeper() {
  local labels="app: $2"
  if [[ -n ${3:-} ]]; then labels="$labels, $3"; fi
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $2, namespace: $1}
spec:
  replicas: 1
  selector: {matchLabels: {app: $2}}
  template:
    metadata: {labels: {$labels}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [sleep, "3600"]
YAML
}

# has_mimic <namespace> <label selector>: a pod matched carries a mimic.platform.io annotation.
has_mimic() {
  local annotations
  annotations=$(kubectl -n "$1" get pods -l "$2" -o jsonpath='{.items[*].metadata.annotations}')
  [[ $annotations == *'"mimic.platform.io/injected"'* || $annotations == *'"mimic.platform.io/skipped"'* ]]
}

# ha_wait <seconds> <command...>: the command succeeds within the time, polled once a second (a clock, not a count).
ha_wait() {
  local end=$((SECONDS + $1))
  shift
  while ! "$@" 2>/dev/null; do
    (( SECONDS < end )) || return 1
    sleep 1
  done
}

# ha_injected <namespace> <pod>: a mimic-sidecar init container and the injected annotation.
ha_injected() {
  [[ $(jp "$1" "$2" '{.spec.initContainers[*].name}') == *mimic-sidecar* && $(jp "$1" "$2" '{.metadata.annotations}') == *mimic.platform.io/injected* ]]
}

# ha_metric <controller pod> <exact series>: its value, through a port-forward of the admin port; empty when unreadable.
ha_metric() {
  local port=$((29000 + RANDOM % 1000)) pf v=""
  kubectl -n "$NS" port-forward "pod/$1" "$port:8081" >/dev/null 2>&1 &
  pf=$!
  for _ in $(seq 20); do
    v=$(curl -fs --max-time 2 "localhost:$port/metrics" | awk -v s="$2" '$1 == s { print $2; exit }') && [[ -n $v ]] && break
    sleep 0.5
  done
  kill "$pf" 2>/dev/null || true
  wait "$pf" 2>/dev/null || true
  echo "$v"
}

# ha_valkey_up <controller pod>: the controller pod's mimic_valkey_up, through a port-forward of its admin port.
ha_valkey_up() { ha_metric "$1" mimic_valkey_up; }

# ha_all_up <0|1>: mimic_valkey_up of every controller pod is <0|1>.
ha_all_up() {
  local p
  for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o jsonpath='{.items[*].metadata.name}'); do
    [[ $(ha_valkey_up "$p") == "$1" ]] || return 1
  done
}

# port-forward, so the peer is loopback (as for /discovery). Empty when the request fails.
sidecar_get() {
  local port=$((29000 + RANDOM % 1000)) pf out=""
  kubectl -n "$1" port-forward "$2" "$port:15100" >/dev/null 2>&1 &
  pf=$!
  for _ in $(seq 20); do
    out=$(curl -fs "localhost:$port$3") && break
    sleep 0.5
  done
  kill "$pf" 2>/dev/null || true
  wait "$pf" 2>/dev/null || true
  printf '%s\n' "$out"
}

# port-forward so that the check does not depend on the application image.
sidecar_metrics() { sidecar_get "$1" "$2" /metrics; }

# tls_line <namespace> <pod> <jq boolean>: waits up to 15 s until a sidecar log line matches.
tls_line() {
  for _ in $(seq 15); do
    if kubectl -n "$1" logs "$2" -c mimic-sidecar | jq -R -e "fromjson? | select($3)" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
  done
  return 1
}

# tls_count <namespace> <pod> <jq boolean>: how many sidecar log lines match.
tls_count() {
  kubectl -n "$1" logs "$2" -c mimic-sidecar | jq -R -r "fromjson? | select($3) | 1" | wc -l | tr -d ' '
}

# e2e_until <id> <timeout seconds> <description> <command...>: polls the command once a second, else fails "<id>: <description>".
e2e_until() {
  local id=$1 limit=$2 desc=$3; shift 3
  for _ in $(seq "$limit"); do "$@" && return 0; sleep 1; done
  fail "$id: $desc"
}

# issue <name> <ca name> <dns name>: a server certificate for the name, signed by the CA in $WORK.
issue() {
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=$3" \
    -keyout "$WORK/$1.key" -out "$WORK/$1.csr" 2>/dev/null
  printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:%s\n' "$3" \
    > "$WORK/$1.ext"
  openssl x509 -req -in "$WORK/$1.csr" -CA "$WORK/$2.crt" -CAkey "$WORK/$2.key" -CAcreateserial \
    -days 30 -extfile "$WORK/$1.ext" -out "$WORK/$1.crt" 2>/dev/null
}

# Node does not read the system store: its ENV names the CA file too (NODE_EXTRA_CA_CERTS). mimic's
# sidecar takes an image's system store as upstream roots, but not NODE_EXTRA_CA_CERTS (spec §7.1).
derive() {
  local dir="$WORK/img-$1" tag="mimic-e2e-$1:$TAG"
  mkdir -p "$dir"
  cp "$WORK/e2e-ca.crt" "$dir/mimic-e2e-ca.crt"
  {
    printf 'FROM %s\nUSER root\n' "$2"
    printf 'COPY mimic-e2e-ca.crt /usr/local/share/ca-certificates/mimic-e2e.crt\n'
    if [[ -n ${5:-} ]]; then
      cp "$5" "$dir/requirements.txt"
      printf 'COPY requirements.txt /tmp/requirements.txt\n'
    fi
    [[ -z ${3:-} ]] || printf 'RUN %s\n' "$3"
    [[ -z ${4:-} ]] || printf 'ENV %s\n' "$4"
  } > "$dir/Dockerfile"
  docker build -q -t "$tag" "$dir" >/dev/null || fail "tls_25: cannot build $tag"
  DERIVED+=("$tag")
  kind load docker-image --name "$CLUSTER" "$tag" >/dev/null
}

# endpoints <report file>: the endpoints of a /discovery report (spec §6) as a JSON array.
endpoints() {
  if [[ ! -s $WORK/endpoints.jq ]]; then
    cat > "$WORK/endpoints.jq" <<'JQ'
def sanitize: ascii_downcase | gsub("[^a-z0-9]"; "_");
def walk_node($node; $prefix; $depth; $lit):
  ( ($node.endpoints // {}) | to_entries[]
    | {method: .key, template: (if $prefix == "" then "/" else $prefix end), stats: .value} ),
  ( ($node.literals // {}) | to_entries[]
    | walk_node(.value; "\($prefix)/\(.key)"; $depth + 1; .key) ),
  ( $node.param // empty
    | walk_node(.; "\($prefix)/{\(if ($lit // "") != "" then ($lit | sanitize) + "_id" else "param\($depth + 1)" end)}"; $depth + 1; null) );
[ .scopes | to_entries[] | .key as $direction | .value | to_entries[] | .key as $port | .value.root
  | walk_node(.; ""; 0; null) | {direction: $direction, port: $port, method, template, stats} ]
JQ
  fi
  jq -c -f "$WORK/endpoints.jq" "$1"
}

# ui_forward: (re)starts the port-forward to the read API (MIMIC_UI_ADDR, loopback in the pod) of a controller
# pod on localhost:18082. A forward goes to one pod, not to a Service, so it follows the pod it was given.
ui_forward() {
  local pod
  if [[ -n ${UI_PF:-} ]]; then kill "$UI_PF" 2>/dev/null || true; wait "$UI_PF" 2>/dev/null || true; fi
  pod=$(live_pods "$NS" app.kubernetes.io/name=mimic-controller | awk 'NR == 1')
  [[ -n $pod ]] || fail "ctl_20: no controller pod to forward to"
  kubectl -n "$NS" port-forward "pod/$pod" 18082:8080 >/dev/null 2>&1 &
  UI_PF=$!
  PIDS+=("$UI_PF")
  for _ in $(seq 30); do curl -fs localhost:18082/v1/workloads >/dev/null && return 0; sleep 1; done
  fail "ctl_20: port-forward to the read API of $pod"
}

ensure_e2e_cas() {
  if [[ -s $WORK/e2e-ca.crt && -s $WORK/e2e-ca.key && -s $WORK/untrusted-ca.crt && -s $WORK/untrusted-ca.key ]]; then
    return 0
  fi
  local ca
  for ca in "e2e-ca|mimic e2e test CA" "untrusted-ca|mimic untrusted test CA"; do
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
      -keyout "$WORK/${ca%%|*}.key" -out "$WORK/${ca%%|*}.crt" -subj "/CN=${ca#*|}" \
      -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null \
      || fail "ensure_e2e_cas: cannot create the CA ${ca%%|*}"
  done
}

ensure_derived_python() {
  (( DERIVED_PYTHON == 0 )) || return 0
  ensure_e2e_cas
  derive python "$PY_SLIM" 'update-ca-certificates && pip install --no-cache-dir requests==2.32.5'
  DERIVED_PYTHON=1
}

ensure_gateway_crds() {
  [[ -s $WORK/gateway-standard.yaml ]] && return 0
  curl -fsSL --max-time 120 -o "$WORK/gateway-standard.yaml" \
    "https://github.com/kubernetes-sigs/gateway-api/releases/download/$gw_version/standard-install.yaml" \
    || fail "ensure_gateway_crds: cannot download the Gateway API $gw_version standard CRDs"
  [[ $(sha256sum "$WORK/gateway-standard.yaml" | cut -d' ' -f1) == "$gw_sha256" ]] \
    || fail "ensure_gateway_crds: the Gateway API standard CRDs do not match the pinned digest"
}

# rty_metric_sum <namespace> <pod> <series> [fragment]: the sum of the series of the pod's sidecar whose labels hold the
# fragment (any, by default); 0 when there is none.
rty_metric_sum() {
  # A series without labels is printed `name value` (prometheus-client 0.26), with labels `name{...} value`.
  # An empty scrape (a port-forward that failed under load, #515) is retried, never read as 0.
  local text i
  for i in 1 2 3; do text=$(sidecar_metrics "$1" "$2"); [[ -n $text ]] && break; sleep 2; done
  [[ -n $text ]] || fail "rty_metric_sum: the metrics of $1/$2 stayed empty"
  printf '%s\n' "$text" | awk -v n="$3" -v f="${4:-}" '(index($0, n "{") == 1 || index($0, n " ") == 1) && (f == "" || index($0, f) > 0) { s += $NF } END { print s + 0 }'
}
# rty_metric <namespace> <pod> <series>: the value of a series without labels, empty when absent.
rty_metric() { sidecar_metrics "$1" "$2" | awk -v n="$3" '!found && index($0, n " ") == 1 { print $2; found = 1 }'; }
# rty_count <namespace> <app label>: the requests counted by the pods of an app (GET /__count on each, from inside it).
rty_count() {
  local pod n total=0
  for pod in $(kubectl -n "$1" get pods -l "app=$2" -o jsonpath='{.items[*].metadata.name}'); do
    n=$(kubectl -n "$1" exec "$pod" -c app -- python3 -c 'import urllib.request; print(urllib.request.urlopen("http://127.0.0.1:8080/__count").read().decode())') || return 1
    total=$((total + n))
  done
  echo "$total"
}

# valkey_dump: every value of the store as text, whatever the type of the key.
valkey_dump() {
  local key kind
  for key in $(kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw --scan --pattern 'mimic:v1:*'); do
    kind=$(kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw TYPE "$key")
    case $kind in
      string) kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw GET "$key" ;;
      hash) kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw HGETALL "$key" ;;
      *) kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw DUMP "$key" ;;
    esac
  done
}

# mtl_59_identities: each application has its own identity, also when all the pods use the service account `default`.
mtl_59_identities() {
  local d p want mode
  ns_fresh mtl-59 mimic.platform.io/inject=enabled
  for d in cart pay pay-canary; do
    kubectl -n mtl-59 apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $d}
spec:
  selector: {matchLabels: {app: $d}}
  template:
    metadata: {labels: {app: $d$([[ $d != pay-canary ]] || printf ', %s' "$MTL_36_KEY/application: pay")}}
    spec:
      terminationGracePeriodSeconds: 1
      containers: [{name: app, image: "$PY", command: [sleep, "3600"]}]
YAML
  done
  for d in cart pay pay-canary; do
    kubectl -n mtl-59 rollout status "deployment/$d" --timeout=3m >/dev/null || fail "mtl_59: $d is not ready"
    p=$(live_pods mtl-59 app=$d)
    want="spiffe://cluster.local/ns/mtl-59/app/${d%-canary}"
    tls_line mtl-59 "$p" ".message == \"mesh certificate loaded\" and .identity == \"$want\"" || fail "mtl_59: the pod of $d has no certificate of $want"
    # The mode is off: no pod waits for its certificate.
    mode=$(sidecar_get mtl-59 "$p" /readyz/mesh) && [[ $mode == ready ]] || fail "mtl_59: /readyz/mesh of $d answers: $mode"
  done
  [[ $(kubectl -n mtl-59 get serviceaccounts -o jsonpath='{.items[*].metadata.name}') == default ]] || fail "mtl_59: mimic changed the service accounts"
  kubectl delete namespace mtl-59 --wait=false >/dev/null
  echo "mtl_59: three Deployments with one service account have the identities of two applications"
}

# ensure_disc_22_apps: creates disc-22 (users, MimicWorkload users-a/users-b) and disc-22-client (client) when sec_mock_load runs without sec_discovery_ctl.
ensure_disc_22_apps() {
  if kubectl -n disc-22 get deploy/users >/dev/null 2>&1 \
    && kubectl -n disc-22 get mimicworkload users-a >/dev/null 2>&1 \
    && kubectl -n disc-22-client get pod/client >/dev/null 2>&1; then
    return 0
  fi
  ns_fresh disc-22-client
  ns_fresh disc-22 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: users-a, namespace: disc-22}
spec: {deployment: users, mode: discovery, discovery: {redact: [x-tenant-key, pin]}}
---
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: users-b, namespace: disc-22}
spec: {deployment: users, mode: discovery, discovery: {redact: [pin, badge]}}
YAML
  sleep 5
  for ns in disc-22 disc-22-client; do
    kubectl -n "$ns" create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
  done
  kubectl -n disc-22 apply -f scripts/e2e/apps/users.yaml >/dev/null
  kubectl -n disc-22-client apply -f scripts/e2e/apps/front.yaml >/dev/null
  kubectl -n disc-22 rollout status deploy/users --timeout=3m \
    || { kubectl -n disc-22 describe pods -l app=users >&2 || true; fail "mck_19: deployment users did not roll out"; }
  kubectl -n disc-22-client wait --for=condition=Ready pod/client --timeout=180s >/dev/null || fail "mck_19: client pod not Ready"
}

e2e_bootstrap() {
WORK=$(mktemp -d)
bash scripts/e2e/test_lib.sh >/dev/null
e2e_cluster_up
server=$(kubectl version -o json | sed -n 's/.*"gitVersion": "v\([0-9]*\.[0-9]*\).*/\1/p' | tail -1)
log "kubernetes $server"

e2e_load_images

log "fnd_08: namespace enforces Pod Security restricted"
kubectl create namespace "$NS" --dry-run=client -o yaml | kubectl apply -f -
kubectl label --overwrite namespace "$NS" \
  pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/warn=restricted

repo=${IMAGE%:*}; tag=${IMAGE##*:}
init_repo=${INIT_IMAGE%:*}; init_tag=${INIT_IMAGE##*:}


log "fnd_09: helm install"
install || fail "fnd_09: helm install"
kubectl -n "$NS" rollout status statefulset/$RELEASE-valkey --timeout=2m
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m

log "fnd_09: controller readyz and metrics through a port-forward"
admin_forward
[[ $(curl -s -o /dev/null -w '%{http_code}' localhost:18081/readyz) == 200 ]] || fail "fnd_09: /readyz not 200"
curl -fs localhost:18081/metrics | grep '^mimic_build_info{component="controller",version="' >/dev/null \
  || fail "fnd_09: mimic_build_info missing"
ui_forward

# The chart defaults (the install above sets no replica count) and the controller NetworkPolicy. Admission
# under the policy is exercised by every injection check below, which runs after this install.
}

sec_chart_crd() {
log "inj_23: chart defaults: 2 controller replicas, PodDisruptionBudget maxUnavailable 1, hostname anti-affinity, NetworkPolicy, CRD kept"
[[ $(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.replicas}') == 2 ]] \
  || fail "inj_23: the controller does not run 2 replicas by default"
[[ $(kubectl -n "$NS" get pdb $RELEASE-controller -o jsonpath='{.spec.maxUnavailable}') == 1 ]] \
  || fail "inj_23: the PodDisruptionBudget of the controller is not maxUnavailable 1"
[[ $(kubectl -n "$NS" get deploy $RELEASE-controller \
  -o jsonpath='{.spec.template.spec.affinity.podAntiAffinity.preferredDuringSchedulingIgnoredDuringExecution[0].podAffinityTerm.topologyKey}') == kubernetes.io/hostname ]] \
  || fail "inj_23: the controller has no preferred anti-affinity on kubernetes.io/hostname"
kubectl -n "$NS" get networkpolicy $RELEASE-controller >/dev/null 2>&1 || fail "inj_23: the controller NetworkPolicy is missing"
[[ $(kubectl get crd mimicworkloads.mimic.platform.io -o jsonpath='{.metadata.annotations.helm\.sh/resource-policy}') == keep ]] \
  || fail "inj_23: the CRD is not annotated helm.sh/resource-policy: keep"

log "fnd_08: Valkey refuses clients other than the controller"
password=$(kubectl -n "$NS" get secret $RELEASE-valkey -o jsonpath='{.data.password}' | base64 -d)
[[ ${#password} -ge 32 ]] || fail "fnd_08: generated password too short"
valkey_image=$(kubectl -n "$NS" get statefulset $RELEASE-valkey -o jsonpath='{.spec.template.spec.containers[0].image}')
# probe <namespace> <labels>: runs `valkey-cli ping` once and prints its output.
probe() {
  local name="probe-$RANDOM"
  kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: $name, namespace: $1, labels: {$2}}
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  securityContext: {runAsNonRoot: true, runAsUser: 999, seccompProfile: {type: RuntimeDefault}}
  containers:
    - name: probe
      image: $valkey_image
      command: [timeout, "5", valkey-cli, -h, $RELEASE-valkey.$NS, ping]
      env: [{name: REDISCLI_AUTH, value: "$password"}]
      securityContext: {allowPrivilegeEscalation: false, readOnlyRootFilesystem: true, capabilities: {drop: [ALL]}}
YAML
  kubectl -n "$1" wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$name" --timeout=60s >/dev/null 2>&1 \
    || kubectl -n "$1" wait --for=jsonpath='{.status.phase}'=Failed "pod/$name" --timeout=5s >/dev/null 2>&1 || true
  kubectl -n "$1" logs "$name" 2>/dev/null || true
  kubectl -n "$1" delete pod "$name" --wait=false >/dev/null
}
# Positive control: with the controller's labels the same probe gets through, so a refusal
# below is the NetworkPolicy and not a broken probe.
probe "$NS" "app.kubernetes.io/instance: $RELEASE, app.kubernetes.io/name: mimic-controller" | grep PONG >/dev/null \
  || fail "fnd_08: probe with the controller labels could not reach Valkey"
outside=$(probe default "app: probe")
if found PONG <<<"$outside"; then
  fail "fnd_08: a pod outside the controller reached Valkey"
fi

# CTL-19: maxmemory is 75 % of the memory limit of the Valkey container, and a full store refuses writes
# (noeviction) instead of evicting. valkey-cli inside the pod authenticates with REDISCLI_AUTH.
log "ctl-19: Valkey maxmemory is 75 % of its memory limit, maxmemory-policy noeviction"
mem_limit=$(kubectl -n "$NS" get statefulset $RELEASE-valkey -o jsonpath='{.spec.template.spec.containers[0].resources.limits.memory}')
mem_num=${mem_limit%%[!0-9]*}
mem_unit=${mem_limit:${#mem_num}}
case $mem_unit in
  "") mem_mult=1 ;;
  Ki) mem_mult=1024 ;;
  Mi) mem_mult=1048576 ;;
  Gi) mem_mult=1073741824 ;;
  *) fail "ctl-19: unsupported Valkey memory limit $mem_limit" ;;
esac
want_maxmemory=$((mem_num * mem_mult * 3 / 4))
# valkey_config <parameter>: prints the value of CONFIG GET for one parameter.
valkey_config() { kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw CONFIG GET "$1" | tail -n 1; }
[[ $(valkey_config maxmemory) == "$want_maxmemory" ]] \
  || fail "ctl-19: maxmemory is not 75 % of the limit $mem_limit ($want_maxmemory bytes)"
[[ $(valkey_config maxmemory-policy) == noeviction ]] || fail "ctl-19: maxmemory-policy is not noeviction"

log "fnd_08: the password survives an upgrade"
install || fail "fnd_08: helm upgrade"
after=$(kubectl -n "$NS" get secret $RELEASE-valkey -o jsonpath='{.data.password}' | base64 -d)
[[ $after == "$password" ]] || fail "fnd_08: password changed on upgrade"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
[[ $(curl -s -o /dev/null -w '%{http_code}' localhost:18081/readyz) == 200 ]] || fail "fnd_08: not ready after upgrade"




log "inj_11: the webhook certificate is created, served by both replicas, and kept on restart and upgrade"
ca_b64=$(secret_key 'ca\.crt'); tls_b64=$(secret_key 'tls\.crt')
[[ -n $ca_b64 && -n $tls_b64 ]] || fail "inj_11: the webhook Secret has no ca.crt or tls.crt"
# Captured first: under pipefail, `grep -q` exiting early can SIGPIPE openssl and fail the check.
san=$(printf '%s' "$tls_b64" | base64 -d | openssl x509 -noout -ext subjectAltName)
[[ $san == *"DNS:$RELEASE-controller.$NS.svc"* ]] || fail "inj_11: serving certificate lacks the service name in its SAN"
openssl verify -CAfile <(printf '%s' "$ca_b64" | base64 -d) <(printf '%s' "$tls_b64" | base64 -d) >/dev/null \
  || fail "inj_11: serving certificate is not signed by the CA in the Secret"
[[ $(kubectl get mutatingwebhookconfiguration $RELEASE-injector -o jsonpath='{.webhooks[0].clientConfig.caBundle}') == "$ca_b64" ]] \
  || fail "inj_11: caBundle is not the CA of the Secret"
admin_forward
curl -fs localhost:18081/metrics | grep '^mimic_webhook_certificate_expiry_timestamp_seconds' >/dev/null \
  || fail "inj_11: mimic_webhook_certificate_expiry_timestamp_seconds not exposed"
tls_fp=$(printf '%s' "$tls_b64" | base64 -d | openssl x509 -noout -fingerprint -sha256)
wait_controller_pods 2
served=0
for pod in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o name); do
  [[ $(serving_fp "$pod") == "$tls_fp" ]] || fail "inj_11: $pod does not serve the certificate of the Secret"
  served=$((served + 1))
done
[[ $served == 2 ]] || fail "inj_11: $served controller replicas served the certificate, want 2"

check_kept() {
  [[ $(secret_key 'ca\.crt') == "$ca_b64" && $(secret_key 'tls\.crt') == "$tls_b64" ]] \
    || fail "inj_11: $1 changed the certificate in the Secret"
  [[ $(kubectl get mutatingwebhookconfiguration $RELEASE-injector -o jsonpath='{.webhooks[0].clientConfig.caBundle}') == "$ca_b64" ]] \
    || fail "inj_11: $1 changed the caBundle"
}
# HA-15: pod creations in a loop during the restarts and the upgrade (server-side dry run: no pod is made). A bare pod
# that the webhook saw has the annotation mimic.platform.io/skipped; one that was admitted fail-open has none.
ns_fresh inj-11 mimic.platform.io/inject=enabled
wait_webhook_ready inj-11 || fail "ha_15: the injection webhook is not ready for inj-11"
kubectl proxy --port=18447 >/dev/null 2>&1 &
ha_15_proxy=$!
PIDS+=("$ha_15_proxy")
wait_for 30 curl -fs -o /dev/null localhost:18447/version || fail "ha_15: no kubectl proxy"
python3 - >"$WORK/ha15.counts" <<'PY' &
import http.client, json, signal, threading, time

body = json.dumps({"apiVersion": "v1", "kind": "Pod", "metadata": {"generateName": "p-"},
                   "spec": {"containers": [{"name": "c", "image": "example.invalid/x:1"}]}})
stopping = []
signal.signal(signal.SIGTERM, lambda *_: stopping.append(True))
kinds = []

def create():
    conn = http.client.HTTPConnection("127.0.0.1", 18447, timeout=10)
    while not stopping:
        try:
            conn.request("POST", "/api/v1/namespaces/inj-11/pods?dryRun=All", body, {"content-type": "application/json"})
            response = conn.getresponse()
            pod = json.loads(response.read())
            if response.status != 201:
                kinds.append("error")
            else:
                skipped = pod["metadata"].get("annotations", {}).get("mimic.platform.io/skipped")
                if skipped is None:
                    kinds.append("missed")
                elif skipped == "unavailable":
                    kinds.append("unavailable")
                else:
                    kinds.append("seen")
        except (OSError, http.client.HTTPException, ValueError):
            kinds.append("error")
            conn.close()
        time.sleep(0.02)

threads = [threading.Thread(target=create) for _ in range(4)]
for thread in threads:
    thread.start()
while not stopping:
    time.sleep(0.2)
for thread in threads:
    thread.join()
print(kinds.count("seen"), kinds.count("unavailable"), kinds.count("missed"), kinds.count("error"))
PY
ha_15_loop=$!
PIDS+=("$ha_15_loop")
sleep 2
kubectl -n "$NS" rollout restart deploy/$RELEASE-controller >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
wait_for 60 controller_settled "$NS" || fail "inj_11: a stopping controller pod did not go away"
check_kept "a restart"
install || fail "inj_11: helm upgrade"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
check_kept "a helm upgrade"
# The upgrade changes no pod: a second restart gives the loop two rolling updates.
kubectl -n "$NS" rollout restart deploy/$RELEASE-controller >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
wait_for 60 controller_settled "$NS" || fail "ha_15: a stopping controller pod did not go away"
wait_controller_pods 2
kill "$ha_15_loop"
wait "$ha_15_loop" || fail "ha_15: the loop of pod creations failed"
kill "$ha_15_proxy"
read -r ha_15_seen ha_15_unavailable ha_15_missed ha_15_errors <"$WORK/ha15.counts" || fail "ha_15: no counts from the loop"
if (( ha_15_missed != 0 || ha_15_seen < 100 )); then
  kubectl -n kube-system logs -l component=kube-apiserver --tail=500 2>/dev/null | grep 'failing open' || true
  fail "ha_15: of the pod creations during the restarts and the upgrade, $ha_15_missed had no webhook answer ($ha_15_seen answered, $ha_15_unavailable skipped unavailable, $ha_15_errors failed)"
fi
kubectl delete namespace inj-11 --wait=false >/dev/null
echo "ha_15: the webhook answered each of $ha_15_seen pod creations during two restarts and an upgrade ($ha_15_unavailable unavailable, $ha_15_errors failed)"
for pod in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o name); do
  [[ $(serving_fp "$pod") == "$tls_fp" ]] || fail "inj_11: $pod serves another certificate after the upgrade"
done

log "inj_12: the controller's RBAC, the CRD, the webhook fields and the ValidatingAdmissionPolicy hold"
sa="system:serviceaccount:$NS:$RELEASE-controller"
cfg=$RELEASE-injector
# accepted <description> <command...>: the command succeeds. denied: it fails.

can yes "list mimicworkloads" list mimicworkloads.mimic.platform.io -A
can yes "watch mimicworkloads" watch mimicworkloads.mimic.platform.io -A
can yes "get its webhook configuration" get mutatingwebhookconfigurations.admissionregistration.k8s.io/$cfg
can yes "list its webhook configuration" list mutatingwebhookconfigurations.admissionregistration.k8s.io/$cfg
can yes "watch its webhook configuration" watch mutatingwebhookconfigurations.admissionregistration.k8s.io/$cfg
can yes "patch its webhook configuration" patch mutatingwebhookconfigurations.admissionregistration.k8s.io/$cfg
CAN_ID=tls_24 can yes "create tokenreviews (sidecar API authentication)" create tokenreviews.authentication.k8s.io
can no "list all webhook configurations" list mutatingwebhookconfigurations.admissionregistration.k8s.io
can no "watch all webhook configurations" watch mutatingwebhookconfigurations.admissionregistration.k8s.io
can no "list another webhook configuration" list mutatingwebhookconfigurations.admissionregistration.k8s.io/some-other
can no "watch another webhook configuration" watch mutatingwebhookconfigurations.admissionregistration.k8s.io/some-other
can yes "get the webhook secret" get secret/$RELEASE-webhook-tls -n "$NS"
can yes "update the webhook secret" update secret/$RELEASE-webhook-tls -n "$NS"
can no "create secrets" create secrets -n "$NS"
can no "list secrets" list secrets -n "$NS"
can no "get the valkey secret" get secret/$RELEASE-valkey -n "$NS"
can no "get pods" get pods -n "$NS"
# MTL-49 (spec §7.13 "Pod cache"): the metadata of the pods, with no other verb, and nothing on their owners.
CAN_ID=mtl_49 can yes "list pods" list pods -A
CAN_ID=mtl_49 can yes "watch pods" watch pods -A
for verb in get create update patch delete; do CAN_ID=mtl_49 can no "$verb pods" "$verb" pods -A; done
for resource in serviceaccounts replicasets.apps statefulsets.apps rollouts.argoproj.io; do
  for verb in get list watch; do CAN_ID=mtl_49 can no "$verb $resource" "$verb" "$resource" -A; done
done
can no "patch another webhook configuration" patch mutatingwebhookconfigurations.admissionregistration.k8s.io/some-other
can no "get another webhook configuration" get mutatingwebhookconfigurations.admissionregistration.k8s.io/some-other
can no "create deployments" create deployments.apps -n "$NS"
can no "create subjectaccessreviews (only tokenreviews)" create subjectaccessreviews.authorization.k8s.io
# CTL-19: the status of a MimicWorkload and nothing else of it; no pods, no ReplicaSets.
CAN_ID=ctl_19 can yes "patch mimicworkloads/status" patch mimicworkloads.mimic.platform.io --subresource=status -A
CAN_ID=ctl_19 can no "update mimicworkloads" update mimicworkloads.mimic.platform.io -A
CAN_ID=ctl_19 can no "patch mimicworkloads" patch mimicworkloads.mimic.platform.io -A
CAN_ID=ctl_19 can no "get pods in every namespace" get pods -A
CAN_ID=ctl_19 can no "list replicasets" list replicasets.apps -A
# MWC-03 (#606): the ready replicas of a Deployment through its status, read only.
CAN_ID=mwc_03 can yes "get deployments/status" get deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "list deployments/status" list deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "watch deployments/status" watch deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "patch deployments/status" patch deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "update deployments/status" update deployments.apps --subresource=status -A

# The ValidatingAdmissionPolicy: as the controller account only caBundle may change.
orig_cb=$(kubectl get mutatingwebhookconfiguration $cfg -o jsonpath='{.webhooks[0].clientConfig.caBundle}')
cb_patch() {
  printf '[{"op":"replace","path":"/webhooks/0/clientConfig/caBundle","value":"%s"},{"op":"replace","path":"/webhooks/1/clientConfig/caBundle","value":"%s"},{"op":"replace","path":"/webhooks/2/clientConfig/caBundle","value":"%s"}]' "$1" "$1" "$1"
}
accepted "the controller changes caBundle" kubectl patch mutatingwebhookconfiguration $cfg --as="$sa" --type=json -p "$(cb_patch Y2E=)"
# Restore the CA the controller wrote, so the injection checks below keep working.
kubectl patch mutatingwebhookconfiguration $cfg --type=json -p "$(cb_patch "$orig_cb")" >/dev/null
denied "the controller changes failurePolicy" kubectl patch mutatingwebhookconfiguration $cfg --as="$sa" --type=json \
  -p '[{"op":"replace","path":"/webhooks/0/failurePolicy","value":"Fail"}]'
denied "the controller adds clientConfig.url" kubectl patch mutatingwebhookconfiguration $cfg --as="$sa" --type=json \
  -p '[{"op":"add","path":"/webhooks/2/clientConfig/url","value":"https://evil.example"}]'
denied "the controller adds a label" kubectl patch mutatingwebhookconfiguration $cfg --as="$sa" --type=merge \
  -p '{"metadata":{"labels":{"x":"y"}}}'
denied "the controller adds an annotation" kubectl patch mutatingwebhookconfiguration $cfg --as="$sa" --type=merge \
  -p '{"metadata":{"annotations":{"x":"y"}}}'
[[ $(kubectl get mutatingwebhookconfiguration $cfg -o jsonpath='{.webhooks[0].clientConfig.caBundle}') == "$orig_cb" ]] \
  || fail "inj_12: restoring the caBundle failed"

# CTL-19: the CRD has the status subresource and the printer columns of spec §7.4.
log "ctl_19: the CRD has the status subresource and the printer columns Mode, Endpoints, Pods, Last push, Mode pods, Applied"
crd_columns=$(kubectl get crd mimicworkloads.mimic.platform.io -o jsonpath='{range .spec.versions[0].additionalPrinterColumns[*]}{.name}{"|"}{end}')
[[ $crd_columns == 'Mode|Endpoints|Pods|Last push|Mode pods|Applied|' ]] || fail "ctl_19: printer columns are '$crd_columns'"
[[ $(kubectl get crd mimicworkloads.mimic.platform.io -o jsonpath='{.spec.versions[0].subresources.status}') == '{}' ]] \
  || fail "ctl_19: the CRD has no status subresource"

denied "a MimicWorkload without spec" workload t1 ""
denied "a MimicWorkload without spec.deployment" workload t2 "spec: {mode: mock}"
denied "a MimicWorkload with an invalid spec.deployment" workload t3 "spec: {deployment: Bad_Name}"
denied "a MimicWorkload with an invalid spec.mode" workload t4 "spec: {deployment: api, mode: nope}"
accepted "a valid MimicWorkload" workload t5 "spec: {deployment: api}"
[[ $(kubectl -n default get mimicworkload t5 -o jsonpath='{.spec.mode}') == none ]] \
  || fail "inj_12: spec.mode does not default to none"
accepted "a MimicWorkload with spec.mode none, discovery and mock" workload t6 "spec: {deployment: api, mode: discovery}"
accepted "a MimicWorkload with spec.mode none" workload t7 "spec: {deployment: api2, mode: none}"
kubectl -n default delete mimicworkload t6 t7 --ignore-not-found >/dev/null
denied "a change of spec.deployment" kubectl -n default patch mimicworkload t5 --type=merge -p '{"spec":{"deployment":"web"}}'
kubectl -n default delete mimicworkload t5 --ignore-not-found >/dev/null

# MSH-17 (#440): the MimicConfig CRD's schema and CEL rules, evaluated by the API server. Objects of this section only,
# in the default namespace, all deleted at its end.
log "msh_17: the MimicConfig CRD accepts a valid object and the API server refuses what the CEL rules and the schema forbid"
# mc_id: the criterion the next refusals and acceptances check.
mc_id=msh_17
mc_accepted() { local desc=$1; shift; mimicconfig "$@" 2>/dev/null || fail "$mc_id: $desc was rejected"; }
mc_denied() { local desc=$1; shift; if mimicconfig "$@" 2>/dev/null; then fail "$mc_id: $desc was accepted"; fi; }
mc_dep='  targetRefs: [{group: apps, kind: Deployment, name: cart}]'
mc_svc='  targetRefs: [{group: "", kind: Service, name: cart}]'
mc_refs() { # mc_refs <n>: a block of n Service targetRefs
  local i; printf '  targetRefs:\n'; for ((i = 0; i < $1; i++)); do printf '    - {group: "", kind: Service, name: s%d}\n' "$i"; done
}
mc_dests() { # mc_dests <n>: a block of n destinations
  local i; printf '  destinations:\n'; for ((i = 0; i < $1; i++)); do printf '    - {namespace: risk, name: s%d}\n' "$i"; done
}
mc_accepted "a valid MimicConfig with both target kinds" msh1 '  targetRefs:
    - {group: apps, kind: Deployment, name: cart}
    - {group: "", kind: Service, name: cart}
  destinations: [{namespace: risk, name: scoring}]
  mesh: {enabled: false}
  loadBalancer: {slowStart: 30s}'
[[ $(kubectl -n default get mimicconfig msh1 -o jsonpath='{.spec.mesh.enabled}') == false ]] || fail "msh_17: spec.mesh.enabled was not kept"
mc_accepted "a MimicConfig with mesh set and no enabled" msh2 "$mc_dep
  mesh: {}"
[[ $(kubectl -n default get mimicconfig msh2 -o jsonpath='{.spec.mesh.enabled}') == true ]] || fail "msh_17: spec.mesh.enabled does not default to true"
mc_accepted "a MimicConfig with 16 targetRefs" msh3 "$(mc_refs 16)"
mc_accepted "a MimicConfig with 256 destinations" msh4 "$mc_dep
$(mc_dests 256)"
mc_denied "a MimicConfig without targetRefs" msh-d1 '  mesh: {enabled: true}'
mc_denied "a MimicConfig with 0 targetRefs" msh-d2 '  targetRefs: []'
mc_denied "a MimicConfig with 17 targetRefs" msh-d3 "$(mc_refs 17)"
mc_denied "a targetRef with a namespace" msh-d4 '  targetRefs: [{group: apps, kind: Deployment, name: cart, namespace: other}]'
mc_denied "a targetRef with a namespace on a Service" msh-d5 '  targetRefs: [{group: "", kind: Service, name: cart, namespace: other}]'
mc_denied "a targetRef of kind StatefulSet" msh-d6 '  targetRefs: [{group: apps, kind: StatefulSet, name: cart}]'
mc_denied "a Service targetRef in group apps" msh-d7 '  targetRefs: [{group: apps, kind: Service, name: cart}]'
mc_denied "a Deployment targetRef in the core group" msh-d8 '  targetRefs: [{group: "", kind: Deployment, name: cart}]'
mc_denied "a targetRef without a name" msh-d9 '  targetRefs: [{group: apps, kind: Deployment}]'
mc_denied "257 destinations" msh-d10 "$mc_dep
$(mc_dests 257)"
mc_denied "destinations with only a Service target" msh-d11 "$mc_svc
  destinations: [{namespace: risk, name: scoring}]"
mc_denied "mesh with only a Service target" msh-d12 "$mc_svc
  mesh: {enabled: false}"
mc_denied "loadBalancer with only a Deployment target" msh-d13 "$mc_dep
  loadBalancer: {slowStart: 30s}"
mc_denied "a slowStart that is not a duration" msh-d14 "$mc_svc
  loadBalancer: {slowStart: soon}"
mc_denied "a slowStart over 3600s" msh-d17 "$mc_svc
  loadBalancer: {slowStart: 9999s}"
mc_denied "a targetRef with an empty namespace" msh-d18 '  targetRefs: [{group: apps, kind: Deployment, name: cart, namespace: ""}]'
mc_denied "a destination without a name" msh-d15 "$mc_dep
  destinations: [{namespace: risk}]"
mc_denied "a mesh.enabled that is not a boolean" msh-d16 "$mc_dep
  mesh: {enabled: maybe}"
# RTY-48 (#446): retries and retryBudget, bounds and target kinds.
mc_accepted "retries 0" rty-a1 "$mc_svc
  retries: 0"
mc_accepted "retries 10" rty-a2 "$mc_svc
  retries: 10"
mc_accepted "a retryBudget with percent only" rty-a3 "$mc_svc
  retryBudget: {percent: 100}"
mc_accepted "a retryBudget with minPerSecond only" rty-a4 "$mc_svc
  retryBudget: {minPerSecond: 1000}"
mc_accepted "a retryBudget with window only" rty-a5 "$mc_svc
  retryBudget: {window: 60s}"
mc_accepted "a retryBudget with window 1s" rty-a6 "$mc_svc
  retryBudget: {window: 1s}"
mc_accepted "an empty retryBudget" rty-a7 "$mc_svc
  retryBudget: {}"
mc_accepted "retries on a config with both target kinds" rty-a8 '  targetRefs:
    - {group: apps, kind: Deployment, name: cart}
    - {group: "", kind: Service, name: cart}
  retries: 2'
mc_denied_with() { # mc_denied_with <field> <desc> <name> <spec>: refused, and the error names <field>
  local field=$1 desc=$2 out; shift 2
  if out=$(mimicconfig "$@" 2>&1); then fail "$mc_id: $desc was accepted"; fi
  [[ $out == *"$field"* ]] || fail "$mc_id: the refusal of $desc does not name $field (got: $out)"
}
mc_denied_with retries "retries -1" rty-d1 "$mc_svc
  retries: -1"
mc_denied_with retries "retries 11" rty-d2 "$mc_svc
  retries: 11"
mc_denied_with retries 'retries "3"' rty-d3 "$mc_svc
  retries: \"3\""
mc_denied_with percent "percent 101" rty-d4 "$mc_svc
  retryBudget: {percent: 101}"
mc_denied_with minPerSecond "minPerSecond 1001" rty-d5 "$mc_svc
  retryBudget: {minPerSecond: 1001}"
mc_denied_with window "window 0s" rty-d6 "$mc_svc
  retryBudget: {window: 0s}"
mc_denied_with window "window 61s" rty-d7 "$mc_svc
  retryBudget: {window: 61s}"
mc_denied_with window "window 10 (no unit)" rty-d8 "$mc_svc
  retryBudget: {window: 10}"
mc_denied_with retries "retries with only a Deployment target" rty-d9 "$mc_dep
  retries: 3"
mc_denied_with retryBudget "retryBudget with only a Deployment target" rty-d10 "$mc_dep
  retryBudget: {percent: 10}"
# CRV-02 (#930): the durations with h, m and s, and their bounds.
log "crv_02: the durations of a MimicConfig accept h, m and s within their bounds"
mc_id=crv_02
mc_duration() { # mc_duration <field> <value>: the spec that sets one of the three durations, as a string
  case $1 in
    slowStart) printf '%s\n  loadBalancer: {slowStart: "%s"}' "$mc_svc" "$2" ;;
    window) printf '%s\n  retryBudget: {window: "%s"}' "$mc_svc" "$2" ;;
    baseEjectionTime) printf '%s\n  outlierDetection: {baseEjectionTime: "%s"}' "$mc_svc" "$2" ;;
  esac
}
for item in "slowStart 0s" "slowStart 30s" "slowStart 1m" "slowStart 1m30s" "slowStart 1h" "window 1m" "baseEjectionTime 5m"; do
  read -r field value <<<"$item"
  mc_accepted "$field $value" crv-a1 "$(mc_duration "$field" "$value")"
done
for item in "slowStart 1h1s" "window 0s" "window 61s" "baseEjectionTime 0s" "baseEjectionTime 5m1s"; do
  read -r field value <<<"$item"
  mc_denied_with "$field" "$field $value" crv-d1 "$(mc_duration "$field" "$value")"
done
for field in slowStart window baseEjectionTime; do
  for value in 500ms 1.5s -1s 30 "" 1s1s1s1s; do
    mc_denied_with "$field" "$field '$value'" crv-d1 "$(mc_duration "$field" "$value")"
  done
done
# FLT-05 (#452): faults, bounds and target kinds.
log "flt_05: the MimicConfig CRD accepts faults within their bounds and refuses each one out of them"
mc_id=flt_05
mc_faults() { # mc_faults <n>: a block of n aborts
  local i; printf '  faults:\n'; for ((i = 0; i < $1; i++)); do printf '    - {abort: {percent: 10, status: 503}}\n'; done
}
mc_accepted "16 faults" flt-a1 "$mc_svc
$(mc_faults 16)"
[[ $(kubectl -n default get mimicconfig flt-a1 -o jsonpath='{.spec.faults[*].abort.status}' | wc -w) == 16 ]] \
  || fail "flt_05: the 16 faults were not kept"
mc_accepted "a fault with only an abort of status 200" flt-a2 "$mc_svc
  faults: [{abort: {percent: 100, status: 200}}]"
mc_accepted "a fault with only an abort of status 599" flt-a3 "$mc_svc
  faults: [{abort: {percent: 0, status: 599}}]"
mc_accepted "a fault with only a delay of 1ms" flt-a4 "$mc_svc
  faults: [{delay: {percent: 100, fixed: 1ms}}]"
mc_accepted "a fault with only a delay of 60s" flt-a5 "$mc_svc
  faults: [{delay: {percent: 0, fixed: 60s}}]"
mc_denied_with spec.faults "17 faults" flt-d1 "$mc_svc
$(mc_faults 17)"
mc_denied_with "faults[] needs a delay or an abort" "a fault with neither a delay nor an abort" flt-d2 "$mc_svc
  faults: [{match: {path: {type: Exact, value: /checkout}}}]"
mc_denied_with "spec.faults[0].abort.percent" "an abort percent of 101" flt-d3 "$mc_svc
  faults: [{abort: {percent: 101, status: 503}}]"
mc_denied_with "spec.faults[0].delay.percent" "a delay percent of 101" flt-d4 "$mc_svc
  faults: [{delay: {percent: 101, fixed: 1s}}]"
mc_denied_with "spec.faults[0].abort.status" "status 600" flt-d5 "$mc_svc
  faults: [{abort: {percent: 10, status: 600}}]"
mc_denied_with "faults[].delay.fixed is 1ms to 60s" "fixed 0s" flt-d6 "$mc_svc
  faults: [{delay: {percent: 10, fixed: 0s}}]"
mc_denied_with "faults[].delay.fixed is 1ms to 60s" "fixed 61s" flt-d7 "$mc_svc
  faults: [{delay: {percent: 10, fixed: 61s}}]"
mc_denied_with "spec.faults[0].delay.fixed" "fixed 500 (no unit)" flt-d8 "$mc_svc
  faults: [{delay: {percent: 10, fixed: \"500\"}}]"
mc_denied_with "spec.faults[0].match.path.type" "a RegularExpression path" flt-d9 "$mc_svc
  faults: [{match: {path: {type: RegularExpression, value: /c.*}}, abort: {percent: 10, status: 503}}]"
mc_denied_with "faults fit a Service target only" "faults with only a Deployment target" flt-d10 "$mc_dep
  faults: [{abort: {percent: 10, status: 503}}]"
# ADM-13 (#453): admission, bounds, required fields and target kind.
log "adm_13: the MimicConfig CRD accepts admission within its bounds on a Deployment and refuses each one out of them"
mc_id=adm_13
mc_accepted "admission 1/1" adm-a1 "$mc_dep
  admission: {concurrency: 1, rps: 1}"
mc_accepted "admission 100000/1000000" adm-a2 "$mc_dep
  admission: {concurrency: 100000, rps: 1000000}"
[[ $(kubectl -n default get mimicconfig adm-a2 -o jsonpath='{.spec.admission.concurrency} {.spec.admission.rps}') == "100000 1000000" ]] \
  || fail "adm_13: the admission 100000/1000000 was not kept"
mc_accepted "admission on a config with both target kinds" adm-a3 '  targetRefs:
    - {group: apps, kind: Deployment, name: cart}
    - {group: "", kind: Service, name: cart}
  admission: {concurrency: 64, rps: 200}'
mc_denied_with spec.admission.concurrency "concurrency 0" adm-d1 "$mc_dep
  admission: {concurrency: 0, rps: 10}"
mc_denied_with spec.admission.concurrency "concurrency 100001" adm-d2 "$mc_dep
  admission: {concurrency: 100001, rps: 10}"
mc_denied_with spec.admission.concurrency "an admission without concurrency" adm-d3 "$mc_dep
  admission: {rps: 10}"
mc_denied_with spec.admission.rps "rps 0" adm-d4 "$mc_dep
  admission: {concurrency: 10, rps: 0}"
mc_denied_with spec.admission.rps "rps 1000001" adm-d5 "$mc_dep
  admission: {concurrency: 10, rps: 1000001}"
mc_denied_with spec.admission.rps "an admission without rps" adm-d6 "$mc_dep
  admission: {concurrency: 10}"
mc_denied_with "admission fits a Deployment target only" "admission with only a Service target" adm-d7 "$mc_svc
  admission: {concurrency: 10, rps: 10}"
mc_id=msh_17
kubectl -n default delete mimicconfig adm-a1 adm-a2 adm-a3 --ignore-not-found >/dev/null
kubectl -n default delete mimicconfig flt-a1 flt-a2 flt-a3 flt-a4 flt-a5 --ignore-not-found >/dev/null
kubectl -n default delete mimicconfig rty-a1 rty-a2 rty-a3 rty-a4 rty-a5 rty-a6 rty-a7 rty-a8 --ignore-not-found >/dev/null
kubectl -n default delete mimicconfig msh1 msh2 msh3 msh4 crv-a1 --ignore-not-found >/dev/null

# The webhook configuration: three webhooks, one per path, fail open (HA-01), 2 s, pods only, system namespaces excluded.
hooks=$(kubectl get mutatingwebhookconfiguration $cfg -o jsonpath='{range .webhooks[*]}{.failurePolicy} {.sideEffects} {.reinvocationPolicy} {.timeoutSeconds} {.rules[0].operations[*]} {.rules[0].resources[*]} {.clientConfig.service.path} {.clientConfig.service.port}{"\n"}{end}')
want_hooks=$(printf '%s\n' "Ignore None IfNeeded 2 CREATE pods /inject/namespace 8443" \
  "Ignore None IfNeeded 2 CREATE pods /inject/workload 8443" \
  "Ignore None IfNeeded 2 CREATE pods /inject/pod 8443" | sort)
[[ $(printf '%s\n' "$hooks" | sort) == "$want_hooks" ]] || fail "inj_12: webhook fields differ from spec §7.1 (got: $hooks)"
[[ $(kubectl get mutatingwebhookconfiguration $cfg -o jsonpath='{.webhooks[*].namespaceSelector}') == *kube-system* ]] \
  || fail "inj_12: kube-system is not excluded from injection"

}

sec_inj_proxy() {
log "inj_17: mimic-init installs the redirection rules in a pod network namespace"
# Privileged namespace: mimic-init needs NET_ADMIN and NET_RAW as UID 0 (spec §11). Checks that
# the nft-backed iptables-restore accepts the rules on this Kubernetes version.
kubectl create namespace inj-17 --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl label --overwrite namespace inj-17 pod-security.kubernetes.io/enforce=privileged >/dev/null
kubectl -n inj-17 delete pod mimic-init --ignore-not-found --wait=true >/dev/null
kubectl -n inj-17 apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: mimic-init}
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  containers:
    - name: init
      image: $INIT_IMAGE
      imagePullPolicy: Never
      securityContext:
        runAsUser: 0
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities: {drop: [ALL], add: [NET_ADMIN, NET_RAW]}
        seccompProfile: {type: RuntimeDefault}
YAML
kubectl -n inj-17 wait --for=jsonpath='{.status.phase}'=Succeeded pod/mimic-init --timeout=120s >/dev/null \
  || { kubectl -n inj-17 logs mimic-init >&2 || true; fail "inj_17: mimic-init did not exit 0"; }
kubectl -n inj-17 logs mimic-init | grep '"message":"redirection installed"' >/dev/null \
  || fail "inj_17: mimic-init did not log the installed redirection"

# Scenarios below use Deployments of the Python image. `pod` and `jp` read a pod's fields.

# tcp_count <namespace> <direction> <result>: the app pod's mimic_tcp_connections_total (sidecar_scrape).
tcp_count() {
  sidecar_scrape "$1" deploy/app \
    | awk -v want="mimic_tcp_connections_total{direction=\"$2\",result=\"$3\"}" 'index($0, want) == 1 { printf "%d\n", $2 }' \
    | tail -1
}
# wait_tcp_increase <namespace> <direction> <before>: polls until the ok counter exceeds <before>.
wait_tcp_increase() {
  local after=0
  for _ in $(seq 10); do
    after=$(tcp_count "$1" "$2" ok) || true
    after=${after:-0}
    (( after > $3 )) && return 0
    sleep 1
  done
  return 1
}


log "inj_13: an injected app rolls out Ready, carries traffic both ways and follows its readiness"
ns_fresh inj-13-up
ns_fresh inj-13 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
wait_webhook_ready inj-13 || fail "inj_13: the injection webhook is not ready for inj-13"
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: echo, namespace: inj-13-up}
spec:
  replicas: 1
  selector: {matchLabels: {app: echo}}
  template:
    metadata: {labels: {app: echo}}
    spec:
      containers:
        - name: echo
          image: $PY
          command: [sh, -c, "mkdir -p /www && touch /www/ok && exec python3 -m http.server 8080 -d /www"]
          ports: [{containerPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: echo, namespace: inj-13-up}
spec:
  selector: {app: echo}
  ports: [{port: 8080, targetPort: 8080}]
---
apiVersion: v1
kind: Pod
metadata: {name: client, namespace: inj-13-up, labels: {app: client}}
spec:
  containers:
    - name: client
      image: $PY
      command: [sleep, "3600"]
---
apiVersion: v1
kind: Service
metadata: {name: app, namespace: inj-13}
spec:
  selector: {app: app}
  ports: [{name: api, port: 8080, targetPort: api}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: app, namespace: inj-13}
spec:
  replicas: 1
  selector: {matchLabels: {app: app}}
  template:
    metadata: {labels: {app: app}}
    spec:
      terminationGracePeriodSeconds: 5
      initContainers:
        # Runs after mimic-sidecar has started, so its connection goes through the sidecar.
        - name: upstream
          image: $PY
          command: [python3, -c, "import socket; socket.create_connection(('echo.inj-13-up.svc', 8080), 10).close()"]
      containers:
        - name: app
          image: $PY
          command: [sh, -c, "mkdir -p /www && touch /www/ready /www/live && python3 -m http.server 8080 -d /www & python3 -m http.server 9090 -d /www & wait"]
          ports: [{name: api, containerPort: 8080}, {name: second, containerPort: 9090}]
          startupProbe: {tcpSocket: {port: 9090}, periodSeconds: 1, failureThreshold: 30}
          readinessProbe: {httpGet: {path: /ready, port: api}, periodSeconds: 2, failureThreshold: 1}
          livenessProbe: {httpGet: {path: /live, port: api}, periodSeconds: 5, failureThreshold: 3}
YAML
kubectl -n inj-13 rollout status deploy/app --timeout=3m \
  || { kubectl -n inj-13 describe pods -l app=app >&2 || true; fail "inj_13: app did not roll out Ready"; }
pod=$(kubectl -n inj-13 get pods -l app=app -o jsonpath='{.items[0].metadata.name}')
[[ $(jp inj-13 "$pod" '{.status.initContainerStatuses[?(@.name=="mimic-init")].state.terminated.exitCode}') == 0 ]] \
  || fail "inj_13: mimic-init did not terminate with exit code 0"
[[ -n $(jp inj-13 "$pod" '{.status.initContainerStatuses[?(@.name=="mimic-sidecar")].state.running}') ]] \
  || fail "inj_13: mimic-sidecar is not running"
[[ -n $(jp inj-13 "$pod" '{.metadata.annotations.mimic\.platform\.io/injected}') ]] \
  || fail "inj_13: injected annotation missing"
[[ $(jp inj-13 "$pod" '{.status.containerStatuses[?(@.name=="app")].restartCount}') == 0 ]] \
  || fail "inj_13: the app container restarted"
[[ $(jp inj-13 "$pod" '{.status.initContainerStatuses[?(@.name=="mimic-sidecar")].restartCount}') == 0 ]] \
  || fail "inj_13: mimic-sidecar restarted"
[[ $(jp inj-13 "$pod" '{.spec.containers[?(@.name=="app")].readinessProbe.httpGet.path}') == /app-health/app/readyz ]] \
  || fail "inj_13: readiness probe does not go through the sidecar"
[[ $(jp inj-13 "$pod" '{.spec.containers[?(@.name=="app")].readinessProbe.httpGet.port}') == 15100 ]] \
  || fail "inj_13: readiness probe port is not the sidecar admin port"
[[ $(jp inj-13 "$pod" '{.spec.containers[?(@.name=="app")].startupProbe.httpGet.path}') == /app-health/app/startupz ]] \
  || fail "inj_13: tcpSocket startup probe was not rewritten to go through the sidecar"
[[ $(jp inj-13 "$pod" '{.spec.initContainers[?(@.name=="mimic-init")].env[?(@.name=="MIMIC_EXCLUDE_INBOUND_PORTS")].value}') == 15100 ]] \
  || fail "inj_13: a probe port is excluded from inbound interception"

kubectl -n inj-13-up wait --for=condition=Ready pod/client --timeout=180s >/dev/null \
  || fail "inj_13: client pod in inj-13-up not Ready (image pull?)"
before=$(tcp_count inj-13 inbound ok) || true; before=${before:-0}
kubectl -n inj-13-up exec client -- python3 -c \
  'import urllib.request; urllib.request.urlopen("http://app.inj-13.svc:8080/ready", timeout=10).read()' \
  || fail "inj_13: request from another pod to the app Service failed"
wait_tcp_increase inj-13 inbound "$before" \
  || fail "inj_13: inbound connection not counted as mimic_tcp_connections_total{direction=\"inbound\",result=\"ok\"}"

# The port of the tcpSocket probe is intercepted too.
pod_ip=$(jp inj-13 "$pod" '{.status.podIP}')
before=$(tcp_count inj-13 inbound ok) || true; before=${before:-0}
kubectl -n inj-13-up exec client -- python3 -c \
  "import urllib.request; urllib.request.urlopen('http://$pod_ip:9090/ready', timeout=10).read()" \
  || fail "inj_13: request from another pod to the tcpSocket probe port failed"
wait_tcp_increase inj-13 inbound "$before" \
  || fail "inj_13: connection to the tcpSocket probe port bypassed the sidecar"

before=$(tcp_count inj-13 outbound ok) || true; before=${before:-0}
kubectl -n inj-13 exec "$pod" -c app -- python3 -c \
  'import urllib.request; urllib.request.urlopen("http://echo.inj-13-up.svc:8080/ok", timeout=10).read()' \
  || fail "inj_13: request from the app container to another Service failed"
wait_tcp_increase inj-13 outbound "$before" \
  || fail "inj_13: outbound connection not counted as mimic_tcp_connections_total{direction=\"outbound\",result=\"ok\"}"

kubectl -n inj-13 exec "$pod" -c app -- rm /www/ready
kubectl -n inj-13 wait --for=condition=Ready=False "pod/$pod" --timeout=60s >/dev/null \
  || fail "inj_13: pod still Ready after the app's readiness path started failing"
kubectl -n inj-13 exec "$pod" -c app -- touch /www/ready
kubectl -n inj-13 wait --for=condition=Ready=True "pod/$pod" --timeout=90s >/dev/null \
  || fail "inj_13: pod not Ready again after the app's readiness path recovered"
[[ $(jp inj-13 "$pod" '{.status.containerStatuses[?(@.name=="app")].restartCount}') == 0 ]] \
  || fail "inj_13: the app container restarted while its readiness flapped"

log "inj_14: UDP to port 443 is refused from an injected container, DNS over UDP 53 works"
udp=$(kubectl -n inj-13 exec "$pod" -c app -- python3 -c '
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.connect(("192.0.2.1", 443))
# The first send fails with EPERM (the REJECT rule); the connected socket then reports ECONNREFUSED.
try:
    s.send(b"x")
except OSError:
    pass
try:
    s.recv(1)
    print("open")
except ConnectionRefusedError:
    print("refused")
') || fail "inj_14: could not run the UDP probe in the app container"
[[ $udp == refused ]] || fail "inj_14: UDP to port 443 was not refused (got '$udp')"
resolved=$(kubectl -n inj-13 exec "$pod" -c app -- python3 -c \
  'import socket; print(socket.getaddrinfo("echo.inj-13-up.svc", 8080, socket.AF_INET, socket.SOCK_DGRAM)[0][4][0])') \
  || fail "inj_14: DNS over UDP 53 failed from the injected container"
[[ -n $resolved ]] || fail "inj_14: DNS returned no address"

# --- PRX-14 (spec §12.3, §4.1, §9) ---------------------------------------------------------------
# The three flows of the INJ-13 scenario: another pod to the app (inbound HTTP), the app to echo
# (outbound HTTP) and the app to the controller's webhook Service (outbound TLS).
#   Group 1: the flows complete through the sidecar and TLS shows the destination's own certificate.
#   Group 2: access lines and RED series of the same flows (F2 steps 5-6).
# The HTTP paths /prx14 exist only for this check, so an access line for them comes from it alone.

# sidecar_series <pod> <metric> [label=value...]: sum of the series of the app pod's sidecar that match
# the labels (0 when none), from sidecar_scrape; empty on a failed scrape.
sidecar_series() {
  local text
  text=$(sidecar_scrape inj-13 "$1") || return 1
  python3 -I - "$2" "${@:3}" 3<<<"$text" <<'PY'
import re, sys
name, want = sys.argv[1], dict(arg.split("=", 1) for arg in sys.argv[2:])
text = open(3).read()
total = 0.0
for line in text.splitlines():
    if not line.startswith(name + "{"):
        continue
    labels, _, rest = line[len(name) + 1:].partition("} ")
    have = dict(re.findall(r'(\w+)="((?:[^"\\]|\\.)*)"', labels))
    if all(have.get(k) == v for k, v in want.items()):
        total += float(rest.split()[0])
print(int(total))
PY
}
# access_count <pod> <jq boolean>: access lines of the app pod's sidecar for which the boolean holds.
access_count() {
  kubectl -n inj-13 logs "$1" -c mimic-sidecar \
    | jq -R -r "fromjson? | select(.target == \"access\" and ($2)) | 1" \
    | wc -l | tr -d ' '
}
# wait_access <pod> <jq boolean>: polls up to 10 s until an access line matches.
wait_access() {
  local count=0
  for _ in $(seq 10); do
    count=$(access_count "$1" "$2") || true
    [[ ${count:-0} -ge 1 ]] && return 0
    sleep 1
  done
  return 1
}
# access_dump <pod>: the sidecar's access lines to stderr, for a failed check.
access_dump() {
  kubectl -n inj-13 logs "$1" -c mimic-sidecar 2>/dev/null | grep '"target":"access"' >&2 || true
}
# wait_series <pod> <before> <metric> [label=value...]: polls up to 10 s until the sum exceeds <before>.
wait_series() {
  local now=0 pod=$1 before=$2
  shift 2
  for _ in $(seq 10); do
    now=$(sidecar_series "$pod" "$@") || true
    (( ${now:-0} > before )) && return 0
    sleep 1
  done
  return 1
}

log "prx_14: the INJ-13 flows complete through the sidecar; TLS shows the destination's certificate"
webhook=$RELEASE-controller.$NS.svc
# Snapshots before the requests below, so the checks of group 2 see exactly their increments.
before_in=$(sidecar_series "$pod" mimic_http_requests_total direction=inbound protocol=http1 \
  authority=app.inj-13.svc:8080 status_class=2xx) || true
before_out=$(sidecar_series "$pod" mimic_http_requests_total direction=outbound protocol=http1 \
  authority=echo.inj-13-up.svc:8080 status_class=2xx) || true
before_tls=$(sidecar_series "$pod" mimic_proxy_connections_total direction=outbound protocol=tls \
  authority="$webhook") || true
kubectl -n inj-13 exec "$pod" -c app -- touch /www/prx14 || fail "prx_14: cannot create /www/prx14 in the app"
kubectl -n inj-13-up exec deploy/echo -- touch /www/prx14 || fail "prx_14: cannot create /www/prx14 in echo"
kubectl -n inj-13-up exec client -- python3 -c \
  'import urllib.request; urllib.request.urlopen("http://app.inj-13.svc:8080/prx14", timeout=10).read()' \
  || fail "prx_14: inbound HTTP request through the sidecar failed"
kubectl -n inj-13 exec "$pod" -c app -- python3 -c \
  'import urllib.request; urllib.request.urlopen("http://echo.inj-13-up.svc:8080/prx14", timeout=10).read()' \
  || fail "prx_14: outbound HTTP request through the sidecar failed"
# The client prints the fingerprint of the certificate it saw, then that certificate as PEM (for a failed check).
prx14_seen() {
  kubectl -n inj-13 exec -i "$pod" -c app -- python3 - "$webhook" <<'PY'
import hashlib, socket, ssl, sys
host = sys.argv[1]
ctx = ssl.create_default_context()
ctx.check_hostname = False
ctx.verify_mode = ssl.CERT_NONE  # the proof is the certificate's bytes, not its chain of trust
with socket.create_connection((host, 8443), 10) as sock:
    with ctx.wrap_socket(sock, server_hostname=host) as tls:
        der = tls.getpeercert(binary_form=True)
        print(hashlib.sha256(der).hexdigest())
        print(ssl.DER_cert_to_PEM_cert(der), end="")
        # Close the TLS session (close_notify both ways) before the socket: a server that answers the
        # client's close, or sends late TLS 1.3 session tickets, writes to a socket the client already
        # closed, the client's kernel resets, and the sidecar logs client_abort (a real reset) not ok.
        tls.settimeout(5)
        try:
            tls.unwrap()
        except (OSError, ssl.SSLError):
            pass
PY
}
# The sidecar passes an unverifiable destination through, even on a first connection (TLS-18, #331): a mismatch
# here is a rotation of the webhook certificate that one controller replica does not serve yet. Both sides are read
# again until they agree; one that lasts 60 s fails with both certificates printed.
for _ in $(seq 30); do
  want_pem=$(secret_key 'tls\.crt' | base64 -d) || fail "prx_14: cannot read the webhook certificate"
  want_fp=$(openssl x509 -outform DER <<<"$want_pem" | sha256sum | cut -d' ' -f1) \
    || fail "prx_14: cannot read the webhook certificate"
  got_out=$(prx14_seen) || fail "prx_14: TLS connection to the webhook Service through the sidecar failed"
  got_fp=$(awk 'NR == 1' <<<"$got_out")
  [[ $got_fp == "$want_fp" ]] && break
  sleep 2
done
if [[ $got_fp != "$want_fp" ]]; then
  # Both certificates and what the sidecar did with the connections (#331).
  {
    echo "prx_14: expected certificate (the webhook Secret), fingerprint $want_fp:"
    openssl x509 -noout -subject -issuer -dates <<<"$want_pem" || true
    echo "prx_14: certificate seen through the sidecar, fingerprint $got_fp:"
    tail -n +2 <<<"$got_out" | openssl x509 -noout -subject -issuer -dates || true
    echo "prx_14: access lines of the sidecar for the webhook Service (interception per connection):"
    kubectl -n inj-13 logs "$pod" -c mimic-sidecar 2>/dev/null \
      | jq -R -c --arg sni "$webhook" 'fromjson? | select(.target == "access" and .protocol == "tls" and .sni == $sni)
          | {time: (.timestamp // .time), interception, result, sni, dst}' || true
  } >&2
  fail "prx_14: TLS through the sidecar does not show the webhook's own certificate"
fi

log "prx_14: access lines and RED series of the same flows"
wait_access "$pod" '.direction == "inbound" and .protocol == "http1" and .method == "GET" and .path == "/prx14" and .status == 200 and .result == "ok" and .authority == "app.inj-13.svc:8080"' \
  || fail "prx_14: no inbound http1 access line for GET /prx14"
wait_access "$pod" '.direction == "outbound" and .protocol == "http1" and .method == "GET" and .path == "/prx14" and .status == 200 and .result == "ok" and .authority == "echo.inj-13-up.svc:8080"' \
  || fail "prx_14: no outbound http1 access line for GET /prx14"
wait_access "$pod" '.direction == "outbound" and .protocol == "tls" and .sni == "mimic-controller.mimic-system.svc" and .result == "ok"' \
  || { access_dump "$pod"; fail "prx_14: no outbound tls access line for the webhook Service"; }
wait_series "$pod" "$before_in" mimic_http_requests_total direction=inbound protocol=http1 \
  authority=app.inj-13.svc:8080 status_class=2xx \
  || fail "prx_14: mimic_http_requests_total inbound 2xx did not increase"
wait_series "$pod" "$before_out" mimic_http_requests_total direction=outbound protocol=http1 \
  authority=echo.inj-13-up.svc:8080 status_class=2xx \
  || fail "prx_14: mimic_http_requests_total outbound 2xx did not increase"
wait_series "$pod" "$before_tls" mimic_proxy_connections_total direction=outbound protocol=tls \
  authority="$webhook" \
  || fail "prx_14: mimic_proxy_connections_total tls did not increase"

log "inj_15: selection follows the namespace and pod labels, and labelling does not restart pods"
ns_fresh inj-15-off
ns_fresh inj-15-sel mimic.platform.io/inject=selected pod-security.kubernetes.io/enforce=privileged
ns_fresh inj-15-on mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh inj-15-run
deploy_sleeper inj-15-off plain
deploy_sleeper inj-15-off labelled "mimic.platform.io/inject: enabled"
deploy_sleeper inj-15-on disabled "mimic.platform.io/inject: disabled"
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: web, namespace: inj-15-sel}
spec: {deployment: web}
YAML
# The controller's MimicWorkload cache follows the API server within seconds.
sleep 5
deploy_sleeper inj-15-sel web
deploy_sleeper inj-15-sel other
deploy_sleeper inj-15-run running
for d in inj-15-off/plain inj-15-off/labelled inj-15-on/disabled inj-15-sel/web inj-15-sel/other inj-15-run/running; do
  kubectl -n "${d%/*}" rollout status "deploy/${d#*/}" --timeout=3m >/dev/null \
    || fail "inj_15: deployment $d did not roll out"
done
has_mimic inj-15-off app=plain && fail "inj_15: a pod of an unlabelled namespace was changed"
has_mimic inj-15-off app=labelled || fail "inj_15: a pod labelled enabled in an unlabelled namespace was not injected"
has_mimic inj-15-on app=disabled && fail "inj_15: a pod labelled disabled in an enabled namespace was changed"
has_mimic inj-15-sel app=web || fail "inj_15: the deployment named by a MimicWorkload was not injected"
has_mimic inj-15-sel app=other && fail "inj_15: a deployment without a MimicWorkload was injected in a selected namespace"
uid_before=$(kubectl -n inj-15-run get pods -l app=running -o jsonpath='{.items[0].metadata.uid}')
kubectl label namespace inj-15-run mimic.platform.io/inject=enabled --overwrite >/dev/null
sleep 5
[[ $(kubectl -n inj-15-run get pods -l app=running -o jsonpath='{.items[0].metadata.uid}') == "$uid_before" ]] \
  || fail "inj_15: labelling the namespace restarted a running pod"
has_mimic inj-15-run app=running && fail "inj_15: labelling the namespace changed a running pod"
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: not-injected, namespace: $NS, labels: {mimic.platform.io/inject: enabled}}
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  securityContext: {runAsNonRoot: true, runAsUser: 999, seccompProfile: {type: RuntimeDefault}}
  containers:
    - name: app
      image: $PY
      command: [sleep, "30"]
      securityContext: {allowPrivilegeEscalation: false, readOnlyRootFilesystem: true, capabilities: {drop: [ALL]}}
YAML
[[ -z $(kubectl -n "$NS" get pod not-injected -o jsonpath='{.metadata.annotations.mimic\.platform\.io/injected}{.metadata.annotations.mimic\.platform\.io/skipped}') ]] \
  || fail "inj_15: a pod in the controller's namespace was injected"
kubectl -n "$NS" delete pod not-injected --wait=false >/dev/null

log "inj_16: with the controller down, pods of enabled namespaces start without a sidecar; a rollout after the restore injects; PSA baseline rejects injected pods"
ns_fresh inj-16-off
ns_fresh inj-16 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas=0 >/dev/null
kubectl -n "$NS" wait --for=delete pod -l app.kubernetes.io/name=mimic-controller --timeout=120s >/dev/null \
  || fail "inj_16: controller pods still running after scale to 0"
deploy_sleeper inj-16 app
deploy_sleeper inj-16-off plain
kubectl -n inj-16-off wait --for=condition=Available deploy/plain --timeout=120s >/dev/null \
  || fail "inj_16: a pod of an unlabelled namespace was not created while the controller was down"
kubectl -n inj-16 wait --for=condition=Available deploy/app --timeout=120s >/dev/null \
  || fail "inj_16: a pod of the enabled namespace was not created while the controller was down (the webhook fails open, HA-01)"
has_mimic inj-16 app=app && fail "inj_16: a pod created while the controller was down carries an annotation of mimic"
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas=2 >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
# The Ready controller may not be in the Endpoints of the webhook Service yet, and a pod created now is admitted without a sidecar
# (the webhook fails open). Probe with bare pods until the webhook answers (it skips them: annotation skipped), then restart.
inj_16_answered=0
for inj_16_n in $(seq 45); do
  kubectl -n inj-16-off delete pod "probe-$((inj_16_n - 1))" --ignore-not-found --now >/dev/null 2>&1 || true
  if timeout 20 kubectl -n inj-16-off run "probe-$inj_16_n" --image="$PY" --labels=mimic.platform.io/inject=enabled --command -- sleep 3600 >/dev/null 2>&1 \
    && [[ $(kubectl -n inj-16-off get pod "probe-$inj_16_n" -o jsonpath='{.metadata.annotations}') == *mimic.platform.io/skipped* ]]; then
    inj_16_answered=1
    break
  fi
  sleep 2
done
(( inj_16_answered )) || fail "inj_16: the webhook does not answer within 90 s of the restored controller"
kubectl -n inj-16 rollout restart deploy/app >/dev/null
kubectl -n inj-16 rollout status deploy/app --timeout=3m \
  || fail "inj_16: deployment did not roll out once the controller was back"
has_mimic inj-16 app=app || fail "inj_16: the pod created after the controller came back is not injected"

ns_fresh inj-16-baseline mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=baseline
deploy_sleeper inj-16-baseline app
events=""
for _ in $(seq 60); do
  events=$(kubectl -n inj-16-baseline get events --field-selector reason=FailedCreate -o jsonpath='{.items[*].message}') || true
  [[ $events == *'violates PodSecurity'* ]] && break
  sleep 2
done
[[ $events == *'violates PodSecurity'* ]] \
  || fail "inj_16: the injected pod was not rejected by Pod Security baseline"
[[ -z $(kubectl -n inj-16-baseline get pods -o name) ]] || fail "inj_16: an injected pod violating baseline was admitted"

# --- Resilient injection (#635, spec §7.1 "Fallback", §12 HA-05, HA-06, HA-07) -------------------------------------------
# The webhook fails open (failurePolicy Ignore, 2 s): a pod is admitted without a sidecar while the controller is down or
# the API server cannot reach the webhook port. A Valkey outage does not stop injection. Each section puts back what it
# changes (the controller's replicas, the values of the release, Valkey); its trap does the same on a failure.

}

sec_ha_failopen() {
# ha_live <namespace> <count>: the Deployment app has exactly <count> Running pods (not being deleted).
ha_live() { [[ $(live_pods "$1" app=app | wc -l) == "$2" ]]; }
# ha_plain <namespace> <pod>: no mimic-sidecar init container, no injected or skipped annotation.
ha_plain() {
  local names annotations
  names=$(jp "$1" "$2" '{.spec.initContainers[*].name}') || return 1
  annotations=$(jp "$1" "$2" '{.metadata.annotations}') || return 1
  [[ $names != *mimic-sidecar* && $annotations != *mimic.platform.io/injected* && $annotations != *mimic.platform.io/skipped* ]]
}
# ha_answered <namespace> <pod>: the webhook answered for the pod. A bare Pod has no Deployment owner: the webhook skips it with
# the annotation mimic.platform.io/skipped, so the annotation shows that the webhook was called and answered.
ha_answered() { [[ $(jp "$1" "$2" '{.metadata.annotations}') == *mimic.platform.io/skipped* ]]; }
# ha_bare <namespace> <name> <seconds>: a bare Pod with the label enabled, created within <seconds> (kubectl exits 0).
ha_bare() {
  timeout "$3" kubectl -n "$1" run "$2" --image="$PY" --labels=mimic.platform.io/inject=enabled --command -- sleep 3600 >/dev/null
}
ha_controller_ready() { [[ $(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.status.readyReplicas}') == "$ha_replicas" ]]; }
# ha_controller_down: scale the controller to 0 and wait until no pod is left.
ha_controller_down() {
  kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas=0 >/dev/null
  kubectl -n "$NS" wait --for=delete pod -l app.kubernetes.io/name=mimic-controller --timeout=120s >/dev/null
}
ha_replicas=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.replicas}')

log "ha_05: with the controller down, pods in scope start without a sidecar and no FailedCreate names the webhook; a rollout after the restore injects"
ha_05_start=$SECONDS
HA_05_CLEANUP=1
ns_fresh ha-05 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh ha-05-p pod-security.kubernetes.io/enforce=privileged
deploy_sleeper ha-05 app
kubectl -n ha-05 rollout status deploy/app --timeout=3m >/dev/null || fail "ha_05: app did not roll out"
ha_injected ha-05 "$(live_pods ha-05 app=app)" || fail "ha_05: the first pod of app is not injected"
ha_05_old=$(live_pods ha-05 app=app)
ha_controller_down || fail "ha_05: the controller pods did not go away"
kubectl -n ha-05 scale deploy/app --replicas=2 >/dev/null
ha_wait 30 ha_live ha-05 2 || fail "ha_05: the second pod of app was not Running within 30 s with the controller down"
ha_05_new=$(live_pods ha-05 app=app | grep -vx "$ha_05_old" | head -1)
ha_plain ha-05 "$ha_05_new" || fail "ha_05: the pod $ha_05_new has a sidecar or an annotation of mimic"
ha_05_events=$(kubectl -n ha-05 get events --field-selector reason=FailedCreate -o jsonpath='{.items[*].message}') || fail "ha_05: cannot read the events"
[[ $ha_05_events != *inject.mimic.platform.io* ]] || fail "ha_05: a FailedCreate event names the webhook: $ha_05_events"
ha_bare ha-05-p bare 5 || fail "ha_05: kubectl create of a bare pod with the label enabled did not exit 0 within 5 s with the controller down"
ha_plain ha-05-p bare || fail "ha_05: the bare pod has a sidecar or an annotation of mimic with the controller down"
# MTL-36: in a namespace `enabled` while the webhook does not answer, the policy alone decides.
mtl_36_new_pods ha-05
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="$ha_replicas" >/dev/null
ha_wait 180 ha_controller_ready || fail "ha_05: the controller is not Ready again within 3 min"
# The Ready controller may not be in the Endpoints of the webhook Service yet: a pod created now would be admitted without a
# sidecar (the webhook fails open). Probe until a bare pod is injected, then restart.
ha_05_open=0
ha_05_injecting() {
  ha_05_open=$((ha_05_open + 1))
  kubectl -n ha-05-p delete pod "open-$((ha_05_open - 1))" --ignore-not-found --now >/dev/null 2>&1 || true
  ha_bare ha-05-p "open-$ha_05_open" 20 && ha_answered ha-05-p "open-$ha_05_open"
}
ha_wait 90 ha_05_injecting || fail "ha_05: the webhook does not answer for a bare pod within 90 s of the restored controller"
kubectl -n ha-05 rollout restart deploy/app >/dev/null
kubectl -n ha-05 rollout status deploy/app --timeout=3m >/dev/null || fail "ha_05: app did not roll out after the restore"
for p in $(live_pods ha-05 app=app); do ha_injected ha-05 "$p" || fail "ha_05: the pod $p has no sidecar after the restore"; done
echo "ha_05: the controller at 0 admitted pods without a sidecar, no FailedCreate named the webhook; $((SECONDS - ha_05_start)) s"

log "ha_06: with the controller Ready and a webhook that does not answer within 2 s, a pod is admitted without a sidecar within 10 s"
ha_06_start=$SECONDS
HA_06_CLEANUP=1
e2e_on_cluster || fail "ha_06: the current context is not kind-$CLUSTER"
ns_fresh ha-06 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh ha-06-t pod-security.kubernetes.io/enforce=privileged
# The tarpit: it accepts TCP connections and never answers. The API server's TLS handshake waits for it until its timeout.
kubectl apply -n ha-06-t -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: tarpit, labels: {app: tarpit}}
spec:
  containers:
    - name: tarpit
      image: $PY
      command: [python3, -c]
      args:
        - |
          import socket
          s = socket.socket()
          s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
          s.bind(("0.0.0.0", 8443))
          s.listen(128)
          held = []
          while True:
              held.append(s.accept()[0])
---
apiVersion: v1
kind: Service
metadata: {name: tarpit}
spec:
  selector: {app: tarpit}
  ports: [{port: 8443, targetPort: 8443}]
YAML
kubectl -n ha-06-t wait --for=condition=Ready pod/tarpit --timeout=2m >/dev/null || fail "ha_06: the tarpit is not Ready"
ha_06_services=$WORK/ha06-services.json
kubectl get mutatingwebhookconfiguration $RELEASE-injector -o json | jq -c '[.webhooks[].clientConfig.service]' > "$ha_06_services" \
  || fail "ha_06: cannot read the services of mimic-injector"
[[ $(jq length "$ha_06_services") == 3 ]] || fail "ha_06: mimic-injector has not 3 webhooks"
# ha_06_set <services json>: the clientConfig.service of the 3 webhooks (not their caBundle).
ha_06_set() {
  kubectl patch mutatingwebhookconfiguration $RELEASE-injector --type=json \
    -p "$(jq -c '[to_entries[] | {op: "replace", path: "/webhooks/\(.key)/clientConfig/service", value: .value}]' <<<"$1")" >/dev/null
}
# ha_06_fail_open: the sum of apiserver_admission_webhook_fail_open_count of the webhooks of mimic; fails when unreadable.
ha_06_fail_open() {
  local text
  text=$(kubectl get --raw /metrics 2>/dev/null) || return 1
  awk '/^apiserver_admission_webhook_fail_open_count\{/ && /inject\.mimic\.platform\.io/ { n += $2; seen = 1 } END { if (seen) print n + 0; else exit 1 }' <<<"$text"
}
ha_06_before=$(ha_06_fail_open) || ha_06_before=""
e2e_on_cluster || fail "ha_06: the current context is not kind-$CLUSTER, before the change of mimic-injector"
ha_06_set "$(jq -c '[.[] | .name = "tarpit" | .namespace = "ha-06-t" | .port = 8443]' "$ha_06_services")" \
  || fail "ha_06: cannot point mimic-injector at the tarpit"
ha_bare ha-06 bare 10 || fail "ha_06: kubectl create did not exit 0 within 2 s + 8 s with a webhook that does not answer"
ha_plain ha-06 bare || fail "ha_06: the pod created with a webhook that does not answer has a sidecar or an annotation of mimic"
if [[ -n $ha_06_before ]]; then
  ha_06_after=$(ha_06_fail_open) || ha_06_after=""
  [[ -n $ha_06_after ]] && awk -v a="$ha_06_after" -v b="$ha_06_before" 'BEGIN { exit !(a > b) }' \
    || fail "ha_06: apiserver_admission_webhook_fail_open_count did not increase ($ha_06_before, then $ha_06_after)"
else
  echo "ha_06: the API server gives no apiserver_admission_webhook_fail_open_count with kubectl get --raw /metrics: the counter is not checked"
fi
e2e_on_cluster || fail "ha_06: the current context is not kind-$CLUSTER, before the restore of mimic-injector"
ha_06_set "$(cat "$ha_06_services")" || fail "ha_06: cannot restore the services of mimic-injector"
ha_06_open=0
ha_06_answers() {
  ha_06_open=$((ha_06_open + 1))
  kubectl -n ha-06 delete pod "open-$((ha_06_open - 1))" --ignore-not-found --now >/dev/null 2>&1 || true
  ha_bare ha-06 "open-$ha_06_open" 20 && ha_answered ha-06 "open-$ha_06_open"
}
ha_wait 60 ha_06_answers || fail "ha_06: after the restore the webhook does not answer for a bare pod within 60 s"
deploy_sleeper ha-06 app
kubectl -n ha-06 rollout status deploy/app --timeout=3m >/dev/null || fail "ha_06: app did not roll out after the restore"
ha_injected ha-06 "$(live_pods ha-06 app=app)" || fail "ha_06: the pod of app is not injected after the restore"
kubectl delete namespace ha-06 ha-06-t --wait=false >/dev/null
HA_06_CLEANUP=
echo "ha_06: a webhook that does not answer admitted a pod without a sidecar; $((SECONDS - ha_06_start)) s"

ha_valkey_ready() { [[ $(kubectl -n "$NS" get statefulset $RELEASE-valkey -o jsonpath='{.status.readyReplicas}') == 1 ]]; }

log "ha_07: a Valkey outage does not stop injection or the readiness of the controller"
ha_07_start=$SECONDS
HA_07_CLEANUP=1
ns_fresh ha-07 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
deploy_sleeper ha-07 app
kubectl -n ha-07 rollout status deploy/app --timeout=3m >/dev/null || fail "ha_07: app did not roll out"
ha_injected ha-07 "$(live_pods ha-07 app=app)" || fail "ha_07: the first pod of app is not injected"
ha_07_ready=$WORK/ha07-ready.log
: > "$ha_07_ready"
# The readyReplicas of the controller, once a second, from the start of the outage to the end of the injection check.
( while true; do
    r=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.status.readyReplicas}' 2>/dev/null) || r=error
    echo "${r:-0}" >> "$ha_07_ready"
    sleep 1
  done ) &
ha_07_poll=$!
PIDS+=("$ha_07_poll")
kubectl -n "$NS" scale statefulset/$RELEASE-valkey --replicas=0 >/dev/null
kubectl -n "$NS" wait --for=delete pod/$RELEASE-valkey-0 --timeout=120s >/dev/null || fail "ha_07: the Valkey pod did not go away"
ha_wait 10 ha_all_up 0 || fail "ha_07: mimic_valkey_up is not 0 on each controller pod within 10 s"
kubectl -n ha-07 scale deploy/app --replicas=2 >/dev/null
ha_07_two() { [[ $(kubectl -n ha-07 get deploy app -o jsonpath='{.status.readyReplicas}') == 2 ]]; }
ha_wait 60 ha_07_two || fail "ha_07: the second pod of app is not Ready within 60 s with Valkey down"
for p in $(live_pods ha-07 app=app); do ha_injected ha-07 "$p" || fail "ha_07: the pod $p has no sidecar with Valkey down"; done
kill "$ha_07_poll" 2>/dev/null || true
wait "$ha_07_poll" 2>/dev/null || true
ha_07_bad=$(grep -vxc "$ha_replicas" "$ha_07_ready" || true)
[[ -s $ha_07_ready && $ha_07_bad == 0 ]] || fail "ha_07: readyReplicas of the controller was not $ha_replicas at $ha_07_bad of $(wc -l < "$ha_07_ready") reads"
kubectl -n "$NS" scale statefulset/$RELEASE-valkey --replicas=1 >/dev/null
ha_wait 180 ha_valkey_ready || fail "ha_07: Valkey is not Ready again within 3 min"
ha_wait 60 ha_all_up 1 || fail "ha_07: mimic_valkey_up is not 1 on each controller pod within 60 s of the Ready Valkey pod"
kubectl delete namespace ha-07 --wait=false >/dev/null
HA_07_CLEANUP=
echo "ha_07: injection and the controller's readiness held through a Valkey outage; $((SECONDS - ha_07_start)) s"

log "ha_08: meshed pods and pods without a sidecar call each other, through a Service and by pod IP"
ha_08_start=$SECONDS
HA_08_CLEANUP=1
ns_fresh ha-08 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n ha-08 create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
# The Service b selects b-mesh (injected) and b-plain (label disabled: no sidecar). a is injected, c has no sidecar.
for ha_08_variant in mesh plain; do
  ha_08_label=""
  [[ $ha_08_variant == plain ]] && ha_08_label="mimic.platform.io/inject: disabled"
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: b-$ha_08_variant, namespace: ha-08}
spec:
  replicas: 1
  selector: {matchLabels: {app: b, variant: $ha_08_variant}}
  template:
    metadata: {labels: {app: b, variant: $ha_08_variant${ha_08_label:+, $ha_08_label}}}
    spec:
      terminationGracePeriodSeconds: 5
      containers:
        - name: app
          image: $PY
          command: [python3, /code/service.py]
          env: [{name: APP_NAME, value: b}]
          ports: [{name: api, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: api}, periodSeconds: 1}
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
      volumes:
        - {name: code, configMap: {name: apps-code}}
YAML
done
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Service
metadata: {name: b, namespace: ha-08}
spec:
  selector: {app: b}
  ports: [{name: api, port: 8080, targetPort: api}]
YAML
deploy_sleeper ha-08 a
deploy_sleeper ha-08 c "mimic.platform.io/inject: disabled"
for ha_08_d in b-mesh b-plain a c; do
  kubectl -n ha-08 rollout status deploy/$ha_08_d --timeout=3m >/dev/null || fail "ha_08: $ha_08_d did not roll out"
done
ha_08_pod() { live_pods ha-08 "$1"; }
ha_08_a=$(ha_08_pod app=a); ha_08_c=$(ha_08_pod app=c)
ha_08_bmesh=$(ha_08_pod variant=mesh); ha_08_bplain=$(ha_08_pod variant=plain)
ha_injected ha-08 "$ha_08_a" || fail "ha_08: a is not injected"
ha_injected ha-08 "$ha_08_bmesh" || fail "ha_08: b-mesh is not injected"
for ha_08_p in "$ha_08_bplain" "$ha_08_c"; do
  [[ $(jp ha-08 "$ha_08_p" '{.spec.initContainers[*].name}') != *mimic-sidecar* ]] || fail "ha_08: the pod $ha_08_p has a sidecar (label disabled)"
done
ha_08_a_endpoints() {
  [[ $(sidecar_scrape ha-08 "$ha_08_a" | awk '$1 == "mimic_mesh_view_endpoints" { print $2; exit }') -ge 2 ]]
}
ha_wait 180 ha_08_a_endpoints || fail "ha_08: the mesh view of a does not hold the 2 endpoints of b within 3 min"

# ha_08_get <pod> <count> <url>: <count> GETs from the app container of the pod, 10 at a time on new connections (the sidecar of a caller
# sends sequential requests to one endpoint; parallel ones spread over both); one JSON line:
# the statuses, and how many answers carry x-mimic-error.
ha_08_get() {
  kubectl -n ha-08 exec "$1" -c app -- python3 -c '
import collections, concurrent.futures, json, sys, urllib.error, urllib.request
count, url = int(sys.argv[1]), sys.argv[2]
def get(_):
    try:
        r = urllib.request.urlopen(url, timeout=10)
        r.read()
        return r.status, r.headers
    except urllib.error.HTTPError as e:
        return e.code, e.headers
statuses, errors = collections.Counter(), 0
with concurrent.futures.ThreadPoolExecutor(10) as pool:
    for status, headers in pool.map(get, range(count)):
        statuses[str(status)] += 1
        errors += 1 if headers.get("x-mimic-error") else 0
print(json.dumps({"statuses": statuses, "errors": errors}))
' "$2" "$3"
}
# ha_08_ok <json> <count>: all <count> answers were 200, none with x-mimic-error.
ha_08_ok() { jq -e --argjson n "$2" '.statuses == {"200": $n} and .errors == 0' <<<"$1" >/dev/null; }
# ha_08_lines <pod>: the access lines of the app container of the pod.
ha_08_lines() {
  local log
  log=$(kubectl -n ha-08 logs "$1" -c app) || return 1
  jq -R -s 'split("\n") | map(fromjson? | select(. != null and .method != null)) | length' <<<"$log"
}
# ha_08_inbound <pod>: mimic_http_requests_total{direction="inbound"} of the sidecar of the pod, summed.
ha_08_inbound() {
  sidecar_scrape ha-08 "$1" | awk '/^mimic_http_requests_total\{/ && /direction="inbound"/ { n += $2 } END { printf "%d\n", n }'
}
ha_08_ip_plain=$(jp ha-08 "$ha_08_bplain" '{.status.podIP}')
ha_08_ip_mesh=$(jp ha-08 "$ha_08_bmesh" '{.status.podIP}')

# 1. A meshed caller, through the Service: the answers come from both pods.
ha_08_m0=$(ha_08_lines "$ha_08_bmesh"); ha_08_p0=$(ha_08_lines "$ha_08_bplain")
ha_08_out=$(ha_08_get "$ha_08_a" 100 "http://b.ha-08.svc:8080/users/1?delay_ms=100") || fail "ha_08: the calls of a to the Service b failed"
ha_08_ok "$ha_08_out" 100 || fail "ha_08: a to the Service b: $ha_08_out"
ha_08_m1=$(ha_08_lines "$ha_08_bmesh") || fail "ha_08: cannot read the log of b-mesh"
ha_08_p1=$(ha_08_lines "$ha_08_bplain") || fail "ha_08: cannot read the log of b-plain"
(( ha_08_m1 > ha_08_m0 )) || fail "ha_08: b-mesh wrote no access line for the calls of a through the Service (b-mesh $ha_08_m0 to $ha_08_m1, b-plain $ha_08_p0 to $ha_08_p1, $ha_08_bmesh $ha_08_bplain)"
(( $(ha_08_lines "$ha_08_bplain") > ha_08_p0 )) || fail "ha_08: b-plain wrote no access line for the calls of a through the Service"

# 2. A meshed caller to the pod without a sidecar, by pod IP.
ha_08_p0=$(ha_08_lines "$ha_08_bplain")
ha_08_out=$(ha_08_get "$ha_08_a" 20 "http://$ha_08_ip_plain:8080/users/1") || fail "ha_08: the calls of a to the pod IP of b-plain failed"
ha_08_ok "$ha_08_out" 20 || fail "ha_08: a to the pod IP of b-plain: $ha_08_out"
[[ $(ha_08_lines "$ha_08_bplain") == $((ha_08_p0 + 20)) ]] || fail "ha_08: b-plain did not write exactly 20 access lines for the 20 calls of a"

# 3. A caller without a sidecar: the Service, and the pod IP of the meshed pod (counted by its sidecar as inbound).
ha_08_out=$(ha_08_get "$ha_08_c" 100 "http://b.ha-08.svc:8080/users/1?delay_ms=100") || fail "ha_08: the calls of c to the Service b failed"
ha_08_ok "$ha_08_out" 100 || fail "ha_08: c to the Service b: $ha_08_out"
ha_08_in0=$(ha_08_inbound "$ha_08_bmesh")
ha_08_out=$(ha_08_get "$ha_08_c" 20 "http://$ha_08_ip_mesh:8080/users/1") || fail "ha_08: the calls of c to the pod IP of b-mesh failed"
ha_08_ok "$ha_08_out" 20 || fail "ha_08: c to the pod IP of b-mesh: $ha_08_out"
[[ $(ha_08_inbound "$ha_08_bmesh") == $((ha_08_in0 + 20)) ]] || fail "ha_08: the sidecar of b-mesh did not count the 20 calls of c as inbound"
kubectl delete namespace ha-08 --wait=false >/dev/null
HA_08_CLEANUP=
echo "ha_08: meshed and plain pods called each other in both directions; $((SECONDS - ha_08_start)) s"

# --- TLS interception (F3, spec §5, §7.1, §7.2, §12.4 TLS-24..TLS-26) ----------------------------
# Destinations: HTTPS Services with a certificate from the e2e CA (the client images trust it) and
# one from an unknown CA. Clients: one Deployment per runtime (curl, Python urllib and requests,
# Node fetch, the JDK HttpClient), injected, built from a pinned base image with the e2e CA added
# to its trust store. The clients' code talks only to the destinations; mimic is not visible to it.
# Helpers defined here take the namespace as an argument where the other sections use `$NS`.

}

sec_mesh_marks() {
# --- Marks of the mesh (spec §7.13 "Marks", §12.55 MTL-36, MTL-59) -------------------------------------------------------
# The policy admits mimic.platform.io/mesh-tls: "1" only alongside a valid application mark and mimic-sidecar. The functions of
# scripts/e2e/mesh_marks.sh send server dry-runs; this section adds the operations of the scheduler, the kubelet and the controllers of Kubernetes.
log "mtl_36: the policy $RELEASE-mesh-marks keeps the application of each pod, and stops no usual operation on a pod"
local mtl_36_start=$SECONDS p answer mark="$MTL_36_KEY/mesh-application"
MTL_36_CLEANUP=1
wait_for 30 mtl_36_typed || fail "mtl_36: the API server gives type warnings for the policy: $(kubectl get validatingadmissionpolicy $RELEASE-mesh-marks -o jsonpath='{.status}')"
ns_fresh mtl-36 pod-security.kubernetes.io/enforce=privileged
ns_fresh mtl-36-on mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
mtl_36_new_pods mtl-36
wait_for 60 controller_settled "$NS" || fail "mtl_36: a controller pod is stopping"
mtl_36_webhook mtl-36-on
kubectl -n kube-public create --dry-run=server -f - >/dev/null <<YAML || fail "mtl_36: the policy applies in a namespace that the webhook excludes"
apiVersion: v1
kind: Pod
metadata: {name: excluded, labels: {$MTL_36_KEY/mesh-tls: "1"}}
spec: {containers: [{name: app, image: "$PY"}]}
YAML

# A marked pod, a pod with no label and no annotation, and a pod with the label of a gateway: the default scheduler binds them and
# the kubelet writes their status. The pod `unbound` stays without a node, for the bindings.
kubectl -n mtl-36 apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata:
  name: marked
  labels: {$MTL_36_KEY/application: cart, $MTL_36_KEY/mesh-tls: "1"}
  annotations: {$mark: cart}
spec:
  terminationGracePeriodSeconds: 1
  initContainers: [{name: mimic-sidecar, image: "$PY", command: [sleep, "3600"], restartPolicy: Always}]
  containers: [{name: app, image: "$PY", command: [sleep, "3600"], resources: {requests: {cpu: 1m}}}]
---
apiVersion: v1
kind: Pod
metadata: {name: gateway, labels: {$MTL_36_KEY/gateway: web, mimic.platform.io/inject: disabled}}
spec:
  terminationGracePeriodSeconds: 1
  containers: [{name: app, image: "$PY", command: [sleep, "3600"]}]
---
apiVersion: v1
kind: Pod
metadata: {name: unbound}
spec:
  schedulerName: none
  containers: [{name: app, image: "$PY", command: [sleep, "3600"]}]
YAML
# `create`: `apply` would write an annotation.
kubectl -n mtl-36 create -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: plain}
spec:
  terminationGracePeriodSeconds: 1
  containers: [{name: app, image: "$PY", command: [sleep, "3600"], resources: {requests: {cpu: 1m}}}]
YAML
kubectl -n mtl-36 wait --for=condition=Ready pod/marked pod/plain pod/gateway --timeout=3m >/dev/null \
  || fail "mtl_36: a marked pod, a pod with no metadata or a gateway pod does not become Ready"
[[ $(kubectl -n mtl-36 get pod plain -o json | jq -c '[.metadata.labels, .metadata.annotations]') == '[null,null]' ]] \
  || fail "mtl_36: the pod plain has a label or an annotation, so it does not test the match conditions"
mtl_36_changes mtl-36 marked plain gateway
mtl_36_bindings mtl-36 unbound refused
mtl_36_trusted mtl-36 unbound marked
for p in marked plain; do
  kubectl -n mtl-36 debug "$p" --image="$PY" --container=debug -- true >/dev/null 2>&1 || fail "mtl_36: kubectl debug of $p failed"
  mtl_36_call admitted "a resize of $p" -n mtl-36 patch pod "$p" --subresource=resize \
    -p '{"spec":{"containers":[{"name":"app","resources":{"requests":{"cpu":"2m"}}}]}}'
  mtl_36_call admitted "an addition of a finalizer of $p" -n mtl-36 patch pod "$p" --type=merge -p '{"metadata":{"finalizers":["mimic.test/keep"]}}'
  mtl_36_call admitted "a removal of the finalizer of $p" -n mtl-36 patch pod "$p" --type=merge -p '{"metadata":{"finalizers":null}}'
  mtl_36_call admitted "an eviction of $p" create --raw "/api/v1/namespaces/mtl-36/pods/$p/eviction" \
    -f <(printf '{"apiVersion":"policy/v1","kind":"Eviction","metadata":{"name":"%s","namespace":"mtl-36"}}' "$p")
  kubectl -n mtl-36 wait --for=delete "pod/$p" --timeout=60s >/dev/null || fail "mtl_36: the evicted pod $p does not go away"
done

# The ReplicaSet of a Deployment `cart`, and one of a Deployment `wrong` with a label that is not valid and the mode mock (MTL-59:
# a wrong label never makes a call real).
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: wrong, namespace: mtl-36-on}
spec: {deployment: wrong, mode: mock}
YAML
# The MimicWorkload cache of the controller follows the API server within seconds.
sleep 5
for p in cart wrong; do
  kubectl -n mtl-36-on apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: ReplicaSet
metadata: {name: $p-5d9c}
spec:
  replicas: 1
  selector: {matchLabels: {app: $p, pod-template-hash: 5d9c}}
  template:
    metadata: {labels: {app: $p, pod-template-hash: 5d9c$([[ $p == cart ]] || printf ', %s' "$MTL_36_KEY/application: Pay")}}
    spec:
      terminationGracePeriodSeconds: 1
      containers: [{name: app, image: "$PY", command: [sleep, "3600"]}]
YAML
done
mtl_36_ready() { [[ $(kubectl -n mtl-36-on get rs "$1-5d9c" -o jsonpath='{.status.readyReplicas}') == 1 ]]; }
for p in cart wrong; do
  wait_for 180 mtl_36_ready "$p" || fail "mtl_36: the pod of $p is not Ready"
done
mtl_36_of() { # mtl_36_of <pod>: its marks and its owner, as one line of JSON
  kubectl -n mtl-36-on get pod "$1" -o json | jq -c --arg key "$MTL_36_KEY" '[.metadata.annotations[$key + "/mesh-application", $key + "/mesh-skipped"],
    .metadata.labels[$key + "/mesh-tls"], .metadata.ownerReferences[0].name]'
}
p=$(live_pods mtl-36-on app=wrong)
[[ $(mtl_36_of "$p") == '[null,"invalid-application",null,"wrong-5d9c"]' ]] || fail "mtl_59: the pod with a wrong label has other marks: $(mtl_36_of "$p")"
ha_injected mtl-36-on "$p" || fail "mtl_59: the pod with a wrong label has no sidecar"
answer=$(kubectl -n mtl-36-on exec "$p" -c app -- python3 -c '
import urllib.error, urllib.request
try:
    print(urllib.request.urlopen("http://192.0.2.1/", timeout=20).status)
except urllib.error.HTTPError as error:
    print(error.code)') || fail "mtl_59: the call of the pod with a wrong label got no answer"
[[ $answer == 599 ]] || fail "mtl_59: a call of the pod with a wrong label is not mocked: $answer"
tls_line mtl-36-on "$p" '.message == "mesh certificate request failed" and .error == "status 403 Forbidden"' \
  || fail "mtl_59: the pod with a wrong label was not refused a certificate"
[[ $(tls_count mtl-36-on "$p" '.message == "mesh certificate loaded"') == 0 ]] || fail "mtl_59: the pod with a wrong label has a certificate"
mtl_59_identities

# The ReplicaSet controller releases a pod whose labels do not match, and the garbage collector removes the owner of an orphan.
p=$(live_pods mtl-36-on app=cart)
[[ $(mtl_36_of "$p") == '["cart",null,"1","cart-5d9c"]' ]] || fail "mtl_36: the pod of cart has other marks: $(mtl_36_of "$p")"
mtl_36_orphan() { [[ $(mtl_36_of "$1") == '["cart",null,"1",null]' ]]; }
mtl_36_call admitted "a change of a label that the ReplicaSet selects" -n mtl-36-on label pod "$p" app=released --overwrite
wait_for 60 mtl_36_orphan "$p" || fail "mtl_36: the released pod keeps its owner or lost its mark: $(mtl_36_of "$p")"
mtl_36_second() { [[ -n $(live_pods mtl-36-on app=cart) ]]; }
wait_for 60 mtl_36_second || fail "mtl_36: the ReplicaSet made no second pod"
p=$(live_pods mtl-36-on app=cart)
mtl_36_call admitted "kubectl delete replicaset --cascade=orphan" -n mtl-36-on delete replicaset cart-5d9c --cascade=orphan
wait_for 60 mtl_36_orphan "$p" || fail "mtl_36: the orphan pod keeps its owner or lost its mark: $(mtl_36_of "$p")"
kubectl delete namespace mtl-36 mtl-36-on --wait=false >/dev/null
MTL_36_CLEANUP=
echo "mtl_36: $MTL_36_CALLS single requests answered as they must; $((SECONDS - mtl_36_start)) s"
}

sec_tls() {
# tls_pod <client>: the pod of a client Deployment (label app=<client>).
tls_pod() { kubectl -n tls-clients get pods -l "app=$1" -o jsonpath='{.items[0].metadata.name}'; }
# tls_exec <client> <command...>: runs the command in the client's app container; stderr joins stdout.
tls_exec() { local c=$1; shift; kubectl -n tls-clients exec "deploy/$c" -c app -- "$@" 2>&1; }
# ready_tls <client>: waits until the client's sidecar holds an intermediate (TLS-15). Before that the
# sidecar passes TLS through (`no_ca`), which would hide what the checks below look for.
ready_tls() {
  local pod metrics
  pod=$(tls_pod "$1")
  for _ in $(seq 90); do
    metrics=$(sidecar_metrics tls-clients "$pod") || metrics=""
    if found -E '^mimic_tls_intermediate_expiry_timestamp_seconds [1-9]' <<<"$metrics"; then
      return 0
    fi
    sleep 1
  done
  fail "tls_15: the sidecar of $1 holds no intermediate after 90 s"
}
# client_deploy <name> <image> [env line]: one injected client Deployment, sleeping until exec'd into.
client_deploy() {
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: tls-clients}
spec:
  replicas: 1
  selector: {matchLabels: {app: $1}}
  template:
    metadata: {labels: {app: $1}}
    spec:
      containers:
        - name: app
          image: $2
          imagePullPolicy: Never
          command: [sleep, "3600"]
          ${3:+$3}
          volumeMounts: [{name: scripts, mountPath: /scripts, readOnly: true}]
      volumes:
        - name: scripts
          configMap: {name: tls-scripts}
YAML
}
# dest_deploy <name>: an HTTPS destination (Deployment and Service on port 443) with the certificate
# Secret <name>-cert.
dest_deploy() {
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: tls-dest}
spec:
  replicas: 1
  selector: {matchLabels: {app: $1}}
  template:
    metadata: {labels: {app: $1}}
    spec:
      containers:
        - name: dest
          image: $PY
          command: [python3, /code/dest.py]
          ports: [{containerPort: 8443}]
          volumeMounts:
            - {name: code, mountPath: /code, readOnly: true}
            - {name: certs, mountPath: /certs, readOnly: true}
      volumes:
        - {name: code, configMap: {name: dest-code}}
        - {name: certs, secret: {secretName: $1-cert}}
---
apiVersion: v1
kind: Service
metadata: {name: $1, namespace: tls-dest}
spec:
  selector: {app: $1}
  ports: [{name: https, port: 443, targetPort: 8443}]
YAML
}

log "tls_24: chart pieces: sidecar API Service port, NetworkPolicy, seed Secret and its RBAC, CRD tls.exclude"
seed_of() { kubectl -n "$NS" get secret $RELEASE-tls-ca -o jsonpath='{.data.seed}'; }
seed0=$(seed_of)
[[ $(printf '%s' "$seed0" | base64 -d | wc -c) == 32 ]] || fail "tls_24: the seed Secret does not hold a 32-byte seed"
[[ $(kubectl -n "$NS" get svc $RELEASE-controller -o jsonpath='{.spec.ports[?(@.name=="sidecar-api")].port}') == 8444 ]] \
  || fail "tls_24: the controller Service has no sidecar-api port 8444"
[[ $(kubectl -n "$NS" get networkpolicy $RELEASE-controller -o jsonpath='{.spec.ingress[*].ports[*].port}') == *8444* ]] \
  || fail "tls_24: the controller NetworkPolicy does not allow port 8444"
CAN_ID=tls_24 can yes "get the TLS seed Secret" get secret/$RELEASE-tls-ca -n "$NS"
CAN_ID=tls_24 can yes "update the TLS seed Secret" update secret/$RELEASE-tls-ca -n "$NS"
CAN_ID=tls_24 can no "get another Secret" get secret/some-other -n "$NS"
CAN_ID=mtl_49 can yes "get the Secret of the mesh authority" get secret/$RELEASE-mesh-ca -n "$NS"
CAN_ID=mtl_49 can yes "update the Secret of the mesh authority" update secret/$RELEASE-mesh-ca -n "$NS"
CAN_ID=mtl_49 can no "patch the Secret of the mesh authority" patch secret/$RELEASE-mesh-ca -n "$NS"
CAN_ID=mtl_49 can no "delete the Secret of the mesh authority" delete secret/$RELEASE-mesh-ca -n "$NS"
for mtl_49_resource in serviceaccounts replicasets.apps statefulsets.apps rollouts.argoproj.io; do
  for mtl_49_verb in get list watch create update patch delete; do
    CAN_ID=mtl_49 can no "$mtl_49_verb $mtl_49_resource" "$mtl_49_verb" "$mtl_49_resource" -A
  done
done
admin_forward
curl -fs localhost:18081/metrics | grep '^mimic_tls_seed_loaded 1' >/dev/null || fail "tls_24: mimic_tls_seed_loaded is not 1"
exclude_max=$(seq -s, -f 'h%g.example.test' 0 256)
accepted "a MimicWorkload with tls.exclude: exact host, suffix and IP" workload tls1 \
  'spec: {deployment: api, tls: {exclude: [api.example.com, "*.corp.example", 10.0.0.1]}}'
denied "a tls.exclude entry *" workload tls2 'spec: {deployment: api, tls: {exclude: ["*"]}}'
denied "a tls.exclude entry a.*.com" workload tls3 'spec: {deployment: api, tls: {exclude: ["a.*.com"]}}'
denied "257 tls.exclude entries" workload tls4 "spec: {deployment: api, tls: {exclude: [$exclude_max]}}"
kubectl -n default delete mimicworkload tls1 --ignore-not-found >/dev/null

log "tls_25: destinations (an HTTPS Service signed by the e2e CA, one signed by an unknown CA) and client images"
ns_fresh tls-dest
ns_fresh tls-clients mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ensure_e2e_cas
issue dest e2e-ca tls-dest.tls-dest.svc
issue untrusted untrusted-ca tls-untrusted.tls-dest.svc
kubectl -n tls-dest create secret tls tls-dest-cert --cert="$WORK/dest.crt" --key="$WORK/dest.key" >/dev/null
kubectl -n tls-dest create secret tls tls-untrusted-cert --cert="$WORK/untrusted.crt" --key="$WORK/untrusted.key" >/dev/null
cat > "$WORK/dest.py" <<'PY'
# The HTTPS destination of the e2e: 200 with the body "ok" for any GET, over the certificate in /certs.
import http.server
import ssl

CONTEXT = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
CONTEXT.load_cert_chain("/certs/tls.crt", "/certs/tls.key")


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        self.request = CONTEXT.wrap_socket(self.request, server_side=True)
        super().setup()

    def do_GET(self):
        body = b"ok\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("0.0.0.0", 8443), Handler).serve_forever()
PY
kubectl -n tls-dest create configmap dest-code --from-file=dest.py="$WORK/dest.py" >/dev/null
dest_deploy tls-dest
dest_deploy tls-untrusted
kubectl -n tls-dest rollout status deploy/tls-dest --timeout=2m >/dev/null || fail "tls_25: tls-dest did not roll out"
kubectl -n tls-dest rollout status deploy/tls-untrusted --timeout=2m >/dev/null || fail "tls_25: tls-untrusted did not roll out"

# The pinned base images (images/Dockerfile, #273), with the e2e CA in their trust store.
CURL_BASE=$(scripts/pinned-image.sh e2e-curl)
NODE_SLIM=$(scripts/pinned-image.sh e2e-node)
JDK=$(scripts/pinned-image.sh e2e-jdk)
derive curl "$CURL_BASE" 'cat /usr/local/share/ca-certificates/mimic-e2e.crt >> /etc/ssl/certs/ca-certificates.crt'
ensure_derived_python
derive node "$NODE_SLIM" 'apt-get update && apt-get install -y --no-install-recommends ca-certificates && update-ca-certificates && rm -rf /var/lib/apt/lists/*' \
  'NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/mimic-e2e.crt'
derive jdk "$JDK" 'update-ca-certificates'

cat > "$WORK/client.py" <<'PY'
# usage: client.py <url> <host>. A urllib GET (exit 1 when it fails), then the issuer of the
# certificate the client saw, then a requests GET.
import socket
import ssl
import sys
import urllib.request

url, host = sys.argv[1], sys.argv[2]
try:
    with urllib.request.urlopen(url, timeout=10) as response:
        print(f"urllib status={response.status}")
except Exception as error:
    print(f"urllib error={type(error).__name__}: {error}")
    sys.exit(1)
with socket.create_connection((host, 443), 10) as sock:
    with ssl.create_default_context().wrap_socket(sock, server_hostname=host) as tls:
        cert = tls.getpeercert()
issuer = ",".join(value for rdn in cert["issuer"] for key, value in rdn if key == "commonName")
print(f"issuer={issuer}")
import requests

print(f"requests status={requests.get(url, timeout=10).status_code}")
PY
cat > "$WORK/client.mjs" <<'JS'
// usage: node client.mjs <url> <host>: a fetch, then the issuer of the certificate the client saw.
import tls from 'node:tls';

const [url, host] = process.argv.slice(2);
const response = await fetch(url);
await response.text();
const issuer = await new Promise((resolve, reject) => {
  const socket = tls.connect({ host, port: 443, servername: host }, () => {
    resolve(socket.getPeerCertificate().issuer.CN);
    socket.end();
  });
  socket.on('error', reject);
});
console.log(`node status=${response.status} issuer=${issuer}`);
JS
cat > "$WORK/Client.java" <<'JAVA'
// usage: java Client.java <url> <host>: an HttpClient GET, then the issuer of the certificate.
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.security.cert.X509Certificate;
import javax.net.ssl.SSLSocket;
import javax.net.ssl.SSLSocketFactory;

public class Client {
    public static void main(String[] args) throws Exception {
        URI uri = URI.create(args[0]);
        HttpResponse<String> response = HttpClient.newHttpClient()
            .send(HttpRequest.newBuilder(uri).build(), HttpResponse.BodyHandlers.ofString());
        try (SSLSocket socket = (SSLSocket) SSLSocketFactory.getDefault().createSocket(args[1], 443)) {
            socket.startHandshake();
            X509Certificate cert = (X509Certificate) socket.getSession().getPeerCertificates()[0];
            System.out.println("java status=" + response.statusCode()
                + " issuer=" + cert.getIssuerX500Principal().getName());
        }
    }
}
JAVA
kubectl -n tls-clients create configmap tls-scripts --from-file=client.py="$WORK/client.py" \
  --from-file=client.mjs="$WORK/client.mjs" --from-file=Client.java="$WORK/Client.java" \
  --from-file=only-e2e.pem="$WORK/e2e-ca.crt" >/dev/null
# Mode none (the default) passes TLS through: the clients are in discovery, and the controller's cache follows the API
# server within seconds (as in INJ-15) before their pods are admitted.
for c in curl python node jvm pinned; do
  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: $c, namespace: tls-clients}
spec: {deployment: $c, mode: discovery}
YAML
done
sleep 5
client_deploy curl "mimic-e2e-curl:$TAG"
client_deploy python "mimic-e2e-python:$TAG"
client_deploy node "mimic-e2e-node:$TAG"
client_deploy jvm "mimic-e2e-jdk:$TAG"
# SSL_CERT_FILE in the spec is kept by mimic; the file holds only the e2e CA (TLS-26).
client_deploy pinned "mimic-e2e-python:$TAG" 'env: [{name: SSL_CERT_FILE, value: /scripts/only-e2e.pem}]'
for c in curl python node jvm pinned; do
  kubectl -n tls-clients rollout status "deploy/$c" --timeout=4m >/dev/null || fail "tls_25: client $c did not roll out"
done

dest=tls-dest.tls-dest.svc
untrusted=tls-untrusted.tls-dest.svc
pinned_pod=$(tls_pod pinned)
[[ $(kubectl -n tls-clients get pod "$pinned_pod" -o jsonpath='{.spec.containers[?(@.name=="app")].env[?(@.name=="SSL_CERT_FILE")].value}') == /scripts/only-e2e.pem ]] \
  || fail "tls_26: the spec's SSL_CERT_FILE was replaced"

log "tls_25: curl, Python (urllib, requests), Node and the JDK reach the HTTPS destination through mimic"
for c in curl python node jvm; do ready_tls "$c"; done
out=$(tls_exec curl curl -sv -o /dev/null -w 'curl status=%{http_code}\n' "https://$dest/tls25/curl") \
  || fail "tls_25: curl call failed: $out"
grep -q 'curl status=200' <<<"$out" && grep -q 'mimic intermediate' <<<"$out" \
  || fail "tls_25: curl did not get 200 with a certificate of the mimic intermediate"
out=$(tls_exec python python3 /scripts/client.py "https://$dest/tls25/python" "$dest") \
  || fail "tls_25: python call failed: $out"
grep -q 'urllib status=200' <<<"$out" && grep -q 'requests status=200' <<<"$out" \
  && grep -q 'issuer=mimic intermediate' <<<"$out" || fail "tls_25: python: $out"
out=$(tls_exec node node /scripts/client.mjs "https://$dest/tls25/node" "$dest") || fail "tls_25: node call failed: $out"
grep -q 'node status=200 issuer=mimic intermediate' <<<"$out" || fail "tls_25: node: $out"
out=$(tls_exec jvm java /scripts/Client.java "https://$dest/tls25/jvm" "$dest") || fail "tls_25: jvm call failed: $out"
grep -q 'java status=200 issuer=.*CN=mimic intermediate' <<<"$out" || fail "tls_25: jvm: $out"
for c in curl python node jvm; do
  pod=$(tls_pod "$c")
  tls_line tls-clients "$pod" '.target=="access" and .tls==true and .method=="GET" and .path=="/tls25/'"$c"'" and .status==200 and .authority=="'"$dest"'"' \
    || { kubectl -n tls-clients logs "$pod" -c mimic-sidecar | grep '"target":"access"' >&2 || true; fail "tls_25: no decrypted exchange line with tls true for $c"; }
done

rc=0; out=$(tls_exec curl curl -sS -o /dev/null "https://$untrusted/tls25/untrusted") || rc=$?
[[ $rc == 60 ]] || fail "tls_25: curl to the unknown CA exited $rc, want 60 as without mimic: $out"
rc=0; tls_exec curl curl -sS -o /dev/null "https://$untrusted/tls25/untrusted" >/dev/null || rc=$?
[[ $rc == 60 ]] || fail "tls_25: the second call to the unknown CA exited $rc, want 60"
curl_pod=$(tls_pod curl)
tls_line tls-clients "$curl_pod" '.target=="access" and .protocol=="tls" and .sni=="'"$untrusted"'" and .interception=="upstream_untrusted"' \
  || fail "tls_25: no connection line interception upstream_untrusted for $untrusted"
[[ $(tls_count tls-clients "$curl_pod" '.message=="tls passthrough" and .sni=="'"$untrusted"'"') == 1 ]] \
  || fail "tls_25: the passthrough WARN is not logged exactly once for $untrusted"
[[ $(tls_count tls-clients "$curl_pod" '.level=="WARN" and .message=="tls passthrough" and .reason=="upstream_untrusted"') == 1 ]] \
  || fail "tls_25: the WARN does not name reason upstream_untrusted"

log "tls_25: spec.tls.exclude: a MimicWorkload naming the destination makes the next pod's connections excluded"
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: excluded, namespace: tls-clients}
spec: {deployment: excluded, mode: discovery, tls: {exclude: [$dest]}}
YAML
# The controller's MimicWorkload cache follows the API server within seconds (as in INJ-15).
sleep 5
client_deploy excluded "mimic-e2e-curl:$TAG"
kubectl -n tls-clients rollout status deploy/excluded --timeout=4m >/dev/null || fail "tls_25: the excluded client did not roll out"
excluded_pod=$(tls_pod excluded)
[[ $(kubectl -n tls-clients get pod "$excluded_pod" -o jsonpath='{.spec.initContainers[?(@.name=="mimic-sidecar")].env[?(@.name=="MIMIC_TLS_EXCLUDE")].value}') == "$dest" ]] \
  || fail "tls_25: the pod does not carry MIMIC_TLS_EXCLUDE from the MimicWorkload"
ready_tls excluded
out=$(tls_exec excluded curl -sv -o /dev/null -w 'curl status=%{http_code}\n' "https://$dest/tls25/excluded") \
  || fail "tls_25: the excluded call failed: $out"
grep -q 'curl status=200' <<<"$out" && grep -q 'mimic e2e test CA' <<<"$out" \
  || fail "tls_25: the excluded connection did not reach the destination's own certificate"
tls_line tls-clients "$excluded_pod" '.target=="access" and .protocol=="tls" and .sni=="'"$dest"'" and .interception=="excluded"' \
  || fail "tls_25: the connection is not logged as interception excluded"

log "tls_26: a client trusting only the e2e CA: client_rejected once, then the destination's own certificate"
ready_tls pinned
rc=0; out=$(tls_exec pinned python3 /scripts/client.py "https://$dest/tls26/first" "$dest") || rc=$?
[[ $rc != 0 ]] || fail "tls_26: the first call succeeded, so mimic's certificate was accepted by a client that trusts only the e2e CA"
# The failure must be the trust decision (mimic's root is not in the client's store), not another verification error.
grep -Eq 'unable to get local issuer|self-signed certificate in certificate chain' <<<"$out" \
  || fail "tls_26: the first call failed for another reason than the untrusted mimic root: $out"
out=$(tls_exec pinned python3 /scripts/client.py "https://$dest/tls26/second" "$dest") \
  || fail "tls_26: the second call failed: $out"
grep -q 'urllib status=200' <<<"$out" && grep -q 'issuer=mimic e2e test CA' <<<"$out" \
  || fail "tls_26: the second call did not get the destination's own certificate: $out"
pinned_pod=$(tls_pod pinned)
tls_line tls-clients "$pinned_pod" '.level=="WARN" and .message=="tls passthrough" and .reason=="client_rejected"' \
  || fail "tls_26: no WARN tls passthrough with reason client_rejected"
[[ $(tls_count tls-clients "$pinned_pod" '.message=="tls passthrough"') == 1 ]] \
  || fail "tls_26: the passthrough WARN is not logged exactly once"
tls_line tls-clients "$pinned_pod" '.target=="access" and .interception=="client_rejected" and .sni=="'"$dest"'"' \
  || fail "tls_26: no connection line interception client_rejected"

# The sidecar API (spec §7.2): a token bound to a pod of deployment curl is refused for another name.
log "tls_26: the sidecar API refuses a token for another deployment (403); the token and the key appear in no log"
kubectl -n "$NS" port-forward svc/$RELEASE-controller 18444:8444 >/dev/null 2>&1 &
PIDS+=("$!")
secret_key 'ca\.crt' | base64 -d > "$WORK/webhook-ca.crt"
openssl ecparam -name prime256v1 -genkey -noout -out "$WORK/sidecar.key" 2>/dev/null
pubkey=$(openssl pkey -in "$WORK/sidecar.key" -pubout -outform DER | base64 -w0)
token=$(kubectl -n tls-clients create token default --audience mimic.platform.io \
  --bound-object-kind Pod --bound-object-name "$curl_pod" --duration 10m) || fail "tls_26: cannot create a token"
# sidecar_api <deployment>: the status of an intermediate request with the token bound to $curl_pod.
sidecar_api() {
  curl -s -o /dev/null -w '%{http_code}' --cacert "$WORK/webhook-ca.crt" \
    --resolve "$RELEASE-controller.$NS.svc:18444:127.0.0.1" -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' -d "{\"deployment\":\"$1\",\"public_key\":\"$pubkey\"}" \
    "https://$RELEASE-controller.$NS.svc:18444/v1/tls/intermediate"
}
for _ in $(seq 30); do [[ $(sidecar_api curl) == 200 ]] && break; sleep 1; done
[[ $(sidecar_api curl) == 200 ]] || fail "tls_26: the sidecar API did not issue an intermediate to the curl pod"
[[ $(sidecar_api other) == 403 ]] || fail "tls_26: the sidecar API accepted a token for another deployment"
logs="$WORK/all.log"
{
  for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o name); do
    kubectl -n "$NS" logs "$p" --all-containers
  done
  for p in $(kubectl -n tls-clients get pods -o name); do kubectl -n tls-clients logs "$p" --all-containers; done
} > "$logs"
if found -F "$token" "$logs"; then fail "tls_26: the projected token appears in a log line"; fi
if found -F "$pubkey" "$logs"; then fail "tls_26: the posted public key appears in a log line"; fi
if found 'PRIVATE KEY' "$logs"; then fail "tls_26: a PRIVATE KEY appears in a log line"; fi
grep -q '"target":"sidecar_api"' "$logs" || fail "tls_26: no sidecar_api log line"

log "tls_24: the seed survives a controller restart; the test namespaces are removed"
kubectl -n "$NS" rollout restart deploy/$RELEASE-controller >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
wait_for 60 controller_settled "$NS" || fail "tls_24: a stopping controller pod did not go away"
[[ $(seed_of) == "$seed0" ]] || fail "tls_24: the seed changed across a controller restart"
kubectl -n tls-clients delete pods --all --wait=false >/dev/null
kubectl delete namespace tls-clients tls-dest --wait=false >/dev/null

# --- Endpoint discovery (F4, F5, spec §6, §7, §12.5 DSC-20, DSC-22, CTL-20, CTL-21) ---------------------------------------
# The CRD takes spec.discovery.redact: an entry with /, an empty entry and 65 entries are refused.
}

sec_discovery_ctl() {
log "dsc_20: the CRD accepts spec.discovery.redact and rejects an entry with /, an empty entry and 65 entries"
accepted "a MimicWorkload with spec.discovery.redact" workload dsc20-ok \
  "spec: {deployment: api, discovery: {redact: [x-tenant-key, pin]}}"
kubectl -n default delete mimicworkload dsc20-ok --ignore-not-found >/dev/null
denied "a spec.discovery.redact entry with /" workload dsc20-slash "spec: {deployment: api, discovery: {redact: [a/b]}}"
denied "an empty spec.discovery.redact entry" workload dsc20-empty 'spec: {deployment: api, discovery: {redact: [""]}}'
accepted "a MimicWorkload with spec.discovery.paths" workload pth08-ok \
  "spec: {deployment: api, discovery: {paths: ['/products/{sku}', /products/product-search-1, 'users.shop.svc:8080/users/{id}']}}"
kubectl -n default delete mimicworkload pth08-ok --ignore-not-found >/dev/null
denied "a spec.discovery.paths entry without a slash" workload pth08-word "spec: {deployment: api, discovery: {paths: [products]}}"
denied "a spec.discovery.paths entry with a query" workload pth08-query "spec: {deployment: api, discovery: {paths: ['/a?b=c']}}"
denied "65 spec.discovery.paths entries" workload pth08-many \
  "spec: {deployment: api, discovery: {paths: [$(printf '/p%s,' {1..64})/p65]}}"
denied "65 spec.discovery.redact entries" workload dsc20-many \
  "spec: {deployment: api, discovery: {redact: [$(seq -s, -f 'r%g' 0 64)]}}"


# fetch_merged: the merged report of the users deployment, from the read API, into $WORK/merged.json.
# Fails while the controller has none (404) or the forward is broken.
fetch_merged() { curl -fs --max-time 10 localhost:18082/v1/workloads/disc-22/users/report > "$WORK/merged.json"; }
# merged_pods: the pods the controller has seen push for the users deployment, one per line.
merged_pods() { curl -fs --max-time 10 localhost:18082/v1/workloads/disc-22/users | jq -r '.pods | keys[]'; }
# merged_count <method>: the 200s of <method> /users/{users_id} (inbound) in $WORK/merged.json.
merged_count() {
  endpoints "$WORK/merged.json" | jq --arg m "$1" \
    '[.[] | select(.direction == "inbound" and .method == $m and .template == "/users/{users_id}") | .stats.statuses["200"] // 0] | add // 0'
}
# merged_templates: the inbound endpoints of $WORK/merged.json, one "method template" per line, sorted.
merged_templates() { endpoints "$WORK/merged.json" | jq -r '.[] | select(.direction == "inbound") | "\(.method) \(.template)"' | sort; }
# wait_merged <get 200s> <put 200s> <seconds>: polls the read API until the merged counts are exactly those.
wait_merged() {
  local end=$((SECONDS + $3))
  while (( SECONDS < end )); do
    if fetch_merged 2>/dev/null && [[ $(merged_count GET) == "$1" && $(merged_count PUT) == "$2" ]]; then return 0; fi
    sleep 3
  done
  return 1
}

# The e2e apps (scripts/e2e/apps): B, the users API with two replicas behind the Service users, in an
# enabled namespace; A (front) forwards to B, and the client calls A, in a namespace mimic does not inject.
log "dsc_20: a newly created pod gets the sorted union of the MimicWorkloads' redact names; a deployment without one gets none"
ns_fresh disc-22-client
ns_fresh disc-22 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: users-a, namespace: disc-22}
spec: {deployment: users, mode: discovery, discovery: {redact: [x-tenant-key, pin]}}
---
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: users-b, namespace: disc-22}
spec: {deployment: users, mode: discovery, discovery: {redact: [pin, badge]}}
YAML
# The controller's MimicWorkload cache follows the API server within seconds (as in INJ-15).
sleep 5
for ns in disc-22 disc-22-client; do
  kubectl -n "$ns" create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
done
kubectl -n disc-22 apply -f scripts/e2e/apps/users.yaml >/dev/null
kubectl -n disc-22-client apply -f scripts/e2e/apps/front.yaml >/dev/null
deploy_sleeper disc-22 plain
kubectl -n disc-22 rollout status deploy/users --timeout=3m \
  || { kubectl -n disc-22 describe pods -l app=users >&2 || true; fail "dsc_22: deployment users did not roll out"; }
kubectl -n disc-22 rollout status deploy/plain --timeout=3m >/dev/null || fail "dsc_20: deployment plain did not roll out"
kubectl -n disc-22-client rollout status deploy/front --timeout=3m >/dev/null || fail "dsc_22: deployment front did not roll out"
kubectl -n disc-22-client wait --for=condition=Ready pod/client --timeout=180s >/dev/null || fail "dsc_22: client pod not Ready"
for p in $(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}'); do
  [[ $(jp disc-22 "$p" '{.spec.initContainers[?(@.name=="mimic-sidecar")].env[?(@.name=="MIMIC_DISCOVERY_REDACT_NAMES")].value}') == badge,pin,x-tenant-key ]] \
    || fail "dsc_20: pod $p does not carry MIMIC_DISCOVERY_REDACT_NAMES=badge,pin,x-tenant-key"
done
plain_pod=$(kubectl -n disc-22 get pods -l app=plain -o jsonpath='{.items[0].metadata.name}')
has_mimic disc-22 app=plain || fail "dsc_20: the plain deployment was not injected"
[[ -z $(jp disc-22 "$plain_pod" '{.spec.initContainers[?(@.name=="mimic-sidecar")].env[?(@.name=="MIMIC_DISCOVERY_REDACT_NAMES")].value}') ]] \
  || fail "dsc_20: a deployment without a MimicWorkload carries MIMIC_DISCOVERY_REDACT_NAMES"

log "dsc_22: calls through A to /users/<id> with a canary token, an x-tenant-key canary and JSON bodies show up per pod, redacted"
token="dsc22-token-$(openssl rand -hex 12)"
tenant="dsc22-tenant-$(openssl rand -hex 12)"
secret="dsc22-password-$(openssl rand -hex 12)"
canaries=("$token" "$tenant" "$secret")
# kube-proxy programs a Ready endpoint a little after the rollout reports it: warm up through the Service
# until each pod has logged a request of its own, so that the calls below reach both pods. The
# readiness probes log /users/0 (from the pod itself), so the warm-up path is /users/9999 (numeric, so that it joins the {users_id} template).
warm_seen() {
  local seen=0 p app_log
  for p in $(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}'); do
    app_log=$(kubectl -n disc-22 logs "$p" -c app) || fail "disc_22: cannot read the log of $p"
    if found -F '"path": "/users/9999"' <<<"$app_log"; then seen=$((seen + 1)); fi
  done
  echo "$seen"
}
# warm_ok counts the calls that got a 200: they are recorded like any other (CTL-20 counts them).
warm_ok=0
for _ in $(seq 60); do
  if kubectl -n disc-22-client exec client -- python3 -c \
    'import urllib.request; urllib.request.urlopen("http://front.disc-22-client.svc:8080/front/users/9999", timeout=5).read()' \
    >/dev/null 2>&1; then warm_ok=$((warm_ok + 1)); fi
  [[ $(warm_seen) == 2 ]] && break
  sleep 1
done
[[ $(warm_seen) == 2 ]] || fail "dsc_22: the Service does not reach both pods"
# 40 GETs and 5 PUTs (a canary in the JSON body), spread over both pods; the client counts its 200s.
batch=$(kubectl -n disc-22-client exec -i client -- python3 - "$token" "$tenant" "$secret" <<'PY'
import json, sys, urllib.request
token, tenant, secret = sys.argv[1:4]
base = "http://front.disc-22-client.svc:8080/front/users"
ids = [str(n) for n in range(1, 40)] + ["3f2b9c1d-8a7e-4c5b-9d6e-1a2b3c4d5e6f"]
auth = {"Authorization": f"Bearer {token}", "X-Tenant-Key": tenant}
gets = puts = 0
for uid in ids:
    with urllib.request.urlopen(urllib.request.Request(f"{base}/{uid}", headers=auth), timeout=10) as r:
        r.read()
        gets += r.status == 200
for uid in ids[:5]:
    body = json.dumps({"name": "user " + uid, "password": secret}).encode()
    headers = dict(auth, **{"Content-Type": "application/json"})
    with urllib.request.urlopen(urllib.request.Request(f"{base}/{uid}", data=body, method="PUT", headers=headers), timeout=10) as r:
        r.read()
        puts += r.status == 200
print(gets, puts)
PY
) || fail "dsc_22: the calls through front failed"
[[ $batch == "40 5" ]] || fail "dsc_22: the client got '$batch' 200s for 40 GETs and 5 PUTs"
want_get=$((warm_ok + 40))
want_put=5

dsc_pods=$(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}')
# What each pod's /discovery holds now, before the pushes: used for the canary checks (it holds only what
# the pod has not shipped yet, DSC-22 as amended by CTL-20).
for p in $dsc_pods; do sidecar_get disc-22 "$p" /discovery > "$WORK/discovery-$p.json"; done
# What each pod's own log says it answered: the merged report must be the sum of both.
pod_gets() {
  kubectl -n disc-22 logs "$1" -c app \
    | jq -R -s 'split("\n") | map(fromjson? | select(. != null and .method == "GET" and .status == 200 and (.path | startswith("/users/")) and .path != "/users/0")) | length'
}
# users_ready <report file>: GET /users/{users_id} has a 200, a response schema with a name, samples whose
# x-tenant-key (a name of spec.discovery.redact) is mimic-secret and whose Authorization is Bearer mimic-token (PLH-10).
users_ready() {
  endpoints "$1" | jq -e '
    .[] | select(.direction == "inbound" and .method == "GET" and .template == "/users/{users_id}")
    | select((.stats.statuses["200"] // 0) > 0
      and ((.stats.observed.response.bodies["application/json"].json.object.props // {}) | has("name"))
      and ((.stats.samples | length) > 0)
      and ([.stats.samples[].request.headers[] | select((.[0] | ascii_downcase) == "x-tenant-key") | .[1]] | any(. == "mimic-secret"))
      and ([.stats.samples[].request.headers[] | select((.[0] | ascii_downcase) == "authorization") | .[1]] | any(. == "Bearer mimic-token")))
  ' >/dev/null
}
log "ctl_20: within 2 push intervals the merged report, read through the controller, holds the calls of both pods"
ui_forward
# Default push interval (30 s, the first push jittered within it): two intervals plus the request time.
wait_merged "$want_get" "$want_put" 120 \
  || { echo "ctl_20: merged GET $(merged_count GET) of $want_get, PUT $(merged_count PUT) of $want_put" >&2; \
       kubectl -n disc-22 logs "$(echo $dsc_pods | cut -d' ' -f1)" -c mimic-sidecar --tail=30 >&2 || true; \
       fail "ctl_20: the merged report does not hold $want_get GETs and $want_put PUTs with a 200"; }
users_ready "$WORK/merged.json" || fail "ctl_20: the merged report has no GET /users/{users_id} with a response schema and redacted samples"
endpoints "$WORK/merged.json" | jq -e '.[] | select(.direction == "inbound" and .method == "PUT" and .template == "/users/{users_id}")
  | select((.stats.samples | length) > 0 and ((.stats.observed.response.bodies["application/json"].json.object.props // {}) | has("updated")))' >/dev/null \
  || fail "ctl_20: the merged report has no PUT /users/{users_id} with a response schema and samples"
[[ $(merged_templates) == $'GET /users/{users_id}\nPUT /users/{users_id}' ]] \
  || fail "ctl_20: the merged inbound endpoints are not GET and PUT /users/{users_id}: $(merged_templates | tr '\n' ';')"
# The union of the pods: both pods answered, and the merged count is the sum of what each answered.
sum_gets=0
for p in $dsc_pods; do
  n=$(pod_gets "$p")
  (( n > 0 )) || fail "ctl_20: pod $p answered no GET /users/<id>"
  sum_gets=$((sum_gets + n))
done
[[ $sum_gets == "$want_get" ]] || fail "ctl_20: the pods answered $sum_gets GETs, the client got $want_get 200s"
[[ $(merged_pods | sort | tr '\n' ' ') == "$(echo $dsc_pods | tr ' ' '\n' | sort | tr '\n' ' ')" ]] \
  || fail "ctl_20: the controller does not list both pods: $(merged_pods | tr '\n' ' ')"
cp "$WORK/merged.json" "$WORK/merged-first.json"
merged_templates > "$WORK/templates-first.txt"

# wait_status <jq expression> <seconds>: polls until the expression holds for the status.discovery of users-a
# and users-b, the MimicWorkloads of the users deployment.
wait_status() {
  local end=$((SECONDS + $2)) w ok
  while (( SECONDS < end )); do
    ok=1
    for w in users-a users-b; do
      kubectl -n disc-22 get mimicworkload "$w" -o json 2>/dev/null | jq -e ".status.discovery | $1" >/dev/null || ok=0
    done
    (( ok )) && return 0
    sleep 2
  done
  return 1
}
log "ctl_20: within MIMIC_STATUS_INTERVAL more the MimicWorkloads show endpoints.inbound 2, pods 2 and a lastPushTime"
# The merged report exists (ctl_20 above), so the status needs one status interval (30 s by default; a replica
# may have just missed the push, so two), the apply, and a margin for a slow runner.
status_wait=$((2 * 30 + 60))
wait_status '.endpoints.inbound == 2 and .pods == 2 and (.lastPushTime | test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z$"))' "$status_wait" \
  || { echo "ctl_20: status after ${status_wait}s: $(kubectl -n disc-22 get mimicworkload -o jsonpath='{.items[*].status}')" >&2; \
       kubectl -n "$NS" logs deploy/$RELEASE-controller --all-pods --tail=200 2>&1 | grep -i 'status' | tail -20 >&2 || true; \
       fail "ctl_20: the status of users-a and users-b is not endpoints.inbound 2, pods 2 with a lastPushTime within ${status_wait}s"; }
status_row=$(kubectl -n disc-22 get mimicworkload users-a --no-headers) || fail "ctl_19: cannot print users-a"
read -r -a row <<< "$status_row"
[[ ${row[5]:-} =~ ^[0-9]+$ && ${row[1]} == discovery && ${row[2]} == 2 && ${row[3]} == 2 && ${row[4]} =~ ^[0-9]+[smhd]([0-9]+[smhd])?$ ]] \
  || fail "ctl_20: kubectl get mimicworkload prints '$status_row', want Mode discovery, Endpoints 2, Pods 2 and a Last push age"
# A deployment without data prints 0 in the Endpoints column, not a blank (the CRD defaults endpoints.inbound).
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: idle, namespace: disc-22}
spec: {deployment: idle}
YAML
end=$((SECONDS + 90)); idle_row=""
while (( SECONDS < end )); do
  idle_row=$(kubectl -n disc-22 get mimicworkload idle --no-headers 2>/dev/null) || idle_row=""
  read -r -a row <<< "$idle_row"
  [[ ${row[2]:-} == 0 ]] && break
  sleep 2
done
[[ ${row[2]:-} == 0 ]] || fail "ctl_19: a MimicWorkload without data prints '$idle_row', want 0 in the Endpoints column"
header=$(kubectl -n disc-22 get mimicworkload users-a | awk 'NR == 1')
[[ $header == *"MODE"*"ENDPOINTS"*"PODS"*"LAST PUSH"* ]] || fail "ctl_19: the printed columns are '$header'"
kubectl -n disc-22 get mimicworkload users-a -o json --show-managed-fields \
  | jq -e '[.metadata.managedFields[] | select(.manager == "mimic-controller" and .operation == "Apply" and .subresource == "status")] | length == 1' >/dev/null \
  || fail "ctl_18: the status is not managed by mimic-controller through a server-side apply on the status subresource"

# No canary in any /discovery output or pod log (DSC-22, DSC-15).
for p in $dsc_pods; do
  for c in "${canaries[@]}"; do
    if found -F "$c" "$WORK/discovery-$p.json"; then fail "dsc_22: a canary appears in the /discovery of $p"; fi
  done
done
# PLH-10: a request to /reset/<JWT-shaped value> through the injected users app. Its sidecar's access line shows
# /reset/mimic-jwt and never the JWT (the app's own log holds the raw path and is not read here).
b64u() { printf '%s' "$1" | base64 -w0 | tr '+/' '-_' | tr -d '='; }
plh_jwt="$(b64u '{"alg":"HS256","typ":"JWT"}').$(b64u "{\"sub\":\"plh10-$(openssl rand -hex 6)\"}").$(openssl rand -hex 16)"
kubectl -n disc-22-client exec client -- python3 -c '
import sys, urllib.error, urllib.request
try:
    urllib.request.urlopen("http://users.disc-22.svc:8080/reset/" + sys.argv[1], timeout=10).read()
except urllib.error.HTTPError:
    pass
' "$plh_jwt" || fail "plh_10: the request to /reset/<JWT> failed"
sleep 2
for p in $dsc_pods; do kubectl -n disc-22 logs "$p" -c mimic-sidecar --tail=-1; done > "$WORK/plh10-sidecar.log"
found -F -e '"path":"/reset/mimic-jwt"' "$WORK/plh10-sidecar.log" || fail "plh_10: no sidecar access line for /reset/mimic-jwt: not found"
if found -F -e "$plh_jwt" "$WORK/plh10-sidecar.log"; then fail "plh_10: the JWT is in a sidecar log: found"; fi
{
  for p in $dsc_pods; do kubectl -n disc-22 logs "$p" --all-containers; done
  kubectl -n disc-22-client logs deploy/front --all-containers
  kubectl -n disc-22-client logs client
} > "$WORK/dsc22.log"
for c in "${canaries[@]}"; do
  if found -F "$c" "$WORK/dsc22.log"; then fail "dsc_22: a canary appears in a pod log"; fi
done
# The merged report, every value in Valkey and the controller's logs hold no canary either (CTL-20).
valkey_dump > "$WORK/valkey.dump" || fail "ctl_20: cannot read the Valkey values"
[[ -s $WORK/valkey.dump ]] || fail "ctl_20: the Valkey dump is empty"
kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --all-containers --tail=-1 > "$WORK/controller.log"
for c in "${canaries[@]}"; do
  if found -F "$c" "$WORK/merged.json"; then fail "ctl_20: a canary appears in the merged report"; fi
  if found -F "$c" "$WORK/valkey.dump"; then fail "ctl_20: a canary appears in a Valkey value"; fi
  if found -F "$c" "$WORK/controller.log"; then fail "ctl_20: a canary appears in the controller logs"; fi
done
# PLH-10: the merged inbound report holds no legacy marker (the e2e deployments are not authority scopes).
jq -e '[.. | strings | select(contains("<redacted>"))] | length == 0' "$WORK/merged.json" >/dev/null \
  || fail "plh_10: the merged report of the e2e deployment holds <redacted>"
# The logs explain the traffic: B logs its GETs, A logs its forwarded calls.
jq -R -e 'fromjson? | select(.app == "users" and .method == "GET" and .status == 200 and (.path | startswith("/users/")))' \
  "$WORK/dsc22.log" >/dev/null || fail "dsc_22: no access line for GET /users/<id> in the users pods"
jq -R -e 'fromjson? | select(.app == "front" and .method == "GET" and .status == 200 and (.path | startswith("/front/users/")))' \
  "$WORK/dsc22.log" >/dev/null || fail "dsc_22: no access line for the forwarded calls in front"

# dsc_templates <pods...>: the inbound endpoints of each pod's /discovery, one "pod method template" per line.
dsc_templates() {
  local p
  for p in "$@"; do
    sidecar_get disc-22 "$p" /discovery > "$WORK/templates-$p.json"
    endpoints "$WORK/templates-$p.json" | jq -r '.[] | select(.direction == "inbound") | "\(.method) \(.template)"' \
      | sed "s/^/$p /"
  done | sort
}
# not_found_total <pods...>: the sum over the pods of mimic_discovery_exchanges_total{direction="inbound",result="not_found"}.
not_found_total() {
  local total=0 p n
  for p in "$@"; do
    n=$(sidecar_metrics disc-22 "$p" \
      | awk 'index($0, "mimic_discovery_exchanges_total{direction=\"inbound\",result=\"not_found\"}") == 1 { printf "%d\n", $2 }' \
      | tail -1)
    total=$((total + ${n:-0}))
  done
  echo "$total"
}

log "dsc_22: a 404 storm on random root paths, through front, creates no endpoint"
before_tpl=$(dsc_templates $dsc_pods) || fail "dsc_22: cannot read the endpoints before the storm"
before_404=$(not_found_total $dsc_pods)
hits=$(kubectl -n disc-22-client exec -i client -- python3 - <<'PY'
import os, urllib.error, urllib.request
hits = 0
for _ in range(100):
    try:
        urllib.request.urlopen(f"http://front.disc-22-client.svc:8080/front/{os.urandom(8).hex()}", timeout=10).read()
    except urllib.error.HTTPError as e:
        hits += e.code == 404
print(hits)
PY
) || fail "dsc_22: the 404 storm failed"
[[ $hits == 100 ]] || fail "dsc_22: $hits of 100 random root paths answered 404"
after_404=$before_404
for _ in $(seq 20); do
  after_404=$(not_found_total $dsc_pods)
  (( after_404 >= before_404 + 100 )) && break
  sleep 1
done
(( after_404 >= before_404 + 100 )) || fail "dsc_22: the 404s were not counted as not_found ($before_404 -> $after_404)"
after_tpl=$(dsc_templates $dsc_pods) || fail "dsc_22: cannot read the endpoints after the storm"
[[ $after_tpl == "$before_tpl" ]] || fail "dsc_22: the 404 storm changed the endpoints"

log "ctl_21: a deleted pod's data stays in the merged report"
gone=$(echo $dsc_pods | cut -d' ' -f1)
kubectl -n disc-22 delete pod "$gone" --wait >/dev/null || fail "ctl_21: cannot delete pod $gone"
kubectl -n disc-22 rollout status deploy/users --timeout=3m >/dev/null || fail "ctl_21: users did not recover from the deleted pod"
# The pod flushed at SIGTERM: nothing was pending, so the count is the same, and its pod entry stays.
fetch_merged || fail "ctl_21: cannot read the merged report after the pod was deleted"
[[ $(merged_count GET) == "$want_get" && $(merged_count PUT) == "$want_put" ]] \
  || fail "ctl_21: deleting pod $gone changed the merged counts to $(merged_count GET) and $(merged_count PUT)"
pods_now=$'\n'$(merged_pods)$'\n'
[[ $pods_now == *$'\n'"$gone"$'\n'* ]] || fail "ctl_21: the deleted pod $gone is gone from the controller's list"

log "ctl_21: churn: a rollout and a deleted controller pod, with traffic before, during and after"
# The pods of the status count for 30 s after their last push, and the status is applied every 5 s.
install --set controller.status.podWindow=30s --set controller.status.interval=5s \
  || fail "ctl_21: helm upgrade with MIMIC_STATUS_POD_WINDOW=30s"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "ctl_21: the controller did not roll out"
# The client calls for 210 s on ids of its own (100000 and up) and counts the 200s it gets. The truth for
# the merged count is what B answered: its access lines, streamed from every pod of the rollout, those of
# the pods that are deleted included. A rollout may cut a connection after the pod answered, so the client
# can miss a 200 that B sent (and the sidecar recorded); it can never see one B did not send.
old_pods=$(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}')
mkdir -p "$WORK/churn-logs"
(
  while true; do
    # The names go to a file, not to a command substitution: a kubectl that ends early (141, SIGPIPE, or any error
    # while the pods are changing) is then only a loop that lists nothing this second, not a failure of the script.
    kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}' >"$WORK/churn-pods" 2>/dev/null || true
    for p in $(cat "$WORK/churn-pods"); do
      [[ -e "$WORK/churn-logs/$p.seen" ]] && continue
      : > "$WORK/churn-logs/$p.seen"
      # Until a stream ends cleanly (the container exited): one that fails, while the container is still
      # starting for instance, starts again from the first line, in a file of its own (a file is never
      # truncated, so the lines of a pod that is deleted meanwhile are kept; the longest file of a pod counts).
      ( n=0; until kubectl -n disc-22 logs -f "$p" -c app > "$WORK/churn-logs/$p.$((n += 1)).log" 2>/dev/null; do sleep 1; done ) &
    done
    sleep 1
  done
) &
streams_pid=$!
PIDS+=("$streams_pid")
kubectl -n disc-22-client exec -i client -- python3 - 210 > "$WORK/churn.out" <<'PY' &
import sys, time, urllib.request
end = time.time() + int(sys.argv[1])
ok = n = 0
while time.time() < end:
    n += 1
    try:
        with urllib.request.urlopen(f"http://front.disc-22-client.svc:8080/front/users/{n % 50 + 100000}", timeout=15) as r:
            r.read()
            ok += r.status == 200
    except Exception:
        pass
    time.sleep(0.1)
print(ok)
PY
churn_pid=$!
PIDS+=("$churn_pid")
sleep 20
kubectl -n disc-22 rollout restart deploy/users >/dev/null
kubectl -n disc-22 rollout status deploy/users --timeout=3m >/dev/null || fail "ctl_21: users did not roll out"
controller_gone=$(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o jsonpath='{.items[0].metadata.name}')
kubectl -n "$NS" delete pod "$controller_gone" --wait=false >/dev/null || fail "ctl_21: cannot delete controller pod $controller_gone"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "ctl_21: the controller did not recover"
# The traffic goes on. The pods of the rollout must have pushed (their names are not those from before), and
# then the old pods leave the status after their window: pods 2 on the old pods alone would pass too early.
new_pods=$(comm -13 <(printf '%s\n' $old_pods | sort) \
  <(kubectl -n disc-22 get pods -l app=users -o go-template='{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' | sort))
[[ $(echo "$new_pods" | wc -w) == 2 ]] || fail "ctl_21: expected 2 new users pods after the rollout, got '$new_pods' (old: $old_pods)"
ui_forward
pushed=0
for _ in $(seq 60); do
  if pods_listed=$(merged_pods 2>/dev/null) && [[ -z $(comm -23 <(echo "$new_pods" | sort) <(echo "$pods_listed" | sort)) ]]; then pushed=1; break; fi
  sleep 2
done
(( pushed )) || fail "ctl_21: the new pods $new_pods did not push: $(merged_pods | tr '\n' ' ')"
wait_status '.pods == 2 and .endpoints.inbound == 2' 120 \
  || fail "ctl_21: status.discovery.pods did not come back to 2 with the same endpoints: $(kubectl -n disc-22 get mimicworkload -o jsonpath='{.items[*].status}')"
wait "$churn_pid" || fail "ctl_21: the client of the churn failed"
churn_ok=$(cat "$WORK/churn.out")
[[ $churn_ok =~ ^[0-9]+$ ]] && (( churn_ok > 100 )) || fail "ctl_21: the churn client got '$churn_ok' 200s"
# The streams of the pods still running hold their last lines a moment after the last answer.
sleep 5
kill_tree "$streams_pid"
# Only the ids of the churn (100000 to 100049, exactly): no earlier step uses them (1 to 39 and 9999).
b_ok=0
for pod in $(ls "$WORK"/churn-logs | sed -n 's/^\(.*\)\.[0-9]*\.log$/\1/p' | sort -u); do
  best=0
  for f in "$WORK/churn-logs/$pod".*.log; do
    n=$(jq -R -s 'split("\n") | map(fromjson? | select(. != null and .method == "GET" and .status == 200 and (.path | test("^/users/1000[0-4][0-9]$")))) | length' "$f") || n=0
    (( n > best )) && best=$n
  done
  b_ok=$((b_ok + best))
done
[[ $b_ok =~ ^[0-9]+$ ]] || fail "ctl_21: cannot count the 200s B answered: '$b_ok'"
echo "ctl_21: the client got $churn_ok 200s, B answered $b_ok" >&2
(( churn_ok <= b_ok )) || fail "ctl_21: the client got $churn_ok 200s, more than the $b_ok B answered"
ui_forward
# Every 200 the client received must be counted (nothing lost at SIGTERM) and nothing counted twice, so the
# merged count is at most what B answered. A rollout that cuts a connection after B answered can also cost the
# sidecar the exchange it was relaying, and the client the answer: the gap below B's count is accepted, and
# printed, only up to the 200s the client did not receive.
base_get=$want_get
min_get=$((base_get + churn_ok))
max_get=$((base_get + b_ok))
wait_merged "$max_get" "$want_put" 90 || true
fetch_merged || fail "ctl_21: cannot read the merged report after the churn"
got_get=$(merged_count GET)
echo "ctl_21: merged GET $got_get, between $min_get (the client's 200s) and $max_get (B's)" >&2
(( got_get >= min_get && got_get <= max_get )) \
  || fail "ctl_21: merged GET $got_get is not in [$min_get, $max_get] (B answered $b_ok, the client got $churn_ok)"
[[ $(merged_count PUT) == "$want_put" ]] || fail "ctl_21: merged PUT $(merged_count PUT), expected $want_put"
[[ $(merged_templates) == "$(cat "$WORK/templates-first.txt")" ]] \
  || fail "ctl_21: the endpoints changed during the churn: $(merged_templates | tr '\n' ';')"

# --- SHP-03 (F, #615): mimic_store_sessions_total{end="final"|"expired"} across SIGTERM and SIGKILL ----------------
# ctl_21 left MIMIC_STATUS_POD_WINDOW=30s and MIMIC_STATUS_INTERVAL=5s on the controller.
log "shp_03: mimic_store_sessions_total counts final (SIGTERM) and expired (abrupt delete) sessions"
shp_sessions_sum() {
  local end_label=$1 total=0 p pid val ok port=18095
  for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o jsonpath='{.items[*].metadata.name}'); do
    port=$((port + 1))
    kubectl -n "$NS" port-forward "pod/$p" "$port:8081" >/dev/null 2>&1 &
    pid=$!
    ok=0
    val=0
    for _ in 1 2 3 4 5 6 7 8; do
      if body=$(curl -fs --max-time 3 "http://localhost:$port/metrics" 2>/dev/null); then
        val=$(awk -v e="$end_label" '$0 ~ "^mimic_store_sessions_total\\{end=\"" e "\"\\}" { s += $2 } END { printf "%d", s+0 }' <<< "$body")
        ok=1
        break
      fi
      sleep 1
    done
    kill "$pid" >/dev/null 2>&1 || true
    wait "$pid" >/dev/null 2>&1 || true
    (( ok )) || return 1
    total=$((total + val))
  done
  echo "$total"
}

shp_final_before=$(shp_sessions_sum final) || fail "shp_03: cannot read mimic_store_sessions_total{end=\"final\"}"
shp_old_pods=$(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}')
shp_old_n=$(wc -w <<< "$shp_old_pods")

# Check 1: graceful SIGTERM rollout restart increments end="final" and does not expire the restarted pods.
# Idle sidecars push nothing (§11.1, #615) and ctl_21 left the pods idle: the 30 s window of one pod can close
# seconds after this point, before any traffic of this step is pushed (#683). So first one request per old pod,
# then wait until each pod has pushed again: every window is fresh when the rollout starts.
shp_ips=$(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].status.podIP}')
shp_traffic() {
  kubectl -n disc-22-client exec client -- python3 -c "
import sys, urllib.request
for ip in sys.argv[1:]:
    try:
        urllib.request.urlopen('http://%s:8080/users/98' % ip, timeout=3).read()
    except Exception:
        pass
" $shp_ips >/dev/null 2>&1
}
shp_push_time() {
  sidecar_get disc-22 "$1" /metrics 2>/dev/null | awk '$1 == "mimic_discovery_last_push_timestamp_seconds" { printf "%.0f", $2 }'
}
declare -A shp_push0
for shp_p in $shp_old_pods; do
  shp_push0[$shp_p]=$(shp_push_time "$shp_p")
  [[ ${shp_push0[$shp_p]} =~ ^[0-9]+$ ]] || fail "shp_03: cannot read mimic_discovery_last_push_timestamp_seconds of $shp_p"
done
shp_fresh=0
end=$((SECONDS + 75))
while (( SECONDS < end )); do
  shp_traffic || true
  shp_fresh=1
  for shp_p in $shp_old_pods; do
    shp_t=$(shp_push_time "$shp_p")
    [[ $shp_t =~ ^[0-9]+$ ]] && (( shp_t > shp_push0[$shp_p] )) || shp_fresh=0
  done
  (( shp_fresh )) && break
  sleep 2
done
(( shp_fresh )) || fail "shp_03: the users pods did not push within 75 s of the traffic"
# Expiries before this point (left by ctl_21) are not a failure of the graceful termination below.
# A failed read of the logs is an error, not 0 lines; `-l` over several pods can fail briefly, so 3 tries.
shp_expired_lines() {
  local logs try
  for try in 1 2 3; do
    logs=$(kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --tail=-1 2>/dev/null) && break
    logs=""
    sleep 1
  done
  [[ -n $logs ]] || return 1
  grep -F "session expired without final report" <<< "$logs" | grep -Fc "$1" || true
}
declare -A shp_expired0
for shp_p in $shp_old_pods; do
  shp_expired0[$shp_p]=$(shp_expired_lines "$shp_p") || fail "shp_03: cannot read the controller logs"
done
# One request per old pod every 5 s keeps a push in each window if the rollout is slow.
(
  while :; do
    shp_traffic || true
    sleep 5
  done
) &
shp_keep=$!
PIDS+=("$shp_keep")
kubectl -n disc-22 rollout restart deploy/users >/dev/null
kubectl -n disc-22 rollout status deploy/users --timeout=3m >/dev/null || { kill_tree "$shp_keep"; fail "shp_03: users did not roll out"; }
kill_tree "$shp_keep"
shp_final_ok=0
end=$((SECONDS + 60))
while (( SECONDS < end )); do
  if shp_now=$(shp_sessions_sum final) && (( shp_now >= shp_final_before + shp_old_n )); then
    shp_final_ok=1
    break
  fi
  sleep 3
done
(( shp_final_ok )) || fail "shp_03: mimic_store_sessions_total{end=\"final\"} did not increase by $shp_old_n (one per old pod) within 60 s after SIGTERM"
for shp_old in $shp_old_pods; do
  shp_expired_now=$(shp_expired_lines "$shp_old") || fail "shp_03: cannot read the controller logs"
  if (( shp_expired_now > shp_expired0[$shp_old] )); then
    fail "shp_03: gracefully terminated pod $shp_old expired without final report"
  fi
done

# Check 2: after a replacement pod pushes, abrupt force-delete increments end="expired".
shp_pod=$(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[0].metadata.name}')
shp_pod_ip=$(kubectl -n disc-22 get pod "$shp_pod" -o jsonpath='{.status.podIP}')
[[ -n $shp_pod && -n $shp_pod_ip ]] || fail "shp_03: no users pod found"
kubectl -n disc-22-client exec client -- python3 -c "
import urllib.request
for _ in range(4):
    urllib.request.urlopen('http://$shp_pod_ip:8080/users/99', timeout=10).read()
" >/dev/null || fail "shp_03: client traffic to users pod $shp_pod failed"
shp_pushed=0
end=$((SECONDS + 45))
while (( SECONDS < end )); do
  if sidecar_get disc-22 "$shp_pod" /metrics 2>/dev/null | awk '$1 == "mimic_discovery_last_push_timestamp_seconds" && $2 + 0 > 0 { ok=1 } END { exit !ok }'; then
    shp_pushed=1
    break
  fi
  sleep 3
done
(( shp_pushed )) || fail "shp_03: replacement pod $shp_pod did not push before force-delete"

shp_expired_before2=$(shp_sessions_sum expired) || fail "shp_03: cannot read mimic_store_sessions_total{end=\"expired\"}"
# Send SIGKILL to mimic-sidecar before deleting the pod: `kubectl delete --force` still delivers
# SIGTERM via kubelet, fast enough for the sidecar to ship its final push before SIGKILL arrives.
shp_cid=$(kubectl -n disc-22 get pod "$shp_pod" -o jsonpath='{.status.initContainerStatuses[?(@.name=="mimic-sidecar")].containerID}')
shp_cid=${shp_cid#containerd://}
[[ -n $shp_cid ]] || fail "shp_03: cannot read containerID of mimic-sidecar in $shp_pod"
docker exec "$CLUSTER-control-plane" ctr -n k8s.io tasks kill -s SIGKILL "$shp_cid" >/dev/null \
  || fail "shp_03: cannot SIGKILL mimic-sidecar ($shp_cid) in $shp_pod"
kubectl -n disc-22 delete pod "$shp_pod" --grace-period=0 --force >/dev/null || fail "shp_03: cannot force-delete $shp_pod"
shp_expired_ok=0
end=$((SECONDS + 60))
while (( SECONDS < end )); do
  if shp_now=$(shp_sessions_sum expired) && (( shp_now > shp_expired_before2 )); then
    shp_expired_ok=1
    break
  fi
  sleep 3
done
(( shp_expired_ok )) || fail "shp_03: mimic_store_sessions_total{end=\"expired\"} did not increase within 60 s after SIGKILL"
kubectl -n disc-22 rollout status deploy/users --timeout=3m >/dev/null || fail "shp_03: users did not recover after force-delete"

# --- Discovery UI (F6, spec §7.5, §12.7 UI-11, UI-12) -------------------------------------------------------------
# The same apps and the same port-forward to a controller pod. Two more PUTs record hostile bodies: a key and a value
# that are HTML, and a "$ref" that points to a server of this script. Both end up in the users document.
}

sec_ui_egress() {
log "ui_11: the read API serves the users document, the endpoints and the pages through the port-forward"
ui_url=http://localhost:18082
ref_port=18090
xss='<img src=/ui-xss onerror=alert(1)>'
kubectl -n disc-22-client exec -i client -- python3 - "$xss" "http://localhost:$ref_port/ref" <<'PY' || fail "ui_11: the hostile PUTs failed"
import json, sys, urllib.request
xss, ref = sys.argv[1:3]
for n, body in ((771, {xss: xss}), (772, {"$ref": ref})):
    request = urllib.request.Request(
        f"http://front.disc-22-client.svc:8080/front/users/{n}", data=json.dumps(body).encode(), method="PUT",
        headers={"Content-Type": "application/json"})
    urllib.request.urlopen(request, timeout=10).read()
PY
# The pods ship within seconds: wait for both bodies to show in the document.
ui_doc_ready() {
  curl -fs --max-time 10 "$ui_url/v1/workloads/disc-22/users/openapi/inbound-8080" > "$WORK/ui-doc.json" 2>/dev/null \
    && jq -e --arg x "$xss" --arg r "http://localhost:$ref_port/ref" \
      '(tojson | contains($x)) and (tojson | contains($r))' \
      "$WORK/ui-doc.json" >/dev/null 2>&1
}
for _ in $(seq 60); do ui_doc_ready && break; sleep 3; done
ui_doc_ready || fail "ui_11: the hostile bodies never reached the users document"

[[ $(curl -fs "$ui_url/v1/workloads/disc-22/users/openapi" | jq -c '[.documents[] | .id]') == '["inbound-8080"]' ]] \
  || fail "ui_11: the users documents are not [inbound-8080]"
jq -e '.openapi == "3.1.1"
  and (.paths["/users/{users_id}"] | has("get") and has("put"))
  and ([.paths["/users/{users_id}"].get.responses["200"].content["application/json"].examples[]?.value] | length > 0)
  and (.paths["/users/{users_id}"].get.security == [{"http_bearer": []}])
  and (.components.securitySchemes.http_bearer == {"type": "http", "scheme": "bearer"})
  and (.servers | map(.url) | index("http://users.disc-22.svc:8080") != null)' "$WORK/ui-doc.json" >/dev/null \
  || fail "ui_11: the users document lacks get/put /users/{users_id}, a 200 example, http_bearer or the users server"
curl -fs "$ui_url/v1/workloads/disc-22/users/endpoints" > "$WORK/ui-endpoints.json" || fail "ui_11: no endpoints route"
[[ $(jq -r '[.endpoints[] | select(.direction == "inbound") | "\(.method) \(.template)"] | sort | join(",")' "$WORK/ui-endpoints.json") \
  == 'GET /users/{users_id},PUT /users/{users_id}' ]] || fail "ui_11: the endpoint list is not GET and PUT /users/{users_id}"
jq -e '[.endpoints[] | select(.method == "GET") | .exchanges] | add >= 40' "$WORK/ui-endpoints.json" >/dev/null \
  || fail "ui_11: the GET endpoint counts fewer than the 40 exchanges of the client"
for page in / /ui/ /ui/workloads/disc-22/users /ui/workloads/disc-22/users/openapi/inbound-8080; do
  curl -s "$ui_url$page" > "$WORK/ui-page.html" || fail "ui_11: cannot read $page"
  for c in "${canaries[@]}"; do
    if found -F "$c" "$WORK/ui-page.html"; then fail "ui_11: a canary appears in the page $page"; fi
  done
done
for c in "${canaries[@]}"; do
  if found -F "$c" "$WORK/ui-doc.json" "$WORK/ui-endpoints.json"; then fail "ui_11: a canary appears in the document or the endpoint list"; fi
done
[[ $(curl -s -I -o /dev/null -w '%{http_code}' "$ui_url/ui/") == 200 ]] || fail "ui_11: HEAD /ui/ is not 200"
[[ $(curl -s -o /dev/null -w '%{http_code}' -X POST "$ui_url/ui/") == 405 ]] || fail "ui_11: POST /ui/ is not 405"
[[ $(curl -s -o /dev/null -w '%{http_code}' "$ui_url/ui/workloads/disc-22/Users") == 400 ]] || fail "ui_11: an invalid name is not 400"
curl -s -D "$WORK/ui-headers.txt" -o /dev/null "$ui_url/ui/" || fail "ui_11: cannot read the headers of /ui/"
tr -d '\r' < "$WORK/ui-headers.txt" | tr 'A-Z' 'a-z' > "$WORK/ui-headers.lower"
for h in "x-content-type-options: nosniff" "referrer-policy: no-referrer" "x-frame-options: deny" "cache-control: no-store" \
  "content-security-policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"; do
  if ! found -Fx "$h" "$WORK/ui-headers.lower"; then fail "ui_11: /ui/ lacks the header '$h'"; fi
done
if found -F 'access-control-allow' "$WORK/ui-headers.lower"; then fail "ui_11: /ui/ has an Access-Control-Allow header"; fi

# UI-14 (spec §12.7): the controller container declares mimic-ui on 8080, and a port-forward to the deployment reaches
# the UI (a forward to a Service or a deployment picks one pod, and the peer is that pod's loopback, so the UI answers).
log "ui_14: the controller declares mimic-ui on 8080, and kubectl port-forward deploy/$RELEASE-controller reaches the UI"
[[ $(kubectl -n "$NS" get deploy "$RELEASE-controller" -o jsonpath='{.spec.template.spec.containers[?(@.name=="controller")].ports[?(@.name=="mimic-ui")].containerPort}') == 8080 ]] \
  || fail "ui_14: the controller container does not declare mimic-ui on 8080"
kubectl -n "$NS" port-forward "deploy/$RELEASE-controller" 18083:8080 >/dev/null 2>&1 &
deploy_pf=$!
PIDS+=("$deploy_pf")
for _ in $(seq 30); do curl -fs localhost:18083/v1/workloads >/dev/null && break; sleep 1; done
[[ $(curl -s -o /dev/null -w '%{http_code}' localhost:18083/ui/) == 200 ]] \
  || fail "ui_14: /ui/ through kubectl port-forward deploy/$RELEASE-controller is not 200"
kill "$deploy_pf" 2>/dev/null || true
wait "$deploy_pf" 2>/dev/null || true

log "ui_12: a pinned headless Chromium, with no name but localhost resolvable, loads the pages"
CHROME_IMAGE=$(scripts/pinned-image.sh e2e-chromium)
chrome_port=19223
CHROME=mimic-e2e-chromium-$$
# The container holds no capability, cannot gain one, and writes only to its tmpfs. --no-sandbox stays: Chromium's own
# sandbox needs user namespaces or CAP_SYS_ADMIN, which the dropped capabilities and the default seccomp profile refuse;
# the container is the sandbox here, and the browser only loads the pages of this script.
docker run -d --rm --name "$CHROME" --network host --cap-drop=ALL --security-opt no-new-privileges --read-only \
  --tmpfs /tmp --tmpfs /root --entrypoint /headless-shell/headless-shell "$CHROME_IMAGE" \
  --no-sandbox --user-data-dir=/tmp/chrome --disable-gpu --remote-debugging-address=127.0.0.1 --remote-debugging-port=$chrome_port \
  --host-resolver-rules='MAP * ~NOTFOUND , EXCLUDE localhost' about:blank >/dev/null || fail "ui_12: cannot start Chromium"
for _ in $(seq 30); do curl -fs "127.0.0.1:$chrome_port/json/version" >/dev/null && break; sleep 1; done
curl -fs "127.0.0.1:$chrome_port/json/version" >/dev/null || fail "ui_12: Chromium does not answer on its DevTools port"
# The server that the "$ref" points to: any request it gets is a failure.
cat > "$WORK/ref_server.py" <<'PY'
import http.server, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        print(self.path, flush=True)
        self.send_response(200)
        self.end_headers()
    do_POST = do_PUT = do_HEAD = do_GET
    def log_message(self, *args):
        pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
python3 -I "$WORK/ref_server.py" "$ref_port" > "$WORK/ref_hits.log" &
PIDS+=("$!")
# users_log_count: the access lines of the users pods, without the /users/0 probes, summed. Every failure is fatal
# (the caller fails on a non-zero status): no pipe hides a failed kubectl or jq, and no pod at all is a failure.
users_log_count() {
  local pods p log n total=0
  pods=$(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}') || return 1
  [[ -n $pods ]] || return 1
  for p in $pods; do
    log=$(kubectl -n disc-22 logs "$p" -c app) || return 1
    n=$(jq -R -s 'split("\n") | map(fromjson? | select(. != null and .path != "/users/0")) | length' <<< "$log") || return 1
    [[ $n =~ ^[0-9]+$ ]] || return 1
    total=$((total + n))
  done
  echo "$total"
}
# The client traffic is over (the churn client was waited for, the hostile PUTs returned): the count must hold still.
# users_before > 0 proves the counter sees the traffic, so an equal count afterwards is not a count of nothing.
users_before=$(users_log_count) || fail "ui_12: cannot count the access lines of the users pods"
sleep 3
users_settled=$(users_log_count) || fail "ui_12: cannot count the access lines of the users pods"
[[ $users_before == "$users_settled" ]] || fail "ui_12: the users pods still log requests before the browser run ($users_before, then $users_settled)"
(( users_before > 0 )) || fail "ui_12: the users pods' access lines count 0 after the traffic: the counter sees nothing"

# browse <name> <path> <args...>: the page as the browser saw it, in $WORK/browse-<name>.json; no violation, no failure to
# load, and no request but to the port-forward's origin (a data: image is not a request to an origin).
browse() {
  local name=$1 path=$2; shift 2
  python3 -I scripts/e2e/ui_browser.py "$chrome_port" "$ui_url$path" "$@" > "$WORK/browse-$name.json" \
    || fail "ui_12: $name: the browser did not show the page"
  [[ $(jq '.violations | length' "$WORK/browse-$name.json") == 0 ]] \
    || fail "ui_12: $name: CSP violations: $(jq -c .violations "$WORK/browse-$name.json")"
  [[ $(jq --arg o "$ui_url/" '[.requests[] | select((startswith($o) or startswith("data:")) | not)] | length' "$WORK/browse-$name.json") == 0 ]] \
    || fail "ui_12: $name: requests outside $ui_url: $(jq -c .requests "$WORK/browse-$name.json")"
  [[ $(jq '.requests | length' "$WORK/browse-$name.json") -gt 0 ]] || fail "ui_12: $name: the browser recorded no request"
  [[ $(jq '[.buttons[] | select(test("try it out|execute"; "i"))] | length' "$WORK/browse-$name.json") == 0 ]] \
    || fail "ui_12: $name: a Try it out or Execute button is shown"
  [[ $(jq .xss_imgs "$WORK/browse-$name.json") == 0 ]] || fail "ui_12: $name: the payload became an img element"
}
browse list /ui/ --wait disc-22 --wait users
browse deployment /ui/workloads/disc-22/users --wait '/users/{users_id}' --wait GET --wait PUT
jq -e '.text | test("GET\\s+/users/\\{users_id\\}") and test("PUT\\s+/users/\\{users_id\\}")' "$WORK/browse-deployment.json" >/dev/null \
  || fail "ui_12: the deployment page lacks the GET and PUT /users/{users_id} rows"
# EXP-07: the explorer tabs, the Workloads tab with the mimic resources of users, and the resource view.
browse tabs /ui/ --wait disc-22 --wait users --wait users-a --wait users-b --wait Map --wait Endpoints --wait 'Load tests'
jq -e '.links | map(.href) | contains(["/ui/map", "/ui/endpoints", "/ui/loadtests",
  "/ui/workloads/disc-22/users/resources/MimicWorkload/users-a", "/ui/workloads/disc-22/users/resources/MimicWorkload/users-b"])' \
  "$WORK/browse-tabs.json" >/dev/null \
  || fail "exp_07: the Workloads tab lacks the tab links or the links to the MimicWorkloads of users: $(jq -c '[.links[].href]' "$WORK/browse-tabs.json")"
jq -e '.rows | map(join(" ")) | any(test("disc-22 users \\[OK\\] discovery"))' "$WORK/browse-tabs.json" >/dev/null \
  || fail "exp_07: the Workloads tab has no row for disc-22/users in discovery: $(jq -c .rows "$WORK/browse-tabs.json")"
browse resource /ui/workloads/disc-22/users/resources/MimicWorkload/users-a --wait 'deployment: "users"' --wait x-tenant-key
jq -e '.text | contains("Spec") and contains("deployment: \"users\"")' "$WORK/browse-resource.json" >/dev/null \
  || fail "exp_07: the resource view does not show the spec of users-a as YAML"
# exp_25 (first half): the Map tab draws the deployments with data, here users of disc-22, linked to their page.
browse tab-map /ui/map --wait 'external hosts'
jq -e '[.links[] | select(.href == "/ui/workloads/disc-22/users" and .text == "disc-22/users")] | length == 1' \
  "$WORK/browse-tab-map.json" >/dev/null \
  || fail "exp_25: the Map tab has no node linking to disc-22/users: $(jq -c '[.links[] | select(.href | startswith("/ui/workloads/"))]' "$WORK/browse-tab-map.json")"
browse tab-endpoints /ui/endpoints --wait 'Pick a deployment' --wait disc-22/users
# exp_11: the Endpoints tab lists the endpoints of a deployment, and its filters narrow the table in the browser.
browse ep-users '/ui/endpoints?deployment=disc-22/users' --wait '/users/{users_id}' --wait inbound
jq -e '[.rows[] | select(.[0] == "inbound" and .[1] == "8080" and .[4] == "/users/{users_id}") | .[3]] | sort == ["GET", "PUT"]' \
  "$WORK/browse-ep-users.json" >/dev/null \
  || fail "exp_11: the Endpoints tab does not list GET and PUT /users/{users_id} on port 8080: $(jq -c .rows "$WORK/browse-ep-users.json")"
jq -e '[.links[] | select(.text == "inbound-8080" and .href == "/ui/workloads/disc-22/users/openapi/inbound-8080")] | length >= 2' \
  "$WORK/browse-ep-users.json" >/dev/null \
  || fail "exp_11: the endpoint rows do not link to the inbound-8080 document: $(jq -c .links "$WORK/browse-ep-users.json")"
browse ep-put '/ui/endpoints?deployment=disc-22/users' --wait '/users/{users_id}' --set filter-method=PUT
jq -e '[.rows[] | select(.[0] == "inbound") | .[3]] == ["PUT"]' "$WORK/browse-ep-put.json" >/dev/null \
  || fail "exp_11: the method filter PUT does not leave only the PUT row: $(jq -c .rows "$WORK/browse-ep-put.json")"
browse ep-none '/ui/endpoints?deployment=disc-22/users' --wait '/users/{users_id}' --set filter-template=no-such-template
jq -e '[.rows[] | select(.[0] == "inbound")] | length == 0' "$WORK/browse-ep-none.json" >/dev/null \
  || fail "exp_11: a template filter that matches nothing leaves rows: $(jq -c .rows "$WORK/browse-ep-none.json")"
jq -e '.text | contains("No endpoint matches")' "$WORK/browse-ep-none.json" >/dev/null \
  || fail "exp_11: a template filter that matches nothing does not say so"
browse ep-class '/ui/endpoints?deployment=disc-22/users' --wait '/users/{users_id}' --set filter-status=5xx
jq -e '(.text | contains("No endpoint matches")) and ([.rows[] | select(.[0] == "inbound")] | length == 0)' "$WORK/browse-ep-class.json" >/dev/null \
  || fail "exp_11: a status class that matches nothing shows rows or does not say so: $(jq -c .rows "$WORK/browse-ep-class.json")"
ep_href=$(jq -r '[.links[] | select(.text == "inbound-8080")][0].href' "$WORK/browse-ep-users.json")
browse ep-document "$ep_href" --wait '/users/{users_id}' --expand
jq -e '(.methods | map(ascii_upcase) | sort) == ["GET", "PUT"]' "$WORK/browse-ep-document.json" >/dev/null \
  || fail "exp_11: the row link does not open the Swagger UI page of its document: $(jq -c .methods "$WORK/browse-ep-document.json")"
# exp_16: this cluster runs without loadTest.enabled, so the Load tests tab explains that and shows no table.
browse tab-loadtests /ui/loadtests --wait 'Load testing is disabled'
jq -e '(.rows | length) == 0' "$WORK/browse-tab-loadtests.json" >/dev/null \
  || fail "exp_16: the Load tests tab shows a table while load tests are disabled: $(jq -c .rows "$WORK/browse-tab-loadtests.json")"
browse document /ui/workloads/disc-22/users/openapi/inbound-8080 --wait '/users/{users_id}' --expand --interceptor
jq -e '(.methods | map(ascii_upcase) | sort) == ["GET", "PUT"]' "$WORK/browse-document.json" >/dev/null \
  || fail "ui_12: the document page lists the operations $(jq -c .methods "$WORK/browse-document.json"), not GET and PUT"
# The request interceptor refuses by throwing (a returned null falls back to the original request): a cross-origin
# URL, a same-origin URL outside /v1/workloads/ and a malformed one throw; a same-origin /v1/workloads/ URL passes.
jq -e '.interceptor | (.cross_origin.threw and .cross_origin_workloads.threw and .same_origin_outside.threw and .malformed.threw)
  and (.same_origin_workloads | .threw == false and .passed)' "$WORK/browse-document.json" >/dev/null \
  || fail "ui_12: the request interceptor does not refuse as expected: $(jq -c .interceptor "$WORK/browse-document.json")"
# The payload is shown as text, inert: no img element of that src (browse), and the text holds it.
jq -e --arg x "$xss" '.text | contains($x)' "$WORK/browse-document.json" >/dev/null \
  || fail "ui_12: the XSS payload is not shown as text in the document page"
[[ ! -s $WORK/ref_hits.log ]] || fail "ui_12: the server of the \$ref example got a request: $(cat "$WORK/ref_hits.log")"
users_after=$(users_log_count) || fail "ui_12: cannot count the access lines of the users pods after the browser run"
[[ $users_before == "$users_after" ]] || fail "ui_12: the users pods logged $((users_after - users_before)) request(s) during the browser run"
# Chromium keeps running: SHR-20 (egress discovery, below) uses it and removes it.

# --- Egress discovery (F7, F8, spec §6.1, §7.3, §12.8 EGR-19, §12.9 SHR-19, SHR-20) --------------------------------------
# A second front, injected, 2 replicas, in its own namespace with a MimicWorkload: the sidecars record A's calls to B
# (users, disc-22) and the controller aggregates both pods' outbound data. It runs after CTL-20 and CTL-21, whose
# counts of users it would change.
log "egr_19: the sidecars of an injected front with 2 replicas record its calls to users as outbound discovery, redacted; the controller holds the union"
# ctl_21 left podWindow=30s: front's pods push once, up to 30 s apart, and pull every 60 s.
install --set controller.status.podWindow=90s --set controller.status.interval=5s >/dev/null || fail "egr_19: helm upgrade with podWindow=90s"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "egr_19: the controller did not roll out"
ns_fresh egr-19 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n egr-19 create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: front, namespace: egr-19}
spec: {deployment: front, mode: discovery}
YAML
kubectl -n egr-19 apply -f scripts/e2e/apps/front-injected.yaml >/dev/null
kubectl -n egr-19 rollout status deploy/front --timeout=3m >/dev/null \
  || { kubectl -n egr-19 describe pods -l app=front >&2 || true; fail "egr_19: deployment front did not roll out"; }
has_mimic egr-19 app=front || fail "egr_19: front was not injected"
egr_pods=$(kubectl -n egr-19 get pods -l app=front -o jsonpath='{.items[*].metadata.name}')
[[ $(wc -w <<<"$egr_pods") == 2 ]] || fail "egr_19: front has not 2 pods: '$egr_pods'"
for egr_pod in $egr_pods; do
  [[ -z $(jp egr-19 "$egr_pod" '{.spec.initContainers[?(@.name=="mimic-sidecar")].env[?(@.name=="MIMIC_DISCOVERY_REDACT_NAMES")].value}') ]] \
    || fail "egr_19: front carries MIMIC_DISCOVERY_REDACT_NAMES: the outbound allowlist must do the redaction alone"
done
# Warm-up without any HTTP exchange: a TCP connect to the Service, until kube-proxy routes it.
egr_up=0
for _ in $(seq 60); do
  if kubectl -n disc-22-client exec client -- python3 -c \
    'import socket; socket.create_connection(("front.egr-19.svc", 8080), timeout=3).close()' >/dev/null 2>&1; then egr_up=1; break; fi
  sleep 1
done
(( egr_up )) || fail "egr_19: the Service front.egr-19 does not accept connections"
# kube-proxy programs a Ready endpoint a little after the rollout reports it: warm up through the Service until each
# front pod has answered a call of its own, so that the calls below reach both. The warm-up calls are counted like
# any other (egr_warm_ok): the checks below compare the merged report with the access lines of the pods.
egr_seen() {
  local seen=0 p app_log
  for p in $egr_pods; do
    app_log=$(kubectl -n egr-19 logs "$p" -c app) || fail "egr_19: cannot read the log of $p"
    if found -F '"path": "/front/users/9999"' <<<"$app_log"; then seen=$((seen + 1)); fi
  done
  echo "$seen"
}
egr_warm_ok=0
for _ in $(seq 60); do
  if kubectl -n disc-22-client exec client -- python3 -c \
    'import urllib.request; urllib.request.urlopen("http://front.egr-19.svc:8080/front/users/9999", timeout=5).read()' \
    >/dev/null 2>&1; then egr_warm_ok=$((egr_warm_ok + 1)); fi
  [[ $(egr_seen) == 2 ]] && break
  sleep 1
done
[[ $(egr_seen) == 2 ]] || fail "egr_19: the warm-up did not reach both front pods"

egr_token="egr19-token-$(openssl rand -hex 12)"
egr_tenant="egr19-tenant-$(openssl rand -hex 12)"
egr_secret="egr19-password-$(openssl rand -hex 12)"
egr_canaries=("$egr_token" "$egr_tenant" "$egr_secret")
# 12 GETs (4 with delay_ms=200), 3 PUTs (1 delayed) and 2 calls to a missing path, each a new connection, so that the
# Service spreads them over both pods. The client checks every answer byte for byte against what B must answer: the
# calls reach B unchanged.
egr_batch=$(kubectl -n disc-22-client exec -i client -- python3 - "$egr_token" "$egr_tenant" "$egr_secret" <<'PY'
import json, sys, urllib.error, urllib.request
token, tenant, secret = sys.argv[1:4]
base = "http://front.egr-19.svc:8080/front"
auth = {"Authorization": f"Bearer {token}", "X-Tenant-Key": tenant}
ids = [str(200000 + n) for n in range(1, 13)]
gets = puts = missing = 0
for n, uid in enumerate(ids):
    query = "?delay_ms=200" if n % 3 == 0 else ""
    with urllib.request.urlopen(urllib.request.Request(f"{base}/users/{uid}{query}", headers=auth), timeout=15) as r:
        assert r.status == 200, r.status
        assert json.loads(r.read()) == {"id": uid, "name": "user " + uid, "active": True, "score": 1.5}
        gets += 1
for n, uid in enumerate(ids[:3]):
    query = "?delay_ms=200" if n == 0 else ""
    body = json.dumps({"name": "user " + uid, "password": secret}).encode()
    headers = dict(auth, **{"Content-Type": "application/json"})
    with urllib.request.urlopen(urllib.request.Request(f"{base}/users/{uid}{query}", data=body, method="PUT", headers=headers), timeout=15) as r:
        assert r.status == 200, r.status
        assert json.loads(r.read()) == {"id": uid, "updated": True, "name": "user " + uid}
        puts += 1
for _ in range(2):
    try:
        urllib.request.urlopen(urllib.request.Request(f"{base}/missing", headers=auth), timeout=15).read()
    except urllib.error.HTTPError as e:
        assert e.code == 404, e.code
        assert json.loads(e.read()) == {"error": "not found"}
        missing += 1
print(gets, puts, missing)
PY
) || fail "egr_19: the calls through front failed or an answer differs from what B sends"
[[ $egr_batch == "12 3 2" ]] || fail "egr_19: the client got '$egr_batch' answers for 12 GETs, 3 PUTs and 2 missing"
# The GETs of /users/<id> that got a 200, and all the outbound calls front made: the warm-up calls count.
egr_gets=$((12 + egr_warm_ok))
egr_total=$((egr_gets + 3 + 2))

# B got every call: its access lines, summed over both pods.
: > "$WORK/egr19-users.log"
for p in $(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}'); do
  kubectl -n disc-22 logs "$p" -c app >> "$WORK/egr19-users.log" || fail "egr_19: cannot read the log of $p"
done
users_lines() {
  jq -R -s --arg m "$1" --arg re "$2" --argjson s "$3" \
    'split("\n") | map(fromjson? | select(. != null and .method == $m and .status == $s and (.path | test($re)))) | length' \
    "$WORK/egr19-users.log"
}
[[ $(users_lines GET '^/users/(2000[0-9]{2}|9999)(\?.*)?$' 200) == "$egr_gets" ]] || fail "egr_19: users did not answer $egr_gets GETs with a 200"
[[ $(users_lines PUT '^/users/2000[0-9]{2}(\?.*)?$' 200) == 3 ]] || fail "egr_19: users did not answer 3 PUTs with a 200"
[[ $(users_lines GET '^/missing$' 404) == 2 ]] || fail "egr_19: users did not answer 2 GETs of /missing with a 404"

# What each front sidecar says it sent (its access lines): the truth for the merged counts. Both pods sent some.
egr_authority="users.disc-22.svc:8080"
for p in $egr_pods; do
  kubectl -n egr-19 logs "$p" -c mimic-sidecar > "$WORK/egr19-sidecar-$p.log" || fail "egr_19: cannot read the sidecar log of $p"
done
# egr_sent <pod|all> <method> <path regex> <status>: outbound http1 access lines of the sidecar of <pod>, or the sum over both.
egr_sent() {
  local pods=$1 sum=0 n p
  [[ $pods == all ]] && pods=$egr_pods
  for p in $pods; do
    n=$(jq -R -s --arg m "$2" --arg re "$3" --argjson s "$4" \
      'split("\n") | map(fromjson? | select(. != null and .target == "access" and .direction == "outbound" and .protocol == "http1"
         and .method == $m and .status == $s and .authority == "users.disc-22.svc:8080" and (.path | test($re)))) | length' \
      "$WORK/egr19-sidecar-$p.log") || fail "egr_19: cannot read the access lines of $p"
    sum=$((sum + n))
  done
  echo "$sum"
}
egr_users_re='^/users/[0-9]+(\?.*)?$'
for p in $egr_pods; do
  (( $(egr_sent "$p" GET "$egr_users_re" 200) > 0 )) || fail "egr_19: the sidecar of $p logged no outbound GET /users/<id>: the calls did not reach both pods"
done
[[ $(egr_sent all GET "$egr_users_re" 200) == "$egr_gets" ]] || fail "egr_19: the sidecars logged $(egr_sent all GET "$egr_users_re" 200) outbound GETs of /users/<id>, not $egr_gets"
[[ $(egr_sent all PUT "$egr_users_re" 200) == 3 ]] || fail "egr_19: the sidecars did not log 3 outbound PUTs of /users/<id>"
[[ $(egr_sent all GET '^/missing$' 404) == 2 ]] || fail "egr_19: the sidecars did not log 2 outbound GETs of /missing with a 404"

# The recorders: polled until the sum of the pods' recorded outbound exchanges is the total (a counter: it does not
# reset when a push ships the data).
egr_recorded() {
  local sum=0 n p
  for p in $egr_pods; do
    n=$(sidecar_get egr-19 "$p" /metrics \
      | awk 'index($0, "mimic_discovery_exchanges_total{direction=\"outbound\",result=\"recorded\"} ") == 1 { printf "%d\n", $2 }' | tail -1)
    sum=$((sum + ${n:-0}))
  done
  echo "$sum"
}
egr_seen_total=0
for _ in $(seq 30); do
  egr_seen_total=$(egr_recorded)
  [[ $egr_seen_total == "$egr_total" ]] && break
  sleep 1
done
[[ $egr_seen_total == "$egr_total" ]] || fail "egr_19: the sidecars of front recorded $egr_seen_total outbound exchanges, not $egr_total"

# Canaries in a report ($1, named $2): all three are checked against its outbound part, the bearer token and the
# password against the whole report (the inbound X-Tenant-Key of an unlisted header is the accepted limit of §11.1).
egr_check_canaries() {
  jq '.scopes.outbound // {}' "$1" > "$WORK/egr19-outbound.json"
  local c
  for c in "${egr_canaries[@]}"; do
    if found -F "$c" "$WORK/egr19-outbound.json"; then fail "egr_19: a canary appears in scopes.outbound of $2"; fi
  done
  for c in "$egr_token" "$egr_secret"; do
    if found -F "$c" "$1"; then fail "egr_19: the bearer token or the password appears in $2"; fi
  done
}
# /discovery holds only what the sidecar has not shipped yet (SHR-19): it is checked for canaries only, on both pods.
egr_check_discovery() {
  local p
  for p in $egr_pods; do
    sidecar_get egr-19 "$p" /discovery > "$WORK/egr19-discovery-$p.json"
    [[ -s $WORK/egr19-discovery-$p.json ]] || fail "egr_19: cannot read /discovery of the sidecar of $p"
    egr_check_canaries "$WORK/egr19-discovery-$p.json" "/discovery of $p"
  done
}
# The outbound endpoints, counts, histograms, origin and samples of the merged report ($1).
egr_check_outbound() {
  local egr_report=$1
  jq -e '.scopes.outbound | type == "object"' "$egr_report" >/dev/null || fail "egr_19: the merged report of front has no scopes.outbound"
  jq -e --arg a "$egr_authority" '.scopes.outbound[$a] | type == "object"' "$egr_report" >/dev/null \
    || fail "egr_19: no scopes.outbound.\"$egr_authority\" in the merged report of front"
  jq -e '(.scopes.outbound | keys) | length == 1' "$egr_report" >/dev/null \
    || fail "egr_19: front has outbound scopes other than users: $(jq -c '.scopes.outbound | keys' "$egr_report")"
  [[ $(endpoints "$egr_report" | jq -r --arg a "$egr_authority" '.[] | select(.direction == "outbound") | select(.port == $a) | "\(.method) \(.template)"' | LC_ALL=C sort | tr '\n' ';') \
     == 'GET /missing;GET /users/{users_id};PUT /users/{users_id};' ]] \
    || fail "egr_19: the outbound endpoints of front are not GET /missing, GET and PUT /users/{users_id}: $(endpoints "$egr_report" | jq -c '[.[] | select(.direction == "outbound") | "\(.method) \(.template)"]')"
  out_status() { endpoints "$egr_report" | jq -r --arg m "$1" --arg t "$2" --arg s "$3" \
    '[.[] | select(.direction == "outbound" and .method == $m and .template == $t) | .stats.statuses[$s] // 0] | add // 0'; }
  # Calls whose head came in 200 ms or later (bucket 31 holds 200 ms), and all the calls of the endpoint.
  out_late() { endpoints "$egr_report" | jq -r --arg m "$1" --arg t "$2" \
    '[.[] | select(.direction == "outbound" and .method == $m and .template == $t) | .stats.latency.buckets | to_entries[] | select((.key | tonumber) >= 31) | .value] | add // 0'; }
  out_total() { endpoints "$egr_report" | jq -r --arg m "$1" --arg t "$2" \
    '[.[] | select(.direction == "outbound" and .method == $m and .template == $t) | .stats.latency.buckets | to_entries[] | .value] | add // 0'; }
  # The counts are the sums of the two pods' access lines.
  [[ $(out_status GET '/users/{users_id}' 200) == "$egr_gets" ]] || fail "egr_19: GET /users/{users_id} does not hold $egr_gets calls with a 200: $(out_status GET '/users/{users_id}' 200)"
  [[ $(out_status PUT '/users/{users_id}' 200) == 3 ]] || fail "egr_19: PUT /users/{users_id} does not hold 3 calls with a 200: $(out_status PUT '/users/{users_id}' 200)"
  [[ $(out_status GET /missing 404) == 2 ]] || fail "egr_19: GET /missing does not hold 2 calls with a 404: $(out_status GET /missing 404)"
  [[ $(out_total GET '/users/{users_id}') == "$egr_gets" && $(out_total PUT '/users/{users_id}') == 3 ]] \
    || fail "egr_19: the latency histograms do not count the calls"
  (( $(out_late GET '/users/{users_id}') >= 4 )) || fail "egr_19: fewer than 4 GETs of /users/{users_id} in a bucket of 200 ms or more: $(out_late GET '/users/{users_id}')"
  (( $(out_late PUT '/users/{users_id}') >= 1 )) || fail "egr_19: no PUT of /users/{users_id} in a bucket of 200 ms or more"
  # The origin: cleartext HTTP, and the original destination (the Service address, port 8080).
  jq -e --arg a "$egr_authority" --argjson n "$egr_total" '.scopes.outbound[$a].origin
    | .schemes == {"http": $n} and ((.dst | length) >= 1) and (.dst | all(test("^[0-9.]+:8080$"))) and ((.sni // []) | length == 0)' \
    "$egr_report" >/dev/null || fail "egr_19: the origin of $egr_authority is not $egr_total http exchanges to a :8080 destination: $(jq -c --arg a "$egr_authority" '.scopes.outbound[$a].origin' "$egr_report")"
  # The samples: the credentials are redacted by the outbound allowlist, whatever the names.
  endpoints "$egr_report" | jq -e '.[] | select(.direction == "outbound" and .method == "GET" and .template == "/users/{users_id}")
    | select((.stats.samples | length) > 0
      and ([.stats.samples[].request.headers[] | select((.[0] | ascii_downcase) == "x-tenant-key") | .[1]] | (length > 0 and all(. == "mimic-secret")))
      and ([.stats.samples[].request.headers[] | select((.[0] | ascii_downcase) == "authorization") | .[1]] | (length > 0 and all(. == "Bearer mimic-token"))))' \
    >/dev/null || fail "egr_19: the outbound GET samples do not hold Authorization: Bearer mimic-token and X-Tenant-Key: mimic-secret (PLH-10)"
  # PLH-10: no legacy marker in the report but in authority hosts (an authority is a scope key, never a value).
  jq -e '[.. | strings | select(contains("<redacted>") and (test("^<redacted>:[0-9]+$") | not))] | length == 0' "$egr_report" >/dev/null \
    || fail "egr_19: the report holds <redacted> outside an authority host (PLH-10)"
  endpoints "$egr_report" | jq -e '.[] | select(.direction == "outbound" and .method == "PUT" and .template == "/users/{users_id}")
    | select((.stats.samples | length) > 0)' >/dev/null || fail "egr_19: the outbound PUT has no sample"
}
egr_check_discovery

# Pushes carry both directions (F8, SHR-19): within 2 push intervals the controller's merged report of front holds the
# inbound GETs and every outbound exchange of both pods (their union); each sidecar resets what it shipped.
ui_forward
egr_merged="$WORK/egr19-merged.json"
egr_merged_get() {
  curl -fs --max-time 10 localhost:18082/v1/workloads/egr-19/front/report > "$egr_merged" 2>/dev/null || return 1
  endpoints "$egr_merged" | jq -e --argjson n "$egr_gets" '[.[] | select(.direction == "inbound" and .method == "GET" and (.template | startswith("/front/users/"))) | .stats.statuses["200"] // 0] | add == $n' >/dev/null \
    && jq -e --arg a "$egr_authority" --argjson n "$egr_total" '.scopes.outbound[$a].origin.schemes.http == $n' "$egr_merged" >/dev/null
}
egr_pushed=0
for _ in $(seq 60); do
  if egr_merged_get; then egr_pushed=1; break; fi
  sleep 3
done
(( egr_pushed )) || fail "egr_19: the controller holds no report of front with its $egr_gets inbound GETs and $egr_total outbound exchanges after 180 s"
jq -e '.version == 2 and ((.scopes | keys) == ["inbound", "outbound"])' "$egr_merged" >/dev/null \
  || fail "egr_19: the merged report of front is not version 2 with inbound and outbound scopes: $(jq -c '[.version, (.scopes | keys)]' "$egr_merged")"
egr_check_outbound "$egr_merged"
egr_check_canaries "$egr_merged" "the merged report of front"
egr_check_discovery
# The controller lists both pods.
curl -fs --max-time 10 localhost:18082/v1/workloads/egr-19/front > "$WORK/egr19-summary.json" || fail "egr_19: cannot read the summary of front"
[[ $(jq -r '.pods | keys | join(" ")' "$WORK/egr19-summary.json") == "$(tr ' ' '\n' <<<"$egr_pods" | LC_ALL=C sort | tr '\n' ' ' | sed 's/ $//')" ]] \
  || fail "egr_19: the controller does not list both front pods: $(jq -c '.pods | keys' "$WORK/egr19-summary.json")"

# The documents: the outbound document of users, in the list of front's documents, with the operations, the server and
# the redacted header.
egr_doc_id="outbound-$egr_authority"
curl -fs --max-time 10 localhost:18082/v1/workloads/egr-19/front/openapi > "$WORK/egr19-docs.json" || fail "egr_19: cannot read the documents of front"
jq -e --arg id "$egr_doc_id" '[.documents[].id] | index($id) != null' "$WORK/egr19-docs.json" >/dev/null \
  || fail "egr_19: the documents of front do not list $egr_doc_id: $(jq -c '[.documents[].id]' "$WORK/egr19-docs.json")"
curl -fs --max-time 10 "localhost:18082/v1/workloads/egr-19/front/openapi/$egr_doc_id" > "$WORK/egr19-doc.json" || fail "egr_19: cannot read the document $egr_doc_id"
jq -e '(.paths["/users/{users_id}"] | has("get") and has("put"))
  and (.servers | map(.url) | index("http://users.disc-22.svc:8080") != null)
  and ([.paths["/users/{users_id}"].get.parameters[]? | select(.in == "header" and (.name | ascii_downcase) == "x-tenant-key") | .["x-mimic-redacted"]] == [true])' \
  "$WORK/egr19-doc.json" >/dev/null \
  || fail "egr_19: the document $egr_doc_id lacks get and put /users/{users_id}, the users server or X-Tenant-Key as a redacted header parameter"

# The status: within MIMIC_STATUS_INTERVAL more the MimicWorkload shows the outbound count and the total.
status_wait=$((2 * 30 + 60))
egr_status_ok() {
  kubectl -n egr-19 get mimicworkload front -o json 2>/dev/null \
    | jq -e '.status.discovery | .endpoints.outbound == 3 and .pods == 2 and .totalEndpoints == (.endpoints.inbound + 3)' >/dev/null
}
end=$((SECONDS + status_wait)); egr_status_set=0
while (( SECONDS < end )); do
  if egr_status_ok; then egr_status_set=1; break; fi
  sleep 2
done
(( egr_status_set )) || { echo "egr_19: status after ${status_wait}s: $(kubectl -n egr-19 get mimicworkload front -o jsonpath='{.status}')" >&2; \
  fail "egr_19: the status of front is not endpoints.outbound 3 and pods 2 with totalEndpoints inbound + 3 within ${status_wait}s"; }
egr_total_endpoints=$(kubectl -n egr-19 get mimicworkload front -o jsonpath='{.status.discovery.totalEndpoints}') || fail "egr_19: cannot read the status of front"
read -r -a row <<< "$(kubectl -n egr-19 get mimicworkload front --no-headers)"
[[ ${row[1]} == discovery && ${row[2]} == "$egr_total_endpoints" && ${row[3]} == 2 ]] \
  || fail "egr_19: kubectl get mimicworkload prints '${row[*]}', want Endpoints $egr_total_endpoints (the total) and Pods 2"

# No canary where the outbound view or the stdout rules apply: scopes.outbound (checked above, before and after the
# push), /metrics, the stdout of front (app and sidecar) and B's logs hold none of the three. The inbound parts (the
# merged report, Valkey) hold neither the bearer token nor the password; the documents and the controller's logs hold
# none of the three.
: > "$WORK/egr19-metrics.txt"
: > "$WORK/egr19-front.log"
for p in $egr_pods; do
  sidecar_get egr-19 "$p" /metrics >> "$WORK/egr19-metrics.txt"
  kubectl -n egr-19 logs "$p" --all-containers >> "$WORK/egr19-front.log" || fail "egr_19: cannot read the logs of $p"
done
[[ -s $WORK/egr19-metrics.txt ]] || fail "egr_19: cannot read the metrics of the sidecars of front"
kubectl -n disc-22-client logs client >> "$WORK/egr19-front.log" || fail "egr_19: cannot read the logs of the client"
[[ -s $WORK/egr19-front.log ]] || fail "egr_19: the logs of front are empty"
jq -R -e 'fromjson? | select(.app == "front" and .method == "GET" and .status == 200 and (.path | startswith("/front/users/")))' \
  "$WORK/egr19-front.log" >/dev/null || fail "egr_19: no access line of front for its forwarded calls"
valkey_dump > "$WORK/egr19-valkey.dump" || fail "egr_19: cannot read the Valkey values"
[[ -s $WORK/egr19-valkey.dump ]] || fail "egr_19: the Valkey dump is empty"
kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --all-containers --tail=-1 > "$WORK/egr19-controller.log" || fail "egr_19: cannot read the controller logs"
for c in "${egr_canaries[@]}"; do
  for f in "$WORK/egr19-outbound.json" "$WORK/egr19-metrics.txt" "$WORK/egr19-front.log" "$WORK/egr19-users.log" \
           "$WORK/egr19-docs.json" "$WORK/egr19-doc.json" "$WORK/egr19-controller.log"; do
    if found -F "$c" "$f"; then fail "egr_19: a canary appears in ${f##*/}"; fi
  done
done
for c in "$egr_token" "$egr_secret"; do
  for f in "$egr_merged" "$WORK/egr19-valkey.dump"; do
    if found -F "$c" "$f"; then fail "egr_19: the bearer token or the password appears in ${f##*/}"; fi
  done
done

# --- PUL-19: the injected front pods pull their deployment's egress from the controller (F9, spec §7.7) -------------------
# The traffic of SHR-19 is over. Within 2 push intervals (30 s) plus 2 pull intervals (60 s) both front pods hold the
# egress of front, and a second pull gets a 304. The pulls change no traffic: users logs nothing during the wait.
log "pul_19: the front pods pull their deployment's egress (same etag, 304 on the second pull), a users pod sees none, no canary, B's access lines unchanged"
pul_users_before=$(users_log_count) || fail "pul_19: cannot count the access lines of the users pods"
pul_want='GET /missing;GET /users/{users_id};PUT /users/{users_id};'
pul_ok() {
  local p etags=""
  for p in $egr_pods; do
    sidecar_get egr-19 "$p" /egress > "$WORK/pul19-egress-$p.json"
    [[ $(jq -r --arg a "$egr_authority" '.authorities[$a].endpoints // [] | map("\(.method) \(.template);") | sort | join("")' "$WORK/pul19-egress-$p.json" 2>/dev/null) == "$pul_want" ]] || return 1
    etags+="$(jq -r '.etag // ""' "$WORK/pul19-egress-$p.json")"$'\n'
  done
  [[ $(sort -u <<<"${etags%$'\n'}" | wc -l) == 1 && -n $(head -1 <<<"$etags") ]]
}
pul_done=0
end=$((SECONDS + 2 * 30 + 2 * 60))
while (( SECONDS < end )); do
  if pul_ok; then pul_done=1; break; fi
  sleep 3
done
(( pul_done )) || fail "pul_19: the front pods do not both list $egr_authority with $pul_want and one etag within 2 push and 2 pull intervals: $(head -c 2000 "$WORK"/pul19-egress-*.json 2>/dev/null)"
for p in $egr_pods; do
  jq -e --arg a "$egr_authority" '(.authorities | keys) == [$a] and (.pulled | type == "string")' "$WORK/pul19-egress-$p.json" >/dev/null \
    || fail "pul_19: /egress of $p does not hold exactly the authority $egr_authority and a pull time: $(head -c 1000 "$WORK/pul19-egress-$p.json")"
done
# The second pull: an empty set has an etag too, so the 304s of before the data existed do not count. The counts of
# not_modified pulls (each pod's metric, the controller's log lines) are taken now, with the data held, and must rise
# within 2 more pull intervals.
pul_nm_pod() {
  local n
  n=$(sidecar_get egr-19 "$1" /metrics \
    | awk 'index($0, "mimic_egress_pulls_total{result=\"not_modified\"} ") == 1 { printf "%d\n", $2 }' | tail -1)
  echo "${n:-0}"
}
pul_nm_log() {
  kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --all-containers --tail=-1 > "$WORK/pul19-controller.log" || return 1
  jq -R -s '[split("\n")[] | fromjson? | select(.target == "sidecar_api" and .endpoint == "/v1/workloads/{deployment}/egress"
    and .namespace == "egr-19" and .deployment == "front" and .result == "not_modified")] | length' "$WORK/pul19-controller.log"
}
declare -A pul_base
for p in $egr_pods; do pul_base[$p]=$(pul_nm_pod "$p"); done
pul_log_base=$(pul_nm_log) || fail "pul_19: cannot read the controller logs"
pul_nm() {
  local p n
  for p in $egr_pods; do
    n=$(pul_nm_pod "$p")
    (( n > pul_base[$p] )) || return 1
  done
  n=$(pul_nm_log) || return 1
  (( n > pul_log_base ))
}
pul_got=0
end=$((SECONDS + 2 * 60))
while (( SECONDS < end )); do
  if pul_nm; then pul_got=1; break; fi
  sleep 3
done
(( pul_got )) || fail "pul_19: after the data was held, a front pod or the controller log did not show a new not_modified egress pull within 2 pull intervals"
# The controller's logs: sidecar_api lines for the egress route of front with ok and not_modified.
kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --all-containers --tail=-1 > "$WORK/pul19-controller.log" || fail "pul_19: cannot read the controller logs"
for r in ok not_modified; do
  jq -R -e --arg r "$r" 'fromjson? | select(.target == "sidecar_api" and .endpoint == "/v1/workloads/{deployment}/egress"
    and .namespace == "egr-19" and .deployment == "front" and .result == $r)' "$WORK/pul19-controller.log" >/dev/null \
    || fail "pul_19: no sidecar_api line for the egress route of front with result $r in the controller logs"
done
# Isolation: a users pod (another deployment) holds no authority.
for p in $(kubectl -n disc-22 get pods -l app=users -o jsonpath='{.items[*].metadata.name}'); do
  sidecar_get disc-22 "$p" /egress > "$WORK/pul19-users-$p.json"
  jq -e '.authorities == {}' "$WORK/pul19-users-$p.json" >/dev/null \
    || fail "pul_19: /egress of the users pod $p holds an authority: $(head -c 1000 "$WORK/pul19-users-$p.json")"
done
# No canary in /egress, the controller logs or the sidecar logs of front.
: > "$WORK/pul19-sidecar.log"
for p in $egr_pods; do
  kubectl -n egr-19 logs "$p" --all-containers --tail=-1 >> "$WORK/pul19-sidecar.log" || fail "pul_19: cannot read the logs of $p"
done
for c in "${egr_canaries[@]}"; do
  for f in "$WORK"/pul19-egress-*.json "$WORK"/pul19-users-*.json "$WORK/pul19-controller.log" "$WORK/pul19-sidecar.log"; do
    if found -F "$c" "$f"; then fail "pul_19: a canary appears in ${f##*/}"; fi
  done
done
# F9 changes no traffic: B's access lines are those of before the pulls.
pul_users_after=$(users_log_count) || fail "pul_19: cannot count the access lines of the users pods after the pulls"
[[ $pul_users_before == "$pul_users_after" ]] || fail "pul_19: the users pods logged $((pul_users_after - pul_users_before)) request(s) during the pulls"

# --- SHR-20: the browser shows front's outbound endpoints and document -----------------------------------------------
# The Chromium of UI-12 is still running. The client traffic is over: users must log nothing during the run.
log "shr_20: the browser loads front's deployment page and its outbound document, with the Authority column and its link"
sleep 3
users_before=$(users_log_count) || fail "shr_20: cannot count the access lines of the users pods"
browse front /ui/workloads/egr-19/front --wait "$egr_authority" --wait '/users/{users_id}' --wait '/missing'
# Authority column: the header cell, and the cells of the outbound rows.
jq -e '[.rows[] | select(.[2] == "Authority")] | length == 1' "$WORK/browse-front.json" >/dev/null \
  || fail "shr_20: the endpoint table has no Authority column"
for row in 'GET|/users/{users_id}' 'PUT|/users/{users_id}' 'GET|/missing'; do
  jq -e --arg a "$egr_authority" --arg m "${row%%|*}" --arg t "${row#*|}" \
    '[.rows[] | select(.[0] == "outbound" and .[2] == $a and .[3] == $m and .[4] == $t)] | length == 1' "$WORK/browse-front.json" >/dev/null \
    || fail "shr_20: no outbound row $row with the authority $egr_authority in the deployment page: $(jq -c '[.rows[] | select(.[0] == "outbound")]' "$WORK/browse-front.json")"
done
# The inbound rows have no authority.
jq -e '[.rows[] | select(.[0] == "inbound" and .[2] != "")] | length == 0' "$WORK/browse-front.json" >/dev/null \
  || fail "shr_20: an inbound row has an authority"
# The link of the Authority cell leads to the outbound document (the document id, encoded or not).
jq -e --arg a "$egr_authority" '[.links[] | select(.text == $a and (.href | test("^/ui/workloads/egr-19/front/openapi/outbound-users\\.disc-22\\.svc(%3A|:)8080$")))] | length >= 3' \
  "$WORK/browse-front.json" >/dev/null \
  || fail "shr_20: the Authority cells do not link to the outbound document: $(jq -c '.links' "$WORK/browse-front.json")"
jq -e '[.links[] | select(.text | startswith("outbound-users.disc-22.svc"))] | length == 1' "$WORK/browse-front.json" >/dev/null \
  || fail "shr_20: the deployment page does not list the outbound document"
# Following the link: the document page of the document that the link names.
egr_href=$(jq -r --arg a "$egr_authority" '[.links[] | select(.text == $a)][0].href' "$WORK/browse-front.json")
# exp_11: the Endpoints tab lists front's outbound endpoints with their authority, linking to the outbound document.
browse ep-front '/ui/endpoints?deployment=egr-19/front' --wait "$egr_authority" --wait '/missing'
jq -e --arg a "$egr_authority" '[.rows[] | select(.[0] == "outbound" and .[2] == $a) | .[3] + " " + .[4]] | sort == ["GET /missing", "GET /users/{users_id}", "PUT /users/{users_id}"]' \
  "$WORK/browse-ep-front.json" >/dev/null \
  || fail "exp_11: the Endpoints tab does not list front's outbound endpoints: $(jq -c .rows "$WORK/browse-ep-front.json")"
browse ep-front-authority '/ui/endpoints?deployment=egr-19/front' --wait '/missing' --set filter-authority=users.disc-22
jq -e --arg a "$egr_authority" '([.rows[] | select(.[0] == "inbound")] | length == 0) and ([.rows[] | select(.[0] == "outbound" and .[2] == $a)] | length == 3)' \
  "$WORK/browse-ep-front-authority.json" >/dev/null \
  || fail "exp_11: the authority filter does not keep exactly the outbound rows: $(jq -c .rows "$WORK/browse-ep-front-authority.json")"
# exp_25: the Map tab draws the edge front (egr-19) -> users (disc-22) from the stored outbound counters, with the
# exchange count, the node of each end linked to its page and the edge to the Endpoints tab of its caller.
browse map /ui/map --wait 'external hosts'
jq -e '([.links[] | select(.href == "/ui/workloads/egr-19/front" and .text == "egr-19/front")] | length) == 1
  and ([.links[] | select(.href == "/ui/workloads/disc-22/users" and .text == "disc-22/users")] | length) == 1
  and ([.links[] | select((.href | startswith("/ui/endpoints?deployment=egr-19%2Ffront&authority=")) and (.text | test("^[0-9]+ calls")))] | length) >= 1' \
  "$WORK/browse-map.json" >/dev/null \
  || fail "exp_25: the Map tab does not draw the edge from egr-19/front to disc-22/users: $(jq -c '.links' "$WORK/browse-map.json")"
curl -fs --max-time 10 localhost:18082/v1/map > "$WORK/map.json" || fail "exp_25: cannot read /v1/map"
jq -e '[.edges[] | select(.from == "dep:egr-19/front" and .to == "svc:disc-22/users" and .exchanges > 0)] | length == 1' \
  "$WORK/map.json" >/dev/null \
  || fail "exp_25: /v1/map has no edge from egr-19/front to svc:disc-22/users: $(jq -c '.edges' "$WORK/map.json")"
browse outbound "$egr_href" --wait '/users/{users_id}' --expand
jq -e '(.methods | map(ascii_upcase) | unique) == ["GET", "PUT"]' "$WORK/browse-outbound.json" >/dev/null \
  || fail "shr_20: the outbound document page lists the operations $(jq -c .methods "$WORK/browse-outbound.json")"
jq -e '.text | test("GET\\s+/users/\\{users_id\\}") and test("PUT\\s+/users/\\{users_id\\}")' "$WORK/browse-outbound.json" >/dev/null \
  || fail "shr_20: the outbound document page does not show GET and PUT /users/{users_id}"
for page in front outbound; do
  for c in "${egr_canaries[@]}"; do
    if found -F "$c" "$WORK/browse-$page.json"; then fail "shr_20: a canary appears in the page $page"; fi
  done
done
users_after=$(users_log_count) || fail "shr_20: cannot count the access lines of the users pods after the browser run"
[[ $users_before == "$users_after" ]] || fail "shr_20: the users pods logged $((users_after - users_before)) request(s) during the browser run"
docker rm -f "$CHROME" >/dev/null 2>&1 || true

# --- gRPC (F14, spec §6.4, §12.16 GRP-28) ----------------------------------------------------------------------------------
# A Python gRPC pair in an enabled namespace: A (grpc-a) calls pkg.Users/Get on B (grpc-b) once a second. The sidecars
# record the unary messages and the trailers redacted, the controller's report for B (inbound) and for A (outbound)
# holds them as version 3, and its document shows the message. The image is the pinned python:3.13-slim plus grpcio
# (scripts/e2e/apps/grpc_app.py), built here like the TLS client images.
}

sec_grpc() {
log "grp_28: a Python gRPC pair A to B: the reports of both hold the redacted messages and trailers, version 3, and no canary"
ensure_e2e_cas
derive grpc "$PY_SLIM" 'pip install --no-cache-dir --require-hashes -r /tmp/requirements.txt' "" scripts/e2e/apps/grpc-requirements.txt
ns_fresh grpc-28 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n grpc-28 create configmap grpc-code --from-file=grpc_app.py=scripts/e2e/apps/grpc_app.py >/dev/null
grpc_jwt="eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ$(openssl rand -hex 8)In0.$(openssl rand -hex 16)"
grpc_bearer="grp28-bearer-$(openssl rand -hex 12)"
grpc_token="ghp_$(openssl rand -hex 18)"
grpc_canaries=("$grpc_jwt" "$grpc_bearer" "$grpc_token" e2e-trace-canary e2e-note-canary ZTJlLXRyYWNlLWNhbmFyeQ ZTJlLW5vdGUtY2FuYXJ5)
for d in grpc-a grpc-b; do
  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: $d, namespace: grpc-28}
spec: {deployment: $d, mode: discovery}
YAML
done
grpc_deploy() {
  local name=$1 role=$2 env=$3 listen=""
  # Only the server listens: the client has no port and no readiness probe.
  [[ $role == server ]] && listen="          ports: [{name: api, containerPort: 50051}]
          readinessProbe: {tcpSocket: {port: api}, periodSeconds: 1}"
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $name, namespace: grpc-28}
spec:
  replicas: 1
  selector: {matchLabels: {app: $name}}
  template:
    metadata: {labels: {app: $name}}
    spec:
      terminationGracePeriodSeconds: 5
      containers:
        - name: app
          image: mimic-e2e-grpc:$TAG
          command: [python3, /code/grpc_app.py]
          env:
            - {name: ROLE, value: $role}
            - {name: APP_NAME, value: $name}
$env
$listen
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
      volumes:
        - {name: code, configMap: {name: grpc-code}}
---
apiVersion: v1
kind: Service
metadata: {name: $name, namespace: grpc-28}
spec:
  selector: {app: $name}
  ports: [{name: api, port: 50051, targetPort: 50051}]
YAML
}
grpc_deploy grpc-b server "            - {name: RESPONSE_TOKEN, value: $grpc_token}"
kubectl -n grpc-28 rollout status deploy/grpc-b --timeout=3m >/dev/null \
  || { kubectl -n grpc-28 describe pods -l app=grpc-b >&2 || true; fail "grp_28: deployment grpc-b did not roll out"; }
grpc_deploy grpc-a client "            - {name: TARGET, value: \"grpc-b.grpc-28.svc:50051\"}
            - {name: REQUEST_JWT, value: $grpc_jwt}
            - {name: REQUEST_BEARER, value: $grpc_bearer}"
kubectl -n grpc-28 rollout status deploy/grpc-a --timeout=3m >/dev/null \
  || { kubectl -n grpc-28 describe pods -l app=grpc-a >&2 || true; fail "grp_28: deployment grpc-a did not roll out"; }
has_mimic grpc-28 app=grpc-a || fail "grp_28: grpc-a was not injected"
has_mimic grpc-28 app=grpc-b || fail "grp_28: grpc-b was not injected"
# grpc_report <deployment>: the merged report, once it holds a version 3 sample of the method with 3 exchanges.
grpc_report() {
  curl -fs --max-time 10 "localhost:18082/v1/workloads/grpc-28/$1/report" > "$WORK/grp28-$1.json" 2>/dev/null \
    && jq -e '.version == 3 and ([.. | objects | select(has("samples")) | .samples[]] | length >= 1)
      and (.exchanges >= 3)' "$WORK/grp28-$1.json" >/dev/null
}
grpc_ok=0
for _ in $(seq 40); do
  if grpc_report grpc-b && grpc_report grpc-a; then grpc_ok=1; break; fi
  sleep 3
done
(( grpc_ok )) || fail "grp_28: the reports of grpc-a and grpc-b do not hold a version 3 sample: $(head -c 600 "$WORK/grp28-grpc-b.json" 2>/dev/null)"
# The messages and the trailers, redacted: B's inbound samples and A's outbound ones.
for d in grpc-b grpc-a; do
  jq -e '[.. | objects | select(has("samples")) | .samples[] | select(.request.path == "/pkg.Users/Get")] | all(
      .request.body.media == "application/grpc"
      and .request.body.value["1"] == "ann"
      and .request.body.value["2"] == "mimic-jwt"
      and .response.body.value["1"] == "ann"
      and .response.body.value["2"] == "mimic-token"
      and .response.body.value["3"]["1"] == 7
      and (.response.trailers | map(select(.[0] == "grpc-status" and .[1] == "0")) | length == 1)
      and (.response.trailers | map(select(.[0] == "x-trace-bin" and .[1] == "mimic-secret")) | length == 1)
      and (.response.trailers | map(select(.[0] == "x-request-id" and .[1] == "r-1")) | length == 1))' \
    "$WORK/grp28-$d.json" >/dev/null \
    || fail "grp_28: the samples of $d are not the redacted messages: $(jq -c '[.. | objects | select(has("samples")) | .samples[]][0]' "$WORK/grp28-$d.json")"
done
jq -e '[.scopes.outbound // {} | keys[]] | length == 1' "$WORK/grp28-grpc-a.json" >/dev/null \
  || fail "grp_28: grpc-a holds no outbound scope for grpc-b"
# The document of B shows the message as the schema (field numbers) and an example.
curl -fs --max-time 10 "localhost:18082/v1/workloads/grpc-28/grpc-b/openapi/inbound-50051" > "$WORK/grp28-doc.json" \
  || fail "grp_28: cannot read the document of grpc-b"
jq -e '.paths["/pkg.Users/Get"].post.requestBody.content["application/grpc"].schema.properties["1"] != null
  and (.paths["/pkg.Users/Get"].post.responses["200"].content["application/grpc"].examples | length) >= 1' \
  "$WORK/grp28-doc.json" >/dev/null || fail "grp_28: the document of grpc-b does not show the message: $(head -c 800 "$WORK/grp28-doc.json")"
# Neither the app's calls nor the answers changed: A logs OK only; no canary in the reports, the documents, the store
# or any log.
grpc_log=$(kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=-1) || fail "grp_28: cannot read the log of grpc-a"
[[ $(jq -R -s 'split("\n") | map(fromjson? | select(. != null and .status != "OK")) | length' <<<"$grpc_log") == 0 ]] \
  || fail "grp_28: a call of grpc-a failed through the sidecars"
valkey_dump > "$WORK/grp28-valkey.txt"
{
  for p in $(kubectl -n grpc-28 get pods -o jsonpath='{.items[*].metadata.name}'); do kubectl -n grpc-28 logs "$p" --all-containers --tail=-1; done
  kubectl -n "$NS" logs deploy/$RELEASE-controller --tail=-1
} > "$WORK/grp28-logs.txt"
for c in "${grpc_canaries[@]}"; do
  for f in "$WORK"/grp28-grpc-a.json "$WORK"/grp28-grpc-b.json "$WORK/grp28-doc.json" "$WORK/grp28-valkey.txt" "$WORK/grp28-logs.txt"; do
    if found -F "$c" "$f"; then fail "grp_28: a canary appears in ${f##*/}"; fi
  done
done

# --- gRPC reflection (#462, spec §6.5, §12.16 GRP-63) ------------------------------------------------------------------------
# A Python gRPC service with grpcio-reflection (v1alpha, descriptors built at run time) receives unary calls holding
# name + a plain password canary that no detector catches. Reflection names redact it to mimic-password, report holds
# request.fields, OpenAPI document holds property titles, and grpc-b (without reflection) stays without fields.
log "grp_63: Python gRPC service with v1alpha reflection gives request.fields, mimic-password, and OpenAPI titles"
grp63_pw="e2e-login-pw-$(openssl rand -hex 3)"
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: grpc-r-server, namespace: grpc-28}
spec: {deployment: grpc-r-server, mode: discovery}
YAML
grpc_deploy grpc-r-server server "            - {name: REFLECT, value: \"1\"}"
kubectl -n grpc-28 rollout status deploy/grpc-r-server --timeout=3m >/dev/null \
  || { kubectl -n grpc-28 describe pods -l app=grpc-r-server >&2 || true; fail "grp_63: deployment grpc-r-server did not roll out"; }
grpc_deploy grpc-r-client client "            - {name: TARGET, value: \"grpc-r-server.grpc-28.svc:50051\"}
            - {name: REQUEST_PASSWORD, value: $grp63_pw}"
kubectl -n grpc-28 rollout status deploy/grpc-r-client --timeout=3m >/dev/null \
  || { kubectl -n grpc-28 describe pods -l app=grpc-r-client >&2 || true; fail "grp_63: deployment grpc-r-client did not roll out"; }
has_mimic grpc-28 app=grpc-r-server || fail "grp_63: grpc-r-server was not injected"
has_mimic grpc-28 app=grpc-r-client || fail "grp_63: grpc-r-client was not injected"

grp63_report() {
  curl -fs --max-time 10 "localhost:18082/v1/workloads/grpc-28/grpc-r-server/report" > "$WORK/grp63-grpc-r-server.json" 2>/dev/null \
    && jq -e '[.. | objects | select(has("samples")) | .samples[] | select(.request.path == "/pkg.Users/Get")]
      | length >= 1 and all(
        .request.fields["1"] == "name"
        and .request.fields["2"] == "password"
        and .request.body.value["1"] == "ann"
        and .request.body.value["2"] == "mimic-password")' "$WORK/grp63-grpc-r-server.json" >/dev/null
}
grp63_ok=0
for _ in $(seq 40); do
  if grp63_report; then grp63_ok=1; break; fi
  sleep 3
done
(( grp63_ok )) || fail "grp_63: the report of grpc-r-server lacks request.fields or mimic-password: $(head -c 600 "$WORK/grp63-grpc-r-server.json" 2>/dev/null)"

curl -fs --max-time 10 "localhost:18082/v1/workloads/grpc-28/grpc-r-server/openapi/inbound-50051" > "$WORK/grp63-doc.json" \
  || fail "grp_63: cannot read the OpenAPI document of grpc-r-server"
jq -e '.paths["/pkg.Users/Get"].post.requestBody.content["application/grpc"].schema.properties["1"].title == "name"
  and .paths["/pkg.Users/Get"].post.requestBody.content["application/grpc"].schema.properties["2"].title == "password"' \
  "$WORK/grp63-doc.json" >/dev/null \
  || fail "grp_63: the OpenAPI document of grpc-r-server lacks property titles: $(head -c 600 "$WORK/grp63-doc.json")"

grp63_r_pod=$(kubectl -n grpc-28 get pods -l app=grpc-r-server -o jsonpath='{.items[0].metadata.name}')
grp63_metrics=$(sidecar_get grpc-28 "$grp63_r_pod" /metrics) || fail "grp_63: cannot scrape grpc-r-server sidecar /metrics"
grep -qE '^mimic_grpc_reflection_total\{result="loaded"\} 1$' <<<"$grp63_metrics" \
  || fail "grp_63: mimic_grpc_reflection_total{result=\"loaded\"} is not 1"

grp63_r_log=$(kubectl -n grpc-28 logs "$grp63_r_pod" -c mimic-sidecar --tail=-1) || fail "grp_63: cannot read grpc-r-server sidecar logs"
[[ $(jq -R -s 'split("\n") | map(fromjson? | select(. != null and .message == "grpc reflection loaded")) | length' <<<"$grp63_r_log") == 1 ]] \
  || fail "grp_63: grpc-r-server did not log grpc reflection loaded once"

grp63_b_pod=$(kubectl -n grpc-28 get pods -l app=grpc-b -o jsonpath='{.items[0].metadata.name}')
grp63_b_log=$(kubectl -n grpc-28 logs "$grp63_b_pod" -c mimic-sidecar --tail=-1) || fail "grp_63: cannot read grpc-b sidecar logs"
[[ $(jq -R -s 'split("\n") | map(fromjson? | select(. != null and .message == "grpc reflection unavailable")) | length' <<<"$grp63_b_log") == 1 ]] \
  || fail "grp_63: grpc-b did not log grpc reflection unavailable once"
jq -e '[.. | objects | select(has("samples")) | .samples[]] | all(.request.fields == null and .response.fields == null)' \
  "$WORK/grp28-grpc-b.json" >/dev/null \
  || fail "grp_63: grpc-b report unexpectedly holds fields"

valkey_dump > "$WORK/grp63-valkey.txt"
{
  for p in $(kubectl -n grpc-28 get pods -o jsonpath='{.items[*].metadata.name}'); do kubectl -n grpc-28 logs "$p" --all-containers --tail=-1; done
  kubectl -n "$NS" logs deploy/"$RELEASE"-controller --tail=-1
} > "$WORK/grp63-logs.txt"
for f in "$WORK/grp63-grpc-r-server.json" "$WORK/grp63-doc.json" "$WORK/grp63-valkey.txt" "$WORK/grp63-logs.txt"; do
  if found -F "$grp63_pw" "$f"; then fail "grp_63: password canary appears in ${f##*/}"; fi
done

# --- gRPC server streaming, recorded (#464, spec §6.4, §12.16 GRP-46) --------------------------------------------------------
# The client of grpc-a also calls the server-streaming pkg.Users/Watch (5 messages 200 ms apart, the third holding the real
# token) once a second: the reports of grpc-b (inbound) and grpc-a (outbound) hold it as the first message and 4 steps, the
# token a placeholder, the delays bucket values that add up to the pace of the stream.
log "grp_46: the reports hold the server-streaming call as steps"
# grpc_stream <deployment>: the merged report, once every Watch sample holds its 4 steps.
grpc_stream() {
  curl -fs --max-time 10 "localhost:18082/v1/workloads/grpc-28/$1/report" > "$WORK/grp46-$1.json" 2>/dev/null \
    && jq -e '[.. | objects | select(has("samples")) | .samples[] | select(.request.path == "/pkg.Users/Watch")]
      | length >= 1 and all(
        .request.body.value["1"] == "ann"
        and .response.body.value["1"] == 1
        and (.response.stream | length == 4 and (map(.message["1"]) == [2, 3, 4, 5])
          and .[1].message["2"] == "mimic-token" and ((map(.delay_ms) | add) >= 600) and all(.[]; (.delay_ms | type) == "number")))' \
      "$WORK/grp46-$1.json" >/dev/null
}
grpc_stream_ok=0
for _ in $(seq 40); do
  if grpc_stream grpc-b && grpc_stream grpc-a; then grpc_stream_ok=1; break; fi
  sleep 3
done
(( grpc_stream_ok )) || fail "grp_46: the reports do not hold the stream as 4 steps: $(jq -c '[.. | objects | select(has("samples")) | .samples[] | select(.request.path == "/pkg.Users/Watch")][0].response' "$WORK/grp46-grpc-b.json" 2>/dev/null | head -c 800)"
for c in "${grpc_canaries[@]}"; do
  for f in "$WORK/grp46-grpc-a.json" "$WORK/grp46-grpc-b.json"; do
    if found -F "$c" "$f"; then fail "grp_46: a canary appears in ${f##*/}"; fi
  done
done

# --- gRPC mock replay (#463, spec §8, §12.16 GRP-35) ------------------------------------------------------------------------
# The pair of grp_28 goes on: grpc-a is switched to mock and grpc-b is scaled to 0. The sidecar of grpc-a answers the call
# from the egress set it pulled (format 2), so the client still gets OK and the recorded message, whose token field is
# the placeholder (the server sent a real one: only a replay shows `mimic-token`).
log "grp_35: grpc-a in mock with grpc-b scaled to 0 still gets OK and the recorded message"
kubectl -n grpc-28 patch mimicworkload grpc-a --type merge -p '{"spec":{"mode":"mock"}}' >/dev/null
# grpc_mocked <since>: a line of grpc-a, after the first <since> lines, with status OK and the placeholder in the answer.
grpc_mocked() {
  kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=-1 2>/dev/null | jq -R -s -e --argjson n "$1" \
    '[split("\n")[] | fromjson? | select(. != null)] | .[$n:] | map(select(.status == "OK" and .mocked == true)) | length >= 1' >/dev/null
}
grpc_mocked_ok=0
for _ in $(seq 60); do
  if grpc_mocked 0; then grpc_mocked_ok=1; break; fi
  sleep 3
done
(( grpc_mocked_ok )) || fail "grp_35: grpc-a does not get the recorded message in mock within 3 minutes: $(kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=3)"
kubectl -n grpc-28 scale deploy/grpc-b --replicas=0 >/dev/null
kubectl -n grpc-28 wait --for=delete pod -l app=grpc-b --timeout=2m >/dev/null || fail "grp_35: the pod of grpc-b did not go away"
grpc_seen=$(kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=-1 | grep -c '^{') || true
sleep 8
# Every call after the scale-down is OK and mocked: the real server is not there.
kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=-1 | jq -R -s -e --argjson n "$grpc_seen" \
  '[split("\n")[] | fromjson? | select(. != null)] | .[$n:] | length >= 3 and all(.status == "OK" and .mocked == true)' >/dev/null \
  || fail "grp_35: a call of grpc-a failed or was not the recorded message with grpc-b at 0: $(kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=5)"
# The server-streaming call is replayed as the sequence (GRP-46): the 5 messages in order, over the recorded pace.
kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=-1 | jq -R -s -e --argjson n "$grpc_seen" \
  '[split("\n")[] | fromjson? | select(. != null)] | .[$n:] | map(select(.method == "/pkg.Users/Watch"))
    | length >= 2 and all(.status == "OK" and .mocked == true and .order == [1, 2, 3, 4, 5] and .span_ms >= 600)' >/dev/null \
  || fail "grp_46: the stream was not replayed in order at its pace with grpc-b at 0: $(kubectl -n grpc-28 logs deploy/grpc-a -c app --tail=4)"
{
  for p in $(kubectl -n grpc-28 get pods -o jsonpath='{.items[*].metadata.name}'); do kubectl -n grpc-28 logs "$p" --all-containers --tail=-1; done
} > "$WORK/grp35-logs.txt"
# The reports of both workloads too: a mock never writes a raw value into one (GRP-35).
for d in grpc-a grpc-b; do
  curl -fs --max-time 10 "localhost:18082/v1/workloads/grpc-28/$d/report" > "$WORK/grp35-$d.json" \
    || fail "grp_35: cannot read the report of $d"
done
for c in "${grpc_canaries[@]}"; do
  for f in "$WORK/grp35-logs.txt" "$WORK/grp35-grpc-a.json" "$WORK/grp35-grpc-b.json"; do
    if found -F "$c" "$f"; then fail "grp_35: a canary appears in ${f##*/}"; fi
  done
done
# Leave grpc-b as the section found it (GRP-46): scaled back to its replica.
kubectl -n grpc-28 scale deploy/grpc-b --replicas=1 >/dev/null
kubectl -n grpc-28 rollout status deploy/grpc-b --timeout=3m >/dev/null \
  || fail "grp_46: grpc-b did not come back after the scale-up"

# --- Mock mode (F10, spec §8, §12.11 MCK-19; MCK-16 on a live connection) --------------------------------------------
# front (injected, 2 pods) in mck-19 calls users (disc-22) and an HTTPS provider (mck-19-provider, not injected) in
# discovery until the egress is pulled. spec.mode mock then answers its calls, a pod created by a scale-up starts in
# mock, and spec.mode discovery brings the calls back. A keep-alive connection of front's app to users is open across
# both switches (MCK-16 in the cluster). Each switch waits up to 2 pull intervals (60 s by default) and a status pass.
}

sec_mock_load() {
ensure_disc_22_apps
CHART_DIRTY=1
install --set controller.status.podWindow=90s --set controller.status.interval=5s >/dev/null || fail "mck_19: helm upgrade with podWindow=90s"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "mck_19: the controller did not roll out"
admin_forward
ui_forward
log "mck_19: front in discovery calls users and an HTTPS provider; its egress is pulled"
ensure_e2e_cas
ensure_derived_python
ns_fresh mck-19 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh mck-19-provider
issue mck-provider e2e-ca provider.mck-19-provider.svc
kubectl -n mck-19-provider create secret tls provider-cert --cert="$WORK/mck-provider.crt" --key="$WORK/mck-provider.key" >/dev/null
kubectl -n mck-19-provider create configmap provider-code --from-file=provider.py=scripts/e2e/apps/provider.py >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: provider, namespace: mck-19-provider}
spec:
  replicas: 1
  selector: {matchLabels: {app: provider}}
  template:
    metadata: {labels: {app: provider}}
    spec:
      containers:
        - name: provider
          image: $PY
          command: [python3, /code/provider.py]
          ports: [{containerPort: 8443}]
          volumeMounts:
            - {name: code, mountPath: /code, readOnly: true}
            - {name: certs, mountPath: /certs, readOnly: true}
      volumes:
        - {name: code, configMap: {name: provider-code}}
        - {name: certs, secret: {secretName: provider-cert}}
---
apiVersion: v1
kind: Service
metadata: {name: provider, namespace: mck-19-provider}
spec:
  selector: {app: provider}
  ports: [{name: https, port: 443, targetPort: 8443}]
YAML
kubectl -n mck-19-provider rollout status deploy/provider --timeout=2m >/dev/null || fail "mck_19: the provider did not roll out"

# front: the python image derived with the e2e CA (tls_25), so that its HTTPS calls to the provider trust the
# destination through mimic exactly as the TLS clients do. The MimicWorkload says mode discovery.
kubectl -n mck-19 create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: front, namespace: mck-19}
spec: {deployment: front, mode: discovery}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: front, namespace: mck-19}
spec:
  replicas: 2
  selector: {matchLabels: {app: front}}
  template:
    metadata: {labels: {app: front}}
    spec:
      terminationGracePeriodSeconds: 5
      containers:
        - name: app
          image: mimic-e2e-python:$TAG
          imagePullPolicy: Never
          command: [python3, /code/service.py]
          env:
            - {name: APP_NAME, value: front}
            - {name: UPSTREAM, value: "http://users.disc-22.svc:8080"}
            - {name: PROVIDER, value: "https://provider.mck-19-provider.svc"}
          ports: [{name: api, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: api}, periodSeconds: 1}
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
      volumes:
        - {name: code, configMap: {name: apps-code}}
---
apiVersion: v1
kind: Service
metadata: {name: front, namespace: mck-19}
spec:
  selector: {app: front}
  ports: [{name: api, port: 8080, targetPort: api}]
YAML
kubectl -n mck-19 rollout status deploy/front --timeout=3m >/dev/null \
  || { kubectl -n mck-19 describe pods -l app=front >&2 || true; fail "mck_19: deployment front did not roll out"; }
has_mimic mck-19 app=front || fail "mck_19: front was not injected"
mck_pods=$(kubectl -n mck-19 get pods -l app=front -o jsonpath='{.items[*].metadata.name}')
[[ $(wc -w <<<"$mck_pods") == 2 ]] || fail "mck_19: front has not 2 pods: '$mck_pods'"

# mck_app_count <namespace> <label> <container> <jq boolean>: the access lines of the pods' container for which the
# boolean holds, summed over the pods. A failed read is fatal (no pipe hides it).
mck_app_count() {
  local pods p log n total=0
  pods=$(kubectl -n "$1" get pods -l "$2" -o jsonpath='{.items[*].metadata.name}') || return 1
  [[ -n $pods ]] || return 1
  for p in $pods; do
    log=$(kubectl -n "$1" logs "$p" -c "$3") || return 1
    n=$(jq -R -s "split(\"\n\") | map(fromjson? | select(. != null and (.method? != null) and ($4))) | length" <<< "$log") || return 1
    total=$((total + n))
  done
  echo "$total"
}
# mck_users <boolean> / mck_provider <boolean>: the access lines of users (disc-22) and of the provider.
mck_users() { mck_app_count disc-22 app=users app "$1"; }
mck_provider() { mck_app_count mck-19-provider app=provider provider "$1"; }
# mck_sidecar <boolean>: the outbound access lines of the front sidecars for which the boolean holds (summed).
mck_sidecar() {
  local p log n total=0
  for p in $mck_pods_now; do
    log=$(kubectl -n mck-19 logs "$p" -c mimic-sidecar) || return 1
    n=$(jq -R -s "split(\"\n\") | map(fromjson? | select(. != null and .target == \"access\" and .direction == \"outbound\" and ($1))) | length" <<< "$log") || return 1
    total=$((total + n))
  done
  echo "$total"
}

# The calls of front, from the client pod: GETs of users and of the provider, each on a new connection (so that the
# Service spreads them over both pods), with a canary in the Authorization header. In mock the answers are the
# recorded ones (any id matches the endpoint); with $3 = 1 one call goes to a path no endpoint has (a miss).
mck_canary="mck19-$(openssl rand -hex 16)"
mck_batch() {
  kubectl -n disc-22-client exec -i client -- python3 - "$mck_canary" "$1" "$2" <<'PY'
import json, sys, urllib.error, urllib.request
canary, first, unrecorded = sys.argv[1], int(sys.argv[2]), sys.argv[3] == "1"
base = "http://front.mck-19.svc:8080/front"
auth = {"Authorization": f"Bearer {canary}", "X-Tenant-Key": canary}
def get(path):
    try:
        with urllib.request.urlopen(urllib.request.Request(base + path, headers=auth), timeout=20) as r:
            r.read()
            return r.status
    except urllib.error.HTTPError as e:
        e.read()
        return e.code
users = [get(f"/users/{first + n}") for n in range(12)]
provider = [get(f"/provider/rates/{n}") for n in range(4)]
unrec = get(f"/users/{first}/unrecorded/deep") if unrecorded else None
print(json.dumps({"users": users, "provider": provider, "unrecorded": unrec}))
PY
}
# mck_batch_ok <json> <expected status>: every call of the batch got that status (the 599 of the unrecorded call aside).
mck_batch_ok() {
  jq -e --argjson s "$2" '([.users[], .provider[]] | all(. == $s)) and (.unrecorded == null or .unrecorded == 599)' <<< "$1" >/dev/null
}

# The egress of a front pod (its sidecar's /egress, loopback through a port-forward) holds the users and the provider.
mck_snapshot() {
  local out
  out=$(sidecar_get mck-19 "$1" /egress) || return 1
  jq -e '(.authorities | keys | any(startswith("users.disc-22.svc:8080"))) and (.authorities | keys | any(startswith("provider.mck-19-provider.svc")))' <<< "$out" >/dev/null
}

mck_pods_now=$mck_pods
# The predicate of a mocked exchange (the access line's `mock` is exact, endpoint or fallback for an answer).
MOCKED='.mock == "exact" or .mock == "endpoint" or .mock == "fallback"'
before_users=$(mck_users 'true') || fail "mck_19: cannot count the access lines of the users pods"
before_provider=$(mck_provider 'true') || fail "mck_19: cannot count the access lines of the provider pod"
before_mock=$(mck_sidecar '.mock != null') || fail "mck_19: cannot read the sidecar access lines of front"
discovery_json=$(mck_batch 310000 0) || fail "mck_19: the calls of front in discovery failed"
mck_batch_ok "$discovery_json" 200 || fail "mck_19: front did not get 200 for every call in discovery: $discovery_json"
[[ $(mck_users 'true') == $((before_users + 12)) ]] || fail "mck_19: users did not receive the 12 calls of front in discovery"
[[ $(mck_provider 'true') == $((before_provider + 4)) ]] || fail "mck_19: the provider did not receive the 4 calls of front in discovery"
[[ $(mck_sidecar '.mock != null') == "$before_mock" ]] || fail "mck_19: a discovery call was counted as mocked"

snap=0
end=$((SECONDS + 240))
while (( SECONDS < end )); do
  all=1
  for p in $mck_pods; do
    if ! mck_snapshot "$p"; then all=0; break; fi
  done
  if (( all )); then snap=1; break; fi
  sleep 5
done
(( snap )) || fail "mck_19: the egress of front does not hold users and the provider within 4 minutes"

# The live connection: an app-level keep-alive connection of front's app to users, opened in a front pod and driven
# by a process that waits for files in the container (touch in /tmp/mck-live). Its answers show x-mimic-match.
live_pod=${mck_pods%% *}
mck_live_py=$(cat <<'PY'
import http.client, json, os, time
D = "/tmp/mck-live"
os.makedirs(D, exist_ok=True)
def emit(**kw):
    print(json.dumps(kw), flush=True)
def wait(name):
    end = time.time() + 400
    while not os.path.exists(f"{D}/{name}"):
        if time.time() > end:
            raise SystemExit(f"timeout waiting for {name}")
        time.sleep(0.2)
def get(conn, path):
    conn.request("GET", path, headers={"Authorization": "Bearer live"})
    r = conn.getresponse()
    r.read()
    return r.status, r.getheader("x-mimic-match")
def connect():
    conn = http.client.HTTPConnection("users.disc-22.svc", 8080, timeout=30)
    conn.connect()
    return conn
def port_of(conn):
    return conn.sock.getsockname()[1] if conn.sock is not None else None
conn = connect()
emit(step="ready")
status, match = get(conn, "/users/320001")
emit(step="discovery", status=status, match=match, port=port_of(conn))
wait("to-mock")
reconnected = False
try:
    status, match = get(conn, "/users/320002")
except (http.client.RemoteDisconnected, ConnectionResetError, BrokenPipeError):
    # The sidecar closes an idle keep-alive connection of the mocked path after 30 s (spec §8): a new connection, reported.
    conn.close()
    conn = connect()
    reconnected = True
    status, match = get(conn, "/users/320002")
emit(step="mock", status=status, match=match, port=port_of(conn), reconnected=reconnected)
wait("to-discovery")
try:
    status, match = get(conn, "/users/320003")
    emit(step="old-connection", status=status, match=match, port=port_of(conn))
except (http.client.HTTPException, OSError):
    emit(step="old-connection", closed=True)
conn.close()
conn = connect()
status, match = get(conn, "/users/320004")
emit(step="new-connection", status=status, match=match, port=port_of(conn))
conn.close()
emit(step="done")
PY
)
kubectl -n mck-19 exec "$live_pod" -c app -- python3 -u -c "$mck_live_py" > "$WORK/mck19-live.out" 2>&1 &
live_pid=$!
PIDS+=("$live_pid")
# live_step <step>: the JSON line of the live process with that step, or nothing.
live_step() { jq -R -s --arg s "$1" 'split("\n") | map(fromjson? | select(. != null and .step == $s)) | .[0] // empty' "$WORK/mck19-live.out"; }
# live_wait <step> <seconds>: polls until the live process printed the step.
live_wait() {
  local end=$((SECONDS + $2))
  while (( SECONDS < end )); do
    [[ -z $(live_step "$1") ]] || return 0
    sleep 1
  done
  return 1
}
live_wait ready 60 || fail "mck_19: the live connection process did not start"
live_step discovery | jq -e '.status == 200 and .match == null and (.port | type == "number")' >/dev/null || fail "mck_19: the live connection in discovery was not forwarded: $(live_step discovery)"
live_p1=$(live_step discovery | jq -r '.port')

# mode_wait <mode> <pods> <otherPods> <seconds>: the status of front converges (status.mode, MCK-07, MCK-09).
mode_wait() {
  local end=$((SECONDS + $4)) s
  while (( SECONDS < end )); do
    s=$(kubectl -n mck-19 get mimicworkload front -o jsonpath='{.status.mode}') || return 1
    if jq -e --arg m "$1" --argjson p "$2" --argjson o "$3" '.mode == $m and .pods == $p and .otherPods == $o' <<< "$s" >/dev/null 2>&1; then
      return 0
    fi
    sleep 5
  done
  return 1
}

log "mck_19: spec.mode mock makes status.mode converge to mock with 2 pods, and front's calls are answered by mock"
mock_before_switch=$(mck_sidecar "$MOCKED") || fail "mck_19: cannot read the sidecar access lines of front"
kubectl -n mck-19 patch mimicworkload front --type merge -p '{"spec":{"mode":"mock"}}' >/dev/null
mode_wait mock 2 0 150 || fail "mck_19: status.mode did not converge to mock with 2 pods within 2 pull intervals: $(kubectl -n mck-19 get mimicworkload front -o jsonpath='{.status.mode}')"

# MSX-04 (E), spec §12.37: spec.mock.match CRD validation, strict default (599 no_match), switch to lenient and back.
log "msx_04: spec.mock.match defaults to strict (599 no_match), switches to lenient and back with no restart"
msx_04_apply() {
  printf 'apiVersion: mimic.platform.io/v1alpha1\nkind: MimicWorkload\nmetadata: {name: msx-04-crd, namespace: mck-19}\n%s\n' "$1" \
    | kubectl apply -f - >/dev/null 2>&1
}
msx_04_apply "spec: {deployment: msx-04-dummy, mock: {match: strict}}" || fail "msx_04: CRD rejected spec.mock.match: strict"
msx_04_apply "spec: {deployment: msx-04-dummy, mock: {match: lenient}}" || fail "msx_04: CRD rejected spec.mock.match: lenient"
! msx_04_apply "spec: {deployment: msx-04-dummy, mock: {match: Strict}}" || fail "msx_04: CRD accepted spec.mock.match: Strict"
! msx_04_apply "spec: {deployment: msx-04-dummy, mock: {match: exact}}" || fail "msx_04: CRD accepted spec.mock.match: exact"
! msx_04_apply "spec: {deployment: msx-04-dummy, mock: {match: 1}}" || fail "msx_04: CRD accepted spec.mock.match: 1"
msx_04_apply "spec: {deployment: msx-04-dummy, mock: {latencyFactor: 1}}" || fail "msx_04: CRD rejected spec.mock without match"
[[ $(kubectl -n mck-19 get mimicworkload msx-04-crd -o jsonpath='{.spec.mock.match}') == strict ]] \
  || fail "msx_04: spec.mock without match did not default to strict"
kubectl -n mck-19 delete mimicworkload msx-04-crd --ignore-not-found >/dev/null

msx_pod=${mck_pods_now%% *}
msx_users_before=$(mck_users 'true') || fail "msx_04: cannot count the access lines of the users pods"
msx_restarts_before=$(kubectl -n mck-19 get pods -l app=front -o jsonpath='{range .items[*].status.containerStatuses[*]}{.restartCount}{" "}{end}{range .items[*].status.initContainerStatuses[*]}{.restartCount}{" "}{end}')
msx_call() {
  local pod=${1:-$msx_pod}
  kubectl -n mck-19 exec "$pod" -c app -- python3 -c '
import json, urllib.request, urllib.error
try:
    with urllib.request.urlopen("http://users.disc-22.svc:8080/users/340001?msx=1", timeout=20) as r:
        r.read()
        print(json.dumps({"status": r.status, "match": r.headers.get("x-mimic-match")}))
except urllib.error.HTTPError as e:
    e.read()
    print(json.dumps({"status": e.code, "match": None}))
'
}
msx_strict_json=$(msx_call) || fail "msx_04: the call in default strict mode failed"
jq -e '.status == 599' <<< "$msx_strict_json" >/dev/null \
  || fail "msx_04: expected 599 in default strict mode, got: $msx_strict_json"
msx_misses=$(mck_sidecar '.mock == "miss" and .mock_miss == "no_match"') || fail "msx_04: cannot read sidecar access lines"
(( msx_misses >= 1 )) || fail "msx_04: no mock_miss: no_match in sidecar access lines of front"

kubectl -n mck-19 patch mimicworkload front --type merge -p '{"spec":{"mock":{"match":"lenient"}}}' >/dev/null
msx_lenient_ok=0
end=$((SECONDS + 150))
while (( SECONDS < end )); do
  msx_res=$(msx_call) || fail "msx_04: the call after switching to lenient failed"
  if jq -e '.status == 200 and (.match == "endpoint" or .match == "fallback")' <<< "$msx_res" >/dev/null 2>&1; then
    msx_lenient_ok=1
    break
  fi
  sleep 5
done
(( msx_lenient_ok )) || fail "msx_04: call did not return 200 (endpoint|fallback) within 2 pull intervals in lenient mode"
msx_restarts_after=$(kubectl -n mck-19 get pods -l app=front -o jsonpath='{range .items[*].status.containerStatuses[*]}{.restartCount}{" "}{end}{range .items[*].status.initContainerStatuses[*]}{.restartCount}{" "}{end}')
[[ $msx_restarts_after == "$msx_restarts_before" ]] \
  || fail "msx_04: front container restart count changed ($msx_restarts_before -> $msx_restarts_after)"

kubectl -n mck-19 patch mimicworkload front --type merge -p '{"spec":{"mock":{"match":"strict"}}}' >/dev/null
msx_strict_ok=0
end=$((SECONDS + 150))
while (( SECONDS < end )); do
  msx_res=$(msx_call) || fail "msx_04: the call after switching back to strict failed"
  if jq -e '.status == 599' <<< "$msx_res" >/dev/null 2>&1; then
    msx_strict_ok=1
    break
  fi
  sleep 5
done
(( msx_strict_ok )) || fail "msx_04: call did not return 599 within 2 pull intervals after switching back to strict"
[[ $(mck_users 'true') == "$msx_users_before" ]] \
  || fail "msx_04: users pods logged a request during msx_04"

# §12.37: the remaining mck_19 calls test unrecorded IDs on endpoint/fallback; switch front to lenient and wait for every pod.
kubectl -n mck-19 patch mimicworkload front --type merge -p '{"spec":{"mock":{"match":"lenient"}}}' >/dev/null
msx_mck19_ok=0
end=$((SECONDS + 150))
while (( SECONDS < end )); do
  msx_all=1
  for p in $mck_pods_now; do
    msx_res=$(msx_call "$p") || fail "mck_19: the lenient probe on $p failed"
    if ! jq -e '.status == 200 and (.match == "endpoint" or .match == "fallback")' <<< "$msx_res" >/dev/null 2>&1; then
      msx_all=0
      break
    fi
  done
  if (( msx_all )); then
    msx_mck19_ok=1
    break
  fi
  sleep 5
done
(( msx_mck19_ok )) || fail "mck_19: not all front pods applied lenient within 2 pull intervals"
# The live connection: its next request, on the same connection, is answered by mock (MCK-16 on the cluster).
kubectl -n mck-19 exec "$live_pod" -c app -- touch /tmp/mck-live/to-mock
live_wait mock 60 || fail "mck_19: the live connection did not answer after the switch to mock"
live_step mock | jq -e --argjson p1 "$live_p1" '.status == 200 and (.match == "exact" or .match == "endpoint" or .match == "fallback")
  and (.port == $p1 or .reconnected == true)' >/dev/null \
  || fail "mck_19: the live connection in mock was not answered by mock on the discovery connection: $(live_step mock)"
# The sidecar closes a mocked connection idle for 30 s: then the mock step used a new connection, and it is said so.
if [[ $(live_step mock | jq -r '.reconnected') == true ]]; then log "mck_19: the live connection was closed while idle in mock (30 s); the mock step used a new one"; fi

users_before_mock=$(mck_users 'true') || fail "mck_19: cannot count the access lines of the users pods"
provider_before_mock=$(mck_provider 'true') || fail "mck_19: cannot count the access lines of the provider pod"
mock_json=$(mck_batch 330000 0) || fail "mck_19: the calls of front in mock failed"
mck_batch_ok "$mock_json" 200 || fail "mck_19: front did not get 200 for every call in mock: $mock_json"
[[ $(mck_users 'true') == "$users_before_mock" ]] || fail "mck_19: users logged $(( $(mck_users 'true') - users_before_mock )) request(s) in mock"
[[ $(mck_provider 'true') == "$provider_before_mock" ]] || fail "mck_19: the provider logged a request in mock"
mocked=$(mck_sidecar "$MOCKED") || fail "mck_19: cannot read the sidecar access lines of front"
(( mocked - mock_before_switch >= 17 )) || fail "mck_19: the sidecars logged $((mocked - mock_before_switch)) mocked exchanges after the switch, expected 16 (the batch) and the live call"
# A call to a path no endpoint has gets 599 from mock, and no request leaves for users.
mock_miss_json=$(mck_batch 330100 1) || fail "mck_19: the call to an unrecorded path failed"
[[ $(jq -r '.unrecorded' <<< "$mock_miss_json") == 599 ]] || fail "mck_19: a call to an unrecorded path did not get 599: $mock_miss_json"
misses=$(mck_sidecar '.mock == "miss" and .mock_miss == "endpoint"') || fail "mck_19: cannot read the sidecar access lines of front"
(( misses >= 1 )) || fail "mck_19: no endpoint miss in the sidecar access lines of front"
[[ $(mck_users 'true') == "$users_before_mock" ]] || fail "mck_19: users logged a request for the unrecorded path"

log "mck_19: a pod created by a scale-up starts in mock and its first call is answered by mock"
kubectl -n mck-19 scale deploy/front --replicas=3 >/dev/null
kubectl -n mck-19 rollout status deploy/front --timeout=3m >/dev/null || fail "mck_19: front did not scale to 3"
new_pod=""
for p in $(kubectl -n mck-19 get pods -l app=front -o jsonpath='{.items[*].metadata.name}'); do
  case " $mck_pods " in *" $p "*) ;; *) new_pod=$p ;; esac
done
[[ -n $new_pod ]] || fail "mck_19: no new front pod after the scale-up"
[[ $(jp mck-19 "$new_pod" '{.spec.initContainers[?(@.name=="mimic-sidecar")].env[?(@.name=="MIMIC_MODE")].value}') == mock ]] \
  || fail "mck_19: the scale-up pod $new_pod has no MIMIC_MODE=mock"
mck_pods_now=$(kubectl -n mck-19 get pods -l app=front -o jsonpath='{.items[*].metadata.name}')
mck_pods=$mck_pods_now
# Its sidecar started in mock from the environment, not from a pull.
kubectl -n mck-19 logs "$new_pod" -c mimic-sidecar \
  | jq -R -e -s 'split("\n") | map(fromjson? | select(. != null and .message == "mode changed" and .mode == "mock" and .source == "env")) | length > 0' >/dev/null \
  || fail "mck_19: the sidecar of $new_pod did not log mode changed to mock from the environment"
end=$((SECONDS + 120))
new_snap=0
while (( SECONDS < end )); do
  if mck_snapshot "$new_pod"; then new_snap=1; break; fi
  sleep 3
done
(( new_snap )) || fail "mck_19: the scale-up pod did not pull the egress with users and the provider"
mode_wait mock 3 0 150 || fail "mck_19: status.mode did not show 3 pods in mock: $(kubectl -n mck-19 get mimicworkload front -o jsonpath='{.status.mode}')"
new_users_before=$(mck_users 'true') || fail "mck_19: cannot count the access lines of the users pods"
new_call=$(kubectl -n mck-19 exec "$new_pod" -c app -- python3 -c '
import json, urllib.request, urllib.error
try:
    with urllib.request.urlopen("http://users.disc-22.svc:8080/users/340001", timeout=20) as r:
        body = r.read(); print(json.dumps({"status": r.status, "match": r.headers.get("x-mimic-match"), "legacy": b"<redacted>" in body, "cookie": r.headers.get("set-cookie")}))
except urllib.error.HTTPError as e:
    print(json.dumps({"status": e.code, "match": None}))
' 2>&1) || fail "mck_19: the first call of $new_pod failed"
jq -e '.status == 200 and (.match == "exact" or .match == "endpoint" or .match == "fallback")' <<< "$new_call" >/dev/null \
  || fail "mck_19: the first call of $new_pod was not answered by mock: $new_call"
jq -e '.legacy == false and .cookie == "sid=mimic-cookie"' <<< "$new_call" >/dev/null \
  || fail "mck_19: a mock answer carries <redacted>, or its set-cookie is not sid=mimic-cookie (PLH-07, PLH-10)"
[[ $(mck_users 'true') == "$new_users_before" ]] || fail "mck_19: users logged the first call of $new_pod"

log "mck_19: spec.mode discovery brings the calls back to users and the provider, and the live connection is forwarded again"
kubectl -n mck-19 patch mimicworkload front --type merge -p '{"spec":{"mode":"discovery"}}' >/dev/null
mode_wait discovery 3 0 150 || fail "mck_19: status.mode did not converge to discovery with otherPods 0 within 2 pull intervals: $(kubectl -n mck-19 get mimicworkload front -o jsonpath='{.status.mode}')"
kubectl -n mck-19 exec "$live_pod" -c app -- touch /tmp/mck-live/to-discovery
live_wait done 150 || fail "mck_19: the live connection process did not finish after the switch to discovery"
wait "$live_pid" || fail "mck_19: the live connection process failed"
[[ $(live_step old-connection | jq -r '(.closed // false) or (.match == null)') == true ]] \
  || fail "mck_19: the mocked connection answered after the switch to discovery: $(live_step old-connection)"
live_step new-connection | jq -e --argjson p1 "$live_p1" '.status == 200 and .match == null and .port != $p1' >/dev/null \
  || fail "mck_19: the new connection after the switch was not forwarded on a new TCP connection: $(live_step new-connection)"
[[ $(mck_app_count disc-22 app=users app '.path == "/users/320001"') == 1 ]] || fail "mck_19: users did not get the forwarded live call before the switch"
[[ $(mck_app_count disc-22 app=users app '.path == "/users/320002"') == 0 ]] || fail "mck_19: users got the live call that mock answered"
[[ $(mck_app_count disc-22 app=users app '.path == "/users/320004"') == 1 ]] || fail "mck_19: users did not get the live call of the new connection"

users_before_disc=$(mck_users 'true') || fail "mck_19: cannot count the access lines of the users pods"
provider_before_disc=$(mck_provider 'true') || fail "mck_19: cannot count the access lines of the provider pod"
mock_before_disc=$(mck_sidecar '.mock != null') || fail "mck_19: cannot read the sidecar access lines of front"
disc_json=$(mck_batch 350000 0) || fail "mck_19: the calls of front after the switch failed"
mck_batch_ok "$disc_json" 200 || fail "mck_19: front did not get 200 for every call after the switch: $disc_json"
[[ $(mck_users 'true') == $((users_before_disc + 12)) ]] || fail "mck_19: users did not receive the 12 calls of front after the switch"
[[ $(mck_provider 'true') == $((provider_before_disc + 4)) ]] || fail "mck_19: the provider did not receive the 4 calls of front after the switch"
[[ $(mck_sidecar '.mock != null') == "$mock_before_disc" ]] || fail "mck_19: a call after the switch to discovery was mocked"

# No canary that front sends is in a log line of the cluster: front, users, the provider, the client and the controller.
for ns in mck-19 mck-19-provider disc-22 disc-22-client; do
  for p in $(kubectl -n "$ns" get pods -o jsonpath='{.items[*].metadata.name}'); do
    kubectl -n "$ns" logs "$p" --all-containers --tail=-1 > "$WORK/mck19-$ns-$p.log" || fail "mck_19: cannot read the logs of $p"
    if found -F "$mck_canary" "$WORK/mck19-$ns-$p.log"; then fail "mck_19: a canary of front appears in the logs of $p"; fi
  done
done
kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --all-containers --tail=-1 > "$WORK/mck19-controller.log" \
  || fail "mck_19: cannot read the controller logs"
if found -F "$mck_canary" "$WORK/mck19-controller.log"; then fail "mck_19: a canary of front appears in the controller logs"; fi

# LDT-16 and LDT-19 (E), spec §12.12 (F11): a load test of front on this setup, in mock, and the deployment page with its
# runs; ADM-61 (§12.29): a load test of front against an admission contract. It needs mck-19, disc-22 and
# mck-19-provider, so it runs before the teardown below removes them.
CLUSTER=$CLUSTER TAG=$TAG IMAGE=$IMAGE INIT_IMAGE=$INIT_IMAGE scripts/e2e-load.sh --suite \
  || fail "ldt_16: scripts/e2e-load.sh --suite failed"

kubectl delete namespace mck-19 mck-19-provider --wait=false >/dev/null

kubectl delete namespace disc-22 disc-22-client egr-19 --ignore-not-found --wait=false >/dev/null

# --- MON-02 (spec §12.13, §10.7, #378): the Valkey exporter, and a sidecar's /metrics from another pod ----------------
# The upgrade enables valkey.metrics: the Valkey pod restarts once. The scraper is a pod of the release namespace (the
# metrics namespace of the exporter's NetworkPolicy), restricted-compliant, that reads both endpoints by pod IP.
}

sec_monitoring_reinstall() {
log "mon_02: the Valkey exporter is enabled by an upgrade, its container is Ready as UID 65532"
install --set valkey.metrics.enabled=true || fail "mon_02: helm upgrade with valkey.metrics.enabled"
kubectl -n "$NS" rollout status statefulset/$RELEASE-valkey --timeout=3m
valkey_pod=$RELEASE-valkey-0
[[ $(kubectl -n "$NS" get pod "$valkey_pod" -o jsonpath='{.status.containerStatuses[?(@.name=="exporter")].ready}') == true ]] \
  || fail "mon_02: the exporter container is not Ready"
[[ $(kubectl -n "$NS" get pod "$valkey_pod" -o jsonpath='{.spec.containers[?(@.name=="exporter")].securityContext.runAsUser}') == 65532 ]] \
  || fail "mon_02: the exporter container does not run as UID 65532"
# Valkey loads its users from the ACL file only: the default user must still need a password (NOAUTH without one),
# and the controller, which authenticates with it, must roll out Ready after the restart (#378). No password is printed.
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m \
  || fail "mon_02: the controller Deployment does not roll out Ready after the Valkey restart"
noauth_out=$(kubectl -n "$NS" exec "$valkey_pod" -c valkey -- sh -c 'unset REDISCLI_AUTH; exec valkey-cli PING' 2>&1 || true)
grep -q NOAUTH <<<"$noauth_out" || fail "mon_02: an unauthenticated PING in Valkey is not refused with NOAUTH"
exporter_ip=$(kubectl -n "$NS" get pod "$valkey_pod" -o jsonpath='{.status.podIP}')
[[ -n $exporter_ip ]] || fail "mon_02: the Valkey pod has no IP"

# The scraper: the Python image, restricted, in the release namespace.
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: mon02-scraper, namespace: $NS}
spec:
  automountServiceAccountToken: false
  securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: RuntimeDefault}}
  containers:
    - name: scraper
      image: $PY
      command: [sleep, "900"]
      securityContext:
        allowPrivilegeEscalation: false
        readOnlyRootFilesystem: true
        capabilities: {drop: [ALL]}
YAML
kubectl -n "$NS" wait --for=condition=Ready pod/mon02-scraper --timeout=2m >/dev/null || fail "mon_02: the scraper pod is not Ready"

# mon02_get <url>: the body of a GET from the scraper pod. Empty on failure.
mon02_get() {
  kubectl -n "$NS" exec mon02-scraper -- python3 -c \
    'import sys, urllib.request; sys.stdout.write(urllib.request.urlopen(sys.argv[1], timeout=5).read().decode())' "$1" 2>/dev/null || true
}
# mon02_missing <body> <names...>: prints each name with no "# TYPE" line in the Prometheus text <body> (MON-13). A counter
# is matched with or without its _total suffix, since encoders differ on whether the TYPE line keeps it.
mon02_missing() {
  local body=$1 n
  shift
  for n in "$@"; do
    grep -qE "^# TYPE ${n%_total}(_total)? " <<<"$body" || printf '%s\n' "$n"
  done
}
exporter_body=""
for _ in $(seq 30); do
  exporter_body=$(mon02_get "http://$exporter_ip:9121/metrics")
  grep -qx 'redis_up 1' <<<"$exporter_body" && break
  sleep 2
done
grep -qx 'redis_up 1' <<<"$exporter_body" || fail "mon_02: the exporter's /metrics from the release namespace does not answer redis_up 1"

# A canary key and value as the default user. Neither may reach the exporter's /metrics, and the exporter password
# neither (values are never printed).
canary_key="mon02-key-$RANDOM$RANDOM"
canary_value="mon02-$(head -c 32 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 24)"
exporter_pw=$(kubectl -n "$NS" get secret $RELEASE-valkey-exporter -o jsonpath='{.data.password}' | base64 -d)
[[ -n $exporter_pw && -n $canary_value ]] || fail "mon_02: no exporter password or canary value"
[[ $(kubectl -n "$NS" exec "$valkey_pod" -c valkey -- valkey-cli SET "$canary_key" "$canary_value") == OK ]] \
  || fail "mon_02: the canary key was not written as the default user"
exporter_body=$(mon02_get "http://$exporter_ip:9121/metrics")
grep -qx 'redis_up 1' <<<"$exporter_body" || fail "mon_02: the exporter does not see Valkey after the canary write"
if grep -qF -- "$canary_value" <<<"$exporter_body"; then fail "mon_02: the exporter's /metrics holds the canary value"; fi
if grep -qF -- "$exporter_pw" <<<"$exporter_body"; then fail "mon_02: the exporter's /metrics holds the exporter password"; fi
# MON-13: the exporter's last scrape has a TYPE line for every series of the exporter list of §9.
missing=$(mon02_missing "$exporter_body" redis_up redis_uptime_in_seconds redis_instance_info redis_memory_used_bytes \
  redis_memory_max_bytes redis_mem_fragmentation_ratio redis_evicted_keys_total redis_expired_keys_total \
  redis_commands_processed_total redis_commands_total redis_commands_duration_seconds_total redis_connected_clients \
  redis_rejected_connections_total redis_db_keys redis_aof_last_write_status | tr '\n' ' ')
[[ -z $missing ]] || fail "mon_02: the exporter's /metrics lacks the TYPE line of: $missing"

# The exporter user, with its password on stdin (not in argv): INFO answers, the canary key is refused.
exporter_cli() {
  printf '%s\n' "$exporter_pw" | kubectl -n "$NS" exec -i "$valkey_pod" -c valkey -- \
    sh -c 'read -r p; REDISCLI_AUTH="$p" valkey-cli --no-auth-warning --user mimic-exporter "$@"' sh "$@" 2>&1 || true
}
info_out=$(exporter_cli INFO server)
grep -q '^# Server' <<<"$info_out" || fail "mon_02: mimic-exporter cannot run INFO"
get_out=$(exporter_cli GET "$canary_key")
grep -q NOPERM <<<"$get_out" || fail "mon_02: mimic-exporter can GET a key"
set_out=$(exporter_cli SET "$canary_key" x)
grep -q NOPERM <<<"$set_out" || fail "mon_02: mimic-exporter can SET a key"
kubectl -n "$NS" exec "$valkey_pod" -c valkey -- valkey-cli DEL "$canary_key" >/dev/null || true

# The controller still stores and reads after the Valkey restart: it stays ready and its status passes succeed.
mon02_ns=mon-02
ns_fresh $mon02_ns mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
admin_forward
[[ $(curl -s -o /dev/null -w '%{http_code}' localhost:18081/readyz) == 200 ]] || fail "mon_02: the controller is not ready after the Valkey restart"
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: mon02, namespace: $mon02_ns}
spec: {deployment: mon02-app, mode: discovery}
YAML
deploy_sleeper $mon02_ns mon02-app
kubectl -n $mon02_ns rollout status deploy/mon02-app --timeout=3m
# MON-13: the controller pods together have a TYPE line for each of their metrics of §9 and a mimic_limit series per
# name. Every pod is scraped, after the app's rollout: a labelled family has no TYPE line before its first series, and
# the one admission since the Valkey restart went to one replica only.
ctl_body=""
for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o name); do
  kubectl -n "$NS" port-forward "$p" 18091:8081 >/dev/null 2>&1 &
  pf=$!
  for _ in $(seq 50); do curl -fs --max-time 2 -o /dev/null localhost:18091/readyz && break; sleep 0.2; done
  body=$(curl -fs --max-time 10 localhost:18091/metrics || true)
  # A pod that does not answer is logged, not failed: the other replicas still count (#406 item 7).
  if [[ -z ${body//[[:space:]]/} ]]; then echo "WARN mon_02: controller pod $p does not answer its scrape"; fi
  ctl_body+=$body$'\n'
  kill "$pf" 2>/dev/null || true; wait "$pf" 2>/dev/null || true
done
[[ -n ${ctl_body//[[:space:]]/} ]] || fail "mon_02: the controller's /metrics does not answer"
missing=$(mon02_missing "$ctl_body" process_cpu_seconds_total process_resident_memory_bytes process_open_fds \
  process_max_fds process_start_time_seconds mimic_webhook_admissions_total \
  mimic_webhook_certificate_expiry_timestamp_seconds mimic_webhook_admission_duration_seconds \
  mimic_store_deployments mimic_limit | tr '\n' ' ')
[[ -z $missing ]] || fail "mon_02: the controller's /metrics lacks the TYPE line of: $missing"
missing=""
for n in webhook_max_connections sidecar_api_rate sidecar_api_max_report_bytes sidecar_api_body_budget_bytes \
  sidecar_api_max_egress_bytes sidecar_api_egress_budget_bytes store_max_deployments store_max_endpoints \
  store_max_push_endpoints store_max_literals store_max_authorities store_sample_budget_bytes load_max_runs \
  load_max_namespace_runs load_max_pending load_max_concurrency load_max_rate load_max_endpoints \
  load_pod_concurrency load_max_plan_bytes load_store_budget_bytes; do
  grep -qF "mimic_limit{name=\"$n\"}" <<<"$ctl_body" || missing+="$n "
done
[[ -z $missing ]] || fail "mon_02: the controller's /metrics has no mimic_limit series for: $missing"
# The namespace and its MimicWorkload are new, so any status was written after the Valkey restart: status.mode.pods
# comes from the pod's pull fields in Valkey. Either replica may apply it (the other then sees no change, CTL-18),
# so the check reads the object, not one replica's counter.
grown=0
for _ in $(seq 45); do
  [[ $(kubectl -n $mon02_ns get mimicworkload mon02 -o jsonpath='{.status.mode.pods}' 2>/dev/null) == 1 ]] && { grown=1; break; }
  sleep 2
done
(( grown == 1 )) || fail "mon_02: no status pass of the controller succeeded after the Valkey restart"

# The sidecar's /metrics answers from the scraper pod in the release namespace (no policy on 15100 by design).
sidecar_pod=$(kubectl -n $mon02_ns get pods -l app=mon02-app -o jsonpath='{.items[0].metadata.name}')
sidecar_ip=$(kubectl -n $mon02_ns get pod "$sidecar_pod" -o jsonpath='{.status.podIP}')
[[ -n $sidecar_ip ]] || fail "mon_02: the injected pod has no IP"
# The port by its name (MON-03): the sidecar (a native sidecar, so an init container) declares mimic-admin on 15100,
# the port a PodMonitor scrapes.
sidecar_port=$(kubectl -n $mon02_ns get pod "$sidecar_pod" -o jsonpath='{.spec.initContainers[?(@.name=="mimic-sidecar")].ports[?(@.name=="mimic-admin")].containerPort}')
[[ $sidecar_port == 15100 ]] || fail "mon_02: the sidecar container does not declare the port mimic-admin on 15100"
sidecar_body=$(mon02_get "http://$sidecar_ip:$sidecar_port/metrics")
grep -qF 'mimic_build_info{component="sidecar"' <<<"$sidecar_body" \
  || fail "mon_02: the sidecar's /metrics on 15100 does not answer from the release namespace"
# MON-13: the same scrape has a TYPE line for each sidecar metric of §9, process_open_fds included (TLS-16).
missing=$(mon02_missing "$sidecar_body" process_cpu_seconds_total process_resident_memory_bytes process_open_fds \
  process_max_fds process_start_time_seconds mimic_proxy_active_connections mimic_proxy_overhead_seconds \
  mimic_discovery_last_new_endpoint_timestamp_seconds mimic_mock_mode_switches_total mimic_mock_latency_factor \
  mimic_limit | tr '\n' ' ')
[[ -z $missing ]] || fail "mon_02: the sidecar's /metrics lacks the TYPE line of: $missing"

kubectl delete namespace $mon02_ns --wait=false >/dev/null
kubectl -n "$NS" delete pod mon02-scraper --wait=false >/dev/null

# --- MON-21 (spec §12.13, §10.7, #379): the bundled Prometheus and Grafana, enabled by an upgrade -------------------
# The upgrade enables monitoring.prometheus, monitoring.grafana and valkey.metrics (the exporter target). The checks run
# in pods of the release namespace through kubectl exec, so no host port is used. The Prometheus API is called from the
# pod the Prometheus NetworkPolicy admits (mon21-prom), and an unlabelled pod is refused (mon21-client). Grafana is
# queried with the admin password, which is read from its Secret into a variable and sent on stdin: it is never
# printed and never in argv.
# A successful login proves the admin password file is mounted; the provisioned datasource and the dashboard both prove
# the provisioning and the /tmp/dashboards mounts on the read-only root. Ready pods prove that the images start with no
# command override (the Deployment sets none).
log "mon_21: the bundled Prometheus and Grafana are enabled by an upgrade"
install --set valkey.metrics.enabled=true --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=true \
  || fail "mon_21: helm upgrade with the bundled monitoring"
kubectl -n "$NS" rollout status deploy/$RELEASE-prometheus --timeout=3m || fail "mon_21: Prometheus is not Ready"
kubectl -n "$NS" rollout status deploy/$RELEASE-grafana --timeout=3m || fail "mon_21: Grafana is not Ready"
[[ $(kubectl -n "$NS" get deploy $RELEASE-grafana -o jsonpath='{.spec.template.spec.containers[?(@.name=="grafana")].command}') == "" ]] \
  || fail "mon_21: the grafana container overrides the image command"
[[ $(kubectl -n "$NS" get pod -l app.kubernetes.io/name=mimic-grafana -o jsonpath='{.items[0].status.containerStatuses[?(@.name=="grafana")].restartCount}') == 0 ]] \
  || fail "mon_21: the grafana container restarted"

grafana_pw=$(kubectl -n "$NS" get secret $RELEASE-grafana-admin -o jsonpath='{.data.admin-password}' | base64 -d)
[[ ${#grafana_pw} == 32 ]] || fail "mon_21: the admin password Secret does not hold 32 characters"

# The clients: the Python image, restricted, in the release namespace (MON-21). mon21-client has no labels, so the
# Prometheus NetworkPolicy refuses it; it queries Grafana (admitted from the release namespace) and proves the refusal.
# mon21-prom carries exactly the labels of the Prometheus policy's ingress selector, read from the live NetworkPolicy
# (never hard-coded): the policy admits it, and every Prometheus API call of this section goes through it.
# client_pod <name> <labels JSON>: create one client pod.
client_pod() {
  jq -n --arg name "$1" --arg ns "$NS" --arg image "$PY" --argjson labels "$2" '{
    apiVersion: "v1", kind: "Pod",
    metadata: {name: $name, namespace: $ns, labels: $labels},
    spec: {
      automountServiceAccountToken: false,
      securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: "RuntimeDefault"}},
      containers: [{
        name: "client", image: $image, command: ["sleep", "900"],
        securityContext: {allowPrivilegeEscalation: false, readOnlyRootFilesystem: true, capabilities: {drop: ["ALL"]}}
      }]
    }
  }' | kubectl apply -f - >/dev/null
}
prom_labels=$(kubectl -n "$NS" get networkpolicy $RELEASE-prometheus -o jsonpath='{.spec.ingress[0].from[0].podSelector.matchLabels}')
[[ -n $prom_labels && $prom_labels != null ]] || fail "mon_21: the Prometheus NetworkPolicy admits no labelled pod"
client_pod mon21-client '{}'
client_pod mon21-prom "$prom_labels"
kubectl -n "$NS" wait --for=condition=Ready pod/mon21-client --timeout=2m >/dev/null || fail "mon_21: the client pod is not Ready"
kubectl -n "$NS" wait --for=condition=Ready pod/mon21-prom --timeout=2m >/dev/null || fail "mon_21: the Prometheus client pod is not Ready"

# mon21_py: GET argv[1] and print its status on the first line, then the body. With a second argument the admin
# password is read from stdin and sent as Basic auth. Connection failures print status 0.
mon21_py=$(cat <<'PY'
import base64, sys, urllib.error, urllib.request
req = urllib.request.Request(sys.argv[1])
if len(sys.argv) > 2:
    pw = sys.stdin.read()
    req.add_header("Authorization", "Basic " + base64.b64encode(("admin:" + pw).encode()).decode())
try:
    r = urllib.request.urlopen(req, timeout=10)
    code, body = r.status, r.read()
except urllib.error.HTTPError as e:
    code, body = e.code, e.read()
except OSError:
    code, body = 0, b""
sys.stdout.write("%d\n%s" % (code, body.decode("utf-8", "replace")))
PY
)
# mon21_fetch <pod> <url> [auth]: the response of a GET from the client pod <pod> (status line, then body). Empty when
# the exec fails.
mon21_fetch() {
  local pod=$1 url=$2
  if [[ ${3:-} == auth ]]; then
    printf '%s' "$grafana_pw" | kubectl -n "$NS" exec -i "$pod" -- python3 -I -c "$mon21_py" "$url" auth 2>/dev/null || true
  else
    kubectl -n "$NS" exec "$pod" -- python3 -I -c "$mon21_py" "$url" 2>/dev/null || true
  fi
}
# mon21_get <url> [auth]: the same from mon21-client (the Grafana checks).
mon21_get() { mon21_fetch mon21-client "$@"; }
mon21_status() { head -n 1 <<<"$1"; }
mon21_body() { tail -n +2 <<<"$1"; }

# Grafana: health, no anonymous access, and the admin login (the password file is mounted).
health=$(mon21_get http://$RELEASE-grafana:3000/api/health)
[[ $(mon21_status "$health") == 200 ]] && grep -q '"database": "ok"' <<<"$(mon21_body "$health")" \
  || fail "mon_21: Grafana /api/health is not ok"
[[ $(mon21_status "$(mon21_get http://$RELEASE-grafana:3000/api/search)") == 401 ]] \
  || fail "mon_21: Grafana answers without credentials other than 401"
# The default login is refused: the admin password comes from the Secret, never Grafana's built-in "admin".
[[ $(mon21_status "$(grafana_pw=admin mon21_get http://$RELEASE-grafana:3000/api/org auth)") == 401 ]] \
  || fail "mon_21: Grafana accepts the default admin:admin login"
ds_health=""
for _ in $(seq 60); do
  ds_health=$(mon21_get http://$RELEASE-grafana:3000/api/datasources/uid/mimic-prometheus/health auth)
  [[ $(mon21_status "$ds_health") == 200 ]] && jq -e '.status == "OK"' <<<"$(mon21_body "$ds_health")" >/dev/null && break
  sleep 2
done
[[ $(mon21_status "$ds_health") == 200 ]] && jq -e '.status == "OK"' <<<"$(mon21_body "$ds_health")" >/dev/null \
  || fail "mon_21: the provisioned Prometheus datasource is not healthy through Grafana"

# The Prometheus targets, through the Grafana proxy of the datasource: the controller, a sidecar of an injected pod in
# its own namespace (with its namespace, pod and deployment labels), and the Valkey exporter, all up.
mon21_ns=mon-21
ns_fresh $mon21_ns mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: mon21, namespace: $mon21_ns}
spec: {deployment: mon21-app, mode: discovery}
YAML
deploy_sleeper $mon21_ns mon21-app
kubectl -n $mon21_ns rollout status deploy/mon21-app --timeout=3m
# The target of the requests that MON-24 sends through mon21-app: a plain HTTP server in the same namespace.
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: mon21-echo, namespace: $mon21_ns}
spec:
  replicas: 1
  selector: {matchLabels: {app: mon21-echo}}
  template:
    metadata: {labels: {app: mon21-echo}}
    spec:
      containers:
        - name: echo
          image: $PY
          command: [sh, -c, "mkdir -p /www && touch /www/ok && exec python3 -m http.server 8080 -d /www"]
          ports: [{containerPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: mon21-echo, namespace: $mon21_ns}
spec:
  selector: {app: mon21-echo}
  ports: [{port: 8080}]
YAML
kubectl -n $mon21_ns rollout status deploy/mon21-echo --timeout=3m

# targets_up <targets JSON>: the three jobs have an up target, and the sidecar target carries the labels of its pod.
targets_up() {
  jq -e --arg ns "$mon21_ns" '
    [.data.activeTargets[] | select(.health == "up")] as $up
    | ($up | map(.labels.job)) as $jobs
    | ($jobs | index("mimic-controller")) and ($jobs | index("mimic-valkey")) and ($jobs | index("mimic-sidecar"))
      and any($up[]; .labels.job == "mimic-sidecar" and .labels.namespace == $ns and .labels.deployment == "mon21-app")
  ' >/dev/null 2>&1 <<<"$1"
}
ready=$(mon21_fetch mon21-prom http://$RELEASE-prometheus:9090/-/ready)
[[ $(mon21_status "$ready") == 200 ]] || fail "mon_21: Prometheus /-/ready does not answer 200 from the admitted pod"
# The negative check (MON-21): the unlabelled pod gets no HTTP answer from 9090, only a timeout or a connection failure
# (status 0). It runs after the admitted pod got 200, so the name resolves and the refusal is the policy's.
refused=$(mon21_fetch mon21-client http://$RELEASE-prometheus:9090/-/ready)
[[ $(mon21_status "$refused") == 0 ]] || fail "mon_21: the unlabelled pod got an HTTP answer from the Prometheus API on 9090"
# Within 120 s (MON-21): the deadline is on the clock, since each request takes time of its own.
targets=""
deadline=$((SECONDS + 120))
while (( SECONDS < deadline )); do
  targets=$(mon21_get http://$RELEASE-grafana:3000/api/datasources/proxy/uid/mimic-prometheus/api/v1/targets auth)
  if [[ $(mon21_status "$targets") == 200 ]] && targets_up "$(mon21_body "$targets")"; then break; fi
  sleep 2
done
[[ $(mon21_status "$targets") == 200 ]] && targets_up "$(mon21_body "$targets")" \
  || fail "mon_21: the controller, sidecar and Valkey exporter targets are not all up in Prometheus"

# The dashboards: a ConfigMap labelled grafana_dashboard "1" is listed by Grafana within 60 s, one labelled "0" is not.
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: ConfigMap
metadata: {name: mon21-dashboard, namespace: $NS, labels: {grafana_dashboard: "1"}}
data:
  mon21.json: '{"uid": "mimic-e2e", "title": "mimic e2e", "schemaVersion": 39, "panels": []}'
---
apiVersion: v1
kind: ConfigMap
metadata: {name: mon21-dashboard-off, namespace: $NS, labels: {grafana_dashboard: "0"}}
data:
  mon21-off.json: '{"uid": "mimic-e2e-off", "title": "mimic off", "schemaVersion": 39, "panels": []}'
YAML
found_dash=0
deadline=$((SECONDS + 60))
while (( SECONDS < deadline )); do
  search=$(mon21_get "http://$RELEASE-grafana:3000/api/search?query=mimic" auth)
  if [[ $(mon21_status "$search") == 200 ]] && jq -e 'any(.[]; .uid == "mimic-e2e")' >/dev/null <<<"$(mon21_body "$search")"; then
    found_dash=1
    break
  fi
  sleep 2
done
(( found_dash == 1 )) || fail "mon_21: the dashboard of the labelled ConfigMap is not listed by Grafana"
jq -e 'any(.[]; .uid == "mimic-e2e-off") | not' >/dev/null <<<"$(mon21_body "$search")" \
  || fail "mon_21: the dashboard of the ConfigMap labelled 0 is listed by Grafana"

# MON-24 (#380): the chart's dashboards. Grafana lists exactly the five tagged mimic, with their titles, within 60 s.
dash_dir=deploy/helm/mimic/dashboards
want_dashboards=$(for f in "$dash_dir"/*.json; do jq -c '{uid, title}' "$f"; done | jq -s -c 'sort_by(.uid)')
found_dash=0
deadline=$((SECONDS + 60))
while (( SECONDS < deadline )); do
  search=$(mon21_get "http://$RELEASE-grafana:3000/api/search?tag=mimic" auth)
  if [[ $(mon21_status "$search") == 200 ]] \
    && [[ $(jq -c '[.[] | {uid, title}] | sort_by(.uid)' <<<"$(mon21_body "$search")" 2>/dev/null) == "$want_dashboards" ]]; then
    found_dash=1
    break
  fi
  sleep 2
done
(( found_dash == 1 )) || fail "mon_21: Grafana /api/search?tag=mimic does not list exactly the dashboards of the chart with their titles"

# The controller job of the variable query is the release's.
controller_match=$(jq -rn '"mimic_build_info{component=\"controller\"}" | @uri')
found_job=0
deadline=$((SECONDS + 120))
while (( SECONDS < deadline )); do
  jobs=$(mon21_fetch mon21-prom "http://$RELEASE-prometheus:9090/api/v1/label/job/values?match%5B%5D=$controller_match")
  if [[ $(mon21_status "$jobs") == 200 ]] && jq -e --arg j "$RELEASE-controller" '.data | index($j)' >/dev/null 2>&1 <<<"$(mon21_body "$jobs")"; then
    found_job=1
    break
  fi
  sleep 2
done
(( found_job == 1 )) || fail "mon_21: the label values of job for mimic_build_info{component=\"controller\"} lack $RELEASE-controller"

# Every expression of every dashboard parses on the real Prometheus (status success; an empty result is allowed), with
# the selectors set to the release, the injected deployment of mon_02 and an empty load test.
dash_exprs=$(for f in "$dash_dir"/*.json; do
  jq -c --arg d "$(basename "$f" .json)" --arg c "$RELEASE-controller" --arg ns "$mon21_ns" --arg rel "$NS" --arg dep mon21-app '
    [.. | objects | select((.expr? | type) == "string") | .expr]
    | map(gsub("\\$__rate_interval"; "2m") | gsub("\\$__range"; "1h") | gsub("\\$cluster"; ".*") | gsub("\\$controller"; $c)
        | gsub("\\$namespace"; (if $d == "mimic-valkey" then $rel else $ns end)) | gsub("\\$deployment"; $dep)
        | gsub("\\$load_test"; ""))
    | map({d: $d, e: .})[]' "$f"
done | jq -s -c .)
mon21_expr_py=$(cat <<'PY'
import json, sys, urllib.error, urllib.parse, urllib.request
bad = 0
items = json.load(sys.stdin)
for it in items:
    url = sys.argv[1] + "/api/v1/query?" + urllib.parse.urlencode({"query": it["e"]})
    try:
        body = json.load(urllib.request.urlopen(url, timeout=30))
        ok, err = body.get("status") == "success", body.get("error", "")
    except urllib.error.HTTPError as e:
        ok, err = False, e.read().decode("utf-8", "replace")[:300]
    except OSError as e:
        ok, err = False, str(e)
    if not ok:
        bad += 1
        print("FAIL", it["d"], it["e"], err)
print("checked", len(items), "bad", bad)
PY
)
expr_out=$(printf '%s' "$dash_exprs" | kubectl -n "$NS" exec -i mon21-prom -- python3 -I -c "$mon21_expr_py" "http://$RELEASE-prometheus:9090" 2>&1 || true)
[[ $(tail -n 1 <<<"$expr_out") =~ ^checked\ [1-9][0-9]*\ bad\ 0$ ]] \
  || fail "mon_21: a dashboard expression is not accepted by Prometheus: $(grep '^FAIL' <<<"$expr_out" | head -n 3)"

# One panel query of mimic-sidecar through Grafana, with the datasource uid of this test, after requests through the
# injected deployment: at least one frame holds a value above 0 within 120 s. The password goes on stdin with the body.
mon21_ds_py=$(cat <<'PY'
import base64, sys, urllib.error, urllib.request
pw, _, body = sys.stdin.read().partition("\n")
auth = "Basic " + base64.b64encode(("admin:" + pw).encode()).decode()
req = urllib.request.Request(sys.argv[1], data=body.encode(), method="POST",
                             headers={"Content-Type": "application/json", "Authorization": auth})
try:
    r = urllib.request.urlopen(req, timeout=30)
    code, out = r.status, r.read()
except urllib.error.HTTPError as e:
    code, out = e.code, e.read()
except OSError:
    code, out = 0, b""
sys.stdout.write("%d\n%s" % (code, out.decode("utf-8", "replace")))
PY
)
panel_expr=$(jq -r --arg ns "$mon21_ns" --arg dep mon21-app '
  .panels[] | select(.title == "Requests by direction and authority") | .targets[0].expr
  | gsub("\\$__rate_interval"; "2m") | gsub("\\$cluster"; ".*") | gsub("\\$namespace"; $ns) | gsub("\\$deployment"; $dep)' "$dash_dir/mimic-sidecar.json")
[[ -n $panel_expr ]] || fail "mon_21: the mimic-sidecar panel Requests by direction and authority has no query"
ds_body=$(jq -n -c --arg e "$panel_expr" '{queries: [{refId: "A", datasource: {type: "prometheus", uid: "mimic-prometheus"},
  expr: $e, range: true, instant: false, intervalMs: 15000, maxDataPoints: 100}], from: "now-10m", to: "now"}')
traffic='import urllib.request
for _ in range(5):
    urllib.request.urlopen("http://mon21-echo:8080/ok", timeout=10).read()'
has_value=0
deadline=$((SECONDS + 120))
while (( SECONDS < deadline )); do
  kubectl -n "$mon21_ns" exec deploy/mon21-app -- python3 -c "$traffic" >/dev/null 2>&1 || true
  ds=$(printf '%s\n%s' "$grafana_pw" "$ds_body" | kubectl -n "$NS" exec -i mon21-client -- python3 -I -c "$mon21_ds_py" \
    "http://$RELEASE-grafana:3000/api/ds/query" 2>/dev/null || true)
  if [[ $(mon21_status "$ds") == 200 ]] \
    && jq -e '[.results.A.frames[]?.data.values[1]?[]? | select(. != null and . > 0)] | length > 0' >/dev/null 2>&1 <<<"$(mon21_body "$ds")"; then
    has_value=1
    break
  fi
  sleep 5
done
(( has_value == 1 )) || fail "mon_21: the mimic-sidecar panel query through Grafana returns no value above 0"

# The lifecycle and admin APIs are off (MON-16): Prometheus refuses a reload and a TSDB snapshot with a 4xx or 5xx.
mon21_post='import sys, urllib.error, urllib.request
req = urllib.request.Request(sys.argv[1], data=b"", method="POST")
try:
    code = urllib.request.urlopen(req, timeout=10).status
except urllib.error.HTTPError as e:
    code = e.code
except OSError:
    code = 0
print(code)'
for path in /-/reload /api/v1/admin/tsdb/snapshot; do
  code=$(kubectl -n "$NS" exec mon21-prom -- python3 -I -c "$mon21_post" "http://$RELEASE-prometheus:9090$path" 2>/dev/null || echo 0)
  (( code >= 400 && code < 600 )) || fail "mon_21: POST $path answered $code, not a refusal"
done

# A second upgrade with the same values keeps the admin Secret: the hash of its password value is unchanged (the value
# is never printed).
secret_hash() { kubectl -n "$NS" get secret $RELEASE-grafana-admin -o jsonpath='{.data.admin-password}' | sha256sum; }
before=$(secret_hash)
install --set valkey.metrics.enabled=true --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=true \
  || fail "mon_21: the second helm upgrade with the same values failed"
[[ $(secret_hash) == "$before" ]] || fail "mon_21: the second helm upgrade changed the Grafana admin Secret"

# The admin password is in no log of the release namespace (never printed: the check is grep -qF on a variable).
logs=$(kubectl -n "$NS" logs --all-containers --selector "app.kubernetes.io/instance=$RELEASE" --tail=-1 2>/dev/null || true)
if grep -qF -- "$grafana_pw" <<<"$logs"; then fail "mon_21: the admin password appears in a log of the release namespace"; fi

# The Prometheus and Grafana ServiceAccounts cannot read Secrets, in the release namespace or the injected one.
local sa
for sa in $RELEASE-prometheus $RELEASE-grafana; do
  for ns in $NS $mon21_ns; do
    [[ $(kubectl auth can-i get secrets -n "$ns" --as=system:serviceaccount:$NS:$sa || true) == no ]] \
      || fail "mon_21: $sa may get secrets in $ns"
  done
done
echo "mon_21: Prometheus targets up, Grafana healthy and provisioned, the dashboard listed, no password in a log"

# Disable bundled monitoring for the remaining sections.
kubectl delete namespace $mon21_ns --wait=false >/dev/null
kubectl -n "$NS" delete pod mon21-client mon21-prom --wait=false >/dev/null
kubectl -n "$NS" delete configmap mon21-dashboard mon21-dashboard-off --ignore-not-found >/dev/null
install --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false \
  || fail "mon_21: helm upgrade with monitoring disabled"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
if kubectl -n "$NS" get deploy $RELEASE-grafana >/dev/null 2>&1; then fail "mon_21: Grafana is still rendered with monitoring disabled"; fi
if kubectl -n "$NS" get deploy $RELEASE-prometheus >/dev/null 2>&1; then fail "mon_21: Prometheus is still rendered with monitoring disabled"; fi

# --- Mode none (M0, spec §3, §12.20 NON-08) -----------------------------------------------------------------------
# users (2 pods) in non-08, injected by label with no MimicWorkload: mode none, proxied, nothing recorded. A
# MimicWorkload with spec.mode discovery makes the pods record within a pull interval (60 s by default) plus a status
# pass, with no restart; spec.mode none stops it again.
log "non_08: a deployment injected by label with no MimicWorkload is in none and records nothing; spec.mode discovery records it without a restart"
ns_fresh non-08 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
# Its own client, in a namespace mimic does not inject (disc-22-client is gone by now).
ns_fresh non-08-client
kubectl -n non-08-client apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: client, labels: {app: client}}
spec:
  terminationGracePeriodSeconds: 5
  containers:
    - name: client
      image: $(yq -r 'select(.kind == "Pod") | .spec.containers[0].image' scripts/e2e/apps/front.yaml)
      command: [sleep, "3600"]
YAML
kubectl -n non-08 create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
kubectl -n non-08 apply -f scripts/e2e/apps/users.yaml >/dev/null
kubectl -n non-08-client wait --for=condition=Ready pod/client --timeout=180s >/dev/null \
  || fail "non_08: client pod not Ready"
kubectl -n non-08 rollout status deploy/users --timeout=3m >/dev/null \
  || { kubectl -n non-08 describe pods -l app=users >&2 || true; fail "non_08: deployment users did not roll out"; }
has_mimic non-08 app=users || fail "non_08: users was not injected"
non08_pods=$(kubectl -n non-08 get pods -l app=users -o jsonpath='{.items[*].metadata.name}')
for p in $non08_pods; do
  [[ $(jp non-08 "$p" '{.spec.initContainers[?(@.name=="mimic-sidecar")].env[?(@.name=="MIMIC_MODE")].value}') == none ]] \
    || fail "non_08: pod $p of a deployment without a MimicWorkload does not carry MIMIC_MODE=none"
done
# non08_exchanges <pod>: the exchanges the sidecar of the pod counted, all results (sidecar_scrape); empty on a failed
# scrape.
non08_exchanges() {
  local text
  text=$(sidecar_scrape non-08 "$1") || return 1
  awk 'index($0, "mimic_discovery_exchanges_total{") == 1 { total += $NF } END { printf "%d\n", total }' <<<"$text"
}
# non08_mode <pod> <mode>: the pod's sidecar has mimic_mode{mode} at 1.
non08_mode() {
  local text
  text=$(sidecar_scrape non-08 "$1") || return 1
  [[ $text == *"mimic_mode{mode=\"$2\"} 1"* ]]
}
# non08_calls <n> <canary>: n GETs of users from the non-08-client pod (outside the injected namespaces).
non08_calls() {
  kubectl -n non-08-client exec -i client -- python3 - "$1" "$2" <<'PY'
import sys, urllib.request
n, canary = int(sys.argv[1]), sys.argv[2]
ok = 0
for i in range(1, n + 1):
    req = urllib.request.Request(f"http://users.non-08.svc:8080/users/{i}", headers={"X-Tenant-Key": canary})
    with urllib.request.urlopen(req, timeout=10) as r:
        r.read()
        ok += r.status == 200
print(ok)
PY
}
non08_canary="non08-tenant-$(openssl rand -hex 12)"
# The Service of users is new: `rollout status` can end before kube-proxy has its endpoint (the mode is none: nothing
# is recorded).
non08_reached() { non08_calls 1 "$non08_canary" >/dev/null 2>&1; }
e2e_until non_08 60 "users did not answer the client" non08_reached
non08_ok=$(non08_calls 20 "$non08_canary") || fail "non_08: the calls to users failed"
[[ $non08_ok == 20 ]] || fail "non_08: users answered $non08_ok of 20 calls with 200 through the sidecar in none"
sleep 3
for p in $non08_pods; do
  non08_mode "$p" none || fail "non_08: the sidecar of $p does not show mimic_mode{mode=\"none\"} 1"
  [[ $(non08_exchanges "$p") == 0 ]] || fail "non_08: the sidecar of $p recorded exchanges in none"
done
# non08_keys: the Valkey keys of users in non-08 (the keys of its pods, report and egress, and its pulls).
non08_keys() {
  local keys
  keys=$(kubectl -n "$NS" exec statefulset/$RELEASE-valkey -- valkey-cli --raw --scan --pattern 'mimic:v1:{non-08/users}*') || return 1
  sort <<<"$keys"
}
non08_restarts() { kubectl -n non-08 get pods -l app=users -o jsonpath='{range .items[*]}{.metadata.name}{"="}{range .status.initContainerStatuses[*]}{.restartCount}{","}{end}{"\n"}{end}'; }
# In none the controller holds no discovery data: no report (404 on the read API) and no key but the pulls of the pods.
ui_forward
[[ $(curl -s -o /dev/null -w '%{http_code}' --max-time 10 localhost:18082/v1/workloads/non-08/users/report) == 404 ]] \
  || fail "non_08: the controller holds a report for a deployment in none"
non08_all=$(non08_keys) || fail "non_08: the Valkey key scan failed"
# Not vacuous: the pods' pulls are there (the scan reached the right keyspace).
grep -q ':pulls$' <<<"$non08_all" || fail "non_08: no pulls key for a deployment in none (scan: '$non08_all')"
non08_other=$(grep -v ':pulls$' <<<"$non08_all" || true)
[[ -z $non08_other ]] || fail "non_08: Valkey holds keys for a deployment in none besides its pulls: $non08_other"
non08_before=$(non08_restarts)
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: users, namespace: non-08}
spec: {deployment: users, mode: discovery}
YAML
mode_wait_non08() {
  local end=$((SECONDS + $3)) s
  while (( SECONDS < end )); do
    s=$(kubectl -n non-08 get mimicworkload users -o jsonpath='{.status.mode}') || return 1
    if jq -e --arg m "$1" --argjson p "$2" '.mode == $m and .pods == $p and .otherPods == 0' <<< "$s" >/dev/null 2>&1; then return 0; fi
    sleep 5
  done
  return 1
}
mode_wait_non08 discovery 2 150 \
  || fail "non_08: status.mode did not converge to discovery with 2 pods within 2 pull intervals: $(kubectl -n non-08 get mimicworkload users -o jsonpath='{.status.mode}')"
# In discovery the header is recorded as sent (x-tenant-key has no redaction rule here, and a redact list
# would only reach new pods): these calls carry a plain value, the canary is only sent while in none.
non08_ok=$(non08_calls 20 non08-tenant-plain) || fail "non_08: the calls to users in discovery failed"
[[ $non08_ok == 20 ]] || fail "non_08: users answered $non08_ok of 20 calls with 200 in discovery"
non08_total=0
for _ in $(seq 20); do
  non08_total=0
  for p in $non08_pods; do non08_total=$((non08_total + $(non08_exchanges "$p"))); done
  (( non08_total >= 20 )) && break
  sleep 2
done
(( non08_total >= 20 )) || fail "non_08: the sidecars recorded $non08_total exchanges of the 20 calls after the switch to discovery"
[[ $(non08_restarts) == "$non08_before" ]] || fail "non_08: a pod restarted with the switch: $non08_before then $(non08_restarts)"
# The pods push every MIMIC_DISCOVERY_PUSH_INTERVAL: the controller then holds the report with the calls.
ui_forward
non08_report=$WORK/non08-report.json
for _ in $(seq 40); do
  curl -fs --max-time 10 localhost:18082/v1/workloads/non-08/users/report > "$non08_report" 2>/dev/null && break
  sleep 5
done
jq -e . "$non08_report" >/dev/null 2>&1 || fail "non_08: the controller holds no report of users after the switch to discovery"
found -e '/users' "$non08_report" || fail "non_08: the report of users does not hold the calls to /users"
! found -F "$non08_canary" "$non08_report" || fail "non_08: the canary is in the report"
kubectl -n non-08 patch mimicworkload users --type merge -p '{"spec":{"mode":"none"}}' >/dev/null
mode_wait_non08 none 2 150 \
  || fail "non_08: status.mode did not converge to none with 2 pods: $(kubectl -n non-08 get mimicworkload users -o jsonpath='{.status.mode}')"
non08_after_switch=0
for p in $non08_pods; do non08_after_switch=$((non08_after_switch + $(non08_exchanges "$p"))); done
non08_ok=$(non08_calls 20 "$non08_canary") || fail "non_08: the calls to users after the switch back to none failed"
sleep 3
non08_end=0
for p in $non08_pods; do non08_end=$((non08_end + $(non08_exchanges "$p"))); done
[[ $non08_end == "$non08_after_switch" ]] || fail "non_08: the sidecars recorded $((non08_end - non08_after_switch)) exchanges after the switch back to none"
[[ $(non08_restarts) == "$non08_before" ]] || fail "non_08: a pod restarted with the switch back to none"
# No canary of the calls in any log of the namespace.
kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --all-containers --tail=-1 > "$WORK/non08-controller.log"
! found -F "$non08_canary" "$WORK/non08-controller.log" || fail "non_08: the canary is in the controller logs"
for p in $non08_pods; do
  for c in app mimic-sidecar; do
    # The log is captured first and a failing `kubectl logs` fails the check: piped into `grep -c ... || true`
    # it would read as "no canary" (a vacuous pass). grep -c reads the whole text, never stops early.
    non08_log=$(kubectl -n non-08 logs "$p" -c "$c") || fail "non_08: cannot read the $c log of $p"
    [[ $(grep -cF "$non08_canary" <<<"$non08_log" || true) == 0 ]] \
      || fail "non_08: the canary is in the $c log of $p"
  done
done
kubectl delete namespace non-08 non-08-client --wait=false >/dev/null

log "mtl_49: the mesh authority stays the same after upgrades with mesh.enabled=false, then true, and with a chart without its Secret"
# mtl_49_roots: the root in the lines `mesh authority loaded` of the controller pods, one line for each different root.
mtl_49_roots() {
  local p
  for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o name); do
    kubectl -n "$NS" logs "$p" | jq -Rr 'fromjson? | select(.message == "mesh authority loaded") | .root'
  done | sort -u
}
# mtl_49_data: a digest of the Secret. The key is never printed.
mtl_49_data() { kubectl -n "$NS" get secret $RELEASE-mesh-ca -o json | jq -cS .data | sha256sum; }
mtl_49_loaded() { [[ $(mtl_49_roots) =~ ^[0-9a-f]{16}$ ]]; }
mtl_49_kept() { # mtl_49_kept <change>: the controller pods, which are new, load the first authority
  wait_for 60 controller_settled "$NS" || fail "mtl_49: a stopping controller pod did not go away after $1"
  wait_for 60 mtl_49_loaded || fail "mtl_49: no single root in the logs of the controller after $1: $(mtl_49_roots | tr '\n' ' ')"
  [[ $(mtl_49_roots) == "$mtl_49_root" ]] || fail "mtl_49: $1 changed the root of the mesh"
  [[ $(mtl_49_data) == "$mtl_49_secret" ]] || fail "mtl_49: $1 changed the Secret of the mesh authority"
}
wait_for 60 mtl_49_loaded || fail "mtl_49: the controller loaded no mesh authority: $(mtl_49_roots | tr '\n' ' ')"
mtl_49_root=$(mtl_49_roots)
mtl_49_secret=$(mtl_49_data)
[[ $(kubectl -n "$NS" get secret $RELEASE-mesh-ca -o json | jq -c '.data | keys') == '["ca.crt","ca.key","roots.pem"]' ]] \
  || fail "mtl_49: the Secret of the mesh authority does not have its three keys"
[[ $(kubectl -n "$NS" get secret $RELEASE-tls-ca -o json | jq -r '.metadata.annotations["mimic.platform.io/mesh-roots"]') == "$mtl_49_root"* ]] \
  || fail "mtl_49: the record does not hold the root of the mesh"
install --set mesh.enabled=false || fail "mtl_49: helm upgrade with mesh.enabled=false"
[[ $(mtl_49_data) == "$mtl_49_secret" ]] || fail "mtl_49: mesh.enabled=false changed the Secret of the mesh authority"
[[ -z $(mtl_49_roots) ]] || fail "mtl_49: the controller loads the mesh authority with mesh.enabled=false"
CAN_ID=mtl_49 can no "get the Secret of the mesh authority with mesh.enabled=false" get secret/$RELEASE-mesh-ca -n "$NS"
install || fail "mtl_49: helm upgrade with the mesh on again"
mtl_49_kept "mesh.enabled=false, then true"
# A rollback to a release before this Secret: a copy of the chart without it. The Deployment is the same, so only a
# restart gives new pods.
cp -r deploy/helm/mimic "$WORK/mtl-49-chart"
rm "$WORK/mtl-49-chart/templates/mesh-ca.yaml"
INSTALL_CHART=$WORK/mtl-49-chart install || fail "mtl_49: helm upgrade to a chart without the Secret"
[[ $(mtl_49_data) == "$mtl_49_secret" ]] || fail "mtl_49: a chart without the Secret changed it"
install || fail "mtl_49: helm upgrade after a chart without the Secret"
kubectl -n "$NS" rollout restart deploy/$RELEASE-controller >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m >/dev/null
mtl_49_kept "a chart without the Secret, then an upgrade"

log "inj_23: helm uninstall leaves the CRD and a MimicWorkload; a reinstall with the same release name keeps it"
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: kept, namespace: default}
spec: {deployment: api}
YAML
helm uninstall "$RELEASE" -n "$NS" --wait --timeout 4m >/dev/null || fail "inj_23: helm uninstall failed"
kubectl -n "$NS" get secret $RELEASE-tls-ca >/dev/null 2>&1 && fail "tls_24: helm uninstall left the TLS seed Secret"
[[ $(mtl_49_data) == "$mtl_49_secret" ]] || fail "mtl_49: helm uninstall did not keep the Secret of the mesh authority"
kubectl get crd mimicworkloads.mimic.platform.io >/dev/null 2>&1 || fail "inj_23: the CRD was removed by helm uninstall"
[[ $(kubectl -n default get mimicworkload kept -o jsonpath='{.spec.deployment}' 2>/dev/null) == api ]] \
  || fail "inj_23: the MimicWorkload was removed by helm uninstall"
install || fail "inj_23: reinstall with the same release name failed"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m
[[ $(kubectl -n default get mimicworkload kept -o jsonpath='{.spec.deployment}' 2>/dev/null) == api ]] \
  || fail "inj_23: the MimicWorkload was not kept by the reinstall"
mtl_49_kept "helm uninstall, then an install"
kubectl -n default delete mimicworkload kept --ignore-not-found >/dev/null
}

sec_mwc_03() {
log "mwc_03: ModeApplied tracks PodsWithoutSidecar, PodsFollowing after rollout, steady resourceVersion, and deployments/status RBAC"
MWC_03_CLEANUP=1
install --set controller.status.podWindow=30s --set controller.status.interval=5s >/dev/null || fail "mwc_03: helm upgrade failed"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m >/dev/null
ns_fresh mwc-03 mimic.platform.io/inject=selected pod-security.kubernetes.io/enforce=privileged
local mwc03_canary mwc03_trans mwc03_rv mwc03_gen mwc03_ctl_log mwc03_status sa="system:serviceaccount:$NS:$RELEASE-controller"
mwc03_canary="mwc03-canary-$(openssl rand -hex 8)"
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: app, namespace: mwc-03}
spec:
  replicas: 2
  selector: {matchLabels: {app: app}}
  template:
    metadata: {labels: {app: app}}
    spec:
      terminationGracePeriodSeconds: 1
      containers:
        - name: app
          image: $PY
          command: [python3, -m, http.server, "8080"]
          env: [{name: CANARY_SECRET, value: "$mwc03_canary"}]
          ports: [{containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: 8080}, periodSeconds: 1}
YAML
kubectl -n mwc-03 rollout status deploy/app --timeout=2m >/dev/null || fail "mwc_03: app did not roll out"
for p in $(live_pods mwc-03 app=app); do
  [[ $(jp mwc-03 "$p" '{.spec.initContainers[*].name}') != *mimic-sidecar* ]] \
    || fail "mwc_03: pod $p was injected before MimicWorkload existed"
done

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: app, namespace: mwc-03}
spec: {deployment: app, mode: mock}
YAML
mwc03_gen=$(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.metadata.generation}')
mwc03_without_sidecar() {
  kubectl -n mwc-03 get mimicworkload app -o json | jq -e --argjson g "$mwc03_gen" '
    .status.observedGeneration == $g
    and .status.mode.readyReplicas == 2
    and .status.mode.pods == 0
    and any(.status.conditions[]?; .type == "ModeApplied" and .status == "False" and .reason == "PodsWithoutSidecar")
  ' >/dev/null
}
e2e_until mwc_03 30 "ModeApplied=False (PodsWithoutSidecar), readyReplicas=2, pods=0, observedGeneration=$mwc03_gen" mwc03_without_sidecar
[[ $(kubectl -n mwc-03 get mimicworkload app --no-headers | awk '{print $NF}') == False ]] \
  || fail "mwc_03: kubectl get mimicworkload Applied column is not False"
mwc03_trans=$(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.status.conditions[?(@.type=="ModeApplied")].lastTransitionTime}')

kubectl -n mwc-03 rollout restart deploy/app >/dev/null
kubectl -n mwc-03 rollout status deploy/app --timeout=3m >/dev/null || fail "mwc_03: app did not roll out after restart"
mwc03_following() {
  kubectl -n mwc-03 get mimicworkload app -o json | jq -e --arg prev "$mwc03_trans" '
    .status.mode.pods == 2
    and .status.mode.readyReplicas == 2
    and any(.status.conditions[]?; .type == "ModeApplied" and .status == "True" and .reason == "PodsFollowing" and .lastTransitionTime > $prev)
  ' >/dev/null
}
e2e_until mwc_03 100 "ModeApplied=True (PodsFollowing), pods=2, and newer lastTransitionTime" mwc03_following

mwc03_rv=$(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.metadata.resourceVersion}')
sleep 15
[[ $(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.metadata.resourceVersion}') == "$mwc03_rv" ]] \
  || fail "mwc_03: resourceVersion changed during 2 steady status intervals"

kubectl -n mwc-03 patch mimicworkload app --type merge -p '{"spec":{"mode":"discovery"}}' >/dev/null
mwc03_gen=$(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.metadata.generation}')
mwc03_observed() {
  [[ $(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.status.observedGeneration}') == "$mwc03_gen" ]]
}
e2e_until mwc_03 30 "status.observedGeneration=$mwc03_gen after spec.mode: discovery" mwc03_observed

CAN_ID=mwc_03 can yes "get deployments/status" get deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "list deployments/status" list deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "watch deployments/status" watch deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "patch deployments/status" patch deployments.apps --subresource=status -A
CAN_ID=mwc_03 can no "update deployments/status" update deployments.apps --subresource=status -A

mwc03_ctl_log=$(kubectl -n "$NS" logs "deploy/$RELEASE-controller" --all-containers --tail=-1 2>/dev/null || true)
! found -F "$mwc03_canary" <<<"$mwc03_ctl_log" || fail "mwc_03: canary leaked into controller logs"
mwc03_status=$(kubectl -n mwc-03 get mimicworkload app -o jsonpath='{.status}')
! found -F "$mwc03_canary" <<<"$mwc03_status" || fail "mwc_03: canary leaked into MimicWorkload status"

kubectl delete namespace mwc-03 --wait=false >/dev/null
MWC_03_CLEANUP=
echo "mwc_03: ModeApplied PodsWithoutSidecar -> PodsFollowing, steady resourceVersion, deployments/status RBAC, no canary leak"
}

# VM-18 (#586, spec §12.50): the claims of a real token, on which the VM listener decides (§7.11 step 4). Each token and
# payload stays in a pipe: none is written or printed.
sec_vm_18() {
log "vm_18: only a Secret-bound token has kubernetes.io.secret.name; a pod-bound and an unbound token have no secret"
VM_18_CLEANUP=1
ns_fresh vm-18
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: ServiceAccount
metadata: {name: vm-app, namespace: vm-18}
---
apiVersion: v1
kind: Secret
metadata: {name: vm-1-token, namespace: vm-18}
---
apiVersion: v1
kind: Pod
metadata: {name: p, namespace: vm-18}
spec:
  serviceAccountName: vm-app
  terminationGracePeriodSeconds: 1
  containers: [{name: p, image: "$PY", command: [sleep, "3600"]}]
YAML
# vm_18_claims <jq boolean> [kubectl create token args]: the boolean holds on the payload of a new token.
vm_18_claims() {
  local filter=$1
  shift
  kubectl -n vm-18 create token vm-app --audience mimic.platform.io "$@" \
    | cut -d. -f2 | tr '_-' '/+' | awk '{ while (length($0) % 4) $0 = $0 "="; print }' | base64 -d \
    | jq -e "$filter" >/dev/null 2>&1
}
vm_18_claims '."kubernetes.io".secret.name == "vm-1-token" and (has("kubernetes.io.secret.name") | not)' \
  --bound-object-kind Secret --bound-object-name vm-1-token \
  || fail "vm_18: the Secret-bound token has not kubernetes.io.secret.name vm-1-token as a nested claim"
vm_18_claims '."kubernetes.io" | .pod.name == "p" and (has("secret") | not)' --bound-object-kind Pod --bound-object-name p \
  || fail "vm_18: the pod-bound token has a secret claim, or no pod claim"
vm_18_claims '."kubernetes.io" | .serviceaccount.name == "vm-app" and (has("secret") | not)' \
  || fail "vm_18: the unbound token has a secret claim, or no service account claim"
kubectl delete namespace vm-18 --wait=false >/dev/null
}

sec_mtc_09() {
log "mtc_09: mock TCP policy relay, refuse (client-first and silent), passthrough, and CRD drop refusal"
MTC_09_CLEANUP=1
install --set controller.status.podWindow=30s --set controller.status.interval=5s >/dev/null || fail "mtc_09: helm upgrade failed"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m >/dev/null
ns_fresh mtc-09 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
local mtc09_ip mtc09_client mtc09_db_before mtc09_db_after mtc09_relayed mtc09_pt
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: db, namespace: mtc-09}
spec:
  replicas: 1
  selector: {matchLabels: {app: db}}
  template:
    metadata: {labels: {app: db}}
    spec:
      terminationGracePeriodSeconds: 1
      containers:
        - name: app
          image: $PY
          command:
            - python3
            - -u
            - -c
            - |
              import socket
              s = socket.socket()
              s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
              s.bind(("0.0.0.0", 9000))
              s.listen(32)
              open("/tmp/ready", "w").close()
              while True:
                  c, _ = s.accept()
                  print("accepted", flush=True)
                  try:
                      data = c.recv(1024)
                      if data:
                          c.sendall(data)
                  finally:
                      c.close()
          ports: [{containerPort: 9000}]
          readinessProbe: {exec: {command: [test, -f, /tmp/ready]}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: db, namespace: mtc-09}
spec:
  selector: {app: db}
  ports: [{port: 9000, targetPort: 9000}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: mtc-09}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      terminationGracePeriodSeconds: 1
      containers: [{name: app, image: $PY, command: [sleep, infinity]}]
YAML
kubectl -n mtc-09 rollout status deploy/db --timeout=2m >/dev/null || fail "mtc_09: db did not roll out"
kubectl -n mtc-09 rollout status deploy/client --timeout=2m >/dev/null || fail "mtc_09: client did not roll out"
mtc09_ip=$(kubectl -n mtc-09 get svc db -o jsonpath='{.spec.clusterIP}')
mtc09_client=$(live_pods mtc-09 app=client)

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: client, namespace: mtc-09}
spec: {deployment: client, mode: mock}
YAML

mtc09_echo() {
  kubectl -n mtc-09 exec "$mtc09_client" -c app -- python3 -c '
import socket, sys
s = socket.create_connection((sys.argv[1], 9000), timeout=3)
s.sendall(b"ping\n")
assert s.recv(16) == b"ping\n"
s.close()
' "$mtc09_ip"
}
mtc09_relayed_ready() {
  mtc09_echo >/dev/null 2>&1 || return 1
  kubectl -n mtc-09 get mimicworkload client -o json \
    | jq -e --arg dst "$mtc09_ip:9000" '(.status.mode.relayed // []) | index($dst) != null' >/dev/null
}
e2e_until mtc_09 150 "client echoes through db in mock relay and status.mode.relayed lists $mtc09_ip:9000" mtc09_relayed_ready
(( $(tls_count mtc-09 "$mtc09_client" '.message == "tcp relayed in mock"') >= 1 )) \
  || fail "mtc_09: missing 'tcp relayed in mock' log"
mtc09_relayed=$(rty_metric_sum mtc-09 "$mtc09_client" mimic_mock_relayed_total 'port="9000"')
(( mtc09_relayed >= 1 )) || fail "mtc_09: mimic_mock_relayed_total{port=\"9000\"} is $mtc09_relayed"

kubectl -n mtc-09 patch mimicworkload client --type merge -p '{"spec":{"mock":{"tcp":"refuse"}}}' >/dev/null
mtc09_refused_now() {
  ! mtc09_echo >/dev/null 2>&1
}
e2e_until mtc_09 150 "spec.mock.tcp: refuse rejects client-first TCP without restart" mtc09_refused_now

mtc09_db_before=$(kubectl -n mtc-09 logs deploy/db -c app | grep -c '^accepted$' || true)
! mtc09_echo >/dev/null 2>&1 || fail "mtc_09: client-first TCP unexpectedly succeeded under refuse"
kubectl -n mtc-09 exec "$mtc09_client" -c app -- python3 -c '
import socket, sys, time
s = socket.create_connection((sys.argv[1], 9000), timeout=3)
time.sleep(1)
s.close()
' "$mtc09_ip" >/dev/null 2>&1 || true
mtc09_db_after=$(kubectl -n mtc-09 logs deploy/db -c app | grep -c '^accepted$' || true)
[[ $mtc09_db_after == "$mtc09_db_before" ]] \
  || fail "mtc_09: db accepted $((mtc09_db_after - mtc09_db_before)) new connection(s) under refuse"
(( $(tls_count mtc-09 "$mtc09_client" '.message == "tcp refused in mock"') >= 1 )) \
  || fail "mtc_09: missing 'tcp refused in mock' log"

kubectl -n mtc-09 patch mimicworkload client --type merge \
  -p "{\"spec\":{\"mock\":{\"tcp\":\"refuse\",\"passthrough\":[\"$mtc09_ip\"]}}}" >/dev/null
kubectl -n mtc-09 rollout restart deploy/client >/dev/null
kubectl -n mtc-09 rollout status deploy/client --timeout=2m >/dev/null || fail "mtc_09: client did not roll out after passthrough"
mtc09_client=$(live_pods mtc-09 app=client)
e2e_until mtc_09 90 "passthrough restores TCP echo while tcp: refuse stays set" mtc09_echo
mtc09_pt=$(rty_metric_sum mtc-09 "$mtc09_client" mimic_mock_connections_total 'decision="passthrough"')
(( mtc09_pt >= 1 )) || fail "mtc_09: mimic_mock_connections_total{decision=\"passthrough\"} is $mtc09_pt"
mtc09_relayed_cleared() {
  [[ -z $(kubectl -n mtc-09 get mimicworkload client -o jsonpath='{.status.mode.relayed}') ]]
}
e2e_until mtc_09 50 "status.mode.relayed becomes absent after passthrough" mtc09_relayed_cleared

if kubectl apply -f - >/dev/null 2>&1 <<'YAML'; then
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: mtc09-drop, namespace: mtc-09}
spec:
  deployment: client
  mock: {tcp: drop}
YAML
  fail "mtc_09: CRD accepted spec.mock.tcp: drop"
fi

kubectl delete namespace mtc-09 --wait=false >/dev/null
MTC_09_CLEANUP=
install >/dev/null || fail "mtc_09: restore default install failed"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m >/dev/null
echo "mtc_09: relay, refuse (0 server connections), passthrough, and CRD drop refusal"
}

# --- Traces of an application (#876, spec §4.2, §12.62 TRC-06) ------------------------------------------------------------
# Three Python apps with the OpenTelemetry SDK (scripts/e2e/apps/otel_app.py): client calls shop over HTTP, and shop calls
# stock over gRPC. Each app writes its spans to its log. All three have a sidecar.
sec_trc_06() {
log "trc_06: an OpenTelemetry application shows one complete trace through mimic, and a trace that ends in a correct client span in mock"
TRC_06_CLEANUP=1
ensure_e2e_cas
derive otel "$PY_SLIM" 'pip install --no-cache-dir --require-hashes -r /tmp/requirements.txt' "" scripts/e2e/apps/otel-requirements.txt
ns_fresh trc-06 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n trc-06 create configmap otel-code --from-file=otel_app.py=scripts/e2e/apps/otel_app.py >/dev/null
trc_deploy() { # trc_deploy <role> <port, 0 for none> [target]
  local listen=""
  if (( $2 > 0 )); then
    listen="          ports: [{name: api, containerPort: $2}]
          readinessProbe: {tcpSocket: {port: api}, periodSeconds: 1}"
    kubectl -n trc-06 create service clusterip "$1" --tcp="$2:$2" >/dev/null
  fi
  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: $1, namespace: trc-06}
spec: {deployment: $1, mode: discovery}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: trc-06}
spec:
  replicas: 1
  selector: {matchLabels: {app: $1}}
  template:
    metadata: {labels: {app: $1}}
    spec:
      terminationGracePeriodSeconds: 1
      containers:
        - name: app
          image: mimic-e2e-otel:$TAG
          command: [python3, -u, /code/otel_app.py]
          env: [{name: ROLE, value: $1}, {name: TARGET, value: "${3:-}"}]
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
$listen
      volumes: [{name: code, configMap: {name: otel-code}}]
YAML
}
trc_deploy stock 50051
trc_deploy shop 8080 stock.trc-06.svc:50051
kubectl -n trc-06 rollout status deploy/stock --timeout=3m >/dev/null || fail "trc_06: stock did not roll out"
kubectl -n trc-06 rollout status deploy/shop --timeout=3m >/dev/null || fail "trc_06: shop did not roll out"
trc_deploy client 0 shop.trc-06.svc:8080
kubectl -n trc-06 rollout status deploy/client --timeout=3m >/dev/null || fail "trc_06: client did not roll out"
local trc_app
for trc_app in client shop stock; do has_mimic trc-06 "app=$trc_app" || fail "trc_06: $trc_app was not injected"; done

# trc_chain <jq condition>: two traces of the last 5 seconds meet the condition. Its input is the list of the spans of one
# trace from the root on, each one the only child of the one before. A trace with another shape is null.
# client, which writes the root span last, is read first, and the two others over a longer time. Else a complete trace could
# lose the spans of shop and stock at the edge of the time, and look like a trace that ends in a client span.
trc_chain() {
  {
    kubectl -n trc-06 logs deploy/client -c app --since=5s 2>/dev/null || true
    kubectl -n trc-06 logs deploy/shop -c app --since=60s --pod-running-timeout=1s 2>/dev/null || true
    kubectl -n trc-06 logs deploy/stock -c app --since=60s --pod-running-timeout=1s 2>/dev/null || true
  } > "$WORK/trc06-spans"
  jq -R -s -e '
    def chain($all): . as $s | [$all[] | select(.parent == $s.span)]
      | if length == 0 then [$s] elif length == 1 then (.[0] | chain($all)) | if . then [$s] + . else null end else null end;
    def names: map("\(.app) \(.kind)");
    [split("\n")[] | fromjson? | select(type == "object" and has("trace"))] | group_by(.trace)
    | map(. as $all | (map(select(.parent == null)) | if length == 1 then .[0] | chain($all) else null end)
        | if . and length == ($all | length) then . else null end)
    | map(select(. != null and ('"$1"'))) | length >= 2' "$WORK/trc06-spans" >/dev/null
}
trc_wait() { # trc_wait <seconds> <description> <jq condition>
  e2e_until trc_06 "$1" "$2: $(tail -n 3 "$WORK/trc06-spans" 2>/dev/null || true)" trc_chain "$3"
}
: > "$WORK/trc06-spans"
trc_wait 60 "no complete trace of 5 spans through the three sidecars" \
  'names == ["client INTERNAL", "client CLIENT", "shop SERVER", "shop CLIENT", "stock SERVER"] and all(.status != "ERROR")'

# Both callers hold their recorded calls before a switch: else a miss of shop gives a 502, which the sidecar of client records.
trc_recorded() {
  local app
  for app in client shop; do
    sidecar_scrape trc-06 "deploy/$app" > "$WORK/trc06-metrics" 2>/dev/null || return 1
    [[ $(series "$WORK/trc06-metrics" mimic_egress_endpoints) == 1 ]] || return 1
  done
}
e2e_until trc_06 150 "the sidecars of client and shop do not hold their recorded call" trc_recorded

# trc_stop <deployment>: no pod of it is left, and each trace that trc_chain reads started after that.
trc_stop() {
  kubectl -n trc-06 scale "deploy/$1" --replicas=0 >/dev/null
  kubectl -n trc-06 wait --for=delete pod -l "app=$1" --timeout=1m >/dev/null || fail "trc_06: the pod of $1 did not go away"
  sleep 7
}

# shop in mock: its gRPC client span is the last one of the trace, and has no error. This is also true without stock.
local trc_shop='names == ["client INTERNAL", "client CLIENT", "shop SERVER", "shop CLIENT"] and all(.status != "ERROR")'
kubectl -n trc-06 patch mimicworkload shop --type merge -p '{"spec":{"mode":"mock"}}' >/dev/null
trc_wait 180 "with shop in mock, no trace ends in a correct gRPC client span of shop" "$trc_shop"
trc_stop stock
trc_wait 30 "with stock at 0, no trace ends in a correct gRPC client span of shop" "$trc_shop"

# client in mock too: its HTTP client span is the last one, with the status 200. This is also true without shop.
local trc_client='names == ["client INTERNAL", "client CLIENT"] and all(.status != "ERROR")
    and (.[1].attributes | (.["http.status_code"] // .["http.response.status_code"]) == 200)'
kubectl -n trc-06 patch mimicworkload client --type merge -p '{"spec":{"mode":"mock"}}' >/dev/null
trc_wait 180 "with client in mock, no trace ends in a correct HTTP client span of client" "$trc_client"
trc_stop shop
trc_wait 30 "with shop at 0, no trace ends in a correct HTTP client span of client" "$trc_client"

kubectl delete namespace trc-06 --wait=false >/dev/null
TRC_06_CLEANUP=
echo "trc_06: one trace of 5 spans over HTTP and gRPC; in mock the trace ends in a client span with no error"
}

# --- Mesh view (#441, spec §12.21 MSH-28) ---------------------------------------------------------------------------------
# The sidecar API's mesh route and the controller's watches, with objects of this section only: two namespaces, the pinned
# standard Gateway API CRDs (installed here, removed at the end), a MimicConfig, a ReferenceGrant, one Deployment and
# Service per namespace. The CRDs come after the controller started: it must notice them without a restart.

sec_mesh_lb() {
log "msh_28: the mesh view is served per deployment, follows a ReferenceGrant and a scale, and long-polls"
ensure_gateway_crds
MSH_28_CLEANUP=1
if [[ -z $(kubectl get crd referencegrants.gateway.networking.k8s.io -o name 2>/dev/null || true) ]]; then MSH_28_CRDS=1; fi
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
ns_fresh msh-28-a
ns_fresh msh-28-b
msh_app() { # msh_app <namespace> <name>: a Deployment of one pod answering on port http, and its Service
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $2, namespace: $1}
spec:
  replicas: 1
  selector: {matchLabels: {app: $2}}
  template:
    metadata: {labels: {app: $2}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -m, http.server, "8080"]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: $2, namespace: $1}
spec:
  selector: {app: $2}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
}
msh_app msh-28-a web
msh_app msh-28-b scoring
kubectl -n msh-28-a rollout status deploy/web --timeout=3m >/dev/null
kubectl -n msh-28-b rollout status deploy/scoring --timeout=3m >/dev/null
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: web-cfg, namespace: msh-28-a}
spec:
  targetRefs: [{group: apps, kind: Deployment, name: web}]
  destinations: [{namespace: msh-28-b, name: scoring}]
YAML
msh_pod() { kubectl -n "$1" get pods -l "app=$2" -o jsonpath='{.items[0].metadata.name}'; }
msh_token=$(kubectl -n msh-28-a create token default --audience mimic.platform.io \
  --bound-object-kind Pod --bound-object-name "$(msh_pod msh-28-a web)" --duration 30m) || fail "msh_28: cannot create a token"
secret_key 'ca\.crt' | base64 -d > "$WORK/webhook-ca-msh.crt"
kubectl -n "$NS" port-forward svc/$RELEASE-controller 18445:8444 >/dev/null 2>&1 &
PIDS+=("$!")
# msh_curl <deployment> <body file> [curl args...]: the status of a view request with the token of the web pod; the
# response headers go to <body file>.h.
msh_curl() {
  local dep=$1 out=$2; shift 2
  curl -s -o "$out" -D "$out.h" -w '%{http_code}' --max-time 45 --cacert "$WORK/webhook-ca-msh.crt" \
    --resolve "$RELEASE-controller.$NS.svc:18445:127.0.0.1" -H "Authorization: Bearer $msh_token" "$@" \
    "https://$RELEASE-controller.$NS.svc:18445/v1/workloads/$dep/mesh?format=1" || true
}
msh_etag() { tr -d '\r' < "$1.h" | sed -n 's/^[Ee][Tt]ag: //p'; }
# msh_until <timeout seconds> <description> <command...>: polls the command once a second.
msh_until() { e2e_until msh_28 "$@"; }
view_ok() { [[ $(msh_curl web "$WORK/msh.json") == 200 ]]; }
msh_until 90 "the controller never served the view of web" view_ok
grep -q '"msh-28-a/web"' "$WORK/msh.json" || fail "msh_28: the view of web lacks its own Service"
if grep -q 'msh-28-b' "$WORK/msh.json"; then fail "msh_28: the view holds the other namespace without a ReferenceGrant"; fi
[[ $(msh_curl other "$WORK/msh-other.json") == 403 ]] || fail "msh_28: a token of web read the view of another deployment"
scoring_ip=$(kubectl -n msh-28-b get pods -l app=scoring -o jsonpath='{.items[0].status.podIP}')

cfg_reason() { kubectl -n msh-28-a get mimicconfig web-cfg -o jsonpath='{.status.conditions[?(@.type=="ResolvedRefs")].reason}'; }
reason_is() { [[ $(cfg_reason) == "$1" ]]; }
msh_until 60 "web-cfg is not ResolvedRefs RefNotPermitted without a ReferenceGrant" reason_is RefNotPermitted
kubectl -n msh-28-a get mimicconfig web-cfg --show-managed-fields -o json \
  | jq -e '[.metadata.managedFields[] | select(.manager == "mimic-mesh" and .subresource == "status")] | length > 0' >/dev/null \
  || fail "msh_28: the status of web-cfg is not owned by the field manager mimic-mesh"

# 304 at the timeout (MIMIC_MESH_WATCH_TIMEOUT 30s), then 200 after the change.
msh_curl web "$WORK/msh.json" >/dev/null
etag=$(msh_etag "$WORK/msh.json")
[[ -n $etag ]] || fail "msh_28: the view has no ETag"
started=$(date +%s)
[[ $(msh_curl web "$WORK/msh-held.json" -H "If-None-Match: $etag") == 304 ]] || fail "msh_28: the held request did not end 304"
held=$(( $(date +%s) - started ))
(( held >= 25 && held <= 40 )) || fail "msh_28: the held request ended after ${held}s, not at the 30s timeout"

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: allow-web, namespace: msh-28-b}
spec:
  from: [{group: mimic.platform.io, kind: MimicConfig, namespace: msh-28-a}]
  to: [{group: "", kind: Service}]
YAML
has_destination() { msh_curl web "$WORK/msh.json" >/dev/null; grep -q "$scoring_ip" "$WORK/msh.json"; }
no_destination() { msh_curl web "$WORK/msh.json" >/dev/null; ! grep -q "$scoring_ip" "$WORK/msh.json"; }
msh_until 90 "the destination did not gain its endpoints with the ReferenceGrant" has_destination
msh_until 60 "web-cfg is not ResolvedRefs True with the ReferenceGrant" reason_is ResolvedRefs
kubectl -n msh-28-b delete referencegrant allow-web >/dev/null
msh_until 60 "the destination kept its endpoints after the ReferenceGrant was deleted" no_destination
msh_until 60 "web-cfg is not RefNotPermitted again" reason_is RefNotPermitted

# A scale: held requests follow the view. A held request answers on the first change of the view (the new pod
# appears before it is ready), so the script keeps long-polling with each new ETag; the view that holds both endpoints
# is served within the debounce plus 2 s of the second endpoint becoming ready (0.5 s of slack: the poll of this script).
msh_curl web "$WORK/msh.json" >/dev/null
etag=$(msh_etag "$WORK/msh.json")
ready_endpoints() { kubectl -n msh-28-a get endpointslices -l kubernetes.io/service-name=web -o json | jq '[.items[].endpoints[] | select(.conditions.ready == true)] | length'; }
rm -f "$WORK/msh-ready.at"
# When the API server shows both endpoints ready, in the background while the script long-polls.
# The time is taken before the API call, so the 0.2 s sleep of the loop is not counted as lag.
( for _ in $(seq 300); do t=$(date +%s.%N); [[ $(ready_endpoints) == 2 ]] && { echo "$t" > "$WORK/msh-ready.at"; exit 0; }; sleep 0.2; done ) &
ready_pid=$!
PIDS+=("$ready_pid")
kubectl -n msh-28-a scale deploy/web --replicas=2 >/dev/null
scaled_at=
for _ in $(seq 12); do
  code=$(msh_curl web "$WORK/msh-scaled.json" -H "If-None-Match: $etag")
  answered=$(date +%s.%N)
  case $code in
    304) continue ;;
    200) ;;
    *) fail "msh_28: a held request ended $code after the scale, not 200 or 304" ;;
  esac
  etag=$(msh_etag "$WORK/msh-scaled.json")
  if [[ $(jq '.services["msh-28-a/web"].endpoints["80"] | length' "$WORK/msh-scaled.json") == 2 ]]; then
    scaled_at=$answered
    break
  fi
done
[[ -n $scaled_at ]] || fail "msh_28: the served view of web never had two endpoints after the scale"
wait "$ready_pid" || true
[[ -s $WORK/msh-ready.at ]] || fail "msh_28: the scaled deployment never had two ready endpoints"
ready_at=$(<"$WORK/msh-ready.at")
late=$(awk -v e="$scaled_at" -v r="$ready_at" 'BEGIN { printf "%.2f", e - r }')
awk -v late="$late" 'BEGIN { exit !(late >= -1.0 && late <= 2.6) }' \
  || fail "msh_28: the view with both endpoints was served ${late}s (expected -1.0 to 2.6) after the second endpoint became ready"
kubectl delete namespace msh-28-a msh-28-b --wait=false >/dev/null
[[ -z ${MSH_28_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null
MSH_28_CLEANUP=
MSH_28_CRDS=
echo "msh_28: the view is per deployment, follows the ReferenceGrant and the scale, and the long-poll ends 304 at the timeout"

# --- The sidecar follows its mesh view (#442, spec §12.21 MSH-41) ----------------------------------------------------------
# Objects of this section only: msh-41 (injected: web, which calls, peer, a Service of its namespace) and msh-41-out (not
# injected: out, a Service that nobody declares). The pod shares its process namespace so that the app container can kill
# the sidecar (a restart of the sidecar container alone, with the controller away).
log "msh_41: a sidecar gets its view, classifies an undeclared destination as unscoped, and survives a controller outage and its own restart"
MSH_41_CLEANUP=1
ns_fresh msh-41 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh msh-41-out
msh_41_app() { # msh_41_app <namespace> <name> [extra pod spec line]: a Deployment answering on 8080 and its Service on 80
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $2, namespace: $1}
spec:
  replicas: 1
  selector: {matchLabels: {app: $2}}
  template:
    metadata: {labels: {app: $2}}
    spec:
      shareProcessNamespace: true
      containers:
        - name: app
          image: $PY
          command: [python3, -m, http.server, "8080"]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: $2, namespace: $1}
spec:
  selector: {app: $2}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
}
msh_41_app msh-41 web
msh_41_app msh-41 peer
msh_41_app msh-41-out out
for dep in web peer; do kubectl -n msh-41 rollout status deploy/$dep --timeout=3m >/dev/null || fail "msh_41: $dep did not roll out Ready"; done
kubectl -n msh-41-out rollout status deploy/out --timeout=3m >/dev/null || fail "msh_41: out did not roll out Ready"
msh_41_pod=$(kubectl -n msh-41 get pods -l app=web -o jsonpath='{.items[0].metadata.name}')
# msh_41_metric <series>: the value of a series of the sidecar of web ("name" or "name{label=\"v\"}"), empty when absent.
msh_41_metric() { sidecar_metrics msh-41 "$msh_41_pod" | awk -v n="$1" '!found && index($0, n " ") == 1 { print $2; found = 1 }'; }
# msh_41_until <timeout seconds> <description> <command...>
msh_41_until() { e2e_until msh_41 "$@"; }
msh_41_two_services() { [[ $(msh_41_metric mimic_mesh_view_services) == 2 ]]; }
msh_41_until 60 "the sidecar of web never held a view of the 2 Services of its namespace" msh_41_two_services
[[ $(msh_41_metric 'mimic_mesh_view_pulls_total{result="ok"}') -ge 1 ]] || fail "msh_41: no view was pulled (result ok)"
# msh_41_call <url>: a GET from the app container of web, through the sidecar.
msh_41_call() {
  kubectl -n msh-41 exec deploy/web -c app -- python3 -c \
    'import sys, urllib.request; urllib.request.urlopen(sys.argv[1], timeout=10).read()' "$1" >/dev/null
}
before=$(msh_41_metric mimic_mesh_unscoped_connections_total)
msh_41_call http://peer.msh-41.svc/ || fail "msh_41: a call to a Service of the namespace failed"
[[ $(msh_41_metric mimic_mesh_unscoped_connections_total) == "$before" ]] \
  || fail "msh_41: a call to a Service of the view was counted unscoped"
msh_41_call http://out.msh-41-out.svc/ || fail "msh_41: a call to an undeclared Service must still work (traffic is unchanged)"
(( $(msh_41_metric mimic_mesh_unscoped_connections_total) > before )) \
  || fail "msh_41: a call to an undeclared Service was not counted unscoped"
# The controller goes away; the sidecar keeps its view, and a restart of its container reloads it from mesh.json.
controller_replicas=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.replicas}')
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas=0 >/dev/null
kubectl -n "$NS" wait --for=delete pod -l app.kubernetes.io/name=mimic-controller --timeout=120s >/dev/null \
  || fail "msh_41: the controller pods did not go away"
msh_41_two_services || fail "msh_41: the view was lost with the controller away"
kubectl -n msh-41 exec deploy/web -c app -- python3 -c '
import os, signal
# Only a process whose program (argv[0]) is the sidecar binary; never this script, whose own command line
# holds the name too.
me = os.getpid()
for pid in filter(str.isdigit, os.listdir("/proc")):
    if int(pid) == me:
        continue
    try:
        argv0 = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")[0]
        if os.path.basename(argv0) == b"mimic-sidecar":
            os.kill(int(pid), signal.SIGKILL)
    except OSError:
        pass
' || fail "msh_41: cannot stop the sidecar container"
sidecar_restarted() { [[ $(jp msh-41 "$msh_41_pod" '{.status.initContainerStatuses[?(@.name=="mimic-sidecar")].restartCount}') == 1 ]]; }
msh_41_until 90 "the sidecar container did not restart" sidecar_restarted
sidecar_ready() { [[ $(jp msh-41 "$msh_41_pod" '{.status.initContainerStatuses[?(@.name=="mimic-sidecar")].ready}') == true ]]; }
msh_41_until 90 "the sidecar container is not ready again with the controller away" sidecar_ready
msh_41_until 30 "the restarted sidecar did not reload its view from mesh.json" msh_41_two_services
[[ $(jp msh-41 "$msh_41_pod" '{.status.containerStatuses[?(@.name=="app")].restartCount}') == 0 ]] \
  || fail "msh_41: the app container restarted"
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="$controller_replicas" >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "msh_41: the controller did not come back"
msh_41_pulled() {
  local ok not_modified
  ok=$(msh_41_metric 'mimic_mesh_view_pulls_total{result="ok"}')
  not_modified=$(msh_41_metric 'mimic_mesh_view_pulls_total{result="not_modified"}')
  (( ${ok:-0} + ${not_modified:-0} >= 1 ))
}
msh_41_until 90 "the restarted sidecar did not reach the controller again" msh_41_pulled
msh_41_two_services || fail "msh_41: the view changed after the controller came back"
kubectl delete namespace msh-41 msh-41-out --wait=false >/dev/null
MSH_41_CLEANUP=
echo "msh_41: the sidecar holds its view, counts an undeclared destination unscoped, keeps the view through a controller outage and a container restart"

# --- Load balancing over pod IPs (#443, MSH-55) ------------------------------------------------------------------------
# Objects of this section only: msh-55 (injected: pods, a Service of 3 replicas that count their requests, and client, which
# calls) and msh-55-out (not injected: out, a Service that nobody declares). Nothing is scaled or deleted outside them.
log "msh_55: one keep-alive client is balanced over the 3 pods of a Service, the access lines name the pods, an undeclared Service still works"
MSH_55_CLEANUP=1
ns_fresh msh-55 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh msh-55-out
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: pods, namespace: msh-55}
spec:
  replicas: 3
  selector: {matchLabels: {app: pods}}
  template:
    metadata: {labels: {app: pods}}
    spec:
      containers:
        - name: app
          image: $PY
          command:
            - python3
            - -c
            - |
              import http.server, os
              n = 0
              class H(http.server.BaseHTTPRequestHandler):
                  protocol_version = "HTTP/1.1"
                  def do_GET(self):
                      global n
                      if self.path == "/count":
                          body = str(n).encode()
                      else:
                          n += 1
                          body = os.environ.get("HOSTNAME", "pod").encode()
                      self.send_response(200)
                      self.send_header("Content-Length", str(len(body)))
                      self.end_headers()
                      self.wfile.write(body)
                  def log_message(self, *args):
                      pass
              http.server.ThreadingHTTPServer(("", 8080), H).serve_forever()
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: pods, namespace: msh-55}
spec:
  selector: {app: pods}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: msh-55}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: out, namespace: msh-55-out}
spec:
  replicas: 1
  selector: {matchLabels: {app: out}}
  template:
    metadata: {labels: {app: out}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -m, http.server, "8080"]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: out, namespace: msh-55-out}
spec:
  selector: {app: out}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
kubectl -n msh-55 rollout status deploy/pods --timeout=3m >/dev/null || fail "msh_55: pods did not roll out Ready"
kubectl -n msh-55 rollout status deploy/client --timeout=3m >/dev/null || fail "msh_55: client did not roll out Ready"
kubectl -n msh-55-out rollout status deploy/out --timeout=3m >/dev/null || fail "msh_55: out did not roll out Ready"
msh_55_client=$(kubectl -n msh-55 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
msh_55_ips=$(kubectl -n msh-55 get pods -l app=pods -o jsonpath='{.items[*].status.podIP}')
[[ $(wc -w <<<"$msh_55_ips") == 3 ]] || fail "msh_55: pods does not have 3 pod IPs ($msh_55_ips)"
msh_55_cluster_ip=$(kubectl -n msh-55 get svc pods -o jsonpath='{.spec.clusterIP}')
# msh_55_metric <series>: the value of a series of the sidecar of client, empty when absent.
msh_55_metric() { sidecar_metrics msh-55 "$msh_55_client" | awk -v n="$1" '!found && index($0, n " ") == 1 { print $2; found = 1 }'; }
msh_55_view() { [[ $(msh_55_metric mimic_mesh_view_endpoints) == 3 ]]; }
for _ in $(seq 60); do msh_55_view && break; sleep 1; done
msh_55_view || fail "msh_55: the sidecar of client never held a view with the 3 endpoints of pods"
# Slow start (default 30 s, spec §7.9): pods that became ready after the sidecar's first view ramp up from 10 %
# of their weight. The spread is checked once every endpoint is past the window.
sleep 31
# One keep-alive connection, 300 requests (a Python client that reuses its connection).
kubectl -n msh-55 exec deploy/client -c app -- python3 -c '
import http.client
conn = http.client.HTTPConnection("pods.msh-55.svc", 80, timeout=10)
for _ in range(300):
    conn.request("GET", "/")
    r = conn.getresponse()
    assert r.status == 200, r.status
    r.read()
' || fail "msh_55: the 300 requests did not all get a 200"
msh_55_total=0
for ip in $msh_55_ips; do
  got=$(kubectl -n msh-55 exec deploy/client -c app -- python3 -c \
    'import sys, urllib.request; print(urllib.request.urlopen(f"http://{sys.argv[1]}:8080/count", timeout=10).read().decode())' "$ip") \
    || fail "msh_55: cannot read the count of $ip"
  (( got >= 70 && got <= 130 )) || fail "msh_55: the pod $ip received $got of 300 requests (expected 100 +- 30)"
  msh_55_total=$((msh_55_total + got))
  series=$(msh_55_metric "mimic_mesh_endpoint_requests_total{backend=\"msh-55/pods:80\",endpoint=\"$ip:8080\",status_class=\"2xx\"}")
  [[ ${series%.*} == "$got" ]] || fail "msh_55: the sidecar counted ${series:-nothing} requests to $ip, the pod counted $got"
done
(( msh_55_total == 300 )) || fail "msh_55: the pods received $msh_55_total requests, not 300"
msh_55_logs() { kubectl -n msh-55 logs "$msh_55_client" -c mimic-sidecar 2>/dev/null; }
# msh_55_lines <ip>: the access lines of the client's sidecar with the backend, that upstream and the ClusterIP as dst.
# Counted with grep -c, which reads everything: a `grep -q` at the end would SIGPIPE the writers (status 141).
msh_55_lines() {
  msh_55_logs | grep '"target":"access"' | grep "\"backend\":\"msh-55/pods:80\"" | grep "\"upstream\":\"$1:8080\"" \
    | grep -c "\"dst\":\"$msh_55_cluster_ip:80\"" || true
}
for ip in $msh_55_ips; do
  for _ in $(seq 30); do
    (( $(msh_55_lines "$ip") > 0 )) && break
    sleep 1
  done
  (( $(msh_55_lines "$ip") > 0 )) || fail "msh_55: no access line with backend, upstream $ip and dst $msh_55_cluster_ip"
done
before=$(msh_55_metric mimic_mesh_unscoped_connections_total)
kubectl -n msh-55 exec deploy/client -c app -- python3 -c \
  'import urllib.request; urllib.request.urlopen("http://out.msh-55-out.svc/", timeout=10).read()' >/dev/null \
  || fail "msh_55: a call to an undeclared Service must still work"
(( $(msh_55_metric mimic_mesh_unscoped_connections_total) > ${before:-0} )) \
  || fail "msh_55: a call to an undeclared Service was not counted unscoped"
kubectl delete namespace msh-55 msh-55-out --wait=false >/dev/null
MSH_55_CLEANUP=
echo "msh_55: 300 requests of one keep-alive client were spread over the 3 pods (each 100 +- 30), the sidecar's counters and access lines name them, and an undeclared Service still works"

# --- L4 balancing over pod IPs (#443 step 2, MSH-70) -------------------------------------------------------------------
# Objects of this section only: msh-70 (injected: echo, a TCP Service of 3 replicas that count the connections they accept,
# and client, which connects). Nothing is scaled or deleted outside it.
log "msh_70: connections that are not HTTP are balanced per connection over the 3 pods of a Service, the access lines name the pods"
MSH_70_CLEANUP=1
ns_fresh msh-70 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: echo, namespace: msh-70}
spec:
  replicas: 3
  selector: {matchLabels: {app: echo}}
  template:
    metadata: {labels: {app: echo}}
    spec:
      containers:
        - name: app
          image: $PY
          command:
            - python3
            - -c
            - |
              import socketserver
              n = 0
              class H(socketserver.StreamRequestHandler):
                  def handle(self):
                      global n
                      line = self.rfile.readline()
                      if line == b"count\n":
                          self.wfile.write(str(n).encode() + b"\n")
                      elif line:
                          # The kubelet's readiness probe connects and sends nothing: not counted.
                          n += 1
                          self.wfile.write(line)
              class S(socketserver.ThreadingTCPServer):
                  allow_reuse_address = True
              S(("", 9000), H).serve_forever()
          ports: [{name: tcp, containerPort: 9000}]
          readinessProbe: {tcpSocket: {port: tcp}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: echo, namespace: msh-70}
spec:
  selector: {app: echo}
  ports: [{name: tcp, port: 80, targetPort: tcp}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: msh-70}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
kubectl -n msh-70 rollout status deploy/echo --timeout=3m >/dev/null || fail "msh_70: echo did not roll out Ready"
kubectl -n msh-70 rollout status deploy/client --timeout=3m >/dev/null || fail "msh_70: client did not roll out Ready"
msh_70_client=$(kubectl -n msh-70 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
msh_70_ips=$(kubectl -n msh-70 get pods -l app=echo -o jsonpath='{.items[*].status.podIP}')
[[ $(wc -w <<<"$msh_70_ips") == 3 ]] || fail "msh_70: echo does not have 3 pod IPs ($msh_70_ips)"
msh_70_cluster_ip=$(kubectl -n msh-70 get svc echo -o jsonpath='{.spec.clusterIP}')
# msh_70_metric <series>: the value of a series of the sidecar of client, empty when absent.
msh_70_metric() { sidecar_metrics msh-70 "$msh_70_client" | awk -v n="$1" '!found && index($0, n " ") == 1 { print $2; found = 1 }'; }
msh_70_view() { [[ $(msh_70_metric mimic_mesh_view_endpoints) == 3 ]]; }
for _ in $(seq 60); do msh_70_view && break; sleep 1; done
msh_70_view || fail "msh_70: the sidecar of client never held a view with the 3 endpoints of echo"
# Slow start (default 30 s, spec §7.9): the spread is checked once every endpoint is past the window.
sleep 31
# 300 connections one after the other, each sending a line that is not HTTP and reading it back.
kubectl -n msh-70 exec deploy/client -c app -- python3 -c '
import socket
for i in range(300):
    with socket.create_connection(("echo.msh-70.svc", 80), timeout=10) as c:
        c.sendall(b"line-%d\n" % i)
        got = b""
        while not got.endswith(b"\n"):
            chunk = c.recv(100)
            assert chunk, "the connection closed before the echo"
            got += chunk
        assert got == b"line-%d\n" % i, got
' || fail "msh_70: the 300 connections were not all echoed"
msh_70_total=0
for ip in $msh_70_ips; do
  got=$(kubectl -n msh-70 exec deploy/client -c app -- python3 -c '
import socket, sys
with socket.create_connection((sys.argv[1], 9000), timeout=10) as c:
    c.sendall(b"count\n")
    print(c.makefile().readline().strip())
' "$ip") || fail "msh_70: cannot read the count of $ip"
  (( got >= 60 && got <= 140 )) || fail "msh_70: the pod $ip accepted $got of 300 connections (expected 100 +- 40)"
  msh_70_total=$((msh_70_total + got))
done
(( msh_70_total == 300 )) || fail "msh_70: the pods accepted $msh_70_total connections, not 300"
# The access lines of the client's sidecar: `connection` lines with the backend, each pod as upstream, the ClusterIP as dst.
# Counted with grep -c, which reads everything: a `grep -q` at the end would SIGPIPE the writers (status 141).
msh_70_log=$(kubectl -n msh-70 logs "$msh_70_client" -c mimic-sidecar) || fail "msh_70: cannot read the logs of the sidecar of client"
for ip in $msh_70_ips; do
  lines=$(grep '"target":"access"' <<<"$msh_70_log" | grep "\"backend\":\"msh-70/echo:80\"" | grep "\"upstream\":\"$ip:9000\"" \
    | grep -c "\"dst\":\"$msh_70_cluster_ip:80\"" || true)
  (( lines > 0 )) || fail "msh_70: no access line with backend, upstream $ip:9000 and dst $msh_70_cluster_ip:80"
done
fallbacks=$(msh_70_metric mimic_mesh_fallbacks_total)
[[ -z $fallbacks || ${fallbacks%.*} == 0 ]] || fail "msh_70: ${fallbacks} fallbacks to the ClusterIP with 3 healthy pods"
kubectl delete namespace msh-70 --wait=false >/dev/null
MSH_70_CLEANUP=
echo "msh_70: 300 non-HTTP connections were spread over the 3 pods (each 100 +- 40), the access lines name the pods, no fallback"

# --- Re-origination of intercepted TLS to the pods (#443 step 3, MSH-75) ---------------------------------------------
# Objects of this section only: msh-75 (injected: cart, an HTTPS Service of 3 pods whose certificate names
# cart.msh-75.svc under the e2e CA; cartbad, 2 pods whose certificate names cartbad.msh-75.svc under an unknown CA;
# client, the e2e Python image, which trusts the e2e CA, so that the sidecar does too). It reuses the CAs and the
# derived client image of tls_25. Nothing is scaled or deleted outside the section.
log "msh_75: intercepted TLS is re-originated to the 3 pods of a Service with the certificate verified against its name; a wrong certificate is a 503"
ensure_e2e_cas
ensure_derived_python
MSH_75_CLEANUP=1
ns_fresh msh-75 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
issue msh75-cart e2e-ca cart.msh-75.svc
issue msh75-bad untrusted-ca cartbad.msh-75.svc
kubectl -n msh-75 create secret tls cart-cert --cert="$WORK/msh75-cart.crt" --key="$WORK/msh75-cart.key" >/dev/null
kubectl -n msh-75 create secret tls cartbad-cert --cert="$WORK/msh75-bad.crt" --key="$WORK/msh75-bad.key" >/dev/null
cat > "$WORK/msh75-pod.py" <<'PY'
# An HTTPS pod: 200 with its own name for GET /a, one log line per request served (the proof of what reached it).
import http.server
import socket
import ssl

CONTEXT = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
CONTEXT.load_cert_chain("/certs/tls.crt", "/certs/tls.key")
NAME = socket.gethostname().encode()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        self.request = CONTEXT.wrap_socket(self.request, server_side=True)
        super().setup()

    def do_GET(self):
        print("served", self.path, flush=True)
        self.send_response(200)
        self.send_header("Content-Length", str(len(NAME)))
        self.end_headers()
        self.wfile.write(NAME)

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("0.0.0.0", 8443), Handler).serve_forever()
PY
kubectl -n msh-75 create configmap pod-code --from-file=pod.py="$WORK/msh75-pod.py" >/dev/null
for svc_replicas in cart:3 cartbad:2; do
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: ${svc_replicas%%:*}, namespace: msh-75}
spec:
  replicas: ${svc_replicas##*:}
  selector: {matchLabels: {app: ${svc_replicas%%:*}}}
  template:
    metadata: {labels: {app: ${svc_replicas%%:*}}}
    spec:
      containers:
        - name: dest
          image: $PY
          command: [python3, /code/pod.py]
          ports: [{name: https, containerPort: 8443}]
          readinessProbe: {tcpSocket: {port: https}, periodSeconds: 1}
          volumeMounts:
            - {name: code, mountPath: /code, readOnly: true}
            - {name: certs, mountPath: /certs, readOnly: true}
      volumes:
        - {name: code, configMap: {name: pod-code}}
        - {name: certs, secret: {secretName: ${svc_replicas%%:*}-cert}}
---
apiVersion: v1
kind: Service
metadata: {name: ${svc_replicas%%:*}, namespace: msh-75}
spec:
  selector: {app: ${svc_replicas%%:*}}
  ports: [{name: https, port: 443, targetPort: https}]
YAML
done
# The client runs in discovery: in mode none TLS is not intercepted and takes the L4 path (MSH-70), not the re-origination.
# The controller's MimicWorkload cache follows the API server within seconds (as in INJ-15), so the pod is created after.
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: client, namespace: msh-75}
spec: {deployment: client, mode: discovery}
YAML
sleep 5
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: msh-75}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: mimic-e2e-python:$TAG
          imagePullPolicy: Never
          command: [sleep, "3600"]
YAML
for d in cart cartbad client; do
  kubectl -n msh-75 rollout status deploy/$d --timeout=3m >/dev/null || fail "msh_75: $d did not roll out Ready"
done
msh_75_client=$(kubectl -n msh-75 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
msh_75_ips=$(kubectl -n msh-75 get pods -l app=cart -o jsonpath='{.items[*].status.podIP}')
[[ $(wc -w <<<"$msh_75_ips") == 3 ]] || fail "msh_75: cart does not have 3 pod IPs ($msh_75_ips)"
# msh_75_metric <series>: the value of a series of the sidecar of client, empty when absent.
msh_75_metric() { sidecar_metrics msh-75 "$msh_75_client" | awk -v n="$1" '!found && index($0, n " ") == 1 { print $2; found = 1 }'; }
msh_75_ready() {
  local metrics
  metrics=$(sidecar_metrics msh-75 "$msh_75_client") || return 1
  found -E '^mimic_tls_intermediate_expiry_timestamp_seconds [1-9]' <<<"$metrics" \
    && found -F 'mimic_mode{mode="discovery"} 1' <<<"$metrics" \
    && found -E '^mimic_mesh_view_endpoints 5$' <<<"$metrics"
}
for _ in $(seq 90); do msh_75_ready && break; sleep 1; done
msh_75_ready || fail "msh_75: the sidecar of client holds no intermediate, is not in discovery, or has no view with the 5 endpoints of cart and cartbad"
# Slow start (default 30 s, spec §7.9): the spread is checked once every endpoint is past the window.
sleep 31
cat > "$WORK/msh75-client.py" <<'PY'
# usage: client.py <host> <count>: GET https://<host>/a <count> times with the default trust of the app; prints
# "<status> <body or x-mimic-error> <times>" per distinct answer.
import collections
import sys
import urllib.error
import urllib.request

seen = collections.Counter()
for _ in range(int(sys.argv[2])):
    try:
        with urllib.request.urlopen("https://%s/a" % sys.argv[1], timeout=10) as r:
            seen[(r.status, r.read().decode().strip())] += 1
    except urllib.error.HTTPError as e:
        seen[(e.code, e.headers.get("x-mimic-error", ""))] += 1
for (status, what), times in sorted(seen.items()):
    print(status, what, times)
PY
# Copied through stdin: the image has no tar for `kubectl cp`.
kubectl -n msh-75 exec -i deploy/client -c app -- sh -c 'cat > /tmp/client.py' < "$WORK/msh75-client.py" || fail "msh_75: cannot copy the client script"
msh_75_good=$(kubectl -n msh-75 exec deploy/client -c app -- python3 /tmp/client.py cart.msh-75.svc 60) || fail "msh_75: the client script failed"
msh_75_pods=$(kubectl -n msh-75 get pods -l app=cart -o jsonpath='{.items[*].metadata.name}')
msh_75_total=0
for pod in $msh_75_pods; do
  # `grep -c` reads everything (no SIGPIPE) and exits 1 on no match, hence the `|| true`.
  served=$(kubectl -n msh-75 logs "$pod" -c dest | grep -c '^served /a' || true)
  (( served >= 5 )) || fail "msh_75: the pod $pod served $served of 60 requests (at least 5 expected)"
  msh_75_total=$((msh_75_total + served))
  answered=$(awk -v p="$pod" '$1 == 200 && $2 == p { n += $3 } END { print n + 0 }' <<<"$msh_75_good")
  (( answered == served )) || fail "msh_75: the client got $answered answers of $pod, the pod served $served"
done
(( msh_75_total == 60 )) || fail "msh_75: the pods served $msh_75_total requests, not 60 (client saw: $msh_75_good)"
msh_75_log=$(kubectl -n msh-75 logs "$msh_75_client" -c mimic-sidecar) || fail "msh_75: cannot read the logs of the sidecar of client"
for ip in $msh_75_ips; do
  lines=$(grep '"target":"access"' <<<"$msh_75_log" | grep '"tls":true' | grep '"backend":"msh-75/cart:443"' \
    | grep -c "\"upstream\":\"$ip:8443\"" || true)
  (( lines > 0 )) || fail "msh_75: no TLS access line with backend msh-75/cart:443 and upstream $ip:8443"
done
fallbacks=$(msh_75_metric mimic_mesh_fallbacks_total)
[[ -z $fallbacks || ${fallbacks%.*} == 0 ]] || fail "msh_75: ${fallbacks} fallbacks to the ClusterIP with 3 healthy pods"
# The pods of cartbad hold a certificate of an unknown CA: every request is a 503 of the sidecar, and no pod served any.
msh_75_bad=$(kubectl -n msh-75 exec deploy/client -c app -- python3 /tmp/client.py cartbad.msh-75.svc 20) || fail "msh_75: the client script failed for cartbad"
[[ $msh_75_bad == "503 connect-failed 20" ]] || fail "msh_75: cartbad was not answered 503 connect-failed 20 times: $msh_75_bad"
for pod in $(kubectl -n msh-75 get pods -l app=cartbad -o jsonpath='{.items[*].metadata.name}'); do
  served=$(kubectl -n msh-75 logs "$pod" -c dest | grep -c '^served' || true)
  (( served == 0 )) || fail "msh_75: the pod $pod of cartbad served $served requests with a certificate that does not verify"
done
msh_75_log=$(kubectl -n msh-75 logs "$msh_75_client" -c mimic-sidecar) || fail "msh_75: cannot read the logs of the sidecar of client"
verified=$(grep -c 'tls verification failed' <<<"$msh_75_log" || true)
(( verified > 0 )) || fail "msh_75: the sidecar did not log the failed verification"
kubectl delete namespace msh-75 --wait=false >/dev/null
MSH_75_CLEANUP=
echo "msh_75: 60 HTTPS requests reached the 3 pods (verified against the Service name, no fallback); a certificate of an unknown CA gave 503 and no pod served a request"

# --- Failure modes (#444, MSH-87) ---------------------------------------------------------------------------------------
# Objects of this section only: msh-87 (injected: pods, a Service of 3 replicas, and client, which calls it by name with a new
# connection per request). The controller is scaled to 0 and back (the same Deployment msh_41 scales; restored by the trap).
# Nothing else is scaled or deleted.
log "msh_87: calls keep working with both controller replicas away; a rolling restart of the callee under a steady client is counted (the M2 baseline) and leaves no error after it ended"
MSH_87_CLEANUP=1
ns_fresh msh-87 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: pods, namespace: msh-87}
spec:
  replicas: 3
  selector: {matchLabels: {app: pods}}
  template:
    metadata: {labels: {app: pods}}
    spec:
      containers:
        - name: app
          image: $PY
          command:
            - python3
            - -c
            - |
              import http.server, socket
              NAME = socket.gethostname().encode()
              class H(http.server.BaseHTTPRequestHandler):
                  def do_GET(self):
                      self.send_response(200)
                      self.send_header("Content-Length", str(len(NAME)))
                      self.end_headers()
                      self.wfile.write(NAME)
                  def log_message(self, *args):
                      pass
              class S(http.server.ThreadingHTTPServer):
                  allow_reuse_address = True
              S(("", 8080), H).serve_forever()
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /, port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: pods, namespace: msh-87}
spec:
  selector: {app: pods}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: msh-87}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
kubectl -n msh-87 rollout status deploy/pods --timeout=3m >/dev/null || fail "msh_87: pods did not roll out Ready"
kubectl -n msh-87 rollout status deploy/client --timeout=3m >/dev/null || fail "msh_87: client did not roll out Ready"
msh_87_client=$(kubectl -n msh-87 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
# msh_87_metric <series>: the value of a series of the sidecar of client, empty when absent.
msh_87_metric() { sidecar_metrics msh-87 "$msh_87_client" | awk -v n="$1" '!found && index($0, n " ") == 1 { print $2; found = 1 }'; }
msh_87_view() { [[ $(msh_87_metric mimic_mesh_view_endpoints) == 3 ]]; }
for _ in $(seq 60); do msh_87_view && break; sleep 1; done
msh_87_view || fail "msh_87: the sidecar of client never held a view with the 3 endpoints of pods"
# The client: one request per 100 ms, each on a new connection (so each is balanced), until /tmp/msh87.stop exists. A line
# `E <time> <what>` per request that did not get a 200; the last line is `N <requests> <errors>`.
cat > "$WORK/msh87-client.py" <<'PY'
import http.client
import os
import sys
import time

duration = float(sys.argv[1]) if len(sys.argv) > 1 else 0.0
began = time.time()
requests = errors = 0
while True:
    if duration and time.time() - began >= duration:
        break
    if not duration and os.path.exists("/tmp/msh87.stop"):
        break
    tick = time.time()
    requests += 1
    try:
        c = http.client.HTTPConnection("pods.msh-87.svc", 80, timeout=3)
        c.request("GET", "/")
        r = c.getresponse()
        r.read()
        c.close()
        if r.status != 200:
            raise OSError("status %d" % r.status)
    except Exception as e:
        errors += 1
        print("E %.3f %s" % (time.time(), type(e).__name__), flush=True)
    time.sleep(max(0.0, 0.1 - (time.time() - tick)))
print("N %d %d" % (requests, errors), flush=True)
PY
kubectl -n msh-87 exec -i "$msh_87_client" -c app -- python3 -c 'import sys; open("/tmp/msh87-client.py", "w").write(sys.stdin.read())' \
  < "$WORK/msh87-client.py" || fail "msh_87: cannot copy the client script"

# 1. Both controller replicas away: 20 s of calls, every one answered 200.
controller_replicas=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.replicas}')
# msh_87_pulls: the successful pulls (ok and not_modified) of the client's sidecar so far.
msh_87_pulls() {
  local ok not_modified
  ok=$(msh_87_metric 'mimic_mesh_view_pulls_total{result="ok"}')
  not_modified=$(msh_87_metric 'mimic_mesh_view_pulls_total{result="not_modified"}')
  ok=${ok:-0} not_modified=${not_modified:-0}
  echo $(( ${ok%.*} + ${not_modified%.*} ))
}
msh_87_before=$(msh_87_pulls)
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas=0 >/dev/null
kubectl -n "$NS" wait --for=delete pod -l app.kubernetes.io/name=mimic-controller --timeout=120s >/dev/null \
  || fail "msh_87: the controller pods did not go away"
msh_87_away=$(kubectl -n msh-87 exec "$msh_87_client" -c app -- python3 /tmp/msh87-client.py 20) \
  || fail "msh_87: the client failed with the controller away"
[[ $msh_87_away == N\ * ]] || fail "msh_87: $msh_87_away"
read -r _ msh_87_n msh_87_e <<<"$msh_87_away"
(( msh_87_n >= 100 && msh_87_e == 0 )) || fail "msh_87: with the controller away $msh_87_e of $msh_87_n calls failed"
msh_87_view || fail "msh_87: the view was lost with the controller away"
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="$controller_replicas" >/dev/null
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "msh_87: the controller did not come back"
# The sidecar pulled again once its successful pulls rose above the count taken before the outage.
msh_87_pulled() { (( $(msh_87_pulls) > msh_87_before )); }
for _ in $(seq 90); do msh_87_pulled && break; sleep 1; done
msh_87_pulled || fail "msh_87: the sidecar did not reach the controller again"

# 2. A rolling restart of the callee under the steady client.
kubectl -n msh-87 exec "$msh_87_client" -c app -- rm -f /tmp/msh87.stop
kubectl -n msh-87 exec "$msh_87_client" -c app -- python3 /tmp/msh87-client.py > "$WORK/msh87.out" &
msh_87_pid=$!
PIDS+=("$msh_87_pid")
sleep 5
kubectl -n msh-87 rollout restart deploy/pods >/dev/null
kubectl -n msh-87 rollout status deploy/pods --timeout=3m >/dev/null || fail "msh_87: pods did not roll out again"
msh_87_end=$(date +%s.%N)
sleep 12
kubectl -n msh-87 exec "$msh_87_client" -c app -- touch /tmp/msh87.stop || fail "msh_87: cannot stop the client"
wait "$msh_87_pid" || fail "msh_87: the client of the rollout failed"
msh_87_counts=$(awk -v end="$msh_87_end" '$1 == "E" { n++; if ($2 > end && $2 <= end + 10) late++ } $1 == "N" { total = $2 } END { print total + 0, n + 0, late + 0 }' "$WORK/msh87.out")
read -r msh_87_total msh_87_errors msh_87_late <<<"$msh_87_counts"
(( msh_87_total > 0 )) || fail "msh_87: the client of the rollout made no request"
echo "msh_87: rollout errors $msh_87_errors of $msh_87_total (the M2 baseline; $msh_87_late after the rollout ended)"
(( msh_87_late == 0 )) || fail "msh_87: the client saw $msh_87_late errors after the rollout ended"
kubectl delete namespace msh-87 --wait=false >/dev/null
MSH_87_CLEANUP=
echo "msh_87: calls were answered with both controller replicas away, and none failed after the rollout of the callee ended"

# --- Retries (#445, spec §12.22 RTY-21, RTY-22) ----------------------------------------------------------------------
# Objects of these sections only: the namespaces rty-21 and rty-22 (injected, privileged), each deleted at the end of its
# section and by the trap. Nothing outside them is changed. No sidecar writes a refusal yet (M5 will), so the refusing
# pods are not injected and put their own address in x-mimic-endpoint, as the spec says.
}

sec_retries() {
# RTY-21: a Service of 3 pods, one of them not injected and listening on no port while Ready. An injected client sends
# 300 requests, half GET and half POST with a body, each on a new connection (so each is balanced): every one is answered
# 200 (the sidecar skips the refusing pod and sends the request again, nothing was written), and the client's sidecar
# counts at least one connect_failed retry.
log "rty_21: one of three pods refusing connections, 300 GET and POST from an injected client all answered 200"
RTY_21_CLEANUP=1
ns_fresh rty-21 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
cat > "$WORK/rty21-pod.py" <<'PY'
import http.server
import socket

NAME = socket.gethostname().encode()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        self.send_response(200)
        self.send_header("Content-Length", str(len(NAME)))
        self.end_headers()
        self.wfile.write(NAME)

    do_GET = do_POST = answer

    def log_message(self, *args):
        pass


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True


Server(("", 8080), Handler).serve_forever()
PY
kubectl -n rty-21 create configmap pod --from-file=pod.py="$WORK/rty21-pod.py" >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: pods, namespace: rty-21}
spec:
  replicas: 2
  selector: {matchLabels: {app: pods}}
  template:
    metadata: {labels: {app: pods, svc: pods}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /, port: http}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: dead, namespace: rty-21}
spec:
  replicas: 1
  selector: {matchLabels: {app: dead}}
  template:
    metadata: {labels: {app: dead, svc: pods, mimic.platform.io/inject: disabled}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
          ports: [{name: http, containerPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: pods, namespace: rty-21}
spec:
  selector: {svc: pods}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rty-21}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in pods dead client; do
  kubectl -n rty-21 rollout status deploy/$d --timeout=3m >/dev/null || fail "rty_21: $d did not roll out Ready"
done
rty_21_client=$(kubectl -n rty-21 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
rty_21_dead=$(kubectl -n rty-21 get pods -l app=dead -o jsonpath='{.items[0].metadata.name}')
rty_21_view() { [[ $(rty_metric rty-21 "$rty_21_client" mimic_mesh_view_endpoints) == 3 ]]; }
for _ in $(seq 60); do rty_21_view && break; sleep 1; done
rty_21_view || fail "rty_21: the sidecar of client never held a view with the 3 endpoints of pods"
# Slow start (default 30 s, spec §7.9): the spread is checked once every endpoint is past the window.
sleep 31
cat > "$WORK/rty21-client.py" <<'PY'
import http.client

body = b"x" * 1024
names = {}
errors = 0
for i in range(300):
    method = "GET" if i % 2 == 0 else "POST"
    try:
        c = http.client.HTTPConnection("pods.rty-21.svc", 80, timeout=10)
        c.request(method, "/", body=body if method == "POST" else None)
        r = c.getresponse()
        data = r.read().decode()
        c.close()
        if r.status != 200:
            raise OSError("status %d" % r.status)
        names[data] = names.get(data, 0) + 1
    except Exception:
        errors += 1
print("errors", errors)
for name, n in sorted(names.items()):
    print("pod", name, n)
PY
kubectl -n rty-21 exec -i "$rty_21_client" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/rty21-client.py" || fail "rty_21: cannot copy the client script"
rty_21_out=$(kubectl -n rty-21 exec "$rty_21_client" -c app -- python3 /tmp/client.py) || fail "rty_21: the client script failed"
rty_21_errors=$(awk '$1 == "errors" { print $2 }' <<<"$rty_21_out")
[[ $rty_21_errors == 0 ]] || fail "rty_21: $rty_21_errors of 300 requests were not answered 200"
rty_21_answered=$(awk '$1 == "pod" { n += $3 } END { print n + 0 }' <<<"$rty_21_out")
(( rty_21_answered == 300 )) || fail "rty_21: $rty_21_answered of 300 requests were answered"
rty_21_by_dead=$(awk -v p="$rty_21_dead" '$1 == "pod" && $2 == p { n += $3 } END { print n + 0 }' <<<"$rty_21_out")
(( rty_21_by_dead == 0 )) || fail "rty_21: the pod that listens on no port answered $rty_21_by_dead requests"
rty_21_retried=$(rty_metric_sum rty-21 "$rty_21_client" mimic_mesh_retries_total 'reason="connect_failed"')
(( ${rty_21_retried%.*} >= 1 )) || fail "rty_21: the sidecar of client counted no connect_failed retry"
rty_21_seen=$(rty_metric_sum rty-21 "$rty_21_client" mimic_mesh_requests_total)
(( ${rty_21_seen%.*} >= 300 )) || fail "rty_21: the sidecar of client counted $rty_21_seen mesh requests, at least 300 expected"
kubectl delete namespace rty-21 --wait=false >/dev/null
RTY_21_CLEANUP=
echo "rty_21: 300 GET and POST were all answered 200 (error rate 0 %), the refusing pod answered none, ${rty_21_retried%.*} connect_failed retries were counted"

# RTY-39 (#518): the full chain. A Service of 3 injected pods, one whose app listens on 9090 while the Service sends to 8080
# (its readiness is a tcpSocket probe on 9090, so it is Ready). Its inbound sidecar answers 503 connect-failed with
# x-mimic-origin; the injected client's sidecar retries every request on another pod: 300 GET and POST, all 200, the
# client's sidecar counts an app_refused retry and the refusing pod's sidecar an inbound refusal.
log "rty_39: one of three injected pods whose app refuses the connection, 300 GET and POST all answered 200"
RTY_39_CLEANUP=1
ns_fresh rty-39 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
sed 's/("", 8080)/("", int(__import__("os").environ.get("APP_PORT", "8080")))/' "$WORK/rty21-pod.py" > "$WORK/rty32-pod.py"
kubectl -n rty-39 create configmap pod --from-file=pod.py="$WORK/rty32-pod.py" >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: pods, namespace: rty-39}
spec:
  replicas: 2
  selector: {matchLabels: {app: pods}}
  template:
    metadata: {labels: {app: pods, svc: pods}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /, port: http}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: refusing, namespace: rty-39}
spec:
  replicas: 1
  selector: {matchLabels: {app: refusing}}
  template:
    metadata: {labels: {app: refusing, svc: pods}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          env: [{name: APP_PORT, value: "9090"}]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: 9090}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
---
apiVersion: v1
kind: Service
metadata: {name: pods, namespace: rty-39}
spec:
  selector: {svc: pods}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rty-39}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in pods refusing client; do
  kubectl -n rty-39 rollout status deploy/$d --timeout=3m >/dev/null || fail "rty_39: $d did not roll out Ready"
done
rty_39_client=$(kubectl -n rty-39 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
rty_39_refusing=$(kubectl -n rty-39 get pods -l app=refusing -o jsonpath='{.items[0].metadata.name}')
rty_39_view() { [[ $(rty_metric rty-39 "$rty_39_client" mimic_mesh_view_endpoints) == 3 ]]; }
for _ in $(seq 60); do rty_39_view && break; sleep 1; done
rty_39_view || fail "rty_39: the sidecar of client never held a view with the 3 endpoints of pods"
# Slow start (default 30 s, spec §7.9): the spread is checked once every endpoint is past the window.
sleep 31
sed 's/pods\.rty-21\.svc/pods.rty-39.svc/' "$WORK/rty21-client.py" > "$WORK/rty32-client.py"
kubectl -n rty-39 exec -i "$rty_39_client" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/rty32-client.py" || fail "rty_39: cannot copy the client script"
rty_39_out=$(kubectl -n rty-39 exec "$rty_39_client" -c app -- python3 /tmp/client.py) || fail "rty_39: the client script failed"
rty_39_errors=$(awk '$1 == "errors" { print $2 }' <<<"$rty_39_out")
[[ $rty_39_errors == 0 ]] || fail "rty_39: $rty_39_errors of 300 requests were not answered 200"
rty_39_answered=$(awk '$1 == "pod" { n += $3 } END { print n + 0 }' <<<"$rty_39_out")
(( rty_39_answered == 300 )) || fail "rty_39: $rty_39_answered of 300 requests were answered"
rty_39_by_refusing=$(awk -v p="$rty_39_refusing" '$1 == "pod" && $2 == p { n += $3 } END { print n + 0 }' <<<"$rty_39_out")
(( rty_39_by_refusing == 0 )) || fail "rty_39: the pod whose app refuses answered $rty_39_by_refusing requests"
rty_39_retried=$(rty_metric_sum rty-39 "$rty_39_client" mimic_mesh_retries_total 'reason="app_refused"')
(( ${rty_39_retried%.*} >= 1 )) || fail "rty_39: the sidecar of client counted no app_refused retry"
rty_39_refused=$(rty_metric_sum rty-39 "$rty_39_refusing" mimic_mesh_inbound_refusals_total)
(( ${rty_39_refused%.*} >= 1 )) || fail "rty_39: the sidecar of the refusing pod counted no inbound refusal"
kubectl delete namespace rty-39 --wait=false >/dev/null
RTY_39_CLEANUP=
echo "rty_39: 300 GET and POST were all answered 200, ${rty_39_retried%.*} app_refused retries and ${rty_39_refused%.*} inbound refusals were counted"

# RTY-56 (#446): the set-up of RTY-21 (a Service of 3 pods, one not injected and listening on no port while Ready, an
# injected client). 100 GET are answered 200; a MimicConfig with retries: 0 on the Service is Accepted and, once the next
# view is applied, some GET give 503 x-mimic-error: connect-failed while mimic_mesh_retries_total does not move; deleting
# it brings the retries back within one view update: 100 GET are all answered 200 again.
log "rty_56: retries: 0 in a MimicConfig disables the retries within one view update, deleting it brings them back"
RTY_56_CLEANUP=1
ns_fresh rty-56 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n rty-56 create configmap pod --from-file=pod.py="$WORK/rty21-pod.py" >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: pods, namespace: rty-56}
spec:
  replicas: 2
  selector: {matchLabels: {app: pods}}
  template:
    metadata: {labels: {app: pods, svc: pods}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /, port: http}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: dead, namespace: rty-56}
spec:
  replicas: 1
  selector: {matchLabels: {app: dead}}
  template:
    metadata: {labels: {app: dead, svc: pods, mimic.platform.io/inject: disabled}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
          ports: [{name: http, containerPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: pods, namespace: rty-56}
spec:
  selector: {svc: pods}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rty-56}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in pods dead client; do
  kubectl -n rty-56 rollout status deploy/$d --timeout=3m >/dev/null || fail "rty_56: $d did not roll out Ready"
done
rty_56_client=$(kubectl -n rty-56 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
rty_56_view() { [[ $(rty_metric rty-56 "$rty_56_client" mimic_mesh_view_endpoints) == 3 ]]; }
for _ in $(seq 60); do rty_56_view && break; sleep 1; done
rty_56_view || fail "rty_56: the sidecar of client never held a view with the 3 endpoints of pods"
# Slow start (default 30 s, spec §7.9): every endpoint is past the window before the first request.
sleep 31
cat > "$WORK/rty56-client.py" <<'PY'
import http.client

counts = {}
for _ in range(100):
    try:
        c = http.client.HTTPConnection("pods.rty-56.svc", 80, timeout=10)
        c.request("GET", "/")
        r = c.getresponse()
        r.read()
        key = "%d %s" % (r.status, r.getheader("x-mimic-error") or "-")
        c.close()
    except Exception:
        key = "error -"
    counts[key] = counts.get(key, 0) + 1
for key, n in sorted(counts.items()):
    print("answer", key, n)
PY
kubectl -n rty-56 exec -i "$rty_56_client" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/rty56-client.py" || fail "rty_56: cannot copy the client script"
# rty_56_run <"status error"> <variable>: 100 GET from the client; the number of answers of that kind goes to the variable.
rty_56_run() {
  local out
  out=$(kubectl -n rty-56 exec "$rty_56_client" -c app -- python3 /tmp/client.py) || fail "rty_56: the client script failed"
  printf -v "$2" '%s' "$(awk -v k="answer $1 " 'index($0, k) == 1 { n += $NF } END { print n + 0 }' <<<"$out")"
}
rty_56_run "200 -" rty_56_ok
(( rty_56_ok == 100 )) || fail "rty_56: $rty_56_ok of 100 GET were answered 200 with the default retries"

rty_56_pulls() { local n; n=$(rty_metric_sum rty-56 "$rty_56_client" mimic_mesh_view_pulls_total 'result="ok"'); echo "${n%.*}"; }
rty_56_applied() { (( $(rty_56_pulls) > rty_56_before )); }
rty_56_before=$(rty_56_pulls)
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: no-retries, namespace: rty-56}
spec:
  targetRefs: [{group: "", kind: Service, name: pods}]
  retries: 0
YAML
rty_56_accepted() { [[ $(kubectl -n rty-56 get mimicconfig no-retries -o jsonpath='{.status.conditions[?(@.type=="Accepted")].status}') == True ]]; }
for _ in $(seq 30); do rty_56_accepted && break; sleep 1; done
rty_56_accepted || fail "rty_56: the MimicConfig with retries: 0 is not Accepted: True"
for _ in $(seq 30); do rty_56_applied && break; sleep 1; done
rty_56_applied || fail "rty_56: the sidecar of client pulled no new view within 30 s of the MimicConfig"
rty_56_retries=$(rty_metric_sum rty-56 "$rty_56_client" mimic_mesh_retries_total)
# A failed pod stays avoided for 5 s (avoid_failed_for): wait it out so this run can reach the refusing pod.
sleep 6
rty_56_run "503 connect-failed" rty_56_failed
(( rty_56_failed >= 1 )) || fail "rty_56: with retries: 0 no GET of 100 was answered 503 connect-failed"
rty_56_after=$(rty_metric_sum rty-56 "$rty_56_client" mimic_mesh_retries_total)
[[ $rty_56_after == "$rty_56_retries" ]] || fail "rty_56: mimic_mesh_retries_total moved from $rty_56_retries to $rty_56_after with retries: 0"

rty_56_before=$(rty_56_pulls)
kubectl -n rty-56 delete mimicconfig no-retries >/dev/null
for _ in $(seq 30); do rty_56_applied && break; sleep 1; done
rty_56_applied || fail "rty_56: the sidecar of client pulled no new view within 30 s of the deletion"
rty_56_run "200 -" rty_56_back
(( rty_56_back == 100 )) || fail "rty_56: $rty_56_back of 100 GET were answered 200 after the MimicConfig was deleted"
kubectl delete namespace rty-56 --wait=false >/dev/null
RTY_56_CLEANUP=
echo "rty_56: retries: 0 gave $rty_56_failed of 100 503 connect-failed and no retry, 100 of 100 were 200 before and after"

# RTY-22: tiers A -> B -> C. c-mesh and c-off (2 pods each, not injected) answer 503 x-mimic-error: overloaded with
# x-mimic-endpoint set to their own <pod IP>:8080, and count their requests. b-mesh (injected) forwards to c-mesh and b-off
# (injected, MimicConfig spec.mesh.enabled false) to c-off, both passing on C's status, fields and body. A calls each B 20
# times: through b-mesh A gets 503 without any x-mimic-* field, through b-off 503 with x-mimic-endpoint naming a c-off pod;
# A's sidecar counts no retry; each B app counts exactly 20; c-mesh more than 20 and at most 80 (b-mesh's sidecar retried),
# c-off exactly 20 (b-off's sidecar is not meshed). The counts come from the apps, GET /__count (not counted itself).
log "rty_22: a refusal is consumed by the hop that receives it: it never crosses a tier, with the mesh on or off at B"
RTY_22_CLEANUP=1
ns_fresh rty-22 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
cat > "$WORK/rty22-c.py" <<'PY'
# A pod of C: 503 overloaded naming itself, for every path but /__count.
import http.server
import os
import threading

ADDRESS = "%s:8080" % os.environ["POD_IP"]
LOCK = threading.Lock()
COUNT = 0


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        global COUNT
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        if self.path == "/__count":
            body = str(COUNT).encode()
            self.send_response(200)
        else:
            with LOCK:
                COUNT += 1
            body = b"busy"
            self.send_response(503)
            self.send_header("x-mimic-error", "overloaded")
            self.send_header("x-mimic-endpoint", ADDRESS)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = answer

    def log_message(self, *args):
        pass


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True


Server(("", 8080), Handler).serve_forever()
PY
cat > "$WORK/rty22-b.py" <<'PY'
# An app of B: forwards every request but /__count to UPSTREAM and passes on its status, fields and body.
import http.client
import http.server
import os
import threading

UPSTREAM = os.environ["UPSTREAM"]
SKIP = {"content-length", "transfer-encoding", "connection", "keep-alive", "date", "server"}
LOCK = threading.Lock()
COUNT = 0


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, fields, body):
        self.send_response(status)
        for name, value in fields:
            if name.lower() not in SKIP:
                self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def answer(self):
        global COUNT
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else None
        if self.path == "/__count":
            self.reply(200, [], str(COUNT).encode())
            return
        with LOCK:
            COUNT += 1
        try:
            c = http.client.HTTPConnection(UPSTREAM, 80, timeout=10)
            c.request(self.command, self.path, body=body)
            r = c.getresponse()
            data = r.read()
            c.close()
        except Exception:
            self.reply(502, [], b"upstream failed")
            return
        self.reply(r.status, r.getheaders(), data)

    do_GET = do_POST = answer

    def log_message(self, *args):
        pass


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True


Server(("", 8080), Handler).serve_forever()
PY
kubectl -n rty-22 create configmap apps --from-file=c.py="$WORK/rty22-c.py" --from-file=b.py="$WORK/rty22-b.py" >/dev/null
# rty_22_tier <name> <app file> <inject label> <upstream>: the Deployment and the Service of a tier.
rty_22_tier() {
  local env="[]" replicas
  if [[ $2 == c.py ]]; then
    env='[{name: POD_IP, valueFrom: {fieldRef: {fieldPath: status.podIP}}}]'
    replicas=2
  else
    env="[{name: UPSTREAM, value: \"$4\"}]"
    replicas=1
  fi
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: rty-22}
spec:
  replicas: $replicas
  selector: {matchLabels: {app: $1}}
  template:
    metadata: {labels: {app: $1, $3}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/$2]
          env: $env
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /__count, port: http}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: apps}}]
---
apiVersion: v1
kind: Service
metadata: {name: $1, namespace: rty-22}
spec:
  selector: {app: $1}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
}
# b-off's sidecar gets a view of "mesh": false from this MimicConfig, applied before its pod exists.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: b-off, namespace: rty-22}
spec:
  targetRefs: [{group: apps, kind: Deployment, name: b-off}]
  mesh: {enabled: false}
YAML
rty_22_tier c-mesh c.py "mimic.platform.io/inject: disabled" ""
rty_22_tier c-off c.py "mimic.platform.io/inject: disabled" ""
rty_22_tier b-mesh b.py "mimic.platform.io/inject: enabled" c-mesh.rty-22.svc
rty_22_tier b-off b.py "mimic.platform.io/inject: enabled" c-off.rty-22.svc
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: a, namespace: rty-22}
spec:
  replicas: 1
  selector: {matchLabels: {app: a}}
  template:
    metadata: {labels: {app: a}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in c-mesh c-off b-mesh b-off a; do
  kubectl -n rty-22 rollout status deploy/$d --timeout=3m >/dev/null || fail "rty_22: $d did not roll out Ready"
done
rty_22_a=$(kubectl -n rty-22 get pods -l app=a -o jsonpath='{.items[0].metadata.name}')
rty_22_bmesh=$(kubectl -n rty-22 get pods -l app=b-mesh -o jsonpath='{.items[0].metadata.name}')
rty_22_boff=$(kubectl -n rty-22 get pods -l app=b-off -o jsonpath='{.items[0].metadata.name}')
rty_22_coff_addrs=$(kubectl -n rty-22 get pods -l app=c-off -o jsonpath='{range .items[*]}{.status.podIP}:8080 {end}')
[[ $(wc -w <<<"$rty_22_coff_addrs") == 2 ]] || fail "rty_22: c-off does not have 2 pod IPs"
# The sidecars of A, b-mesh and b-off hold a view of the 6 endpoints of the namespace (under format 2, spec §7.13 /
# MTL-38, a mesh: false view keeps services for mTLS while routing and header stripping are disabled), after at least one pull.
rty_22_views() {
  [[ $(rty_metric rty-22 "$rty_22_a" mimic_mesh_view_endpoints) == 6 ]] || return 1
  [[ $(rty_metric rty-22 "$rty_22_bmesh" mimic_mesh_view_endpoints) == 6 ]] || return 1
  [[ $(rty_metric rty-22 "$rty_22_boff" mimic_mesh_view_endpoints) == 6 ]] || return 1
  (( $(rty_metric_sum rty-22 "$rty_22_boff" mimic_mesh_view_pulls_total 'result="ok"' | cut -d. -f1) >= 1 ))
}
for _ in $(seq 90); do rty_22_views && break; sleep 1; done
rty_22_views || fail "rty_22: the sidecars do not hold the expected views (A, b-mesh and b-off 6 endpoints, b-off pulled once)"
cat > "$WORK/rty22-client.py" <<'PY'
import http.client
import sys

for i in range(20):
    c = http.client.HTTPConnection(sys.argv[1], 80, timeout=15)
    c.request("POST", "/p", body=b"y" * 200)
    r = c.getresponse()
    r.read()
    c.close()
    fields = sorted(k.lower() for k, _ in r.getheaders() if k.lower().startswith("x-mimic-"))
    print(r.status, ",".join(fields) or "-", r.getheader("x-mimic-endpoint") or "-")
PY
kubectl -n rty-22 exec -i "$rty_22_a" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/rty22-client.py" || fail "rty_22: cannot copy the client script"
rty_22_mesh_out=$(kubectl -n rty-22 exec "$rty_22_a" -c app -- python3 /tmp/client.py b-mesh.rty-22.svc) || fail "rty_22: the client script failed for b-mesh"
rty_22_off_out=$(kubectl -n rty-22 exec "$rty_22_a" -c app -- python3 /tmp/client.py b-off.rty-22.svc) || fail "rty_22: the client script failed for b-off"
[[ $(wc -l <<<"$rty_22_mesh_out") == 20 ]] || fail "rty_22: the client got $(wc -l <<<"$rty_22_mesh_out") answers through b-mesh, not 20"
[[ $(wc -l <<<"$rty_22_off_out") == 20 ]] || fail "rty_22: the client got $(wc -l <<<"$rty_22_off_out") answers through b-off, not 20"
rty_22_bad=$(awk '$1 != 503 || $2 != "-" || $3 != "-" { n++ } END { print n + 0 }' <<<"$rty_22_mesh_out")
(( rty_22_bad == 0 )) || fail "rty_22: $rty_22_bad of 20 answers through b-mesh were not a bare 503 without x-mimic-* fields"
rty_22_bad=$(awk -v ips="$rty_22_coff_addrs" '$1 != 503 || $2 != "x-mimic-endpoint,x-mimic-error" || index(" " ips, " " $3 " ") == 0 { n++ } END { print n + 0 }' <<<"$rty_22_off_out")
(( rty_22_bad == 0 )) || fail "rty_22: $rty_22_bad of 20 answers through b-off were not a 503 with x-mimic-error and x-mimic-endpoint naming a c-off pod"
for backend in b-mesh b-off; do
  retried=$(rty_metric_sum rty-22 "$rty_22_a" mimic_mesh_retries_total "backend=\"rty-22/$backend:80\"")
  (( ${retried%.*} == 0 )) || fail "rty_22: the sidecar of A counted ${retried%.*} retries for $backend"
  attempts=$(rty_metric_sum rty-22 "$rty_22_a" mimic_mesh_attempts_total "backend=\"rty-22/$backend:80\"")
  (( ${attempts%.*} == 20 )) || fail "rty_22: the sidecar of A counted ${attempts%.*} tries for $backend, 20 expected (the metrics are not read)"
done
for tier in b-mesh b-off; do
  n=$(rty_count rty-22 $tier) || fail "rty_22: cannot read the count of $tier"
  (( n == 20 )) || fail "rty_22: the app $tier counted $n requests, 20 expected"
done
rty_22_cmesh=$(rty_count rty-22 c-mesh) || fail "rty_22: cannot read the count of c-mesh"
(( rty_22_cmesh > 20 && rty_22_cmesh <= 80 )) || fail "rty_22: c-mesh counted $rty_22_cmesh requests, more than 20 and at most 80 expected"
rty_22_coff=$(rty_count rty-22 c-off) || fail "rty_22: cannot read the count of c-off"
(( rty_22_coff == 20 )) || fail "rty_22: c-off counted $rty_22_coff requests, exactly 20 expected"
kubectl delete namespace rty-22 --wait=false >/dev/null
RTY_22_CLEANUP=
echo "rty_22: through b-mesh A got a bare 503 (c-mesh counted $rty_22_cmesh tries for 20 requests), through b-off a 503 naming a c-off pod (c-off counted 20), A retried nothing, each B app counted 20"

# --- HTTPRoute status and the view (#447, spec §12.23 RTE-21, RTE-22, RTE-23) ------------------------------------------------
# Objects of this section only: rte-21 (injected: client, which calls; web, a Service that routes name as parent; v1 and v2,
# its backends; pods, a Service of 3 replicas) and rte-21-b (ext, a Service that needs a ReferenceGrant). The Gateway API
# CRDs are the pinned manifest msh_28 downloaded and checked ($WORK/gateway-standard.yaml); a cluster that has them keeps
# them, one that has not gets them here and loses them at the end. RTE-23 deletes and installs them again while the mesh runs.
}

sec_gateway_routes() {
log "rte_21: an HTTPRoute gets its status and is in the view; an unsupported route, a cross-namespace backend and another controller's entry; the CRDs removed and installed again"
ensure_gateway_crds
[[ -s $WORK/gateway-standard.yaml ]] || fail "rte_21: the pinned Gateway API manifest of msh_28 is missing"
RTE_21_CLEANUP=1
if [[ -z $(kubectl get crd httproutes.gateway.networking.k8s.io -o name 2>/dev/null || true) ]]; then RTE_21_CRDS=1; fi
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established crd/httproutes.gateway.networking.k8s.io crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
ns_fresh rte-21 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh rte-21-b
rte_21_app() { # rte_21_app <namespace> <name> <replicas>: a Deployment answering on 8080 and its Service on 80
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $2, namespace: $1}
spec:
  replicas: $3
  selector: {matchLabels: {app: $2}}
  template:
    metadata: {labels: {app: $2}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -m, http.server, "8080"]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: $2, namespace: $1}
spec:
  selector: {app: $2}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
}
rte_21_app rte-21 web 1
rte_21_app rte-21 v1 1
rte_21_app rte-21 v2 1
rte_21_app rte-21 pods 3
rte_21_app rte-21-b ext 1
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rte-21}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for dep in web v1 v2 pods client; do kubectl -n rte-21 rollout status deploy/$dep --timeout=3m >/dev/null || fail "rte_21: $dep did not roll out Ready"; done
kubectl -n rte-21-b rollout status deploy/ext --timeout=3m >/dev/null || fail "rte_21: ext did not roll out Ready"
# rte_21_until <timeout seconds> <description> <command...>: polls the command once a second.
rte_21_until() { e2e_until rte_21 "$@"; }
admin_forward
# rte_21_gauge: the value of mimic_mesh_gateway_api_present on the controller replica behind the admin port-forward.
rte_21_gauge() { curl -fs localhost:18081/metrics | awk 'index($0, "mimic_mesh_gateway_api_present ") == 1 { print $2 }'; }
gateway_present() { [[ $(rte_21_gauge) == 1 ]]; }
rte_21_until 60 "the controller did not report mimic_mesh_gateway_api_present 1 after the CRDs were installed" gateway_present
# rte_21_cond <route> <condition type> <field>: a field of a condition of mimic's status entry of a route, empty when absent.
rte_21_cond() {
  kubectl -n rte-21 get httproute "$1" -o json 2>/dev/null | jq -r --arg t "$2" --arg f "$3" \
    '[.status.parents[]? | select(.controllerName == "mimic.platform.io/mesh")][0] | .conditions[]? | select(.type == $t) | .[$f]' || true
}
rte_21_is() { [[ $(rte_21_cond "$1" "$2" "$3") == "$4" ]]; }
# The view the controller serves to client, the one its sidecar writes to state/mesh.json.
rte_21_client=$(kubectl -n rte-21 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
rte_21_token=$(kubectl -n rte-21 create token default --audience mimic.platform.io \
  --bound-object-kind Pod --bound-object-name "$rte_21_client" --duration 30m) || fail "rte_21: cannot create a token"
secret_key 'ca\.crt' | base64 -d > "$WORK/webhook-ca-rte.crt"
kubectl -n "$NS" port-forward svc/$RELEASE-controller 18446:8444 >/dev/null 2>&1 &
PIDS+=("$!")
rte_21_fetch() {
  [[ $(curl -s -o "$WORK/rte.json" -w '%{http_code}' --max-time 45 --cacert "$WORK/webhook-ca-rte.crt" \
    --resolve "$RELEASE-controller.$NS.svc:18446:127.0.0.1" -H "Authorization: Bearer $rte_21_token" \
    "https://$RELEASE-controller.$NS.svc:18446/v1/workloads/client/mesh?format=1" || true) == 200 ]]
}
# rte_21_view <jq filter>: true when the filter is true on the current view of client.
rte_21_view() { rte_21_fetch && jq -e "$1" "$WORK/rte.json" >/dev/null; }
rte_21_has_route() { rte_21_view '[.services["rte-21/web"].routes[]?.name] | index("rte-21/'"$1"'") != null'; }
rte_21_no_route() { rte_21_fetch && ! rte_21_view '[.services["rte-21/web"].routes[]?.name] | index("rte-21/'"$1"'") != null'; }
rte_21_has_service() { rte_21_view '.services | has("'"$1"'")'; }

# RTE-21: a route with two weighted backends.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: split, namespace: rte-21}
spec:
  parentRefs: [{group: "", kind: Service, name: web, port: 80}]
  rules:
    - backendRefs:
        - {name: v1, port: 80, weight: 3}
        - {name: v2, port: 80, weight: 1}
YAML
split_generation=$(kubectl -n rte-21 get httproute split -o jsonpath='{.metadata.generation}')
rte_21_until 10 "split has no Accepted True within 10 s" rte_21_is split Accepted status True
rte_21_until 10 "split has no ResolvedRefs True within 10 s" rte_21_is split ResolvedRefs status True
[[ $(kubectl -n rte-21 get httproute split -o json | jq -r '[.status.parents[] | select(.controllerName == "mimic.platform.io/mesh")] | length') == 1 ]] \
  || fail "rte_21: split has not exactly one status entry of mimic.platform.io/mesh"
for cond in Accepted ResolvedRefs; do
  [[ $(kubectl -n rte-21 get httproute split -o json | jq -r --arg t $cond \
    '[.status.parents[] | select(.controllerName == "mimic.platform.io/mesh")][0].conditions[] | select(.type == $t) | .observedGeneration') == "$split_generation" ]] \
    || fail "rte_21: the $cond condition of split does not carry the generation $split_generation"
done
rte_21_until 30 "the view of client does not hold split with both backends" rte_21_view \
  '[.services["rte-21/web"].routes[]? | select(.name == "rte-21/split") | .rules[0].backends | map(.service)] == [["rte-21/v1", "rte-21/v2"]]'
rte_21_has_service rte-21/v1 || fail "rte_21: the view of client lacks the Service v1"
rte_21_has_service rte-21/v2 || fail "rte_21: the view of client lacks the Service v2"
# Two replicas, converged: nobody writes the status again.
rte_21_rv=$(kubectl -n rte-21 get httproute split -o jsonpath='{.metadata.resourceVersion}')
sleep 10
[[ $(kubectl -n rte-21 get httproute split -o jsonpath='{.metadata.resourceVersion}') == "$rte_21_rv" ]] \
  || fail "rte_21: the resourceVersion of split changed over 10 s once converged"

# RTE-22: URLRewrite is refused, an entry of another controller stays.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: rewrite, namespace: rte-21}
spec:
  parentRefs: [{group: "", kind: Service, name: web, port: 80}]
  rules:
    - filters:
        - type: URLRewrite
          urlRewrite: {path: {type: ReplaceFullPath, replaceFullPath: /other}}
      backendRefs: [{name: v1, port: 80}]
YAML
kubectl -n rte-21 patch httproute rewrite --subresource=status --type=merge -p '{"status":{"parents":[{
  "parentRef":{"group":"","kind":"Service","name":"web","port":80},"controllerName":"example.com/other",
  "conditions":[{"type":"Accepted","status":"True","reason":"Accepted","message":"kept","lastTransitionTime":"2026-01-01T00:00:00Z"}]}]}}' >/dev/null \
  || fail "rte_21: cannot patch the status of rewrite"
rte_21_until 15 "rewrite has no Accepted False within 15 s" rte_21_is rewrite Accepted status False
[[ $(rte_21_cond rewrite Accepted reason) == UnsupportedValue ]] || fail "rte_21: rewrite is not Accepted False UnsupportedValue"
[[ $(rte_21_cond rewrite Accepted message) == *'rules[0].filters[0].type'* ]] \
  || fail "rte_21: the message of rewrite does not name rules[0].filters[0].type: $(rte_21_cond rewrite Accepted message)"
rte_21_no_route rewrite || fail "rte_21: the view of client holds the unsupported route rewrite"
[[ $(kubectl -n rte-21 get httproute rewrite -o json | jq -r '[.status.parents[] | select(.controllerName == "example.com/other")] | length') == 1 ]] \
  || fail "rte_21: the status entry of example.com/other was removed from rewrite"
[[ $(kubectl -n rte-21 get httproute rewrite -o json | jq -r '[.status.parents[] | select(.controllerName == "example.com/other")][0].conditions[0].message') == kept ]] \
  || fail "rte_21: the status entry of example.com/other was changed"

# RTE-22: a backend of another namespace needs a ReferenceGrant from HTTPRoute.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cross, namespace: rte-21}
spec:
  parentRefs: [{group: "", kind: Service, name: web, port: 80}]
  rules:
    - backendRefs: [{name: ext, namespace: rte-21-b, port: 80}]
YAML
rte_21_until 15 "cross has no ResolvedRefs False within 15 s" rte_21_is cross ResolvedRefs status False
[[ $(rte_21_cond cross ResolvedRefs reason) == RefNotPermitted ]] || fail "rte_21: cross is not ResolvedRefs False RefNotPermitted without a ReferenceGrant"
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: allow-routes, namespace: rte-21-b}
spec:
  from: [{group: gateway.networking.k8s.io, kind: HTTPRoute, namespace: rte-21}]
  to: [{group: "", kind: Service}]
YAML
rte_21_until 30 "cross has no ResolvedRefs True with the ReferenceGrant" rte_21_is cross ResolvedRefs status True
rte_21_until 30 "the view of client lacks the backend ext with the ReferenceGrant" rte_21_has_service rte-21-b/ext
kubectl -n rte-21-b delete referencegrant allow-routes >/dev/null
rte_21_until 30 "cross is not ResolvedRefs False RefNotPermitted after the ReferenceGrant was deleted" rte_21_is cross ResolvedRefs reason RefNotPermitted
no_ext() { rte_21_fetch && ! rte_21_has_service rte-21-b/ext; }
rte_21_until 30 "the view of client kept the backend ext after the ReferenceGrant was deleted" no_ext

# RTE-23: the CRDs deleted while the mesh runs; calls still work, balanced over the pods; installed again.
rte_21_logs() { kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --tail=-1 2>/dev/null | grep -c "$1" || true; }
rte_21_missing_before=$(rte_21_logs 'gateway api crds missing')
# The instances go first (a CRD with instances waits for its customresourcecleanup finalizer), then the CRDs, with a bound
# that has margin. On a timeout the stuck CRDs and what is left of their instances are printed, so the failure says why.
rte_21_crds=$(kubectl get crd -o name | grep -E '\.gateway\.networking\.k8s\.io$' || true)
for crd in $rte_21_crds; do
  kubectl delete "${crd#*/}" --all --all-namespaces --ignore-not-found --wait=true --timeout=60s >/dev/null 2>&1 || true
done
if ! kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --timeout=240s >/dev/null; then
  for crd in $rte_21_crds; do
    kubectl get "$crd" -o jsonpath='{.metadata.name}{" deletionTimestamp="}{.metadata.deletionTimestamp}{" finalizers="}{.metadata.finalizers}{"\n"}{.status.conditions}{"\n"}' >&2 2>&1 || true
    kubectl get "${crd#*/}" --all-namespaces -o custom-columns=NS:.metadata.namespace,NAME:.metadata.name,FINALIZERS:.metadata.finalizers >&2 2>&1 || true
  done
  fail "rte_21: cannot delete the Gateway API CRDs"
fi
gateway_absent() { [[ $(rte_21_gauge) == 0 ]]; }
rte_21_until 40 "the controller did not report mimic_mesh_gateway_api_present 0 within 40 s" gateway_absent
(( $(rte_21_logs 'gateway api crds missing') > rte_21_missing_before )) || fail "rte_21: the controller did not log gateway api crds missing"
kubectl -n rte-21 exec deploy/client -c app -- python3 -c '
import urllib.request
for _ in range(100):
    r = urllib.request.urlopen("http://pods.rte-21.svc/", timeout=10)
    assert r.status == 200, r.status
    r.read()
' || fail "rte_21: the 100 requests to pods did not all get a 200 without the Gateway API CRDs"
# rte_21_reached: the number of endpoints of pods the sidecar of client counted a request for, and the total.
rte_21_series=$(sidecar_metrics rte-21 "$rte_21_client" | awk 'index($0, "mimic_mesh_endpoint_requests_total{") == 1 && index($0, "backend=\"rte-21/pods:80\"") { n++; total += $2 } END { print n + 0, total + 0 }')
read -r rte_21_endpoints rte_21_total <<<"$rte_21_series"
(( rte_21_endpoints > 1 )) || fail "rte_21: the 100 requests reached $rte_21_endpoints endpoint of pods, more than one expected"
(( rte_21_total >= 100 )) || fail "rte_21: the sidecar counted $rte_21_total requests for pods, at least 100 expected"
rte_21_found_before=$(rte_21_logs 'gateway api crds found')
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established crd/httproutes.gateway.networking.k8s.io crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
rte_21_until 40 "the controller did not report mimic_mesh_gateway_api_present 1 within 40 s of the new CRDs" gateway_present
(( $(rte_21_logs 'gateway api crds found') > rte_21_found_before )) || fail "rte_21: the controller did not log gateway api crds found"
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: after, namespace: rte-21}
spec:
  parentRefs: [{group: "", kind: Service, name: web, port: 80}]
  rules:
    - backendRefs: [{name: v1, port: 80}]
YAML
rte_21_until 30 "after, created once the CRDs were back, has no Accepted True" rte_21_is after Accepted status True
kubectl delete namespace rte-21 rte-21-b --wait=false >/dev/null
[[ -z ${RTE_21_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null
RTE_21_CLEANUP=
RTE_21_CRDS=
echo "rte_21: split got its status and is in the view, rewrite is UnsupportedValue and absent, cross follows its ReferenceGrant, another controller's entry stays; without the CRDs $rte_21_total requests reached $rte_21_endpoints pods and the CRDs back give a status"

# --- Canary by an HTTPRoute (#448, spec §12.23 RTE-55, RTE-56) ----------------------------------------------------------------
# Objects of this section only: rte-55 (injected: client, which calls; cart, a Service over the pods of cart-v1 and cart-v2,
# which answer their own name). The Gateway API CRDs are the pinned manifest msh_28 downloaded ($WORK/gateway-standard.yaml);
# rte_21 removed them when it had installed them, so they are installed here again and removed at the end on the same terms.
log "rte_55: a canary by an HTTPRoute (90/10, shifted to 0/100, a header match, deleted) and the no-route answer"
[[ -s $WORK/gateway-standard.yaml ]] || fail "rte_55: the pinned Gateway API manifest of msh_28 is missing"
RTE_55_CLEANUP=1
# rte_21 deleted the CRDs without waiting: let a deletion in progress end before installing them again.
for _ in $(seq 60); do
  [[ -n $(kubectl get crd httproutes.gateway.networking.k8s.io -o jsonpath='{.metadata.deletionTimestamp}' 2>/dev/null || true) ]] || break
  sleep 1
done
if [[ -z $(kubectl get crd httproutes.gateway.networking.k8s.io -o name 2>/dev/null || true) ]]; then RTE_55_CRDS=1; fi
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established crd/httproutes.gateway.networking.k8s.io crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
ns_fresh rte-55 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
rte_55_app() { # rte_55_app <name> <version label>: a Deployment answering its own name on 8080, behind Service cart and its own Service
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: rte-55}
spec:
  replicas: 1
  selector: {matchLabels: {app: cart, version: $2}}
  template:
    metadata: {labels: {app: cart, version: $2}}
    spec:
      containers:
        - name: app
          image: $PY
          env: [{name: NAME, value: $1}]
          command: [python3, -c]
          args:
            - |
              import http.server, os
              class H(http.server.BaseHTTPRequestHandler):
                  def do_GET(self):
                      body = os.environ["NAME"].encode()
                      self.send_response(200)
                      self.send_header("content-length", str(len(body)))
                      self.end_headers()
                      self.wfile.write(body)
                  def log_message(self, *args):
                      pass
              http.server.ThreadingHTTPServer(("", 8080), H).serve_forever()
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: v1
kind: Service
metadata: {name: $1, namespace: rte-55}
spec:
  selector: {app: cart, version: $2}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
}
rte_55_app cart-v1 v1
rte_55_app cart-v2 v2
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Service
metadata: {name: cart, namespace: rte-55}
spec:
  selector: {app: cart}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rte-55}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for dep in cart-v1 cart-v2 client; do kubectl -n rte-55 rollout status deploy/$dep --timeout=3m >/dev/null || fail "rte_55: $dep did not roll out Ready"; done
# rte_55_until <timeout seconds> <description> <command...>: polls the command once a second.
rte_55_until() { e2e_until rte_55 "$@"; }
admin_forward
rte_55_until 60 "the controller did not report mimic_mesh_gateway_api_present 1 after the CRDs were installed" gateway_present
rte_55_client=$(kubectl -n rte-55 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
# rte_55_calls <count> <path> <x-canary value or empty>: "<cart-v1> <cart-v2> <others>", the answers of count requests from client to cart.
rte_55_calls() {
  kubectl -n rte-55 exec deploy/client -c app -- python3 -c '
import collections, sys, urllib.error, urllib.request
count, path, canary = int(sys.argv[1]), sys.argv[2], sys.argv[3]
seen = collections.Counter()
for _ in range(count):
    request = urllib.request.Request("http://cart.rte-55.svc" + path)
    if canary:
        request.add_header("x-canary", canary)
    try:
        seen[urllib.request.urlopen(request, timeout=10).read().decode()] += 1
    except urllib.error.HTTPError as error:
        seen["http%d" % error.code] += 1
print(seen["cart-v1"], seen["cart-v2"], sum(seen.values()) - seen["cart-v1"] - seen["cart-v2"])
' "$@"
}
# rte_55_only <version> <x-canary value or empty> <path>: true when 20 requests in a row were all answered by the version.
rte_55_only() {
  local want=$1 got
  got=$(rte_55_calls 20 "$3" "$2") || return 1
  if [[ $want == cart-v1 ]]; then [[ $got == "20 0 0" ]]; else [[ $got == "0 20 0" ]]; fi
}
# rte_55_both: true when 60 requests reached both versions.
rte_55_both() {
  local got v1 v2 other
  got=$(rte_55_calls 60 / "") || return 1
  read -r v1 v2 other <<<"$got"
  (( v1 > 0 && v2 > 0 && other == 0 ))
}
# rte_55_access <jq boolean>: the number of access lines of the sidecar of client for which the boolean holds.
rte_55_access() {
  kubectl -n rte-55 logs "$rte_55_client" -c mimic-sidecar 2>/dev/null \
    | jq -R -r "fromjson? | select(.target == \"access\" and ($1)) | 1" | wc -l | tr -d ' '
}
rte_55_access_is() { [[ $(rte_55_access "$1") -ge 1 ]]; }

# RTE-55: 90/10, then 0/100 within one view update, a header match, the route deleted.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cart-canary, namespace: rte-55}
spec:
  parentRefs: [{group: "", kind: Service, name: cart, port: 80}]
  rules:
    - backendRefs:
        - {name: cart-v1, port: 80, weight: 90}
        - {name: cart-v2, port: 80, weight: 10}
YAML
# Until the sidecar holds the route a request is balanced over the Service's pods (about 50/50): wait for the first view with it.
rte_55_weighted() { local got; got=$(rte_55_calls 60 / "") || return 1; read -r v1 v2 _ <<<"$got"; (( v2 <= 15 && v1 > 0 )); }
rte_55_until 60 "the requests to cart were not weighted 90/10 within 60 s of the route" rte_55_weighted
rte_55_counts=$(rte_55_calls 1000 / "") || fail "rte_55: the 1000 requests to cart failed"
read -r rte_55_v1 rte_55_v2 rte_55_other <<<"$rte_55_counts"
(( rte_55_other == 0 )) || fail "rte_55: $rte_55_other of the 1000 requests were not answered by a version"
(( rte_55_v2 >= 50 && rte_55_v2 <= 150 )) || fail "rte_55: cart-v2 served $rte_55_v2 of 1000 requests with weights 90/10, 100 +- 50 expected"
echo "rte_55: 90/10 gave cart-v1 $rte_55_v1 and cart-v2 $rte_55_v2 of 1000"

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cart-canary, namespace: rte-55}
spec:
  parentRefs: [{group: "", kind: Service, name: cart, port: 80}]
  rules:
    - backendRefs:
        - {name: cart-v1, port: 80, weight: 0}
        - {name: cart-v2, port: 80, weight: 100}
YAML
# The shift lands with one view update: 20 requests in a row on cart-v2 are likely only after it (0.1^20 before).
rte_55_until 60 "the requests to cart did not all go to cart-v2 within 60 s of the route at 0/100" rte_55_only cart-v2 "" /
rte_55_counts=$(rte_55_calls 100 / "") || fail "rte_55: the 100 requests to cart at 0/100 failed"
[[ $rte_55_counts == "0 100 0" ]] || fail "rte_55: 100 requests at 0/100 gave '$rte_55_counts' (cart-v1 cart-v2 others), 0 100 0 expected"

# A header rule: x-canary: 1 goes to cart-v2, the rest to cart-v1.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cart-canary, namespace: rte-55}
spec:
  parentRefs: [{group: "", kind: Service, name: cart, port: 80}]
  rules:
    - matches: [{headers: [{type: Exact, name: x-canary, value: "1"}]}]
      backendRefs: [{name: cart-v2, port: 80}]
    - backendRefs: [{name: cart-v1, port: 80}]
YAML
rte_55_until 60 "the requests to cart without x-canary did not all go to cart-v1 within 60 s of the header rule" rte_55_only cart-v1 "" /
rte_55_counts=$(rte_55_calls 100 / 1) || fail "rte_55: the 100 requests with x-canary failed"
[[ $rte_55_counts == "0 100 0" ]] || fail "rte_55: 100 requests with x-canary: 1 gave '$rte_55_counts', 0 100 0 expected"
rte_55_counts=$(rte_55_calls 100 / "") || fail "rte_55: the 100 requests without x-canary failed"
[[ $rte_55_counts == "100 0 0" ]] || fail "rte_55: 100 requests without x-canary gave '$rte_55_counts', 100 0 0 expected"
rte_55_counts=$(rte_55_calls 20 / 2) || fail "rte_55: the 20 requests with x-canary: 2 failed"
[[ $rte_55_counts == "20 0 0" ]] || fail "rte_55: 20 requests with x-canary: 2 gave '$rte_55_counts', 20 0 0 expected"

# RTE-56: a route with one Exact rule; what it does not match is answered 404 no-route by the sidecar.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cart-canary, namespace: rte-55}
spec:
  parentRefs: [{group: "", kind: Service, name: cart, port: 80}]
  rules:
    - matches: [{path: {type: Exact, value: /cart}}]
      backendRefs: [{name: cart-v1, port: 80}]
YAML
rte_55_error() { # the x-mimic-error and the status of a request to /other
  kubectl -n rte-55 exec deploy/client -c app -- python3 -c '
import urllib.error, urllib.request
try:
    urllib.request.urlopen("http://cart.rte-55.svc/other", timeout=10)
    print("200")
except urllib.error.HTTPError as error:
    print(error.code, error.headers.get("x-mimic-error"))
'
}
rte_55_is_no_route() { [[ $(rte_55_error) == "404 no-route" ]]; }
rte_55_until 60 "a request to /other was not answered 404 no-route within 60 s of the Exact rule" rte_55_is_no_route
rte_55_counts=$(rte_55_calls 1 /cart "") || fail "rte_55: the request to /cart failed"
[[ $rte_55_counts == "1 0 0" ]] || fail "rte_55: a request to /cart gave '$rte_55_counts', 1 0 0 expected"
rte_55_until 10 "no access line of client holds GET /other 404 without route, backend and upstream" rte_55_access_is \
  '.direction == "outbound" and .path == "/other" and .status == 404 and (has("route") | not) and (has("backend") | not) and (has("upstream") | not)'
rte_55_until 10 "no access line of client holds GET /cart with route rte-55/cart-canary, rule 0 and a backend" rte_55_access_is \
  '.direction == "outbound" and .path == "/cart" and .status == 200 and .route == "rte-55/cart-canary" and .rule == 0 and (.backend | type == "string")'

# RTE-55: the route deleted, requests reach both versions again (the Service's own pods).
kubectl -n rte-55 delete httproute cart-canary >/dev/null
rte_55_until 60 "60 requests to cart did not reach both versions within 60 s of the route deleted" rte_55_both

kubectl delete namespace rte-55 --wait=false >/dev/null
[[ -z ${RTE_55_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null
RTE_55_CLEANUP=
RTE_55_CRDS=
echo "rte_55: the canary followed 90/10, 0/100 and the header rule within a view update, /other got 404 no-route with its access line, and the deleted route gave both versions back"

# --- Route timeouts (#449, spec §12.25 RTE-71) ---------------------------------------------------------------------------------
# Objects of this section only: rte-71 (injected: client, which calls; slow, a Service whose pods answer /slow after 2 s and
# /fast at once). The Gateway API CRDs are handled as in rte_55: the pinned manifest of msh_28, installed here, removed at the
# end when this section installed them.
log "rte_71: a request: 200ms route cuts /slow with 504 timeout and leaves /fast, request: 0s gives /slow back"
[[ -s $WORK/gateway-standard.yaml ]] || fail "rte_71: the pinned Gateway API manifest of msh_28 is missing"
RTE_71_CLEANUP=1
# rte_55 deleted the CRDs without waiting: let a deletion in progress end before installing them again.
for _ in $(seq 60); do
  [[ -n $(kubectl get crd httproutes.gateway.networking.k8s.io -o jsonpath='{.metadata.deletionTimestamp}' 2>/dev/null || true) ]] || break
  sleep 1
done
if [[ -z $(kubectl get crd httproutes.gateway.networking.k8s.io -o name 2>/dev/null || true) ]]; then RTE_71_CRDS=1; fi
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established crd/httproutes.gateway.networking.k8s.io crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
ns_fresh rte-71 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Service
metadata: {name: slow, namespace: rte-71}
spec:
  selector: {app: slow}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: slow, namespace: rte-71}
spec:
  replicas: 1
  selector: {matchLabels: {app: slow}}
  template:
    metadata: {labels: {app: slow}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c]
          args:
            - |
              import http.server, time
              class H(http.server.BaseHTTPRequestHandler):
                  def do_GET(self):
                      if self.path == "/slow":
                          time.sleep(2)
                      body = b"ok"
                      self.send_response(200)
                      self.send_header("content-length", str(len(body)))
                      self.end_headers()
                      try:
                          self.wfile.write(body)
                      except OSError:
                          pass
                  def log_message(self, *args):
                      pass
              http.server.ThreadingHTTPServer(("", 8080), H).serve_forever()
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rte-71}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for dep in slow client; do kubectl -n rte-71 rollout status deploy/$dep --timeout=3m >/dev/null || fail "rte_71: $dep did not roll out Ready"; done
# rte_71_until <timeout seconds> <description> <command...>: polls the command once a second.
rte_71_until() { e2e_until rte_71 "$@"; }
admin_forward
rte_71_until 60 "the controller did not report mimic_mesh_gateway_api_present 1 after the CRDs were installed" gateway_present
rte_71_client=$(kubectl -n rte-71 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
# rte_71_get <path>: "<status> <x-mimic-error or -> <seconds on the client's clock>" of one request from client to slow.
rte_71_get() {
  kubectl -n rte-71 exec deploy/client -c app -- python3 -c '
import sys, time, urllib.error, urllib.request
start = time.monotonic()
try:
    response = urllib.request.urlopen("http://slow.rte-71.svc" + sys.argv[1], timeout=10)
    status, error = response.status, response.headers.get("x-mimic-error")
except urllib.error.HTTPError as http_error:
    status, error = http_error.code, http_error.headers.get("x-mimic-error")
print(status, error or "-", "%.3f" % (time.monotonic() - start))
' "$1"
}
rte_71_slow_is_cut() { local got; got=$(rte_71_get /slow) || return 1; [[ ${got%% *} == 504 ]]; }
# rte_71_counter <metric> <label="value">: the sum of the series of the client's sidecar that carry the label.
rte_71_counter() {
  sidecar_metrics rte-71 "$rte_71_client" | grep "^$1{" | grep -F "$2" | awk '{ sum += $NF } END { print sum + 0 }'
}
# rte_71_access <jq boolean>: the number of access lines of the sidecar of client for which the boolean holds.
rte_71_access_is() {
  [[ $(kubectl -n rte-71 logs "$rte_71_client" -c mimic-sidecar 2>/dev/null \
    | jq -R -r "fromjson? | select(.target == \"access\" and ($1)) | 1" | wc -l | tr -d ' ') -ge 1 ]]
}

# RTE-71: a rule with request: 200ms.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: slow-timeout, namespace: rte-71}
spec:
  parentRefs: [{group: "", kind: Service, name: slow, port: 80}]
  rules:
    - backendRefs: [{name: slow, port: 80}]
      timeouts: {request: 200ms}
YAML
# Until the sidecar holds the route /slow is answered after its 2 s: wait for the first 504.
rte_71_until 60 "/slow was not answered 504 within 60 s of the route with request: 200ms" rte_71_slow_is_cut
read -r rte_71_status rte_71_error rte_71_seconds <<<"$(rte_71_get /slow)"
[[ $rte_71_status == 504 && $rte_71_error == timeout ]] || fail "rte_71: /slow gave '$rte_71_status $rte_71_error', 504 timeout expected"
awk -v s="$rte_71_seconds" 'BEGIN { exit !(s < 1) }' || fail "rte_71: /slow took $rte_71_seconds s on the client's clock, under 1 s expected"
read -r rte_71_status rte_71_error _ <<<"$(rte_71_get /fast)"
[[ $rte_71_status == 200 ]] || fail "rte_71: /fast gave $rte_71_status, 200 expected"
(( $(rte_71_counter mimic_mesh_attempts_total 'result="timeout"') >= 1 )) \
  || fail "rte_71: mimic_mesh_attempts_total{result=\"timeout\"} is not at least 1 on the sidecar of client"
(( $(rte_71_counter mimic_mesh_requests_total 'reason="timeout"') >= 1 )) \
  || fail "rte_71: mimic_mesh_requests_total{reason=\"timeout\"} is not at least 1 on the sidecar of client"
rte_71_until 10 "no access line of client holds GET /slow with result timeout" rte_71_access_is \
  '.direction == "outbound" and .path == "/slow" and .result == "timeout"'

# request: 0s turns the timeout off: /slow is answered 200 after its 2 s.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: slow-timeout, namespace: rte-71}
spec:
  parentRefs: [{group: "", kind: Service, name: slow, port: 80}]
  rules:
    - backendRefs: [{name: slow, port: 80}]
      timeouts: {request: 0s}
YAML
rte_71_slow_is_ok() { local got; got=$(rte_71_get /slow) || return 1; [[ ${got%% *} == 200 ]]; }
rte_71_until 60 "/slow was not answered 200 within 60 s of the route with request: 0s" rte_71_slow_is_ok

kubectl delete namespace rte-71 --wait=false >/dev/null
[[ -z ${RTE_71_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null
RTE_71_CLEANUP=
RTE_71_CRDS=
echo "rte_71: request: 200ms gave /slow 504 timeout in $rte_71_seconds s with its metrics and access line, /fast stayed 200, and request: 0s gave /slow 200"

# --- Request mirror (#450, spec §12.26 RTE-93) ---------------------------------------------------------------------------------
# Objects of this section only: rte-93 (injected: client, which calls; cart, which answers 200; cart-shadow, which counts the
# requests and bodies it receives and answers 500). The Gateway API CRDs are handled as in rte_55: the pinned manifest of
# msh_28, installed here, removed at the end when this section installed them.
log "rte_93: a RequestMirror copies 100 POSTs with their bodies to cart-shadow, the route without it stops the copies"
[[ -s $WORK/gateway-standard.yaml ]] || fail "rte_93: the pinned Gateway API manifest of msh_28 is missing"
RTE_93_CLEANUP=1
# rte_71 deleted the CRDs without waiting: let a deletion in progress end before installing them again.
for _ in $(seq 60); do
  [[ -n $(kubectl get crd httproutes.gateway.networking.k8s.io -o jsonpath='{.metadata.deletionTimestamp}' 2>/dev/null || true) ]] || break
  sleep 1
done
if [[ -z $(kubectl get crd httproutes.gateway.networking.k8s.io -o name 2>/dev/null || true) ]]; then RTE_93_CRDS=1; fi
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established crd/httproutes.gateway.networking.k8s.io crd/referencegrants.gateway.networking.k8s.io --timeout=60s >/dev/null
ns_fresh rte-93 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
rte_93_app() { # rte_93_app <name> <status>: a Deployment and a Service answering <status> to every request and counting what it received (GET /stats)
  kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Service
metadata: {name: $1, namespace: rte-93}
spec:
  selector: {app: $1}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: rte-93}
spec:
  replicas: 1
  selector: {matchLabels: {app: $1}}
  template:
    metadata: {labels: {app: $1}}
    spec:
      containers:
        - name: app
          image: $PY
          env: [{name: STATUS, value: "$2"}]
          command: [python3, -c]
          args:
            - |
              import http.server, json, os, threading
              lock = threading.Lock()
              count = 0
              bodies = set()
              class H(http.server.BaseHTTPRequestHandler):
                  protocol_version = "HTTP/1.1"
                  def reply(self, status, body):
                      self.send_response(status)
                      self.send_header("content-length", str(len(body)))
                      self.end_headers()
                      self.wfile.write(body)
                  def do_GET(self):
                      global count
                      if self.path == "/stats":
                          with lock:
                              self.reply(200, json.dumps({"count": count, "bodies": sorted(bodies)}).encode())
                      else:
                          with lock:
                              count += 1
                          self.reply(int(os.environ["STATUS"]), b"x")
                  def do_POST(self):
                      global count
                      body = self.rfile.read(int(self.headers.get("content-length", "0")))
                      with lock:
                          count += 1
                          bodies.add(body.decode())
                      self.reply(int(os.environ["STATUS"]), b"x")
                  def log_message(self, *args):
                      pass
              http.server.ThreadingHTTPServer(("", 8080), H).serve_forever()
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
YAML
}
rte_93_app cart 200
rte_93_app cart-shadow 500
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: rte-93}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for dep in cart cart-shadow client; do kubectl -n rte-93 rollout status deploy/$dep --timeout=3m >/dev/null || fail "rte_93: $dep did not roll out Ready"; done
# rte_93_until <timeout seconds> <description> <command...>: polls the command once a second.
rte_93_until() { e2e_until rte_93 "$@"; }
admin_forward
rte_93_until 60 "the controller did not report mimic_mesh_gateway_api_present 1 after the CRDs were installed" gateway_present
rte_93_client=$(kubectl -n rte-93 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
# rte_93_post <first> <count>: "<200 answers> <others>" of count POSTs from client to cart, the body of the n-th being
# 1 KiB made of the number n (four digits, 256 times).
rte_93_post() {
  kubectl -n rte-93 exec deploy/client -c app -- python3 -c '
import sys, urllib.error, urllib.request
first, count = int(sys.argv[1]), int(sys.argv[2])
ok = other = 0
for n in range(first, first + count):
    request = urllib.request.Request("http://cart.rte-93.svc/", data=("%04d" % n).encode() * 256, method="POST")
    try:
        status = urllib.request.urlopen(request, timeout=10).status
    except urllib.error.HTTPError as error:
        status = error.code
    if status == 200:
        ok += 1
    else:
        other += 1
print(ok, other)
' "$1" "$2"
}
# rte_93_stats <jq expression>: the expression applied to cart-shadow's /stats ({count, bodies}), read from client.
rte_93_stats() {
  kubectl -n rte-93 exec deploy/client -c app -- python3 -c '
import urllib.request
print(urllib.request.urlopen("http://cart-shadow.rte-93.svc/stats", timeout=10).read().decode())
' | jq -r "$1"
}
# rte_93_sent: the sent copies the sidecar of client counted for cart-shadow.
rte_93_sent() {
  sidecar_metrics rte-93 "$rte_93_client" \
    | awk 'index($0, "mimic_mesh_mirrored_total{") == 1 && index($0, "backend=\"rte-93/cart-shadow:80\"") && index($0, "result=\"sent\"") { sum += $NF } END { print sum + 0 }'
}
# rte_93_access <jq boolean>: the number of access lines of the sidecar of client for which the boolean holds.
rte_93_access() {
  kubectl -n rte-93 logs "$rte_93_client" -c mimic-sidecar 2>/dev/null \
    | jq -R -r "fromjson? | select(.target == \"access\" and ($1)) | 1" | wc -l | tr -d ' '
}

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cart-mirror, namespace: rte-93}
spec:
  parentRefs: [{group: "", kind: Service, name: cart, port: 80}]
  rules:
    - backendRefs: [{name: cart, port: 80}]
      filters:
        - type: RequestMirror
          requestMirror: {backendRef: {name: cart-shadow, port: 80}}
YAML
# Until the sidecar holds the route nothing is mirrored: wait for the first copy (body 0000, outside the 100 below).
rte_93_first_copy() { rte_93_post 0 1 >/dev/null || return 1; [[ $(rte_93_stats '.count') -ge 1 ]]; }
rte_93_until 60 "no request was mirrored to cart-shadow within 60 s of the route" rte_93_first_copy
rte_93_has_sent() { [[ $(rte_93_sent) -ge 1 ]]; }
rte_93_until 15 "the first copy was not counted sent by the sidecar of client" rte_93_has_sent
# A copy of the warm-up still in flight must not land after the baselines: they are taken once stable.
sleep 2
rte_93_count_before=$(rte_93_stats '.count')
rte_93_sent_before=$(rte_93_sent)
rte_93_access_before=$(rte_93_access '.direction == "outbound" and .mirrored == true')
rte_93_answers=$(rte_93_post 1 100) || fail "rte_93: the 100 POSTs to cart failed"
[[ $rte_93_answers == "100 0" ]] || fail "rte_93: 100 POSTs to cart gave '$rte_93_answers' (200 others), 100 0 expected: the mirror's 500 reached the app"
rte_93_copies() { [[ $(rte_93_stats '.count') -ge $((rte_93_count_before + 100)) ]]; }
rte_93_until 15 "cart-shadow did not receive 100 more requests within 15 s" rte_93_copies
[[ $(rte_93_stats '.count') -eq $((rte_93_count_before + 100)) ]] || fail "rte_93: cart-shadow received $(( $(rte_93_stats '.count') - rte_93_count_before )) requests for 100 POSTs, 100 expected"
rte_93_same=$(rte_93_stats '[.bodies[] | select(length == 1024) | .[0:4] as $k | select(. == ([range(256) | $k] | join(""))) | $k | tonumber | select(. >= 1 and . <= 100)] | unique | length')
[[ $rte_93_same == 100 ]] || fail "rte_93: cart-shadow received $rte_93_same of the 100 distinct 1 KiB bodies sent, 100 expected"
rte_93_sent_grew() { [[ $(rte_93_sent) -eq $((rte_93_sent_before + 100)) ]]; }
rte_93_until 15 "mimic_mesh_mirrored_total{result=\"sent\"} for cart-shadow did not grow by exactly 100" rte_93_sent_grew
rte_93_access_grew() { [[ $(rte_93_access '.direction == "outbound" and .mirrored == true') -ge $((rte_93_access_before + 100)) ]]; }
rte_93_until 15 "fewer than 100 new access lines of client have mirrored true" rte_93_access_grew
echo "rte_93: 100 POSTs got 200 from cart and 100 copies with their bodies reached cart-shadow, counted sent with mirrored true"

# The route without the mirror: the counter stops growing.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: cart-mirror, namespace: rte-93}
spec:
  parentRefs: [{group: "", kind: Service, name: cart, port: 80}]
  rules:
    - backendRefs: [{name: cart, port: 80}]
YAML
rte_93_stopped() {
  local before
  before=$(rte_93_stats '.count')
  rte_93_post 200 5 >/dev/null || return 1
  sleep 2
  [[ $(rte_93_stats '.count') -eq $before ]]
}
rte_93_until 60 "cart-shadow kept receiving copies 60 s after the route lost its mirror" rte_93_stopped
rte_93_count_after=$(rte_93_stats '.count')
rte_93_answers=$(rte_93_post 300 20) || fail "rte_93: the 20 POSTs to cart after the mirror was removed failed"
[[ $rte_93_answers == "20 0" ]] || fail "rte_93: 20 POSTs to cart without the mirror gave '$rte_93_answers', 20 0 expected"
sleep 3
[[ $(rte_93_stats '.count') -eq $rte_93_count_after ]] || fail "rte_93: cart-shadow's counter grew from $rte_93_count_after to $(rte_93_stats '.count') after the mirror was removed"

kubectl delete namespace rte-93 --wait=false >/dev/null
[[ -z ${RTE_93_CRDS:-} ]] || kubectl delete -f "$WORK/gateway-standard.yaml" --ignore-not-found --wait=false >/dev/null
RTE_93_CLEANUP=
RTE_93_CRDS=
echo "rte_93: copies reached cart-shadow with their bodies while the route mirrored, stopped within a view update after it did not, and cart always answered 200"

# --- Outlier detection and circuit breaker (#451, spec §12.27 CBR-32) ------------------------------------------------------
# Objects of this section only: cbr-32 (injected: client, which calls; good, reset, ok, err and slow, the backends of the
# Services broken, five and slow). Python test services: one script, its behaviour set by environment variables.
}

sec_resilience() {
log "cbr_32: a resetting pod ejected and restored, a 500 pod ejected by consecutive5xx, maxRequests 2 answering breaker-open"
CBR_32_CLEANUP=1
ns_fresh cbr-32 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
cat > "$WORK/cbr32-pod.py" <<'PY'
import http.server
import os
import socket
import threading
import time

NAME = socket.gethostname().encode()
STATUS = int(os.environ.get("STATUS", "200"))
DELAY = float(os.environ.get("DELAY", "0"))
RESET = os.environ.get("MODE") == "reset"
lock = threading.Lock()
count = 0


def close_after_request(conn):
    global count
    try:
        if conn.recv(65536):
            with lock:
                count += 1
    except OSError:
        pass
    finally:
        conn.close()


def raw_server():
    server = socket.socket()
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("", 8080))
    server.listen(128)
    while True:
        conn, _ = server.accept()
        threading.Thread(target=close_after_request, args=(conn,), daemon=True).start()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        global count
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        status, body = STATUS, NAME
        if self.path == "/__count":
            with lock:
                status, body = 200, str(count).encode()
        elif not RESET:
            with lock:
                count += 1
            time.sleep(DELAY)
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = answer

    def log_message(self, *args):
        pass


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True


if RESET:
    # The app closes every connection after reading a request; it is Ready through the probe on 8081.
    threading.Thread(target=raw_server, daemon=True).start()
    Server(("", 8081), Handler).serve_forever()
else:
    Server(("", 8080), Handler).serve_forever()
PY
kubectl -n cbr-32 create configmap pod --from-file=pod.py="$WORK/cbr32-pod.py" >/dev/null
# cbr_32_app <name> <service label> <replicas> <extra env yaml>: a Deployment of pods labelled app=<name> and svc=<service label>.
# The readiness probe is GET /__count, which the pods do not count; a resetting pod (MODE reset) has it on 8081, the others
# on 8080.
cbr_32_app() {
  local port=8080
  [[ $4 == *reset* ]] && port=8081
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: $1, namespace: cbr-32}
spec:
  replicas: $3
  selector: {matchLabels: {app: $1}}
  template:
    metadata: {labels: {app: $1, svc: $2}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          env: [$4]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /__count, port: $port}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
YAML
}
cbr_32_service() { # cbr_32_service <name>
  kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Service
metadata: {name: $1, namespace: cbr-32}
spec:
  selector: {svc: $1}
  ports: [{name: http, port: 80, targetPort: http}]
YAML
}
cbr_32_app good broken 2 '{name: MODE, value: http}'
cbr_32_app reset broken 1 '{name: MODE, value: reset}'
cbr_32_app ok five 2 '{name: STATUS, value: "200"}'
cbr_32_app err five 1 '{name: STATUS, value: "500"}'
cbr_32_app slow slow 2 '{name: DELAY, value: "1"}'
for svc in broken five slow; do cbr_32_service "$svc"; done
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: cbr-32}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in good reset ok err slow client; do
  kubectl -n cbr-32 rollout status deploy/$d --timeout=3m >/dev/null || fail "cbr_32: $d did not roll out Ready"
done
cbr_32_client=$(kubectl -n cbr-32 get pods -l app=client -o jsonpath='{.items[0].metadata.name}')
# cbr_32_until <timeout seconds> <description> <command...>: polls the command once a second.
cbr_32_until() { e2e_until cbr_32 "$@"; }
cbr_32_view() { [[ $(rty_metric cbr-32 "$cbr_32_client" mimic_mesh_view_endpoints) == 8 ]]; }
cbr_32_until 60 "the sidecar of client never held a view with the 8 endpoints of broken, five and slow" cbr_32_view
# Slow start (default 30 s, spec §7.9): the spread is checked once every endpoint is past the window.
sleep 31
cat > "$WORK/cbr32-client.py" <<'PY'
import collections
import http.client
import sys
import threading

host, total, parallel = sys.argv[1], int(sys.argv[2]), sys.argv[3] == "par"
results = []
lock = threading.Lock()


def one():
    try:
        c = http.client.HTTPConnection(host, 80, timeout=20)
        c.request("GET", "/")
        r = c.getresponse()
        body = r.read().decode()
        c.close()
        result = (r.status, r.getheader("x-mimic-error") or "-")
    except Exception:
        result = (0, "-")
    with lock:
        results.append(result)


if parallel:
    threads = [threading.Thread(target=one) for _ in range(total)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
else:
    for _ in range(total):
        one()
for (status, error), n in sorted(collections.Counter(results).items()):
    print("status", status, error, n)
PY
kubectl -n cbr-32 exec -i "$cbr_32_client" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/cbr32-client.py" || fail "cbr_32: cannot copy the client script"
# cbr_32_run <service> <n> <seq|par>: the lines "status <code> <x-mimic-error or -> <count>" of n GETs from client.
cbr_32_run() { kubectl -n cbr-32 exec "$cbr_32_client" -c app -- python3 /tmp/client.py "$1.cbr-32.svc" "$2" "$3"; }
# cbr_32_status <output> <code> <error>: the count of the answers with that status and x-mimic-error.
cbr_32_status() { awk -v s="$2" -v e="$3" '$1 == "status" && $2 == s && $3 == e { n += $4 } END { print n + 0 }' <<<"$1"; }
# cbr_32_count <app> <port>: the requests counted by the pods of an app (GET /__count on each, from inside it).
cbr_32_count() {
  local pod n total=0
  for pod in $(kubectl -n cbr-32 get pods -l "app=$1" -o jsonpath='{.items[*].metadata.name}'); do
    n=$(kubectl -n cbr-32 exec "$pod" -c app -- python3 -c 'import sys, urllib.request; print(urllib.request.urlopen("http://127.0.0.1:%s/__count" % sys.argv[1]).read().decode())' "$2") || return 1
    total=$((total + n))
  done
  echo "$total"
}
cbr_32_log() { tls_line cbr-32 "$cbr_32_client" "$1"; }
cbr_32_log_count() { tls_count cbr-32 "$cbr_32_client" "$1"; }

# 300 GETs to broken: one pod resets every connection after reading its request.
cbr_32_out=$(cbr_32_run broken 300 seq) || fail "cbr_32: the client script failed on broken"
cbr_32_ok=$(cbr_32_status "$cbr_32_out" 200 -)
(( cbr_32_ok == 300 )) || fail "cbr_32: $cbr_32_ok of 300 GET to broken were answered 200: $cbr_32_out"
cbr_32_reset=$(cbr_32_count reset 8081) || fail "cbr_32: cannot read the counter of the resetting pod"
(( cbr_32_reset <= 5 )) || fail "cbr_32: the resetting pod received $cbr_32_reset requests, at most 5 expected"
cbr_32_ejected=$(rty_metric_sum cbr-32 "$cbr_32_client" mimic_mesh_ejections_total 'reason="consecutive_failures"')
(( ${cbr_32_ejected%.*} == 1 )) || fail "cbr_32: mimic_mesh_ejections_total{reason=\"consecutive_failures\"} is $cbr_32_ejected, 1 expected"
cbr_32_until 10 "no endpoint ejected line with consecutive_failures on the sidecar of client" \
  cbr_32_log '.message == "endpoint ejected" and .reason == "consecutive_failures"'
# The ejection ends after 30 s (the default): the endpoint is restored, one INFO line, the gauge back to 0.
cbr_32_until 90 "no endpoint restored line with cause elapsed on the sidecar of client within 90 s" \
  cbr_32_log '.message == "endpoint restored" and .cause == "elapsed"'
cbr_32_gauge_zero() { (( $(rty_metric_sum cbr-32 "$cbr_32_client" mimic_mesh_ejected_endpoints | cut -d. -f1) == 0 )); }
cbr_32_until 10 "mimic_mesh_ejected_endpoints is not back to 0 after the restoration" cbr_32_gauge_zero
echo "cbr_32: 300 GET to a Service with a resetting pod were all 200, the pod received $cbr_32_reset of them before its ejection (1 consecutive_failures), then it was restored"

# five: one pod answers 500. consecutive5xx: 3 on the Service, applied once the sidecar holds the view.
cbr_32_applied_before=$(cbr_32_log_count '.message == "mesh view applied"')
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: five-outlier, namespace: cbr-32}
spec:
  targetRefs: [{group: "", kind: Service, name: five}]
  outlierDetection: {consecutive5xx: 3}
YAML
cbr_32_accepted() { [[ $(kubectl -n cbr-32 get mimicconfig "$1" -o jsonpath='{.status.conditions[?(@.type=="Accepted")].status}') == True ]]; }
cbr_32_until 30 "the MimicConfig five-outlier is not Accepted: True" cbr_32_accepted five-outlier
cbr_32_applied() { (( $(cbr_32_log_count '.message == "mesh view applied"') > cbr_32_applied_before )); }
cbr_32_until 60 "no mesh view applied line on the sidecar of client after the MimicConfig five-outlier" cbr_32_applied
sleep 3
cbr_32_err_before=$(cbr_32_count err 8080) || fail "cbr_32: cannot read the counter of the 500 pod"
cbr_32_out=$(cbr_32_run five 100 seq) || fail "cbr_32: the client script failed on five"
cbr_32_err_after=$(cbr_32_count err 8080) || fail "cbr_32: cannot read the counter of the 500 pod"
cbr_32_err=$((cbr_32_err_after - cbr_32_err_before))
(( cbr_32_err <= 3 )) || fail "cbr_32: the pod answering 500 received $cbr_32_err of the 100 requests, at most 3 expected: $cbr_32_out"
cbr_32_5xx=$(rty_metric_sum cbr-32 "$cbr_32_client" mimic_mesh_ejections_total 'reason="consecutive_5xx"')
(( ${cbr_32_5xx%.*} == 1 )) || fail "cbr_32: mimic_mesh_ejections_total{reason=\"consecutive_5xx\"} is $cbr_32_5xx, 1 expected"
cbr_32_until 10 "no endpoint ejected line with consecutive_5xx on the sidecar of client" \
  cbr_32_log '.message == "endpoint ejected" and .reason == "consecutive_5xx"'
echo "cbr_32: with consecutive5xx: 3 the pod answering 500 received $cbr_32_err of 100 requests, then was ejected"

# slow: maxRequests 2 over pods answering after 1 s. The first run may precede the view that carries the config: poll.
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: slow-breaker, namespace: cbr-32}
spec:
  targetRefs: [{group: "", kind: Service, name: slow}]
  circuitBreaker: {maxRequests: 2}
YAML
cbr_32_until 30 "the MimicConfig slow-breaker is not Accepted: True" cbr_32_accepted slow-breaker
cbr_32_breaker_open() {
  cbr_32_out=$(cbr_32_run slow 10 par) || return 1
  [[ $(cbr_32_status "$cbr_32_out" 200 -) == 2 && $(cbr_32_status "$cbr_32_out" 503 breaker-open) == 8 ]]
}
cbr_32_until 60 "10 concurrent requests were not 2 x 200 and 8 x 503 breaker-open within 60 s of maxRequests: 2" cbr_32_breaker_open
cbr_32_open=$(rty_metric_sum cbr-32 "$cbr_32_client" mimic_mesh_requests_total 'reason="breaker-open"')
(( ${cbr_32_open%.*} >= 8 )) || fail "cbr_32: mimic_mesh_requests_total{reason=\"breaker-open\"} is $cbr_32_open, at least 8 expected"
cbr_32_until 10 "no breaker open line on the sidecar of client" cbr_32_log '.message == "breaker open"'
cbr_32_until 10 "no access line with reason breaker-open on the sidecar of client" \
  cbr_32_log '.target == "access" and .reason == "breaker-open"'
# The config is deleted: once the view carries that, the same 10 concurrent requests are all 200.
kubectl -n cbr-32 delete mimicconfig slow-breaker >/dev/null
cbr_32_all_ok() {
  cbr_32_out=$(cbr_32_run slow 10 par) || return 1
  [[ $(cbr_32_status "$cbr_32_out" 200 -) == 10 ]]
}
cbr_32_until 60 "10 concurrent requests were not all 200 within 60 s of the MimicConfig being deleted" cbr_32_all_ok

kubectl delete namespace cbr-32 --wait=false >/dev/null
CBR_32_CLEANUP=
echo "cbr_32: maxRequests: 2 answered 2 of 10 concurrent requests 200 and 8 503 breaker-open, and all 10 were 200 once the config was deleted"

# --- Fault injection (#452, spec §12.28 FLT-27, FLT-28) ---------------------------------------------------------------------
# Objects of this section only: flt-27 (injected: client, which calls; cart, a Service of 2 pods counting the requests they
# receive) and flt-27-b (not injected, no pod: a MimicConfig naming a Service cart it does not have). The pods run the
# script of cbr_32. The milliseconds are measured inside the client pod, one kubectl exec per batch.
log "flt_27: a MimicConfig on cart aborts /fail with 503, then delays every request 500 ms, then stops once deleted"
[[ -s $WORK/cbr32-pod.py ]] || fail "flt_27: the pod script of cbr_32 is missing"
FLT_27_CLEANUP=1
ns_fresh flt-27 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh flt-27-b
kubectl -n flt-27 create configmap pod --from-file=pod.py="$WORK/cbr32-pod.py" >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: cart, namespace: flt-27}
spec:
  replicas: 2
  selector: {matchLabels: {app: cart}}
  template:
    metadata: {labels: {app: cart}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /__count, port: 8080}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
---
apiVersion: v1
kind: Service
metadata: {name: cart, namespace: flt-27}
spec:
  selector: {app: cart}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: flt-27}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in cart client; do
  kubectl -n flt-27 rollout status deploy/$d --timeout=3m >/dev/null || fail "flt_27: $d did not roll out Ready"
done
flt_27_client=$(kubectl -n flt-27 get pods -l app=client -o jsonpath='{.items[0].metadata.name}') \
  || fail "flt_27: cannot find the client pod"
flt_27_view() { [[ $(rty_metric flt-27 "$flt_27_client" mimic_mesh_view_endpoints) == 2 ]]; }
e2e_until flt_27 60 "the sidecar of client never held a view with the 2 endpoints of cart" flt_27_view
cat > "$WORK/flt27-client.py" <<'PY'
import http.client
import sys
import time

host, path, total = sys.argv[1], sys.argv[2], int(sys.argv[3])
for _ in range(total):
    try:
        c = http.client.HTTPConnection(host, 80, timeout=10)
        began = time.monotonic()
        c.request("GET", path)
        r = c.getresponse()
        ms = int((time.monotonic() - began) * 1000)
        r.read()
        c.close()
        print(r.status, r.getheader("x-mimic-error") or "-", ms)
    except Exception:
        print(0, "-", 0)
PY
kubectl -n flt-27 exec -i "$flt_27_client" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/flt27-client.py" || fail "flt_27: cannot copy the client script"
# flt_27_run <path> <n>: the lines "<status> <x-mimic-error or -> <ms>" of n sequential GETs from client to cart.
flt_27_run() { kubectl -n flt-27 exec "$flt_27_client" -c app -- python3 /tmp/client.py cart.flt-27.svc "$1" "$2"; }
# flt_27_n <output> <status> <error>: how many lines of the output have that status and x-mimic-error.
flt_27_n() { awk -v s="$2" -v e="$3" '$1 == s && $2 == e { n++ } END { print n + 0 }' <<<"$1"; }
# flt_27_ms <output> min|max: the least or the most milliseconds of the output.
flt_27_ms() {
  awk -v w="$2" 'NR == 1 || (w == "min" && $3 < m) || (w == "max" && $3 > m) { m = $3 } END { print m + 0 }' <<<"$1"
}
# flt_27_applied: the mesh view applied lines of the client's sidecar so far.
flt_27_applied() { tls_count flt-27 "$flt_27_client" '.message == "mesh view applied"'; }
# flt_27_grew <count>: whether the client's sidecar applied a view since the count was taken.
flt_27_grew() { (( $(flt_27_applied) > $1 )); }
# flt_27_condition <namespace> <name>: "<status>/<reason>" of the Accepted condition of a MimicConfig.
flt_27_condition() {
  kubectl -n "$1" get mimicconfig "$2" \
    -o jsonpath='{.status.conditions[?(@.type=="Accepted")].status}/{.status.conditions[?(@.type=="Accepted")].reason}'
}
# flt_27_is <namespace> <name> <status/reason>: whether the Accepted condition is that, else the one seen on stderr.
flt_27_is() {
  local seen
  seen=$(flt_27_condition "$1" "$2") || seen="unreadable"
  [[ $seen == "$3" ]] && return 0
  echo "flt_27: $1/$2 Accepted is $seen, $3 awaited" >&2
  return 1
}
# flt_27_config <namespace> <name> <faults> [targetRefs]: a MimicConfig on the Service cart with these faults.
flt_27_config() {
  local refs='{group: "", kind: Service, name: cart}'
  [[ -z ${4:-} ]] || refs=$4
  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: $2, namespace: $1}
spec:
  targetRefs: [$refs]
  faults: $3
YAML
}
flt_27_abort='[{match: {path: {type: PathPrefix, value: /fail}}, abort: {percent: 100, status: 503}}]'
flt_27_delay='[{delay: {percent: 100, fixed: 500ms}}]'

# FLT-28: the same faults from another namespace, on a Service cart that does not exist there, change nothing.
flt_27_config flt-27-b foreign "$flt_27_abort" || fail "flt_28: the MimicConfig foreign was rejected"
e2e_until flt_28 30 "the MimicConfig foreign is not Accepted: False TargetNotFound" \
  flt_27_is flt-27-b foreign False/TargetNotFound
if flt_27_config flt-27-b foreign-ns "$flt_27_abort" '{group: "", kind: Service, name: cart, namespace: flt-27}' 2>/dev/null; then
  fail "flt_28: a targetRefs item with a namespace key was accepted"
fi
if flt_27_seen=$(kubectl -n flt-27-b get mimicconfig foreign-ns 2>&1); then
  fail "flt_28: the MimicConfig foreign-ns exists: $flt_27_seen"
fi
found NotFound <<<"$flt_27_seen" || fail "flt_28: get mimicconfig foreign-ns did not say NotFound: $flt_27_seen"
flt_27_out=$(flt_27_run /fail 20) || fail "flt_28: the client script failed"
(( $(flt_27_n "$flt_27_out" 200 -) == 20 )) || fail "flt_28: 20 GET /fail were not all 200 with the foreign config: $flt_27_out"
flt_27_lines=$(tls_count flt-27 "$flt_27_client" '.target == "access" and .fault != null')
(( flt_27_lines == 0 )) || fail "flt_28: the sidecar of client wrote $flt_27_lines access lines with a fault field"
echo "flt_28: a config in another namespace was TargetNotFound and left the calls 200, a namespace key was refused"

# FLT-27, the abort: from the first view applied after the config, every /fail is answered by the client's sidecar.
flt_27_before=$(flt_27_applied) || fail "flt_27: cannot read the logs of the client's sidecar"
flt_27_config flt-27 cart-faults "$flt_27_abort" || fail "flt_27: the MimicConfig cart-faults (abort) was rejected"
e2e_until flt_27 30 "the MimicConfig cart-faults is not Accepted: True" flt_27_is flt-27 cart-faults True/Accepted
e2e_until flt_27 60 "no mesh view applied line on the sidecar of client after the abort config" flt_27_grew "$flt_27_before"
flt_27_count=$(rty_count flt-27 cart) || fail "flt_27: cannot read the count of cart"
flt_27_out=$(flt_27_run /fail 20) || fail "flt_27: the client script failed on /fail"
(( $(flt_27_n "$flt_27_out" 503 fault-injected) == 20 )) || fail "flt_27: 20 GET /fail were not all 503 fault-injected: $flt_27_out"
flt_27_after=$(rty_count flt-27 cart) || fail "flt_27: cannot read the count of cart"
(( flt_27_after == flt_27_count )) || fail "flt_27: the pods of cart counted $((flt_27_after - flt_27_count)) of the aborted requests"
flt_27_out=$(flt_27_run /ok 20) || fail "flt_27: the client script failed on /ok"
(( $(flt_27_n "$flt_27_out" 200 -) == 20 )) || fail "flt_27: 20 GET /ok were not all 200 with the abort on /fail: $flt_27_out"
flt_27_count=$(rty_count flt-27 cart) || fail "flt_27: cannot read the count of cart"
(( flt_27_count == flt_27_after + 20 )) || fail "flt_27: the pods of cart counted $((flt_27_count - flt_27_after)) of the 20 GET /ok"
echo "flt_27: 20 GET /fail were 503 fault-injected without reaching cart, 20 GET /ok reached it"

# The delay: the same config changed to 500 ms on every request.
flt_27_before=$(flt_27_applied) || fail "flt_27: cannot read the logs of the client's sidecar"
flt_27_config flt-27 cart-faults "$flt_27_delay" || fail "flt_27: the MimicConfig cart-faults (delay) was rejected"
e2e_until flt_27 60 "no mesh view applied line on the sidecar of client after the delay config" flt_27_grew "$flt_27_before"
flt_27_out=$(flt_27_run /fail 10) || fail "flt_27: the client script failed on /fail"
flt_27_ok=$(flt_27_run /ok 10) || fail "flt_27: the client script failed on /ok"
flt_27_out=$(printf '%s\n%s\n' "$flt_27_out" "$flt_27_ok")
(( $(flt_27_n "$flt_27_out" 200 -) == 20 )) || fail "flt_27: 20 GET with the delay were not all 200: $flt_27_out"
flt_27_min=$(flt_27_ms "$flt_27_out" min)
(( flt_27_min >= 500 )) || fail "flt_27: a GET with the 500ms delay took $flt_27_min ms: $flt_27_out"

# The counts, read before the polls below can add to them.
flt_27_aborts=$(rty_metric_sum flt-27 "$flt_27_client" mimic_mesh_faults_total 'service="flt-27/cart",kind="abort"')
flt_27_delays=$(rty_metric_sum flt-27 "$flt_27_client" mimic_mesh_faults_total 'service="flt-27/cart",kind="delay"')
(( ${flt_27_aborts%.*} == 20 )) || fail "flt_27: mimic_mesh_faults_total{kind=\"abort\"} is $flt_27_aborts, 20 expected"
(( ${flt_27_delays%.*} == 20 )) || fail "flt_27: mimic_mesh_faults_total{kind=\"delay\"} is $flt_27_delays, 20 expected"

# The config deleted: once the view carries that, the requests are 200 and fast.
flt_27_before=$(flt_27_applied) || fail "flt_27: cannot read the logs of the client's sidecar"
kubectl -n flt-27 delete mimicconfig cart-faults >/dev/null || fail "flt_27: cannot delete the MimicConfig cart-faults"
e2e_until flt_27 60 "no mesh view applied line on the sidecar of client after the delete" flt_27_grew "$flt_27_before"
flt_27_fast() {
  local out ok max
  out=$(flt_27_run /fail 20) || return 1
  ok=$(flt_27_n "$out" 200 -)
  max=$(flt_27_ms "$out" max)
  (( ok == 20 && max < 500 )) && return 0
  echo "flt_27: after the delete, $ok of 20 GET /fail were 200 - and the slowest took $max ms: $(tr '\n' ' ' <<<"$out")" >&2
  return 1
}
e2e_until flt_27 30 "20 GET /fail were not all 200 under 500 ms within 30 s of the config being deleted" flt_27_fast

kubectl delete namespace flt-27 flt-27-b --wait=false >/dev/null
FLT_27_CLEANUP=
echo "flt_27: the config aborted 20 /fail ($flt_27_aborts aborts), delayed 20 requests at least $flt_27_min ms ($flt_27_delays delays), and none once deleted"

# --- Admission contract (#453, spec §12.29 ADM-31) ---------------------------------------------------------------------
# Objects of this section only: adm-31 (injected, privileged: cart, a Deployment of 3 pods under a MimicConfig admission
# 1/1000 whose app answers after 300 ms; client, an injected caller; outside, a pod that is not injected). outside holds
# the slot of one cart pod with a request to its pod IP that the app answers after 120 s; the hold is killed at the end
# of the section and by the trap. Python test services; the namespace is deleted at the end and by the trap.
log "adm_31: a busy pod's refusals are retried by an injected caller, answered with its fields to a non-meshed one, gone once the config is deleted"
ADM_31_CLEANUP=1
ns_fresh adm-31 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
cat > "$WORK/adm31-pod.py" <<'PY'
import http.server
import socket
import threading
import time

NAME = socket.gethostname().encode()
HOLD = 120
DELAY = 0.3
lock = threading.Lock()
count = 0


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def answer(self):
        global count
        if self.path == "/__count":
            with lock:
                body = str(count).encode()
        else:
            length = int(self.headers.get("Content-Length") or 0)
            if length:
                self.rfile.read(length)
            with lock:
                count += 1
            time.sleep(HOLD if self.path == "/hold" else DELAY)
            body = NAME
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = answer

    def log_message(self, *args):
        pass


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True


Server(("", 8080), Handler).serve_forever()
PY
kubectl -n adm-31 create configmap pod --from-file=pod.py="$WORK/adm31-pod.py" >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: cart, namespace: adm-31}
spec:
  replicas: 3
  selector: {matchLabels: {app: cart}}
  template:
    metadata: {labels: {app: cart}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, /srv/pod.py]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {httpGet: {path: /__count, port: 8080}, periodSeconds: 1}
          volumeMounts: [{name: srv, mountPath: /srv}]
      volumes: [{name: srv, configMap: {name: pod}}]
---
apiVersion: v1
kind: Service
metadata: {name: cart, namespace: adm-31}
spec:
  selector: {app: cart}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: adm-31}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: outside, namespace: adm-31}
spec:
  replicas: 1
  selector: {matchLabels: {app: outside}}
  template:
    metadata: {labels: {app: outside, mimic.platform.io/inject: disabled}}
    spec:
      containers:
        - name: app
          image: $PY
          command: [python3, -c, "import time; time.sleep(86400)"]
YAML
for d in cart client outside; do
  kubectl -n adm-31 rollout status deploy/$d --timeout=3m >/dev/null || fail "adm_31: $d did not roll out Ready"
done
adm_31_client=$(kubectl -n adm-31 get pods -l app=client -o jsonpath='{.items[0].metadata.name}') \
  || fail "adm_31: cannot find the client pod"
adm_31_outside=$(kubectl -n adm-31 get pods -l app=outside -o jsonpath='{.items[0].metadata.name}') \
  || fail "adm_31: cannot find the outside pod"
adm_31_containers=$(kubectl -n adm-31 get pod "$adm_31_outside" -o jsonpath='{.spec.initContainers[*].name} {.spec.containers[*].name}')
! found -w mimic-sidecar <<<"$adm_31_containers" || fail "adm_31: the outside pod has a sidecar"
read -ra adm_31_pods <<<"$(kubectl -n adm-31 get pods -l app=cart -o jsonpath='{.items[*].metadata.name}')"
(( ${#adm_31_pods[@]} == 3 )) || fail "adm_31: cart has ${#adm_31_pods[@]} pods, 3 expected"
adm_31_view() { [[ $(rty_metric adm-31 "$adm_31_client" mimic_mesh_view_endpoints) == 3 ]]; }
e2e_until adm_31 60 "the sidecar of client never held a view with the 3 endpoints of cart" adm_31_view
# Slow start (default 30 s, spec §7.9): every pod past its window before the hold starts.
sleep 31

cat > "$WORK/adm31-direct.py" <<'PY'
import http.client
import sys

host, path, timeout = sys.argv[1], sys.argv[2], float(sys.argv[3])
c = http.client.HTTPConnection(host, 8080, timeout=timeout)
c.request("GET", path)
r = c.getresponse()
r.read()
fields = [r.getheader(n) or "-" for n in ("x-mimic-error", "x-mimic-endpoint", "x-mimic-origin")]
print(r.status, *fields)
PY
cat > "$WORK/adm31-client.py" <<'PY'
import http.client

body = b"p" * 64
for _ in range(60):
    try:
        c = http.client.HTTPConnection("cart.adm-31.svc", 80, timeout=10)
        c.request("POST", "/p", body=body)
        r = c.getresponse()
        r.read()
        c.close()
        print(r.status)
    except Exception:
        print(0)
PY
kubectl -n adm-31 exec -i "$adm_31_outside" -c app -- python3 -c 'import sys; open("/tmp/direct.py", "w").write(sys.stdin.read())' \
  < "$WORK/adm31-direct.py" || fail "adm_31: cannot copy the direct script"
kubectl -n adm-31 exec -i "$adm_31_client" -c app -- python3 -c 'import sys; open("/tmp/client.py", "w").write(sys.stdin.read())' \
  < "$WORK/adm31-client.py" || fail "adm_31: cannot copy the client script"
# adm_31_count <pod>: the requests the app of a cart pod counted (GET /__count from inside it, not counted).
adm_31_count() {
  kubectl -n adm-31 exec "$1" -c app -- python3 -c 'import urllib.request; print(urllib.request.urlopen("http://127.0.0.1:8080/__count").read().decode())'
}
# adm_31_applied <pod>: the mesh view applied lines of the pod's sidecar so far.
adm_31_applied() { tls_count adm-31 "$1" '.message == "mesh view applied"'; }
# adm_31_grew <pod> <count>: whether the pod's sidecar applied a view since the count was taken.
adm_31_grew() { (( $(adm_31_applied "$1") > $2 )); }
# adm_31_all_grew: whether every cart pod's sidecar applied a view since adm_31_before was taken.
adm_31_all_grew() {
  local i
  for i in "${!adm_31_pods[@]}"; do adm_31_grew "${adm_31_pods[$i]}" "${adm_31_before[$i]}" || return 1; done
}
# adm_31_direct <path>: the line "<status> <x-mimic-error> <x-mimic-endpoint> <x-mimic-origin>" of a GET from the
# outside pod to the busy pod's IP.
adm_31_direct() { kubectl -n adm-31 exec "$adm_31_outside" -c app -- python3 /tmp/direct.py "$adm_31_ip" "$1" 10; }

# The contract: every cart pod's sidecar enforces it once it applied a view after the config.
adm_31_before=()
for adm_31_pod in "${adm_31_pods[@]}"; do
  adm_31_before+=("$(adm_31_applied "$adm_31_pod")") || fail "adm_31: cannot read the logs of $adm_31_pod"
done
kubectl apply -f - >/dev/null <<YAML || fail "adm_31: the MimicConfig cart-admission was rejected"
apiVersion: mimic.platform.io/v1alpha1
kind: MimicConfig
metadata: {name: cart-admission, namespace: adm-31}
spec:
  targetRefs: [{group: apps, kind: Deployment, name: cart}]
  admission: {concurrency: 1, rps: 1000}
YAML
e2e_until adm_31 30 "the MimicConfig cart-admission is not Accepted: True" flt_27_is adm-31 cart-admission True/Accepted
e2e_until adm_31 60 "a cart pod's sidecar applied no mesh view after the config" adm_31_all_grew

# The hold: one request to the busy pod's IP, admitted, that its app answers after 120 s.
adm_31_busy=${adm_31_pods[0]}
adm_31_ip=$(kubectl -n adm-31 get pod "$adm_31_busy" -o jsonpath='{.status.podIP}')
[[ -n $adm_31_ip ]] || fail "adm_31: cannot read the IP of $adm_31_busy"
adm_31_held=$(adm_31_count "$adm_31_busy") || fail "adm_31: cannot read the count of $adm_31_busy"
kubectl -n adm-31 exec "$adm_31_outside" -c app -- python3 /tmp/direct.py "$adm_31_ip" /hold 130 >/dev/null 2>&1 &
adm_31_hold=$!
PIDS+=("$adm_31_hold")
held_at=$SECONDS
adm_31_holding() { (( $(adm_31_count "$adm_31_busy") == adm_31_held + 1 )); }
e2e_until adm_31 10 "the app of $adm_31_busy never counted the held request" adm_31_holding

# A non-meshed caller gets the busy pod's own refusal.
adm_31_out=$(adm_31_direct /direct) || fail "adm_31: the direct script failed"
adm_31_want="503 queue-timeout $adm_31_ip:8080 inbound; pod=$adm_31_busy"
[[ $adm_31_out == "$adm_31_want" ]] || fail "adm_31: the direct GET printed '$adm_31_out', '$adm_31_want' expected"

# An injected caller retries the busy pod's refusals on the other pods.
adm_31_out=$(kubectl -n adm-31 exec "$adm_31_client" -c app -- python3 /tmp/client.py) \
  || fail "adm_31: the client script failed"
adm_31_ok=$(grep -c '^200$' <<<"$adm_31_out" || true)
(( adm_31_ok == 60 )) || fail "adm_31: $adm_31_ok of 60 POST were 200: $(sort <<<"$adm_31_out" | uniq -c | tr '\n' ' ')"
adm_31_retried=$(rty_metric_sum adm-31 "$adm_31_client" mimic_mesh_retries_total 'reason="queue_timeout"')
adm_31_retried=${adm_31_retried%.*}
(( adm_31_retried >= 1 )) || fail "adm_31: the client's sidecar retried no queue-timeout refusal"
adm_31_lines=$(tls_count adm-31 "$adm_31_busy" '.target == "access" and .reason == "queue-timeout"')
(( adm_31_lines >= 1 + adm_31_retried )) \
  || fail "adm_31: the busy pod's sidecar wrote $adm_31_lines queue-timeout lines, at least $((1 + adm_31_retried)) expected"

# The config deleted: once the busy pod's sidecar applied the view, the same direct GET reaches its app.
adm_31_before=("$(adm_31_applied "$adm_31_busy")") || fail "adm_31: cannot read the logs of $adm_31_busy"
kubectl -n adm-31 delete mimicconfig cart-admission >/dev/null || fail "adm_31: cannot delete the MimicConfig cart-admission"
e2e_until adm_31 60 "the busy pod's sidecar applied no mesh view after the delete" adm_31_grew "$adm_31_busy" "${adm_31_before[0]}"
# Past 110 s the hold may have ended, and a 200 would prove nothing.
(( SECONDS - held_at < 110 )) || fail "adm_31: the view took until $((SECONDS - held_at)) s into the 120 s hold"
adm_31_count_before=$(adm_31_count "$adm_31_busy") || fail "adm_31: cannot read the count of $adm_31_busy"
adm_31_out=$(adm_31_direct /direct) || fail "adm_31: the direct script failed after the delete"
[[ $adm_31_out == "200 - - -" ]] || fail "adm_31: the direct GET printed '$adm_31_out' after the delete, '200 - - -' expected"
adm_31_count_after=$(adm_31_count "$adm_31_busy") || fail "adm_31: cannot read the count of $adm_31_busy"
(( adm_31_count_after == adm_31_count_before + 1 )) \
  || fail "adm_31: the app of $adm_31_busy counted $((adm_31_count_after - adm_31_count_before)) requests for the direct GET"

kill_tree "$adm_31_hold"
wait "$adm_31_hold" 2>/dev/null || true
kubectl delete namespace adm-31 --wait=false >/dev/null
ADM_31_CLEANUP=
echo "adm_31: 60 POST were 200 with $adm_31_retried queue-timeout retries ($adm_31_lines refusal lines on $adm_31_busy), the direct GET was 503 with the pod's fields, then 200 once the config was deleted"

# --- Failure matrix (#614, spec §11.2, §12.35 FMM-02, FMM-03) ----------------------------------------------------------
# The runbook "Emergency: stop injection" (docs/wiki/Operations.md) run on the cluster, then the loss of the data of a
# mocked deployment. The sections touch their own namespaces and three objects of the release: the controller's replicas,
# `mimic-injector` and the Valkey pod. The cleanup of each puts them back (a controller scaled to 0, a deleted
# `mimic-injector` through `helm upgrade --reuse-values`, Valkey and the controller Ready).

}

sec_failure_modes() {
# fmm_wait <seconds> <command...>: the command succeeds within the time, polled once a second (a clock, not a count).
fmm_wait() {
  local end=$((SECONDS + $1))
  shift
  while ! "$@" 2>/dev/null; do
    (( SECONDS < end )) || return 1
    sleep 1
  done
}
# fmm_failed_create <namespace>: a FailedCreate event of the namespace names the injector webhook.
fmm_failed_create() {
  local events
  events=$(kubectl -n "$1" get events --field-selector reason=FailedCreate -o jsonpath='{.items[*].message}') || return 1
  [[ $events == *inject.mimic.platform.io* ]]
}
# fmm_live <namespace> <count>: the Deployment app has exactly <count> Running pods (not being deleted).
fmm_live() { [[ $(live_pods "$1" app=app | wc -l) == "$2" ]]; }
# fmm_new_pod <namespace> <old pod>: the Running pod of app that is not <old pod>.
fmm_new_pod() { live_pods "$1" app=app | grep -vx "$2" | head -1; }
# fmm_no_sidecar <namespace> <pod>: no mimic-sidecar init container, no injected or skipped annotation.
fmm_no_sidecar() {
  local names annotations
  names=$(jp "$1" "$2" '{.spec.initContainers[*].name}') || return 1
  annotations=$(jp "$1" "$2" '{.metadata.annotations}') || return 1
  [[ $names != *mimic-sidecar* && $annotations != *mimic.platform.io/injected* && $annotations != *mimic.platform.io/skipped* ]]
}
# fmm_cabundles: how many webhooks of mimic-injector have the recorded CA (base64) as their caBundle.
fmm_cabundles() {
  kubectl get mutatingwebhookconfiguration $RELEASE-injector -o json \
    | jq -r --arg ca "$fmm_ca" '[.webhooks[] | select(.clientConfig.caBundle == $ca)] | length'
}
# fmm_ready_pods <label selector>: how many of the pods of the selector in $NS are Ready.
fmm_ready_pods() {
  kubectl -n "$NS" get pods -l "$1" -o json \
    | jq '[.items[] | select(.metadata.deletionTimestamp == null and (.status.conditions // [] | any(.type == "Ready" and .status == "True")))] | length'
}
fmm_three_cabundles() { [[ $(fmm_cabundles) == 3 ]]; }
fmm_controller_selector=app.kubernetes.io/name=mimic-controller

log "fmm_02: the runbook's option A and option B let pods start without a sidecar while the controller is down; the restore puts injection back"
fmm_02_start=$SECONDS
FMM_02_CLEANUP=1
e2e_on_cluster || fail "fmm_02: the current context is not kind-$CLUSTER"
ns_fresh fmm-02-a mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh fmm-02-b mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
ns_fresh fmm-02-p pod-security.kubernetes.io/enforce=privileged
deploy_sleeper fmm-02-a app
deploy_sleeper fmm-02-b app
for fmm_ns in fmm-02-a fmm-02-b; do
  kubectl -n "$fmm_ns" rollout status deploy/app --timeout=3m >/dev/null || fail "fmm_02: app of $fmm_ns did not roll out"
  [[ $(jp "$fmm_ns" "$(live_pods "$fmm_ns" app=app)" '{.spec.initContainers[*].name}') == *mimic-sidecar* ]] \
    || fail "fmm_02: the pod of $fmm_ns is not injected"
done
fmm_02_old_a=$(live_pods fmm-02-a app=app)
fmm_02_old_b=$(live_pods fmm-02-b app=app)

# The state to restore: the values of the release, the controller's replicas, both Secrets and the configuration.
fmm_replicas=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.replicas}')
fmm_02_values=$(helm -n "$NS" get values $RELEASE -o json | jq -S .) || fail "fmm_02: cannot read the values of the release"
fmm_02_tls=$(kubectl -n "$NS" get secret $RELEASE-webhook-tls -o json | jq -S .data) || fail "fmm_02: cannot read mimic-webhook-tls"
fmm_02_ca=$(kubectl -n "$NS" get secret $RELEASE-tls-ca -o json | jq -S .data) || fail "fmm_02: cannot read mimic-tls-ca"
fmm_ca=$(secret_key 'ca\.crt')
[[ -n $fmm_ca && $(fmm_cabundles) == 3 ]] || fail "fmm_02: the 3 webhooks do not carry the CA of the Secret before the stop"
kubectl get mutatingwebhookconfiguration $RELEASE-injector -o name >/dev/null || fail "fmm_02: no mimic-injector before the stop"

# 1. No controller: the webhook fails open (HA-05). A scale-up creates a pod without a sidecar, and no FailedCreate names the webhook.
e2e_on_cluster || fail "fmm_02: the current context is not kind-$CLUSTER, before the scale to 0"
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas=0 >/dev/null
kubectl -n "$NS" wait --for=delete pod -l $fmm_controller_selector --timeout=120s >/dev/null \
  || fail "fmm_02: the controller pods did not go away"
kubectl -n fmm-02-a scale deploy/app --replicas=2 >/dev/null
fmm_wait 30 fmm_live fmm-02-a 2 || fail "fmm_02: the second pod of fmm-02-a was not Running within 30 s with the controller down"
fmm_02_new_a=$(fmm_new_pod fmm-02-a "$fmm_02_old_a")
fmm_no_sidecar fmm-02-a "$fmm_02_new_a" || fail "fmm_02: the pod $fmm_02_new_a has a sidecar or an annotation of mimic with the controller down"
if fmm_failed_create fmm-02-a; then fail "fmm_02: a FailedCreate event names inject.mimic.platform.io in fmm-02-a"; fi

# 2. Option A: remove the label of the namespace, then scale to 3.
kubectl label namespace fmm-02-a mimic.platform.io/inject- >/dev/null
kubectl -n fmm-02-a scale deploy/app --replicas=3 >/dev/null
fmm_wait 30 fmm_live fmm-02-a 3 || fail "fmm_02: option A: the third pod of fmm-02-a was not Running within 30 s"
fmm_02_third_a=$(live_pods fmm-02-a app=app | grep -vx "$fmm_02_old_a" | grep -vx "$fmm_02_new_a" | head -1)
fmm_no_sidecar fmm-02-a "$fmm_02_third_a" || fail "fmm_02: option A: the pod $fmm_02_third_a has a sidecar or an annotation of mimic"

# 3. A bare Pod that carries the pod label is accepted, without a sidecar (the webhook fails open).
fmm_bare() { timeout 5 kubectl -n fmm-02-p run bare --image="$PY" --labels=mimic.platform.io/inject=enabled --command -- sleep 3600 2>&1; }
fmm_02_out=$(fmm_bare) || fail "fmm_02: the bare pod with the label enabled was not accepted within 5 s: $fmm_02_out"
fmm_no_sidecar fmm-02-p bare || fail "fmm_02: the bare pod has a sidecar or an annotation of mimic"

# 4. Option B: delete the configuration.
kubectl -n fmm-02-b scale deploy/app --replicas=2 >/dev/null
e2e_on_cluster || fail "fmm_02: the current context is not kind-$CLUSTER, before the delete of mimic-injector"
kubectl delete mutatingwebhookconfiguration $RELEASE-injector >/dev/null
fmm_wait 30 fmm_live fmm-02-b 2 || fail "fmm_02: option B: the second pod of fmm-02-b was not Running within 30 s"
fmm_02_new_b=$(fmm_new_pod fmm-02-b "$fmm_02_old_b")
fmm_no_sidecar fmm-02-b "$fmm_02_new_b" || fail "fmm_02: option B: the new pod $fmm_02_new_b has a sidecar or an annotation of mimic"
kubectl -n fmm-02-p delete pod bare --now --wait=true >/dev/null
fmm_02_out=$(fmm_bare) || fail "fmm_02: option B: the bare pod was refused: $fmm_02_out"
fmm_no_sidecar fmm-02-p bare || fail "fmm_02: option B: the bare pod carries an annotation of mimic"

# 5. Restore, step 1: the replicas. Without the configuration each controller pod stays unready.
e2e_on_cluster || fail "fmm_02: the current context is not kind-$CLUSTER, before the scale back up"
kubectl -n "$NS" scale deploy/$RELEASE-controller --replicas="$fmm_replicas" >/dev/null
fmm_certificate_warned() {
  local p n=0
  for p in $(kubectl -n "$NS" get pods -l $fmm_controller_selector -o jsonpath='{.items[*].metadata.name}'); do
    found -F 'webhook certificate not in place yet' < <(kubectl -n "$NS" logs "$p") && n=$((n + 1))
  done
  (( n == fmm_replicas ))
}
fmm_wait 60 fmm_certificate_warned || fail "fmm_02: not every controller pod wrote WARN 'webhook certificate not in place yet' within 60 s"
# fmm_readyz <pod>: the HTTP code of /readyz of the controller pod, through a port-forward (000 until it listens).
fmm_readyz() {
  local port=$((29000 + RANDOM % 1000)) pf code=000
  kubectl -n "$NS" port-forward "pod/$1" "$port:8081" >/dev/null 2>&1 &
  pf=$!
  for _ in $(seq 20); do
    code=$(curl -s --max-time 2 -o /dev/null -w '%{http_code}' "localhost:$port/readyz") || code=000
    [[ $code != 000 ]] && break
    sleep 0.5
  done
  kill "$pf" 2>/dev/null || true
  wait "$pf" 2>/dev/null || true
  echo "$code"
}
for fmm_pod in $(kubectl -n "$NS" get pods -l $fmm_controller_selector -o jsonpath='{.items[*].metadata.name}'); do
  [[ $(fmm_readyz "$fmm_pod") == 503 ]] || fail "fmm_02: /readyz of $fmm_pod is not 503 without mimic-injector"
done
[[ $(fmm_ready_pods $fmm_controller_selector) == 0 ]] || fail "fmm_02: a controller pod is Ready without mimic-injector"
if kubectl get mutatingwebhookconfiguration $RELEASE-injector >/dev/null 2>&1; then fail "fmm_02: mimic-injector exists again before the helm upgrade"; fi

# 6. Restore, step 2: helm upgrade with the values of the release, the chart of this run.
e2e_on_cluster || fail "fmm_02: the current context is not kind-$CLUSTER, before the helm upgrade"
fmm_helm_start=$SECONDS
helm upgrade $RELEASE deploy/helm/mimic -n "$NS" --reuse-values --wait --timeout 4m >/dev/null \
  || fail "fmm_02: helm upgrade --reuse-values --wait did not succeed"
(( SECONDS - fmm_helm_start <= 240 )) || fail "fmm_02: helm upgrade took $((SECONDS - fmm_helm_start)) s"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=2m >/dev/null || fail "fmm_02: the controller is not Ready after the upgrade"
[[ $(fmm_ready_pods $fmm_controller_selector) == "$fmm_replicas" ]] || fail "fmm_02: not all $fmm_replicas controller pods are Ready after the upgrade"
[[ $(kubectl get mutatingwebhookconfiguration $RELEASE-injector -o json | jq '.webhooks | length') == 3 ]] \
  || fail "fmm_02: mimic-injector has not 3 webhooks after the upgrade"
fmm_wait 60 fmm_three_cabundles || fail "fmm_02: the caBundle of the 3 webhooks is not the recorded CA within 60 s"

# 7. Nothing else changed.
[[ $(helm -n "$NS" get values $RELEASE -o json | jq -S .) == "$fmm_02_values" ]] || fail "fmm_02: the values of the release changed"
[[ $(kubectl -n "$NS" get secret $RELEASE-webhook-tls -o json | jq -S .data) == "$fmm_02_tls" ]] || fail "fmm_02: mimic-webhook-tls changed"
[[ $(kubectl -n "$NS" get secret $RELEASE-tls-ca -o json | jq -S .data) == "$fmm_02_ca" ]] || fail "fmm_02: mimic-tls-ca changed"

# 8. Restore, steps 3 and 4: the label, then the rollout of the pods without a sidecar.
kubectl label namespace fmm-02-a mimic.platform.io/inject=enabled >/dev/null
for fmm_ns in fmm-02-a fmm-02-b; do
  kubectl -n "$fmm_ns" rollout restart deploy/app >/dev/null
  kubectl -n "$fmm_ns" rollout status deploy/app --timeout=3m >/dev/null || fail "fmm_02: app of $fmm_ns did not roll out after the restore"
  for fmm_pod in $(live_pods "$fmm_ns" app=app); do
    [[ $(jp "$fmm_ns" "$fmm_pod" '{.spec.initContainers[*].name}') == *mimic-sidecar* \
      && $(jp "$fmm_ns" "$fmm_pod" '{.metadata.annotations}') == *mimic.platform.io/injected* ]] \
      || fail "fmm_02: the pod $fmm_pod of $fmm_ns has no sidecar after the restore"
  done
done
kubectl delete namespace fmm-02-a fmm-02-b fmm-02-p --wait=false >/dev/null
FMM_02_CLEANUP=
echo "fmm_02: option A and option B let pods start without a sidecar, the restore put injection back; $((SECONDS - fmm_02_start)) s"

log "fmm_03: a restart of Valkey with persistence keeps the mock; the loss of the keys of front empties it: one WARN, then 599"
fmm_03_start=$SECONDS
FMM_03_CLEANUP=1
e2e_on_cluster || fail "fmm_03: the current context is not kind-$CLUSTER"
ns_fresh fmm-03-users pod-security.kubernetes.io/enforce=privileged
ns_fresh fmm-03 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
for fmm_ns in fmm-03-users fmm-03; do
  kubectl -n "$fmm_ns" create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
done
# One replica from the start: after a scale down, `logs deploy/users` can read the pod that is terminating.
sed 's/^  replicas: 2$/  replicas: 1/' scripts/e2e/apps/users.yaml | kubectl -n fmm-03-users apply -f - >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: front, namespace: fmm-03}
spec: {deployment: front, mode: discovery}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: front, namespace: fmm-03}
spec:
  replicas: 1
  selector: {matchLabels: {app: front}}
  template:
    metadata: {labels: {app: front}}
    spec:
      terminationGracePeriodSeconds: 5
      containers:
        - name: app
          image: $PY
          command: [python3, /code/service.py]
          env: [{name: APP_NAME, value: front}]
          ports: [{name: api, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: api}, periodSeconds: 1}
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
      volumes:
        - {name: code, configMap: {name: apps-code}}
YAML
kubectl -n fmm-03-users rollout status deploy/users --timeout=3m >/dev/null || fail "fmm_03: users did not roll out"
kubectl -n fmm-03 rollout status deploy/front --timeout=3m >/dev/null || fail "fmm_03: front did not roll out"
has_mimic fmm-03 app=front || fail "fmm_03: front was not injected"
fmm_front=$(live_pods fmm-03 app=front)
[[ -n $fmm_front && $(wc -l <<<"$fmm_front") == 1 ]] || fail "fmm_03: front has not exactly one pod"

# fmm_call: one GET of users from the app container of front, through the sidecar: "<status> <x-mimic-miss>".
fmm_call() {
  kubectl -n fmm-03 exec "$fmm_front" -c app -- python3 -c '
import urllib.error, urllib.request
try:
    r = urllib.request.urlopen("http://users.fmm-03-users.svc:8080/users/1", timeout=10)
    print(r.status, r.headers.get("x-mimic-miss", "-"))
except urllib.error.HTTPError as e:
    print(e.code, e.headers.get("x-mimic-miss", "-"))
'
}
# fmm_users_lines: the access lines of users.
fmm_users_lines() {
  local log
  log=$(kubectl -n fmm-03-users logs deploy/users -c app) || return 1
  jq -R -s 'split("\n") | map(fromjson? | select(. != null and .method != null)) | length' <<<"$log"
}
# fmm_metric <series>: the sidecar's value of the exact series of front, 0 when absent.
fmm_metric() {
  local file=$WORK/fmm03-metrics.txt v
  sidecar_scrape fmm-03 "$fmm_front" > "$file" || return 1
  v=$(series "$file" "$1")
  echo "${v:-0}"
}
# fmm_pulls: the pulls of the sidecar that got data (ok) or no change (not_modified).
fmm_pulls() {
  local ok nm
  ok=$(fmm_metric 'mimic_egress_pulls_total{result="ok"}') || return 1
  nm=$(fmm_metric 'mimic_egress_pulls_total{result="not_modified"}') || return 1
  echo $((ok + nm))
}
# fmm_emptied: the WARN lines "mock set emptied" of the sidecar.
fmm_emptied() {
  local log
  log=$(kubectl -n fmm-03 logs "$fmm_front" -c mimic-sidecar) || return 1
  jq -R -s 'split("\n") | map(fromjson? | select(. != null and .message == "mock set emptied")) | length' <<<"$log"
}

# The Service of users is new: `rollout status` can end before kube-proxy has its endpoint, and the connection is refused.
# The first 200 and its access line come before the 5 counted calls.
fmm_reached() { [[ $(fmm_call) == "200 -" ]]; }
fmm_wait 60 fmm_reached || fail "fmm_03: front did not get 200 from users within 60 s"
fmm_logged() { (( $(fmm_users_lines) > 0 )); }
fmm_wait 30 fmm_logged || fail "fmm_03: users wrote no access line for the first 200"
fmm_03_before=$(fmm_users_lines) || fail "fmm_03: cannot read the log of users"
for _ in $(seq 5); do [[ $(fmm_call) == "200 -" ]] || fail "fmm_03: a call of front to users in discovery did not get 200"; done
fmm_03_users=$(fmm_users_lines) || fail "fmm_03: cannot read the log of users"
(( fmm_03_users - fmm_03_before == 5 )) || fail "fmm_03: users wrote $((fmm_03_users - fmm_03_before)) access lines for the 5 calls"
fmm_has_template() {
  sidecar_get fmm-03 "$fmm_front" /egress \
    | jq -e '.authorities["users.fmm-03-users.svc:8080"].endpoints // [] | any("\(.method) \(.template)" == "GET /users/{users_id}")' >/dev/null
}
fmm_wait 160 fmm_has_template || fail "fmm_03: the /egress of front does not list GET /users/{users_id} within a push and two pull intervals"
kubectl -n fmm-03 patch mimicworkload front --type merge -p '{"spec":{"mode":"mock"}}' >/dev/null
fmm_mock_status() { kubectl -n fmm-03 get mimicworkload front -o json | jq -e '.status.mode.mode == "mock" and .status.mode.pods == 1' >/dev/null; }
fmm_wait 150 fmm_mock_status || fail "fmm_03: status.mode does not show 1 pod in mock within two pull intervals"
fmm_03_users=$(fmm_users_lines) || fail "fmm_03: cannot read the log of users"
fmm_03_endpoints=$(fmm_metric mimic_egress_endpoints) || fail "fmm_03: cannot read the sidecar metrics"
(( fmm_03_endpoints >= 1 )) || fail "fmm_03: the sidecar holds no endpoint in mock"

e2e_on_cluster || fail "fmm_03: the current context is not kind-$CLUSTER, before the restart of Valkey"
# Part 1: Valkey restarts. Every call is answered by the mock until Valkey and the controller are Ready again.
fmm_03_exact_before=$(fmm_metric 'mimic_mock_requests_total{result="exact"}') || fail "fmm_03: cannot read the sidecar metrics"
fmm_03_valkey_uid=$(kubectl -n "$NS" get pod $RELEASE-valkey-0 -o jsonpath='{.metadata.uid}')
kubectl -n "$NS" delete pod $RELEASE-valkey-0 --wait=false >/dev/null
fmm_03_calls=0
fmm_03_end=$((SECONDS + 180))
fmm_restored() {
  [[ $(kubectl -n "$NS" get pod $RELEASE-valkey-0 -o jsonpath='{.metadata.uid}') != "$fmm_03_valkey_uid" \
    && $(fmm_ready_pods app.kubernetes.io/name=mimic-valkey) == 1 && $(fmm_ready_pods $fmm_controller_selector) == "$fmm_replicas" ]]
}
while true; do
  [[ $(fmm_call) == "200 -" ]] || fail "fmm_03: part 1: call $((fmm_03_calls + 1)) did not get 200 from the mock"
  fmm_03_calls=$((fmm_03_calls + 1))
  if fmm_restored 2>/dev/null; then break; fi
  (( SECONDS < fmm_03_end )) || fail "fmm_03: part 1: Valkey and the controller were not Ready within 3 min"
  sleep 1
done
[[ $(fmm_metric 'mimic_mock_requests_total{result="exact"}') == $((fmm_03_exact_before + fmm_03_calls)) ]] \
  || fail "fmm_03: part 1: mimic_mock_requests_total{result=\"exact\"} did not increase by the $fmm_03_calls calls"
fmm_03_pulls=$(fmm_pulls) || fail "fmm_03: cannot read the sidecar metrics"
fmm_pulled() { (( $(fmm_pulls) > fmm_03_pulls )); }
fmm_wait 130 fmm_pulled || fail "fmm_03: part 1: no pull after the controller was Ready again within two pull intervals"
[[ $(fmm_emptied) == 0 ]] || fail "fmm_03: part 1: the sidecar wrote 'mock set emptied' after a restart of Valkey with persistence"
[[ $(fmm_users_lines) == "$fmm_03_users" ]] || fail "fmm_03: part 1: users received a call while front was in mock"

# Part 2: the keys of front are lost (Operations.md "Reset"). REDISCLI_AUTH is set in the Valkey container.
kubectl -n "$NS" exec $RELEASE-valkey-0 -- sh -c \
  'valkey-cli --scan --pattern "mimic:v1:{fmm-03/front}:*" | xargs -r valkey-cli DEL' >/dev/null \
  || fail "fmm_03: part 2: cannot delete the keys of fmm-03/front"
kubectl -n "$NS" exec $RELEASE-valkey-0 -- valkey-cli ZREM mimic:v1:workloads fmm-03/front >/dev/null || fail "fmm_03: part 2: ZREM of the workload index"
kubectl -n "$NS" exec $RELEASE-valkey-0 -- valkey-cli ZREM mimic:v1:ns:fmm-03 front >/dev/null || fail "fmm_03: part 2: ZREM of the namespace index"
fmm_one_emptied() { [[ $(fmm_emptied) == 1 ]]; }
fmm_wait 130 fmm_one_emptied || fail "fmm_03: part 2: the sidecar did not write exactly one 'mock set emptied' within two pull intervals ($(fmm_emptied))"
fmm_03_log=$(kubectl -n fmm-03 logs "$fmm_front" -c mimic-sidecar) || fail "fmm_03: cannot read the sidecar log"
[[ $(jq -R -s 'split("\n") | map(fromjson? | select(. != null and .message == "mock set emptied" and .endpoints == '"$fmm_03_endpoints"')) | length' <<<"$fmm_03_log") == 1 ]] \
  || fail "fmm_03: part 2: the WARN 'mock set emptied' does not carry endpoints $fmm_03_endpoints"
[[ $(fmm_metric 'mimic_egress_pulls_total{result="emptied"}') == 1 ]] || fail "fmm_03: part 2: mimic_egress_pulls_total{result=\"emptied\"} is not 1"
fmm_03_miss_before=$(fmm_metric 'mimic_mock_miss_total{reason="authority"}') || fail "fmm_03: cannot read the sidecar metrics"
for _ in $(seq 5); do [[ $(fmm_call) == "599 1" ]] || fail "fmm_03: part 2: a call after the loss did not get 599 with x-mimic-miss: 1"; done
[[ $(fmm_metric 'mimic_mock_miss_total{reason="authority"}') == $((fmm_03_miss_before + 5)) ]] \
  || fail "fmm_03: part 2: mimic_mock_miss_total{reason=\"authority\"} did not increase by 5"
[[ $(fmm_users_lines) == "$fmm_03_users" ]] || fail "fmm_03: users received a call while front was in mock"
[[ $(fmm_emptied) == 1 ]] || fail "fmm_03: part 2: more than one 'mock set emptied'"
kubectl delete namespace fmm-03 fmm-03-users --wait=false >/dev/null
FMM_03_CLEANUP=
echo "fmm_03: $fmm_03_calls calls were answered by the mock during the restart of Valkey; the loss of the keys gave one WARN and 599; $((SECONDS - fmm_03_start)) s"

# --- Production overlay (#438, spec §12.18 CHT-08) -------------------------------------------------------------------
# One install with deploy/helm/mimic/values-production.yaml, last so that the sections above see the defaults. The
# overlay's values are kept, except these kind adaptations (each is about what kind does not have):
#   image.digest, inject.initImage.digest: empty. The images are built here and loaded by tag (install sets the tag,
#     pullPolicy Never).
#   networkPolicy.webhookFrom: null (the chart default, any source). The overlay's documentation CIDR is not the address
#     the kind control plane calls the webhook from.
#   metrics.serviceMonitor, metrics.podMonitor: off. kind has no Prometheus Operator CRDs.
#   valkey.persistence.size: 4Gi, the size of the claim this cluster already has. A StatefulSet's claim template is
#     immutable (wiki Install, #293), so an 8Gi overlay cannot be applied over the default install.
#   valkey.resources: 20m/64Mi requests and 500m/128Mi limits. The overlay's 1.5Gi request is for 3 pods of a production node; the
#     kind node runs the 3 Valkey pods (valkey.ha.enabled, HA-14) next to everything else. maxmemory follows the limit (75 %).
#   The PriorityClass mimic-critical is created here: the chart does not create it.
# ha_14 setup (HA-14): a deployment with data in the store before the overlay turns Valkey into 3 pods. Its namespace stays until the
# section ha_14 below, after cht_08.
}

sec_prod_valkey_ha() {
log "ha_14: a deployment with stored data exists before the upgrade to Valkey HA"
HA_14_CLEANUP=1
ns_fresh ha-14 mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=privileged
kubectl -n ha-14 create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: app, namespace: ha-14}
spec: {deployment: app, mode: discovery}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: app, namespace: ha-14}
spec:
  replicas: 1
  selector: {matchLabels: {app: app}}
  template:
    metadata: {labels: {app: app}}
    spec:
      terminationGracePeriodSeconds: 5
      containers:
        - name: app
          image: $PY
          command: [python3, /code/service.py]
          env: [{name: APP_NAME, value: app}]
          ports: [{name: api, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: api}, periodSeconds: 1}
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
      volumes:
        - {name: code, configMap: {name: apps-code}}
---
apiVersion: v1
kind: Service
metadata: {name: app, namespace: ha-14}
spec:
  selector: {app: app}
  ports: [{name: api, port: 8080, targetPort: api}]
YAML
deploy_sleeper ha-14 client "mimic.platform.io/inject: disabled"
for ha_14_d in app client; do kubectl -n ha-14 rollout status deploy/$ha_14_d --timeout=3m >/dev/null || fail "ha_14: $ha_14_d did not roll out"; done
ha_injected ha-14 "$(live_pods ha-14 app=app)" || fail "ha_14: app is not injected"
# ha_14_requests: 5 requests to app, from the client (a pod without a sidecar), so that the sidecar of app has data to push.
ha_14_requests() {
  kubectl -n ha-14 exec deploy/client -c app -- python3 -c '
import urllib.request
for n in range(5):
    urllib.request.urlopen("http://app.ha-14.svc:8080/users/%d" % n, timeout=10).read()'
}
# ha_14_listed: GET /v1/workloads lists ha-14/app (read API of the first controller pod, through a port-forward).
ha_14_listed() { curl -fs --max-time 5 localhost:18082/v1/workloads | jq -e '[.workloads[] | select(.namespace == "ha-14" and .deployment == "app")] | length == 1' >/dev/null; }
# Wait for app.ha-14.svc endpoints and kube-proxy programming after rollout status.
ha_wait 30 ha_14_requests || fail "ha_14: the requests to app failed"
ui_forward
for _ in $(seq 45); do ha_14_listed && break; ha_14_requests >/dev/null 2>&1 || true; sleep 2; done
ha_14_listed || fail "ha_14: /v1/workloads does not list ha-14/app before the upgrade"

log "cht_08: helm upgrade with the production overlay"
kubectl apply -f - >/dev/null <<YAML
apiVersion: scheduling.k8s.io/v1
kind: PriorityClass
metadata: {name: mimic-critical}
value: 1000000
description: mimic production overlay, e2e only
YAML
# Upgrading from single Valkey to valkey.ha.enabled=true cannot change spec.serviceName or
# spec.podManagementPolicy in place (HA-13, docs/wiki/Operations.md): orphan-delete the single
# StatefulSet once so helm upgrade recreates it and reuses the existing PVC.
if cht_08_pmp=$(kubectl -n "$NS" get statefulset "$RELEASE-valkey" -o jsonpath='{.spec.podManagementPolicy}' 2>/dev/null) \
  && [[ $cht_08_pmp != Parallel ]]; then
  kubectl -n "$NS" delete statefulset "$RELEASE-valkey" --cascade=orphan >/dev/null
fi
install -f deploy/helm/mimic/values-production.yaml \
  --set image.digest= --set inject.initImage.digest= --set networkPolicy.webhookFrom=null \
  --set metrics.serviceMonitor.enabled=false --set metrics.podMonitor.enabled=false \
  --set valkey.persistence.size=4Gi \
  --set valkey.resources.requests.cpu=20m --set valkey.resources.requests.memory=64Mi \
  --set valkey.resources.limits.cpu=500m --set valkey.resources.limits.memory=128Mi \
  || fail "cht_08: helm upgrade with the production overlay"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m
kubectl -n "$NS" rollout status statefulset/$RELEASE-valkey --timeout=4m
[[ $(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.status.readyReplicas}') == 3 ]] \
  || fail "cht_08: the controller does not run 3 Ready replicas"
[[ $(kubectl -n "$NS" get pdb $RELEASE-controller -o jsonpath='{.spec.maxUnavailable}') == 1 ]] \
  || fail "cht_08: the PodDisruptionBudget is not maxUnavailable 1"
[[ $(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.template.spec.topologySpreadConstraints[*].topologyKey}') == "topology.kubernetes.io/zone kubernetes.io/hostname" ]] \
  || fail "cht_08: the controller has no zone and hostname spread constraints"
[[ $(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.template.spec.priorityClassName}') == mimic-critical ]] \
  || fail "cht_08: the controller has no priority class mimic-critical"
[[ $(kubectl -n "$NS" get statefulset $RELEASE-valkey -o jsonpath='{.spec.template.spec.priorityClassName}') == mimic-critical ]] \
  || fail "cht_08: Valkey has no priority class mimic-critical"
admin_forward
[[ $(curl -s -o /dev/null -w '%{http_code}' localhost:18081/readyz) == 200 ]] || fail "cht_08: /readyz not 200 with the overlay"
echo "cht_08: the overlay install runs 3 Ready controllers, with the PDB, spread constraints and priority class"

# --- Valkey HA on the overlay install (#635, spec §12.36 HA-14) ----------------------------------------------------------
# The overlay turned Valkey into 3 pods with a Sentinel each (cht_08 above; the kind adaptation there makes their resources small).
log "ha_14: a forced failover and the deletion of the primary keep the store, the controller's readiness and injection"
ha_14_start=$SECONDS
# ha_14_writes: mimic_store_writes_total{result="ok"} summed over the controller pods.
ha_14_writes() {
  local p v sum=0
  for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o jsonpath='{.items[*].metadata.name}'); do
    v=$(ha_metric "$p" 'mimic_store_writes_total{result="ok"}')
    v=${v%.*}
    sum=$((sum + ${v:-0}))
  done
  echo "$sum"
}
# ha_14_role <valkey pod>: the first word of ROLE of the Valkey container (the password is in the container's env).
ha_14_role() {
  local out
  out=$(kubectl -n "$NS" exec "$1" -c valkey -- valkey-cli --raw ROLE) || return 1
  echo "${out%%$'\n'*}"
}
# ha_14_masters: the names of the Valkey pods whose ROLE is master, one per line.
ha_14_masters() {
  local p r
  for p in $RELEASE-valkey-0 $RELEASE-valkey-1 $RELEASE-valkey-2; do
    r=$(ha_14_role "$p" 2>/dev/null) || continue
    [[ $r != master ]] || echo "$p"
  done
}
ha_14_one_master() { [[ $(ha_14_masters | wc -l) == 1 ]]; }
ha_14_new_master() { local m; m=$(ha_14_masters); [[ $(wc -l <<<"$m") == 1 && $m != "$ha_14_primary" ]]; }
ha_14_valkey_ready() { [[ $(kubectl -n "$NS" get statefulset $RELEASE-valkey -o jsonpath='{.status.readyReplicas}') == 3 ]]; }
# ha_14_pushed <before>: the controllers' ok writes increased; sends requests so that the sidecar has data to push.
ha_14_pushed() { ha_14_requests >/dev/null 2>&1 || true; (( $(ha_14_writes) > $1 )); }

kubectl -n "$NS" rollout status statefulset/$RELEASE-valkey --timeout=4m >/dev/null || fail "ha_14: the Valkey StatefulSet did not roll out"
kubectl -n "$NS" rollout status deploy/$RELEASE-controller --timeout=3m >/dev/null || fail "ha_14: the controller did not roll out"
ha_14_replicas=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.spec.replicas}')
# 1. The data of the one-pod Valkey is still there.
ui_forward
ha_wait 60 ha_14_listed || fail "ha_14: /v1/workloads does not list ha-14/app after the upgrade to 3 Valkey pods"

# 2. 3 pods Ready, one primary with 2 replicas.
ha_wait 180 ha_14_valkey_ready || fail "ha_14: the 3 Valkey pods are not Ready within 3 min"
ha_wait 60 ha_14_one_master || fail "ha_14: ROLE gives master on $(ha_14_masters | wc -l) pods, not exactly one"
ha_14_primary=$(ha_14_masters)
ha_14_info=$(kubectl -n "$NS" exec "$ha_14_primary" -c valkey -- valkey-cli --raw INFO replication) || fail "ha_14: INFO replication failed"
found -F 'connected_slaves:2' <<<"$ha_14_info" || fail "ha_14: $ha_14_primary has not connected_slaves:2"

# The readyReplicas of the controller, once a second, through steps 3 and 4.
ha_14_ready=$WORK/ha14-ready.log
: > "$ha_14_ready"
( while true; do
    r=$(kubectl -n "$NS" get deploy $RELEASE-controller -o jsonpath='{.status.readyReplicas}' 2>/dev/null) || r=error
    echo "${r:-0}" >> "$ha_14_ready"
    sleep 1
  done ) &
ha_14_poll=$!
PIDS+=("$ha_14_poll")

# 3. A forced failover.
ha_14_before=$(ha_14_writes)
ha_14_failover=$(kubectl -n "$NS" exec $RELEASE-valkey-0 -c valkey -- valkey-cli --raw -p 26379 SENTINEL FAILOVER mimic) \
  && [[ $ha_14_failover == OK ]] || fail "ha_14: SENTINEL FAILOVER failed (got: $ha_14_failover)"
ha_wait 30 ha_14_new_master || fail "ha_14: no other pod is the only primary within 30 s of the failover"
ha_14_all_up() { ha_all_up 1; }
ha_wait 30 ha_14_all_up || fail "ha_14: mimic_valkey_up is not 1 on each controller pod within 30 s of the new primary"
ha_wait 60 ha_14_pushed "$ha_14_before" || fail "ha_14: no push was applied after the failover"
# The configuration files keep the mode 600 after the failover (#638): Valkey and the Sentinel wrote them again.
for ha_14_pod in $RELEASE-valkey-0 $RELEASE-valkey-1 $RELEASE-valkey-2; do
  [[ $(kubectl -n "$NS" exec "$ha_14_pod" -c valkey -- stat -c %a /etc/valkey/valkey.conf) == 600 ]] || fail "ha_14: valkey.conf of $ha_14_pod is not mode 600"
  [[ $(kubectl -n "$NS" exec "$ha_14_pod" -c sentinel -- stat -c %a /etc/sentinel/sentinel.conf) == 600 ]] || fail "ha_14: sentinel.conf of $ha_14_pod is not mode 600"
done

# 4. The primary pod is deleted. A pod created meanwhile is injected.
ha_14_primary=$(ha_14_masters)
ha_14_before=$(ha_14_writes)
kubectl -n "$NS" delete pod "$ha_14_primary" --wait=false >/dev/null
kubectl -n ha-14 scale deploy/app --replicas=2 >/dev/null
ha_wait 60 ha_14_pushed "$ha_14_before" || fail "ha_14: no push was applied within 60 s of the deletion of the primary"
ha_14_two() { [[ $(kubectl -n ha-14 get deploy app -o jsonpath='{.status.readyReplicas}') == 2 ]]; }
ha_wait 120 ha_14_two || fail "ha_14: the second pod of app is not Ready within 2 min of the deletion of the primary"
for ha_14_pod in $(live_pods ha-14 app=app); do ha_injected ha-14 "$ha_14_pod" || fail "ha_14: the pod $ha_14_pod has no sidecar during the failover"; done
ha_wait 180 ha_14_valkey_ready || fail "ha_14: the 3 Valkey pods are not Ready again within 3 min"
# A pod back within down-after-milliseconds (5 s) is never seen down: no failover, and it stays the one primary (#665).
ha_14_replica_back() { [[ $(ha_14_role "$ha_14_primary") =~ ^(slave|master)$ ]] && ha_14_one_master; }
ha_wait 180 ha_14_replica_back || {
  for ha_14_pod in $RELEASE-valkey-0 $RELEASE-valkey-1 $RELEASE-valkey-2; do
    echo "ha_14: ROLE of $ha_14_pod: $(kubectl -n "$NS" exec "$ha_14_pod" -c valkey -- valkey-cli --raw ROLE 2>&1 | tr '\n' ' ')" >&2
  done
  echo "ha_14: SENTINEL MASTERS: $(kubectl -n "$NS" exec $RELEASE-valkey-0 -c valkey -- valkey-cli --raw -p 26379 SENTINEL MASTERS 2>&1 | tr '\n' ' ')" >&2
  fail "ha_14: the deleted pod $ha_14_primary has no role, or there is not exactly one primary, within 3 min"
}

# 5. The controller stayed Ready.
kill "$ha_14_poll" 2>/dev/null || true
wait "$ha_14_poll" 2>/dev/null || true
ha_14_bad=$(grep -vxc "$ha_14_replicas" "$ha_14_ready" || true)
[[ -s $ha_14_ready && $ha_14_bad == 0 ]] || fail "ha_14: readyReplicas of the controller was not $ha_14_replicas at $ha_14_bad of $(wc -l < "$ha_14_ready") reads"

# 6. A pod of the release namespace without the controller labels gets no answer on the Sentinel port.
ha_14_ip=$(jp "$NS" "$RELEASE-valkey-0" '{.status.podIP}' 2>/dev/null || kubectl -n "$NS" get pod $RELEASE-valkey-0 -o jsonpath='{.status.podIP}')
kubectl -n "$NS" delete pod ha-14-probe --ignore-not-found --wait=true >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: ha-14-probe, namespace: $NS}
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: RuntimeDefault}}
  containers:
    - name: ha-14-probe
      image: $PY
      command:
        - python3
        - -u
        - -c
        - |
          import socket, sys
          s = socket.socket()
          s.settimeout(5)
          try:
              s.connect((sys.argv[1], 26379))
              print("connected", flush=True)
          except OSError:
              print("blocked", flush=True)
        - "$ha_14_ip"
      securityContext: {allowPrivilegeEscalation: false, readOnlyRootFilesystem: true, capabilities: {drop: [ALL]}}
YAML
kubectl -n "$NS" wait --for=jsonpath='{.status.phase}'=Succeeded pod/ha-14-probe --timeout=60s >/dev/null 2>&1 \
  || kubectl -n "$NS" wait --for=jsonpath='{.status.phase}'=Failed pod/ha-14-probe --timeout=5s >/dev/null 2>&1 || true
ha_14_probe=$(kubectl -n "$NS" logs ha-14-probe 2>&1 || true)
kubectl -n "$NS" delete pod ha-14-probe --wait=false >/dev/null
[[ $ha_14_probe == *blocked* ]] || fail "ha_14: a pod without the controller labels reached port 26379 of a Valkey pod: $ha_14_probe"
kubectl delete namespace ha-14 --wait=false >/dev/null
HA_14_CLEANUP=
echo "ha_14: the failover and the deletion of the primary kept the store, the readiness and injection; $((SECONDS - ha_14_start)) s"


}

run_suite() {
  local sec
  for sec in "$@"; do
    ensure_baseline_chart
    "$sec"
  done
}

e2e_bootstrap
if [[ -n $E2E_SECTION ]]; then
  run_suite "$E2E_SECTION"
else
  case "$E2E_SUITE" in
    all)
      run_suite "${SUITE_CORE[@]}"
      run_suite "${SUITE_DISCOVERY[@]}"
      run_suite "${SUITE_MOCK[@]}"
      run_suite "${SUITE_MESH[@]}"
      run_suite "${SUITE_RESILIENCE[@]}"
      ;;
    core)
      run_suite "${SUITE_CORE[@]}"
      ;;
    discovery)
      run_suite "${SUITE_DISCOVERY[@]}"
      ;;
    mock)
      run_suite "${SUITE_MOCK[@]}"
      ;;
    mesh)
      run_suite "${SUITE_MESH[@]}"
      ;;
    resilience)
      run_suite "${SUITE_RESILIENCE[@]}"
      ;;
  esac
fi

log "e2e passed on kubernetes $server (suite: ${E2E_SECTION:-$E2E_SUITE})"
