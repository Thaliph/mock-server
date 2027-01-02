#!/usr/bin/env bash
# The mimic Gateway on a kind cluster of its own (spec §12.47 GW-23 to GW-28, #456, and GW-63 to GW-66, #457; the audit fixes #574, #575, #576).
# Usage: CLUSTER=<name> [NODE_IMAGE=kindest/node:…] [KEEP_CLUSTER=0|1] [SKIP_BUILD=0|1] [TAG=…] [IMAGE=…] [INIT_IMAGE=…]
#        scripts/e2e-gateway.sh
# The script creates the cluster and deletes it on exit (KEEP_CLUSTER=1: only its namespaces). Exit 2 on a usage error.
set -euo pipefail
cd "$(dirname "$0")/.."

if (( $# > 0 )); then
  sed -n '3,4s/^# //p' "$0" >&2
  exit 2
fi

CLUSTER=${CLUSTER:-}
case $CLUSTER in
  "" | mimic-e2e | mimic-bench | mimic-autoscaling)
    echo "FAIL CLUSTER must be set to a name of its own (never mimic-e2e, mimic-bench or mimic-autoscaling)" >&2
    exit 2
    ;;
esac

# The cleanup below deletes $CLUSTER, so never adopt a cluster that already exists. A kind error stops the run here.
clusters=$(kind get clusters)
if grep -qx -- "$CLUSTER" <<<"$clusters"; then
  echo "FAIL kind cluster $CLUSTER already exists; use a new CLUSTER name (this script deletes its cluster on exit)" >&2
  exit 2
fi

NS=mimic-system
RELEASE=mimic
CTL=system:serviceaccount:mimic-system:mimic-controller
POLICY="ValidatingAdmissionPolicy 'mimic-gateway' with binding 'mimic-gateway' denied request"
TAG=${TAG:-gw-$(git rev-parse --short HEAD 2>/dev/null || echo dev)}
IMAGE=${IMAGE:-ghcr.io/thaliph/mimic:$TAG}
INIT_IMAGE=${INIT_IMAGE:-ghcr.io/thaliph/mimic-init:$TAG}
KEEP_CLUSTER=${KEEP_CLUSTER:-0}
SKIP_BUILD=${SKIP_BUILD:-0}
NAMESPACES=(gw-e2e gw-e2e-other gw-e2e-bound gw-e2e-client gw-e2e-psa)

BUILT=0
WORK=$(mktemp -d)

log() { echo "==> $*"; }

# shellcheck source=scripts/e2e/lib.sh
source scripts/e2e/lib.sh

cleanup() {
  if [[ $KEEP_CLUSTER == 1 && -n ${E2E_KUBECONFIG:-} ]] && e2e_on_cluster; then
    kubectl delete namespace "${NAMESPACES[@]}" --ignore-not-found --wait=false --request-timeout=20s >/dev/null 2>&1 || true
  fi
  if [[ $BUILT == 1 ]]; then
    docker rmi "$IMAGE" "$INIT_IMAGE" >/dev/null 2>&1 || true
  fi
  rm -rf "$WORK"
  if [[ $KEEP_CLUSTER != 1 ]]; then
    timeout 120 kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true
  fi
  e2e_kubeconfig_cleanup
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- helpers ---------------------------------------------------------------------------------------------------------
# gw_fail <text>: the FAIL line, then the Gateways with their status, the gateway pods, both controller logs and the
# last events. No other object body. Exit 1.
gw_fail() {
  echo "FAIL $*" >&2
  {
    echo "--- Gateways (status)"
    kubectl get gateways.gateway.networking.k8s.io -A -o json \
      | jq -c '.items[] | {namespace: .metadata.namespace, name: .metadata.name, status}'
    echo "--- gateway pods"
    kubectl get pods -A -l app.kubernetes.io/name=mimic-gateway -o wide
    echo "--- controller logs"
    kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --prefix --tail=50
    echo "--- events"
    kubectl get events -A --sort-by=.lastTimestamp | tail -n 15
  } >&2 2>&1 || true
  exit 1
}

# gw_cond <ns> <kind/name> <type>: "<status> <reason>" of the condition; "" when absent; "stale" when its
# observedGeneration is not metadata.generation.
gw_cond() {
  local args=()
  [[ -z $1 ]] || args=(-n "$1")
  kubectl "${args[@]}" get "$2" -o json | jq -r --arg t "$3" '
    .metadata.generation as $g | ([.status.conditions[]? | select(.type == $t)] | first) as $c
    | if $c == null then "" elif ($c.observedGeneration // $g) != $g then "stale" else "\($c.status) \($c.reason)" end'
}

# gw_admitted <id> <file>: the controller's server dry run of the file is admitted.
gw_admitted() {
  local out
  out=$(kubectl --as="$CTL" create --dry-run=server -f "$2" 2>&1) || gw_fail "gw_27: $1: $out"
}

# gw_refused <id> <part> <kubectl args...>: the command, as the controller, fails, and its output holds $POLICY and <part>.
gw_refused() {
  local id=$1 part=$2 out
  shift 2
  if out=$(kubectl --as="$CTL" "$@" 2>&1); then gw_fail "gw_27: $id was admitted"; fi
  found -F -e "$POLICY" <<<"$out" || gw_fail "gw_27: $id: $out"
  found -F -e "$part" <<<"$out" || gw_fail "gw_27: $id: $out"
}

# gw_jq <base> <filter> <out>: the base object of $WORK, changed by the filter (with as_gateway, $ref, $repo, $tag).
gw_jq() {
  jq --arg ref "$ref" --arg repo "$repo" --arg tag "$TAG" "$JQ_DEFS $2" "$WORK/$1.json" > "$3"
}

# gw_case <id> <part> <base> <filter>: the filter on $WORK/<base>.json, then gw_refused … create --dry-run=server.
gw_case() {
  gw_jq "$3" "$4" "$WORK/case.json" || gw_fail "gw_27: $1: the filter does not apply: $4"
  gw_refused "$1" "$2" create --dry-run=server -f "$WORK/case.json"
}

# can_i <yes|no> <args...>: `kubectl auth can-i` as the controller answers <yes|no>.
can_i() {
  local want=$1 got
  shift
  got=$(kubectl auth can-i --as="$CTL" "$@" 2>/dev/null) || true
  [[ $got == "$want" ]]
}
# gw_can <yes|no> <desc> <args...>: as can_i, a mismatch fails.
gw_can() {
  local want=$1 desc=$2
  shift 2
  can_i "$want" "$@" || gw_fail "gw_26: $desc (want $want, got '$(kubectl auth can-i --as="$CTL" "$@" 2>/dev/null || true)')"
}

# gw_http <url>: from container curl, "<status> <x-mimic-error or -> <content-length or ->".
gw_http() {
  local head
  head=$(timeout 90 kubectl -n gw-e2e-client exec client -c curl -- curl -sS -D - -o /dev/null --max-time 5 "$1") || return 1
  awk 'NR == 1 { s = $2 } tolower($1) == "x-mimic-error:" { e = $2 } tolower($1) == "content-length:" { l = $2 }
    END { printf "%s %s %s\n", s, (e == "" ? "-" : e), (l == "" ? "-" : l) }' <<<"${head//$'\r'/}"
}

# gw_restarts: the sum of restartCount over the gateway pods in gw-e2e.
gw_restarts() {
  kubectl -n gw-e2e get pods -l app.kubernetes.io/name=mimic-gateway -o json \
    | jq '[.items[].status.containerStatuses[]?.restartCount] | add // 0'
}

# gw_py <timeout> <args...>: scripts/e2e/apps/gateway_client.py in container py of the client pod.
gw_py() {
  local t=$1
  shift
  timeout "$t" kubectl -n gw-e2e-client exec client -c py -- python3 /app/gateway_client.py "$@"
}

# gw_apply_gateway <ns> <name> <listener JSON>: a Gateway of class mimic with one listener.
gw_apply_gateway() {
  jq -n --arg ns "$1" --arg name "$2" --argjson listener "$3" '{apiVersion: "gateway.networking.k8s.io/v1", kind: "Gateway",
    metadata: {namespace: $ns, name: $name}, spec: {gatewayClassName: "mimic", listeners: [$listener]}}' \
    | kubectl apply -f - >/dev/null
}

# gw_versions: the resource versions of the Gateway web, its Deployment and its Service, one line.
gw_versions() {
  kubectl -n gw-e2e get gateway/web deploy/web-mimic svc/web-mimic -o json \
    | jq -r '[.items[] | .kind + "/" + .metadata.name + "=" + .metadata.resourceVersion] | join(" ")'
}

# gw_rollout <id>: deploy/web-mimic is rolled and only its new pods are left. `rollout status` ends while an old pod
# still drains (MIMIC_GATEWAY_DRAIN_DELAY): it does not listen on a new port, and kube-proxy can still send it a
# connection.
gw_no_old_pods() {
  kubectl -n gw-e2e get pods -l mimic.platform.io/gateway=web -o json \
    | jq -e '.items | length == 2 and all(.metadata.deletionTimestamp == null)' >/dev/null
}
gw_rollout() {
  kubectl -n gw-e2e rollout status deploy/web-mimic --timeout=60s >/dev/null || gw_fail "$1: deploy/web-mimic rollout did not finish"
  wait_for 60 gw_no_old_pods || gw_fail "$1: an old gateway pod is still there 60 s after the rollout"
}

# controllers_ready: the number of Ready controller pods that are not being deleted.
controllers_ready() {
  kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o json \
    | jq '[.items[] | select(.metadata.deletionTimestamp == null)
           | select(any(.status.conditions[]?; .type == "Ready" and .status == "True"))] | length'
}

# --- set-up ----------------------------------------------------------------------------------------------------------
e2e_cluster_up
e2e_load_images

digest=$(e2e_image_digest "$IMAGE" || true)
[[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || gw_fail "gw_27: no digest of $IMAGE on the node (got '$digest')"
repo=${IMAGE%:*}
ref="$repo@$digest"
# The chart pulls the image by digest and pullPolicy is Never: containerd knows the image by its tag only, so the node
# gets the digest reference as an alias of the same image.
docker exec "$CLUSTER-control-plane" ctr -n k8s.io images tag --force "$IMAGE" "$ref" >/dev/null

# The Gateway API standard CRDs pinned by scripts/e2e.sh (RTE-25): one pin, read from there. Never deleted here: the
# cluster goes anyway.
gw_version=$(sed -n 's/^gw_version=//p' scripts/e2e.sh)
gw_sha256=$(sed -n 's/^gw_sha256=//p' scripts/e2e.sh)
[[ -n $gw_version && $gw_sha256 =~ ^[0-9a-f]{64}$ ]] || gw_fail "the Gateway API pin of scripts/e2e.sh is not readable"
curl -fsSL --max-time 120 -o "$WORK/gateway-standard.yaml" \
  "https://github.com/kubernetes-sigs/gateway-api/releases/download/$gw_version/standard-install.yaml" \
  || gw_fail "cannot download the Gateway API $gw_version standard CRDs"
[[ $(sha256sum "$WORK/gateway-standard.yaml" | cut -d' ' -f1) == "$gw_sha256" ]] \
  || gw_fail "the Gateway API $gw_version standard CRDs do not match the pinned digest"
kubectl apply --server-side -f "$WORK/gateway-standard.yaml" >/dev/null
kubectl wait --for=condition=Established --timeout=60s \
  crd/gateways.gateway.networking.k8s.io crd/gatewayclasses.gateway.networking.k8s.io >/dev/null

for ns in "$NS" "${NAMESPACES[@]}"; do
  kubectl create namespace "$ns" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
done
kubectl label --overwrite namespace gw-e2e \
  mimic.platform.io/inject=enabled pod-security.kubernetes.io/enforce=restricted >/dev/null

GW_VALUES=(--set image.digest="$digest" --set gateway.enabled=true --set 'gateway.namespaces={gw-e2e}'
  --set-json 'gateway.admittedAnnotations=["example.com/neg"]'
  --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false)

log "gw_27: the API server admits the rendered policy (server dry run)"
helm template "$RELEASE" deploy/helm/mimic -n "$NS" --show-only templates/gateway.yaml \
  --set image.repository="$repo" --set image.tag="$TAG" "${GW_VALUES[@]}" \
  --api-versions gateway.networking.k8s.io/v1/Gateway --api-versions gateway.networking.k8s.io/v1/GatewayClass \
  > "$WORK/gateway.yaml" || gw_fail "gw_27: the gateway template does not render"
out=$(kubectl create --dry-run=server -f "$WORK/gateway.yaml" 2>&1) \
  || gw_fail "gw_27: the API server refuses the gateway template: $out"

log "helm install with gateway.enabled"
e2e_helm_install "$RELEASE" "$NS" "$IMAGE" "$INIT_IMAGE" "${GW_VALUES[@]}" >/dev/null

kubectl -n gw-e2e-client create configmap gateway-client --from-file=gateway_client.py=scripts/e2e/apps/gateway_client.py >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: client, namespace: gw-e2e-client}
spec:
  terminationGracePeriodSeconds: 1
  containers:
    - {name: curl, image: "$(scripts/pinned-image.sh e2e-curl)", command: [sleep, "3600"]}
    - name: py
      image: "$(scripts/pinned-image.sh e2e-app)"
      command: [sleep, "3600"]
      volumeMounts: [{name: code, mountPath: /app, readOnly: true}]
  volumes:
    - {name: code, configMap: {name: gateway-client}}
YAML
kubectl -n gw-e2e-client wait --for=condition=Ready pod/client --timeout=120s >/dev/null || gw_fail "the client pod is not Ready"

# --- GW-27: the admission policy -------------------------------------------------------------------------------------
# The base objects: the goldens of mimic_core, in gw-e2e, the Deployment with the image under test.
golden=crates/mimic-core/src/gateway/golden
jq --arg ref "$ref" '.metadata.namespace = "gw-e2e" | .spec.template.spec.containers[0].image = $ref' \
  "$golden/deployment.json" > "$WORK/deployment.json"
jq '.metadata.namespace = "gw-e2e"' "$golden/service.json" > "$WORK/service.json"
jq '.metadata.namespace = "gw-e2e"' "$golden/pod_disruption_budget.json" > "$WORK/pdb.json"
# as_gateway(g): the object of the Gateway g: its name, labels, owner reference, selectors and pod label.
JQ_DEFS='def as_gateway(g): .metadata.name = (g + "-mimic")
  | .metadata.labels["mimic.platform.io/gateway"] = g | .metadata.labels["gateway.networking.k8s.io/gateway-name"] = g
  | .metadata.ownerReferences[0].name = g
  | if .kind == "Deployment" then
      .spec.selector.matchLabels["mimic.platform.io/gateway"] = g
      | .spec.template.metadata.labels["mimic.platform.io/gateway"] = g
      | .spec.template.spec.topologySpreadConstraints[0].labelSelector.matchLabels["mimic.platform.io/gateway"] = g
    elif .kind == "Service" then .spec.selector["mimic.platform.io/gateway"] = g
    else .spec.selector.matchLabels["mimic.platform.io/gateway"] = g end;'
P='.spec.template.spec'
C='.spec.template.spec.containers[0]'

# args_refused: the args case is refused by the policy.
args_refused() {
  local out
  gw_jq deployment "$C.args = [\"--x\"]" "$WORK/args.json" || return 1
  if out=$(kubectl --as="$CTL" create --dry-run=server -f "$WORK/args.json" 2>&1); then return 1; fi
  found -F -e "$POLICY" <<<"$out" && found -F -e "args must be absent" <<<"$out"
}
policy_observed() {
  kubectl get validatingadmissionpolicy mimic-gateway -o json | jq -e '.status.observedGeneration == .metadata.generation' >/dev/null
}
log "gw_27: the policy is enforced and type checked"
wait_for 30 args_refused || gw_fail "gw_27: the policy mimic-gateway is not enforced"
wait_for 30 policy_observed || gw_fail "gw_27: the policy mimic-gateway has no type check of its generation"
warnings=$(kubectl get validatingadmissionpolicy mimic-gateway -o json | jq -c '.status.typeChecking.expressionWarnings // []')
[[ $warnings == "[]" ]] || gw_fail "gw_27: type warnings: $warnings"

log "gw_27: the generated objects are admitted"
for base in deployment service pdb; do gw_admitted "the $base" "$WORK/$base.json"; done
for n in 1 10; do
  gw_jq deployment ".spec.replicas = $n" "$WORK/replicas.json"
  gw_admitted "the deployment with $n replicas" "$WORK/replicas.json"
done
gw_jq deployment '.metadata.annotations = {"example.com/neg": "x"}' "$WORK/admitted.json"
gw_admitted "the deployment with an annotation of gateway.admittedAnnotations" "$WORK/admitted.json"

log "gw_27: each case is refused, naming its field"
img="image must be the mimic image"
gw_case "another digest" "$img" deployment "$C.image = \$repo + \"@sha256:$(printf '1%.0s' {1..64})\""
gw_case "the tag" "$img" deployment "$C.image = \$repo + \":\" + \$tag"
gw_case "args" "args must be absent" deployment "$C.args = [\"--x\"]"
gw_case "a second container" "exactly one container" deployment "$P.containers += [{name: \"side\", image: \$ref}]"
gw_case "an init container" "no init or ephemeral container" deployment "$P.initContainers = [{name: \"init\", image: \$ref}]"
gw_case "valueFrom" "env must hold literal values" deployment \
  "$C.env |= map(if .name == \"MIMIC_LOG\" then {name, valueFrom: {fieldRef: {fieldPath: \"metadata.name\"}}} else . end)"
gw_case "another env name" "env names must be exactly" deployment "$C.env += [{name: \"MIMIC_EXTRA\", value: \"1\"}]"
mc="env MIMIC_MAX_CONNECTIONS must be gateway.maxConnections"
gw_case "MIMIC_MAX_CONNECTIONS other" "$mc" deployment \
  "$C.env |= map(if .name == \"MIMIC_MAX_CONNECTIONS\" then .value = \"2\" else . end)"
gw_case "MIMIC_MAX_CONNECTIONS absent" "$mc" deployment "$C.env |= map(select(.name != \"MIMIC_MAX_CONNECTIONS\"))"
gw_case "envFrom" "envFrom must be absent" deployment "$C.envFrom = [{configMapRef: {name: \"x\"}}]"
vol="volumes must be mimic-token projected serviceAccountToken"
gw_case "a hostPath volume" "$vol" deployment "$P.volumes += [{name: \"v\", hostPath: {path: \"/\"}}]"
gw_case "a secret volume" "$vol" deployment "$P.volumes += [{name: \"v\", secret: {secretName: \"x\"}}]"
gw_case "an emptyDir volume" "$vol" deployment "$P.volumes += [{name: \"v\", emptyDir: {}}]"
tok="automountServiceAccountToken must be false"
gw_case "the token absent" "$tok" deployment "del($P.automountServiceAccountToken)"
gw_case "the token true" "$tok" deployment "$P.automountServiceAccountToken = true"
gw_case "another service account" "serviceAccountName must be default" deployment "$P.serviceAccountName = \"mimic-controller\""
# Validation refuses the port sysctl with hostNetwork, before the policy.
gw_case "hostNetwork" "hostNetwork must be absent or false" deployment "$P.hostNetwork = true | del($P.securityContext.sysctls)"
gw_case "hostPID" "hostPID must be absent or false" deployment "$P.hostPID = true"
gw_case "a hostPort" "container ports must have no hostPort" deployment "$C.ports[0].hostPort = 80"
gw_case "privileged" "privileged must be absent or false" deployment \
  "$C.securityContext.privileged = true | del($C.securityContext.allowPrivilegeEscalation)"
gw_case "runAsUser 0" "runAsUser must be 65532" deployment "$P.securityContext.runAsUser = 0"
gw_case "an added capability" "capabilities.add must be absent" deployment "$C.securityContext.capabilities.add = [\"NET_ADMIN\"]"
gw_case "another sysctl" "sysctls must be net.ipv4.ip_unprivileged_port_start 0 only" deployment \
  "$P.securityContext.sysctls += [{name: \"kernel.shm_rmid_forced\", value: \"1\"}]"
gw_case "nodeName" "nodeName must be absent" deployment "$P.nodeName = \"x\""
gw_case "a toleration" "tolerations must be absent" deployment "$P.tolerations = [{operator: \"Exists\"}]"
gw_case "an exec probe" "readinessProbe must be an httpGet" deployment "$C.readinessProbe = {exec: {command: [\"/bin/true\"]}}"
gw_case "a probe host" "livenessProbe must be an httpGet" deployment "$C.livenessProbe.httpGet.host = \"169.254.169.254\""
gw_case "a lifecycle hook" "lifecycle must be absent" deployment "$C.lifecycle = {preStop: {exec: {command: [\"/bin/true\"]}}}"
gw_case "replicas 11" "spec.replicas must be from 1 to gateway.maxReplicas" deployment ".spec.replicas = 11"
gw_case "other resources" "resources must be those of gateway.resources" deployment "$C.resources.limits.memory = \"512Mi\""
gw_case "the selector and pod label other" "spec.selector must be matchLabels" deployment \
  '.spec.selector.matchLabels["mimic.platform.io/gateway"] = "other" | .spec.template.metadata.labels["mimic.platform.io/gateway"] = "other"'
gw_case "the inject label absent" "spec.template.metadata.labels must be exactly" deployment \
  'del(.spec.template.metadata.labels["mimic.platform.io/inject"])'
gw_case "the labels missing" "metadata.labels must hold" deployment 'del(.metadata.labels)'
gw_case "the owner reference missing" "metadata.ownerReferences must be the one Gateway" deployment 'del(.metadata.ownerReferences)'
gw_case "an extra object label" "metadata.labels must be exactly" deployment '.metadata.labels.x = "y"'
gw_case "an extra pod label" "spec.template.metadata.labels must be exactly" deployment '.spec.template.metadata.labels.x = "y"'
gw_case "a pod annotation on CREATE" "spec.template.metadata.annotations must hold no key on CREATE" deployment \
  '.spec.template.metadata.annotations = {"example.com/x": "1"}'
pod_keys="pod spec keys must be"
gw_case "nodeSelector" "$pod_keys" deployment "$P.nodeSelector = {a: \"b\"}"
gw_case "dnsConfig" "$pod_keys" deployment "$P.dnsConfig = {options: [{name: \"ndots\", value: \"1\"}]}"
gw_case "dnsPolicy None" "$pod_keys" deployment "$P.dnsPolicy = \"None\" | $P.dnsConfig = {nameservers: [\"192.0.2.53\"]}"
gw_case "imagePullSecrets" "$pod_keys" deployment "$P.imagePullSecrets = [{name: \"x\"}]"
gw_case "readinessGates" "$pod_keys" deployment "$P.readinessGates = [{conditionType: \"example.com/x\"}]"
gw_case "schedulingGates" "$pod_keys" deployment "$P.schedulingGates = [{name: \"example.com/x\"}]"
gw_case "minReadySeconds" "spec keys must be replicas, selector, strategy, template" deployment ".spec.minReadySeconds = 5"
gw_case "workingDir" "container keys must be" deployment "$C.workingDir = \"/\""
gw_case "startupProbe" "container keys must be" deployment "$C.startupProbe = $C.readinessProbe"
gw_case "httpHeaders" "readinessProbe keys must be" deployment "$C.readinessProbe.httpGet.httpHeaders = [{name: \"x\", value: \"y\"}]"
ext="externalIPs, externalName, loadBalancerIP, loadBalancerSourceRanges"
gw_case "a Service annotation" "metadata.annotations must hold no key on CREATE" service '.metadata.annotations = {"example.com/x": "1"}'
gw_case "externalIPs" "$ext" service '.spec.externalIPs = ["192.0.2.10"]'
gw_case "LoadBalancer" "spec.type must be gateway.serviceType" service '.spec.type = "LoadBalancer"'
gw_case "loadBalancerSourceRanges" "$ext" service '.spec.type = "LoadBalancer" | .spec.loadBalancerSourceRanges = ["192.0.2.0/24"]'
gw_case "healthCheckNodePort" "spec.type must be gateway.serviceType" service \
  '.spec.type = "LoadBalancer" | .spec.externalTrafficPolicy = "Local" | .spec.healthCheckNodePort = 30999'
gw_case "port 15100" "spec.ports must be TCP, not 15100" service \
  '.spec.ports += [{name: "admin", port: 15100, protocol: "TCP", targetPort: 15100}]'
gw_case "a targetPort" "spec.ports must be TCP, not 15100" service '.spec.ports[0].targetPort = 8080'
gw_case "a Service selector" "spec.selector must be mimic.platform.io/gateway only" service '.spec.selector = {app: "x"}'
gw_case "publishNotReadyAddresses" "publishNotReadyAddresses must be absent or false" service '.spec.publishNotReadyAddresses = true'
gw_case "sessionAffinity" "sessionAffinity must be absent or None" service '.spec.sessionAffinity = "ClientIP"'
gw_case "minAvailable" "spec.minAvailable must be absent" pdb 'del(.spec.maxUnavailable) | .spec.minAvailable = 1'
gw_case "a PDB selector" "spec.selector must be matchLabels" pdb '.spec.selector.matchLabels["mimic.platform.io/gateway"] = "other"'
gw_case "unhealthyPodEvictionPolicy" "spec keys must be selector and maxUnavailable only" pdb \
  '.spec.unhealthyPodEvictionPolicy = "AlwaysAllow"'

# Q5 (step 7 spec): the API server validates an object before the policies run, so these never reach the policy.
log "gw_27: cases refused by the API server before the policy"
gw_jq deployment "$P.activeDeadlineSeconds = 30" "$WORK/case.json"
if kubectl --as="$CTL" create --dry-run=server -f "$WORK/case.json" >/dev/null 2>&1; then
  gw_fail "gw_27: activeDeadlineSeconds was admitted"
fi
echo "gw_27: activeDeadlineSeconds: refused by the API server before the policy"

log "gw_27: resourceClaims"
gw_jq deployment "$P.resourceClaims = [{name: \"c\", resourceClaimName: \"c\"}]" "$WORK/claims.json"
claims=$(kubectl create --dry-run=server -o json -f "$WORK/claims.json" 2>&1) || gw_fail "gw_27: resourceClaims: $claims"
if jq -e '.spec.template.spec.resourceClaims == null' <<<"$claims" >/dev/null; then
  echo "skip: resourceClaims dropped by this API server"
else
  gw_case "resourceClaims" "pod spec keys must be" deployment "$P.resourceClaims = [{name: \"c\", resourceClaimName: \"c\"}]"
fi

log "gw_27: an UPDATE and a DELETE of unlabelled objects are refused"
for base in deployment service pdb; do
  gw_jq "$base" 'as_gateway("plain") | del(.metadata.labels, .metadata.ownerReferences) | if .kind == "Deployment" then .spec.replicas = 0 else . end' \
    "$WORK/plain-$base.json"
  kubectl create -f "$WORK/plain-$base.json" >/dev/null
  gw_jq "$base" 'as_gateway("plain")' "$WORK/plain-$base-ctl.json"
done
for base in deployment service pdb; do
  gw_refused "the UPDATE of the unlabelled $base" "must already carry the labels" \
    apply --server-side --field-manager=mimic-gateway --force-conflicts --dry-run=server -f "$WORK/plain-$base-ctl.json"
done
for kind in deployment service poddisruptionbudget; do
  gw_refused "the DELETE of the unlabelled $kind" "metadata.labels must hold" -n gw-e2e delete "$kind/plain-mimic" --dry-run=server
done
if kubectl --as="$CTL" -n gw-e2e patch svc/plain-mimic --type=merge --dry-run=server \
  -p '{"spec":{"clusterIP":"10.96.200.200","clusterIPs":["10.96.200.200"]}}' >/dev/null 2>&1; then
  gw_fail "gw_27: a clusterIP change was admitted"
fi
echo "gw_27: a clusterIP change: refused by the API server before the policy"
if kubectl --as="$CTL" -n gw-e2e patch svc/plain-mimic --type=merge --dry-run=server \
  -p '{"spec":{"ports":[{"port":80,"targetPort":80,"nodePort":30080}]}}' >/dev/null 2>&1; then
  gw_fail "gw_27: a nodePort on a ClusterIP Service was admitted"
fi
echo "gw_27: a nodePort change: refused by the API server before the policy"
kubectl -n gw-e2e delete deployment/plain-mimic service/plain-mimic poddisruptionbudget/plain-mimic >/dev/null

log "gw_27: a namespace not listed is refused by the policy, not only by RBAC"
kubectl -n gw-e2e-bound create rolebinding mimic-gateway-e2e --clusterrole=mimic-gateway --serviceaccount=mimic-system:mimic-controller >/dev/null
wait_for 10 can_i yes create deployments.apps -n gw-e2e-bound || gw_fail "gw_27: the RoleBinding in gw-e2e-bound gives no create"
for base in deployment service pdb; do
  gw_case "the $base in gw-e2e-bound" "the namespace must be one of gateway.namespaces" "$base" '.metadata.namespace = "gw-e2e-bound"'
done
kubectl -n gw-e2e-bound delete rolebinding mimic-gateway-e2e >/dev/null

log "gw_27: the cluster admin is not matched"
out=$(kubectl create --dry-run=server -f "$WORK/args.json" 2>&1) || gw_fail "gw_27: the args Deployment of the admin was refused: $out"
echo "gw_27: the policy is admitted by the API server, enforced, and refuses each case naming its field"

# --- GW-26: RBAC -----------------------------------------------------------------------------------------------------
log "gw_26: RBAC of the controller"
for ns in gw-e2e gw-e2e-other; do
  want=yes
  [[ $ns == gw-e2e ]] || want=no
  for verb in create patch delete; do
    for resource in deployments.apps services poddisruptionbudgets.policy; do
      gw_can "$want" "$verb $resource $ns" "$verb" "$resource" -n "$ns"
    done
  done
done
gw_can yes "patch gateways/status gw-e2e" patch gateways.gateway.networking.k8s.io --subresource=status -n gw-e2e
gw_can no "patch gateways/status gw-e2e-other" patch gateways.gateway.networking.k8s.io --subresource=status -n gw-e2e-other
gw_can yes "patch gatewayclasses/status" patch gatewayclasses.gateway.networking.k8s.io --subresource=status
gw_can no "update gateways gw-e2e" update gateways.gateway.networking.k8s.io -n gw-e2e
gw_can no "create gateways gw-e2e" create gateways.gateway.networking.k8s.io -n gw-e2e
gw_can no "get secrets gw-e2e" get secrets -n gw-e2e
gw_can no "get pods gw-e2e" get pods -n gw-e2e
gw_can no "create pods gw-e2e" create pods -n gw-e2e
gw_can no "list namespaces" list namespaces
echo "gw_26: the controller writes the gateway objects and Gateway status in gw-e2e only, reads no Secret or pod"

# --- GW-23: the lifecycle --------------------------------------------------------------------------------------------
class_accepted() { [[ $(gw_cond "" gatewayclass/mimic Accepted) == "True Accepted" ]]; }
log "gw_23: the class is accepted within 10 s"
wait_for 10 class_accepted || gw_fail "gw_23: the GatewayClass mimic is not True Accepted"
class_at=$(kubectl get gatewayclass mimic -o json \
  | jq -r '.status.conditions[] | select(.type == "Accepted") | .lastTransitionTime | fromdateiso8601')
ready_at=$(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o json \
  | jq -r '[.items[].status.conditions[]? | select(.type == "Ready" and .status == "True") | .lastTransitionTime | fromdateiso8601] | min')
(( class_at - ready_at <= 10 )) || gw_fail "gw_23: the class was accepted $((class_at - ready_at)) s after the first controller pod Ready"
echo "gw_23: the GatewayClass mimic is Accepted $((class_at - ready_at)) s after the first controller pod Ready"

# web_programmed: Accepted, Programmed, the listener conditions and the address of the Service.
web_programmed() {
  local ip
  ip=$(kubectl -n gw-e2e get svc web-mimic -o jsonpath='{.spec.clusterIP}') || return 1
  [[ -n $ip ]] || return 1
  [[ $(gw_cond gw-e2e gateway/web Accepted) == "True Accepted" && $(gw_cond gw-e2e gateway/web Programmed) == "True Programmed" ]] || return 1
  kubectl -n gw-e2e get gateway web -o json | jq -e --arg ip "$ip" '
    (.status.listeners[0].conditions | map({(.type): (.status + " " + .reason)}) | add) as $l
    | $l.Accepted[:5] == "True " and $l.ResolvedRefs[:5] == "True " and $l.Programmed[:5] == "True "
    and $l.Conflicted == "False NoConflicts"
    and .status.addresses == [{"type": "IPAddress", "value": $ip}]' >/dev/null
}
log "gw_23: web is accepted and programmed within 60 s"
gw_apply_gateway gw-e2e web '{"name": "http", "port": 80, "protocol": "HTTP"}'
wait_for 60 web_programmed || gw_fail "gw_23: web is not Accepted and Programmed with the address of web-mimic"

# two_pods: 2 available replicas; each live pod has one container, no init container, no injection, and runs.
two_pods() {
  local pods
  [[ $(kubectl -n gw-e2e get deploy web-mimic -o jsonpath='{.status.availableReplicas}') == 2 ]] || return 1
  pods=$(kubectl -n gw-e2e get pods -l mimic.platform.io/gateway=web -o json) || return 1
  jq -e '[.items[] | select(.metadata.deletionTimestamp == null)] as $p | ($p | length) == 2
    and ($p | all(.status.phase == "Running" and (.spec.containers | length) == 1 and (.spec.initContainers // [] | length) == 0
      and ((.metadata.annotations // {}) | has("mimic.platform.io/injected") | not)))' <<<"$pods" >/dev/null
}
log "gw_23: two pods, not injected, under Pod Security restricted"
wait_for 60 two_pods || gw_fail "gw_23: web-mimic has not 2 running pods with one container and no injection"

log "gw_23: curl gets 404 no-route"
got=$(gw_http http://web-mimic.gw-e2e/) || gw_fail "gw_23: curl to web-mimic failed"
[[ $got == "404 no-route 0" ]] || gw_fail "gw_23: curl to web-mimic got '$got', want '404 no-route 0'"

settled() {
  kubectl -n gw-e2e get gateway web -o json | jq -r '.status.conditions[] | select(.type == "Programmed") | .message' \
    | found -F -e "2 of 2 replicas available" || return 1
  [[ $(kubectl -n gw-e2e get deploy web-mimic -o jsonpath='{.status.conditions[?(@.type=="Progressing")].reason}') == NewReplicaSetAvailable ]] \
    || return 1
  [[ $(controllers_ready) == 2 ]]
}
log "gw_23: the resource versions hold for 10 s"
wait_for 60 settled || gw_fail "gw_23: web did not settle (2 of 2 replicas, NewReplicaSetAvailable, 2 controller pods Ready)"
before=$(gw_versions)
[[ $(wc -w <<<"$before") == 3 ]] || gw_fail "gw_23: not 3 resource versions: $before"
sleep 10
after=$(gw_versions)
[[ $before == "$after" ]] || gw_fail "gw_23: an object moved: $before -> $after"
[[ $(controllers_ready) == 2 ]] || gw_fail "gw_23: not 2 controller pods Ready"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_28: gateway pods restarted"
echo "gw_23: the class, web, its 2 pods and the 404 no-route; the versions hold for 10 s with 2 controllers"

# --- GW-28: the data path skeleton -----------------------------------------------------------------------------------
log "gw_28: 200 connections get 404 no-route"
got=$(gw_py 90 burst web-mimic.gw-e2e 80 200) || gw_fail "gw_28: the burst failed"
jq -e '. == {"404 no-route": 200}' <<<"$got" >/dev/null || gw_fail "gw_28: 200 connections got $got"

log "gw_28: a half head is closed within 15 s"
got=$(gw_py 90 half web-mimic.gw-e2e 80) || gw_fail "gw_28: the half head failed"
jq -e '.closed != null and .closed >= 5.0 and .closed < 15.0' <<<"$got" >/dev/null || gw_fail "gw_28: a half head got $got"

log "gw_28: 512 held connections fit the pod"
pod=$(live_pods gw-e2e mimic.platform.io/gateway=web | head -n 1)
[[ -n $pod ]] || gw_fail "gw_28: no live gateway pod"
pod_state() {
  kubectl -n gw-e2e get pod "$pod" -o json | jq -r '[.status.podIP,
    (.status.conditions[] | select(.type == "Ready") | .status + "@" + .lastTransitionTime),
    (.status.containerStatuses[0].restartCount | tostring)] | join(" ")'
}
state=$(pod_state)
ip=${state%% *}
got=$(gw_py 90 hold "$ip" 80 512 30) || gw_fail "gw_28: the hold failed: $got"
jq -e '.opened == 512 and .open_s < 8 and .cap_bytes == 0 and .cap_closed_s >= 0 and .cap_closed_s < 2
  and .held_s >= 30 and .readyz_bad == 0' <<<"$got" >/dev/null || gw_fail "gw_28: the hold got $got"
[[ $(pod_state) == "$state" && $state == *" True@"* ]] || gw_fail "gw_28: the pod changed: $state -> $(pod_state)"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_28: gateway pods restarted"

log "gw_28: 512 pipelined unread HTTP/1 connections fit the pod"
got_pipe=$(gw_py 90 pipeline "$ip" 80 512 30) || gw_fail "gw_28: the pipeline hold failed: $got_pipe"
jq -e '.opened == 512 and .cap_bytes == 0 and .cap_closed_s >= 0 and .cap_closed_s < 2
  and .held_s >= 30 and .readyz_bad == 0' <<<"$got_pipe" >/dev/null || gw_fail "gw_28: the pipeline hold got $got_pipe"
[[ $(pod_state) == "$state" && $state == *" True@"* ]] || gw_fail "gw_28: the pod changed during pipeline: $state -> $(pod_state)"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_28: gateway pods restarted during pipeline"
echo "gw_28: 200 connections, a half head closed, 512 held and 512 pipelined and the 513th closed at accept: $got / $got_pipe"

# --- GW-27: UPDATE and DELETE of managed objects ---------------------------------------------------------------------
web_programmed_true() { [[ $(gw_cond gw-e2e gateway/web Programmed) == "True Programmed" ]]; }
log "gw_27: an UPDATE after rollout restart is admitted"
kubectl -n gw-e2e rollout restart deploy/web-mimic >/dev/null
kubectl -n gw-e2e rollout status deploy/web-mimic --timeout=120s >/dev/null || gw_fail "gw_27: the rollout restart did not end"
out=$(kubectl --as="$CTL" -n gw-e2e patch deploy/web-mimic --type=merge -p '{"spec":{"replicas":2}}' --dry-run=server 2>&1) \
  || gw_fail "gw_27: the UPDATE after rollout restart was refused: $out"
wait_for 60 web_programmed_true || gw_fail "gw_27: web is not Programmed after the rollout restart"

log "gw_27: an annotation UPDATE is refused"
ann="metadata.annotations must hold no key on CREATE, and on UPDATE only"
gw_refused "an added annotation" "$ann" -n gw-e2e annotate deploy/web-mimic example.com/x=1 --dry-run=server
gw_refused "a changed annotation" "$ann" -n gw-e2e annotate --overwrite deploy/web-mimic deployment.kubernetes.io/revision=99 --dry-run=server

log "gw_23: a managed DELETE is admitted"
out=$(kubectl --as="$CTL" -n gw-e2e delete deploy/web-mimic --dry-run=server 2>&1) || gw_fail "gw_23: the managed DELETE was refused: $out"
echo "gw_27: an UPDATE after rollout restart and a managed DELETE are admitted; annotation UPDATEs are refused"

# --- GW-24: the lifecycle --------------------------------------------------------------------------------------------
rolled_8080() {
  [[ $(kubectl -n gw-e2e get svc web-mimic -o json | jq -c '[.spec.ports[].port]') == "[8080]" ]] || return 1
  kubectl -n gw-e2e get deploy web-mimic -o json | jq -e '.status.observedGeneration == .metadata.generation
    and .status.updatedReplicas == .spec.replicas and .status.availableReplicas == .spec.replicas and .spec.replicas == 2
    and (.status.replicas == .spec.replicas)' >/dev/null || return 1
  kubectl -n gw-e2e get pods -l mimic.platform.io/gateway=web -o json | jq -e '[.items[] | select(.metadata.deletionTimestamp == null)]
    | length > 0 and all(.spec.containers[0].env[] | select(.name == "MIMIC_GATEWAY_PORTS") | .value == "8080")' >/dev/null || return 1
  web_programmed_true
}
log "gw_24: port 8080 rolls the gateway"
kubectl -n gw-e2e patch gateway web --type=json -p '[{"op": "replace", "path": "/spec/listeners/0/port", "value": 8080}]' >/dev/null
wait_for 60 rolled_8080 || gw_fail "gw_24: web did not roll to port 8080"
# The rollout is done before the Service endpoints drop the old pods (#812): poll the answer, not one curl.
answers_8080() { [[ $(gw_http http://web-mimic.gw-e2e:8080/) == "404 no-route 0" ]]; }
wait_for 60 answers_8080 || gw_fail "gw_24: curl to web-mimic:8080 got '$(gw_http http://web-mimic.gw-e2e:8080/ || echo failed)'"

three() {
  kubectl -n gw-e2e get deploy web-mimic -o json | jq -e '.spec.replicas == 3 and .status.availableReplicas == 3' >/dev/null
}
log "gw_24: the replicas annotation 3"
kubectl -n gw-e2e patch gateway web --type=merge -p '{"spec":{"infrastructure":{"annotations":{"mimic.platform.io/replicas":"3"}}}}' >/dev/null
wait_for 60 three || gw_fail "gw_24: web-mimic has not 3 available replicas"

gone() { absent -n gw-e2e deploy/web-mimic && absent -n gw-e2e svc/web-mimic && absent -n gw-e2e pdb/web-mimic; }
log "gw_24: a deleted Gateway loses its objects"
kubectl -n gw-e2e delete gateway web --wait=false >/dev/null
wait_for 60 gone || gw_fail "gw_24: the objects of web are not gone in 60 s"
sleep 5
gone || gw_fail "gw_24: an object of web came back"
echo "gw_24: port 8080 rolled, 3 replicas, and the objects gone with the Gateway"

# --- GW-25: refusals -------------------------------------------------------------------------------------------------
tcp_refused() { [[ $(gw_cond gw-e2e gateway/tcp Accepted) == "False ListenersNotValid" ]]; }
log "gw_25: a TCP-only Gateway is not accepted"
gw_apply_gateway gw-e2e tcp '{"name": "tcp", "port": 9000, "protocol": "TCP"}'
wait_for 30 tcp_refused || gw_fail "gw_25: tcp is not False ListenersNotValid"
absent -n gw-e2e deploy/tcp-mimic || gw_fail "gw_25: tcp has a Deployment"

log "gw_25: a namespace not listed gets no status"
gw_apply_gateway gw-e2e-other web '{"name": "http", "port": 80, "protocol": "HTTP"}'
end=$((SECONDS + 30))
while (( SECONDS < end )); do
  kubectl -n gw-e2e-other get gateway web --show-managed-fields -o json | jq -e '
    [.status.conditions[] | [.type, .status, .reason]] == [["Accepted", "Unknown", "Pending"], ["Programmed", "Unknown", "Pending"]]
    and ([.metadata.managedFields[] | select(.manager == "mimic-gateway" and .subresource == "status")] | length) == 0' >/dev/null \
    || gw_fail "gw_25: gw-e2e-other/web got a status from mimic"
  absent -n gw-e2e-other deploy/web-mimic || gw_fail "gw_25: gw-e2e-other/web has a Deployment"
  sleep 2
done

log "gw_25: an unmanaged Deployment is kept"
gw_jq deployment 'as_gateway("taken") | del(.metadata.labels, .metadata.ownerReferences) | .spec.replicas = 0' "$WORK/taken.json"
kubectl create -f "$WORK/taken.json" >/dev/null
taken_observed() {
  kubectl -n gw-e2e get deploy taken-mimic -o json | jq -e '.status.observedGeneration == .metadata.generation' >/dev/null
}
wait_for 30 taken_observed || gw_fail "gw_25: taken-mimic was not observed"
taken() { kubectl -n gw-e2e get deploy taken-mimic -o json | jq -cS '[.metadata.resourceVersion, .spec]'; }
taken_before=$(taken)
taken_invalid() { [[ $(gw_cond gw-e2e gateway/taken Programmed) == "False Invalid" ]]; }
gw_apply_gateway gw-e2e taken '{"name": "http", "port": 80, "protocol": "HTTP"}'
wait_for 60 taken_invalid || gw_fail "gw_25: taken is not Programmed False Invalid"
[[ $(taken) == "$taken_before" ]] || gw_fail "gw_25: taken-mimic changed"
sleep 10
[[ $(taken) == "$taken_before" ]] || gw_fail "gw_25: taken-mimic changed"
absent -n gw-e2e svc/taken-mimic || gw_fail "gw_25: taken has a Service"
absent -n gw-e2e deploy/tcp-mimic || gw_fail "gw_25: tcp has a Deployment"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_28: gateway pods restarted"
echo "gw_25: tcp is ListenersNotValid, gw-e2e-other/web has no mimic status, taken is Invalid and taken-mimic unchanged"

# --- #457: routing (GW-63 to GW-66) ----------------------------------------------------------------------------------
# gw_within <seconds> <command...>: the command succeeds within <seconds> (0.2 s steps, EPOCHREALTIME).
gw_within() {
  local end=$(( ${EPOCHREALTIME/./} + $1 * 1000000 ))
  shift
  until "$@"; do
    (( ${EPOCHREALTIME/./} < end )) || return 1
    sleep 0.2
  done
}

# gw_all <"status error name"> <authority> <path> <n> [field:value ...]: n requests to web-mimic with that Host all get the key.
gw_all() {
  local want=$1 authority=$2 path=$3 n=$4 got
  shift 4
  got=$(gw_py 30 req web-mimic.gw-e2e 80 "$authority" "$path" "$n" "$@") || return 1
  jq -e --arg k "$want" --argjson n "$n" '.counts == {($k): $n}' <<<"$got" >/dev/null
}

# gw_backend <ns> <name>: a Python backend (scripts/e2e/apps/gateway_backend.py), injected by its namespace, and its Service.
gw_backend() {
  kubectl -n "$1" create configmap gw-backend --from-file=gateway_backend.py=scripts/e2e/apps/gateway_backend.py \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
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
      terminationGracePeriodSeconds: 1
      containers:
        - name: app
          image: "$(scripts/pinned-image.sh e2e-app)"
          command: [python3, /code/gateway_backend.py]
          env: [{name: APP_NAME, value: $2}]
          ports: [{name: http, containerPort: 8080}]
          readinessProbe: {tcpSocket: {port: http}, periodSeconds: 1}
          volumeMounts: [{name: code, mountPath: /code, readOnly: true}]
      volumes: [{name: code, configMap: {name: gw-backend}}]
---
apiVersion: v1
kind: Service
metadata: {name: $2, namespace: $1}
spec:
  selector: {app: $2}
  ports: [{name: http, port: 8080, targetPort: http}]
YAML
}

# gw_route <ns> <name> <hostname> <path or ""> <backend> [<backend ns>]: an HTTPRoute to Gateway gw-e2e/web.
gw_route() {
  jq -n --arg ns "$1" --arg name "$2" --arg host "$3" --arg path "$4" --arg backend "$5" --arg bns "${6:-}" '{
    apiVersion: "gateway.networking.k8s.io/v1", kind: "HTTPRoute", metadata: {namespace: $ns, name: $name},
    spec: {parentRefs: [{name: "web", namespace: "gw-e2e"}], hostnames: [$host],
      rules: [{backendRefs: [{name: $backend, port: 8080} + (if $bns == "" then {} else {namespace: $bns} end)]}
        + (if $path == "" then {} else {matches: [{path: {type: "PathPrefix", value: $path}}]} end)]}}' \
    | kubectl apply -f - >/dev/null
}

# gw_route_cond <ns> <route> <type>: "<status> <reason>" of the gateway-controller entry of the route; "" when absent.
gw_route_cond() {
  kubectl -n "$1" get httproute "$2" -o json | jq -r --arg t "$3" '
    ([.status.parents[]? | select(.controllerName == "mimic.platform.io/gateway-controller")] | first) as $p
    | ([$p.conditions[]? | select(.type == $t)] | first) as $c
    | if $c == null then "" else "\($c.status) \($c.reason)" end'
}
gw_route_is() { [[ $(gw_route_cond "$1" "$2" "$3") == "$4" ]]; }
gw_attached() { [[ $(kubectl -n gw-e2e get gateway web -o jsonpath='{.status.listeners[0].attachedRoutes}') == "$1" ]]; }

log "gw_63: the namespaces take Pod Security privileged for the injected backends; the gateway pods are checked against restricted"
kubectl label --overwrite namespace gw-e2e gw-e2e-other mimic.platform.io/inject=enabled \
  pod-security.kubernetes.io/enforce=privileged pod-security.kubernetes.io/warn=restricted >/dev/null
kubectl label --overwrite namespace gw-e2e-psa pod-security.kubernetes.io/enforce=restricted >/dev/null
for ns in gw-e2e gw-e2e-other; do
  wait_webhook_ready "$ns" || gw_fail "gw_63: the injection webhook does not answer in $ns"
done
gw_backend gw-e2e alpha
gw_backend gw-e2e beta
gw_backend gw-e2e-other gamma
for backend in gw-e2e/alpha gw-e2e/beta gw-e2e-other/gamma; do
  kubectl -n "${backend%/*}" rollout status "deploy/${backend#*/}" --timeout=120s >/dev/null || gw_fail "gw_63: $backend is not available"
  [[ $(kubectl -n "${backend%/*}" get pod -l "app=${backend#*/}" -o jsonpath='{.items[0].metadata.annotations.mimic\.platform\.io/injected}') != "" ]] \
    || gw_fail "gw_63: $backend is not injected"
done

log "gw_63: the Gateway web and two routes"
gw_apply_gateway gw-e2e web '{"name": "http", "port": 80, "protocol": "HTTP"}'
wait_for 60 web_programmed || gw_fail "gw_63: web is not Accepted and Programmed"
wait_for 60 two_pods || gw_fail "gw_63: web-mimic has not 2 running pods"
gw_route gw-e2e alpha alpha.gw.test "" alpha
gw_route gw-e2e beta beta.gw.test /b beta
gw_within 60 gw_all "200 - alpha" alpha.gw.test / 5 || gw_fail "gw_63: alpha.gw.test does not reach alpha"
gw_within 60 gw_all "200 - beta" beta.gw.test /b 5 || gw_fail "gw_63: beta.gw.test/b does not reach beta"
gw_all "404 no-route -" none.gw.test / 3 || gw_fail "gw_63: none.gw.test does not get 404 no-route"
for r in alpha beta; do
  gw_within 30 gw_route_is gw-e2e "$r" Accepted "True Accepted" || gw_fail "gw_63: route $r is not Accepted True"
  gw_within 30 gw_route_is gw-e2e "$r" ResolvedRefs "True ResolvedRefs" || gw_fail "gw_63: route $r is not ResolvedRefs True"
done
gw_within 30 gw_attached 2 || gw_fail "gw_63: attachedRoutes is not 2"

log "gw_63: each gateway pod has only the audience-bound token volume and is admitted by restricted"
pods=$(kubectl -n gw-e2e get pods -l mimic.platform.io/gateway=web -o json)
jq -e '[.items[]] | length == 2 and all(.spec.automountServiceAccountToken == false
  and ([.spec.volumes[].name] == ["mimic-token"])
  and (.spec.volumes[0].projected.sources == [{"serviceAccountToken": {"audience": "mimic.platform.io", "expirationSeconds": 3600, "path": "token"}}])
  and (.spec.containers[0].volumeMounts == [{"mountPath": "/var/run/secrets/mimic.platform.io", "name": "mimic-token", "readOnly": true}]))' \
  <<<"$pods" >/dev/null || gw_fail "gw_63: a gateway pod has a volume or a mount other than the read-only mimic-token"
for pod in $(jq -r '.items[].metadata.name' <<<"$pods"); do
  jq --arg n "psa-$pod" --arg pod "$pod" '.items[] | select(.metadata.name == $pod) | {apiVersion: "v1", kind: "Pod",
    metadata: {name: $n, namespace: "gw-e2e-psa", labels: .metadata.labels}, spec: .spec}' <<<"$pods" \
    | kubectl create --dry-run=server -f - >/dev/null 2>"$WORK/psa.err" \
    || gw_fail "gw_63: Pod Security restricted refuses the gateway pod: $(tail -c 300 "$WORK/psa.err")"
done
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_63: gateway pods restarted"
echo "gw_63: alpha.gw.test, beta.gw.test/b and none.gw.test route as specified; both routes Accepted and ResolvedRefs; attachedRoutes 2; the pods hold only the read-only token volume and pass restricted"

# --- GW-64: a route change -------------------------------------------------------------------------------------------
log "gw_64: a changed route reaches beta within 5 s, a deleted route gets 404 no-route within 5 s"
kubectl -n gw-e2e patch httproute alpha --type=json -p '[{"op": "replace", "path": "/spec/rules/0/backendRefs/0/name", "value": "beta"}]' >/dev/null
gw_within 5 gw_all "200 - beta" alpha.gw.test / 20 || gw_fail "gw_64: 20 requests to alpha.gw.test do not all reach beta within 5 s"
kubectl -n gw-e2e delete httproute alpha >/dev/null
gw_deleted() { gw_all "404 no-route -" alpha.gw.test / 1 && gw_attached 1; }
gw_within 5 gw_deleted || gw_fail "gw_64: alpha.gw.test is not 404 no-route with attachedRoutes 1 within 5 s"
echo "gw_64: the route change and the route delete took effect within 5 s"

# --- GW-65: consent and the strip ------------------------------------------------------------------------------------
log "gw_65: a route of another namespace is refused by from: Same, accepted by from: All"
gw_route gw-e2e-other other other.gw.test "" gamma
gw_within 30 gw_route_is gw-e2e-other other Accepted "False NotAllowedByListeners" || gw_fail "gw_65: the route of gw-e2e-other is not NotAllowedByListeners"
gw_all "404 no-route -" other.gw.test / 3 || gw_fail "gw_65: other.gw.test does not get 404 no-route"
kubectl -n gw-e2e patch gateway web --type=json \
  -p '[{"op": "add", "path": "/spec/listeners/0/allowedRoutes", "value": {"namespaces": {"from": "All"}}}]' >/dev/null
gw_within 5 gw_all "200 - gamma" other.gw.test / 3 || gw_fail "gw_65: other.gw.test does not reach gamma within 5 s of from: All"

log "gw_65: a backend of another namespace needs a ReferenceGrant"
gw_route gw-e2e xns xns.gw.test "" gamma gw-e2e-other
gw_within 30 gw_route_is gw-e2e xns ResolvedRefs "False RefNotPermitted" || gw_fail "gw_65: route xns is not ResolvedRefs False RefNotPermitted"
gw_within 10 gw_all "500 invalid-backend -" xns.gw.test / 3 || gw_fail "gw_65: xns.gw.test does not get 500 invalid-backend"
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: from-gw-e2e, namespace: gw-e2e-other}
spec:
  from: [{group: gateway.networking.k8s.io, kind: HTTPRoute, namespace: gw-e2e}]
  to: [{group: "", kind: Service}]
YAML
gw_within 5 gw_all "200 - gamma" xns.gw.test / 3 || gw_fail "gw_65: xns.gw.test does not reach gamma within 5 s of the ReferenceGrant"
gw_within 30 gw_route_is gw-e2e xns ResolvedRefs "True ResolvedRefs" || gw_fail "gw_65: route xns is not ResolvedRefs True with the grant"

log "gw_65: the gateway strips x-mimic-error and mimic-load-run"
gw_route gw-e2e alpha alpha.gw.test "" alpha
gw_within 30 gw_all "200 - alpha" alpha.gw.test / 3 || gw_fail "gw_65: alpha.gw.test does not reach alpha again"
got=$(gw_py 30 req web-mimic.gw-e2e 80 alpha.gw.test / 3 "x-mimic-error: overloaded" "mimic-load-run: t") || gw_fail "gw_65: the strip request failed"
jq -e '.counts == {"200 - alpha": 3} and (.fields | length > 0 and (index("x-mimic-error") | not) and (index("mimic-load-run") | not))' \
  <<<"$got" >/dev/null || gw_fail "gw_65: the request with x-mimic-error and mimic-load-run got $got"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_65: gateway pods restarted"
echo "gw_65: NotAllowedByListeners then from: All, RefNotPermitted then the grant, and the strip of the two fields"

# --- GW-66: the policy additions of #457 -----------------------------------------------------------------------------
log "gw_66: the golden objects with the #457 additions are admitted"
# web-mimic exists, so an UPDATE as the controller (server-side apply) carries the golden to the policy.
out=$(kubectl --as="$CTL" apply --server-side --field-manager=mimic-gateway --force-conflicts --dry-run=server \
  -f "$WORK/deployment.json" 2>&1) || gw_fail "gw_66: the golden deployment with the #457 additions was refused: $out"
tok_src="$P.volumes[0].projected.sources[0].serviceAccountToken"
vols="volumes must be mimic-token projected serviceAccountToken"
mnt="mounted readOnly at /var/run/secrets/mimic.platform.io"
envs="env names must be exactly"
log "gw_66: each case is refused, naming its field"
gw_case "a second projected source" "$vols" deployment \
  "$P.volumes[0].projected.sources += [{downwardAPI: {items: [{path: \"n\", fieldRef: {fieldPath: \"metadata.name\"}}]}}]"
gw_case "a secret projection" "$vols" deployment "$P.volumes[0].projected.sources = [{secret: {name: \"x\"}}]"
gw_case "a configMap projection" "$vols" deployment "$P.volumes[0].projected.sources = [{configMap: {name: \"x\"}}]"
gw_case "the audience api" "$vols" deployment "$tok_src.audience = \"api\""
gw_case "expirationSeconds 7200" "$vols" deployment "$tok_src.expirationSeconds = 7200"
gw_case "the mount without readOnly" "$mnt" deployment "del($C.volumeMounts[0].readOnly)"
gw_case "the mount at /tmp" "$mnt" deployment "$C.volumeMounts[0].mountPath = \"/tmp\""
gw_case "the mount with a subPath" "$mnt" deployment "$C.volumeMounts[0].subPath = \"token\""
gw_case "MIMIC_CONTROLLER_URL of another host" "MIMIC_CONTROLLER_URL" deployment \
  "$C.env |= map(if .name == \"MIMIC_CONTROLLER_URL\" then .value = \"https://example.com:8444\" else . end)"
gw_case "MIMIC_CONTROLLER_CA from valueFrom" "env must hold literal values" deployment \
  "$C.env |= map(if .name == \"MIMIC_CONTROLLER_CA\" then {name, valueFrom: {fieldRef: {fieldPath: \"metadata.name\"}}} else . end)"
gw_case "MIMIC_CONTROLLER_CA not a certificate" "MIMIC_CONTROLLER_CA" deployment \
  "$C.env |= map(if .name == \"MIMIC_CONTROLLER_CA\" then .value = \"not a certificate\" else . end)"
gw_case "MIMIC_GATEWAY_NAME other than the label" "MIMIC_GATEWAY_NAME" deployment \
  "$C.env |= map(if .name == \"MIMIC_GATEWAY_NAME\" then .value = \"other\" else . end)"
gw_case "MIMIC_MESH_STALE_AFTER" "$envs" deployment "$C.env += [{name: \"MIMIC_MESH_STALE_AFTER\", value: \"1s\"}]"
echo "gw_66: the golden objects are admitted and each #457 case is refused naming its field (the chart check is scripts/check-chart.sh)"

# --- GW-119: the policy for HTTPS listeners (#458) ---------------------------------------------------------------------
log "gw_119: the GW-104 and GW-05 deployments are admitted"
jq --arg ref "$ref" '.metadata.namespace = "gw-e2e" | .spec.template.spec.containers[0].image = $ref' \
  "$golden/deployment_https.json" > "$WORK/deployment_https.json"
out=$(kubectl --as="$CTL" apply --server-side --field-manager=mimic-gateway --force-conflicts --dry-run=server \
  -f "$WORK/deployment_https.json" 2>&1) || gw_fail "gw_119: the GW-104 deployment was refused: $out"
out=$(kubectl --as="$CTL" apply --server-side --field-manager=mimic-gateway --force-conflicts --dry-run=server \
  -f "$WORK/deployment.json" 2>&1) || gw_fail "gw_119: the GW-05 deployment was refused: $out"

log "gw_119: each HTTPS policy case is refused, naming its field"
hvol="volumes must be mimic-token projected serviceAccountToken"
hmnt="mounted readOnly at /var/run/secrets/mimic.platform.io and /var/run/mimic/certs/"
hpsc="the pod securityContext must be exactly"
gw_case "optional false" "$hvol" deployment_https "$P.volumes[1].secret.optional = false"
gw_case "defaultMode 420" "$hvol" deployment_https "$P.volumes[1].secret.defaultMode = 420"
gw_case "items key token" "$hvol" deployment_https "$P.volumes[1].secret.items = [{key: \"token\", path: \"token\"}, {key: \"tls.key\", path: \"tls.key\"}]"
gw_case "items tls.key only" "$hvol" deployment_https "$P.volumes[1].secret.items = [{key: \"tls.key\", path: \"tls.key\"}]"
gw_case "cert mount without readOnly" "$hmnt" deployment_https "del($C.volumeMounts[1].readOnly)"
gw_case "cert mount readOnly false" "$hmnt" deployment_https "$C.volumeMounts[1].readOnly = false"
gw_case "cert mount with subPath" "$hmnt" deployment_https "$C.volumeMounts[1].subPath = \"tls.crt\""
gw_case "cert mount at other secret path" "$hmnt" deployment_https "$C.volumeMounts[1].mountPath = \"/var/run/mimic/certs/other\""
gw_case "cert mount at /etc/ssl" "$hmnt" deployment_https "$C.volumeMounts[1].mountPath = \"/etc/ssl\""
gw_case "17 mimic-cert volumes" "$hvol" deployment_https \
  "$P.volumes = [$P.volumes[0]] + [range(0; 17) as \$i | {name: \"mimic-cert-\\(\$i)\", secret: {secretName: \"c\\(\$i)\", optional: true, defaultMode: 288, items: [{key: \"tls.crt\", path: \"tls.crt\"}, {key: \"tls.key\", path: \"tls.key\"}]}}] | $C.volumeMounts = [$C.volumeMounts[0]] + [range(0; 17) as \$i | {name: \"mimic-cert-\\(\$i)\", mountPath: \"/var/run/mimic/certs/c\\(\$i)\", readOnly: true}]"
gw_case "volume name cert-0" "$hvol" deployment_https "$P.volumes[1].name = \"cert-0\" | $C.volumeMounts[1].name = \"cert-0\""
gw_case "projected Secret volume" "$hvol" deployment_https \
  "$P.volumes[1] = {name: \"mimic-cert-0\", projected: {defaultMode: 288, sources: [{secret: {name: \"api-tls\", optional: true}}]}}"
gw_case "mimic-cert volume without mount" "$hvol" deployment_https "del($C.volumeMounts[1])"
gw_case "mimic-cert volume with two mounts" "$hvol" deployment_https "$C.volumeMounts += [($C.volumeMounts[1] | .mountPath = \"/var/run/mimic/certs/api-tls-2\")]"
gw_case "fsGroup 0" "$hpsc" deployment_https "$P.securityContext.fsGroup = 0"
gw_case "fsGroup absent with mimic-cert" "$hpsc" deployment_https "del($P.securityContext.fsGroup)"
gw_case "fsGroup 65532 without mimic-cert" "$hpsc" deployment "$P.securityContext.fsGroup = 65532"
gw_case "MIMIC_GATEWAY_HTTPS_PORTS valueFrom" "env must hold literal values" deployment_https \
  "$C.env |= map(if .name == \"MIMIC_GATEWAY_HTTPS_PORTS\" then {name, valueFrom: {fieldRef: {fieldPath: \"metadata.name\"}}} else . end)"
echo "gw_119: GW-104 and GW-05 admitted and all HTTPS policy cases refused naming their field"

# --- GW-116: HTTPS listeners, SNI, 421, cert volumes, controller RBAC (#458) -------------------------------------------
gen_cert() {
  local dir=$1 host=$2
  mkdir -p "$dir"
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
    -subj "/CN=$host" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,digitalSignature,keyCertSign" \
    -addext "extendedKeyUsage=serverAuth" \
    -addext "subjectKeyIdentifier=hash" \
    -addext "authorityKeyIdentifier=keyid:always" \
    -addext "subjectAltName=DNS:$host" \
    -keyout "$dir/tls.key" -out "$dir/tls.crt" >/dev/null 2>&1 \
    || gw_fail "openssl failed to generate certificate for $host"
}
put_ca() {
  local src=$1 dst=$2 b64
  b64=$(base64 -w0 < "$src")
  kubectl -n gw-e2e-client exec client -c py -- sh -c "printf '%s' \"\$1\" | base64 -d > \"\$2\" && grep -q 'BEGIN CERTIFICATE' \"\$2\"" _ "$b64" "$dst" \
    || gw_fail "failed to copy CA cert $src to client:$dst"
}
gw_listener_cond() {
  kubectl -n "$1" get "$2" -o json | jq -r --arg l "$3" --arg t "$4" \
    '.status.listeners[]? | select(.name == $l) | .conditions[]? | select(.type == $t) | "\(.status) \(.reason)"'
}
apply_web_gw() {
  kubectl apply -f - >/dev/null <<YAML
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: web, namespace: gw-e2e}
spec:
  gatewayClassName: mimic
  listeners:
    - name: http
      port: 80
      protocol: HTTP
      allowedRoutes: {namespaces: {from: All}}
$1
YAML
}
apply_tls_route() {
  local name=$1 listener=$2 host=$3
  kubectl apply -f - >/dev/null <<YAML
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: $name, namespace: gw-e2e}
spec:
  parentRefs: [{name: web, sectionName: $listener}]
  hostnames: ["$host"]
  rules:
    - backendRefs: [{name: alpha, port: 8080}]
YAML
}

log "gw_116: create self-signed certs for web.gw.test and api.gw.test"
gen_cert "$WORK/web1" "web.gw.test"
gen_cert "$WORK/api" "api.gw.test"
kubectl -n gw-e2e create secret tls web-tls --cert="$WORK/web1/tls.crt" --key="$WORK/web1/tls.key" >/dev/null
kubectl -n gw-e2e create secret tls api-tls --cert="$WORK/api/tls.crt" --key="$WORK/api/tls.key" >/dev/null
put_ca "$WORK/web1/tls.crt" "/tmp/web1.crt"
put_ca "$WORK/api/tls.crt" "/tmp/api.crt"

log "gw_116: configure HTTPS listeners web and api on port 443"
apply_web_gw "$(cat <<'YAML'
    - name: web
      port: 443
      protocol: HTTPS
      hostname: web.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: web-tls}]
    - name: api
      port: 443
      protocol: HTTPS
      hostname: api.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: api-tls}]
YAML
)"
apply_tls_route tls-web web web.gw.test
apply_tls_route tls-api api api.gw.test

