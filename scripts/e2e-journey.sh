#!/usr/bin/env bash
# Clean-cluster SRE journey e2e (spec §12.42 JRN-01..JRN-05, #616; §12.45 DEV-01, DEV-02, #709).
# Usage: CLUSTER=<name> [KEEP_CLUSTER=0|1] [SKIP_BUILD=0|1] [JOURNEY_TIMINGS_OUT=<path>] scripts/e2e-journey.sh
set -euo pipefail
cd "$(dirname "$0")/.."

CLUSTER=${CLUSTER:-}
if [[ -z $CLUSTER || $CLUSTER == mimic-e2e ]]; then
  echo "FAIL CLUSTER must be set to a non-default cluster name (never mimic-e2e)" >&2
  exit 2
fi

# The cleanup below deletes $CLUSTER, so never adopt a cluster that already exists.
clusters=$(kind get clusters 2>/dev/null || true)
if grep -qx -- "$CLUSTER" <<<"$clusters"; then
  echo "FAIL kind cluster $CLUSTER already exists; use a new CLUSTER name (this script deletes its cluster on exit)" >&2
  exit 2
fi

RELEASE=${RELEASE:-mimic}
NS=${NS:-mimic-system}
TAG=${TAG:-jrn-$(git rev-parse --short HEAD 2>/dev/null || echo dev)}
IMAGE=${IMAGE:-ghcr.io/thaliph/mimic:$TAG}
INIT_IMAGE=${INIT_IMAGE:-ghcr.io/thaliph/mimic-init:$TAG}
PY_DERIVED="mimic-e2e-python:$TAG"
KEEP_CLUSTER=${KEEP_CLUSTER:-0}
SKIP_BUILD=${SKIP_BUILD:-0}
UI_PORT=${UI_PORT:-18096}
JOURNEY_TIMINGS_OUT=${JOURNEY_TIMINGS_OUT:-${JRN_TIMING_FILE:-}}

BUILT=0
DEV_NS_CREATED=0
E2E_UI_PF_PID=""
WORK=$(mktemp -d)

log() { echo "==> $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }

# shellcheck source=scripts/e2e/lib.sh
source scripts/e2e/lib.sh

cleanup() {
  if [[ -n $E2E_UI_PF_PID ]]; then
    kill "$E2E_UI_PF_PID" >/dev/null 2>&1 || true
    wait "$E2E_UI_PF_PID" >/dev/null 2>&1 || true
  fi
  if [[ $DEV_NS_CREATED == 1 ]] && e2e_on_cluster; then
    kubectl delete namespace jrn-dev --ignore-not-found --wait=false --request-timeout=20s >/dev/null 2>&1 || true
  fi
  if [[ $BUILT == 1 ]]; then
    docker rmi "$IMAGE" "$INIT_IMAGE" >/dev/null 2>&1 || true
  fi
  docker rmi "$PY_DERIVED" >/dev/null 2>&1 || true
  rm -rf "$WORK"
  if [[ $KEEP_CLUSTER != 1 ]]; then
    kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true
  fi
  e2e_kubeconfig_cleanup
}
trap cleanup EXIT

upstream_count() {
  local ns=$1 label=$2 container=$3
  local pods p log n total=0
  pods=$(kubectl -n "$ns" get pods -l "$label" -o jsonpath='{.items[*].metadata.name}') || return 1
  for p in $pods; do
    log=$(kubectl -n "$ns" logs "$p" -c "$container") || return 1
    n=$(jq -R -s 'split("\n") | map(fromjson? | select(. != null)) | length' <<< "$log") || return 1
    total=$((total + n))
  done
  echo "$total"
}

client_get() {
  local path=$1 canary=${2:-} ns=${3:-jrn-app}
  kubectl -n jrn-client exec deploy/client -- python3 -c '
import json, sys, urllib.error, urllib.request
url, canary = sys.argv[1], sys.argv[2]
headers = {"Authorization": f"Bearer {canary}", "X-Tenant-Key": canary} if canary else {}
try:
    with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=20) as r:
        body = r.read().decode("utf-8", "replace")
        print(json.dumps({"status": r.status, "body": body}))
except urllib.error.HTTPError as e:
    body = e.read().decode("utf-8", "replace")
    print(json.dumps({"status": e.code, "body": body}))
' "http://front.$ns.svc:8080$path" "$canary"
}

wait_client_200() {
  local path=$1 end=$((SECONDS + 30)) status
  while (( SECONDS < end )); do
    status=$(client_get "$path" | jq -r '.status' 2>/dev/null || echo 0)
    [[ $status == 200 ]] && return 0
    sleep 2
  done
  return 1
}

client_put() {
  local path=$1 canary=$2
  kubectl -n jrn-client exec deploy/client -- python3 -c '
import json, sys, urllib.error, urllib.request
url, canary = sys.argv[1], sys.argv[2]
data = json.dumps({"name": "jrn", "secret": canary}).encode()
headers = {"Content-Type": "application/json", "Authorization": f"Bearer {canary}", "X-Tenant-Key": canary}
try:
    with urllib.request.urlopen(urllib.request.Request(url, data=data, headers=headers, method="PUT"), timeout=20) as r:
        body = r.read().decode("utf-8", "replace")
        print(json.dumps({"status": r.status, "body": body}))
except urllib.error.HTTPError as e:
    body = e.read().decode("utf-8", "replace")
    print(json.dumps({"status": e.code, "body": body}))
' "http://front.jrn-app.svc:8080$path" "$canary"
}

