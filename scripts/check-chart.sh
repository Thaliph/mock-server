#!/usr/bin/env bash
# #378, spec §12.13 (MON-01): the chart's default render is the golden file, and the Valkey exporter and its
# PodMonitor have the shape of §10.7 when enabled. Renders with `helm template` only, no cluster.
#   helm lint --strict of the variants that the CI chart job lints; the golden diff of the default;
#   assertions on the rendered objects with yq. Exit 0 when all hold, 1 on the first failure.
set -euo pipefail
cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib/render-checks.sh
source scripts/lib/render-checks.sh

chart=deploy/helm/mimic
digest="sha256:$(printf '0%.0s' $(seq 64))"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() { echo "FAIL $*" >&2; exit 1; }
# render [helm flags...]: the chart as CI renders it (the Valkey Secret is given, so the output is stable).
render() { helm template mimic "$chart" -n mimic-system --set valkey.existingSecret=golden --set monitoring.grafana.existingSecret=golden-grafana "$@"; }
# lint <name> [helm flags...]: helm lint --strict of one variant.
lint() {
  local name=$1; shift
  helm lint --strict "$chart" "$@" >/dev/null || fail "chart lint: $name"
  echo "lint ok: $name"
}

lint default
lint podMonitor --set metrics.podMonitor.enabled=true
lint valkey.metrics --set valkey.metrics.enabled=true
lint both --set metrics.podMonitor.enabled=true --set valkey.metrics.enabled=true
lint valkey.ha --set valkey.ha.enabled=true
lint valkey.ha.metrics --set valkey.ha.enabled=true --set valkey.metrics.enabled=true
lint valkey.metrics.existingSecret --set valkey.metrics.enabled=true --set valkey.metrics.existingSecret=gitops-exporter
lint loadTest.podMonitor --set loadTest.enabled=true --set image.digest="$digest" --set metrics.podMonitor.enabled=true
# #379 (MON-14): the bundled monitoring lints strictly, alone and with the monitors and the load test.
lint prometheus --set monitoring.prometheus.enabled=true
lint prometheus.namespaces --set monitoring.prometheus.enabled=true --set 'monitoring.prometheus.namespaces[0]=apps'
lint prometheus.monitors --set monitoring.prometheus.enabled=true --set metrics.serviceMonitor.enabled=true \
  --set metrics.podMonitor.enabled=true --set valkey.metrics.enabled=true
lint prometheus.loadTest --set monitoring.prometheus.enabled=true --set loadTest.enabled=true \
  --set image.digest="$digest" --set metrics.podMonitor.enabled=true
lint prometheus.netpol --set monitoring.prometheus.enabled=true --set valkey.metrics.enabled=true \
  --set networkPolicy.apiServerCIDR=10.96.0.0/16
lint grafana --set monitoring.grafana.enabled=true
lint grafana.prometheus --set monitoring.grafana.enabled=true --set monitoring.prometheus.enabled=true
lint grafana.all --set monitoring.grafana.enabled=true --set monitoring.prometheus.enabled=true \
  --set valkey.metrics.enabled=true --set metrics.podMonitor.enabled=true --set loadTest.enabled=true \
  --set image.digest="$digest"
# #380 (MON-23): the dashboard ConfigMaps lint strictly, alone and with the bundled monitoring.
lint dashboards --set monitoring.dashboards.enabled=true
lint dashboards.grafana.prometheus --set monitoring.dashboards.enabled=true --set monitoring.grafana.enabled=true \
  --set monitoring.prometheus.enabled=true

# MON-01, default: identical to the golden render (deploy/helm/golden/default.yaml, rendered from main), blank
# lines aside: helm 3 and helm 4 separate the documents with different blank lines.
nonblank() { grep -v '^[[:space:]]*$' "$1"; }
render > "$tmp/default.yaml"
if ! cmp -s <(nonblank "$tmp/default.yaml") <(nonblank deploy/helm/golden/default.yaml); then
  diff -u <(nonblank deploy/helm/golden/default.yaml) <(nonblank "$tmp/default.yaml") >&2 || true
  fail "mon_01: the default render differs from deploy/helm/golden/default.yaml"
fi
echo "mon_01: the default render is the golden file"

# HA-01: each of the three webhooks fails open, with a 2 s timeout, in the default render and in the production overlay (checked
# below). The other fields stay as INJ-12 says.
ha_01() { # ha_01 <rendered file> <name>
  local out
  out=$(yq -r 'select(.kind == "MutatingWebhookConfiguration") | .webhooks[] | "\(.failurePolicy) \(.timeoutSeconds) \(.sideEffects) \(.reinvocationPolicy)"' "$1" | sed -n '/[A-Za-z]/p') \
    || fail "ha_01: cannot read the webhooks of $2"
  [[ $(sort -u <<<"$out") == "Ignore 2 None IfNeeded" && $(wc -l <<<"$out") == 3 ]] \
    || fail "ha_01: the 3 webhooks of $2 are not failurePolicy Ignore, timeoutSeconds 2 (got: $(tr '\n' ';' <<<"$out"))"
}
ha_01 "$tmp/default.yaml" "the default render"

# HA-15: the kubelet sends SIGTERM to a controller pod 5 s after it starts to stop it, so the pod still answers
# the webhook while the Service removes its endpoint (a rolling update admits no pod without a sidecar).
ha_15() { # ha_15 <rendered file> <name>
  local sleep
  sleep=$(yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[] | select(.name == "controller") | .lifecycle.preStop.sleep.seconds' "$1") \
    || fail "ha_15: cannot read the controller of $2"
  [[ $sleep == 5 ]] || fail "ha_15: the controller of $2 has no preStop sleep of 5 s (got: $sleep)"
}
ha_15 "$tmp/default.yaml" "the default render"
echo "ha_15: the controller of the default render has a preStop sleep of 5 s"

# HA-06 (C): the NetworkPolicy keeps the shape of the webhook port: open to any source by default, narrowed to
# networkPolicy.webhookFrom when it is set, and no other rule opens port 8443.
webhook_rule() { # webhook_rule <rendered file>: the ingress rules of the controller NetworkPolicy that open port 8443, as JSON lines
  yq -o=json -I=0 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-controller") | .spec.ingress[] | select(.ports[]?.port == 8443)' "$1" \
    | sed -n '/^{/p'
}
rules=$(webhook_rule "$tmp/default.yaml")
[[ $(wc -l <<<"$rules") == 1 && $(jq -r 'has("from")' <<<"$rules") == false ]] \
  || fail "ha_06: in the default render the rule of port 8443 is not one rule without from: $rules"
render --set-json 'networkPolicy.webhookFrom=[{"ipBlock":{"cidr":"192.0.2.0/24"}}]' > "$tmp/from.yaml"
rules=$(webhook_rule "$tmp/from.yaml")
[[ $(wc -l <<<"$rules") == 1 && $(jq -c '.from' <<<"$rules") == '[{"ipBlock":{"cidr":"192.0.2.0/24"}}]' ]] \
  || fail "ha_06: with webhookFrom set, the rule of port 8443 is not one rule with exactly that from: $rules"
echo "ha_06: the NetworkPolicy opens port 8443 to any source, or only to networkPolicy.webhookFrom"
echo "ha_01: the 3 webhooks of the default render have failurePolicy Ignore and timeoutSeconds 2"

# MON-01, exporter and PodMonitor on: the rendered objects of §10.7.
render --set valkey.metrics.enabled=true --set metrics.podMonitor.enabled=true > "$tmp/on.yaml"
# doc <yq select condition>: the matching documents of the rendered file.
doc() { yq "select($1)" "$tmp/on.yaml"; }
sts=$(doc '.kind == "StatefulSet" and .metadata.name == "mimic-valkey"')
valkey=$(printf '%s\n' "$sts" | yq '.spec.template.spec.containers[] | select(.name == "valkey")')
exporter=$(printf '%s\n' "$sts" | yq '.spec.template.spec.containers[] | select(.name == "exporter")')
[[ -n $exporter ]] || fail "mon_01: the Valkey pod has no exporter container"

args=$(printf '%s\n' "$exporter" | yq -r '.args | join(" ")')
[[ $args == "--web.listen-address=0.0.0.0:9121 --redis.addr=redis://localhost:6379" ]] \
  || fail "mon_01: the exporter arguments are not the fixed list: $args"

env_names=$(printf '%s\n' "$exporter" | yq -r '.env[].name' | sort | tr '\n' ' ')
[[ $env_names == "REDIS_PASSWORD REDIS_USER " ]] \
  || fail "mon_01: the exporter env is not REDIS_USER and REDIS_PASSWORD only: $env_names"
[[ $(printf '%s\n' "$exporter" | yq -r '.env[] | select(.name == "REDIS_USER") | .value') == mimic-exporter ]] \
  || fail "mon_01: REDIS_USER is not mimic-exporter"
[[ $(printf '%s\n' "$exporter" | yq -r '.env[] | select(.name == "REDIS_PASSWORD") | .valueFrom.secretKeyRef.name') == mimic-valkey-exporter ]] \
  || fail "mon_01: REDIS_PASSWORD does not come from the exporter Secret"

[[ $(printf '%s\n' "$exporter" | yq -r '.securityContext.runAsUser') == 65532 ]] || fail "mon_01: the exporter is not UID 65532"
[[ $(printf '%s\n' "$exporter" | yq -r '.securityContext.runAsNonRoot') == true ]] || fail "mon_01: the exporter may run as root"
[[ $(printf '%s\n' "$exporter" | yq -r '.securityContext.readOnlyRootFilesystem') == true ]] || fail "mon_01: the exporter root filesystem is writable"
[[ $(printf '%s\n' "$exporter" | yq -r '.securityContext.capabilities.drop | join(",")') == ALL ]] || fail "mon_01: the exporter does not drop ALL capabilities"
[[ $(printf '%s\n' "$exporter" | yq -r '.securityContext.seccompProfile.type') == RuntimeDefault ]] || fail "mon_01: the exporter seccomp is not RuntimeDefault"
[[ $(printf '%s\n' "$exporter" | yq -r '.ports[] | select(.name == "metrics") | .containerPort') == 9121 ]] \
  || fail "mon_01: the exporter port 9121 is not named metrics"
# #399: liveness only. A readiness of the exporter would take the Valkey pod's Service endpoint away on a restart.
[[ $(printf '%s\n' "$exporter" | yq -r '.livenessProbe.tcpSocket.port') == metrics ]] \
  || fail "mon_01: the exporter has no TCP liveness probe on metrics"
[[ $(printf '%s\n' "$exporter" | yq -r '.readinessProbe') == null ]] \
  || fail "mon_01: the exporter has a readinessProbe (its restart would drop the Valkey endpoint)"

valkey_args=$(printf '%s\n' "$valkey" | yq -r '.args[]')
grep -qx -- '--aclfile' <<<"$valkey_args" || fail "mon_01: Valkey has no --aclfile"
grep -qx -- '/etc/valkey-acl/aclfile' <<<"$valkey_args" || fail "mon_01: Valkey does not read the ACL file of the Secret"
! grep -qx -- '--requirepass' <<<"$valkey_args" || fail "mon_01: Valkey has --requirepass with --aclfile (one source of users)"

# The ACL file is built by the valkey-acl init container at each pod start from the Secrets (spec §10.7, #378), so
# no Secret holds it, and the render works whatever existingSecret resolves to.
init=$(printf '%s\n' "$sts" | yq '.spec.template.spec.initContainers[] | select(.name == "valkey-acl")')
[[ -n $init ]] || fail "mon_01: no valkey-acl init container builds the ACL file"
[[ $(printf '%s\n' "$init" | yq -r '.image') == "$(printf '%s\n' "$valkey" | yq -r '.image')" ]] \
  || fail "mon_01: the ACL init container is not the pinned Valkey image"
[[ $(printf '%s\n' "$init" | yq -r '.env[] | select(.name == "VALKEY_PASSWORD") | .valueFrom.secretKeyRef.name') == golden ]] \
  || fail "mon_01: the ACL init container does not read the Valkey password from the Valkey Secret"
[[ $(printf '%s\n' "$init" | yq -r '.env[] | select(.name == "EXPORTER_PASSWORD") | .valueFrom.secretKeyRef.name') == mimic-valkey-exporter ]] \
  || fail "mon_01: the ACL init container does not read the exporter password from the exporter Secret"
[[ $(printf '%s\n' "$init" | yq -r '.securityContext.readOnlyRootFilesystem') == true ]] \
  || fail "mon_01: the ACL init container root filesystem is writable"
[[ $(printf '%s\n' "$init" | yq -r '.securityContext.allowPrivilegeEscalation') == false ]] \
  || fail "mon_01: the ACL init container allows privilege escalation"
[[ $(printf '%s\n' "$init" | yq -r '.securityContext.capabilities.drop | join(",")') == ALL ]] \
  || fail "mon_01: the ACL init container does not drop ALL capabilities"
[[ $(printf '%s\n' "$sts" | yq -r '.spec.template.spec.volumes[] | select(.name == "acl") | .emptyDir.medium') == Memory ]] \
  || fail "mon_01: the ACL volume is not an in-memory emptyDir"
init_script=$(printf '%s\n' "$init" | yq -r '.args[0]')
grep -qF 'user default on #%s ~* &* +@all' <<<"$init_script" || fail "mon_01: the ACL init container writes no default user line"
grep -qF 'user mimic-exporter on #%s +info +ping resetkeys resetchannels' <<<"$init_script" \
  || fail "mon_01: the ACL init container writes no exporter user line"
grep -qF 'umask 0226' <<<"$init_script" || fail "mon_01: the ACL file is not mode 0440"
grep -qF '[ -n "$VALKEY_PASSWORD" ]' <<<"$init_script" && grep -qF '[ -n "$EXPORTER_PASSWORD" ]' <<<"$init_script" \
  || fail "mon_01: the ACL init container does not refuse an empty password"
! grep -qi nopass <<<"$init_script" || fail "mon_01: the ACL init container writes nopass"
! grep -q aclfile <<<"$(doc '.kind == "Secret"')" || fail "mon_01: a Secret holds an ACL file"

# A render without existingSecret: the init container reads the chart's own Valkey Secret.
fresh=$(helm template mimic "$chart" -n mimic-system --set valkey.metrics.enabled=true)
fresh_init=$(yq 'select(.kind == "StatefulSet" and .metadata.name == "mimic-valkey") | .spec.template.spec.initContainers[] | select(.name == "valkey-acl")' <<<"$fresh")
[[ $(printf '%s\n' "$fresh_init" | yq -r '.env[] | select(.name == "VALKEY_PASSWORD") | .valueFrom.secretKeyRef.name') == mimic-valkey ]] \
  || fail "mon_01: without existingSecret the init container does not read the chart's Valkey Secret"
echo "mon_01: the ACL init container builds the file from the Secrets; no Secret holds it"

# #399: the exporter's password. Without valkey.metrics.existingSecret the chart renders its Secret; with it, none, and the
# exporter and valkey-acl read the key password of that Secret. Neither StatefulSet carries a pod annotation (no checksum),
# so a render never restarts Valkey.
exporter_secret_ref() { # exporter_secret_ref <yq doc of the StatefulSet>: the secretKeyRef of the exporter and of valkey-acl
  yq -r '[(.spec.template.spec.containers[] | select(.name == "exporter") | .env[] | select(.name == "REDIS_PASSWORD") | .valueFrom.secretKeyRef),
    (.spec.template.spec.initContainers[] | select(.name == "valkey-acl") | .env[] | select(.name == "EXPORTER_PASSWORD") | .valueFrom.secretKeyRef)]
    | map(.name + "/" + .key) | join(" ")' <<<"$1"
}
[[ -n $(doc '.kind == "Secret" and .metadata.name == "mimic-valkey-exporter"') ]] \
  || fail "mon_01: no exporter Secret mimic-valkey-exporter is rendered by default"
[[ $(exporter_secret_ref "$sts") == "mimic-valkey-exporter/password mimic-valkey-exporter/password" ]] \
  || fail "mon_01: the exporter and valkey-acl do not read the exporter Secret by default"
[[ $(printf '%s\n' "$sts" | yq -r '.spec.template.metadata.annotations') == null ]] \
  || fail "mon_01: the Valkey pod template has an annotation (a checksum would restart Valkey on a render)"
ext=$(render --set valkey.metrics.enabled=true --set valkey.metrics.existingSecret=gitops-exporter)
ext_sts=$(yq 'select(.kind == "StatefulSet" and .metadata.name == "mimic-valkey")' <<<"$ext")
[[ -z $(yq 'select(.kind == "Secret" and .metadata.name == "mimic-valkey-exporter")' <<<"$ext") ]] \
  || fail "mon_01: an exporter Secret is rendered with valkey.metrics.existingSecret"
[[ -z $(yq 'select(.kind == "Secret" and .metadata.name == "gitops-exporter")' <<<"$ext") ]] \
  || fail "mon_01: the existing exporter Secret is rendered by the chart"
[[ $(exporter_secret_ref "$ext_sts") == "gitops-exporter/password gitops-exporter/password" ]] \
  || fail "mon_01: with valkey.metrics.existingSecret the exporter and valkey-acl do not read that Secret's key password"
[[ $(printf '%s\n' "$ext_sts" | yq -r '.spec.template.metadata.annotations') == null ]] \
  || fail "mon_01: the Valkey pod template has an annotation with valkey.metrics.existingSecret"
[[ $(yq -r '.spec.template.spec.containers[] | select(.name == "valkey") | .args | join(" ")' <<<"$ext_sts") == *"--aclfile /etc/valkey-acl/aclfile"* ]] \
  || fail "mon_01: Valkey does not read the ACL file with valkey.metrics.existingSecret"
echo "mon_01: valkey.metrics.existingSecret: no exporter Secret is rendered, and both readers use its key password"

# The Valkey NetworkPolicy: 6379 from the controller, 9121 from the release namespace.
netpol=$(doc '.kind == "NetworkPolicy" and .metadata.name == "mimic-valkey"')
[[ $(printf '%s\n' "$netpol" | yq -r '.spec.ingress[1].ports[0].port') == 9121 ]] \
  || fail "mon_01: the Valkey NetworkPolicy has no 9121 rule"
[[ $(printf '%s\n' "$netpol" | yq -r '.spec.ingress[1].from[0].namespaceSelector.matchLabels["kubernetes.io/metadata.name"]') == mimic-system ]] \
  || fail "mon_01: the 9121 rule is not from the release namespace"

# No rule of a new object names secrets or nodes/*.
new_objects=$(doc '.kind == "PodMonitor" or .kind == "NetworkPolicy"')
if grep -qE 'secrets|nodes/' <<<"$new_objects"; then
  fail "mon_01: a new object names secrets or nodes/*"
fi

# The PodMonitor of the Valkey exporter.
pm=$(doc '.kind == "PodMonitor" and .metadata.name == "mimic-valkey"')
[[ -n $pm ]] || fail "mon_01: no PodMonitor of the Valkey exporter"
[[ $(printf '%s\n' "$pm" | yq -r '.spec.podMetricsEndpoints[0].port') == metrics ]] \
  || fail "mon_01: the PodMonitor does not scrape port metrics"
[[ $(printf '%s\n' "$pm" | yq -r '.spec.namespaceSelector.matchNames[0]') == mimic-system ]] \
  || fail "mon_01: the PodMonitor leaves the release namespace"
[[ $(printf '%s\n' "$pm" | yq -r '.spec.podMetricsEndpoints[0].relabelings[0].replacement') == mimic-valkey ]] \
  || fail "mon_01: the PodMonitor job is not mimic-valkey"
echo "mon_01: the exporter, its Secret, the ACL init container, the NetworkPolicy and the PodMonitor have the shape of §10.7"

# The exporter alone adds no PodMonitor.
render --set valkey.metrics.enabled=true > "$tmp/exporter-only.yaml"
podmonitors=$(yq 'select(.kind == "PodMonitor")' "$tmp/exporter-only.yaml")
[[ -z $podmonitors ]] || fail "mon_01: a PodMonitor rendered without metrics.podMonitor.enabled"

# loadTest.metricsFrom: the fallback is the release namespace peer (no metricsNamespaceSelector) with the
# PodMonitor on; no peer without it; a set value wins. The check reads the policy's CEL expression.
load_expression() {
  yq -r 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-load-job") | .spec.validations[].expression' "$1"
}
render --set loadTest.enabled=true --set image.digest="$digest" --set metrics.podMonitor.enabled=true > "$tmp/load-pm.yaml"
expr=$(load_expression "$tmp/load-pm.yaml")
grep -qF '[{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"mimic-system"}}}]' <<<"$expr" \
  || fail "mon_01: loadTest.metricsFrom does not fall back to the release namespace with metrics.podMonitor.enabled"

render --set loadTest.enabled=true --set image.digest="$digest" --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false --set metrics.podMonitor.enabled=false > "$tmp/load.yaml"
expr=$(load_expression "$tmp/load.yaml")
grep -qF 'variables.ingress == []' <<<"$expr" \
  || fail "mon_01: loadTest.metricsFrom admits a peer without metrics.podMonitor.enabled or monitoring.prometheus.enabled"

render --set loadTest.enabled=true --set image.digest="$digest" --set metrics.podMonitor.enabled=true \
  --set 'loadTest.metricsFrom[0].podSelector.matchLabels.app=scrape' > "$tmp/load-set.yaml"
expr=$(load_expression "$tmp/load-set.yaml")
grep -qF '"app":"scrape"' <<<"$expr" || fail "mon_01: a set loadTest.metricsFrom does not win over the fallback"
echo "mon_01: loadTest.metricsFrom falls back, and a set value wins"

# MON-01 (#958): metrics.{serviceMonitor,podMonitor}.enabled=auto detects CRDs via Capabilities.APIVersions.
[[ -z $(yq 'select(.kind == "ServiceMonitor" or .kind == "PodMonitor")' "$tmp/default.yaml") ]] \
  || fail "mon_01: auto rendered ServiceMonitor/PodMonitor without monitoring.coreos.com CRDs"
render --api-versions monitoring.coreos.com/v1/ServiceMonitor --api-versions monitoring.coreos.com/v1/PodMonitor > "$tmp/auto-on.yaml"
[[ -n $(yq 'select(.kind == "ServiceMonitor" and .metadata.name == "mimic-controller")' "$tmp/auto-on.yaml") ]] \
  || fail "mon_01: auto did not render ServiceMonitor when CRD exists"
[[ -n $(yq 'select(.kind == "PodMonitor" and .metadata.name == "mimic-sidecar")' "$tmp/auto-on.yaml") ]] \
  || fail "mon_01: auto did not render PodMonitor when CRD exists"
if render --set metrics.serviceMonitor.enabled=bogus >/dev/null 2>&1; then
  fail "mon_01: invalid metrics.serviceMonitor.enabled did not fail render"
