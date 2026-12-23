#!/usr/bin/env bash
# An external workload on a virtual machine (#586, spec §12.50 VM-13, VM-14 and the CRD cases of VM-07) on a kind cluster
# of its own. A Docker container on the kind network plays the VM, with the static binaries built from this checkout.
# Usage: CLUSTER=<name> [NODE_IMAGE=kindest/node:…] [KEEP_CLUSTER=0|1] [SKIP_BUILD=0|1] [TAG=…] [IMAGE=…] [INIT_IMAGE=…]
#        scripts/e2e-vm.sh
# The script creates the cluster and deletes it on exit (KEEP_CLUSTER=1: it keeps the cluster). Exit 2 on a usage error.
# SKIP_BUILD=1 covers the two product images only: the VM image is always built.
set -euo pipefail
cd "$(dirname "$0")/.."

if (( $# > 0 )); then
  sed -n '4,5s/^# //p' "$0" >&2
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
SERVER=$RELEASE-controller.$NS.svc
TAG=${TAG:-vm-$(git rev-parse --short HEAD 2>/dev/null || echo dev)}
IMAGE=${IMAGE:-ghcr.io/thaliph/mimic:$TAG}
INIT_IMAGE=${INIT_IMAGE:-ghcr.io/thaliph/mimic-init:$TAG}
KEEP_CLUSTER=${KEEP_CLUSTER:-0}
SKIP_BUILD=${SKIP_BUILD:-0}
VM=$CLUSTER-vm
MDS=$CLUSTER-mds
VM_IMAGE=mimic-e2e-vm:$TAG
UI_PORT=18084
CANARY=vm14-$(openssl rand -hex 16)

BUILT=0
VM_UP=0
UI_PF=""
WORK=$(mktemp -d)

log() { printf '\n==> %s\n' "$*"; }

# shellcheck source=scripts/e2e/lib.sh
source scripts/e2e/lib.sh

cleanup() {
  [[ -z $UI_PF ]] || kill "$UI_PF" >/dev/null 2>&1 || true
  if [[ $VM_UP == 1 && $KEEP_CLUSTER != 1 ]]; then
    docker rm -f "$VM" "$MDS" >/dev/null 2>&1 || true
    docker rmi "$VM_IMAGE" >/dev/null 2>&1 || true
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
vm_fail() {
  echo "FAIL $*" >&2
  {
    echo "--- MimicWorkload status"
    kubectl -n vm get mimicworkload app -o jsonpath='{.status}'
    echo
    echo "--- external sidecar log"
    docker exec "$VM" sh -c 'tail -n 40 /var/log/mimic/*.log'
    echo "--- nft"
    docker exec "$VM" nft list ruleset
    echo "--- controller logs"
    kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --prefix --tail=40
    echo "--- events"
    kubectl get events -A --sort-by=.lastTimestamp | tail -n 15
  } >&2 2>&1 || true
  exit 1
}

# A failed leak check prints no log: vm_fail would print the value that the check has just found.
leak() { echo "FAIL $*" >&2; exit 1; }

# vm_logs: every line of the external sidecar, all starts.
vm_logs() { docker exec "$VM" sh -c 'cat /var/log/mimic/*.log'; }
# vm_lines <jq boolean>: the number of sidecar log lines for which the boolean holds.
vm_lines() { vm_logs | jq -R -s "[split(\"\n\")[] | fromjson? | objects | select($1)] | length"; }
vm_has() { (( $(vm_lines "$1") > 0 )); }
# vm_access <jq boolean>: the access lines only.
vm_access() { vm_lines ".target == \"access\" and ($1)"; }
vm_has_access() { (( $(vm_access "$1") > 0 )); }

# app_call <url> [curl args]: one call of the app (UID 2000) with the canary in the headers and the query; prints the
# status. The bundle is the one that the sidecar writes for the app.
app_call() {
  local url=$1
  shift
  docker exec -u app "$VM" curl -sS --max-time 10 --cacert /var/lib/mimic/trust/host/ca-bundle.pem -o /dev/null \
    -w '%{http_code}' -H "Authorization: Bearer $CANARY" -H "X-Api-Key: $CANARY" "$@" "$url?api_key=$CANARY"
}
# in_call <port> <path>: a request from outside the VM (the kind node) to a port of the VM; prints the status.
in_call() {
  docker exec "$CLUSTER-control-plane" curl -sS --max-time 10 -o /dev/null -w '%{http_code}' \
    -H "Authorization: Bearer $CANARY" "http://$vm_ip:$1$2"
}
expect_200() {
  local got
  got=$("$@") || vm_fail "the call failed: $*"
  [[ $got == 200 ]] || vm_fail "status $got, want 200: $*"
}

start_sidecar() {
  docker exec -d -u mimic "$VM" sh /opt/start-sidecar.sh "$1"
  wait_for 30 docker exec "$VM" curl -fs -o /dev/null --max-time 2 http://127.0.0.1:15100/readyz \
    || vm_fail "the external sidecar is not ready"
}
sidecar_gone() { ! docker exec "$VM" pgrep -x mimic-sidecar >/dev/null; }
stop_sidecar() {
  docker exec "$VM" pkill -TERM -x mimic-sidecar || vm_fail "no external sidecar to stop"
  wait_for 40 sidecar_gone || vm_fail "the external sidecar did not stop"
}

set_mode() { kubectl -n vm patch mimicworkload app --type merge -p "{\"spec\":{\"mode\":\"$1\"}}" >/dev/null; }
# status_is <jq boolean>: holds on the MimicWorkload, and the status is that of its generation.
status_is() {
  kubectl -n vm get mimicworkload app -o json \
    | jq -e ".status.observedGeneration == .metadata.generation and ($1)" >/dev/null
}
condition() {
  echo "any(.status.conditions[]?; .type == \"ModeApplied\" and .status == \"$1\" and .reason == \"$2\")"
}
MOCK_APPLIED=".status.mode.mode == \"mock\" and .status.mode.instances == 1 and .status.mode.pods == 0 and $(condition True PodsFollowing)"

provider_count() {
  kubectl -n vm-provider logs deploy/provider --tail=-1 | jq -R -s '[split("\n")[] | fromjson? | objects | select(.method)] | length'
}

# mocked <id>: in mock, the recorded HTTPS call gets its recorded answer, another call gets 599, and the provider gets
# no new request.
mocked() {
  local before got
  before=$(provider_count)
  got=$(app_call "$HTTPS/rates/1" -D /tmp/mock-headers) || vm_fail "$1: the recorded call failed"
  [[ $got == 200 ]] || vm_fail "$1: the recorded HTTPS call got $got in mock"
  docker exec "$VM" grep -qi '^x-mimic-match:' /tmp/mock-headers || vm_fail "$1: the recorded HTTPS call was not answered by the mock"
  got=$(app_call "$HTTPS/never-recorded") || vm_fail "$1: the unrecorded call failed"
  [[ $got == 599 ]] || vm_fail "$1: the unrecorded call got $got, want 599"
  [[ $(provider_count) == "$before" ]] || vm_fail "$1: the provider counted a new request in mock"
}

# vm_code: the status of an egress pull on the VM listener, with the token of standard input.
vm_code() {
  { printf 'Authorization: Bearer '; cat; } | docker exec -i "$VM" curl -sS --max-time 10 -o /dev/null -w '%{http_code}' \
    --cacert /etc/mimic/controller-ca.pem --resolve "$SERVER:$vm_port:$node_ip" -H @- \
    "https://$SERVER:$vm_port/v1/workloads/app/egress?format=2"
}

# --- set-up ----------------------------------------------------------------------------------------------------------
e2e_cluster_up
e2e_load_images

log "build the VM image (mimic-sidecar and mimic-init of the release archive, nft, python)"
base_image=$(scripts/pinned-image.sh e2e-python)
[[ $base_image == *@sha256:* ]] || { echo "FAIL the base image is not pinned" >&2; exit 1; }
docker buildx build -q --target external --output "type=local,dest=$WORK/bin" . >/dev/null
docker build -q -f scripts/e2e/vm/Dockerfile --build-arg BASE_IMAGE="$base_image" -t "$VM_IMAGE" "$WORK/bin" >/dev/null

node_ip=$(docker inspect -f '{{(index .NetworkSettings.Networks "kind").IPAddress}}' "$CLUSTER-control-plane")
subnet=$(docker network inspect kind -f '{{range .IPAM.Config}}{{println .Subnet}}{{end}}' | awk '/^[0-9]+\./ { print; exit }')
[[ -n $node_ip && -n $subnet ]] || { echo "FAIL no IPv4 address or subnet of the kind network" >&2; exit 1; }

for ns in "$NS" vm vm-provider; do
  kubectl create namespace "$ns" >/dev/null
done

VM_VALUES=(--set vm.enabled=true --set vm.service.type=NodePort --set "vm.sourceRanges={$subnet}"
  --set controller.status.interval=5s --set controller.status.podWindow=30s)
log "helm install with vm.enabled, NodePort, sourceRanges $subnet"
e2e_helm_install "$RELEASE" "$NS" "$IMAGE" "$INIT_IMAGE" "${VM_VALUES[@]}" >/dev/null

log "vm_07: the API server checks spec.vm, and accepts the LoadBalancer render"
crd_case() {
  printf 'apiVersion: mimic.platform.io/v1alpha1\nkind: MimicWorkload\nmetadata: {name: crd, namespace: vm}\nspec: {deployment: crd, vm: %s}\n' "$1" \
    | kubectl apply --dry-run=server -f - 2>&1
}
long=$(printf 'a%.0s' {1..253})
crd_case '{serviceAccountName: vm-pay}' >/dev/null || vm_fail "vm_07: spec.vm.serviceAccountName vm-pay was refused"
crd_case "{serviceAccountName: $long}" >/dev/null || vm_fail "vm_07: a name of 253 characters was refused"
for bad in '{}' '{serviceAccountName: Vm-Pay}' "{serviceAccountName: ${long}a}"; do
  if out=$(crd_case "$bad"); then vm_fail "vm_07: spec.vm ${bad:0:60} was accepted"; fi
  found -F "spec.vm.serviceAccountName" <<<"$out" || vm_fail "vm_07: spec.vm ${bad:0:60} failed for another reason: $out"
done
helm template "$RELEASE" deploy/helm/mimic -n "$NS" --show-only templates/controller.yaml --set vm.enabled=true \
  --set "vm.sourceRanges={$subnet}" | kubectl apply -n "$NS" --dry-run=server -f - >/dev/null \
  || vm_fail "vm_07: the API server refuses the LoadBalancer render"

log "the HTTPS provider in the cluster, with a NodePort"
e2e_ca_init "$WORK"
e2e_issue_cert "$WORK" provider e2e-ca provider.vm.test
kubectl -n vm-provider create secret tls certs --cert="$WORK/provider.crt" --key="$WORK/provider.key" >/dev/null
kubectl -n vm-provider create configmap code --from-file=vm_server.py=scripts/e2e/apps/vm_server.py >/dev/null
kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: provider, namespace: vm-provider}
spec:
  selector: {matchLabels: {app: provider}}
  template:
    metadata: {labels: {app: provider}}
    spec:
      terminationGracePeriodSeconds: 1
      containers:
        - name: provider
          image: $(scripts/pinned-image.sh e2e-app)
          command: [python3, -u, /code/vm_server.py, "8080", --tls, "8443", /certs/tls.crt, /certs/tls.key]
          readinessProbe: {tcpSocket: {port: 8443}, periodSeconds: 1}
          volumeMounts:
            - {name: code, mountPath: /code, readOnly: true}
            - {name: certs, mountPath: /certs, readOnly: true}
      volumes:
        - {name: code, configMap: {name: code}}
        - {name: certs, secret: {secretName: certs}}
---
apiVersion: v1
kind: Service
metadata: {name: provider, namespace: vm-provider}
spec:
  type: NodePort
  selector: {app: provider}
  ports:
    - {name: http, port: 8080}
    - {name: https, port: 8443}
YAML
kubectl -n vm-provider rollout status deploy/provider --timeout=3m >/dev/null || vm_fail "the provider did not roll out"
http_port=$(kubectl -n vm-provider get svc provider -o jsonpath='{.spec.ports[0].nodePort}')
https_port=$(kubectl -n vm-provider get svc provider -o jsonpath='{.spec.ports[1].nodePort}')
HTTP=http://provider.vm.test:$http_port
HTTPS=https://provider.vm.test:$https_port
vm_port=$(kubectl -n "$NS" get svc "$RELEASE-vm-api" -o jsonpath='{.spec.ports[0].nodePort}')

log "vm_07: the NetworkPolicy admits the VM listener from vm.sourceRanges only"
ctl_ip=$(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o jsonpath='{.items[0].status.podIP}')
pod_connect() {
  kubectl -n vm-provider exec deploy/provider -- python3 -c \
    'import socket, sys; socket.create_connection((sys.argv[1], int(sys.argv[2])), 5).close()' "$ctl_ip" "$1" 2>/dev/null
}
pod_connect 8443 || vm_fail "vm_07: a pod cannot reach the webhook port: the control of the check fails"
if pod_connect 8445; then vm_fail "vm_07: a pod outside vm.sourceRanges reached the VM listener"; fi

log "the MimicWorkload, the service account, the Secret and the VM credential"
kubectl apply -f - >/dev/null <<YAML
apiVersion: v1
kind: ServiceAccount
metadata: {name: vm-app, namespace: vm}
---
apiVersion: v1
kind: Secret
metadata: {name: vm-1-token, namespace: vm}
---
apiVersion: v1
kind: Pod
metadata: {name: p, namespace: vm}
spec:
  serviceAccountName: vm-app
  terminationGracePeriodSeconds: 1
  containers: [{name: p, image: "$(scripts/pinned-image.sh e2e-app)", command: [sleep, "3600"]}]
---
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: app, namespace: vm}
spec: {deployment: app, mode: discovery, vm: {serviceAccountName: vm-app}}
YAML
ca_bundle() {
  kubectl get mutatingwebhookconfiguration "$RELEASE-injector" -o jsonpath='{.webhooks[0].clientConfig.caBundle}'
}
# kubectl exits 0 on an empty value.
ca_bundle_set() { [[ -n $(ca_bundle) ]]; }
wait_for 60 ca_bundle_set || vm_fail "the webhook has no caBundle"
ca_bundle | base64 -d > "$WORK/controller-ca.pem"
(umask 077; kubectl -n vm create token vm-app --audience mimic.platform.io \
  --bound-object-kind Secret --bound-object-name vm-1-token > "$WORK/token")

log "the container that plays the VM"
docker run -d --name "$VM" --network kind --cap-add NET_ADMIN --add-host "provider.vm.test:$node_ip" "$VM_IMAGE" \
  sleep 3600 >/dev/null
VM_UP=1
vm_ip=$(docker inspect -f '{{(index .NetworkSettings.Networks "kind").IPAddress}}' "$VM")
# The metadata service of a cloud: a container that holds 169.254.169.254 and serves port 80, so that a redirect of
# the address would give an HTTP exchange, with its access line.
docker run -d --name "$MDS" --network kind --cap-add NET_ADMIN "$VM_IMAGE" sleep 3600 >/dev/null
docker cp scripts/e2e/apps/vm_server.py "$MDS:/opt/vm_server.py"
docker exec "$MDS" ip addr add 169.254.169.254/32 dev eth0
docker exec -d "$MDS" python3 /opt/vm_server.py 80
docker exec "$VM" ip route add 169.254.169.254/32 \
  via "$(docker inspect -f '{{(index .NetworkSettings.Networks "kind").IPAddress}}' "$MDS")"
cat > "$WORK/mimic.env" <<ENV
MIMIC_ROLE=external
MIMIC_WORKLOAD=app
MIMIC_POD_NAMESPACE=vm
MIMIC_CONTROLLER_URL=https://$node_ip:$vm_port
MIMIC_CONTROLLER_SERVER_NAME=$SERVER
MIMIC_TLS_TOKEN_FILE=/etc/mimic/token
MIMIC_TRUST_DIR=/var/lib/mimic
MIMIC_DISCOVERY_PUSH_INTERVAL=5s
MIMIC_EGRESS_PULL_INTERVAL=5s
ENV
cat > "$WORK/start-sidecar.sh" <<'SH'
set -a
. /etc/mimic/mimic.env
MIMIC_CONTROLLER_CA=$(cat /etc/mimic/controller-ca.pem)
exec mimic-sidecar >>"/var/log/mimic/$1.log" 2>&1
SH
docker cp "$WORK/mimic.env" "$VM:/etc/mimic/mimic.env"
docker cp "$WORK/controller-ca.pem" "$VM:/etc/mimic/controller-ca.pem"
docker cp "$WORK/start-sidecar.sh" "$VM:/opt/start-sidecar.sh"
docker cp scripts/e2e/apps/vm_server.py "$VM:/opt/vm_server.py"
docker cp "$WORK/e2e-ca.crt" "$VM:/usr/local/share/ca-certificates/mimic-e2e.crt"
docker exec -i "$VM" sh -c 'umask 077; cat > /etc/mimic/token && chown mimic /etc/mimic/token' < "$WORK/token"
docker exec "$VM" sh -c 'chmod 0644 /etc/mimic/mimic.env /etc/mimic/controller-ca.pem /opt/start-sidecar.sh /opt/vm_server.py \
  && chown mimic /var/log/mimic && update-ca-certificates >/dev/null'

log "vm_13: install writes the table inet mimic only, and a second install gives the same rules"
docker exec "$VM" nft 'add table inet filter; add chain inet filter input { type filter hook input priority 0; }; add rule inet filter input counter'
filter_before=$(docker exec "$VM" nft -s list table inet filter)
# As the unit does: root with CAP_NET_ADMIN only.
mimic_init() {
  docker exec -e MIMIC_REDIRECT_TARGET=host -e MIMIC_REDIRECT_ACTION=install -e MIMIC_APP_UIDS=2000 \
    -e MIMIC_PROXY_UID=1337 -e MIMIC_INBOUND_PORTS=8080 "$VM" \
    setpriv --bounding-set=-all,+net_admin --inh-caps=-all mimic-init >/dev/null
}
mimic_init || vm_fail "vm_13: mimic-init install failed"
tables=$(docker exec "$VM" nft list tables)
for t in "table inet filter" "table inet mimic"; do
  found -Fx "$t" <<<"$tables" || vm_fail "vm_13: no $t after install: $tables"
done
[[ $(docker exec "$VM" nft -s list table inet filter) == "$filter_before" ]] || vm_fail "vm_13: install changed inet filter"
mimic_before=$(docker exec "$VM" nft list table inet mimic)
mimic_init || vm_fail "vm_13: the second install failed"
[[ $(docker exec "$VM" nft list table inet mimic) == "$mimic_before" ]] || vm_fail "vm_13: the second install gives other rules"

docker exec -d -u app "$VM" python3 /opt/vm_server.py 8080 9999
start_sidecar first
wait_for 30 vm_has '.message == "mode changed" and .mode == "discovery"' || vm_fail "the external sidecar did not pull mode discovery"

log "vm_13: UID 2000 is captured, UID 0 and link-local are not; only the listed inbound port is captured"
wait_for 30 docker exec "$VM" curl -fs -o /dev/null --max-time 2 http://169.254.169.254/ready \
  || vm_fail "vm_13: the metadata service does not answer"
expect_200 app_call http://169.254.169.254/vm13-linklocal
expect_200 app_call "$HTTP/vm13-app"
expect_200 docker exec "$VM" curl -sS --max-time 10 -o /dev/null -w '%{http_code}' "$HTTP/vm13-root"
expect_200 app_call "$HTTP/vm13-app-again"
wait_for 20 vm_has_access '.direction == "outbound" and .path == "/vm13-app-again"' || vm_fail "vm_13: no outbound access line for UID 2000"
(( $(vm_access '.direction == "outbound" and .path == "/vm13-app"') == 1 )) || vm_fail "vm_13: no outbound access line for the request of UID 2000"
(( $(vm_access '.path == "/vm13-root"') == 0 )) || vm_fail "vm_13: the request of UID 0 has an access line"
(( $(vm_access '.path == "/vm13-linklocal"') == 0 )) || vm_fail "vm_13: the request to 169.254.169.254 has an access line"
wait_for 30 in_call 8080 /vm13-ready >/dev/null || vm_fail "vm_13: the app of the VM does not answer"
expect_200 in_call 8080 /vm13-in
expect_200 in_call 9999 /vm13-not-listed
expect_200 in_call 8080 /vm13-in-again
wait_for 20 vm_has_access '.direction == "inbound" and .path == "/vm13-in-again"' || vm_fail "vm_13: no inbound access line for the port 8080"
(( $(vm_access '.direction == "inbound" and .path == "/vm13-in"') == 1 )) || vm_fail "vm_13: no inbound access line for the request to 8080"
(( $(vm_access '.path == "/vm13-not-listed"') == 0 )) || vm_fail "vm_13: a port that is not in MIMIC_INBOUND_PORTS has an access line"
# The redirect comes before the input hook, so a rule of the host firewall on the app port does not match the connection
# of the client (#868). The rules of the wiki do: they are loaded as written, with a range of this network in the IPv4
# one. The other host listens on 8080 too, so that a rule that drops its answers is seen.
rule4=$(grep -x 'iifname .* ip saddr .* drop' docs/wiki/VM.md) || vm_fail "vm_13: docs/wiki/VM.md has no IPv4 drop rule"
rule6=$(grep -x 'iifname .* ip6 saddr .* drop' docs/wiki/VM.md) || vm_fail "vm_13: docs/wiki/VM.md has no IPv6 drop rule"
[[ $rule4 == *10.20.0.0/24* ]] || vm_fail "vm_13: the IPv4 drop rule of the wiki has no range 10.20.0.0/24"
# allow <IPv4 range>: replaces the drop rules of inet filter with the documented ones, for clients of this range.
allow() {
  local handle
  for handle in $(docker exec "$VM" nft -a list chain inet filter input | sed -n 's/.* drop # handle //p'); do
    docker exec "$VM" nft delete rule inet filter input handle "$handle"
  done
  docker exec "$VM" nft "add rule inet filter input ${rule4/10.20.0.0\/24/$1}"
  docker exec "$VM" nft "add rule inet filter input $rule6"
}
docker exec -d "$MDS" python3 /opt/vm_server.py 8080
mds_ip=$(docker inspect -f '{{(index .NetworkSettings.Networks "kind").IPAddress}}' "$MDS")
wait_for 30 docker exec "$VM" curl -fs -o /dev/null --max-time 2 "http://$mds_ip:8080/ready" \
  || vm_fail "vm_13: the other host does not answer on 8080"
allow 192.0.2.0/24
status=0
in_call 8080 /vm13-dropped >/dev/null 2>&1 || status=$?
[[ $status == 28 ]] || vm_fail "vm_13: a client out of the range of the wiki rule: curl ended $status, want 28 (no answer)"
expect_200 docker exec "$VM" curl -sS --max-time 10 -o /dev/null -w '%{http_code}' "http://$mds_ip:8080/vm13-out"
allow "$node_ip"
expect_200 in_call 8080 /vm13-accepted
wait_for 20 vm_has_access '.direction == "inbound" and .path == "/vm13-accepted"' || vm_fail "vm_13: no inbound access line for a client in the range"
(( $(vm_access '.path == "/vm13-dropped"') == 0 )) || vm_fail "vm_13: the dropped request has an access line"

log "vm_14: discovery records the inbound template and the provider of vm/app"
for i in 1 2 3; do
  expect_200 in_call 8080 "/front/$i"
  expect_200 app_call "$HTTP/users/$i"
  expect_200 app_call "$HTTPS/rates/$i"
done
wait_for 90 status_is '.status.discovery.pods == 1' || vm_fail "vm_14: status.discovery.pods is not 1 within 90 s"
e2e_ui_forward "$NS" "$RELEASE" "$UI_PORT" UI_PF || vm_fail "vm_14: no port-forward to the read API"
api() { curl -fsS --max-time 10 "http://127.0.0.1:$UI_PORT/v1/workloads$1"; }
listed() {
  api /vm/app/openapi | jq -e --arg a "outbound-provider.vm.test:$https_port" \
    '[.documents[].id] | index("inbound-8080") != null and index($a) != null' >/dev/null
}
wait_for 60 listed || vm_fail "vm_14: the read API does not list inbound-8080 and the provider: $(api /vm/app/openapi)"
api /vm/app/openapi/inbound-8080 | jq -e '.paths | keys | any(test("^/front/\\{[^}]+\\}$"))' >/dev/null \
  || vm_fail "vm_14: the inbound document has no template of /front/<id>"
egress_ready() {
  docker exec "$VM" curl -fsS --max-time 5 http://127.0.0.1:15100/egress \
    | jq -e --arg h "provider.vm.test:$https_port" '.authorities | has($h)' >/dev/null
}
wait_for 60 egress_ready || vm_fail "vm_14: the external sidecar did not pull the egress of the provider"

log "vm_14: the VM listener refuses a pod token and an unbound token"
[[ $(vm_code < "$WORK/token") == 200 ]] || vm_fail "vm_14: the VM credential did not get 200: the control of the check fails"
got=$(kubectl -n vm create token vm-app --audience mimic.platform.io --bound-object-kind Pod --bound-object-name p | vm_code)
[[ $got == 403 ]] || vm_fail "vm_14: a pod token got $got on the VM listener, want 403"
got=$(kubectl -n vm create token vm-app --audience mimic.platform.io | vm_code)
[[ $got == 403 ]] || vm_fail "vm_14: a token with no bound object got $got on the VM listener, want 403"

log "vm_14: mock answers the recorded call, and the status counts one instance"
set_mode mock
wait_for 90 status_is "$MOCK_APPLIED" || vm_fail "vm_14: ModeApplied is not True with instances 1 and pods 0 within 90 s"
mocked vm_14

log "vm_14: with no sidecar ModeApplied is False NoInstancePulls, and the sidecar restarts in its saved mode"
stop_sidecar
set_mode discovery
# MIMIC_STATUS_POD_WINDOW (30s) and one status interval (5s), with room.
wait_for 60 status_is ".status.mode.instances == 0 and $(condition False NoInstancePulls)" \
  || vm_fail "vm_14: ModeApplied is not False NoInstancePulls"
start_sidecar second
vm_logs | jq -R -s -e '[split("\n")[] | fromjson? | objects | select(.message == "mode changed" and .mode == "mock" and .source == "state")] | length == 1' >/dev/null \
  || vm_fail "vm_14: the restarted sidecar did not start in mock from its saved state"
set_mode mock
wait_for 90 status_is "$MOCK_APPLIED" || vm_fail "vm_14: ModeApplied is not True again after the restart"

log "vm_14: a deleted Secret revokes the VM credential, and the app stays in mock"
PUSH_401='.message == "report push failed" and .level == "WARN" and .status == 401'
(( $(vm_lines "$PUSH_401") == 0 )) || vm_fail "vm_14: a push got 401 before the deletion of the Secret"
kubectl -n vm delete secret vm-1-token >/dev/null
revoked() {
  # An inbound request gives the sidecar a report to push.
  in_call 8080 /front/9 >/dev/null 2>&1 || true
  vm_has "$PUSH_401"
}
wait_for 180 revoked || vm_fail "vm_14: no WARN report push failed with status 401 within 180 s"
mocked "vm_14 (revoked)"

log "vm_14: no canary in a log or in the read API; each accepted request of the VM names its instance"
vm_logs > "$WORK/sidecar.log"
kubectl -n "$NS" logs -l app.kubernetes.io/name=mimic-controller --tail=-1 --max-log-requests 5 > "$WORK/controller.log"
for path in "" /vm/app /vm/app/report /vm/app/endpoints /vm/app/openapi /vm/app/openapi/inbound-8080 \
  "/vm/app/openapi/outbound-provider.vm.test:$https_port" "/vm/app/openapi/outbound-provider.vm.test:$http_port"; do
  api "$path" >> "$WORK/read-api.json" || vm_fail "vm_14: the read API does not answer /v1/workloads$path"
done
for f in sidecar.log controller.log read-api.json; do
  if found -F "$CANARY" "$WORK/$f"; then leak "vm_14: the secret canary is in $f"; fi
  if found -F -f "$WORK/token" "$WORK/$f"; then leak "vm_14: the VM credential is in $f"; fi
done
# No pod is injected here, so each accepted request is one of the VM.
jq -R -s -e '[split("\n")[] | fromjson? | objects | select(.target == "sidecar_api" and (.result == "ok" or .result == "duplicate"))]
  | length > 0 and all(.listener == "vm" and .pod == "vm-1-token")' < "$WORK/controller.log" >/dev/null \
  || vm_fail "vm_14: an accepted request of the VM has no listener: vm line with pod: vm-1-token"

log "vm_13: with the sidecar stopped a new connection is refused; remove opens it again and keeps inet filter"
stop_sidecar
status=0
app_call "$HTTP/vm13-closed" >/dev/null 2>&1 || status=$?
[[ $status == 7 ]] || vm_fail "vm_13: with the sidecar stopped curl of UID 2000 ended $status, want 7 (refused)"
# The command as the wiki gives it, with no other variable.
remove=$(grep -x 'MIMIC_REDIRECT_TARGET=host MIMIC_REDIRECT_ACTION=remove /usr/local/bin/mimic-init' docs/wiki/VM.md) \
  || vm_fail "vm_13: docs/wiki/VM.md has no removal command"
docker exec "$VM" sh -c "$remove" >/dev/null || vm_fail "vm_13: the removal command of the wiki failed"
expect_200 app_call "$HTTP/vm13-removed"
tables=$(docker exec "$VM" nft list tables)
found -Fx "table inet filter" <<<"$tables" || vm_fail "vm_13: remove took inet filter: $tables"
if found -Fx "table inet mimic" <<<"$tables"; then vm_fail "vm_13: remove left inet mimic"; fi

echo "e2e-vm passed (VM-07 CRD and NetworkPolicy, VM-13, VM-14)"
