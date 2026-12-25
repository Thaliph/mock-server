# MTL-36 (spec §7.13 "Marks", §12.55): the checks of the policy <release>-mesh-marks that need only an API server, sourced by
# scripts/e2e.sh from the repository root. The caller defines fail() and RELEASE. The kubectl calls do not depend on a kubelet,
# so the same functions run against a bare kube-apiserver.
# shellcheck shell=bash

# The rows of MTL-56 for the name of the application: the unit test of mimic-core reads the same file.
MTL_36_ROWS=crates/mimic-core/tests/fixtures/mesh-application.json
MTL_36_KEY=mimic.platform.io

# mtl_36_pods: JSON lines {name, admit, application, pod}, one for each new pod to try. admit: what the policy answers.
# application: the mark that the webhook must give (null: none).
mtl_36_pods() {
  jq -c --arg key "$MTL_36_KEY" '
    def pod($name; $labels; $annotations; $owners; $sidecar):
      {apiVersion: "v1", kind: "Pod",
       metadata: ({name: $name}
         + (if $labels == {} then {} else {labels: $labels} end)
         + (if $annotations == {} then {} else {annotations: $annotations} end)
         + (if $owners == [] then {} else {ownerReferences: $owners} end)),
       spec: ({containers: [{name: "app", image: "app:1"}]}
         + (if $sidecar then {initContainers: [{name: "mimic-sidecar", image: "app:1", restartPolicy: "Always"}]} else {} end))};
    ($key + "/mesh-application") as $mark | ($key + "/mesh-tls") as $receiver | ($key + "/gateway") as $gateway
    | (to_entries[] | .key as $i | .value as $row
       | def attempt($n; $admit; $annotations; $labels; $sidecar):
           {name: "r\($i)-\($n)", row: $row.name, admit: $admit, application: $row.application, invalid: ($row.invalid // false),
            pod: pod("r\($i)-\($n)"; $row.labels + $labels; $annotations; $row.ownerReferences; $sidecar)};
         attempt("none"; true; {}; {}; true),
         attempt("template"; true; {}; {}; false),
         ($row.application | values
          | attempt("own"; true; {($mark): .}; {}; true),
            attempt("no-sidecar"; false; {($mark): .}; {}; false),
            attempt("receiver"; false; {($mark): .}; {($receiver): "1"}; true)),
         attempt("only-receiver"; false; {}; {($receiver): "1"}; true),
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
  rm -f "$err"
  echo "mtl_36: $1: $(wc -l <<<"$want") new pods admitted, $(jq -c 'select(.admit | not)' <<<"$tries" | wc -l) refused by the policy"
}

# mtl_36_webhook <namespace>: the same pods in a namespace `enabled` while the webhook answers. Each one is admitted. A pod with the
# sidecar has the mark of its application, and a pod without it has none. No pod has the receiver mark.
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
       # The pods without a sidecar before the call: the ones that this call injects tell why they have no mark.
       reason: $annotations[$key + "/mesh-skipped"],
       wantReason: (if $try.invalid and $sidecar and $annotations[$key + "/injected"] != null then "invalid-application" else null end)}
    | select(.want != .got or .receiver != null or .reason != .wantReason)') || fail "mtl_36: cannot read the pods of $1"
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
    for how in "$marked" "$plain" "$gateway"; do
      mtl_36_patch refused "$how" "an addition of the receiver mark" "{\"labels\":{\"$MTL_36_KEY/mesh-tls\":\"1\"}}"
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

# mtl_36_bindings <namespace> <pod with no node>: a binding with each of the four keys in its labels and in its annotations, through
# pods/binding and bindings, and a binding with none of them. The node does not have to exist.
mtl_36_bindings() {
  local ns=$1 pod=$2 path map key
  mtl_36_bind() { # mtl_36_bind <refused|admitted> <description> <path> <metadata as JSON, without the name>
    mtl_36_call "$1" "a binding with $2, through $3" create --raw "/api/v1/namespaces/$ns/$3?dryRun=All" \
      -f <(jq -nc --arg name "$pod" --argjson meta "$4" \
        '{apiVersion: "v1", kind: "Binding", metadata: ({name: $name} + $meta), target: {apiVersion: "v1", kind: "Node", name: "none"}}')
  }
  for path in "pods/$pod/binding" bindings; do
    for key in mesh-application mesh-tls application gateway; do
      for map in labels annotations; do
        mtl_36_bind refused "$key in its $map" "$path" "{\"$map\":{\"$MTL_36_KEY/$key\":\"cart\"}}"
      done
    done
    mtl_36_bind admitted "no metadata" "$path" '{}'
    mtl_36_bind admitted "another label and another annotation" "$path" '{"labels":{"a":"b"},"annotations":{"a":"b"}}'
  done
}
