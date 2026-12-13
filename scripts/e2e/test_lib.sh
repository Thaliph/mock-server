#!/usr/bin/env bash
# Offline unit tests for scripts/e2e/lib.sh kubeconfig isolation (#634).
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

FAKE_HOME="$TMP/home"
BIN_DIR="$TMP/bin"
mkdir -p "$FAKE_HOME/.kube" "$BIN_DIR"

cat > "$FAKE_HOME/.kube/config" <<'YAML'
apiVersion: v1
kind: Config
current-context: other-cluster
contexts:
  - name: other-cluster
    context: {cluster: other-cluster, user: other-user}
YAML

cat > "$BIN_DIR/kind" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  get)
    case "${2:-}" in
      clusters)
        if [[ ${STUB_NO_CLUSTERS:-0} != 1 ]]; then
          echo "${CLUSTER:-mimic-e2e2}"
        fi
        ;;
      kubeconfig)
        name=""
        if [[ ${3:-} == --name ]]; then
          name=${4:-}
        fi
        cat <<YAML
apiVersion: v1
kind: Config
current-context: kind-$name
contexts:
  - name: kind-$name
    context: {cluster: kind-$name, user: kind-$name}
YAML
        ;;
    esac
    ;;
  create)
    [[ -n ${KUBECONFIG:-} ]] || { echo "FAIL kind create called without KUBECONFIG" >&2; exit 1; }
    [[ $KUBECONFIG != "$HOME/.kube/config" ]] || { echo "FAIL kind create called with shared ~/.kube/config" >&2; exit 1; }
    [[ $(stat -c %a "$KUBECONFIG") == 600 ]] || { echo "FAIL kind create KUBECONFIG mode is not 600" >&2; exit 1; }
    touch "$TMP/kind_create_called"
    exit 0
    ;;
esac
SH

cat > "$BIN_DIR/kubectl" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} == config && ${2:-} == use-context ]]; then
  echo "kubectl config use-context must not be called" >&2
  exit 99
fi
if [[ ${1:-} == config && ${2:-} == current-context ]]; then
  cfg=${KUBECONFIG:-$HOME/.kube/config}
  sed -n 's/^current-context:[[:space:]]*//p' "$cfg" | head -n 1
  exit 0
fi
exit 0
SH

chmod +x "$BIN_DIR/kind" "$BIN_DIR/kubectl"

export HOME="$FAKE_HOME"
export PATH="$BIN_DIR:$PATH"
unset KUBECONFIG || true
CLUSTER=mimic-e2e2
log() { :; }

# shellcheck source=scripts/e2e/lib.sh
source "$ROOT/scripts/e2e/lib.sh"

# 1. e2e_cluster_up creates an isolated 0600 kubeconfig without calling kubectl config use-context.
e2e_cluster_up

[[ -n ${KUBECONFIG:-} ]] || { echo "FAIL KUBECONFIG is empty" >&2; exit 1; }
[[ -n ${E2E_KUBECONFIG:-} ]] || { echo "FAIL E2E_KUBECONFIG is empty" >&2; exit 1; }
[[ $KUBECONFIG == "$E2E_KUBECONFIG" ]] || { echo "FAIL KUBECONFIG != E2E_KUBECONFIG" >&2; exit 1; }
[[ $KUBECONFIG != "$FAKE_HOME/.kube/config" ]] || { echo "FAIL KUBECONFIG points to shared ~/.kube/config" >&2; exit 1; }

mode=$(stat -c %a "$E2E_KUBECONFIG")
[[ $mode == 600 ]] || { echo "FAIL kubeconfig mode is $mode, expected 600" >&2; exit 1; }

grep -qx "current-context: kind-mimic-e2e2" "$E2E_KUBECONFIG" || { echo "FAIL missing kind-mimic-e2e2 context" >&2; exit 1; }
if grep -q "other-cluster" "$E2E_KUBECONFIG"; then
  echo "FAIL shared context leaked into E2E_KUBECONFIG" >&2
  exit 1
fi
e2e_on_cluster || { echo "FAIL e2e_on_cluster returned non-zero" >&2; exit 1; }

# 2. Mutating ~/.kube/config afterwards has zero effect on KUBECONFIG or current-context.
sed -i 's/other-cluster/prod-cluster/g' "$FAKE_HOME/.kube/config"
[[ $(kubectl config current-context) == "kind-mimic-e2e2" ]] || { echo "FAIL current-context changed after ~/.kube/config mutation" >&2; exit 1; }
e2e_on_cluster || { echo "FAIL e2e_on_cluster failed after ~/.kube/config mutation" >&2; exit 1; }

# 3. e2e_kubeconfig_cleanup removes the temporary kubeconfig file.
saved_cfg=$E2E_KUBECONFIG
e2e_kubeconfig_cleanup
[[ ! -e $saved_cfg ]] || { echo "FAIL e2e_kubeconfig_cleanup did not remove $saved_cfg" >&2; exit 1; }