fi
if render --set metrics.podMonitor.enabled=bogus >/dev/null 2>&1; then
  fail "mon_01: invalid metrics.podMonitor.enabled did not fail render"
fi
echo "mon_01: metrics.{serviceMonitor,podMonitor}.enabled=auto follows CRD availability and rejects invalid values"

# MON-01, PodMonitors (#378, MON-03): the sidecar and load monitors scrape the named port mimic-admin, with the target
# labels of §10.7; the interval and the namespace selector come from the values; the default has none of them; the
# Valkey monitor exists only with valkey.metrics; no NetworkPolicy changes with the monitors.
render --set metrics.podMonitor.enabled=true --set metrics.podMonitor.interval=45s \
  --set metrics.podMonitor.namespaceSelector.any=false --set 'metrics.podMonitor.namespaceSelector.matchNames[0]=apps' > "$tmp/pm.yaml"
# pmdoc <name>: one PodMonitor of the monitor render.
pmdoc() { yq "select(.kind == \"PodMonitor\" and .metadata.name == \"$1\")" "$tmp/pm.yaml"; }
sidecar=$(pmdoc mimic-sidecar)
load=$(pmdoc mimic-load)
[[ -n $sidecar && -n $load ]] || fail "mon_01: the sidecar and load PodMonitors are not rendered"
[[ $(pmdoc mimic-valkey) == "" ]] || fail "mon_01: the Valkey PodMonitor is rendered without valkey.metrics.enabled"