gw_tls_programmed() {
  [[ $(gw_listener_cond gw-e2e gateway/web web Programmed) == "True Programmed" \
    && $(gw_listener_cond gw-e2e gateway/web api Programmed) == "True Programmed" ]]
}
wait_for 60 gw_tls_programmed || gw_fail "gw_116: HTTPS listeners web and api are not Programmed: True within 60 s"
gw_rollout gw_116
kubectl -n gw-e2e get svc web-mimic -o json | jq -e '.spec.ports[] | select(.name == "https-443" and .port == 443)' >/dev/null \
  || gw_fail "gw_116: Service web-mimic lacks port https-443"

web_tls_ok() {
  local got
  got=$(gw_py 30 tls_req web-mimic.gw-e2e 443 web.gw.test web.gw.test / /tmp/web1.crt) || return 1
  jq -e '.status == 200 and .name == "alpha" and (.sha256 | length) == 64' <<<"$got" >/dev/null || { echo "$got" >&2; return 1; }
}
wait_for 60 web_tls_ok || gw_fail "gw_116: HTTPS request to web.gw.test did not succeed"
web_sha1=$(gw_py 30 tls_req web-mimic.gw-e2e 443 web.gw.test web.gw.test / /tmp/web1.crt | jq -r '.sha256')
got=$(gw_py 30 tls_req web-mimic.gw-e2e 443 api.gw.test api.gw.test / /tmp/api.crt) || gw_fail "gw_116: api.gw.test request failed"
jq -e '.status == 200 and .name == "alpha"' <<<"$got" >/dev/null || gw_fail "gw_116: api.gw.test got $got"
got=$(gw_py 30 tls_req web-mimic.gw-e2e 443 web.gw.test api.gw.test / /tmp/web1.crt) || gw_fail "gw_116: misdirected request failed"
jq -e '.status == 421' <<<"$got" >/dev/null || gw_fail "gw_116: SNI web.gw.test with Host api.gw.test got $got"

