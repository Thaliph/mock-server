# MTL-36 (spec §7.13 "Marks", §12.55): the checks of the policy <release>-mesh-marks that need only an API server, sourced by
# scripts/e2e.sh from the repository root. The caller defines fail(), wait_for() and RELEASE. The kubectl calls do not depend on a kubelet,
# so the same functions run against a bare kube-apiserver.
# shellcheck shell=bash

# The rows of MTL-56 for the name of the application: the unit test of mimic-core reads the same file.
MTL_36_ROWS=crates/mimic-core/tests/fixtures/mesh-application.json
MTL_36_KEY=mimic.platform.io

# mtl_36_pods: JSON lines {name, admit, application, pod}, one for each new pod to try. admit: what the policy answers.
# application: the mark that the webhook must give (null: none). reads: after the webhook, the sidecar reads mesh connections.
mtl_36_pods() {
  jq -c --arg key "$MTL_36_KEY" '
    def pod($name; $labels; $annotations; $owners; $sidecar):
      {apiVersion: "v1", kind: "Pod",
       metadata: ({name: $name}
         + (if $labels == {} then {} else {labels: $labels} end)
         + (if $annotations == {} then {} else {annotations: $annotations} end)
         + (if $owners == [] then {} else {ownerReferences: $owners} end)),
       spec: ({containers: [{name: "app", image: "app:1"}]}
         + (if $sidecar then {initContainers: [{name: "mimic-sidecar", image: "app:1", restartPolicy: "Always"}
             + (if ($sidecar | type) == "array" then {env: $sidecar} else {} end)]} else {} end))};
    # The variables of a sidecar that reads mesh connections. A sidecar with no list of variables is `true`.
    def on: {name: "MIMIC_MESH", value: "on"};
    def tls: {name: "MIMIC_MESH_TLS", value: "off"};
    ($key + "/mesh-application") as $mark | ($key + "/mesh-tls") as $receiver | ($key + "/gateway") as $gateway
    | (to_entries[] | .key as $i | .value as $row
       | def attempt($n; $admit; $annotations; $labels; $sidecar):
           {name: "r\($i)-\($n)", row: $row.name, admit: $admit, application: $row.application, invalid: ($row.invalid // false),
            reads: ($sidecar == false or ($n | IN("receiver", "receiver-no-value", "bad-receiver", "only-receiver"))),
            pod: pod("r\($i)-\($n)"; $row.labels + $labels; $annotations; $row.ownerReferences; $sidecar)};
         attempt("none"; true; {}; {}; true),
         attempt("template"; true; {}; {}; false),
         ($row.application | values
          | attempt("own"; true; {($mark): .}; {}; true),
            attempt("no-sidecar"; false; {($mark): .}; {}; false),
            attempt("receiver"; true; {($mark): .}; {($receiver): "1"}; [on, tls]),
            attempt("receiver-no-value"; true; {($mark): .}; {($receiver): "1"}; [{name: "MIMIC_MESH_TLS"}, on]),
            attempt("receiver-no-env"; false; {($mark): .}; {($receiver): "1"}; true),
            attempt("receiver-old"; false; {($mark): .}; {($receiver): "1"}; [on]),
            attempt("receiver-no-switch"; false; {($mark): .}; {($receiver): "1"}; [tls]),
            attempt("receiver-off"; false; {($mark): .}; {($receiver): "1"}; [on, tls, {name: "MIMIC_MESH", value: "off"}]),
            attempt("receiver-bare-switch"; false; {($mark): .}; {($receiver): "1"}; [{name: "MIMIC_MESH"}, tls]),
            attempt("bad-receiver"; false; {($mark): .}; {($receiver): "2"}; [on, tls]),
            attempt("receiver-no-sidecar"; false; {($mark): .}; {($receiver): "1"}; false)),
         attempt("only-receiver"; false; {}; {($receiver): "1"}; [on, tls]),
         ($row.others | to_entries[] | .value as $other | attempt("other-\(.key)"; false; {($mark): $other}; {}; true)),
         attempt("empty"; false; {($mark): ""}; {}; true)),
      ({name: "new-bare", row: "a pod with no metadata", admit: true, application: null, pod: pod("new-bare"; {}; {}; []; false)}),
      ({name: "new-gateway", row: "a gateway pod", admit: true, application: null,
        pod: pod("new-gateway"; {($gateway): "web", ($key + "/inject"): "disabled"}; {}; []; false)})
  ' "$MTL_36_ROWS"
}

# mtl_36_new_pods <namespace>: each new pod, as a server dry-run. The policy decides alone: no webhook answers for the namespace.
mtl_36_new_pods() {
  local tries got err want wrong
  tries=$(mtl_36_pods) || fail "mtl_36: cannot make the pods"
  err=$(mktemp)
  # kubectl continues after a refusal, and prints the pods that the API server admits.
  got=$(jq -c .pod <<<"$tries" | kubectl -n "$1" create --dry-run=server -o json -f - 2>"$err" | jq -r .metadata.name | sort) || true
  want=$(jq -r 'select(.admit) | .name' <<<"$tries" | sort)
  wrong=$(comm -3 <(printf '%s\n' "$want") <(printf '%s\n' "$got") | tr -d '\t')
  [[ -z $wrong ]] || fail "mtl_36: in $1 the policy gave the wrong answer for: $(jq -c --arg wrong "$wrong" \
    'select(.name | IN($wrong | split("\n")[])) | {name, row, admit}' <<<"$tries")
$(sort "$err" | uniq | grep -v "ValidatingAdmissionPolicy '$RELEASE-mesh-marks'" | head -3)"
  # Each refusal comes from the policy, not from another check.
  [[ $(grep -c "ValidatingAdmissionPolicy '$RELEASE-mesh-marks'" "$err") == "$(jq -c 'select(.admit | not)' <<<"$tries" | wc -l)" ]] \
    || fail "mtl_36: in $1 a pod was refused for another reason: $(grep -v "$RELEASE-mesh-marks" "$err" | head -3)"
  # An expression that fails also refuses the pod, but its message does not say why.
  ! grep -q 'resulted in error' "$err" || fail "mtl_36: in $1 an expression of the policy fails: $(grep -m1 'resulted in error' "$err")"
  rm -f "$err"
  echo "mtl_36: $1: $(wc -l <<<"$want") new pods admitted, $(jq -c 'select(.admit | not)' <<<"$tries" | wc -l) refused by the policy"
}

# mtl_36_webhook <namespace>: the same pods in a namespace `enabled` while the webhook answers. Each one is admitted. A pod with the
# sidecar and a valid application has the application mark, also the receiver mark if this sidecar reads mesh connections, and a pod
# without them has none.
mtl_36_webhook() {
  local tries out bad
  tries=$(mtl_36_pods) || fail "mtl_36: cannot make the pods"
  out=$(jq -c .pod <<<"$tries" | kubectl -n "$1" create --dry-run=server -o json -f -) || fail "mtl_36: in $1 a pod was refused with the webhook up"
  bad=$(jq -nc --arg key "$MTL_36_KEY" --slurpfile tries <(printf '%s\n' "$tries") --slurpfile pods <(printf '%s\n' "$out") '
    ($pods | map({key: .metadata.name, value: .}) | from_entries) as $after
    | $tries[] | . as $try | $after[.name] as $pod
    | ($pod.metadata.annotations // {}) as $annotations
    | any($pod.spec.initContainers[]?; .name == "mimic-sidecar") as $sidecar
    | {name, row, sidecar: $sidecar, want: (if $sidecar then .application else null end),
       got: $annotations[$key + "/mesh-application"], receiver: $pod.metadata.labels[$key + "/mesh-tls"],
       wantReceiver: (if $sidecar and .application != null and .reads then "1" else null end),
       # A pod with a sidecar and no mark tells why.
       reason: $annotations[$key + "/mesh-skipped"],
       wantReason: (if $try.invalid and $sidecar then "invalid-application" else null end)}
    | select(.want != .got or .receiver != .wantReceiver or .reason != .wantReason)') || fail "mtl_36: cannot read the pods of $1"
  [[ -z $bad ]] || fail "mtl_36: with the webhook up, these pods of $1 do not have the right marks: $bad"
  # At least one row of each kind: else the checks above prove nothing.
  jq -se --arg key "$MTL_36_KEY" 'map(.metadata.annotations // {}) | any(.[$key + "/mesh-skipped"] != null) and any(.[$key + "/mesh-application"] == "pay")
    and any(.[$key + "/mesh-application"] == "cart")' <<<"$out" >/dev/null || fail "mtl_36: in $1 the webhook injected no pod of the rows"
  echo "mtl_36: $1: the webhook gave each of the $(wc -l <<<"$tries") pods its marks"
}

# mtl_36_call <refused|admitted> <description> <kubectl arguments...>: one request; a refusal must come from the policy.
mtl_36_call() {
  local want=$1 desc=$2 out got=admitted
  shift 2
  if ! out=$(kubectl "$@" 2>&1); then
    [[ $out == *"$RELEASE-mesh-marks"* ]] && got=refused || got="failed for another reason"
  fi
  [[ $got == "$want" ]] || fail "mtl_36: $desc: want $want, got $got: $out"
  MTL_36_CALLS=$((${MTL_36_CALLS:-0} + 1))
}

# mtl_36_changes <namespace> <marked pod> <pod with no metadata> <gateway pod>: the changes of pods that exist, as server
# dry-runs through pods and pods/status. The marked pod has the application mark and the label of the application.
mtl_36_changes() {
  local ns=$1 marked=$2 plain=$3 gateway=$4 via how
  mtl_36_patch() { # mtl_36_patch <refused|admitted> <pod> <description> <metadata as JSON>
    mtl_36_call "$1" "$3 of $2, through ${via:-pods}" -n "$ns" patch pod "$2" ${via:+--subresource="$via"} --dry-run=server --type=merge -p "{\"metadata\":$4}"
  }
  for via in "" status; do
    mtl_36_patch refused "$marked" "a change of the application mark" "{\"annotations\":{\"$MTL_36_KEY/mesh-application\":\"other\"}}"
    mtl_36_patch refused "$marked" "a removal of the application mark" "{\"annotations\":{\"$MTL_36_KEY/mesh-application\":null}}"
    mtl_36_patch refused "$marked" "a removal of each annotation" '{"annotations":null}'
    mtl_36_patch refused "$marked" "a change of the application label" "{\"labels\":{\"$MTL_36_KEY/application\":\"other\"}}"
    mtl_36_patch refused "$marked" "a removal of the application label" "{\"labels\":{\"$MTL_36_KEY/application\":null}}"
    mtl_36_patch refused "$gateway" "a change of the gateway label" "{\"labels\":{\"$MTL_36_KEY/gateway\":\"other\"}}"
    mtl_36_patch refused "$gateway" "a removal of the gateway label" "{\"labels\":{\"$MTL_36_KEY/gateway\":null}}"
    mtl_36_patch refused "$marked" "a change of the receiver mark" "{\"labels\":{\"$MTL_36_KEY/mesh-tls\":\"2\"}}"
    mtl_36_patch refused "$marked" "a removal of the receiver mark" "{\"labels\":{\"$MTL_36_KEY/mesh-tls\":null}}"
    for how in "$plain" "$gateway"; do
      mtl_36_patch refused "$how" "an addition of the receiver mark" "{\"labels\":{\"$MTL_36_KEY/mesh-tls\":\"1\"}}"
    done
    for how in "$marked" "$plain" "$gateway"; do
      mtl_36_patch admitted "$how" "a change of another annotation and of another label" '{"annotations":{"a":"b"},"labels":{"c":"d"}}'
    done
    for how in "$marked" "$plain"; do
      mtl_36_patch refused "$how" "an addition of the gateway label" "{\"labels\":{\"$MTL_36_KEY/gateway\":\"web\"}}"
    done
    mtl_36_patch refused "$plain" "an addition of the application mark" "{\"annotations\":{\"$MTL_36_KEY/mesh-application\":\"cart\"}}"
    # Without a mark, the label does not give an identity to a pod that exists.
    for how in "$plain" "$gateway"; do
      mtl_36_patch admitted "$how" "an addition of the application label" "{\"labels\":{\"$MTL_36_KEY/application\":\"cart\"}}"
    done
  done
  via=""
  # The variables that the receiver mark stands for: the API server itself refuses each change of them on a pod that exists, and a debug
  # container with the name of the sidecar.
  for how in "|{\"spec\":{\"initContainers\":[{\"name\":\"mimic-sidecar\",\"env\":[{\"name\":\"MIMIC_MESH\",\"value\":\"off\"}]}]}}" \
    "ephemeralcontainers|{\"spec\":{\"ephemeralContainers\":[{\"name\":\"mimic-sidecar\",\"image\":\"app:1\"}]}}"; do
    via=${how%%|*}
    if kubectl -n "$ns" patch pod "$marked" ${via:+--subresource="$via"} --dry-run=server --type=strategic -p "${how#*|}" >/dev/null 2>&1; then
      fail "mtl_36: a change of the sidecar of $marked through pods${via:+/$via} was admitted"
    fi
  done
  via=""
  # The garbage collector and the ReplicaSet controller change these. The identity does not follow.
  mtl_36_patch admitted "$marked" "a removal of the owner" '{"ownerReferences":null}'
  mtl_36_patch admitted "$marked" "a change of the hash labels" '{"labels":{"pod-template-hash":"0","rollouts-pod-template-hash":"0"}}'
  # The two other subresources of a pod with metadata: the API server ignores the change of the mark.
  local other="{\"annotations\":{\"$MTL_36_KEY/mesh-application\":\"other\"}}"
  for how in \
    "ephemeralcontainers|{\"metadata\":$other,\"spec\":{\"ephemeralContainers\":[{\"name\":\"debug\",\"image\":\"app:1\"}]}}" \
    "resize|{\"metadata\":$other,\"spec\":{\"containers\":[{\"name\":\"app\",\"resources\":{\"requests\":{\"cpu\":\"2m\"}}}]}}"; do
    via=${how%%|*}
    [[ $(kubectl -n "$ns" patch pod "$marked" --subresource="$via" --dry-run=server --type=strategic -p "${how#*|}" -o json \
      | jq -r --arg mark "$MTL_36_KEY/mesh-application" '.metadata.annotations[$mark]') == cart ]] \
      || fail "mtl_36: a patch of $marked through pods/$via was refused or changed its mark"
  done
}

# mtl_36_bindings <namespace> <pod with no node> <refused|admitted> [user]: a binding with each of the four keys in its labels and in
# its annotations, through pods/binding and bindings, and a binding with none of them. The node does not have to exist.
mtl_36_bindings() {
  local ns=$1 pod=$2 keys=$3 user=${4:-} path map key
  mtl_36_bind() { # mtl_36_bind <refused|admitted> <description> <path> <metadata as JSON, without the name>
    mtl_36_call "$1" "a binding with $2, through $3, from ${user:-the administrator}" create ${user:+--as="$user"} --raw "/api/v1/namespaces/$ns/$3?dryRun=All" \
      -f <(jq -nc --arg name "$pod" --argjson meta "$4" \
        '{apiVersion: "v1", kind: "Binding", metadata: ({name: $name} + $meta), target: {apiVersion: "v1", kind: "Node", name: "none"}}')
  }
  for path in "pods/$pod/binding" bindings; do
    for key in mesh-application mesh-tls application gateway; do
      for map in labels annotations; do
        mtl_36_bind "$keys" "$key in its $map" "$path" "{\"$map\":{\"$MTL_36_KEY/$key\":\"cart\"}}"
      done
    done
    mtl_36_bind admitted "no metadata" "$path" '{}'
    mtl_36_bind admitted "another label and another annotation" "$path" '{"labels":{"a":"b"},"annotations":{"a":"b"}}'
  done
}

# mtl_36_trust <users as a JSON list>: the match conditions that the chart renders for mesh.trustedSchedulers, on the policy that exists.
mtl_36_trust() {
  local conditions
  conditions=$(helm template "$RELEASE" deploy/helm/mimic --show-only templates/mesh-marks.yaml --set-json "mesh.trustedSchedulers=$1" \
    | kubectl create --dry-run=client -o json -f - | jq -c 'select(.kind == "ValidatingAdmissionPolicy") | .spec.matchConditions') \
    && [[ -n $conditions ]] || fail "mtl_36: cannot render the policy with mesh.trustedSchedulers=$1"
  kubectl patch validatingadmissionpolicy "$RELEASE-mesh-marks" --type=json \
    -p "[{\"op\":\"replace\",\"path\":\"/spec/matchConditions\",\"value\":$conditions}]" >/dev/null || fail "mtl_36: the API server refuses the policy for $1"
}

# mtl_36_typed: the API server checked the types of the last version of the policy, and gives no warning.
mtl_36_typed() {
  [[ $(kubectl get validatingadmissionpolicy "$RELEASE-mesh-marks" -o json \
    | jq -c '[.status.observedGeneration == .metadata.generation, (.status.typeChecking.expressionWarnings // [])]') == '[true,[]]' ]]
}

# mtl_36_trusted <namespace> <pod with no node> <marked pod>: the policy checks no binding of a user of mesh.trustedSchedulers, and each
# other request of this user. The two users have full rights in the namespace.
mtl_36_trusted() {
  local ns=$1 pod=$2 marked=$3 trusted="system:serviceaccount:$1:scheduler" other="system:serviceaccount:$1:other"
  local mark="$MTL_36_KEY/mesh-application" app="$MTL_36_KEY/application"
  kubectl -n "$ns" create rolebinding mtl-36-admin --clusterrole=cluster-admin --user="$trusted" --user="$other" >/dev/null
  mtl_36_binds() { # mtl_36_binds <user>: whether this user can bind with a mark, as a server dry-run
    jq -nc --arg name "$pod" --arg mark "$mark" '{apiVersion: "v1", kind: "Binding", metadata: {name: $name, annotations: {($mark): "cart"}},
      target: {apiVersion: "v1", kind: "Node", name: "none"}}' \
      | kubectl create --as="$1" --raw "/api/v1/namespaces/$ns/pods/$pod/binding?dryRun=All" -f - >/dev/null 2>&1
  }
  mtl_36_binds_not() { ! mtl_36_binds "$1"; }
  # The default is the empty list: it trusts no user.
  mtl_36_bindings "$ns" "$pod" refused "$trusted"
  # The second name has the characters that could end a string of CEL: it stays a name.
  mtl_36_trust "[\"$trusted\",\"x\\\"] || true || request.userInfo.username in [\\\"' <&> \\\\\"]"
  wait_for 30 mtl_36_typed || fail "mtl_36: type warnings with a trusted scheduler: $(kubectl get validatingadmissionpolicy "$RELEASE-mesh-marks" -o jsonpath='{.status}')"
  wait_for 30 mtl_36_binds "$trusted" || fail "mtl_36: a user of mesh.trustedSchedulers cannot bind a pod with a mark"
  mtl_36_bindings "$ns" "$pod" admitted "$trusted"
  mtl_36_bindings "$ns" "$pod" refused "$other"
  mtl_36_bindings "$ns" "$pod" refused
  # Bindings only: the same user writes no mark on a pod.
  mtl_36_call refused "a new pod with a false mark, from the trusted user" -n "$ns" create --as="$trusted" --dry-run=server -f <(jq -nc --arg mark "$mark" \
    '{apiVersion: "v1", kind: "Pod", metadata: {name: "false-mark", annotations: {($mark): "cart"}}, spec: {containers: [{name: "app", image: "app:1"}]}}')
  mtl_36_call refused "a change of a mark, from the trusted user" -n "$ns" patch pod "$marked" --as="$trusted" --dry-run=server --type=merge \
    -p "{\"metadata\":{\"annotations\":{\"$mark\":\"other\"}}}"
  mtl_36_call refused "a change of a mark through pods/status, from the trusted user" -n "$ns" patch pod "$marked" --subresource=status --as="$trusted" \
    --dry-run=server --type=merge -p "{\"metadata\":{\"annotations\":{\"$mark\":\"other\"}}}"
  # A real binding with all the annotations of a marked pod, as Volcano makes it.
  jq -nc --arg mark "$mark" --arg app "$app" '{apiVersion: "v1", kind: "Pod", metadata: {name: "copied", labels: {($app): "cart"}, annotations: {($mark): "cart", a: "b"}},
    spec: {schedulerName: "none", initContainers: [{name: "mimic-sidecar", image: "app:1", restartPolicy: "Always"}], containers: [{name: "app", image: "app:1"}]}}' \
    | kubectl -n "$ns" create -f - >/dev/null || fail "mtl_36: cannot create the pod copied"
  mtl_36_call admitted "a real binding with the annotations of its pod" create --as="$trusted" --raw "/api/v1/namespaces/$ns/pods/copied/binding" \
    -f <(kubectl -n "$ns" get pod copied -o json \
      | jq -c '{apiVersion: "v1", kind: "Binding", metadata: (.metadata | {name, uid, annotations}), target: {apiVersion: "v1", kind: "Node", name: "none"}}')
  kubectl -n "$ns" delete pod copied --force --grace-period=0 >/dev/null 2>&1 || true
  # The default again.
  mtl_36_trust '[]'
  wait_for 30 mtl_36_binds_not "$trusted" || fail "mtl_36: the empty list still trusts $trusted"
  wait_for 30 mtl_36_typed || fail "mtl_36: type warnings with no trusted scheduler: $(kubectl get validatingadmissionpolicy "$RELEASE-mesh-marks" -o jsonpath='{.status}')"
}