[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.selector.matchExpressions[0].key') == mimic.platform.io/deployment ]] \
  && [[ $(printf '%s\n' "$sidecar" | yq -r '.spec.selector.matchExpressions[0].operator') == Exists ]] \
  || fail "mon_01: the sidecar PodMonitor does not select mimic.platform.io/deployment Exists"
[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.podMetricsEndpoints[0].port') == mimic-admin ]] \
  || fail "mon_01: the sidecar PodMonitor does not scrape the port named mimic-admin"
[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.podMetricsEndpoints[0].path') == /metrics ]] \
  || fail "mon_01: the sidecar PodMonitor path is not /metrics"
[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.podMetricsEndpoints[0].interval') == 45s ]] \
  || fail "mon_01: the sidecar PodMonitor ignores metrics.podMonitor.interval"
targets=$(printf '%s\n' "$sidecar" | yq -r '.spec.podMetricsEndpoints[0].relabelings[].targetLabel' | sort | tr '\n' ' ')
[[ $targets == "deployment job namespace pod " ]] || fail "mon_01: the sidecar target labels are not namespace, pod, deployment, job: $targets"
[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.podMetricsEndpoints[0].relabelings[] | select(.targetLabel == "deployment") | .sourceLabels[0]') == __meta_kubernetes_pod_label_mimic_platform_io_deployment ]] \
  || fail "mon_01: the deployment target label is not the pod label mimic.platform.io/deployment"
[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.podMetricsEndpoints[0].relabelings[] | select(.targetLabel == "job") | .replacement') == mimic-sidecar ]] \
  || fail "mon_01: the sidecar job is not mimic-sidecar"
[[ $(printf '%s\n' "$sidecar" | yq -r '.spec.namespaceSelector.matchNames[0]') == apps ]] \
  || fail "mon_01: the sidecar PodMonitor ignores metrics.podMonitor.namespaceSelector"

[[ $(printf '%s\n' "$load" | yq -r '.spec.selector.matchExpressions[0].key') == mimic.platform.io/load-test ]] \
  && [[ $(printf '%s\n' "$load" | yq -r '.spec.selector.matchExpressions[0].operator') == Exists ]] \
  || fail "mon_01: the load PodMonitor does not select mimic.platform.io/load-test Exists"
[[ $(printf '%s\n' "$load" | yq -r '.spec.podMetricsEndpoints[0].port') == mimic-admin ]] \
  || fail "mon_01: the load PodMonitor does not scrape the port named mimic-admin"
[[ $(printf '%s\n' "$load" | yq -r '.spec.podMetricsEndpoints[0].relabelings[] | select(.targetLabel == "load_test") | .sourceLabels[0]') == __meta_kubernetes_pod_label_mimic_platform_io_load_test ]] \
  || fail "mon_01: the load_test target label is not the pod label mimic.platform.io/load-test"
[[ $(printf '%s\n' "$load" | yq -r '.spec.podMetricsEndpoints[0].relabelings[] | select(.targetLabel == "run") | .sourceLabels[0]') == __meta_kubernetes_pod_label_mimic_platform_io_load_run ]] \
  || fail "ldt_25: the run target label is not the pod label mimic.platform.io/load-run"
[[ $(printf '%s\n' "$load" | yq -r '.spec.podMetricsEndpoints[0].relabelings[] | select(.targetLabel == "job") | .replacement') == mimic-load ]] \
  || fail "mon_01: the load job is not mimic-load"

# Default monitors: the namespace selector is every namespace, and the NetworkPolicies are those of the default render.
render --set metrics.podMonitor.enabled=true > "$tmp/pm-default.yaml"
[[ $(yq -r 'select(.kind == "PodMonitor" and .metadata.name == "mimic-sidecar") | .spec.namespaceSelector.any' "$tmp/pm-default.yaml") == true ]] \
  || fail "mon_01: the default PodMonitor namespace selector is not any: true"
[[ $(yq 'select(.kind == "NetworkPolicy")' "$tmp/pm-default.yaml") == "$(yq 'select(.kind == "NetworkPolicy")' "$tmp/default.yaml")" ]] \
  || fail "mon_01: the PodMonitors changed a NetworkPolicy"
echo "mon_01: the sidecar and load PodMonitors scrape mimic-admin with their target labels; the values apply"

# MIMIC_LOAD_NETWORK_POLICY of the controller (spec §10.2, §7.8, LDT-05, LDT-06): with loadTest.enabled the env holds
# the peers of the generator NetworkPolicy as JSON; its metricsFrom is the peers of the load test admission policy
# (the same helper), with and without loadTest.metricsFrom set.
load_env() {
  yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[] | select(.name == "MIMIC_LOAD_NETWORK_POLICY") | .value' "$1"
}
# netpol_check <name> [helm flags...]: the env of one render with loadTest.enabled is the policy's peers.
netpol_check() {
  local name=$1; shift
  render --set loadTest.enabled=true --set image.digest="$digest" "$@" > "$tmp/$name.yaml"
  local env_json peers expr
  env_json=$(load_env "$tmp/$name.yaml")
  [[ -n $env_json ]] || fail "mon_01: $name: MIMIC_LOAD_NETWORK_POLICY is not set with loadTest.enabled"
  yq -p json -o json -I0 '.' <<<"$env_json" >/dev/null 2>&1 || fail "mon_01: $name: MIMIC_LOAD_NETWORK_POLICY is not JSON"
  [[ $(yq -p json -o json -I0 '.controllerLabels' <<<"$env_json") == '{"app.kubernetes.io/instance":"mimic","app.kubernetes.io/name":"mimic-controller"}' ]] \
    || fail "mon_01: $name: the controller labels are not the controller pods' labels"
  [[ $(yq -p json -r '.dnsNamespace' <<<"$env_json") == kube-system ]] || fail "mon_01: $name: dnsNamespace is not loadTest.dnsSelector.namespace"
  [[ $(yq -p json -o json -I0 '.dnsLabels' <<<"$env_json") == '{"k8s-app":"kube-dns"}' ]] || fail "mon_01: $name: dnsLabels is not loadTest.dnsSelector.podLabels"
  peers=$(yq -p json -o json -I0 '.metricsFrom' <<<"$env_json")
  expr=$(load_expression "$tmp/$name.yaml")
  if [[ $peers == "[]" ]]; then
    grep -qF 'variables.ingress == []' <<<"$expr" || fail "mon_01: $name: the admission policy admits a peer the controller does not"
  else
    grep -qF "variables.ingress[0].from == $peers " <<<"$expr" \
      || fail "mon_01: $name: the admission policy's peers are not the controller's metricsFrom $peers"
  fi
  echo "mon_01: $name: MIMIC_LOAD_NETWORK_POLICY is JSON, and metricsFrom $peers is the admission policy's peers"
}
netpol_check fallback-none --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false --set metrics.podMonitor.enabled=false
netpol_check fallback-podmonitor --set metrics.podMonitor.enabled=true
netpol_check fallback-selector --set metrics.podMonitor.enabled=true \
  --set 'networkPolicy.metricsNamespaceSelector.matchLabels.team=ops'
netpol_check set-metricsfrom --set metrics.podMonitor.enabled=true \
  --set 'loadTest.metricsFrom[0].podSelector.matchLabels.app=scrape'
netpol_check set-metricsfrom-no-podmonitor --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false --set 'loadTest.metricsFrom[0].podSelector.matchLabels.app=scrape'

# networkPolicy off: no env; the default render (loadTest disabled) has none either (golden above).
render --set loadTest.enabled=true --set image.digest="$digest" --set loadTest.networkPolicy=false > "$tmp/no-netpol.yaml"
[[ -z $(load_env "$tmp/no-netpol.yaml") ]] || fail "mon_01: MIMIC_LOAD_NETWORK_POLICY is set with loadTest.networkPolicy false"
[[ -z $(load_env "$tmp/default.yaml") ]] || fail "mon_01: MIMIC_LOAD_NETWORK_POLICY is set in the default render"
echo "mon_01: MIMIC_LOAD_NETWORK_POLICY is absent without loadTest.networkPolicy and in the default render"

# MON-14 (off part, #379, #958): bundled Prometheus and Grafana are absent when explicitly disabled.
render --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false > "$tmp/mon-off.yaml"
render --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false --set metrics.podMonitor.enabled=true --set valkey.metrics.enabled=true > "$tmp/mon-off-pm.yaml"
for f in mon-off mon-off-pm; do
  if yq -r '.metadata.name' "$tmp/$f.yaml" | grep -qE '^mimic-(prometheus|grafana)'; then
    fail "mon_14: a bundled monitoring object is rendered with monitoring off ($f)"
  fi
done
echo "mon_14: no bundled monitoring object with monitoring off"

# MON-14 (#379): the chart has no Helm dependency: no dependencies in Chart.yaml, no Chart.lock and no charts/ directory.
[[ $(yq -r '.dependencies // [] | length' "$chart/Chart.yaml") == 0 ]] || fail "mon_14: Chart.yaml declares a dependency"
[[ ! -e $chart/Chart.lock && ! -e $chart/charts ]] || fail "mon_14: the chart vendors a Chart.lock or charts/"
echo "mon_14: the chart has no Helm dependency"

# MON-17 (#379): mon_17 <render> <jobs, in order> <monitors: yes|no>. prometheus.yml has exactly those jobs, all
# pods role, with the selector, port, path, interval and target labels of the monitor of the same name (the
# ServiceMonitor or PodMonitor; with "yes" it must exist). namespace and pod are the Operator's implicit target
# labels, which prometheus.yml sets for every job, so they are left out of the comparison.
mon_17() {
  local file=$1 expected=$2 monitors=$3 cfg jobs job j m msel psel mport pport mpath ppath mint pint mrel prel
  cfg=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "mimic-prometheus") | .data["prometheus.yml"]' "$file")
  [[ -n $cfg ]] || fail "mon_17: no prometheus.yml in the ConfigMap mimic-prometheus"
  jobs=$(yq -r '.scrape_configs[].job_name' <<<"$cfg" | tr '\n' ' ')
  [[ $jobs == "$expected " ]] || fail "mon_17: the jobs are '$jobs', expected '$expected'"
  [[ $(yq -r '.scrape_configs[].kubernetes_sd_configs[].role' <<<"$cfg" | sort -u) == pod ]] \
    || fail "mon_17: a job discovers other than pods"
  ! grep -qE 'authorization|basic_auth|bearer_token|oauth2|tls_config|nodes|cadvisor|kubelet' <<<"$cfg" \
    || fail "mon_17: prometheus.yml holds credentials or scrapes a node"
  for job in $expected; do
    j=$(yq ".scrape_configs[] | select(.job_name == \"$job\")" <<<"$cfg")
    [[ $(yq -r '.relabel_configs[] | select(.action == "drop") | .regex' <<<"$j") == "Succeeded|Failed" ]] \
      || fail "mon_17: $job does not drop the Succeeded and Failed pods"
    [[ $(yq -r '.metrics_path' <<<"$j") == /metrics ]] || fail "mon_17: $job path is not /metrics"
    pport=$(yq -r '.relabel_configs[] | select(.action == "keep") | .regex' <<<"$j")
    psel=$(yq -r '.kubernetes_sd_configs[0].selectors[0].label' <<<"$j")
    pint=$(yq -r '.scrape_interval' <<<"$j")
    prel=$(yq -r '[.relabel_configs[] | select(.target_label != null and .target_label != "namespace" and .target_label != "pod") | ((.source_labels // []) | join(",")) + "|" + .target_label + "|" + (.replacement // "")] | join(";")' <<<"$j")
    m=$(yq "select((.kind == \"ServiceMonitor\" or .kind == \"PodMonitor\") and .metadata.name == \"$job\")" "$file")
    if [[ -z $m ]]; then
      [[ $monitors == no ]] || fail "mon_17: no ServiceMonitor or PodMonitor $job"
      continue
    fi
    mlabels=$(yq -r '(.spec.selector.matchLabels // {}) | to_entries | sort_by(.key) | map(.key + "=" + .value) | join(",")' <<<"$m")
    mexist=$(yq -r '(.spec.selector.matchExpressions // []) | map(.key) | join(",")' <<<"$m")
    msel=$(printf '%s\n' "$mlabels" "$mexist" | grep -v '^$' | paste -sd, - || true)
    [[ $msel == "$psel" ]] || fail "mon_17: $job selects '$psel', its monitor '$msel'"
    [[ $(yq -r '(.spec.podMetricsEndpoints // .spec.endpoints)[0].port' <<<"$m") == "$pport" ]] \
      || fail "mon_17: $job scrapes port '$pport', its monitor another"
    [[ $(yq -r '(.spec.podMetricsEndpoints // .spec.endpoints)[0].path' <<<"$m") == "$(yq -r '.metrics_path' <<<"$j")" ]] \
      || fail "mon_17: $job path differs from its monitor"
    [[ $(yq -r '(.spec.podMetricsEndpoints // .spec.endpoints)[0].interval' <<<"$m") == "$pint" ]] \
      || fail "mon_17: $job interval differs from its monitor"
    mrel=$(yq -r '((.spec.podMetricsEndpoints // .spec.endpoints)[0].relabelings // []) | map(select(.targetLabel != "namespace" and .targetLabel != "pod") | ((.sourceLabels // []) | join(",")) + "|" + .targetLabel + "|" + (.replacement // "")) | join(";")' <<<"$m")
    [[ $mrel == "$prel" ]] || fail "mon_17: $job relabels '$prel', its monitor '$mrel'"
    echo "mon_17: $job has the selector, port, path, interval and target labels of its monitor"
  done
}

# The five jobs with every monitor on; the valkey job only with valkey.metrics; the namespaces of each job.
render --set monitoring.prometheus.enabled=true --set metrics.serviceMonitor.enabled=true \
  --set metrics.podMonitor.enabled=true --set valkey.metrics.enabled=true > "$tmp/prom.yaml"
mon_17 "$tmp/prom.yaml" "mimic-controller mimic-sidecar mimic-load mimic-gateway mimic-valkey" yes

render --set monitoring.prometheus.enabled=true --set metrics.serviceMonitor.enabled=true \
  --set metrics.podMonitor.enabled=true > "$tmp/prom-novalkey.yaml"
mon_17 "$tmp/prom-novalkey.yaml" "mimic-controller mimic-sidecar mimic-load mimic-gateway" yes
[[ $(yq 'select(.kind == "PodMonitor" and .metadata.name == "mimic-valkey")' "$tmp/prom-novalkey.yaml") == "" ]] \
  || fail "mon_17: the Valkey PodMonitor is rendered without valkey.metrics.enabled"

render --set monitoring.prometheus.enabled=true > "$tmp/prom-only.yaml"
mon_17 "$tmp/prom-only.yaml" "mimic-controller mimic-sidecar mimic-load mimic-gateway" no

# #978: matchLabels is unsupported by PodMonitor NamespaceSelector; any: true + matchNames fails render.
if render --set metrics.podMonitor.enabled=true --set 'metrics.podMonitor.namespaceSelector.matchNames[0]=demo' > /dev/null 2>&1; then
  fail "mon_01: namespaceSelector combining any: true and matchNames should fail"
fi
if render --set metrics.podMonitor.enabled=true --set 'metrics.podMonitor.namespaceSelector.matchLabels.env=dev' > /dev/null 2>&1; then
  fail "mon_01: namespaceSelector with matchLabels (any: true) should fail"
fi
if render --set metrics.podMonitor.enabled=true --set metrics.podMonitor.namespaceSelector.any=false \
  --set 'metrics.podMonitor.namespaceSelector.matchLabels.env=dev' > /dev/null 2>&1; then
  fail "mon_01: namespaceSelector with matchLabels (any: false) should fail"
fi
render --set metrics.podMonitor.enabled=true --set metrics.podMonitor.namespaceSelector.any=false \
  --set 'metrics.podMonitor.namespaceSelector.matchNames[0]=demo' > "$tmp/pm-narrow.yaml"
[[ $(yq 'select(.kind == "PodMonitor" and .metadata.name == "mimic-sidecar") | .spec.namespaceSelector.any' "$tmp/pm-narrow.yaml") != "true" ]] \
  || fail "mon_01: narrowed PodMonitor still sets any: true"
[[ $(yq -r 'select(.kind == "PodMonitor" and .metadata.name == "mimic-sidecar") | .spec.namespaceSelector.matchNames[0]' "$tmp/pm-narrow.yaml") == "demo" ]] \
  || fail "mon_01: narrowed PodMonitor missing matchNames demo"
echo "mon_01: invalid/contradictory podMonitor.namespaceSelector fails (#978)"

# #980: custom labels and annotations propagate to ServiceMonitor and all PodMonitors.
render --set metrics.serviceMonitor.enabled=true --set metrics.podMonitor.enabled=true --set valkey.metrics.enabled=true \
  --set metrics.serviceMonitor.labels.release=kube-prometheus-stack \
  --set metrics.serviceMonitor.annotations.team=platform \
  --set metrics.podMonitor.labels.release=kube-prometheus-stack \
  --set metrics.podMonitor.annotations.team=platform > "$tmp/mon-meta.yaml"
[[ $(yq -r 'select(.kind == "ServiceMonitor" and .metadata.name == "mimic-controller") | .metadata.labels.release' "$tmp/mon-meta.yaml") == "kube-prometheus-stack" ]] \
  || fail "mon_01: ServiceMonitor missing custom label"
[[ $(yq -r 'select(.kind == "ServiceMonitor" and .metadata.name == "mimic-controller") | .metadata.annotations.team' "$tmp/mon-meta.yaml") == "platform" ]] \
  || fail "mon_01: ServiceMonitor missing custom annotation"
for pm_name in mimic-sidecar mimic-load mimic-gateway mimic-valkey; do
  [[ $(yq -r "select(.kind == \"PodMonitor\" and .metadata.name == \"$pm_name\") | .metadata.labels.release" "$tmp/mon-meta.yaml") == "kube-prometheus-stack" ]] \
    || fail "mon_01: PodMonitor $pm_name missing custom label"
  [[ $(yq -r "select(.kind == \"PodMonitor\" and .metadata.name == \"$pm_name\") | .metadata.annotations.team" "$tmp/mon-meta.yaml") == "platform" ]] \
    || fail "mon_01: PodMonitor $pm_name missing custom annotation"
done
echo "mon_01: custom labels and annotations propagate to ServiceMonitor and PodMonitors (#980)"

# #981: mimic-gateway selects mimic.platform.io/gateway (not mimic.platform.io/deployment).
gw_expr=$(yq -r 'select(.kind == "PodMonitor" and .metadata.name == "mimic-gateway") | .spec.selector.matchExpressions[0].key' "$tmp/mon-meta.yaml")
[[ $gw_expr == "mimic.platform.io/gateway" ]] || fail "mon_17: mimic-gateway PodMonitor selector is '$gw_expr'"
echo "mon_17: mimic-gateway PodMonitor selects mimic.platform.io/gateway (#981)"

# Namespaces (§10.7): the controller job is the release namespace; the pod jobs are every namespace (no names key)
# unless monitoring.prometheus.namespaces is set, then those namespaces and the release namespace.
prom_cfg() {
  yq 'select(.kind == "ConfigMap" and .metadata.name == "mimic-prometheus") | .data["prometheus.yml"]' "$1"
}
job_names() { # job_names <render> <job>: the namespaces names of one job, comma-joined ("" when all)
  yq ".scrape_configs[] | select(.job_name == \"$2\") | .kubernetes_sd_configs[0].namespaces.names // [] | join(\",\")" <<<"$(prom_cfg "$1")"
}
[[ $(job_names "$tmp/prom-only.yaml" mimic-controller) == mimic-system ]] \
  || fail "mon_17: the controller job is not in the release namespace only"
[[ -z $(job_names "$tmp/prom-only.yaml" mimic-sidecar) ]] || fail "mon_17: the sidecar job is not in every namespace"
[[ -z $(job_names "$tmp/prom-only.yaml" mimic-gateway) ]] || fail "mon_17: the gateway job is not in every namespace"
render --set monitoring.prometheus.enabled=true --set 'monitoring.prometheus.namespaces[0]=apps' > "$tmp/prom-ns.yaml"
[[ $(job_names "$tmp/prom-ns.yaml" mimic-sidecar) == "apps,mimic-system" ]] \
  || fail "mon_17: the sidecar job does not select the listed namespaces and the release namespace"
[[ $(job_names "$tmp/prom-ns.yaml" mimic-load) == "apps,mimic-system" ]] \
  || fail "mon_17: the load job does not select the listed namespaces and the release namespace"
[[ $(job_names "$tmp/prom-ns.yaml" mimic-gateway) == "apps,mimic-system" ]] \
  || fail "mon_17: the gateway job does not select the listed namespaces and the release namespace"
[[ $(job_names "$tmp/prom-ns.yaml" mimic-controller) == mimic-system ]] \
  || fail "mon_17: the controller job leaves the release namespace"
echo "mon_17: the scrape jobs and the monitors agree, and the namespaces follow monitoring.prometheus.namespaces"

# MON-16 (#379): the Prometheus Deployment, its Service and the arguments of §10.7; the security context and the volumes.
render --set monitoring.prometheus.enabled=true --set metrics.podMonitor.enabled=true > "$tmp/prom-deploy.yaml"
prom_dep=$(yq 'select(.kind == "Deployment" and .metadata.name == "mimic-prometheus")' "$tmp/prom-deploy.yaml")
[[ -n $prom_dep ]] || fail "mon_16: no Deployment mimic-prometheus"
ctr=$(yq '.spec.template.spec.containers[0]' <<<"$prom_dep")
pod_sc=$(yq '.spec.template.spec.securityContext' <<<"$prom_dep")
[[ $(yq -r '.spec.replicas' <<<"$prom_dep") == 1 ]] || fail "mon_16: the Deployment has not 1 replica"
[[ $(yq -r '.spec.strategy.type' <<<"$prom_dep") == Recreate ]] || fail "mon_16: the strategy is not Recreate"
[[ $(yq -r '.image' <<<"$ctr") == quay.io/prometheus/prometheus:v3.17.0@sha256:* ]] || fail "mon_16: the image is not the pinned Prometheus"
[[ $(yq -r '.args | join(" ")' <<<"$ctr") == "--config.file=/etc/prometheus/prometheus.yml --storage.tsdb.path=/prometheus --storage.tsdb.retention.time=24h --storage.tsdb.retention.size=800MB --web.listen-address=:9090 --log.format=json --query.timeout=15s --query.max-samples=5000000 --query.max-concurrency=4" ]] \
  || fail "mon_16: the Prometheus arguments are not those of §10.7: $(yq -r '.args | join(" ")' <<<"$ctr")"
grep -qE 'enable-admin-api|enable-lifecycle|remote-write|otlp' <<<"$ctr" && fail "mon_16: an admin, lifecycle, remote-write or OTLP flag is set"
cs() { yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-prometheus") | .spec.template.metadata.annotations["checksum/config"]' "$1"; }
render --set monitoring.prometheus.enabled=true --set metrics.podMonitor.enabled=true \
  --set metrics.podMonitor.interval=45s > "$tmp/prom-45s.yaml"
[[ -n $(cs "$tmp/prom-deploy.yaml") && $(cs "$tmp/prom-deploy.yaml") != "$(cs "$tmp/prom-45s.yaml")" ]] \
  || fail "mon_16: the checksum annotation does not change with metrics.podMonitor.interval"
[[ $(yq -r '.runAsUser' <<<"$pod_sc") == 65534 && $(yq -r '.runAsGroup' <<<"$pod_sc") == 65534 \
  && $(yq -r '.runAsNonRoot' <<<"$pod_sc") == true && $(yq -r '.seccompProfile.type' <<<"$pod_sc") == RuntimeDefault ]] \
  || fail "mon_16: the pod security context is not UID 65534, non-root, RuntimeDefault"
[[ $(yq -r '.securityContext.runAsUser' <<<"$ctr") == 65534 && $(yq -r '.securityContext.readOnlyRootFilesystem' <<<"$ctr") == true \
  && $(yq -r '.securityContext.allowPrivilegeEscalation' <<<"$ctr") == false \
  && $(yq -r '.securityContext.capabilities.drop | join(",")' <<<"$ctr") == ALL \
  && $(yq -r '.securityContext.seccompProfile.type' <<<"$ctr") == RuntimeDefault ]] \
  || fail "mon_16: the container security context is not restricted"
[[ $(yq -r '.resources.requests.cpu' <<<"$ctr") == 100m && $(yq -r '.resources.requests.memory' <<<"$ctr") == 256Mi \
  && $(yq -r '.resources.limits.memory' <<<"$ctr") == 512Mi ]] || fail "mon_16: the Prometheus resources are not those of the values"
[[ $(yq -r '.readinessProbe.httpGet.path' <<<"$ctr") == /-/ready && $(yq -r '.livenessProbe.httpGet.path' <<<"$ctr") == /-/healthy ]] \
  || fail "mon_16: the probes are not /-/ready and /-/healthy"
[[ $(yq -r '.volumeMounts[] | select(.name == "config") | .mountPath + " " + (.readOnly | tostring)' <<<"$ctr") == "/etc/prometheus true" ]] \
  || fail "mon_16: the configuration is not mounted read-only at /etc/prometheus"
[[ $(yq -r '.volumeMounts[] | select(.name == "data") | .mountPath' <<<"$ctr") == /prometheus ]] || fail "mon_16: the TSDB is not mounted at /prometheus"
[[ $(yq -r '.spec.template.spec.volumes[] | select(.name == "data") | .emptyDir.sizeLimit' <<<"$prom_dep") == 1Gi ]] \
  || fail "mon_16: the TSDB emptyDir has not sizeLimit 1Gi"
[[ $(yq -r '.spec.template.spec.volumes[] | select(.name == "config") | .configMap.name' <<<"$prom_dep") == mimic-prometheus ]] \
  || fail "mon_16: the configuration volume is not the ConfigMap mimic-prometheus"
prom_svc=$(yq 'select(.kind == "Service" and .metadata.name == "mimic-prometheus")' "$tmp/prom-deploy.yaml")
[[ $(yq -r '.spec.type' <<<"$prom_svc") == ClusterIP && $(yq -r '.spec.ports | length' <<<"$prom_svc") == 1 \
  && $(yq -r '.spec.ports[0].port' <<<"$prom_svc") == 9090 ]] || fail "mon_16: the Service is not ClusterIP on 9090 only"
echo "mon_16: the Prometheus Deployment has the arguments, the security context, the resources and the volumes of §10.7"

# MON-18 (#379, Prometheus part): list and watch on pods only, in a ClusterRole when namespaces is empty.
cr=$(yq 'select(.kind == "ClusterRole" and .metadata.name == "mimic-prometheus")' "$tmp/prom-deploy.yaml")
[[ -n $cr ]] || fail "mon_18: no ClusterRole mimic-prometheus"
[[ $(yq -r '.rules | length' <<<"$cr") == 1 ]] || fail "mon_18: the ClusterRole has more than one rule"
[[ $(yq -r '.rules[0] | [(.apiGroups | join(",")), (.resources | join(",")), (.verbs | join(","))] | join("|")' <<<"$cr") == "|pods|list,watch" ]] \
  || fail "mon_18: the ClusterRole is not list and watch on pods"
crb=$(yq 'select(.kind == "ClusterRoleBinding" and .metadata.name == "mimic-prometheus")' "$tmp/prom-deploy.yaml")
[[ $(yq -r '.roleRef.name' <<<"$crb") == mimic-prometheus && $(yq -r '.subjects[0].name' <<<"$crb") == mimic-prometheus \
  && $(yq -r '.subjects[0].namespace' <<<"$crb") == mimic-system ]] || fail "mon_18: the ClusterRoleBinding does not bind the ServiceAccount"
[[ -z $(yq 'select(.kind == "Role" and .metadata.name == "mimic-prometheus")' "$tmp/prom-deploy.yaml") ]] \
  || fail "mon_18: a Role mimic-prometheus is rendered with namespaces empty"

# With namespaces: a Role and a RoleBinding in each listed namespace and in the release namespace, each once.
render --set monitoring.prometheus.enabled=true --set 'monitoring.prometheus.namespaces[0]=apps' \
  --set 'monitoring.prometheus.namespaces[1]=mimic-system' > "$tmp/prom-rbac-ns.yaml"
[[ -z $(yq 'select(.kind == "ClusterRole" and .metadata.name == "mimic-prometheus")' "$tmp/prom-rbac-ns.yaml") ]] \
  || fail "mon_18: a ClusterRole is rendered with namespaces set"
roles=$(yq 'select(.kind == "Role" and .metadata.name == "mimic-prometheus") | .metadata.namespace' "$tmp/prom-rbac-ns.yaml" | grep -v -e "^---$" -e "^$" | tr "\n" " ")
rbs=$(yq 'select(.kind == "RoleBinding" and .metadata.name == "mimic-prometheus") | .metadata.namespace' "$tmp/prom-rbac-ns.yaml" | grep -v -e "^---$" -e "^$" | tr "\n" " ")
[[ $roles == "apps mimic-system " && $rbs == "apps mimic-system " ]] \
  || fail "mon_18: the Roles are '$roles' and the RoleBindings '$rbs', expected apps and mimic-system once each"
[[ $(yq -r 'select(.kind == "Role" and .metadata.name == "mimic-prometheus") | [(.rules | length), (.rules[0].resources | join(",")), (.rules[0].verbs | join(","))] | join("|")' "$tmp/prom-rbac-ns.yaml" | grep -v -e "^---$" -e "^$" | sort -u) == "1|pods|list,watch" ]] \
  || fail "mon_18: a namespaced Role is not the single rule list and watch on pods"
[[ $(yq -r 'select(.kind == "RoleBinding" and .metadata.name == "mimic-prometheus") | .subjects[0].namespace + "/" + .subjects[0].name' "$tmp/prom-rbac-ns.yaml" | grep -v -e "^---$" -e "^$" | sort -u) == "mimic-system/mimic-prometheus" ]] \
  || fail "mon_18: a RoleBinding does not bind the ServiceAccount of the release"
echo "mon_18: the Prometheus RBAC is list and watch on pods, cluster-wide or in the listed namespaces"

# MON-18, all: no monitoring object of the render names secrets, nodes, a subresource, a wildcard or a write verb.
for f in "$tmp/prom-deploy.yaml" "$tmp/prom-rbac-ns.yaml"; do
  rules=$(yq 'select((.kind == "ClusterRole" or .kind == "Role") and (.metadata.name == "mimic-prometheus")) | .rules' "$f")
  if grep -qE 'secrets|nodes|/|\*|create|update|patch|delete|escalate|bind|impersonate|get' <<<"$rules"; then
    fail "mon_18: a Prometheus rule names secrets, nodes, a subresource, a wildcard or a verb other than list and watch"
  fi
done
echo "mon_18: no Prometheus rule names secrets, nodes, a subresource or a verb other than list and watch"

# MON-20 (#379, Prometheus part): the NetworkPolicy of the bundled Prometheus. No ingress until Grafana is rendered;
# egress exactly to 15100, 8081, 9121 (with valkey.metrics) and 443 and 6443; no DNS.
render --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=false --set valkey.metrics.enabled=true > "$tmp/np-prom.yaml"
npp=$(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/np-prom.yaml")
[[ -n $npp ]] || fail "mon_20: no NetworkPolicy mimic-prometheus"
[[ $(yq -r '.spec.policyTypes | join(",")' <<<"$npp") == Ingress,Egress ]] || fail "mon_20: the policy types are not Ingress and Egress"
[[ $(yq -r '.spec.podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$npp") == mimic-prometheus ]] \
  || fail "mon_20: the policy does not select the Prometheus pods"
[[ $(yq -r '.spec.ingress | length' <<<"$npp") == 0 ]] || fail "mon_20: the Prometheus policy admits ingress before Grafana is rendered"
[[ $(yq -r '[.spec.egress[].ports[].port] | join(",")' <<<"$npp") == "15100,8081,9121,443,6443" ]] \
  || fail "mon_20: the Prometheus egress ports are not 15100, 8081, 9121, 443 and 6443: $(yq -r '[.spec.egress[].ports[].port] | join(",")' <<<"$npp")"
[[ $(yq -r '.spec.egress[0].to[0].namespaceSelector | tojson' <<<"$npp") == "{}" ]] \
  || fail "mon_20: the 15100 egress is not to every namespace"
[[ $(yq -r '.spec.egress[1].to[0].podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$npp") == mimic-controller ]] \
  || fail "mon_20: the 8081 egress is not to the controller pods"
[[ $(yq -r '.spec.egress[2].to[0].podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$npp") == mimic-valkey ]] \
  || fail "mon_20: the 9121 egress is not to the Valkey pods"
[[ $(yq -r '.spec.egress[3].to | tojson' <<<"$npp") == null ]] || fail "mon_20: the API server egress has a peer with no apiServerCIDR"
grep -qE 'secrets|nodes/' <<<"$npp" && fail "mon_20: the Prometheus policy names secrets or nodes/*"

render --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=false > "$tmp/np-prom-novalkey.yaml"
[[ $(yq -r '[.spec.egress[].ports[].port] | join(",")' <(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/np-prom-novalkey.yaml")) == "15100,8081,443,6443" ]] \
  || fail "mon_20: the Valkey egress is present without valkey.metrics.enabled"

render --set monitoring.prometheus.enabled=true --set networkPolicy.apiServerCIDR=10.96.0.0/16 \
  --set 'monitoring.prometheus.namespaces[0]=apps' > "$tmp/np-prom-cidr.yaml"
npc=$(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/np-prom-cidr.yaml")
[[ $(yq -r '.spec.egress[-1].to[0].ipBlock.cidr' <<<"$npc") == 10.96.0.0/16 ]] \
  || fail "mon_20: networkPolicy.apiServerCIDR is not the API server peer"
[[ $(yq -r '.spec.egress[0].to[] | .namespaceSelector.matchLabels["kubernetes.io/metadata.name"]' <<<"$npc" | sort | paste -sd, -) == "apps,mimic-system" ]] \
  || fail "mon_20: the 15100 egress does not follow monitoring.prometheus.namespaces"

render --set monitoring.prometheus.enabled=true --set networkPolicy.enabled=false > "$tmp/np-off.yaml"
[[ -z $(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/np-off.yaml") ]] \
  || fail "mon_20: the Prometheus policy is rendered with networkPolicy.enabled false"
echo "mon_20: the Prometheus NetworkPolicy admits nothing in, and egresses to the scrape, controller, exporter and API server only"

# MON-20 (loadTest.metricsFrom): the bundled Prometheus falls back to the namespace peer as the PodMonitor does; a set value wins.
render --set loadTest.enabled=true --set image.digest="$digest" --set monitoring.prometheus.enabled=true > "$tmp/load-prom.yaml"
expr=$(load_expression "$tmp/load-prom.yaml")
grep -qF '[{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"mimic-system"}}}]' <<<"$expr" \
  || fail "mon_20: loadTest.metricsFrom does not fall back to the release namespace with monitoring.prometheus.enabled"
render --set loadTest.enabled=true --set image.digest="$digest" --set monitoring.prometheus.enabled=true \
  --set 'loadTest.metricsFrom[0].podSelector.matchLabels.app=scrape' > "$tmp/load-prom-set.yaml"
expr=$(load_expression "$tmp/load-prom-set.yaml")
grep -qF 'variables.ingress[0].from == [{"podSelector":{"matchLabels":{"app":"scrape"}}}]' <<<"$expr" \
  || fail "mon_20: a set loadTest.metricsFrom does not win over the Prometheus fallback"
echo "mon_20: loadTest.metricsFrom falls back to the release namespace with the bundled Prometheus, and a set value wins"

# MON-19 (#379): the bundled Grafana: a Deployment of the grafana and dashboards containers, the admin Secret as a file in
# grafana only, grafana.ini and the provisioning, the dashboards sidecar without credentials, and a ClusterIP Service.
# Rendered without monitoring.grafana.existingSecret so the generated 32-character Secret is tested.
helm template mimic "$chart" -n mimic-system --set valkey.existingSecret=golden --set monitoring.grafana.enabled=true --set monitoring.prometheus.enabled=true > "$tmp/grafana.yaml"
gdep=$(yq 'select(.kind == "Deployment" and .metadata.name == "mimic-grafana")' "$tmp/grafana.yaml")
[[ -n $gdep ]] || fail "mon_19: no Deployment mimic-grafana"
[[ $(yq -r '.spec.replicas' <<<"$gdep") == 1 && $(yq -r '.spec.strategy.type' <<<"$gdep") == Recreate ]] \
  || fail "mon_19: the Grafana Deployment is not 1 replica with strategy Recreate"
[[ $(yq -r '.spec.template.spec.containers[].name' <<<"$gdep" | paste -sd, -) == grafana,dashboards ]] \
  || fail "mon_19: the containers are not grafana and dashboards"
[[ $(yq -r '.spec.template.spec.initContainers' <<<"$gdep") == null ]] || fail "mon_19: the Grafana pod has an init container"
[[ $(yq -r '.spec.template.spec.automountServiceAccountToken' <<<"$gdep") == false ]] || fail "mon_19: the token is automounted"
gctr=$(yq '.spec.template.spec.containers[] | select(.name == "grafana")' <<<"$gdep")
dctr=$(yq '.spec.template.spec.containers[] | select(.name == "dashboards")' <<<"$gdep")
[[ $(yq -r '.image' <<<"$gctr") == docker.io/grafana/grafana:13.3.3-distroless@sha256:* ]] || fail "mon_19: the grafana image is not the pinned one"
[[ $(yq -r '.image' <<<"$dctr") == quay.io/kiwigrid/k8s-sidecar:2.14.3@sha256:* ]] || fail "mon_19: the sidecar image is not the pinned one"
tmpvol=$(yq -r '.volumeMounts[] | select(.mountPath == "/tmp") | .name' <<<"$gctr")
[[ -n $tmpvol && $(yq -r ".spec.template.spec.volumes[] | select(.name == \"$tmpvol\") | .emptyDir.medium" <<<"$gdep") == Memory ]] \
  || fail "mon_19: grafana has no memory emptyDir on /tmp (its backend plugins need it on the read-only root)"
[[ $(yq -r ".spec.template.spec.volumes[] | select(.name == \"$tmpvol\") | .emptyDir.sizeLimit" <<<"$gdep") == 16Mi ]] \
  || fail "mon_19: the /tmp emptyDir of grafana has not sizeLimit 16Mi (§10.7)"
[[ $(yq -r '.spec.template.spec.containers[] | select(.volumeMounts[]?.name == "kube-api-access") | .name' <<<"$gdep") == dashboards ]] \
  || fail "mon_19: the projected token is not mounted in dashboards only"
[[ $(yq -r '.spec.template.spec.volumes[] | select(.name == "kube-api-access") | .projected.sources[0] | has("serviceAccountToken")' <<<"$gdep") == true ]] \
  || fail "mon_19: the projected volume has no service account token"
for c in gctr dctr; do
  ctr_var=${!c}
  [[ $(yq -r '.securityContext.runAsNonRoot' <<<"$ctr_var") == true && $(yq -r '.securityContext.readOnlyRootFilesystem' <<<"$ctr_var") == true \
    && $(yq -r '.securityContext.allowPrivilegeEscalation' <<<"$ctr_var") == false \
    && $(yq -r '.securityContext.capabilities.drop | join(",")' <<<"$ctr_var") == ALL \
    && $(yq -r '.securityContext.seccompProfile.type' <<<"$ctr_var") == RuntimeDefault ]] \
    || fail "mon_19: a Grafana container is not restricted ($c)"
done
[[ $(yq -r '.securityContext.runAsUser' <<<"$gctr") == 472 ]] || fail "mon_19: grafana is not UID 472"
[[ $(yq -r '.securityContext.runAsUser' <<<"$dctr") == 65534 ]] || fail "mon_19: dashboards is not UID 65534"
[[ $(yq -r '.resources.requests.cpu + " " + .resources.limits.memory' <<<"$gctr") == "50m 384Mi" ]] \
  || fail "mon_19: the grafana resources are not those of the values"

# The admin password: a Secret of 32 alphanumeric characters, a file in grafana only, no env value, in no other object.
sec=$(yq 'select(.kind == "Secret" and .metadata.name == "mimic-grafana-admin")' "$tmp/grafana.yaml")
[[ -n $sec ]] || fail "mon_19: no Secret mimic-grafana-admin"
pw=$(yq -r '.data["admin-password"] | @base64d' <<<"$sec")
[[ $pw =~ ^[A-Za-z0-9]{32}$ ]] || fail "mon_19: the admin password is not 32 alphanumeric characters"
b64=$(yq -r '.data["admin-password"]' <<<"$sec")
[[ $(grep -cF -- "$b64" "$tmp/grafana.yaml") == 1 ]] || fail "mon_19: the admin password is in another object"
! grep -qF -- "$pw" "$tmp/grafana.yaml" || fail "mon_19: the admin password is in plain text in the render"
# The password reaches Grafana through grafana.ini (security.admin_password = $__file{...}), not through an env:
# the GF_SECURITY_ADMIN_PASSWORD__FILE form leaves the default admin on "admin" (reproduced with grafana 13.2.4).
[[ $(yq -r '.env // [] | length' <<<"$gctr") == 0 ]] || fail "mon_19: the grafana container has an env"
[[ $(yq -r '.env[].name' <<<"$dctr" | grep -c PASSWORD || true) == 0 ]] || fail "mon_19: the sidecar has a password env"
[[ $(yq -r '.resources.limits.memory' <<<"$dctr") == 128Mi ]] \
  || fail "mon_19: the dashboards memory limit is not that of the values (128Mi, the sidecar needs about 90Mi)"
[[ $(yq -r '[.volumeMounts[].name] | join(",")' <<<"$gctr") == "admin,grafana-ini,provisioning-datasources,provisioning-dashboards,data,tmp,dashboard-files" ]] \
  || fail "mon_19: the grafana mounts are not those of the spec"
grep -q 'secretKeyRef' <<<"$gdep" && fail "mon_19: an env reads a Secret key"
[[ $(yq -r '.spec.template.spec.volumes[] | select(.name == "admin") | .secret.secretName' <<<"$gdep") == mimic-grafana-admin ]] \
  || fail "mon_19: the admin volume is not the Secret"

# grafana.ini and the provisioning (§10.7).
ini=$(yq -r 'select(.kind == "ConfigMap" and .metadata.name == "mimic-grafana") | .data["grafana.ini"]' "$tmp/grafana.yaml")
disabled=$(sed -n 's/^disable_plugins = //p' <<<"$ini")
[[ -n $disabled ]] && ! tr ',' '\n' <<<"$disabled" | grep -qx prometheus \
  || fail "mon_19: grafana.ini does not disable the unused datasource plugins, or disables prometheus"
# #407: the legacy postgres plugin ID is disabled as well (grafana-postgresql-datasource is the current one).
tr ',' '\n' <<<"$disabled" | grep -qx postgres || fail "mon_19: plugins.disable_plugins does not list the legacy postgres plugin"
for line in "reporting_enabled = false" "check_for_updates = false" "check_for_plugin_updates = false" \
  "news_feed_enabled = false" "preinstall_disabled = true" "enabled = false" "allow_sign_up = false" \
  "disable_gravatar = true" "mode = console" "format = json" "admin_user = admin"; do
  grep -qxF -- "$line" <<<"$ini" || fail "mon_19: grafana.ini lacks '$line'"
done
grep -qxF -- 'admin_password = $__file{/etc/grafana-admin/admin-password}' <<<"$ini" \
  || fail "mon_19: grafana.ini does not read the admin password from the Secret file"
prov=$(yq 'select(.kind == "ConfigMap" and .metadata.name == "mimic-grafana-provisioning")' "$tmp/grafana.yaml")
ds=$(yq -r '.data["datasources.yaml"]' <<<"$prov")
[[ $(yq -r '.datasources[0] | [.uid, .type, .url, (.editable | tostring)] | join(" ")' <<<"$ds") == "mimic-prometheus prometheus http://mimic-prometheus:9090 false" ]] \
  || fail "mon_19: the provisioned datasource is not the bundled Prometheus with uid mimic-prometheus"
dash=$(yq -r '.data["dashboards.yaml"]' <<<"$prov")
[[ $(yq -r '.providers[0] | [.type, .options.path, (.updateIntervalSeconds | tostring), (.allowUiUpdates | tostring)] | join(" ")' <<<"$dash") == "file /tmp/dashboards 30 false" ]] \
  || fail "mon_19: the dashboards provider is not a file provider on /tmp/dashboards, 30 s, no UI updates"
[[ $(yq -r '.spec.template.metadata.annotations["checksum/config"]' <<<"$gdep") != null ]] || fail "mon_19: no checksum annotation"

# The sidecar: the label, the value, the resource and the namespace; no REQ_URL, REQ_USERNAME or REQ_PASSWORD.
[[ $(yq -r '[.env[] | .name + "=" + (.value // "")] | join(" ")' <<<"$dctr") == "LABEL=grafana_dashboard LABEL_VALUE=1 RESOURCE=configmap NAMESPACE=mimic-system METHOD=WATCH FOLDER=/tmp/dashboards" ]] \
  || fail "mon_19: the sidecar environment is not the one of the spec"

# Service and objects: ClusterIP on 3000 only; no Ingress, HTTPRoute or PersistentVolumeClaim.
gsvc=$(yq 'select(.kind == "Service" and .metadata.name == "mimic-grafana")' "$tmp/grafana.yaml")
[[ $(yq -r '.spec.type' <<<"$gsvc") == ClusterIP && $(yq -r '.spec.ports | length' <<<"$gsvc") == 1 \
  && $(yq -r '.spec.ports[0].port' <<<"$gsvc") == 3000 ]] || fail "mon_19: the Grafana Service is not ClusterIP on 3000 only"
! grep -qE '^kind: (Ingress|HTTPRoute|PersistentVolumeClaim)$' "$tmp/grafana.yaml" || fail "mon_19: an Ingress, HTTPRoute or PVC is rendered"

# The checksum follows the provisioning (the bundled datasource URL).
render --set monitoring.grafana.enabled=true --set monitoring.prometheus.enabled=true \
  --set monitoring.grafana.datasourceUrl=http://other:9090 > "$tmp/grafana-url.yaml"
gcs() { yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-grafana") | .spec.template.metadata.annotations["checksum/config"]' "$1"; }
[[ $(gcs "$tmp/grafana.yaml") != "$(gcs "$tmp/grafana-url.yaml")" ]] || fail "mon_19: the checksum does not follow the datasource"
[[ $(yq -r '.spec.template.spec.securityContext.fsGroup' <<<"$gdep") == 472 \
  && $(yq -r '.spec.template.spec.securityContext.supplementalGroups | join(",")' <<<"$gdep") == 472 ]] \
  || fail "mon_19: the pod has no fsGroup 472 and supplementalGroups [472]"
echo "mon_19: the Grafana pod, its Secret, its configuration and its Service have the shape of §10.7"

# MON-18 (Grafana part): the sidecar's Role lists and watches ConfigMaps of the release namespace only, bound to its own
# ServiceAccount, and no other binding names that ServiceAccount.
grole=$(yq 'select(.kind == "Role" and .metadata.name == "mimic-grafana-dashboards")' "$tmp/grafana.yaml")
[[ $(yq -r '.rules | length' <<<"$grole") == 1 \
  && $(yq -r '.rules[0] | [(.apiGroups | join(",")), (.resources | join(",")), (.verbs | join(","))] | join("|")' <<<"$grole") == "|configmaps|get,list,watch" ]] \
  || fail "mon_18: the Grafana Role is not get, list and watch on configmaps"
grb=$(yq 'select(.kind == "RoleBinding" and .metadata.name == "mimic-grafana-dashboards")' "$tmp/grafana.yaml")
[[ $(yq -r '.roleRef.name' <<<"$grb") == mimic-grafana-dashboards && $(yq -r '.subjects[0].name' <<<"$grb") == mimic-grafana \
  && $(yq -r '.subjects[0].namespace' <<<"$grb") == mimic-system ]] || fail "mon_18: the Grafana RoleBinding does not bind its ServiceAccount"
bindings=$(yq -r 'select(.kind == "RoleBinding" or .kind == "ClusterRoleBinding") | .kind + " " + .metadata.name + " " + ([.subjects[]?.name] | join(","))' "$tmp/grafana.yaml" | grep -v '^$' || true)
[[ $(grep -c 'mimic-grafana$' <<<"$bindings") == 1 ]] && grep -q '^RoleBinding mimic-grafana-dashboards ' <<<"$bindings" \
  || fail "mon_18: another binding names the Grafana ServiceAccount"
! grep -qE 'secrets|nodes|\*' <<<"$(yq 'select(.kind == "Role" and .metadata.name == "mimic-grafana-dashboards") | .rules' "$tmp/grafana.yaml")" \
  || fail "mon_18: the Grafana Role names secrets, nodes or a wildcard"
echo "mon_18: the Grafana Role reads configmaps of the release namespace only, and no other binding names its ServiceAccount"

# MON-20 (#379, Grafana part): the Grafana NetworkPolicy, and the Prometheus ingress from the Grafana pods.
gnp=$(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-grafana")' "$tmp/grafana.yaml")
[[ -n $gnp ]] || fail "mon_20: no NetworkPolicy mimic-grafana"
[[ $(yq -r '.spec.policyTypes | join(",")' <<<"$gnp") == Ingress,Egress ]] || fail "mon_20: the Grafana policy types are not Ingress and Egress"
[[ $(yq -r '.spec.podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$gnp") == mimic-grafana ]] || fail "mon_20: the policy does not select the Grafana pods"
[[ $(yq -r '[.spec.ingress[].ports[].port] | join(",")' <<<"$gnp") == 3000 \
  && $(yq -r '.spec.ingress[0].from[0].namespaceSelector.matchLabels["kubernetes.io/metadata.name"]' <<<"$gnp") == mimic-system ]] \
  || fail "mon_20: the Grafana ingress is not TCP 3000 from the release namespace"
[[ $(yq -r '.spec.egress[0].to[0].podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$gnp") == mimic-prometheus \
  && $(yq -r '.spec.egress[0].ports[0].port' <<<"$gnp") == 9090 ]] || fail "mon_20: the Grafana egress is not 9090 to Prometheus"
[[ $(yq -r '.spec.egress[1].to[0].namespaceSelector.matchLabels["kubernetes.io/metadata.name"]' <<<"$gnp") == kube-system \
  && $(yq -r '.spec.egress[1].to[0].podSelector.matchLabels["k8s-app"]' <<<"$gnp") == kube-dns \
  && $(yq -r '[.spec.egress[1].ports[] | .port + "/" + .protocol] | join(",")' <<<"$gnp") == "53/UDP,53/TCP" ]] \
  || fail "mon_20: the Grafana DNS egress is not UDP and TCP 53 to loadTest.dnsSelector"
[[ $(yq -r '[.spec.egress[2].ports[].port] | join(",")' <<<"$gnp") == "443,6443" && $(yq -r '.spec.egress[2].to | tojson' <<<"$gnp") == null ]] \
  || fail "mon_20: the API server egress of Grafana is not 443 and 6443 with no peer"
[[ $(yq -r '.spec.egress | length' <<<"$gnp") == 3 ]] || fail "mon_20: the Grafana egress has rules beyond Prometheus, DNS and the API server"
grep -qE 'secrets|nodes/' <<<"$gnp" && fail "mon_20: the Grafana policy names secrets or nodes/*"

# The Prometheus ingress: 9090 from the Grafana pods only, and none without Grafana.
[[ $(yq -r '.spec.ingress[0].from[0].podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/grafana.yaml")") == mimic-grafana ]] \
  || fail "mon_20: the Prometheus ingress is not from the Grafana pods"
[[ $(yq -r '[.spec.ingress[].ports[].port] | join(",")' <<<"$(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/grafana.yaml")") == 9090 ]] \
  || fail "mon_20: the Prometheus ingress is not TCP 9090"
render --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=false --set networkPolicy.enabled=true > "$tmp/np-prom-nog.yaml"
[[ $(yq -r '.spec.ingress | length' <<<"$(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$tmp/np-prom-nog.yaml")") == 0 ]] \
  || fail "mon_20: the Prometheus policy admits ingress without Grafana"
render --set monitoring.grafana.enabled=true --set networkPolicy.enabled=false > "$tmp/np-grafana-off.yaml"
[[ -z $(yq 'select(.kind == "NetworkPolicy" and (.metadata.name == "mimic-grafana" or .metadata.name == "mimic-prometheus"))' "$tmp/np-grafana-off.yaml") ]] \
  || fail "mon_20: a monitoring NetworkPolicy is rendered with networkPolicy.enabled false"
echo "mon_20: the Grafana NetworkPolicy admits 3000 from the release namespace, and Prometheus admits 9090 from Grafana only"

# ADM-67: monitoring.prometheus.queryFrom adds one ingress rule, after the Grafana rule; empty changes nothing.
qf=(--set 'monitoring.prometheus.queryFrom[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name=keda'
  --set 'monitoring.prometheus.queryFrom[0].podSelector.matchLabels.app=keda-operator'
  --set 'monitoring.prometheus.queryFrom[1].ipBlock.cidr=10.30.0.0/16')
pnp() { yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-prometheus")' "$1"; }
render --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=false "${qf[@]}" > "$tmp/qf-nog.yaml"
render --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=true "${qf[@]}" > "$tmp/qf-g.yaml"
for f in qf-nog qf-g; do
  np=$(pnp "$tmp/$f.yaml")
  n=$([[ $f == qf-g ]] && echo 1 || echo 0)
  [[ $(yq -r '.spec.ingress | length' <<<"$np") == $((n + 1)) ]] || fail "adm_67: $f: the ingress has not $((n + 1)) rule(s)"
  [[ $(yq -o json -I0 ".spec.ingress[$n].ports" <<<"$np") == '[{"port":9090,"protocol":"TCP"}]' ]] || fail "adm_67: $f: the queryFrom rule is not TCP 9090"
  [[ $(yq -o json -I0 ".spec.ingress[$n].from" <<<"$np") == '[{"namespaceSelector":{"matchLabels":{"kubernetes.io/metadata.name":"keda"}},"podSelector":{"matchLabels":{"app":"keda-operator"}}},{"ipBlock":{"cidr":"10.30.0.0/16"}}]' ]] \
    || fail "adm_67: $f: the queryFrom peers are not the two given, in order"
  [[ $(yq -r '[.spec.egress[].ports[].port] | join(",")' <<<"$np") == "15100,8081,443,6443" ]] || fail "adm_67: $f: the egress changed"
done
[[ $(yq -r '.spec.ingress[0].from[0].podSelector.matchLabels["app.kubernetes.io/name"]' <<<"$(pnp "$tmp/qf-g.yaml")") == mimic-grafana ]] \
  || fail "adm_67: the Grafana rule is not first"
render --set monitoring.prometheus.enabled=true --set networkPolicy.enabled=false "${qf[@]}" > "$tmp/qf-off.yaml"
render --set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false "${qf[@]}" > "$tmp/qf-noprom.yaml"
[[ -z $(pnp "$tmp/qf-off.yaml") && -z $(pnp "$tmp/qf-noprom.yaml") ]] || fail "adm_67: the Prometheus policy is rendered with networkPolicy off or Prometheus off"
# #979: Grafana enabled without bundled Prometheus and without datasourceUrl fails render.
if render --set monitoring.grafana.enabled=true --set monitoring.prometheus.enabled=false > /dev/null 2>&1; then
  fail "mon_19: grafana enabled without bundled prometheus or datasourceUrl should fail"
fi
render --set monitoring.grafana.enabled=true --set monitoring.prometheus.enabled=false \
  --set monitoring.grafana.datasourceUrl=http://ext-prom:9090 > "$tmp/grafana-ext-ok.yaml"
[[ -n $(yq 'select(.kind == "Deployment" and .metadata.name == "mimic-grafana")' "$tmp/grafana-ext-ok.yaml") ]] \
  || fail "mon_19: grafana with external datasourceUrl did not render"
echo "mon_19: grafana without bundled prometheus requires datasourceUrl (#979)"
render --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=false --set monitoring.prometheus.queryFrom=null > "$tmp/qf-null.yaml"
cmp -s <(pnp "$tmp/np-prom-novalkey.yaml") <(pnp "$tmp/qf-null.yaml") || fail "adm_67: an empty queryFrom changes the policy"
for g in true false; do
  helm lint --strict "$chart" --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=$g "${qf[@]}" >/dev/null \
    || fail "adm_67: helm lint --strict fails with grafana $g"
done
echo "adm_67: queryFrom adds one TCP 9090 ingress rule after Grafana's; empty, networkPolicy off and Prometheus off change nothing"

# MON-20 (#379, datasourceEgress): the rules of datasourceEgress are appended only with datasourceUrl set.
ext=(--set monitoring.grafana.enabled=true --set networkPolicy.enabled=true
  --set 'monitoring.grafana.datasourceEgress[0].to[0].ipBlock.cidr=10.20.0.0/16'
  --set 'monitoring.grafana.datasourceEgress[0].ports[0].port=9090'
  --set 'monitoring.grafana.datasourceEgress[0].ports[0].protocol=TCP')
render "${ext[@]}" --set monitoring.grafana.datasourceUrl=https://prom.example:9090 > "$tmp/ext-url.yaml"
render "${ext[@]}" > "$tmp/ext-nourl.yaml"
gegress() { yq -r 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-grafana") | .spec.egress | length' "$1"; }
[[ $(gegress "$tmp/ext-url.yaml") == 4 ]] || fail "mon_20: the datasourceEgress rule is not appended with datasourceUrl set"
[[ $(yq 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-grafana") | .spec.egress[3].to[0].ipBlock.cidr' "$tmp/ext-url.yaml") == 10.20.0.0/16 ]] \
  || fail "mon_20: the appended datasourceEgress rule is not the one given"
[[ $(gegress "$tmp/ext-nourl.yaml") == 3 ]] || fail "mon_20: datasourceEgress is rendered with datasourceUrl empty"
echo "mon_20: datasourceEgress is appended only with datasourceUrl set"

# MON-22: the dashboards of deploy/helm/mimic/dashboards hold the conventions, the metrics and the panels of §9.1.
python3 -I scripts/check-dashboards.py || fail "mon_22: scripts/check-dashboards.py"
python3 -I scripts/test_check_dashboards.py >/dev/null 2>&1 || fail "mon_22: scripts/test_check_dashboards.py"

# MON-23: one ConfigMap per dashboard file, with monitoring.dashboards.enabled or the bundled Grafana (default on), none with both off.
files=$(ls "$chart"/dashboards/*.json | wc -l)
isdash='select(.kind == "ConfigMap" and (.metadata.labels.grafana_dashboard // "") == "1")'
render --set monitoring.grafana.enabled=false > "$tmp/dash-off.yaml"
[[ -z $(yq "$isdash" "$tmp/dash-off.yaml") ]] || fail "mon_23: a dashboard ConfigMap is rendered with Grafana and dashboards off"
render --set monitoring.grafana.enabled=false --set monitoring.dashboards.enabled=true --set monitoring.dashboards.annotations.grafana_folder=Mimic > "$tmp/dash-on.yaml"
render --set monitoring.grafana.enabled=true > "$tmp/dash-grafana.yaml"
for f in dash-on dash-grafana; do
  [[ $(yq "$isdash | .metadata.name" "$tmp/$f.yaml" | grep -vc '^---$') == "$files" ]] || fail "mon_23: $f has not $files dashboard ConfigMaps"
  for json in "$chart"/dashboards/*.json; do
    base=$(basename "$json" .json)
    cm=$(yq "$isdash | select(.metadata.name == \"mimic-dashboard-$base\")" "$tmp/$f.yaml")
    [[ -n $cm ]] || fail "mon_23: $f has no ConfigMap mimic-dashboard-$base"
    [[ $(yq -r '.metadata.namespace' <<<"$cm") == mimic-system && $(yq -r '.metadata.labels["app.kubernetes.io/part-of"]' <<<"$cm") == mimic \
      && $(yq -r '.data | keys | join(",")' <<<"$cm") == "$base.json" ]] || fail "mon_23: $f, $base: namespace, labels or data key"
    cmp -s <(yq -r ".data[\"$base.json\"]" <<<"$cm") <(cat "$json"; echo) || fail "mon_23: $f, $base: the data differs from the file"
  done
done
# The annotations are on the dashboard ConfigMaps and on no other object; the two renders differ by them only.
[[ $(yq 'select(.metadata.annotations.grafana_folder == "Mimic") | .metadata.name' "$tmp/dash-on.yaml" | grep -vc '^---$') == "$files" \
  && $(yq "$isdash | select(.metadata.annotations.grafana_folder == \"Mimic\") | .metadata.name" "$tmp/dash-on.yaml" | grep -vc '^---$') == "$files" ]] \
  || fail "mon_23: monitoring.dashboards.annotations are not on the dashboard ConfigMaps only"
notdash='select(((.metadata.labels.grafana_dashboard // "") == "1") | not)'
cmp -s <(yq "$notdash" "$tmp/dash-on.yaml") <(yq "$notdash" "$tmp/dash-off.yaml") \
  || fail "mon_23: dashboards.enabled changes more than the dashboard ConfigMaps"
# A dashboard changed in a copy of the chart: the Grafana checksum does not move.
cp -r "$chart" "$tmp/chart-copy"
# A change inside the JSON (the title), not trailing whitespace: YAML block chomping drops a trailing blank line.
sed -i 's/"title": "Mimic \/ Controller"/"title": "Mimic \/ Controller changed"/' "$tmp/chart-copy/dashboards/mimic-controller.json"
grep -q 'Mimic / Controller changed' "$tmp/chart-copy/dashboards/mimic-controller.json" || fail "mon_23: the copy was not changed"
helm template mimic "$tmp/chart-copy" -n mimic-system --set valkey.existingSecret=golden --set monitoring.grafana.enabled=true > "$tmp/dash-copy.yaml"
[[ $(gcs "$tmp/dash-grafana.yaml") == "$(gcs "$tmp/dash-copy.yaml")" ]] || fail "mon_23: a dashboard change moves the Grafana checksum"
cmp -s <(yq "$isdash" "$tmp/dash-copy.yaml") <(yq "$isdash" "$tmp/dash-grafana.yaml") && fail "mon_23: the changed copy renders the same dashboard"
echo "mon_22, mon_23: the dashboards pass the checker and render as one ConfigMap per file"

# #438 (CHT, spec §12.18): the production overlay lints strictly; its render is Pod Security restricted, has requests and
# limits on every container, digests on every image and the shape of CHT-05; and the file holds no secret.
overlay=$chart/values-production.yaml
[[ -f $overlay ]] || fail "cht_01: $overlay does not exist"
lint production -f "$overlay"

helm template mimic "$chart" -n mimic-system --set valkey.existingSecret=golden -f "$overlay" > "$tmp/prod.yaml" \
  || fail "cht_02: the overlay does not render"
ha_01 "$tmp/prod.yaml" "the production overlay"
ha_15 "$tmp/prod.yaml" "the production overlay"
echo "ha_01: the 3 webhooks of the production overlay have failurePolicy Ignore and timeoutSeconds 2"
grep -q 'WITHOUT a sidecar' "$overlay" || fail "ha_01: the comment of networkPolicy.webhookFrom in the overlay does not say that the placeholder gives pods without a sidecar"
# docs: the rendered objects as one JSON array; pods: the pod specs of the Deployments and StatefulSets.
docs=$(render_docs "$tmp/prod.yaml")
pods=$(jq -c '[.[] | select(.kind == "Deployment" or .kind == "StatefulSet") | .spec.template.spec]' <<<"$docs")
# obj <kind> <name>: the rendered object, as JSON, or nothing.
obj() { jq -c --arg k "$1" --arg n "$2" '.[] | select(.kind == $k and .metadata.name == $n)' <<<"$docs"; }

# CHT-02, Pod Security restricted: no host namespace or hostPath; runAsNonRoot and seccomp RuntimeDefault on each
# container (its own setting, else the pod's); allowPrivilegeEscalation false, drop ALL, no added capability.
violations=$(pss_violations <<<"$pods")
[[ -z $violations ]] || fail "cht_02: Pod Security restricted: $(tr '\n' ';' <<<"$violations")"
echo "cht_02: every pod of the overlay render is Pod Security restricted"

# CHT-03: requests (cpu, memory) and a memory limit on every container and init container; a cpu limit on the
# controller, Valkey, exporter and the injected sidecar.
missing=$(jq -r '.[] | ((.containers // []) + (.initContainers // []))[]
  | select(.resources.requests.cpu == null or .resources.requests.memory == null or .resources.limits.memory == null) | .name' <<<"$pods")
[[ -z $missing ]] || fail "cht_03: containers without requests or a memory limit: $(tr '\n' ' ' <<<"$missing")"
nocpu=$(jq -r '.[] | (.containers // [])[] | select(.name == "controller" or .name == "valkey" or .name == "exporter")
  | select(.resources.limits.cpu == null) | .name' <<<"$pods")
[[ -z $nocpu ]] || fail "cht_03: no cpu limit on: $(tr '\n' ' ' <<<"$nocpu")"
sidecar=$(jq -r '.[] | select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[]
  | select(.name == "MIMIC_INJECT_SIDECAR_RESOURCES") | .value' <<<"$docs")
jq -e '.requests.cpu and .requests.memory and .limits.cpu and .limits.memory' <<<"$sidecar" >/dev/null \
  || fail "cht_03: MIMIC_INJECT_SIDECAR_RESOURCES lacks requests or limits: $sidecar"
init=$(jq -r '.[] | select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[]
  | select(.name == "MIMIC_INJECT_INIT_RESOURCES") | .value' <<<"$docs")
jq -e '.requests.cpu and .requests.memory and .limits.cpu and .limits.memory' <<<"$init" >/dev/null \
  || fail "cht_03: MIMIC_INJECT_INIT_RESOURCES lacks requests or limits: $init"
echo "cht_03: every container has requests and a memory limit; the controller, Valkey, exporter, sidecar and mimic-init have a cpu limit"

# CHT-04: every image of the render and the two MIMIC_INJECT_* images is repository@sha256:<64 hex>, and the overlay pins both.
digest_re='^sha256:[0-9a-f]{64}$'
[[ $(jq '[.. | objects | select(has("image"))] | length' <<<"$docs") -gt 0 ]] || fail "cht_04: the render has no image"
badimg=$(jq -r '.. | objects | select(has("image")) | .image | select(type == "string" and test("@sha256:[0-9a-f]{64}$") | not)' <<<"$docs")
[[ -z $badimg ]] || fail "cht_04: an image is not pinned by digest: $badimg"
badenv=$(jq -r '.. | objects | select(.name? == "MIMIC_INJECT_SIDECAR_IMAGE" or .name? == "MIMIC_INJECT_INIT_IMAGE") | .value
  | select(test("@sha256:[0-9a-f]{64}$") | not)' <<<"$docs")
[[ -z $badenv ]] || fail "cht_04: an injected image is not pinned by digest: $badenv"
[[ $(yq -r '.image.digest' "$overlay") =~ $digest_re && $(yq -r '.inject.initImage.digest' "$overlay") =~ $digest_re ]] \
  || fail "cht_04: the overlay does not pin image.digest and inject.initImage.digest"
echo "cht_04: every image of the overlay render is pinned by digest"

# CHT-05: the shape of the production install.
jq -e '.spec.replicas == 3' <<<"$(obj Deployment mimic-controller)" >/dev/null || fail "cht_05: the controller does not run 3 replicas"
spread=$(jq -c '.spec.template.spec.topologySpreadConstraints // []' <<<"$(obj Deployment mimic-controller)")
jq -e 'length == 2 and ([.[].topologyKey] | sort) == ["kubernetes.io/hostname", "topology.kubernetes.io/zone"]
  and all(.[]; .maxSkew == 1 and .whenUnsatisfiable == "ScheduleAnyway" and .labelSelector.matchLabels["app.kubernetes.io/name"] == "mimic-controller")' \
  <<<"$spread" >/dev/null || fail "cht_05: the controller topology spread is not zone and hostname, maxSkew 1, ScheduleAnyway: $spread"
jq -e '.spec.maxUnavailable == 1' <<<"$(obj PodDisruptionBudget mimic-controller)" >/dev/null \
  || fail "cht_05: the PodDisruptionBudget mimic-controller is not maxUnavailable 1"
jq -e '.spec.template.spec.priorityClassName == "mimic-critical"' <<<"$(obj Deployment mimic-controller)" >/dev/null \
  || fail "cht_05: the controller has no priorityClassName mimic-critical"
jq -e '.spec.template.spec.priorityClassName == "mimic-critical"' <<<"$(obj StatefulSet mimic-valkey)" >/dev/null \
  || fail "cht_05: Valkey has no priorityClassName mimic-critical"
[[ -n $(obj ServiceMonitor mimic-controller) ]] || fail "cht_05: no ServiceMonitor mimic-controller"
[[ -n $(obj PodMonitor mimic-sidecar) && -n $(obj PodMonitor mimic-valkey) ]] || fail "cht_05: no PodMonitor of the sidecar and of Valkey"
[[ -n $(obj StatefulSet mimic-valkey | jq -c '.spec.template.spec.containers[] | select(.name == "exporter")') ]] \
  || fail "cht_05: the Valkey exporter is not enabled"
bundled=$(jq -r '[.[] | .metadata.name? // empty | select(test("^mimic-(prometheus|grafana)"))] | join(" ")' <<<"$docs")
[[ -z $bundled ]] || fail "cht_05: a bundled monitoring object is rendered: $bundled"
[[ -z $(obj CustomResourceDefinition mimicloadtests.mimic.platform.io) ]] || fail "cht_05: the MimicLoadTest CRD is rendered with loadTest off"
[[ -z $(jq -c '.[] | select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-load-job")' <<<"$docs") ]] \
  || fail "cht_05: the load test admission policy is rendered with loadTest off"
jq -e '.spec.ingress[0].from | length == 1 and (.[0].ipBlock.cidr | type == "string")' \
  <<<"$(obj NetworkPolicy mimic-controller)" >/dev/null || fail "cht_05: networkPolicy.webhookFrom is not one ipBlock"
[[ $(jq -r '.[] | select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[] | select(.name == "MIMIC_LOG") | .value' <<<"$docs") == info ]] \
  || fail "cht_05: the controller MIMIC_LOG is not info"
[[ $(jq -r '.[] | select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[] | select(.name == "MIMIC_INJECT_SIDECAR_LOG") | .value' <<<"$docs") == info ]] \
  || fail "cht_05: MIMIC_INJECT_SIDECAR_LOG is not info"
[[ $(jq '[.[] | select(.kind == "StatefulSet" and .metadata.name == "mimic-valkey") | .spec.volumeClaimTemplates | length] | .[0]' <<<"$docs") == 1 ]] \
  || fail "cht_05: Valkey has no persistent volume claim"
echo "cht_05: 3 spread controllers with a PDB, priority class, monitors, no bundled monitoring, no load test, webhook narrowed"

# CHT-05 (#635): the overlay runs the Valkey of HA-13.
[[ $(yq -r '.valkey.ha.enabled' "$overlay") == true ]] || fail "cht_05: the overlay does not set valkey.ha.enabled"
echo "cht_05: the overlay sets valkey.ha.enabled"

# HA-13: valkey.ha.enabled renders 3 Valkey pods with a Sentinel each, a headless Service, a PodDisruptionBudget, the Sentinels
# in the controller and the NetworkPolicy of §7.3; the password is only in env (from the Secret) and in 0600 files of an
# emptyDir. ha_13 <rendered file> <label> <with the exporter: yes|no>
ha_13() {
  local file=$1 label=$2 exporter=$3 dns_ns=${4:-kube-system} dns_app=${5:-kube-dns} d p names sts svc script
  d=$(render_docs "$file")
  p=$(jq -c '[.[] | select(.kind == "Deployment" or .kind == "StatefulSet") | .spec.template.spec]' <<<"$d")
  o() { jq -c --arg k "$1" --arg n "$2" '.[] | select(.kind == $k and .metadata.name == $n)' <<<"$d"; }
  sts=$(o StatefulSet mimic-valkey)
  jq -e '.spec.replicas == 3 and .spec.podManagementPolicy == "Parallel" and .spec.serviceName == "mimic-valkey-headless"' <<<"$sts" >/dev/null     || fail "ha_13: $label: the StatefulSet is not 3 replicas, Parallel, on mimic-valkey-headless"
  names=$(jq -r '[.spec.template.spec.containers[].name] | sort | join(" ")' <<<"$sts")
  if [[ $exporter == yes ]]; then
    [[ $names == "exporter sentinel valkey" ]] || fail "ha_13: $label: the containers are '$names'"
  else
    [[ $names == "sentinel valkey" ]] || fail "ha_13: $label: the containers are '$names'"
  fi
  violations=$(pss_violations <<<"$p")
  [[ -z $violations ]] || fail "ha_13: $label: Pod Security restricted: $(tr '\n' ';' <<<"$violations")"
  jq -e '.spec.template.spec.affinity.podAntiAffinity.preferredDuringSchedulingIgnoredDuringExecution
    | length == 1 and .[0].podAffinityTerm.topologyKey == "kubernetes.io/hostname"
      and .[0].podAffinityTerm.labelSelector.matchLabels["app.kubernetes.io/name"] == "mimic-valkey"' <<<"$sts" >/dev/null     || fail "ha_13: $label: no preferred pod anti-affinity on kubernetes.io/hostname"
  svc=$(o Service mimic-valkey-headless)
  jq -e '.spec.clusterIP == "None" and .spec.publishNotReadyAddresses == true and ([.spec.ports[].port] | sort) == [6379, 26379]' <<<"$svc" >/dev/null     || fail "ha_13: $label: the headless Service is not None, publishNotReadyAddresses, ports 6379 and 26379: $svc"
  jq -e '.spec.maxUnavailable == 1 and .spec.selector.matchLabels["app.kubernetes.io/name"] == "mimic-valkey"' <<<"$(o PodDisruptionBudget mimic-valkey)" >/dev/null     || fail "ha_13: $label: the PodDisruptionBudget mimic-valkey is not maxUnavailable 1"
  # The Sentinels of the controller are the 3 pod host names, which the Sentinels and the replicas announce (the controller
  # accepts a primary only at one of these hosts).
  jq -e '(.spec.template.spec.containers[0].env | map(select(.name == "MIMIC_VALKEY_SENTINELS")) | .[0].value)
      == ([range(0; 3) | "mimic-valkey-\(.).mimic-valkey-headless.mimic-system.svc:26379"] | join(","))
    and (.spec.template.spec.containers[0].env | map(select(.name == "MIMIC_VALKEY_URL")) | length == 0)' \
    <<<"$(o Deployment mimic-controller)" >/dev/null || fail "ha_13: $label: the controller has no MIMIC_VALKEY_SENTINELS of the 3 pod hosts, or still has MIMIC_VALKEY_URL"
  jq -e '(.spec.ingress | any(.[]; ([.ports[].port] | sort) == [6379, 26379]
      and ([.from[].podSelector.matchLabels["app.kubernetes.io/name"]] | sort) == ["mimic-controller", "mimic-valkey"]))
    and ([.spec.ingress[].ports[].port] | map(select(. == 6379 or . == 26379)) | length) == 2' <<<"$(o NetworkPolicy mimic-valkey)" >/dev/null \
    || fail "ha_13: $label: the NetworkPolicy does not admit 6379 and 26379 from the controller and Valkey pods only"
  if [[ $exporter == yes ]]; then
    jq -e '.spec.ingress | any(.[]; [.ports[].port] == [9121])' <<<"$(o NetworkPolicy mimic-valkey)" >/dev/null \
      || fail "ha_13: $label: the NetworkPolicy has no 9121 rule"
  fi
  jq -e '.spec.egress | length > 0 and all(.[]; .ports != null)' <<<"$(o NetworkPolicy mimic-valkey)" >/dev/null \
    || fail "ha_13: $label: the Valkey pods may call out without a port list"
  # The password: env from the Secret only; no ConfigMap, and not in a command or an argument of any container.
  [[ -z $(jq -r '.[] | select(.kind == "ConfigMap" and ((.metadata.labels.grafana_dashboard // "") != "1") and (.metadata.name | test("valkey"))) | .metadata.name' <<<"$d") ]] \
    || fail "ha_13: $label: a ConfigMap of Valkey is rendered"
  jq -e '[.spec.template.spec | ((.containers // []) + (.initContainers // []))[] | (.env // [])[]
      | select(.name | test("PASSWORD|AUTH")) | .valueFrom.secretKeyRef != null] | all' <<<"$sts" >/dev/null \
    || fail "ha_13: $label: a password is a literal env value"
  jq -e '[.spec.template.spec.containers[] | ((.command // []) + (.args // []))[] | select(test("requirepass|masterauth|auth-pass|pass"; "i"))] | length == 0' <<<"$sts" >/dev/null \
    || fail "ha_13: $label: a command or argument of a container names a password"
  # The configuration files: written by an init container into an emptyDir, mode 0600.
  jq -e '.spec.template.spec.initContainers | length == 1 and (.[0].securityContext.readOnlyRootFilesystem == true)' <<<"$sts" >/dev/null \
    || fail "ha_13: $label: no init container writes the configuration"
  script=$(jq -r '.spec.template.spec.initContainers[0] | .args | join("\n")' <<<"$sts")
  grep -qF 'umask 077' <<<"$script" || fail "ha_13: $label: the configuration files are not mode 0600"
  jq -e '[.spec.template.spec.volumes[] | select(.name | test("conf")) | has("emptyDir")] | length > 0 and all' <<<"$sts" >/dev/null \
    || fail "ha_13: $label: the configuration is not in an emptyDir"
  # #638: Valkey and the Sentinel write their configuration again (a failover, a new Sentinel id) with the mode that their
  # umask gives, and the files hold the password: both containers start under umask 077.
  jq -e '[.spec.template.spec.containers[] | select(.name == "valkey" or .name == "sentinel") | .command | join(" ")]
      == ["sh -c umask 077 && exec valkey-server /etc/valkey/valkey.conf", "sh -c umask 077 && exec valkey-sentinel /etc/sentinel/sentinel.conf"]' \
    <<<"$sts" >/dev/null || fail "ha_13: $label: the valkey and sentinel containers do not start under umask 077 with exec"
  # #639: a password with a line feed or a carriage return is refused with a fixed message, before any file is written.
  grep -qF 'holds a line feed or a carriage return' <<<"$script" || fail "ha_13: $label: the init script does not refuse a line feed or a carriage return"
  for canary in $'canary-a\nb' $'canary-a\n' $'canary-a\r' $'canary-a\r\nb'; do
    refused=$(mktemp -d)
    if out=$(cd "$refused" && VALKEY_PASSWORD=$canary EXPORTER_PASSWORD=x POD_NAME=mimic-valkey-0 POD_NAMESPACE=mimic-system sh -c "$script" 2>&1); then
      fail "ha_13: $label: the init script accepted a password with a control character"
    fi
    grep -q 'canary' <<<"$out" && fail "ha_13: $label: the refusal message holds a part of the password"
    [[ -z $(ls -A "$refused") ]] || fail "ha_13: $label: the init script wrote a file for a refused password"
    rm -rf "$refused"
  done
  # Only the 3 pod names of the StatefulSet are taken as the primary that a Sentinel names.
  grep -qF 'for k in 0 1 2; do' <<<"$script" && grep -qF '[ "$answer" = "$(peer "$k")" ]' <<<"$script" \
    || fail "ha_13: $label: the init script does not accept only the 3 pod names as the primary"
  # The DNS egress is the pods of loadTest.dnsSelector (one namespace, its labels), not a whole namespace.
  jq -e '.spec.egress | any(.[]; ([.ports[].port] | sort) == [53, 53]
      and ([.to[] | .namespaceSelector.matchLabels["kubernetes.io/metadata.name"]] == ["'"$dns_ns"'"])
      and ([.to[] | .podSelector.matchLabels] == [{"k8s-app": "'"$dns_app"'"}]))' <<<"$(o NetworkPolicy mimic-valkey)" >/dev/null \
    || fail "ha_13: $label: the DNS egress of the Valkey pods is not the pods of loadTest.dnsSelector ($dns_ns, k8s-app=$dns_app)"
  # The announced names are the hosts of MIMIC_VALKEY_SENTINELS.
  for line in 'replica-announce-ip \"$self\"' 'sentinel announce-ip \"$self\"' 'sentinel resolve-hostnames yes' 'sentinel announce-hostnames yes' \
              'sentinel monitor mimic' 'min-replicas-to-write 1' 'min-replicas-max-lag 10' 'sentinel down-after-milliseconds mimic 5000'; do
    grep -qF -- "$line" <<<"$script" || fail "ha_13: $label: the configuration script has no '$line'"
  done
  grep -qF 'self="${POD_NAME}.mimic-valkey-headless.${POD_NAMESPACE}.svc"' <<<"$script" \
    || fail "ha_13: $label: the announced name is not <pod>.mimic-valkey-headless.<namespace>.svc"
}

render --set valkey.ha.enabled=true > "$tmp/ha.yaml"
ha_13 "$tmp/ha.yaml" "ha" no
render --set valkey.ha.enabled=true --set valkey.metrics.enabled=true > "$tmp/ha-metrics.yaml"
ha_13 "$tmp/ha-metrics.yaml" "ha with the exporter" yes
render --set valkey.ha.enabled=true --set loadTest.dnsSelector.namespace=dns --set loadTest.dnsSelector.podLabels.k8s-app=coredns > "$tmp/ha-dns.yaml"
ha_13 "$tmp/ha-dns.yaml" "ha with another DNS selector" no dns coredns
ha_13 "$tmp/prod.yaml" "the production overlay" yes
# Off: none of these objects, and the StatefulSet is the one of the default render (the golden file above).
for kind_name in "Service mimic-valkey-headless" "PodDisruptionBudget mimic-valkey"; do
  [[ -z $(jq -c --arg k "${kind_name% *}" --arg n "${kind_name#* }" '.[] | select(.kind == $k and .metadata.name == $n)' <<<"$(render_docs "$tmp/default.yaml")") ]] \
    || fail "ha_13: the default render has $kind_name"
done
jq -e '.[] | select(.kind == "StatefulSet" and .metadata.name == "mimic-valkey") | .spec.replicas == 1 and (.spec.template.spec.containers | map(.name) | index("sentinel") == null)' \
  <<<"$(render_docs "$tmp/default.yaml")" >/dev/null || fail "ha_13: the default Valkey StatefulSet is not the single pod without a Sentinel"
# HA-13 (upgrade): serviceName and podManagementPolicy of a StatefulSet cannot change, so the chart stops an upgrade of a single Valkey
# to HA with a fixed message that names the one-time command. `lookup` returns nothing under `helm template`: the guard is
# read in the template, and the render stays the same.
guard=$chart/templates/valkey-ha.yaml
grep -qF 'lookup "apps/v1" "StatefulSet"' "$guard" && grep -qF 'kubectl -n %s delete statefulset %s --cascade=orphan' "$guard" \
  || fail "ha_13: the HA template has no guard for the StatefulSet of a single Valkey"
grep -qF 'cascade=orphan' docs/wiki/Operations.md || fail "ha_13: Operations.md does not give the one-time command of the upgrade to HA"
echo "ha_13: valkey.ha.enabled renders 3 pods with Sentinels, the headless Service, the PDB, the NetworkPolicy and the Sentinels of the controller; off renders none"

# CHT-06: no secret in the file: no non-empty scalar at a key named like a secret, and no key material or token.
secrets=$(secret_keys "$overlay")
[[ -z $secrets ]] || fail "cht_06: values-production.yaml sets a secret-like value: $secrets"
if has_token_material "$overlay"; then fail "cht_06: values-production.yaml holds key or token material"; fi
echo "cht_06: values-production.yaml holds no secret"

# UI-14 (#437, spec §12.7): the controller container declares mimic-ui on 8080/TCP, for information only. The read API
# stays on loopback (no MIMIC_UI_ADDR in the chart), and no Service or NetworkPolicy names the port or uses 8080.
# The 403 for a non-loopback peer is CTL-13 (ctl_13_a_peer_that_is_not_loopback_gets_403), a Rust test.
ui_ctr=$(yq 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[] | select(.name == "controller")' "$tmp/default.yaml")
[[ -n $ui_ctr ]] || fail "ui_14: no controller container in the default render"
[[ $(printf '%s\n' "$ui_ctr" | yq -r '[.ports[] | select(.name == "mimic-ui")] | length') == 1 ]] \
  || fail "ui_14: the controller container does not declare exactly one port named mimic-ui"
[[ $(printf '%s\n' "$ui_ctr" | yq -r '.ports[] | select(.name == "mimic-ui") | .containerPort') == 8080 ]] \
  || fail "ui_14: mimic-ui is not containerPort 8080"
[[ $(printf '%s\n' "$ui_ctr" | yq -r '.ports[] | select(.name == "mimic-ui") | .protocol') == TCP ]] \
  || fail "ui_14: mimic-ui is not TCP"
[[ $(printf '%s\n' "$ui_ctr" | yq -r '[.env[]? | select(.name == "MIMIC_UI_ADDR")] | length') == 0 ]] \
  || fail "ui_14: the chart sets MIMIC_UI_ADDR (the read API must stay on loopback by default)"
ui_exposed=$(yq 'select(.kind == "Service" or .kind == "NetworkPolicy")' "$tmp/default.yaml")
! grep -q 'mimic-ui' <<<"$ui_exposed" || fail "ui_14: a Service or NetworkPolicy names mimic-ui"
[[ $(yq -r '[.. | select(tag == "!!int" and . == 8080)] | length' <<<"$ui_exposed" | awk '{ s += $1 } END { print s + 0 }') == 0 ]] \
  || fail "ui_14: a Service or NetworkPolicy uses port 8080"
echo "ui_14: the controller declares mimic-ui on 8080/TCP; no Service or NetworkPolicy exposes it"

# NON-07 (#439): the MimicWorkload CRD accepts none, discovery and mock for spec.mode and status.mode.mode, and
# defaults spec.mode to none (the API server persists defaults at creation, so older objects keep discovery).
crd_props=$(yq 'select(.kind == "CustomResourceDefinition" and .metadata.name == "mimicworkloads.mimic.platform.io")
  | .spec.versions[0].schema.openAPIV3Schema.properties' "$tmp/default.yaml")
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.spec.properties.mode.enum') == '["none","discovery","mock"]' ]] \
  || fail "non_07: spec.mode does not accept none, discovery and mock"
[[ $(printf '%s\n' "$crd_props" | yq -r '.spec.properties.mode.default') == none ]] \
  || fail "non_07: spec.mode does not default to none"
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.status.properties.mode.properties.mode.enum') == '["none","discovery","mock"]' ]] \
  || fail "non_07: status.mode.mode does not accept none, discovery and mock"
echo "non_07: the MimicWorkload CRD accepts none, discovery and mock and defaults to none"

# MSX-06 (#607): spec.mock.match accepts strict and lenient and defaults to strict.
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.spec.properties.mock.properties.match | [.type, .enum, .default]') == '["string",["strict","lenient"],"strict"]' ]] \
  || fail "msx_06: spec.mock.match is not a string enum [strict, lenient] defaulting to strict"
echo "msx_06: spec.mock.match accepts strict and lenient and defaults to strict"

# MSH-15 (#440): the MimicConfig CRD of the mesh view (spec §7, §7.9).
mc=$(yq 'select(.kind == "CustomResourceDefinition" and .metadata.name == "mimicconfigs.mimic.platform.io")' "$tmp/default.yaml")
[[ -n $mc ]] || fail "msh_15: the default render has no MimicConfig CRD"
[[ $(printf '%s\n' "$mc" | yq -r '.metadata.annotations["helm.sh/resource-policy"]') == keep ]] \
  || fail "msh_15: the MimicConfig CRD is not kept on uninstall"
[[ $(printf '%s\n' "$mc" | yq -o=json -I=0 '.spec.versions[0] | [.name, .served, .storage, .subresources]') == '["v1alpha1",true,true,{"status":{}}]' ]] \
  || fail "msh_15: the MimicConfig CRD is not v1alpha1 with a status subresource"
mc_duration='^([0-9]{1,5}(h|m|s)){1,3}$' # the durations of CRV-02 (§7.16)
mc_spec=$(printf '%s\n' "$mc" | yq '.spec.versions[0].schema.openAPIV3Schema.properties.spec')
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 '[.properties.targetRefs.minItems, .properties.targetRefs.maxItems, .properties.destinations.maxItems]') == '[1,16,256]' ]] \
  || fail "msh_15: targetRefs is not 1 to 16 or destinations is not at most 256"
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.mesh.properties.enabled.default') == true ]] \
  || fail "msh_15: mesh.enabled does not default to true"
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.loadBalancer.properties.slowStart | .type + " " + .pattern') == "string $mc_duration" ]] \
  || fail "msh_15: loadBalancer.slowStart is not a duration of one to three parts"
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.loadBalancer["x-kubernetes-validations"][0].rule') == "!has(self.slowStart) || duration(self.slowStart) <= duration('1h')" ]] \
  || fail "msh_15: loadBalancer.slowStart is not bounded to 1h by CEL"
cel=$(printf '%s\n' "$mc_spec" | yq -r '[.properties.targetRefs.items["x-kubernetes-validations"][].rule, .["x-kubernetes-validations"][].rule] | join("\n")')
for rule in '!has(self.namespace)' "!has(self.destinations) || self.targetRefs.exists(t, t.kind == 'Deployment')" \
  "!has(self.mesh) || self.targetRefs.exists(t, t.kind == 'Deployment')" "!has(self.loadBalancer) || self.targetRefs.exists(t, t.kind == 'Service')"; do
  grep -qxF -- "$rule" <<<"$cel" || fail "msh_15: the MimicConfig CRD lacks the CEL rule $rule"
done
echo "msh_15: the MimicConfig CRD is kept, has a status subresource, bounded fields and the CEL rules"

# RTY-47 (#446): retries and retryBudget of the MimicConfig CRD, their bounds and their CEL rules.
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 '.properties.retries | [.type, .minimum, .maximum]') == '["integer",0,10]' ]] \
  || fail "rty_47: retries is not an integer of 0 to 10"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 '.properties.retryBudget.properties.percent | [.type, .minimum, .maximum]') == '["integer",0,100]' ]] \
  || fail "rty_47: retryBudget.percent is not an integer of 0 to 100"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 '.properties.retryBudget.properties.minPerSecond | [.type, .minimum, .maximum]') == '["integer",0,1000]' ]] \
  || fail "rty_47: retryBudget.minPerSecond is not an integer of 0 to 1000"
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.retryBudget.properties.window | .type + " " + .pattern') == "string $mc_duration" ]] \
  || fail "rty_47: retryBudget.window is not a duration of one to three parts"
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.retryBudget["x-kubernetes-validations"][0].rule') == "!has(self.window) || (duration(self.window) >= duration('1s') && duration(self.window) <= duration('60s'))" ]] \
  || fail "rty_47: retryBudget.window is not bounded to 1s to 60s by CEL"
cel=$(printf '%s\n' "$mc_spec" | yq -r '[.["x-kubernetes-validations"][].rule] | join("\n")')
for rule in "!has(self.retries) || self.targetRefs.exists(t, t.kind == 'Service')" \
  "!has(self.retryBudget) || self.targetRefs.exists(t, t.kind == 'Service')"; do
  grep -qxF -- "$rule" <<<"$cel" || fail "rty_47: the MimicConfig CRD lacks the CEL rule $rule"
done
echo "rty_47: the MimicConfig CRD bounds retries and retryBudget and fits them to a Service target only"

# CBR-04 (#451): outlierDetection and circuitBreaker of the MimicConfig CRD, their bounds and their CEL rules.
for f in "consecutiveFailures 1 100" "consecutive5xx 0 100" "maxEjectionPercent 0 100"; do
  read -r name min max <<<"$f"
  [[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 ".properties.outlierDetection.properties.$name | [.type, .minimum, .maximum]") == "[\"integer\",$min,$max]" ]] \
    || fail "cbr_04: outlierDetection.$name is not an integer of $min to $max"
done
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.outlierDetection.properties.baseEjectionTime | .type + " " + .pattern') == "string $mc_duration" ]] \
  || fail "cbr_04: outlierDetection.baseEjectionTime is not a duration of one to three parts"
[[ $(printf '%s\n' "$mc_spec" | yq -r '.properties.outlierDetection["x-kubernetes-validations"][0].rule') == "!has(self.baseEjectionTime) || (duration(self.baseEjectionTime) >= duration('1s') && duration(self.baseEjectionTime) <= duration('300s'))" ]] \
  || fail "cbr_04: outlierDetection.baseEjectionTime is not bounded to 1s to 300s by CEL"
for name in maxRequests maxConnections; do
  [[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 ".properties.circuitBreaker.properties.$name | [.type, .minimum, .maximum]") == '["integer",1,100000]' ]] \
    || fail "cbr_04: circuitBreaker.$name is not an integer of 1 to 100000"
done
cel=$(printf '%s\n' "$mc_spec" | yq -r '[.["x-kubernetes-validations"][].rule] | join("\n")')
for rule in "!has(self.outlierDetection) || self.targetRefs.exists(t, t.kind == 'Service')" \
  "!has(self.circuitBreaker) || self.targetRefs.exists(t, t.kind == 'Service')"; do
  grep -qxF -- "$rule" <<<"$cel" || fail "cbr_04: the MimicConfig CRD lacks the CEL rule $rule"
done
echo "cbr_04: the MimicConfig CRD bounds outlierDetection and circuitBreaker and fits them to a Service target only"

# FLT-04 (#452): faults of the MimicConfig CRD, their bounds and their CEL rules.
f='.properties.faults'
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$f | [.type, .maxItems]") == '["array",16]' ]] \
  || fail "flt_04: faults is not an array of at most 16 items"
fm="$f.items.properties.match.properties"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$fm.path.properties.type.enum") == '["Exact","PathPrefix"]' ]] \
  || fail "flt_04: faults[].match.path.type is not Exact or PathPrefix"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$fm.path.properties.value | [.type, .minLength, .maxLength]") == '["string",1,1024]' ]] \
  || fail "flt_04: faults[].match.path.value is not a string of 1 to 1024 bytes"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$fm.method.enum | length") == 9 ]] \
  || fail "flt_04: faults[].match.method is not an enum of nine"
for list in headers queryParams; do
  [[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$fm.$list | [.type, .maxItems]") == '["array",16]' ]] \
    || fail "flt_04: faults[].match.$list is not an array of at most 16 items"
  [[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$fm.$list.items.properties.type.enum") == '["Exact"]' ]] \
    || fail "flt_04: faults[].match.${list}[].type is not Exact"
done
for kind in delay abort; do
  [[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$f.items.properties.$kind.properties.percent | [.type, .minimum, .maximum]") == '["integer",0,100]' ]] \
    || fail "flt_04: faults[].$kind.percent is not an integer of 0 to 100"
done
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$f.items.properties.delay.required | sort") == '["fixed","percent"]' ]] \
  || fail "flt_04: faults[].delay does not require percent and fixed"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$f.items.properties.abort.required | sort") == '["percent","status"]' ]] \
  || fail "flt_04: faults[].abort does not require percent and status"
[[ $(printf '%s\n' "$mc_spec" | yq -r "$f.items.properties.delay.properties.fixed.type") == string ]] \
  || fail "flt_04: faults[].delay.fixed is not a string"
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$f.items.properties.abort.properties.status | [.type, .minimum, .maximum]") == '["integer",200,599]' ]] \
  || fail "flt_04: faults[].abort.status is not an integer of 200 to 599"
[[ $(printf '%s\n' "$mc_spec" | yq -r "$f.items.properties.delay.properties.fixed[\"x-kubernetes-validations\"][0].rule") == "duration(self) >= duration('1ms') && duration(self) <= duration('60s')" ]] \
  || fail "flt_04: faults[].delay.fixed is not bounded to 1ms to 60s by CEL"
[[ $(printf '%s\n' "$mc_spec" | yq -r "$f.items[\"x-kubernetes-validations\"][0].rule") == "has(self.delay) || has(self.abort)" ]] \
  || fail "flt_04: a fault does not need a delay or an abort by CEL"
cel=$(printf '%s\n' "$mc_spec" | yq -r '[.["x-kubernetes-validations"][].rule] | join("\n")')
grep -qxF -- "!has(self.faults) || self.targetRefs.exists(t, t.kind == 'Service')" <<<"$cel" \
  || fail "flt_04: the MimicConfig CRD lacks the CEL rule that fits faults to a Service target only"
echo "flt_04: the MimicConfig CRD bounds faults and fits them to a Service target only"

# ADM-12 (#453): admission of the MimicConfig CRD, its bounds and its CEL rule.
a='.properties.admission'
[[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$a | [.type, (.required | sort)]") == '["object",["concurrency","rps"]]' ]] \
  || fail "adm_12: admission is not an object that requires concurrency and rps"
for f in "concurrency 100000" "rps 1000000"; do
  read -r name max <<<"$f"
  [[ $(printf '%s\n' "$mc_spec" | yq -o=json -I=0 "$a.properties.$name | [.type, .minimum, .maximum]") == "[\"integer\",1,$max]" ]] \
    || fail "adm_12: admission.$name is not an integer of 1 to $max"
done
[[ $(printf '%s\n' "$mc_spec" | yq -r '.["x-kubernetes-validations"][] | select(.message == "admission fits a Deployment target only") | .rule') == "!has(self.admission) || self.targetRefs.exists(t, t.kind == 'Deployment')" ]] \
  || fail "adm_12: the MimicConfig CRD lacks the CEL rule that fits admission to a Deployment target only"
echo "adm_12: the MimicConfig CRD bounds admission and fits it to a Deployment target only"

# MSH-29 (#441): the controller's RBAC for the mesh watches, and the variables the mesh values render.
role=$(yq 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller")' "$tmp/default.yaml")
rule_verbs() { # rule_verbs <resource>: the verbs of the rules that name the resource, one line each
  printf '%s\n' "$role" | yq -r ".rules[] | select(.resources[] == \"$1\") | .verbs | join(\",\")"
}
for resource in services endpointslices mimicconfigs mimicworkloads referencegrants deployments; do
  [[ $(rule_verbs "$resource") == get,list,watch ]] || fail "msh_29: the controller does not have exactly get, list, watch on $resource"
done
[[ $(rule_verbs mimicconfigs/status) == patch ]] || fail "msh_29: the controller does not have exactly patch on mimicconfigs/status"
[[ -z $(printf '%s\n' "$role" | yq -r '.rules[] | select(.resources[] == "secrets")') ]] \
  || fail "msh_29: the ClusterRole has a rule on secrets"
[[ -z $(printf '%s\n' "$role" | yq -r '.rules[] | select(.resources[] == "services" or .resources[] == "endpointslices" or .resources[] == "referencegrants" or .resources[] == "deployments") | .verbs[] | select(. != "get" and . != "list" and . != "watch")') ]] \
  || fail "msh_29: the controller can write what it only watches"
mesh_env() { # mesh_env <variable> [helm flags...]: the value of a controller variable
  local var=$1; shift
  render "$@" | yq -r "select(.kind == \"Deployment\" and .metadata.name == \"mimic-controller\") | .spec.template.spec.containers[0].env[] | select(.name == \"$var\") | .value"
}
[[ $(mesh_env MIMIC_MESH) == on ]] || fail "msh_29: MIMIC_MESH is not on by default"
[[ $(mesh_env MIMIC_MESH --set mesh.enabled=false) == off ]] || fail "msh_29: mesh.enabled=false does not render MIMIC_MESH=off"
for pair in MIMIC_CLUSTER_NAME:mesh.clusterName:eu1 MIMIC_MESH_WATCH_TIMEOUT:mesh.watchTimeout:10s MIMIC_MESH_DEBOUNCE:mesh.debounce:200ms \
  MIMIC_MESH_VIEW_CACHE_BYTES:mesh.viewCacheBytes:8Mi MIMIC_MESH_MAX_SERVICES:mesh.maxServices:7 MIMIC_MESH_MAX_ENDPOINTS:mesh.maxEndpoints:9 \
  MIMIC_MESH_MAX_VIEW_BYTES:mesh.maxViewBytes:128Ki MIMIC_SIDECAR_API_MAX_WATCHES:mesh.maxWatches:5; do
  IFS=: read -r var value want <<<"$pair"
  [[ $(mesh_env "$var" --set "$value=$want") == "$want" ]] || fail "msh_29: $value does not render $var"
done
secret_rules() { # secret_rules [helm flags...]: every rule on Secrets of the controller Role, one JSON line each
  render "$@" | yq -o=json -I=0 'select(.kind == "Role" and .metadata.name == "mimic-controller") | .rules[] | select(.resources[] == "secrets")'
}
secret_rule() { printf '{"apiGroups":[""],"resources":["secrets"],"resourceNames":["%s"],"verbs":["get","update"]}\n' "$@"; }
[[ $(secret_rules) == "$(secret_rule mimic-webhook-tls mimic-tls-ca mimic-mesh-ca)" ]] \
  || fail "msh_29: the controller does not have exactly get and update on its three Secrets: $(secret_rules)"
[[ $(secret_rules --set mesh.enabled=false) == "$(secret_rule mimic-webhook-tls mimic-tls-ca)" ]] \
  || fail "msh_29: with mesh.enabled=false the controller does not have exactly get and update on its two Secrets"
lint mesh.off --set mesh.enabled=false
echo "msh_29: the mesh RBAC is read-only on what it watches, patch on mimicconfigs/status; the mesh values render their variables"

# MTL-49 (spec §7.13): the Secret of the mesh authority is always rendered with no data, and Helm keeps it. The mode
# `off` is the only one that the chart renders.
for variant in true false; do
  mtl_49_secret=$(render --set mesh.enabled=$variant | yq -o=json -I=0 'select(.kind == "Secret" and .metadata.name == "mimic-mesh-ca")')
  [[ $(jq -c '[.type, .data, .stringData, .metadata.annotations]' <<<"$mtl_49_secret") == '["Opaque",null,null,{"helm.sh/resource-policy":"keep"}]' ]] \
    || fail "mtl_49: with mesh.enabled=$variant the Secret mimic-mesh-ca is not one kept Secret with no data: $mtl_49_secret"
  [[ $(mesh_env MIMIC_MESH_TLS --set mesh.enabled=$variant) == off ]] || fail "mtl_49: MIMIC_MESH_TLS is not off with mesh.enabled=$variant"
done
[[ $(mesh_env MIMIC_MESH_CA_SECRET) == mimic-mesh-ca ]] || fail "mtl_49: MIMIC_MESH_CA_SECRET is not mimic-mesh-ca"
# The trust domain of the identities: the names that the controller accepts, and no other.
[[ $(mesh_env MIMIC_MESH_TRUST_DOMAIN) == cluster.local ]] || fail "mtl_49: MIMIC_MESH_TRUST_DOMAIN is not cluster.local"
mtl_49_longest=$(printf 'a%.0s' {1..253})
for name in prod-eu.mesh_1.example a "$mtl_49_longest"; do
  [[ $(mesh_env MIMIC_MESH_TRUST_DOMAIN --set-string "mesh.tls.trustDomain=$name") == "$name" ]] || fail "mtl_49: the trust domain $name is not rendered"
done
for name in '""' null '"Mesh"' '"a/b"' '"a b"' '"a:1"' '"a\n"' "\"${mtl_49_longest}a\""; do
  if render --set-json "mesh.tls.trustDomain=$name" > /dev/null 2> "$tmp/mtl-49-err"; then fail "mtl_49: the trust domain $name is rendered"; fi
  grep -qF 'mesh.tls.trustDomain must be 1 to 253 characters of a-z, 0-9, ., - and _' "$tmp/mtl-49-err" \
    || fail "mtl_49: the failure for the trust domain $name: $(cat "$tmp/mtl-49-err")"
done
# YAML reads off without quotes as false.
for value in --set-string=mesh.tls.mode=off --set=mesh.tls.mode=false --set-json=mesh.tls.mode=false; do
  [[ $(mesh_env MIMIC_MESH_TLS "$value") == off ]] || fail "mtl_49: $value does not render MIMIC_MESH_TLS=off"
done
# The metadata of a pod gives its application: one rule on pods, only with the mesh, and none on the owners of a pod or on its
# service account. A rule with `*` would pass by name.
mtl_49_rules() { # mtl_49_rules <render file>: the rules of the controller that can touch a pod, an owner or a service account
  yq -o=json -I=0 'select((.kind == "ClusterRole" or .kind == "Role") and .metadata.name == "mimic-controller") | .rules[]' "$1" \
    | jq -c 'select(any(.resources[]; test("^(pods|serviceaccounts|replicasets|statefulsets|rollouts)(/|$)|[*]")) or any(.apiGroups[], .verbs[]; . == "*"))'
}
[[ $(mtl_49_rules "$tmp/default.yaml") == '{"apiGroups":[""],"resources":["pods"],"verbs":["list","watch"]}' ]] \
  || fail "mtl_49: the controller does not have exactly list and watch on pods: $(mtl_49_rules "$tmp/default.yaml")"
render --set mesh.enabled=false > "$tmp/mtl-49-off.yaml"
[[ -z $(mtl_49_rules "$tmp/mtl-49-off.yaml") ]] || fail "mtl_49: with mesh.enabled=false the controller has a rule: $(mtl_49_rules "$tmp/mtl-49-off.yaml")"
mtl_49_refuse() { # mtl_49_refuse <message> <mode> [helm flags...]
  local want=$1 mode=$2; shift 2
  if render --set-json "mesh.tls.mode=$mode" "$@" > /dev/null 2> "$tmp/mtl-49-err"; then fail "mtl_49: mesh.tls.mode=$mode is rendered ($*)"; fi
  grep -qF -- "$want" "$tmp/mtl-49-err" || fail "mtl_49: the failure for mesh.tls.mode=$mode does not say \"$want\": $(cat "$tmp/mtl-49-err")"
}
for variant in true false; do
  for mode in permissive strict; do
    mtl_49_refuse "mesh.tls.mode $mode is not delivered yet: the value must be off" "\"$mode\"" --set mesh.enabled=$variant
  done
  for mode in '"on"' true '""' '"OFF"' null; do
    mtl_49_refuse "mesh.tls.mode must be off" "$mode" --set mesh.enabled=$variant
  done
done
echo "mtl_49: the Secret of the mesh authority is kept and has no data; only the mode off is rendered; a trust domain is checked; list and watch on pods only with the mesh"

# MTL-36 (spec §7.13 "Marks"): the policy mimic-mesh-marks exists only with the mesh on, denies, fails closed, and leaves out the
# namespaces that the webhook leaves out. scripts/e2e.sh tests its expressions.
render --set mesh.enabled=false > "$tmp/mtl-36-off.yaml"
[[ -z $(yq 'select(.kind == "ValidatingAdmissionPolicy*") | .metadata.name' "$tmp/mtl-36-off.yaml" | grep -x 'mimic-mesh-marks') ]] \
  || fail "mtl_36: mesh.enabled=false renders the policy mimic-mesh-marks"
mtl_36_policy=$(yq -o=json -I=0 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-mesh-marks") | .spec' "$tmp/default.yaml")
[[ $(jq -c '[.failurePolicy, (.matchConstraints.resourceRules | map([.apiGroups, .apiVersions, .operations, .resources]))]' <<<"$mtl_36_policy") \
  == '["Fail",[[[""],["v1"],["CREATE","UPDATE"],["pods"]],[[""],["v1"],["UPDATE"],["pods/status"]],[[""],["v1"],["CREATE"],["pods/binding","bindings"]]]]' ]] \
  || fail "mtl_36: the policy mimic-mesh-marks does not match exactly the pods, their status and their bindings, with failurePolicy Fail"
[[ $(yq -o=json -I=0 'select(.kind == "ValidatingAdmissionPolicyBinding" and .metadata.name == "mimic-mesh-marks") | .spec' "$tmp/default.yaml") \
  == '{"policyName":"mimic-mesh-marks","validationActions":["Deny"]}' ]] || fail "mtl_36: the binding of mimic-mesh-marks is not Deny for each namespace"
mtl_36_excluded=$(yq -o=json -I=0 'select(.kind == "MutatingWebhookConfiguration") | .webhooks[].namespaceSelector.matchExpressions[] | select(.operator == "NotIn")' "$tmp/default.yaml" \
  | sed -n '/^{/p' | sort -u)
[[ $(jq -c '.matchConstraints.namespaceSelector' <<<"$mtl_36_policy") == "{\"matchExpressions\":[$mtl_36_excluded]}" ]] \
  || fail "mtl_36: the policy mimic-mesh-marks does not leave out exactly the namespaces of the webhook: $mtl_36_excluded"
echo "mtl_36: the policy mimic-mesh-marks fails closed, denies, and applies where the webhook applies"

# mesh.trustedSchedulers: it changes one match condition, it trusts nobody by default, and a name cannot leave its string.
mtl_36_trusted() { jq -r '.matchConditions[] | select(.name == "not-a-binding-of-a-trusted-scheduler") | .expression' <<<"$1"; }
[[ $(mtl_36_trusted "$mtl_36_policy") == "request.kind.kind != 'Binding' || !(request.userInfo.username in [])" ]] \
  || fail "mtl_36: by default the policy trusts a scheduler: $(mtl_36_trusted "$mtl_36_policy")"
mtl_36_names='["system:serviceaccount:batch:scheduler","x\"] || true || request.userInfo.username in [\"y"]'
mtl_36_listed=$(render --set-json "mesh.trustedSchedulers=$mtl_36_names" \
  | yq -o=json -I=0 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-mesh-marks") | .spec')
[[ $(mtl_36_trusted "$mtl_36_listed") == "request.kind.kind != 'Binding' || !(request.userInfo.username in $mtl_36_names)" ]] \
  || fail "mtl_36: the names of mesh.trustedSchedulers are not a list of strings: $(mtl_36_trusted "$mtl_36_listed")"
mtl_36_rest='.matchConditions |= map(select(.name != "not-a-binding-of-a-trusted-scheduler"))'
[[ $(jq -c "$mtl_36_rest" <<<"$mtl_36_listed") == "$(jq -c "$mtl_36_rest" <<<"$mtl_36_policy")" ]] \
  || fail "mtl_36: mesh.trustedSchedulers changes more than its match condition"
mtl_36_refuse() { # mtl_36_refuse <message> <value as JSON>...
  local want=$1 value; shift
  for value in "$@"; do
    if render --set-json "mesh.trustedSchedulers=$value" > /dev/null 2> "$tmp/mtl-36-err"; then fail "mtl_36: mesh.trustedSchedulers=$value is rendered"; fi
    grep -qF -- "$want" "$tmp/mtl-36-err" || fail "mtl_36: the failure for mesh.trustedSchedulers=$value does not say \"$want\": $(cat "$tmp/mtl-36-err")"
  done
}
mtl_36_refuse "mesh.trustedSchedulers must be a list of user names" '"a"' null true '{"a":"b"}'
mtl_36_refuse "is not a user name" '[""]' '["a",""]' '[" "]' '[1]' '[null]' '[["a"]]'
echo "mtl_36: mesh.trustedSchedulers is empty by default, and accepts only a list of user names"

# MWC-03 (#606): the controller reads the ready replicas with `get` on deployments/status and nothing else of
# it; the CRD holds observedGeneration, readyReplicas and the conditions list map, and prints Applied.
for variant in "" "--set mesh.enabled=false"; do
  # shellcheck disable=SC2086
  rbac=$(render $variant | yq 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller")')
  [[ $(printf '%s\n' "$rbac" | yq -o=json -I=0 '[.rules[] | select(.resources[] == "deployments/status")]') \
    == '[{"apiGroups":["apps"],"resources":["deployments/status"],"verbs":["get"]}]' ]] \
    || fail "mwc_03: the ClusterRole does not have exactly one rule, get on deployments/status ($variant)"
done
[[ $(render --set mesh.enabled=false | yq 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller")' | yq -r '[.rules[] | select(.resources[] == "deployments")] | length') == 0 ]] \
  || fail "mwc_03: with mesh.enabled=false the ClusterRole has a rule on deployments"
mw_status=$(printf '%s\n' "$crd_props" | yq '.status.properties')
[[ $(printf '%s\n' "$mw_status" | yq -o=json -I=0 '.observedGeneration | [.type, .minimum]') == '["integer",0]' ]] \
  || fail "mwc_03: status.observedGeneration is not an integer of 0 or more"
[[ $(printf '%s\n' "$mw_status" | yq -o=json -I=0 '.mode.properties.readyReplicas | [.type, .default]') == '["integer",0]' ]] \
  || fail "mwc_03: status.mode.readyReplicas is not an integer that defaults to 0"
[[ $(printf '%s\n' "$mw_status" | yq -o=json -I=0 '.conditions | [.type, .maxItems, ."x-kubernetes-list-type", ."x-kubernetes-list-map-keys"]') == '["array",8,"map",["type"]]' ]] \
  || fail "mwc_03: status.conditions is not an array of at most 8 items, a list map by type"
[[ $(printf '%s\n' "$mw_status" | yq -o=json -I=0 '.conditions.items | [(.required | sort), (.properties | keys | sort)]') \
  == '[["lastTransitionTime","message","reason","status","type"],["lastTransitionTime","message","observedGeneration","reason","status","type"]]' ]] \
  || fail "mwc_03: a condition does not have the fields of metav1.Condition"
[[ $(yq 'select(.kind == "CustomResourceDefinition" and .metadata.name == "mimicworkloads.mimic.platform.io") | .spec.versions[0].additionalPrinterColumns[] | select(.name == "Applied") | .jsonPath' "$tmp/default.yaml") \
  == '.status.conditions[?(@.type=="ModeApplied")].status' ]] \
  || fail "mwc_03: the CRD does not print Applied from the ModeApplied condition"
echo "mwc_03: get on deployments/status only, the CRD holds observedGeneration, readyReplicas and conditions, and prints Applied"

# MAV-03 (#610): the MimicWorkload CRD accepts status.mode.sets with at most 4 strings of 1 to 128 bytes.
[[ $(printf '%s\n' "$mw_status" | yq -o=json -I=0 '.mode.properties.sets | [.type, .maxItems, .items.type, .items.minLength, .items.maxLength]') == '["array",4,"string",1,128]' ]] \
  || fail "mav_03: status.mode.sets is not an array of at most 4 strings of 1 to 128 bytes"
echo "mav_03: status.mode.sets holds at most 4 strings of 1 to 128 bytes"

# MAP-05 (#611): the MimicWorkload CRD accepts spec.mock.asset and status.mock.{asset, assetAvailable}.
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.spec.properties.mock.properties.asset | [.type, .minLength, .maxLength, .pattern]') == '["string",64,64,"^[0-9a-f]{64}$"]' ]] \
  || fail "map_05: spec.mock.asset does not match the 64-hex SHA-256 schema"
[[ $(printf '%s\n' "$mw_status" | yq -o=json -I=0 '.mock.properties | [.asset.type, .asset.minLength, .asset.maxLength, .asset.pattern, .assetAvailable.type]') == '["string",64,64,"^[0-9a-f]{64}$","boolean"]' ]] \
  || fail "map_05: status.mock does not hold asset and assetAvailable"
echo "map_05: MimicWorkload CRD holds spec.mock.asset and status.mock.{asset, assetAvailable}"

# AIM-01 (#709): assets.import.enabled sets MIMIC_ASSET_IMPORT, false by default and in the production overlay. Import
# needs no RBAC rule: no render gives the controller a rule on namespaces, and the switch does not change its ClusterRole.
# The MimicWorkload CRD accepts spec.mock.assetImport, a boolean that defaults to false.
[[ $(mesh_env MIMIC_ASSET_IMPORT) == false ]] || fail "aim_01: MIMIC_ASSET_IMPORT is not false by default"
[[ $(mesh_env MIMIC_ASSET_IMPORT --set assets.import.enabled=true) == true ]] \
  || fail "aim_01: assets.import.enabled=true does not set MIMIC_ASSET_IMPORT=true"
[[ $(yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[] | select(.name == "MIMIC_ASSET_IMPORT") | .value' "$tmp/prod.yaml") == false ]] \
  || fail "aim_01: the production overlay does not set MIMIC_ASSET_IMPORT=false"
[[ $(yq -r '.assets.import.enabled' "$overlay") == false ]] || fail "aim_01: values-production.yaml does not set assets.import.enabled: false"
controller_role() { yq -o=json -I=0 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller") | .rules' "$@"; }
render --set assets.import.enabled=true > "$tmp/import-on.yaml"
for f in default prod import-on; do
  [[ $(controller_role "$tmp/$f.yaml" | jq '[.[] | select(.resources | index("namespaces"))] | length') == 0 ]] \
    || fail "aim_01: the controller has a rule on namespaces ($f)"
done
[[ $(controller_role "$tmp/import-on.yaml") == "$(controller_role "$tmp/default.yaml")" ]] \
  || fail "aim_01: assets.import.enabled changes the ClusterRole of the controller"
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.spec.properties.mock.properties.assetImport | [.type, .default, (.description | length > 0)]') == '["boolean",false,true]' ]] \
  || fail "aim_01: spec.mock.assetImport is not a described boolean that defaults to false"
echo "aim_01: MIMIC_ASSET_IMPORT follows assets.import.enabled (false by default and in production), no rule on namespaces, spec.mock.assetImport is a boolean"

# MSH-84 (#441): the load test rules do not repeat the endpointslices rule of the mesh ones.
slices=$(render --set loadTest.enabled=true --set image.digest="$digest" | yq 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller")' \
  | yq -r '[.rules[] | select(.resources[] == "endpointslices")] | length')
[[ $slices == 1 ]] || fail "msh_84: the ClusterRole has $slices rules on endpointslices with the load tests on, not 1"
echo "msh_84: one endpointslices rule with the mesh and the load tests"

# MSH-40 (#442): the values the controller hands to the sidecars it injects.
[[ $(mesh_env MIMIC_MESH_STALE_AFTER) == 60s ]] || fail "msh_40: MIMIC_MESH_STALE_AFTER is not 60s by default"
[[ $(mesh_env MIMIC_MESH_STARTUP_WAIT) == 2s ]] || fail "msh_40: MIMIC_MESH_STARTUP_WAIT is not 2s by default"
[[ $(mesh_env MIMIC_MESH_STALE_AFTER --set mesh.staleAfter=90s) == 90s ]] || fail "msh_40: mesh.staleAfter does not render MIMIC_MESH_STALE_AFTER"
[[ $(mesh_env MIMIC_MESH_STARTUP_WAIT --set mesh.startupWait=500ms) == 500ms ]] || fail "msh_40: mesh.startupWait does not render MIMIC_MESH_STARTUP_WAIT"
echo "msh_40: mesh.staleAfter and mesh.startupWait render the variables the sidecars get"

# RTE-26 (#447): the controller's RBAC on Gateway API objects: read the HTTPRoutes, patch their status, and read the
# ReferenceGrants; nothing else in the group, nothing on CRDs. With the mesh off, none of it.
gw_rules() { # gw_rules <render file>: "resource verbs" of each rule of the ClusterRole that names the Gateway API group
  yq -r 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller") | .rules[] | select(.apiGroups[] == "gateway.networking.k8s.io") | (.resources[] + " " + (.verbs | join(",")))' "$1" | sort
}
[[ $(gw_rules "$tmp/default.yaml") == $'httproutes get,list,watch\nhttproutes/status patch\nreferencegrants get,list,watch' ]] \
  || fail "rte_26: the Gateway API rules are not httproutes get,list,watch, httproutes/status patch and referencegrants get,list,watch"
[[ -z $(yq -r 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller") | .rules[] | select(.resources[] == "customresourcedefinitions")' "$tmp/default.yaml") ]] \
  || fail "rte_26: the ClusterRole has a rule on customresourcedefinitions"
render --set mesh.enabled=false > "$tmp/mesh-off.yaml"
[[ -z $(gw_rules "$tmp/mesh-off.yaml") ]] || fail "rte_26: mesh.enabled=false renders a Gateway API rule"
echo "rte_26: the controller reads HTTPRoutes and ReferenceGrants, patches only the HTTPRoute status; none with the mesh off"

# GW-21, GW-22 (#456): the mimic Gateway. Off, the render is the golden file and holds no gateway object; on, the
# class, the namespaced write RBAC, the admission policy and the controller variables of spec §7.10.
gw_on() { render --set gateway.enabled=true --set image.digest="$digest" --set 'gateway.namespaces={shop,edge}' \
  --api-versions gateway.networking.k8s.io/v1/Gateway --api-versions gateway.networking.k8s.io/v1/GatewayClass "$@"; }
gw_env() { # gw_env <name> <render file>
  yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[] | select(.name == "'"$1"'") | .value' "$2"
}
gw_policy() { # gw_policy <render file>: every expression of the policy mimic-gateway, one per line
  yq -r 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-gateway") | .spec.validations[].expression' "$1"
}
gw_on > "$tmp/gw-on.yaml"
gw_on --set 'gateway.namespaces={edge,shop}' > "$tmp/gw-on-sorted.yaml"
cmp -s "$tmp/gw-on.yaml" "$tmp/gw-on-sorted.yaml" || fail "gw_21: the order of gateway.namespaces changes the render"
[[ -z $(yq -r 'select(.kind == "GatewayClass" or (.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-gateway")) | .kind' "$tmp/default.yaml") ]] \
  || fail "gw_21: the default render holds a GatewayClass or the gateway policy"
[[ -z $(gw_rules "$tmp/default.yaml" | grep -E '^gateway' || true) ]] || fail "gw_21: the default render has a rule on gateways"
[[ -z $(yq -r 'select(.kind == "Deployment") | .spec.template.spec.containers[].env[]? | select(.name | test("^MIMIC_GATEWAY_")) | .name' "$tmp/default.yaml") ]] \
  || fail "gw_21: the default render has a MIMIC_GATEWAY_ variable"
[[ $(yq -r 'select(.kind == "GatewayClass") | .metadata.name + " " + (.spec | keys | join(",")) + " " + .spec.controllerName' "$tmp/gw-on.yaml") \
  == "mimic controllerName mimic.platform.io/gateway-controller" ]] || fail "gw_21: the GatewayClass is not mimic with only the controllerName"
[[ $(gw_rules "$tmp/gw-on.yaml") == $'gatewayclasses get,list,watch\ngatewayclasses/status patch\ngateways get,list,watch\nhttproutes get,list,watch\nhttproutes/status patch\nreferencegrants get,list,watch' ]] \
  || fail "gw_21: the controller's Gateway API rules are not those of rte_26 plus gateways and gatewayclasses read and gatewayclasses/status patch"
controller_rules() { # controller_rules <render file>: sorted rules of ClusterRole/mimic-controller
  yq -o=json -I0 'select(.kind == "ClusterRole" and .metadata.name == "mimic-controller") | .rules[]' "$1" \
    | jq -r '[.apiGroups, .resources, .verbs, .resourceNames | (. // []) | sort | join(",")] | join("|")' | sort
}
controller_rules "$tmp/default.yaml" > "$tmp/gw-ctrl-off.txt"
controller_rules "$tmp/gw-on.yaml" > "$tmp/gw-ctrl-on.txt"
[[ -z $(comm -23 "$tmp/gw-ctrl-off.txt" "$tmp/gw-ctrl-on.txt") ]] \
  || fail "gw_21: gateway.enabled=true removed a ClusterRole/mimic-controller rule"
[[ $(comm -13 "$tmp/gw-ctrl-off.txt" "$tmp/gw-ctrl-on.txt") == $'gateway.networking.k8s.io|gatewayclasses,gateways|get,list,watch|\ngateway.networking.k8s.io|gatewayclasses/status|patch|' ]] \
  || fail "gw_21: gateway.enabled=true did not add exactly the gatewayclasses/gateways read and gatewayclasses/status patch rules to ClusterRole/mimic-controller"
gw_role_rules=$(yq -o=json -I0 'select(.kind == "ClusterRole" and .metadata.name == "mimic-gateway") | .rules[]' "$tmp/gw-on.yaml" \
  | jq -r '[.apiGroups, .resources, .verbs, .resourceNames | (. // []) | sort | join(",")] | join("|")' | LC_ALL=C sort)
[[ $gw_role_rules == $'apps|deployments|create,delete,get,patch|\ngateway.networking.k8s.io|gateways/status|patch|\npolicy|poddisruptionbudgets|create,delete,get,patch|\n|services|create,delete,get,patch|' ]] \
  || fail "gw_21: ClusterRole/mimic-gateway rules differ from gateways/status patch + deployments/services/poddisruptionbudgets"
[[ $(yq -r 'select(.kind == "ClusterRole" and (.rules[]?.resources[]? == "gateways/status")) | .metadata.name' "$tmp/gw-on.yaml" | sort -u) == "mimic-gateway" ]] \
  || fail "gw_21: gateways/status must appear only in ClusterRole/mimic-gateway"
[[ $(yq -r 'select(.kind == "RoleBinding" and .metadata.name == "mimic-gateway") | .metadata.namespace + " " + .roleRef.kind + "/" + .roleRef.name + " " + (.subjects | length | tostring) + " " + .subjects[0].kind + "/" + .subjects[0].namespace + "/" + .subjects[0].name' "$tmp/gw-on.yaml" | grep -vx -- '---') \
  == $'edge ClusterRole/mimic-gateway 1 ServiceAccount/mimic-system/mimic-controller\nshop ClusterRole/mimic-gateway 1 ServiceAccount/mimic-system/mimic-controller' ]] \
  || fail "gw_21: the RoleBindings of mimic-gateway are not one in edge and one in shop"
[[ -z $(yq -r 'select(.kind == "ClusterRoleBinding" and .roleRef.name == "mimic-gateway") | .metadata.name' "$tmp/gw-on.yaml") ]] \
  || fail "gw_21: a ClusterRoleBinding binds mimic-gateway"
[[ $(yq -r 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-gateway") | .spec.failurePolicy + " " + (.spec.matchConditions | length | tostring) + " " + .spec.matchConditions[0].expression + " " + (.spec.matchConstraints.resourceRules | length | tostring) + " " + ([.spec.matchConstraints.resourceRules[].operations | join(",")] | unique | join(";"))' "$tmp/gw-on.yaml") \
  == 'Fail 1 request.userInfo.username == "system:serviceaccount:mimic-system:mimic-controller" 3 CREATE,UPDATE,DELETE' ]] \
  || fail "gw_21: the policy is not failurePolicy Fail with the controller's account and three resources on three operations"
[[ $(yq -r 'select(.kind == "ValidatingAdmissionPolicyBinding" and .metadata.name == "mimic-gateway") | .spec.policyName + " " + (.spec.validationActions | join(","))' "$tmp/gw-on.yaml") == "mimic-gateway Deny" ]] \
  || fail "gw_21: the policy binding is not mimic-gateway with [Deny]"
for want in "ghcr.io/thaliph/mimic@$digest" "['edge', 'shop']" "'ClusterIP'" "<= 10" '{"limits":{"memory":"448Mi"},"requests":{"cpu":"100m","memory":"128Mi"}}' \
  "e.name == 'MIMIC_MAX_CONNECTIONS' && has(e.value) && e.value == '512'"; do
  grep -qF -- "$want" <<<"$(gw_policy "$tmp/gw-on.yaml")" || fail "gw_21: the policy does not hold $want"
done
# #575: exact label sets, the annotation rule and the key allowlists, each a rule of its own (spec 7.10).
gw_rule() { # gw_rule <render file> <message part>: the expression of the policy rule whose message holds the part
  yq -r 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-gateway") | .spec.validations[] | select(.message | contains("'"$2"'")) | .expression' "$1"
}
gw_holds() { # gw_holds <render file> <message part> <expression part>...: that rule exists and holds each part
  local file=$1 message=$2 rule; shift 2
  rule=$(gw_rule "$file" "$message")
  [[ -n $rule ]] || fail "gw_21: the policy has no rule '$message'"
  for want in "$@"; do grep -qF -- "$want" <<<"$rule" || fail "gw_21: the rule '$message' does not hold $want"; done
}
gw_holds "$tmp/gw-on.yaml" "metadata.labels must be exactly" "variables.labels.all(k, k in ['app.kubernetes.io/managed-by', 'app.kubernetes.io/name', 'gateway.networking.k8s.io/gateway-class-name', 'gateway.networking.k8s.io/gateway-name', 'mimic.platform.io/gateway'])" "size(variables.labels) == 5"
gw_holds "$tmp/gw-on.yaml" "metadata.finalizers" "!has(variables.target.metadata.finalizers)"
gw_holds "$tmp/gw-on.yaml" "spec.template.metadata.labels must be exactly" "['app.kubernetes.io/name', 'mimic.platform.io/gateway', 'mimic.platform.io/inject']" "size(variables.spec.template.metadata.labels) == 3"
gw_holds "$tmp/gw-on.yaml" "spec.template.metadata keys" "variables.spec.template.metadata.all(k, k in ['labels', 'annotations']" \
  "k == 'creationTimestamp' && dyn(variables.spec.template.metadata.creationTimestamp) == null"
# A CEL map literal holds one value type: the API server refuses a policy that mixes them without dyn().
gw_holds "$tmp/gw-on.yaml" "the pod securityContext must be exactly" "{'runAsNonRoot': dyn(true), 'runAsUser': dyn(65532), 'runAsGroup': dyn(65532)" "'fsGroup': dyn(65532)" "has(variables.pod.volumes) && variables.pod.volumes.exists(v, v.name != 'mimic-token')"
gw_holds "$tmp/gw-on.yaml" "the container securityContext must be exactly" "{'allowPrivilegeEscalation': dyn(false), 'readOnlyRootFilesystem': dyn(true)"
gw_holds "$tmp/gw-on.yaml" "topologySpreadConstraints must be exactly" "'maxSkew': dyn(1)"
gw_holds "$tmp/gw-on.yaml" "objects: metadata.annotations" "!has(object.metadata.annotations)" "request.operation == 'UPDATE'" "oldObject.metadata.annotations[k] == object.metadata.annotations[k]" "k in variables.admitted"
gw_holds "$tmp/gw-on.yaml" "spec.template.metadata.annotations" "request.operation == 'UPDATE'" "variables.oldSpec.template.metadata.annotations[k] == variables.spec.template.metadata.annotations[k]" "k in variables.admitted"
gw_holds "$tmp/gw-on.yaml" "deployment: spec keys" "variables.spec.all(k, k in ['replicas', 'selector', 'strategy', 'template', 'revisionHistoryLimit', 'progressDeadlineSeconds'])"
gw_holds "$tmp/gw-on.yaml" "deployment: pod spec keys" "variables.pod.all(k, k in ['containers', 'volumes', 'automountServiceAccountToken', 'enableServiceLinks', 'securityContext', 'topologySpreadConstraints', 'dnsPolicy', 'restartPolicy', 'terminationGracePeriodSeconds', 'schedulerName'])"
gw_holds "$tmp/gw-on.yaml" "deployment: container keys" "variables.container.all(k, k in ['name', 'image', 'command', 'env', 'ports', 'volumeMounts', 'readinessProbe', 'livenessProbe', 'resources', 'securityContext', 'imagePullPolicy', 'terminationMessagePath', 'terminationMessagePolicy'])"
gw_holds "$tmp/gw-on.yaml" "deployment: env names" "['MIMIC_CONTROLLER_CA', 'MIMIC_CONTROLLER_URL', 'MIMIC_GATEWAY_NAME', 'MIMIC_GATEWAY_PORTS', 'MIMIC_LOG', 'MIMIC_MAX_CONNECTIONS', 'MIMIC_ROLE']" "size(variables.container.env.filter(e, e.name == n)) == 1" "MIMIC_GATEWAY_HTTPS_PORTS" "size(variables.container.env) == 7 + size(variables.container.env.filter(e, e.name == 'MIMIC_GATEWAY_HTTPS_PORTS'))" "size(bytes(e.value)) <= 384" "size(bytes(e.value)) <= 16384" "startsWith('-----BEGIN CERTIFICATE-----')" "e.name == 'MIMIC_CONTROLLER_URL'" "e.name == 'MIMIC_GATEWAY_NAME' && has(e.value) && e.value == variables.v"
gw_holds "$tmp/gw-on.yaml" "deployment: volumes" "v.name == 'mimic-token'" "size(variables.pod.volumes.filter(v, v.name == 'mimic-token')) == 1" "audience == 'mimic.platform.io'" "expirationSeconds == 3600" "path == 'token'" "mountPath == '/var/run/secrets/mimic.platform.io'" "m.readOnly == true" "^mimic-cert-(0|[1-9]|1[0-5])$" "!v.secret.secretName.contains('/')" "has(v.secret)" "defaultMode == 288" "tls.crt" "tls.key" "/var/run/mimic/certs/" "size(variables.pod.volumes) <= 17"
[[ -z $(yq -r 'select(.kind == "ClusterRole" and .metadata.name == "mimic-gateway") | .rules[] | select(.resources[]? == "secrets") | .resources[]' "$tmp/gw-on.yaml") ]] \
  || fail "gw_115: ClusterRole/mimic-gateway has a rule on secrets"
gw_holds "$tmp/gw-on.yaml" "deployment: container port keys" "p.all(k, k in ['containerPort', 'name', 'protocol'])"
gw_holds "$tmp/gw-on.yaml" "deployment: readinessProbe keys" "variables.container.readinessProbe.httpGet.all(k, k in ['path', 'port', 'scheme'])"
gw_holds "$tmp/gw-on.yaml" "service: spec keys" "variables.spec.all(k, k in ['type', 'selector', 'ports', 'sessionAffinity', 'internalTrafficPolicy', 'clusterIP', 'clusterIPs', 'ipFamilies', 'ipFamilyPolicy'])"
gw_holds "$tmp/gw-on.yaml" "service: port keys" "p.all(k, k in ['name', 'port', 'targetPort', 'protocol', 'nodePort'])"
gw_holds "$tmp/gw-on.yaml" "service: clusterIP" "request.operation == 'CREATE'" "variables.oldSpec.clusterIP"
gw_holds "$tmp/gw-on.yaml" "service: nodePort" "request.operation == 'CREATE'" "variables.oldSpec.ports.all(o, o.port != p.port || !has(o.nodePort) || o.nodePort == p.nodePort)"
gw_holds "$tmp/gw-on.yaml" "poddisruptionbudget: spec keys" "variables.spec.all(k, k in ['selector', 'maxUnavailable'])"
[[ $(yq -r 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-gateway") | .spec.variables[] | select(.name == "admitted") | .expression' "$tmp/gw-on.yaml") == '[]' ]] \
  || fail "gw_21: the admitted annotations are not [] by default"
gw_on --set 'gateway.admittedAnnotations={cloud.google.com/neg}' > "$tmp/gw-annotations.yaml"
[[ $(yq -r 'select(.kind == "ValidatingAdmissionPolicy" and .metadata.name == "mimic-gateway") | .spec.variables[] | select(.name == "admitted") | .expression' "$tmp/gw-annotations.yaml") == "['cloud.google.com/neg']" ]] \
  || fail "gw_21: the admitted annotations do not follow gateway.admittedAnnotations"
[[ $(gw_env MIMIC_GATEWAY_NAMESPACES "$tmp/gw-on.yaml") == edge,shop ]] || fail "gw_21: MIMIC_GATEWAY_NAMESPACES is not edge,shop"
[[ $(gw_env MIMIC_GATEWAY_SERVICE_TYPE "$tmp/gw-on.yaml") == ClusterIP ]] || fail "gw_21: MIMIC_GATEWAY_SERVICE_TYPE is not ClusterIP"
[[ $(gw_env MIMIC_GATEWAY_MAX_REPLICAS "$tmp/gw-on.yaml") == 10 ]] || fail "gw_21: MIMIC_GATEWAY_MAX_REPLICAS is not 10"
[[ $(gw_env MIMIC_GATEWAY_RESOURCES "$tmp/gw-on.yaml") == '{"limits":{"memory":"448Mi"},"requests":{"cpu":"100m","memory":"128Mi"}}' ]] \
  || fail "gw_21: MIMIC_GATEWAY_RESOURCES is not the resources as JSON"
[[ $(gw_env MIMIC_GATEWAY_MAX_CONNECTIONS "$tmp/gw-on.yaml") == 512 ]] || fail "gw_21: MIMIC_GATEWAY_MAX_CONNECTIONS is not 512"
gw_on --set gateway.serviceType=LoadBalancer --set gateway.maxReplicas=3 --set gateway.resources.limits.memory=2Gi \
  --set gateway.maxConnections=2000 > "$tmp/gw-vals.yaml"
[[ $(gw_env MIMIC_GATEWAY_SERVICE_TYPE "$tmp/gw-vals.yaml") == LoadBalancer && $(gw_env MIMIC_GATEWAY_MAX_REPLICAS "$tmp/gw-vals.yaml") == 3 \
  && $(gw_env MIMIC_GATEWAY_RESOURCES "$tmp/gw-vals.yaml") == *'"memory":"2Gi"'* && $(gw_env MIMIC_GATEWAY_MAX_CONNECTIONS "$tmp/gw-vals.yaml") == 2000 ]] \
  || fail "gw_21: the controller variables do not follow the gateway values"
for want in "'LoadBalancer'" "<= 3" "2Gi" "e.value == '2000'"; do
  grep -qF -- "$want" <<<"$(gw_policy "$tmp/gw-vals.yaml")" || fail "gw_21: the policy does not follow the gateway values ($want)"
done
gw_holds "$tmp/gw-vals.yaml" "service: spec keys" "variables.spec.all(k, k in ['type', 'selector', 'ports', 'sessionAffinity', 'internalTrafficPolicy', 'externalTrafficPolicy', 'allocateLoadBalancerNodePorts', 'clusterIP', 'clusterIPs', 'ipFamilies', 'ipFamilyPolicy'])"
gw_on --set gateway.serviceType=NodePort > "$tmp/gw-nodeport.yaml"
gw_holds "$tmp/gw-nodeport.yaml" "service: spec keys" "variables.spec.all(k, k in ['type', 'selector', 'ports', 'sessionAffinity', 'internalTrafficPolicy', 'externalTrafficPolicy', 'clusterIP', 'clusterIPs', 'ipFamilies', 'ipFamilyPolicy'])"
echo "gw_21: default render without gateway objects; GatewayClass, namespaced RBAC, policy and variables with gateway.enabled"

# refuse <message part> <helm flags...>: helm template of the gateway render with one fault fails with the message.
gw_refuse() {
  local want=$1; shift
  if "$@" > /dev/null 2> "$tmp/gw-err"; then fail "gw_22: no failure for $want"; fi
  grep -qF -- "$want" "$tmp/gw-err" || fail "gw_22: the failure does not name $want: $(cat "$tmp/gw-err")"
}
gw_refuse "needs mesh.enabled" gw_on --set mesh.enabled=false
gw_refuse "needs image.digest" gw_on --set image.digest=""
gw_refuse "gateway.namespaces" gw_on --set gateway.namespaces=null
gw_refuse "excluded by the webhook" gw_on --set 'gateway.namespaces={kube-system}'
gw_refuse "excluded by the webhook" gw_on --set 'gateway.namespaces={mimic-system}'
gw_refuse "Gateway API CRDs" render --set gateway.enabled=true --set image.digest="$digest" --set 'gateway.namespaces={shop}' --api-versions gateway.networking.k8s.io/v1/GatewayClass
gw_refuse "Gateway API CRDs" render --set gateway.enabled=true --set image.digest="$digest" --set 'gateway.namespaces={shop}' --api-versions gateway.networking.k8s.io/v1/Gateway
gw_refuse "gateway.serviceType" gw_on --set gateway.serviceType=ExternalName
gw_refuse "gateway.serviceType" gw_on --set gateway.serviceType=clusterip
gw_refuse "needs mesh.enabled" gw_on --set mesh.enabled=false --set image.digest="" --set gateway.namespaces=null
# #574, #745: the memory budget, maxConnections x 768 KiB + 48 MiB, must fit limits.memory.
gw_refuse "gateway.resources: unknown key" gw_on --set 'gateway.resources.claims[0].name=gpu'
gw_refuse "gateway.resources: unknown key" gw_on --set gateway.resources.cpu=1
gw_refuse "gateway.resources needs limits.memory" gw_on --set gateway.resources.limits=null
gw_refuse "gateway.maxConnections 2000" gw_on --set gateway.maxConnections=2000
gw_refuse "gateway.maxConnections 513" gw_on --set gateway.maxConnections=513 --set gateway.resources.limits.memory=432Mi
gw_refuse "gateway.maxConnections 534" gw_on --set gateway.maxConnections=534
gw_refuse "gateway.maxConnections 512" gw_on --set gateway.resources.limits.memory=431Mi
gw_refuse "gateway.maxConnections" gw_on --set gateway.maxConnections=0
gw_refuse "gateway.maxConnections" gw_on --set gateway.maxConnections=1000001 --set gateway.resources.limits.memory=1Ti
gw_refuse "gateway.resources.limits.memory" gw_on --set gateway.resources.limits.memory=0.5Gi
gw_on --set gateway.maxConnections=533 > /dev/null || fail "gw_22: 533 connections in the default 448Mi fail"
gw_on --set gateway.maxConnections=512 --set gateway.resources.limits.memory=432Mi > /dev/null || fail "gw_22: 512 connections in 432Mi, exactly the budget, fail"
echo "gw_22: each missing prerequisite, a bad serviceType and a cap over the memory budget fail helm template, the first check in order"
# AEX-04 (#709): the controller has MIMIC_ENVIRONMENT only when the value `environment` is set.
env_vars() { # env_vars [helm flags...]: the names of the controller variables, one line each
  render "$@" | yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].env[].name'
}
[[ -z $(env_vars | grep -x MIMIC_ENVIRONMENT) ]] || fail "aex_04: the default render has MIMIC_ENVIRONMENT"
[[ $(mesh_env MIMIC_ENVIRONMENT --set environment=prod) == prod ]] || fail "aex_04: environment=prod does not render MIMIC_ENVIRONMENT=prod"
[[ -z $(env_vars --set environment= | grep -x MIMIC_ENVIRONMENT) ]] || fail "aex_04: an empty environment renders MIMIC_ENVIRONMENT"
lint environment --set environment=prod
echo "aex_04: environment renders MIMIC_ENVIRONMENT on the controller, and only when it is set"

# VM-07 (#586): external VM listener values, Service, NetworkPolicy, CRD schema, and RBAC parity.
[[ -z $(yq 'select(.kind == "Service" and .metadata.name == "mimic-vm-api")' "$tmp/default.yaml") ]] \
  || fail "vm_07: default render has Service mimic-vm-api"
[[ -z $(yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].ports[]?.name' "$tmp/default.yaml" | grep -x vm-api) ]] \
  || fail "vm_07: default render has container port vm-api"
[[ -z $(env_vars | grep -x MIMIC_VM_API_ADDR) ]] \
  || fail "vm_07: default render has MIMIC_VM_API_ADDR"
if render --set vm.enabled=true > /dev/null 2> "$tmp/vm-err"; then
  fail "vm_07: vm.enabled=true without vm.sourceRanges did not fail"
fi
grep -qF "vm.sourceRanges" "$tmp/vm-err" \
  || fail "vm_07: failure without vm.sourceRanges does not name vm.sourceRanges: $(cat "$tmp/vm-err")"
lint vm --set vm.enabled=true --set 'vm.sourceRanges={10.0.0.0/8}'
render --set vm.enabled=true --set 'vm.sourceRanges={10.0.0.0/8}' > "$tmp/vm-lb.yaml"
vm_svc=$(yq 'select(.kind == "Service" and .metadata.name == "mimic-vm-api")' "$tmp/vm-lb.yaml")
[[ -n $vm_svc ]] || fail "vm_07: missing Service mimic-vm-api"
[[ $(printf '%s\n' "$vm_svc" | yq -o=json -I=0 '[.spec.type, .spec.externalTrafficPolicy, .spec.loadBalancerSourceRanges, (.spec.ports | map([.name, .port, .targetPort, .protocol]))]') == '["LoadBalancer","Local",["10.0.0.0/8"],[["vm-api",8445,"vm-api","TCP"]]]' ]] \
  || fail "vm_07: Service mimic-vm-api shape mismatch: $vm_svc"
[[ $(mesh_env MIMIC_VM_API_ADDR --set vm.enabled=true --set 'vm.sourceRanges={10.0.0.0/8}') == "0.0.0.0:8445" ]] \
  || fail "vm_07: MIMIC_VM_API_ADDR is not 0.0.0.0:8445"
[[ $(yq -r 'select(.kind == "Deployment" and .metadata.name == "mimic-controller") | .spec.template.spec.containers[0].ports[] | select(.name == "vm-api") | (.containerPort | tostring) + "/" + .protocol' "$tmp/vm-lb.yaml") == "8445/TCP" ]] \
  || fail "vm_07: controller container port vm-api is not 8445/TCP"
vm_np_rule=$(yq -o=json -I=0 'select(.kind == "NetworkPolicy" and .metadata.name == "mimic-controller") | .spec.ingress[] | select(.ports[]?.port == 8445)' "$tmp/vm-lb.yaml")
[[ $vm_np_rule == '{"from":[{"ipBlock":{"cidr":"10.0.0.0/8"}}],"ports":[{"port":8445,"protocol":"TCP"}]}' ]] \
  || fail "vm_07: controller NetworkPolicy rule for 8445 mismatch: $vm_np_rule"
render --set vm.enabled=true --set 'vm.sourceRanges={10.0.0.0/8}' --set vm.service.type=NodePort > "$tmp/vm-np.yaml"
[[ $(yq 'select(.kind == "Service" and .metadata.name == "mimic-vm-api") | .spec | has("loadBalancerSourceRanges")' "$tmp/vm-np.yaml") == "false" ]] \
  || fail "vm_07: NodePort Service has loadBalancerSourceRanges"
# A LoadBalancer Service has a node port too, and loadBalancerSourceRanges does not filter it.
for vm_type in LoadBalancer NodePort; do
  if render --set vm.enabled=true --set 'vm.sourceRanges={10.0.0.0/8}' --set "vm.service.type=$vm_type" --set networkPolicy.enabled=false > /dev/null 2> "$tmp/vm-err"; then
    fail "vm_07: $vm_type with networkPolicy.enabled=false did not fail"
  fi
  grep -qF "vm.service.type" "$tmp/vm-err" && grep -qF "networkPolicy.enabled" "$tmp/vm-err" \
    || fail "vm_07: the $vm_type error without a NetworkPolicy does not name vm.service.type and networkPolicy.enabled: $(cat "$tmp/vm-err")"
done
render --set vm.enabled=true --set 'vm.sourceRanges={10.0.0.0/8}' --set vm.service.type=NodePort --set networkPolicy.enabled=true > /dev/null \
  || fail "vm_07: NodePort with networkPolicy.enabled=true failed"
[[ $(yq -r '.vm.enabled' deploy/helm/mimic/values-production.yaml) == "false" ]] \
  || fail "vm_07: values-production.yaml does not set vm.enabled: false"
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.spec.properties.vm | [.type, .required, .properties.serviceAccountName.minLength, .properties.serviceAccountName.maxLength, .properties.serviceAccountName.pattern]') == '["object",["serviceAccountName"],1,253,"^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$"]' ]] \
  || fail "vm_07: MimicWorkload CRD spec.vm schema mismatch"
[[ $(printf '%s\n' "$crd_props" | yq -o=json -I=0 '.status.properties.mode.properties | [.instances.type, .instances.format, (.instances | has("default")), .otherInstances.type, .otherInstances.format, (.otherInstances | has("default"))]') == '["integer","int64",false,"integer","int64",false]' ]] \
  || fail "vm_07: MimicWorkload CRD status.mode.{instances,otherInstances} schema mismatch"
echo "vm_07: VM listener values, Service, NetworkPolicy, NodePort guard, values-production.yaml, and CRD schema"

# DCP-04 (#585): the keys that the parser of the workloads file accepts in `spec` are the properties of `spec` in the
# MimicWorkload CRD, without `vm` and its children, which local mode refuses.
printf '%s\n' "$crd_props" | yq -o=json -I=0 '.spec' | jq -r '
  def keys_of($path): (.properties // {} | to_entries[] | "\($path).\(.key)" as $key | $key, (.value | keys_of($key))),
    (.items // empty | keys_of($path));
  del(.properties.vm) | keys_of("spec")' | LC_ALL=C sort > "$tmp/spec-keys.txt"
[[ -s $tmp/spec-keys.txt ]] || fail "dcp_04: the MimicWorkload CRD has no property of spec"
diff -u crates/mimic-core/src/local/spec_keys.txt "$tmp/spec-keys.txt" \
  || fail "dcp_04: local::WorkloadsFile and the MimicWorkload CRD do not have the same keys of spec"
echo "dcp_04: the parser of the workloads file accepts the keys of spec of the MimicWorkload CRD, without vm"

# CHT-10: the rules of every Role and ClusterRole of the chart are the rules of scripts/rbac-allowlist.txt, no more and no
# fewer. Six renders: five of CHT-10 (see CHT-10 in the spec), plus gw-on of GW-21 (the rules of the gateway).
rbac_rules() { # rbac_rules <rendered file>: "Kind/name|apiGroups|resources|verbs|resourceNames" per rule, each list sorted
  yq -o=json -I0 'select(.kind == "Role" or .kind == "ClusterRole") | [.kind + "/" + .metadata.name, .rules]' "$1" \
    | jq -r '.[0] as $r | .[1][]? | [$r] + [.apiGroups, .resources, .verbs, .resourceNames | (. // []) | sort | join(",")] | join("|")'
}
render --set loadTest.enabled=true --set image.digest="$digest" --set valkey.ha.enabled=true --set valkey.metrics.enabled=true \
  --set metrics.podMonitor.enabled=true --set monitoring.prometheus.enabled=true --set monitoring.grafana.enabled=true \
  --set monitoring.dashboards.enabled=true > "$tmp/rbac-all.yaml"
render --set monitoring.prometheus.enabled=true --set 'monitoring.prometheus.namespaces[0]=apps' > "$tmp/rbac-ns.yaml"
render --set mesh.enabled=false --set loadTest.enabled=true --set image.digest="$digest" > "$tmp/rbac-nomesh.yaml"
for f in default prod rbac-all rbac-ns rbac-nomesh gw-on; do rbac_rules "$tmp/$f.yaml"; done | sort -u > "$tmp/rbac-got.txt"
diff -u <(rbac_rules "$tmp/default.yaml" | sort -u) <(rbac_rules "$tmp/vm-lb.yaml" | sort -u) \
  || fail "vm_07: RBAC differs with vm.enabled=true"
sed -e '/^[[:space:]]*#/d' -e '/^[[:space:]]*$/d' scripts/rbac-allowlist.txt | sort -u > "$tmp/rbac-want.txt"
[[ -s $tmp/rbac-got.txt ]] || fail "cht_10: the render has no Role or ClusterRole rule"
extra=$(comm -23 "$tmp/rbac-got.txt" "$tmp/rbac-want.txt"); missing=$(comm -13 "$tmp/rbac-got.txt" "$tmp/rbac-want.txt")
[[ -z $extra ]] || fail "cht_10: rule not in scripts/rbac-allowlist.txt (role|apiGroups|resources|verbs|resourceNames): $(tr '\n' ';' <<<"$extra") update scripts/rbac-allowlist.txt on purpose"
[[ -z $missing ]] || fail "cht_10: rule of scripts/rbac-allowlist.txt that no render has: $(tr '\n' ';' <<<"$missing") update scripts/rbac-allowlist.txt"
echo "cht_10: the Role and ClusterRole rules are the rules of scripts/rbac-allowlist.txt"

# LDT-21 (#970): MimicLoadTest spec.thresholds schema and immutability CEL rule.
lt_spec=$(yq -o=json -I=0 'select(.kind == "CustomResourceDefinition" and .metadata.name == "mimicloadtests.mimic.platform.io") | .spec.versions[0].schema.openAPIV3Schema.properties.spec' "$tmp/load.yaml")
[[ -n $lt_spec ]] || fail "ldt_21: MimicLoadTest CRD not rendered with loadTest.enabled=true"
for f in maxRefusalPercent maxErrorPercent; do
  [[ $(jq -c ".properties.thresholds.properties.$f | [.type, .minimum, .maximum]" <<<"$lt_spec") == '["integer",0,100]' ]] \
    || fail "ldt_21: spec.thresholds.$f is not an integer of 0 to 100"
done
jq -e '."x-kubernetes-validations"[0].rule | contains("self.thresholds")' <<<"$lt_spec" >/dev/null \
  || fail "ldt_21: spec.thresholds is missing from MimicLoadTest immutability CEL rule"
echo "ldt_21: MimicLoadTest spec.thresholds schema and immutability rule match spec"

# CRV-01 (#930): each CRD of mimic lists v1alpha1 (served, stored) and v1 (listed only), with one schema.
crv_01() { # crv_01 <rendered file>: prints one line for each CRD that breaks a rule, and the number of CRDs on the last line
  yq -o=json -I=0 'select(.kind == "CustomResourceDefinition" and .spec.group == "mimic.platform.io")' "$1" | jq -rs '
    (.[] | .metadata.name as $n | .spec
      | (if [.versions[] | [.name, .served, .storage]] != [["v1alpha1", true, true], ["v1", false, false]]
          then "\($n): the versions are not v1alpha1 (served, stored) and v1 (listed only)" else empty end),
        (if ([.versions[] | del(.name, .served, .storage)] | unique | length) != 1
          then "\($n): the schema, the subresources or the printer columns of the two versions are different" else empty end),
        (if any(.versions[]; has("deprecated") or has("deprecationWarning")) then "\($n): a version is deprecated" else empty end),
        (if (.conversion.strategy // "None") != "None" then "\($n): the conversion strategy is not None" else empty end)),
    length'
}
crv_out=$(crv_01 "$tmp/load.yaml")
[[ $crv_out == 3 ]] || fail "crv_01: the render with the load test does not have 3 good CRDs: $crv_out"
# The check itself: one different description of one version of one CRD makes it fail.
for crd in mimicworkloads mimicconfigs mimicloadtests; do
  CRD="$crd.mimic.platform.io" yq '(select(.kind == "CustomResourceDefinition" and .metadata.name == strenv(CRD))
    | .spec.versions[1].schema.openAPIV3Schema.properties.spec.description) = "other"' "$tmp/load.yaml" > "$tmp/crv-bad.yaml"
  [[ $(crv_01 "$tmp/crv-bad.yaml") == "$crd.mimic.platform.io: the schema,"* ]] \
    || fail "crv_01: the check accepts a different description in one version of $crd"
done
echo "crv_01: the 3 CRDs list v1alpha1 (served, stored) and v1 (listed only) with one schema"

# CRV-03 (#930): the conditions of MimicConfig have the schema of the conditions of MimicWorkload, descriptions aside.
crv_conditions() { # crv_conditions <crd>: the schema of status.conditions in the default render, without the descriptions
  CRD="$1.mimic.platform.io" yq -o=json -I=0 'select(.kind == "CustomResourceDefinition" and .metadata.name == strenv(CRD))
    | .spec.versions[0].schema.openAPIV3Schema.properties.status.properties.conditions' "$tmp/default.yaml" \
    | jq -cS 'del(.. | .description?)'
}
[[ $(crv_conditions mimicworkloads) == '{"items":{'* ]] || fail "crv_03: the MimicWorkload CRD has no status.conditions"
[[ $(crv_conditions mimicconfigs) == "$(crv_conditions mimicworkloads)" ]] \
  || fail "crv_03: status.conditions of MimicConfig and of MimicWorkload have different schemas"
echo "crv_03: status.conditions of MimicConfig has the schema of MimicWorkload"

# CRV-04 (#930): status.results of MimicLoadTest has a schema, whose leaves are those of the JSON of
# mimic-core load::summary (results_keys.txt, compared with the JSON by the unit test crv_04).
lt_results=$(yq -o=json -I=0 'select(.kind == "CustomResourceDefinition" and .metadata.name == "mimicloadtests.mimic.platform.io")
  | .spec.versions[0].schema.openAPIV3Schema.properties.status.properties.results' "$tmp/load.yaml")
[[ $lt_results != *x-kubernetes-preserve-unknown-fields* && $lt_results != *additionalProperties* ]] \
  || fail "crv_04: status.results of MimicLoadTest keeps unknown fields"
jq -r 'def leaves($path): if .type == "object" then (.properties | to_entries[] | .key as $key | .value | leaves("\($path).\($key)"))
    elif .type == "array" then (.items | leaves("\($path)[]")) else "\($path) \(.type)" end;
  leaves("results")' <<<"$lt_results" | LC_ALL=C sort > "$tmp/results-keys.txt"
diff -u crates/mimic-core/src/load/results_keys.txt "$tmp/results-keys.txt" \
  || fail "crv_04: load::summary and the MimicLoadTest CRD do not have the same fields of status.results"
echo "crv_04: status.results of MimicLoadTest has the fields of load::summary, and no other"

# CRV-05 (#930): the script that compares the CRDs with the frozen schemas of v1. deploy/helm/golden/crd-v1/ comes with
# the step Serve of §7.16; until then, only its unit tests run.
python3 -I scripts/test_check_crd_compat.py >/dev/null 2>&1 || fail "crv_05: scripts/test_check_crd_compat.py"
echo "crv_05: the unit tests of scripts/check-crd-compat.py pass"

echo "chart checks passed"