for p in $(live_pods gw-e2e mimic.platform.io/gateway=web); do
  kubectl -n gw-e2e get pod "$p" -o json | jq -e '
    .spec.securityContext.fsGroup == 65532
    and (.spec.volumes | any(.name == "mimic-cert-0" and .secret.defaultMode == 288))
    and (.spec.volumes | any(.name == "mimic-cert-1" and .secret.defaultMode == 288))
    and (.spec.containers[0].volumeMounts | any(.name == "mimic-cert-0" and .readOnly == true))
    and (.spec.containers[0].volumeMounts | any(.name == "mimic-cert-1" and .readOnly == true))
  ' >/dev/null || gw_fail "gw_116: pod $p lacks mimic-cert-0/1 read-only mode 0440 group 65532"
done
gw_can no "controller cannot get secrets in gw-e2e" get secrets -n gw-e2e
echo "gw_116: HTTPS listeners web and api served with SNI, 421 on mismatch, cert volumes 0440/65532, no controller secret RBAC"

# --- GW-139: HTTP/2 over TLS (#816) -----------------------------------------------------------------------------------
log "gw_139: curl gets HTTP/2 and HTTP/1.1 from the HTTPS listener, over an HTTP/1.1 backend"
for want in "--http2 2 200" "--http1.1 1.1 200"; do
  got=$(timeout 60 kubectl -n gw-e2e-client exec -i client -c curl -- curl -sS -o /dev/null --max-time 10 "${want%% *}" \
    --cacert /dev/stdin --connect-to web.gw.test:443:web-mimic.gw-e2e:443 -w '%{http_version} %{http_code}' \
    https://web.gw.test/ < "$WORK/web1/tls.crt") || gw_fail "gw_139: curl ${want%% *} failed: $got"
  [[ $got == "${want#* }" ]] || gw_fail "gw_139: curl ${want%% *}: got '$got', want '${want#* }'"
done
echo "gw_139: ALPN gives HTTP/2 to a client that offers it, else HTTP/1.1"

# --- GW-148: a redirect from HTTP to HTTPS (§12.58) --------------------------------------------------------------------
log "gw_148: a route with RequestRedirect answers 301 on the HTTP listener"
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: to-https, namespace: gw-e2e}
spec:
  parentRefs: [{name: web, sectionName: http}]
  hostnames: [web.gw.test]
  rules:
    - filters: [{type: RequestRedirect, requestRedirect: {scheme: https, statusCode: 301}}]