TOTAL_T0=$SECONDS
K8S_VER=""
CANARY="jrn-$(openssl rand -hex 16)"

# --- JRN-01: Install, inject selected workload, and verify live smoke -------------------------------
jrn_01() {
  local t0=$SECONDS
  log "jrn_01: cluster up, load images, install chart into restricted $NS"
  e2e_cluster_up
  K8S_VER=$(kubectl version -o json | sed -n 's/.*"gitVersion": "v\([0-9]*\.[0-9]*\).*/\1/p' | tail -1)
  e2e_load_images

  kubectl create namespace "$NS" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl label --overwrite namespace "$NS" \
    pod-security.kubernetes.io/enforce=restricted pod-security.kubernetes.io/warn=restricted >/dev/null
  e2e_helm_install "$RELEASE" "$NS" "$IMAGE" "$INIT_IMAGE" \
    --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false

  e2e_ca_init "$WORK" e2e-ca
  e2e_issue_cert "$WORK" provider e2e-ca provider.jrn-upstream.svc
  e2e_derive_python "$WORK" "$PY_DERIVED" e2e-ca

  local py_img
  py_img=$(scripts/pinned-image.sh e2e-python)

  for ns in jrn-app jrn-upstream jrn-client; do
    kubectl create namespace "$ns" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  done
  kubectl label --overwrite namespace jrn-app \
    mimic.platform.io/inject=selected pod-security.kubernetes.io/enforce=privileged >/dev/null
  wait_webhook_ready jrn-app || fail "jrn_01: the injection webhook is not ready for jrn-app"

  kubectl -n jrn-app create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl -n jrn-upstream create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl -n jrn-upstream create configmap provider-code --from-file=provider.py=scripts/e2e/apps/provider.py \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl -n jrn-upstream create secret tls provider-tls \
    --cert="$WORK/provider.crt" --key="$WORK/provider.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null

  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: front, namespace: jrn-app}
spec:
  deployment: front
  mode: none
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: users, namespace: jrn-upstream}
spec:
  replicas: 1
  selector: {matchLabels: {app: users}}
  template:
    metadata: {labels: {app: users}}
    spec:
      containers:
        - name: app
          image: $py_img
          command: ["python3", "/apps/service.py"]
          env: [{name: APP_NAME, value: users}]
          ports: [{containerPort: 8080}]
          volumeMounts: [{name: code, mountPath: /apps, readOnly: true}]
      volumes: [{name: code, configMap: {name: apps-code}}]
---
apiVersion: v1
kind: Service
metadata: {name: users, namespace: jrn-upstream}
spec:
  selector: {app: users}
  ports: [{port: 8080, targetPort: 8080}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: provider, namespace: jrn-upstream}
spec:
  replicas: 1
  selector: {matchLabels: {app: provider}}
  template:
    metadata: {labels: {app: provider}}
    spec:
      containers:
        - name: provider
          image: $py_img
          command: ["python3", "/app/provider.py"]
          ports: [{containerPort: 8443}]
          volumeMounts:
            - {name: code, mountPath: /app, readOnly: true}
            - {name: certs, mountPath: /certs, readOnly: true}
      volumes:
        - {name: code, configMap: {name: provider-code}}
        - {name: certs, secret: {secretName: provider-tls}}
---
apiVersion: v1
kind: Service
metadata: {name: provider, namespace: jrn-upstream}
spec:
  selector: {app: provider}
  ports: [{port: 443, targetPort: 8443}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: tcp-echo, namespace: jrn-upstream}
spec:
  replicas: 1
  selector: {matchLabels: {app: tcp-echo}}
  template:
    metadata:
      labels: {app: tcp-echo}
    spec:
      containers:
        - name: tcp-echo
          image: $py_img
          command:
            - python3
            - -c
            - |
              import json, socket
              s = socket.socket()
              s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
              s.bind(("0.0.0.0", 9000))
              s.listen(32)
              while True:
                  c, a = s.accept()
                  print(json.dumps({"app": "tcp-echo", "peer": a[0]}), flush=True)
                  d = c.recv(1024)
                  if d: c.sendall(d)
                  c.close()
          ports: [{containerPort: 9000}]
---
apiVersion: v1
kind: Service
metadata: {name: tcp-echo, namespace: jrn-upstream}
spec:
  selector: {app: tcp-echo}
  ports: [{port: 9000, targetPort: 9000}]
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: client, namespace: jrn-client}
spec:
  replicas: 1
  selector: {matchLabels: {app: client}}
  template:
    metadata: {labels: {app: client}}
    spec:
      containers:
        - name: app
          image: $py_img
          command: ["sleep", "infinity"]
YAML

  wait_for 30 kubectl -n jrn-app get mimicworkload front >/dev/null || fail "jrn_01: MimicWorkload front not visible"
  sleep 2

  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: front, namespace: jrn-app}
spec:
  replicas: 2
  selector: {matchLabels: {app: front}}
  template:
    metadata: {labels: {app: front}}
    spec:
      containers:
        - name: app
          image: $PY_DERIVED
          command: ["python3", "/apps/service.py"]
          env:
            - {name: APP_NAME, value: front}
            - {name: UPSTREAM, value: "http://users.jrn-upstream.svc:8080"}
            - {name: PROVIDER, value: "https://provider.jrn-upstream.svc"}
          ports: [{containerPort: 8080}]
          volumeMounts: [{name: code, mountPath: /apps, readOnly: true}]
      volumes: [{name: code, configMap: {name: apps-code}}]
---
apiVersion: v1
kind: Service
metadata: {name: front, namespace: jrn-app}
spec:
  selector: {app: front}
  ports: [{port: 8080, targetPort: 8080}]