# 4. When the cluster does not exist yet, kind create runs with KUBECONFIG already set to a 0600 private file.
unset E2E_KUBECONFIG KUBECONFIG
STUB_NO_CLUSTERS=1 TMP="$TMP" e2e_cluster_up
[[ -f $TMP/kind_create_called ]] || { echo "FAIL kind create was not called" >&2; exit 1; }
grep -qx "current-context: prod-cluster" "$FAKE_HOME/.kube/config" || { echo "FAIL kind create mutated ~/.kube/config" >&2; exit 1; }
e2e_kubeconfig_cleanup

# 5. Shared helpers from #616 are exported and e2e_ca_init + e2e_issue_cert produce valid X.509 certs.
for fn in e2e_image_digest e2e_helm_install e2e_ui_forward e2e_ca_init e2e_issue_cert e2e_derive_python; do
  declare -F "$fn" >/dev/null || { echo "FAIL missing helper $fn" >&2; exit 1; }
done
mkdir -p "$TMP/certs"
e2e_ca_init "$TMP/certs" e2e-ca
e2e_issue_cert "$TMP/certs" provider e2e-ca provider.jrn-upstream.svc
openssl verify -CAfile "$TMP/certs/e2e-ca.crt" "$TMP/certs/provider.crt" >/dev/null \
  || { echo "FAIL e2e_issue_cert did not verify against e2e_ca_init CA" >&2; exit 1; }
ca_text=$(openssl x509 -in "$TMP/certs/e2e-ca.crt" -noout -text)
grep -q "CA:TRUE" <<<"$ca_text" || { echo "FAIL e2e-ca.crt missing CA:TRUE" >&2; exit 1; }
grep -q "Certificate Sign" <<<"$ca_text" || { echo "FAIL e2e-ca.crt missing Certificate Sign" >&2; exit 1; }

# 6. e2e-journey.sh refuses an existing cluster (it deletes its cluster on exit): exit 2, no kind delete or create.
cat > "$BIN_DIR/kind-log-stub" <<'SH'
#!/usr/bin/env bash
echo "$*" >> "$KIND_LOG"
[[ ${1:-} == get && ${2:-} == clusters ]] && echo "$CLUSTER"
exit 0
SH
mkdir -p "$TMP/jbin"
cp "$BIN_DIR/kind-log-stub" "$TMP/jbin/kind"
chmod +x "$TMP/jbin/kind"
rc=0
KIND_LOG="$TMP/kind.log" CLUSTER=jrn-exists PATH="$TMP/jbin:$PATH" bash "$ROOT/scripts/e2e-journey.sh" 2>"$TMP/jrn.err" || rc=$?
[[ $rc == 2 ]] || { echo "FAIL e2e-journey.sh exited $rc on an existing cluster, expected 2" >&2; exit 1; }
grep -q "jrn-exists" "$TMP/jrn.err" || { echo "FAIL refusal message does not name the cluster" >&2; exit 1; }
! grep -qE '^(delete|create)' "$TMP/kind.log" || { echo "FAIL e2e-journey.sh ran kind delete or create on an existing cluster" >&2; exit 1; }

# 5. wait_webhook_ready passes when the dry-run pod gets an annotation on the second try, and names the gate that fails.
cat > "$BIN_DIR/kubectl" <<'SH'
#!/usr/bin/env bash
case "$*" in
  *mutatingwebhookconfiguration*) [[ ${STUB_CA:-1} == 1 ]] && printf 'Y2E=' ; exit 0 ;;
  *--dry-run=server*)
    n=$(cat "$STUB_N" 2>/dev/null || echo 0); echo $((n + 1)) > "$STUB_N"
    if [[ ${STUB_ANNOTATE:-1} == 1 && $n -ge 1 ]]; then echo '{"metadata":{"annotations":{"mimic.platform.io/skipped":"unsupported-owner"}}}'; else echo '{"metadata":{}}'; fi ;;
esac
exit 0
SH
sleep() { :; }
RELEASE=mimic STUB_N="$TMP/n" wait_webhook_ready ns || { echo "FAIL wait_webhook_ready did not pass on the second try" >&2; exit 1; }
[[ $(cat "$TMP/n") == 2 ]] || { echo "FAIL wait_webhook_ready did not retry the dry-run once" >&2; exit 1; }
rc=0; RELEASE=mimic STUB_ANNOTATE=0 STUB_N="$TMP/n" WEBHOOK_WAIT=0 wait_webhook_ready ns 2>"$TMP/w.err" || rc=$?
[[ $rc == 1 ]] && grep -q "did not answer a dry-run pod in ns" "$TMP/w.err" || { echo "FAIL wait_webhook_ready: no answer gives rc=$rc" >&2; exit 1; }
rc=0; RELEASE=mimic STUB_CA=0 WEBHOOK_WAIT=0 wait_webhook_ready ns 2>"$TMP/w.err" || rc=$?
[[ $rc == 1 ]] && grep -q "caBundle" "$TMP/w.err" || { echo "FAIL wait_webhook_ready: empty caBundle gives rc=$rc" >&2; exit 1; }
unset -f sleep

echo "test_lib: all kubeconfig isolation and shared helper checks passed"