YAML
gw_redirected() {
  local got
  got=$(timeout 60 kubectl -n gw-e2e-client exec client -c curl -- curl -sS -o /dev/null --max-time 10 \
    --connect-to web.gw.test:80:web-mimic.gw-e2e:80 -w '%{http_code} %{redirect_url}' 'http://web.gw.test/a?b=c') || return 1
  [[ $got == '301 https://web.gw.test/a?b=c' ]] || { echo "$got" >&2; return 1; }
}
wait_for 60 gw_redirected || gw_fail "gw_148: no redirect to https within 60 s"
accepted=$(kubectl -n gw-e2e get httproute to-https -o json | jq -r '.status.parents[0].conditions[] | select(.type == "Accepted") | .status')
[[ $accepted == True ]] || gw_fail "gw_148: the route is not Accepted: True ($accepted)"
echo "gw_148: HTTP redirects to HTTPS with 301"

# --- GW-117: certificate rotation and missing Secret (#458) ------------------------------------------------------------
log "gw_117: replace web-tls certificate without restarting gateway pods"
pods_before=$(live_pods gw-e2e mimic.platform.io/gateway=web | sort)
gen_cert "$WORK/web2" "web.gw.test"
put_ca "$WORK/web2/tls.crt" "/tmp/web2.crt"
kubectl -n gw-e2e create secret tls web-tls --cert="$WORK/web2/tls.crt" --key="$WORK/web2/tls.key" \
  --dry-run=client -o yaml | kubectl apply -f - >/dev/null