YAML

  kubectl -n jrn-upstream rollout status deploy/users --timeout=3m >/dev/null
  kubectl -n jrn-upstream rollout status deploy/provider --timeout=3m >/dev/null
  kubectl -n jrn-upstream rollout status deploy/tcp-echo --timeout=3m >/dev/null
  kubectl -n jrn-app rollout status deploy/front --timeout=3m >/dev/null
  kubectl -n jrn-client rollout status deploy/client --timeout=3m >/dev/null

  local p
  for p in $(live_pods jrn-app app=front); do
    kubectl -n jrn-app get pod "$p" -o json | jq -e '
      (.metadata.annotations["mimic.platform.io/injected"] != null)
      and ([.spec.initContainers[].name] | index("mimic-init") != null and index("mimic-sidecar") != null and index("mimic-trust-0") != null)
      and ([.spec.volumes[].name] | index("mimic-trust") != null)
    ' >/dev/null || fail "jrn_01: pod $p missing mimic injection"
  done
  for p in $(live_pods jrn-upstream app=users) $(live_pods jrn-client app=client); do
    local ns_check=jrn-upstream
    [[ $p == client-* ]] && ns_check=jrn-client
    kubectl -n "$ns_check" get pod "$p" -o json | jq -e '.metadata.annotations["mimic.platform.io/injected"] == null' >/dev/null \
      || fail "jrn_01: untargeted pod $p was injected"
  done

  wait_client_200 /front/users/1 || fail "jrn_01: live GET users failed"
  wait_client_200 /front/provider/ping || fail "jrn_01: live GET provider failed"
  JRN_01_S=$((SECONDS - t0))
}

# --- JRN-02: Mode none (0 pushes) -> Discovery + redaction ----------------------------------------
jrn_02() {
  local t0=$SECONDS
  log "jrn_02: verify none stores nothing, then switch to discovery with redact"
  [[ $(client_get /front/users/2 "$CANARY" | jq -r '.status') == 200 ]] || fail "jrn_02: mode none request failed"
  e2e_ui_forward "$NS" "$RELEASE" "$UI_PORT" E2E_UI_PF_PID || fail "jrn_02: UI port-forward failed"

  # Wait until the controller reports mode none for every pod, then assert the report is absent.
  # pods == 2: with no pull yet the status is already {mode: none, pods: 0}, which proves nothing.
  wait_for 60 bash -c 'kubectl -n jrn-app get mimicworkload front -o json | jq -e ".status.mode.mode == \"none\" and .status.mode.pods == 2" >/dev/null' \
    || fail "jrn_02: front did not report mode none for its 2 pods"
  local code
  code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$UI_PORT/v1/workloads/jrn-app/front")
  [[ $code == 404 ]] || fail "jrn_02: expected 404 in mode none, got $code"

  local disc_t0=$SECONDS
  kubectl -n jrn-app patch mimicworkload front --type merge \
    -p '{"spec":{"mode":"discovery","discovery":{"redact":["x-tenant-key"]}}}' >/dev/null
  wait_for 90 bash -c '[[ $(kubectl -n jrn-app get mimicworkload front -o jsonpath="{.status.mode.mode}") == discovery ]]' \
    || fail "jrn_02: front did not converge to mode discovery"

  # Drive traffic until sidecars pull discovery and push reports (status.discovery >= 3 endpoints).
  local end=$((SECONDS + 90)) ok=0
  while (( SECONDS < end )); do
    client_get /front/users/10 "$CANARY" >/dev/null || true
    client_put /front/users/10 "$CANARY" >/dev/null || true
    client_get /front/provider/ok "$CANARY" >/dev/null || true
    if kubectl -n jrn-app get mimicworkload front -o json \
      | jq -e '(.status.discovery.totalEndpoints // 0) >= 3 and (.status.discovery.pods // 0) >= 1' >/dev/null 2>&1; then
      ok=1
      break
    fi
    sleep 3
  done
  (( ok )) || fail "jrn_02: status.discovery did not populate >= 3 endpoints within 90 s"
  TIME_TO_DISCOVER_S=$((SECONDS - disc_t0))
  JRN_02_S=$((SECONDS - t0))
}