web_rotated() {
  local got
  got=$(gw_py 15 tls_req web-mimic.gw-e2e 443 web.gw.test web.gw.test / /tmp/web2.crt) || return 1
  jq -e --arg old "$web_sha1" '.status == 200 and .name == "alpha" and .sha256 != $old' <<<"$got" >/dev/null || { echo "$got" >&2; return 1; }
}
wait_for 150 web_rotated || gw_fail "gw_117: rotated certificate for web.gw.test not served within 150 s"
[[ $(live_pods gw-e2e mimic.platform.io/gateway=web | sort) == "$pods_before" ]] \
  || gw_fail "gw_117: gateway pod names changed during rotation"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_117: gateway pods restarted during rotation"

log "gw_117: add listener late with missing Secret late-tls"
apply_web_gw "$(cat <<'YAML'
    - name: web
      port: 443
      protocol: HTTPS
      hostname: web.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: web-tls}]
    - name: api
      port: 443
      protocol: HTTPS
      hostname: api.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: api-tls}]
    - name: late
      port: 443
      protocol: HTTPS
      hostname: late.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: late-tls}]
YAML
)"
apply_tls_route tls-late late late.gw.test

late_status_resolved() {
  [[ $(gw_listener_cond gw-e2e gateway/web late ResolvedRefs) == "True ResolvedRefs" ]]
}
wait_for 60 late_status_resolved || gw_fail "gw_117: listener late is not ResolvedRefs: True"
gw_rollout gw_117
gw_http_ok() {
  local got
  got=$(gw_py 15 req web-mimic.gw-e2e 80 alpha.gw.test / 1) || return 1
  jq -e '.counts | keys | any(startswith("200 "))' <<<"$got" >/dev/null
}
gw_http_ok || gw_fail "gw_117: HTTP listener on 80 stopped routing with missing late-tls"
got=$(gw_py 15 tls_req web-mimic.gw-e2e 443 late.gw.test late.gw.test / /tmp/web2.crt) || true
jq -e '.status == 0' <<<"$got" >/dev/null || gw_fail "gw_117: handshake for missing late-tls succeeded: $got"