# --- JRN-03: Inspect endpoints & export OpenAPI 3.1, zero secret canaries -------------------------
jrn_03() {
  local t0=$SECONDS
  log "jrn_03: inspect /endpoints and /openapi and assert zero secret canaries"
  curl -fs "http://127.0.0.1:$UI_PORT/v1/workloads/jrn-app/front/endpoints" > "$WORK/jrn-endpoints.json" \
    || fail "jrn_03: /endpoints failed"
  jq -e '
    ([.endpoints[] | select(.direction == "outbound") | .authority] | any(startswith("users.jrn-upstream.svc:8080")))
    and ([.endpoints[] | select(.direction == "outbound") | .authority] | any(startswith("provider.jrn-upstream.svc")))
    and ([.endpoints[] | select(.direction == "inbound")] | length >= 1)
  ' "$WORK/jrn-endpoints.json" >/dev/null || fail "jrn_03: missing expected inbound or outbound templates in /endpoints"

  curl -fs "http://127.0.0.1:$UI_PORT/v1/workloads/jrn-app/front/openapi" > "$WORK/jrn-openapi-index.json" \
    || fail "jrn_03: /openapi failed"
  jq -e '(.documents | length) >= 1' "$WORK/jrn-openapi-index.json" >/dev/null \
    || fail "jrn_03: /openapi returned no documents"
  local doc_id
  : > "$WORK/jrn-openapi-docs.json"
  for doc_id in $(jq -r '.documents[].id' "$WORK/jrn-openapi-index.json"); do
    curl -fs "http://127.0.0.1:$UI_PORT/v1/workloads/jrn-app/front/openapi/$doc_id" > "$WORK/jrn-openapi-$doc_id.json" \
      || fail "jrn_03: /openapi/$doc_id failed"
    jq -e '.openapi == "3.1.1" and (.paths | length >= 1)' "$WORK/jrn-openapi-$doc_id.json" >/dev/null \
      || fail "jrn_03: invalid OpenAPI 3.1.1 document for $doc_id"
    cat "$WORK/jrn-openapi-$doc_id.json" >> "$WORK/jrn-openapi-docs.json"
  done

  local row
  while IFS= read -r row; do
    jq -e --argjson r "$row" '.paths[$r.template][$r.method | ascii_downcase] != null' \
      "$WORK/jrn-openapi-$(jq -r '.document' <<< "$row").json" >/dev/null \
      || fail "jrn_03: OpenAPI paths do not match endpoint template $(jq -r '.template' <<< "$row")"
  done < <(jq -c '.endpoints[]' "$WORK/jrn-endpoints.json")

  if grep -qF -- "$CANARY" "$WORK/jrn-endpoints.json" "$WORK/jrn-openapi-index.json" "$WORK/jrn-openapi-docs.json"; then
    fail "jrn_03: secret canary leaked in read API output"
  fi
  local p
  for p in $(kubectl -n "$NS" get pods -l app.kubernetes.io/name=mimic-controller -o jsonpath='{.items[*].metadata.name}'); do
    if kubectl -n "$NS" logs "$p" --all-containers --tail=-1 | grep -qF -- "$CANARY"; then
      fail "jrn_03: secret canary leaked in controller logs"
    fi
  done
  for p in $(live_pods jrn-app app=front); do
    if kubectl -n jrn-app logs "$p" -c mimic-sidecar --tail=-1 | grep -qF -- "$CANARY"; then
      fail "jrn_03: secret canary leaked in sidecar logs"
    fi
  done
  JRN_03_S=$((SECONDS - t0))
}