late_warn_logged() {
  kubectl -n gw-e2e logs -l mimic.platform.io/gateway=web --tail=200 \
    | grep -F "gateway certificate not loaded" | grep -Fq "missing"
}
wait_for 60 late_warn_logged || gw_fail "gw_117: missing WARN 'gateway certificate not loaded' with reason missing"

log "gw_117: create late-tls and verify recovery without restart"
gen_cert "$WORK/late" "late.gw.test"
put_ca "$WORK/late/tls.crt" "/tmp/late.crt"
kubectl -n gw-e2e create secret tls late-tls --cert="$WORK/late/tls.crt" --key="$WORK/late/tls.key" >/dev/null

late_ready() {
  local got
  got=$(gw_py 15 tls_req web-mimic.gw-e2e 443 late.gw.test late.gw.test / /tmp/late.crt) || return 1
  jq -e '.status == 200 and .name == "alpha"' <<<"$got" >/dev/null || { echo "$got" >&2; return 1; }
}
wait_for 150 late_ready || gw_fail "gw_117: late.gw.test did not succeed within 150 s after creating late-tls"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_117: gateway pods restarted after creating late-tls"
echo "gw_117: certificate rotated, missing Secret warned without blocking HTTP:80, late Secret recovered with 0 restarts"

# --- GW-118: certificateRefs validation and isolation (#458) -----------------------------------------------------------
log "gw_118: cross-namespace Secret ref refused even with ReferenceGrant"
gen_cert "$WORK/other" "xref.gw.test"
kubectl -n gw-e2e-other create secret tls web-tls --cert="$WORK/other/tls.crt" --key="$WORK/other/tls.key" >/dev/null
apply_web_gw "$(cat <<'YAML'
    - name: web
      port: 443
      protocol: HTTPS
      hostname: web.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: web-tls}]
    - name: api
      port: 443
      protocol: HTTPS
      hostname: api.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: api-tls}]
    - name: late
      port: 443
      protocol: HTTPS
      hostname: late.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: late-tls}]
    - name: xref
      port: 443
      protocol: HTTPS
      hostname: xref.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: web-tls, namespace: gw-e2e-other}]
    - name: cmref
      port: 443
      protocol: HTTPS
      hostname: cmref.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{kind: ConfigMap, name: foo}]