# --- JRN-04: Switch to mock (tcp: refuse), assert 200/599/refused and zero upstream delta ---------
jrn_04() {
  local t0=$SECONDS
  log "jrn_04: switch front to mock (tcp: refuse), assert zero live upstream calls"
  local u0 p0 t_echo0
  u0=$(upstream_count jrn-upstream app=users app)
  p0=$(upstream_count jrn-upstream app=provider provider)
  t_echo0=$(upstream_count jrn-upstream app=tcp-echo tcp-echo)

  local mock_t0=$SECONDS
  kubectl -n jrn-app patch mimicworkload front --type merge \
    -p '{"spec":{"mode":"mock","mock":{"match":"strict","tcp":"refuse"}}}' >/dev/null

  local end=$((SECONDS + 180)) ok=0
  while (( SECONDS < end )); do
    if kubectl -n jrn-app get mimicworkload front -o json | jq -e '
      .status.mode.mode == "mock"
      and .status.mode.pods == 2
      and (.status.mode.otherPods // 0) == 0
      and ([.status.conditions[]? | select(.type == "ModeApplied" and .status == "True")] | length == 1)
    ' >/dev/null 2>&1; then
      ok=1
      break
    fi
    sleep 3
  done
  (( ok )) || fail "jrn_04: front did not converge to mock with ModeApplied=True"
  TIME_TO_MOCK_S=$((SECONDS - mock_t0))

  [[ $(client_get /front/users/10 | jq -r '.status') == 200 ]] || fail "jrn_04: mocked GET users failed"
  [[ $(client_get /front/provider/ok | jq -r '.status') == 200 ]] || fail "jrn_04: mocked GET provider failed"

  local fpod miss_code
  fpod=$(live_pods jrn-app app=front | head -n 1)
  miss_code=$(kubectl -n jrn-app exec "$fpod" -c app -- python3 -c '
import urllib.error, urllib.request
try:
    with urllib.request.urlopen("http://users.jrn-upstream.svc:8080/never-recorded", timeout=10) as r:
        print(r.status, "")
except urllib.error.HTTPError as e:
    print(e.code, e.headers.get("x-mimic-miss", ""))
')
  [[ $miss_code == "599 1" ]] || fail "jrn_04: expected 599 with x-mimic-miss: 1 on unrecorded endpoint, got $miss_code"

  local tcp_refused
  tcp_refused=$(kubectl -n jrn-app exec "$fpod" -c app -- python3 -c '
import socket
try:
    s = socket.create_connection(("tcp-echo.jrn-upstream.svc", 9000), timeout=5)
except ConnectionRefusedError:
    print("connect-refused")
    raise SystemExit(0)
s.settimeout(5)
s.sendall(b"ping\n")
try:
    data = s.recv(64)
    print("echoed" if data else "closed")
except Exception:
    print("closed")
finally:
    s.close()
')
  [[ $tcp_refused != connect-refused ]] || fail "jrn_04: tcp-echo connection was refused at connect; the mock must accept and close it"
  [[ $tcp_refused == closed ]] || fail "jrn_04: opaque TCP to tcp-echo was not refused ($tcp_refused)"

  [[ $(upstream_count jrn-upstream app=users app) == "$u0" ]] || fail "jrn_04: users received live requests in mock"
  [[ $(upstream_count jrn-upstream app=provider provider) == "$p0" ]] || fail "jrn_04: provider received live requests in mock"
  [[ $(upstream_count jrn-upstream app=tcp-echo tcp-echo) == "$t_echo0" ]] || fail "jrn_04: tcp-echo received connection in refuse"
  JRN_04_S=$((SECONDS - t0))
}

# --- DEV-01, DEV-02: pin and export a production asset, import it into dev, mock dev from it (spec §12.45, #709) --
# ui_call <method> <path> <out_file> [body_file]: prints the HTTP code only; the body goes to <out_file>.
ui_call() {
  local method=$1 path=$2 out=$3 body=${4:-}
  local -a args=(-s --max-time 30 --max-filesize 4259840 -o "$out" -w '%{http_code}' -X "$method")
  case $method in
    POST) printf '{}' > "$WORK/empty-body.json"; args+=(-H 'Content-Type: application/json' --data-binary "@$WORK/empty-body.json") ;;
    PUT) args+=(-H 'Content-Type: application/json' --data-binary "@$body") ;;
  esac
  curl "${args[@]}" "http://127.0.0.1:$UI_PORT$path" || true
}

dev_01() {
  local t0=$SECONDS
  log "dev_01: promote a pinned production asset to a dev namespace, refuse import into production"
  local ctl_sel=app.kubernetes.io/name=mimic-controller

  e2e_helm_install "$RELEASE" "$NS" "$IMAGE" "$INIT_IMAGE" --set assets.import.enabled=true --set environment=jrn
  kill "$E2E_UI_PF_PID" >/dev/null 2>&1 || true
  wait "$E2E_UI_PF_PID" >/dev/null 2>&1 || true
  E2E_UI_PF_PID=""
  wait_for 120 bash -c '
    [[ $(kubectl -n "$1" get pods -l "$2" -o json | jq ".items | length") == $(kubectl -n "$1" get deploy "$3" -o jsonpath="{.spec.replicas}") ]]
  ' _ "$NS" "$ctl_sel" "$RELEASE-controller" || fail "dev_01: controller pods did not settle after the upgrade"
  kubectl -n "$NS" rollout status deploy/"$RELEASE"-controller --timeout=3m >/dev/null
  e2e_ui_forward "$NS" "$RELEASE" "$UI_PORT" E2E_UI_PF_PID || fail "dev_01: UI port-forward failed after the upgrade"

  kubectl -n "$NS" get deploy "$RELEASE-controller" -o json | jq -e '
    [.spec.template.spec.containers[0].env[] | {(.name): .value}] | add
    | .MIMIC_ASSET_IMPORT == "true" and .MIMIC_ENVIRONMENT == "jrn"
  ' >/dev/null || fail "dev_01: controller env lacks MIMIC_ASSET_IMPORT=true or MIMIC_ENVIRONMENT=jrn"

  local sa="system:serviceaccount:$NS:$RELEASE-controller" what
  for what in "get namespaces" "list namespaces" "watch namespaces" "get namespaces/jrn-dev" "get namespaces/jrn-app"; do
    # shellcheck disable=SC2086 # $what is the verb and the resource, two words
    [[ $(kubectl auth can-i --as="$sa" $what 2>/dev/null || true) == no ]] || fail "dev_02: the controller can '$what'"
  done

  DEV_NS_CREATED=1 # before the apply: an apply that fails after it creates the namespace still gets cleaned
  kubectl create namespace jrn-dev --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl label --overwrite namespace jrn-dev \
    mimic.platform.io/inject=selected pod-security.kubernetes.io/enforce=privileged >/dev/null
  wait_webhook_ready jrn-dev || fail "dev_01: the injection webhook is not ready for jrn-dev"
  kubectl -n jrn-dev create configmap apps-code --from-file=service.py=scripts/e2e/apps/service.py \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl apply -f - >/dev/null <<YAML
apiVersion: mimic.platform.io/v1alpha1
kind: MimicWorkload
metadata: {name: front, namespace: jrn-dev}
spec:
  deployment: front
  mode: discovery
  discovery: {redact: [x-tenant-key]}
  mock: {assetImport: true}
YAML
  wait_for 30 kubectl -n jrn-dev get mimicworkload front >/dev/null || fail "dev_01: MimicWorkload jrn-dev/front not visible"
  sleep 2
  kubectl apply -f - >/dev/null <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: front, namespace: jrn-dev}
spec:
  replicas: 1
  selector: {matchLabels: {app: front}}
  template:
    metadata: {labels: {app: front}}
    spec:
      containers:
        - name: app
          image: $PY_DERIVED
          command: ["python3", "/apps/service.py"]
          env:
            - {name: APP_NAME, value: front}
            - {name: UPSTREAM, value: "http://users.jrn-upstream.svc:8080"}
            - {name: PROVIDER, value: "https://provider.jrn-upstream.svc"}
          ports: [{containerPort: 8080}]
          volumeMounts: [{name: code, mountPath: /apps, readOnly: true}]
      volumes: [{name: code, configMap: {name: apps-code}}]
---
apiVersion: v1
kind: Service
metadata: {name: front, namespace: jrn-dev}
spec:
  selector: {app: front}
  ports: [{port: 8080, targetPort: 8080}]
YAML
  kubectl -n jrn-dev rollout status deploy/front --timeout=3m >/dev/null || fail "dev_01: jrn-dev/front did not roll out"
  local p
  for p in $(live_pods jrn-dev app=front); do
    kubectl -n jrn-dev get pod "$p" -o json | jq -e '
      (.metadata.annotations["mimic.platform.io/injected"] != null)
      and ([.spec.initContainers[].name] | index("mimic-init") != null and index("mimic-sidecar") != null)
    ' >/dev/null || fail "dev_01: pod $p of jrn-dev missing mimic injection"
  done

  # The local view of each dev pod before the import: its etag and mode must not change when the import runs.
  local -A etag0=() mode0=()
  local view
  for p in $(live_pods jrn-dev app=front); do
    wait_for 90 bash -c '
      source scripts/e2e/lib.sh
      sidecar_scrape jrn-dev "$1" /egress | jq -e ".etag != null" >/dev/null
    ' _ "$p" || fail "dev_01: pod $p of jrn-dev has no egress etag in 90 s"
    view=$(sidecar_scrape jrn-dev "$p" /egress)
    etag0[$p]=$(jq -r '.etag' <<< "$view")
    mode0[$p]=$(jq -r '.mode' <<< "$view")
  done

  # Pin. The controller answers 503 not_synced until its cache has synced after the restart.
  local code sha end=$((SECONDS + 60))
  while :; do
    code=$(ui_call POST /v1/workloads/jrn-app/front/assets "$WORK/dev-pin.json")
    [[ $code == 503 ]] && (( SECONDS < end )) || break
    sleep 2
  done
  [[ $code == 201 ]] || fail "dev_01: pin answered $code, expected 201"
  sha=$(jq -r '.asset // empty' "$WORK/dev-pin.json")
  [[ $sha =~ ^[0-9a-f]{64}$ ]] || fail "dev_01: pin did not return a sha256 digest"

  code=$(umask 077; ui_call GET "/v1/workloads/jrn-app/front/assets/$sha" "$WORK/dev-asset.json")
  [[ $code == 200 ]] || fail "dev_01: export answered $code, expected 200"
  [[ $(stat -c %a "$WORK/dev-asset.json") == 600 ]] || fail "dev_01: exported file is not mode 600"
  jq -e --arg sha "$sha" '
    .asset == $sha and .format == "mimic-asset/1"
    and (.source | .deployment == "front" and .environment == "jrn" and .namespace == "jrn-app" and (.pinned_at != null))
    and ([.set.authorities | keys[] | select(startswith("users.jrn-upstream.svc:8080"))] | length >= 1)
    and ([.set.authorities | keys[] | select(startswith("provider.jrn-upstream.svc"))] | length >= 1)
  ' "$WORK/dev-asset.json" >/dev/null || fail "dev_01: exported asset has the wrong format, source or authorities"

  code=$(ui_call PUT "/v1/workloads/jrn-dev/front/assets/$sha" "$WORK/dev-import-1.json" "$WORK/dev-asset.json")
  [[ $code == 201 ]] || fail "dev_01: first import into jrn-dev answered $code, expected 201"
  jq -e --arg sha "$sha" '.asset == $sha' "$WORK/dev-import-1.json" >/dev/null || fail "dev_01: first import answer names another asset"
  code=$(ui_call PUT "/v1/workloads/jrn-dev/front/assets/$sha" "$WORK/dev-import-2.json" "$WORK/dev-asset.json")
  [[ $code == 200 ]] || fail "dev_01: second import into jrn-dev answered $code, expected 200"
  [[ $(jq -r '.pinned_at' "$WORK/dev-import-1.json") == "$(jq -r '.pinned_at' "$WORK/dev-import-2.json")" ]] \
    || fail "dev_01: second import changed pinned_at"

  code=$(ui_call PUT "/v1/workloads/jrn-app/front/assets/$sha" "$WORK/dev-refused.json" "$WORK/dev-asset.json")
  [[ $code == 403 ]] || fail "dev_02: import into production answered $code, expected 403"
  [[ $(jq -r '.error' "$WORK/dev-refused.json") == workload ]] || fail "dev_02: import into production was not refused with error workload"

  # The import changes no egress view: after a pull that starts after the import, the etag and the mode of
  # each dev pod are the same. The reference `pulled` is read after the import, so an earlier pull cannot pass.
  local pulled1
  for p in $(live_pods jrn-dev app=front); do
    pulled1=$(sidecar_scrape jrn-dev "$p" /egress | jq -r '.pulled')
    wait_for 90 bash -c '
      source scripts/e2e/lib.sh
      [[ $(sidecar_scrape jrn-dev "$1" /egress | jq -r ".pulled") != "$2" ]]
    ' _ "$p" "$pulled1" || fail "dev_01: pod $p of jrn-dev did not pull again in 90 s"
    view=$(sidecar_scrape jrn-dev "$p" /egress)
    [[ $(jq -r '.etag' <<< "$view") == "${etag0[$p]}" && $(jq -r '.mode' <<< "$view") == "${mode0[$p]}" ]] \
      || fail "dev_01: the import changed the egress view of pod $p"
  done

  kubectl -n jrn-dev patch mimicworkload front --type merge \
    -p "{\"spec\":{\"mode\":\"mock\",\"mock\":{\"match\":\"strict\",\"asset\":\"$sha\"}}}" >/dev/null
  kubectl -n jrn-app patch mimicworkload front --type merge \
    -p "{\"spec\":{\"mock\":{\"asset\":\"$sha\"}}}" >/dev/null
  local ns want
  for ns in jrn-app:2 jrn-dev:1; do
    want=${ns#*:}
    wait_for 180 bash -c '
      kubectl -n "$1" get mimicworkload front -o json | jq -e --arg sha "$3" --argjson n "$2" "
        .metadata.generation as \$g
        | .status.mode.mode == \"mock\" and .status.mode.pods == \$n and (.status.mode.otherPods // 0) == 0
        and ([.status.conditions[]? | select(.type == \"ModeApplied\" and .status == \"True\" and .observedGeneration == \$g)] | length == 1)
        and .status.mode.sets == [\"2-\" + \$sha] and .status.mock.assetAvailable == true
      " >/dev/null
    ' _ "${ns%:*}" "$want" "$sha" || fail "dev_01: ${ns%:*}/front did not converge to mock on the asset"
  done

  local u0 p0
  u0=$(upstream_count jrn-upstream app=users app)
  p0=$(upstream_count jrn-upstream app=provider provider)
  [[ $(client_get /front/users/10 "" jrn-dev | jq -r '.status') == 200 ]] || fail "dev_01: mocked GET users in jrn-dev failed"
  [[ $(client_get /front/provider/ok "" jrn-dev | jq -r '.status') == 200 ]] || fail "dev_01: mocked GET provider in jrn-dev failed"
  local fpod miss_code
  fpod=$(live_pods jrn-dev app=front | head -n 1)
  miss_code=$(kubectl -n jrn-dev exec "$fpod" -c app -- python3 -c '
import urllib.error, urllib.request
try:
    with urllib.request.urlopen("http://users.jrn-upstream.svc:8080/never-recorded", timeout=10) as r:
        print(r.status, "")
except urllib.error.HTTPError as e:
    print(e.code, e.headers.get("x-mimic-miss", ""))
')
  [[ $miss_code == "599 1" ]] || fail "dev_01: expected 599 with x-mimic-miss: 1 in jrn-dev, got $miss_code"
  [[ $(upstream_count jrn-upstream app=users app) == "$u0" ]] || fail "dev_01: users received live requests from the dev mock"
  [[ $(upstream_count jrn-upstream app=provider provider) == "$p0" ]] || fail "dev_01: provider received live requests from the dev mock"

  for ns in jrn-app jrn-dev; do
    for p in $(live_pods "$ns" app=front); do
      wait_for 30 bash -c '
        source scripts/e2e/lib.sh
        sidecar_scrape "$1" "$2" > "$4"
        [[ $(series "$4" "mimic_mock_set_info{etag=\"2-$3\"}") == 1 ]]
      ' _ "$ns" "$p" "$sha" "$WORK/dev-scrape.prom" || fail "dev_01: pod $p of $ns lacks mimic_mock_set_info for the asset"
    done
  done

  local n=0 c
  for p in $(kubectl -n "$NS" get pods -l "$ctl_sel" -o jsonpath='{.items[*].metadata.name}'); do
    kubectl -n "$NS" logs "$p" --all-containers --tail=-1 > "$WORK/dev-ctl.log"
    c=$(jq -R -s '[split("\n")[] | fromjson? | select(.level == "WARN" and .message == "mock asset import refused"
      and .namespace == "jrn-app" and .deployment == "front" and .reason == "workload")] | length' "$WORK/dev-ctl.log")
    n=$((n + c))
    ! grep -qF -- "$CANARY" "$WORK/dev-ctl.log" || fail "dev_02: secret canary leaked in the logs of controller pod $p"
  done
  [[ $n == 1 ]] || fail "dev_02: expected one WARN 'mock asset import refused' for jrn-app/front, got $n"
  local f
  for f in dev-asset dev-pin dev-import-1 dev-import-2 dev-refused; do
    ! grep -qF -- "$CANARY" "$WORK/$f.json" || fail "dev_02: secret canary leaked in $f.json"
  done

  kubectl delete namespace jrn-dev --wait=false >/dev/null
  DEV_01_S=$((SECONDS - t0))
}

# --- JRN-05: Load test in mock, clean removal, live 200, JSON timings -----------------------------
jrn_05() {
  local t0=$SECONDS
  log "jrn_05: enable loadTest, run MimicLoadTest, uninstall mimic, verify clean live front"
  local digest u0 p0 load_t0
  digest=$(e2e_image_digest "$IMAGE")
  [[ -n $digest ]] || fail "jrn_05: could not resolve digest for $IMAGE"
  docker exec "$CLUSTER-control-plane" ctr -n k8s.io images tag --force "$IMAGE" "${IMAGE%:*}@$digest" >/dev/null

  e2e_helm_install "$RELEASE" "$NS" "$IMAGE" "$INIT_IMAGE" \
    --set loadTest.enabled=true --set image.digest="$digest" \
    --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false
  kubectl -n "$NS" rollout status deploy/"$RELEASE"-controller --timeout=3m >/dev/null
  wait_webhook_ready jrn-app || fail "jrn_05: the injection webhook is not ready for jrn-app after the loadTest upgrade"
  sleep 2
  kubectl -n jrn-app rollout restart deploy/front >/dev/null
  kubectl -n jrn-app rollout status deploy/front --timeout=3m >/dev/null || fail "jrn_05: front did not roll out after enabling loadTest"
  wait_for 120 bash -c '
    envs=$(kubectl -n jrn-app get pods -l app=front -o json | jq -r "[.items[] | [.spec.initContainers[]? | select(.name == \"mimic-sidecar\") | .env[]? | select(.name == \"MIMIC_LOAD_ENABLED\") | .value][0] // \"none\"] | join(\" \")")
    [[ -n $envs && $envs != *none* ]]
  ' || fail "jrn_05: front pods missing MIMIC_LOAD_ENABLED=1 after restart"
  wait_for 120 bash -c '
    kubectl -n jrn-app get mimicworkload front -o json | jq -e ".status.mode.mode == \"mock\" and .status.mode.pods == 2 and (.status.mode.otherPods // 0) == 0" >/dev/null
  ' || fail "jrn_05: front did not re-converge to mock after restart"

  u0=$(upstream_count jrn-upstream app=users app)
  p0=$(upstream_count jrn-upstream app=provider provider)
  load_t0=$SECONDS

  kubectl apply -f - >/dev/null <<'YAML'
apiVersion: mimic.platform.io/v1alpha1
kind: MimicLoadTest
metadata: {name: jrn-load, namespace: jrn-app}
spec:
  deployment: front
  duration: 10s
  concurrency: 2
  rate: 10
  rampUp: 2s
YAML

  local end=$((SECONDS + 180)) ok=0 phase
  while (( SECONDS < end )); do
    phase=$(kubectl -n jrn-app get mimicloadtest jrn-load -o jsonpath='{.status.phase}' 2>/dev/null || true)
    if [[ $phase == Succeeded ]]; then
      ok=1
      break
    fi
    if [[ $phase == Failed ]]; then
      local msg
      msg=$(kubectl -n jrn-app get mimicloadtest jrn-load -o jsonpath='{.status.reason}: {.status.message}' 2>/dev/null || true)
      fail "jrn_05: MimicLoadTest jrn-load Failed ($msg)"
    fi
    sleep 3
  done
  (( ok )) || fail "jrn_05: MimicLoadTest did not reach Succeeded"
  TIME_TO_LOAD_S=$((SECONDS - load_t0))

  kubectl -n jrn-app get mimicloadtest jrn-load -o json \
    | jq -e '(.status.results.total.requests // 0) > 0 and (.status.results.endpoints | length) > 0' >/dev/null \
    || fail "jrn_05: MimicLoadTest status.results is empty"
  [[ $(upstream_count jrn-upstream app=users app) == "$u0" ]] || fail "jrn_05: users received calls during MimicLoadTest"
  [[ $(upstream_count jrn-upstream app=provider provider) == "$p0" ]] || fail "jrn_05: provider received calls during MimicLoadTest"

  if [[ -n $E2E_UI_PF_PID ]]; then
    kill "$E2E_UI_PF_PID" >/dev/null 2>&1 || true
    wait "$E2E_UI_PF_PID" >/dev/null 2>&1 || true
    E2E_UI_PF_PID=""
  fi

  local rem_t0=$SECONDS
  e2e_on_cluster || fail "jrn_05: unexpected kubectl context before uninstall"
  helm uninstall "$RELEASE" -n "$NS" >/dev/null
  kubectl delete crd mimicworkloads.mimic.platform.io mimicconfigs.mimic.platform.io mimicloadtests.mimic.platform.io \
    --ignore-not-found >/dev/null
  kubectl delete namespace "$NS" --wait=true >/dev/null

  kubectl -n jrn-app rollout restart deploy/front >/dev/null
  kubectl -n jrn-app rollout status deploy/front --timeout=3m >/dev/null
  local p
  for p in $(live_pods jrn-app app=front); do
    kubectl -n jrn-app get pod "$p" -o json | jq -e '
      (.metadata.annotations["mimic.platform.io/injected"] == null)
      and ([.spec.initContainers[]?.name] | index("mimic-init") == null and index("mimic-sidecar") == null)
    ' >/dev/null || fail "jrn_05: restarted pod $p still has mimic containers or annotations"
  done

  wait_client_200 /front/users/10 || fail "jrn_05: live GET users failed after removal"
  wait_client_200 /front/provider/ok || fail "jrn_05: live GET provider failed after removal"
  TIME_TO_REMOVE_S=$((SECONDS - rem_t0))

  kubectl delete namespace jrn-app jrn-upstream jrn-client --ignore-not-found --wait=false >/dev/null
  JRN_05_S=$((SECONDS - t0))
}

jrn_01
jrn_02
jrn_03
jrn_04
dev_01
jrn_05

TOTAL_S=$((SECONDS - TOTAL_T0))
TIMING_JSON=$(jq -n -S \
  --arg k8s "$K8S_VER" \
  --argjson j1 "$JRN_01_S" \
  --argjson j2 "$JRN_02_S" \
  --argjson j3 "$JRN_03_S" \
  --argjson j4 "$JRN_04_S" \
  --argjson j5 "$JRN_05_S" \
  --argjson d1 "$DEV_01_S" \
  --argjson t_disc "$TIME_TO_DISCOVER_S" \
  --argjson t_mock "$TIME_TO_MOCK_S" \
  --argjson t_load "$TIME_TO_LOAD_S" \
  --argjson t_rem "$TIME_TO_REMOVE_S" \
  --argjson total "$TOTAL_S" \
  '{
    kubernetes: $k8s,
    schema_version: 1,
    steps: {
      dev_01_promote_s: $d1,
      jrn_01_install_inject_s: $j1,
      jrn_02_discover_s: $j2,
      jrn_03_inspect_export_s: $j3,
      jrn_04_mock_zero_live_s: $j4,
      jrn_05_load_remove_s: $j5
    },
    time_to_discover_s: $t_disc,
    time_to_mock_s: $t_mock,
    time_to_load_s: $t_load,
    time_to_remove_s: $t_rem,
    total_s: $total
  }')

printf '%s\n' "$TIMING_JSON"
if [[ -n $JOURNEY_TIMINGS_OUT ]]; then
  printf '%s\n' "$TIMING_JSON" > "$JOURNEY_TIMINGS_OUT"
fi