YAML
)"
xref_refused() {
  [[ $(gw_listener_cond gw-e2e gateway/web xref ResolvedRefs) == "False RefNotPermitted" ]]
}
cmref_refused() {
  [[ $(gw_listener_cond gw-e2e gateway/web cmref ResolvedRefs) == "False InvalidCertificateRef" ]]
}
wait_for 60 xref_refused || gw_fail "gw_118: cross-namespace ref was not RefNotPermitted"
wait_for 60 cmref_refused || gw_fail "gw_118: ConfigMap ref was not InvalidCertificateRef"

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1beta1
kind: ReferenceGrant
metadata: {name: allow-secret, namespace: gw-e2e-other}
spec:
  from:
    - {group: gateway.networking.k8s.io, kind: Gateway, namespace: gw-e2e}
  to:
    - {group: "", kind: Secret}
YAML
sleep 3
xref_refused || gw_fail "gw_118: ReferenceGrant must not permit cross-namespace Secret ref"
for p in $(live_pods gw-e2e mimic.platform.io/gateway=web); do
  count=$(kubectl -n gw-e2e get pod "$p" -o json | jq '[.spec.volumes[]? | select(.name | startswith("mimic-cert-"))] | length')
  [[ $count == 3 ]] || gw_fail "gw_118: pod $p has $count cert volumes (expected 3, excluding refused refs)"
done

kubectl apply -f - >/dev/null <<'YAML'
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: bad-tls, namespace: gw-e2e}
spec:
  gatewayClassName: mimic
  listeners:
    - name: xref
      port: 443
      protocol: HTTPS
      hostname: bad.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: web-tls, namespace: gw-e2e-other}]
YAML
bad_tls_not_valid() {
  [[ $(gw_cond gw-e2e gateway/bad-tls Accepted) == "False ListenersNotValid" ]]
}
wait_for 60 bad_tls_not_valid || gw_fail "gw_118: Gateway bad-tls is not Accepted: False ListenersNotValid"
! kubectl -n gw-e2e get deploy bad-tls-mimic >/dev/null 2>&1 || gw_fail "gw_118: bad-tls-mimic Deployment was created"
kubectl -n gw-e2e delete gateway bad-tls >/dev/null
kubectl -n gw-e2e-other delete referencegrant allow-secret >/dev/null
apply_web_gw "$(cat <<'YAML'
    - name: web
      port: 443
      protocol: HTTPS
      hostname: web.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: web-tls}]
    - name: api
      port: 443
      protocol: HTTPS
      hostname: api.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: api-tls}]
    - name: late
      port: 443
      protocol: HTTPS
      hostname: late.gw.test
      tls:
        mode: Terminate
        certificateRefs: [{name: late-tls}]
YAML
)"
echo "gw_118: cross-namespace Secret ref refused with ReferenceGrant, ConfigMap ref refused, bad-tls got no Deployment"

# --- GW-120: TLS memory-budget smoke test on a real node (#458) --------------------------------------------------------
log "gw_120: 512 TLS connections held 30 s across fragmented ClientHello, 63 KiB head, and stalled pipeline"
pod=$(live_pods gw-e2e mimic.platform.io/gateway=web | head -n 1)
[[ -n $pod ]] || gw_fail "gw_120: no live gateway pod"
state=$(pod_state)
ip=${state%% *}

got_ch=$(gw_py 180 tls_hold_ch "$ip" 443 512 30) || gw_fail "gw_120a: tls_hold_ch failed: $got_ch"
jq -e '.opened == 512 and .cap_bytes == 0 and .cap_closed_s >= 0 and .cap_closed_s < 2
  and .held_s >= 30 and .readyz_bad == 0' <<<"$got_ch" >/dev/null || gw_fail "gw_120a: $got_ch"
[[ $(pod_state) == "$state" && $state == *" True@"* ]] || gw_fail "gw_120a: pod changed: $state -> $(pod_state)"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_120a: gateway pods restarted"

got_hd=$(gw_py 180 tls_hold_head "$ip" 443 web.gw.test /tmp/web2.crt 512 30) || gw_fail "gw_120b: tls_hold_head failed: $got_hd"
jq -e '.opened == 512 and .cap_bytes == 0 and .cap_closed_s >= 0 and .cap_closed_s < 2
  and .held_s >= 30 and .readyz_bad == 0' <<<"$got_hd" >/dev/null || gw_fail "gw_120b: $got_hd"
[[ $(pod_state) == "$state" && $state == *" True@"* ]] || gw_fail "gw_120b: pod changed: $state -> $(pod_state)"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_120b: gateway pods restarted"

got_tp=$(gw_py 180 tls_pipeline "$ip" 443 web.gw.test /tmp/web2.crt 512 30) || gw_fail "gw_120c: tls_pipeline failed: $got_tp"
jq -e '.opened == 512 and .cap_bytes == 0 and .cap_closed_s >= 0 and .cap_closed_s < 2
  and .held_s >= 30 and .readyz_bad == 0' <<<"$got_tp" >/dev/null || gw_fail "gw_120c: $got_tp"
[[ $(pod_state) == "$state" && $state == *" True@"* ]] || gw_fail "gw_120c: pod changed: $state -> $(pod_state)"
[[ $(gw_restarts) == 0 ]] || gw_fail "gw_120c: gateway pods restarted"
echo "gw_120: 512 TLS (a/b/c) held 30 s, 513th closed at accept, /readyz 200, 0 restarts: $got_ch / $got_hd / $got_tp"

echo "e2e-gateway passed"
