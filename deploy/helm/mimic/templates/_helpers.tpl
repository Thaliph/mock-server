{{- define "mimic.labels" -}}
app.kubernetes.io/part-of: mimic
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version }}
{{- end -}}

{{- define "mimic.image" -}}
{{- if .Values.image.digest -}}
{{ .Values.image.repository }}@{{ .Values.image.digest }}
{{- else -}}
{{ .Values.image.repository }}:{{ .Values.image.tag | default .Chart.AppVersion }}
{{- end -}}
{{- end -}}

{{- define "mimic.initImage" -}}
{{- $img := .Values.inject.initImage -}}
{{- if $img.digest -}}
{{ $img.repository }}@{{ $img.digest }}
{{- else -}}
{{ $img.repository }}:{{ $img.tag | default .Chart.AppVersion }}
{{- end -}}
{{- end -}}

{{/* Names shared by the controller, the webhook configuration and the RBAC (spec §7.1, §11). */}}
{{- define "mimic.webhookSecret" -}}
{{ .Release.Name }}-webhook-tls
{{- end -}}

{{/*
The namespaces that mimic never injects (spec §7.1), as a JSON list. The mesh policy excludes the same ones (§7.13).
*/}}
{{- define "mimic.excludedNamespaces" -}}
{{ list "kube-system" "kube-public" "kube-node-lease" .Release.Namespace | toJson }}
{{- end -}}

{{/*
Whether a pod has a mark or the label of a gateway, and whether a map of a binding has a key that the API server copies to the
pod, in CEL (spec §7.13 "Marks"). The argument is the expression of the object or of the map. The match conditions of the policy
run before its variables exist, so these templates give the repeated parts.
*/}}
{{- define "mimic.meshMarked" -}}
(has({{ . }}.metadata.annotations) && 'mimic.platform.io/mesh-application' in {{ . }}.metadata.annotations)
|| (has({{ . }}.metadata.labels) && ['mimic.platform.io/mesh-tls', 'mimic.platform.io/gateway'].exists(k, k in {{ . }}.metadata.labels))
{{- end -}}
{{- define "mimic.meshBindingKeys" -}}
(has({{ . }}) && ['mimic.platform.io/mesh-application', 'mimic.platform.io/mesh-tls', 'mimic.platform.io/application', 'mimic.platform.io/gateway'].exists(k, k in {{ . }}))
{{- end -}}

{{/* mesh.trustedSchedulers as a list of CEL strings: a JSON string is a CEL string (spec §7.13 "Marks"). */}}
{{- define "mimic.meshTrustedSchedulers" -}}
{{- $names := .Values.mesh.trustedSchedulers -}}
{{- if not (kindIs "slice" $names) -}}
{{- fail "mesh.trustedSchedulers must be a list of user names" -}}
{{- end -}}
{{- range $names -}}
{{- if not (and (kindIs "string" .) (trim (. | toString))) -}}
{{- fail (printf "mesh.trustedSchedulers: %s is not a user name" (toJson .)) -}}
{{- end -}}
{{- end -}}
{{ toJson $names }}
{{- end -}}

{{/* The Secret holding the TLS seed the per-deployment root CAs derive from (spec §5). */}}
{{- define "mimic.tlsCaSecret" -}}
{{ .Release.Name }}-tls-ca
{{- end -}}

{{/* The Secret holding the authority that signs the mesh certificates (spec §7.13). */}}
{{- define "mimic.meshCaSecret" -}}
{{ .Release.Name }}-mesh-ca
{{- end -}}

{{/*
MIMIC_MESH_TLS (spec §7.13 "Values that are not delivered"): only off today. YAML reads off without quotes as
false. The check does not depend on mesh.enabled.
*/}}
{{- define "mimic.meshTlsMode" -}}
{{- $mode := toString .Values.mesh.tls.mode -}}
{{- if has $mode (list "permissive" "strict") -}}
{{- fail (printf "mesh.tls.mode %s is not delivered yet: the value must be off" $mode) -}}
{{- else if not (has $mode (list "off" "false")) -}}
{{- fail (printf "mesh.tls.mode must be off, not %q" $mode) -}}
{{- end -}}
off
{{- end -}}

{{/* MIMIC_MESH_TRUST_DOMAIN (spec §10.2): the names that the controller accepts. */}}
{{- define "mimic.meshTrustDomain" -}}
{{- $name := toString .Values.mesh.tls.trustDomain -}}
{{- if not (regexMatch "^[a-z0-9._-]{1,253}$" $name) -}}
{{- fail (printf "mesh.tls.trustDomain must be 1 to 253 characters of a-z, 0-9, ., - and _, not %q" $name) -}}
{{- end -}}
{{ $name }}
{{- end -}}

{{/*
CEL projection of the webhooks of the injector configuration without clientConfig.caBundle
(spec §11). The argument is the root variable, "object" or "oldObject". Optional fields are
guarded with has(); dyn() keeps the map literal heterogeneous.
*/}}
{{- define "mimic.webhookProjection" -}}
{{ . }}.webhooks.map(w, {
  "name": dyn(w.name),
  "service": dyn(has(w.clientConfig.service) ? w.clientConfig.service : null),
  "url": dyn(has(w.clientConfig.url) ? w.clientConfig.url : null),
  "rules": dyn(has(w.rules) ? w.rules : null),
  "namespaceSelector": dyn(has(w.namespaceSelector) ? w.namespaceSelector : null),
  "objectSelector": dyn(has(w.objectSelector) ? w.objectSelector : null),
  "failurePolicy": dyn(has(w.failurePolicy) ? w.failurePolicy : null),
  "sideEffects": dyn(has(w.sideEffects) ? w.sideEffects : null),
  "reinvocationPolicy": dyn(has(w.reinvocationPolicy) ? w.reinvocationPolicy : null),
  "timeoutSeconds": dyn(has(w.timeoutSeconds) ? w.timeoutSeconds : null),
  "admissionReviewVersions": dyn(has(w.admissionReviewVersions) ? w.admissionReviewVersions : null),
  "matchPolicy": dyn(has(w.matchPolicy) ? w.matchPolicy : null)
})
{{- end -}}

{{- define "mimic.webhookConfiguration" -}}
{{ .Release.Name }}-injector
{{- end -}}

{{- define "mimic.controllerService" -}}
{{ .Release.Name }}-controller
{{- end -}}

{{- define "mimic.valkeyImage" -}}
{{ .Values.valkey.image.repository }}:{{ .Values.valkey.image.tag }}{{ with .Values.valkey.image.digest }}@{{ . }}{{ end }}
{{- end -}}

{{- define "mimic.valkeySecret" -}}
{{ .Values.valkey.existingSecret | default (printf "%s-valkey" .Release.Name) }}
{{- end -}}

{{/*
A memory quantity in bytes: (dict "name" <value path> "value" <quantity>). The quantity is a whole number with
an optional binary (Ki, Mi, Gi, Ti) or decimal (K, M, G, T) suffix, as Kubernetes writes it; else the chart
fails naming the value.
*/}}
{{- define "mimic.memoryBytes" -}}
{{- $limit := .value | toString -}}
{{- if not (regexMatch "^[1-9][0-9]*(Ki|Mi|Gi|Ti|K|M|G|T)?$" $limit) -}}
{{- fail (printf "%s %q is not a whole quantity such as 1Gi" .name $limit) -}}
{{- end -}}
{{- $num := regexFind "^[0-9]+" $limit -}}
{{- $unit := trimPrefix $num $limit -}}
{{- $multiplier := dict "" 1 "K" 1000 "M" 1000000 "G" 1000000000 "T" 1000000000000 "Ki" 1024 "Mi" 1048576 "Gi" 1073741824 "Ti" 1099511627776 -}}
{{- mul (int64 $num) (index $multiplier $unit) -}}
{{- end -}}

{{/*
Valkey maxmemory in bytes: 75 % of valkey.resources.limits.memory (spec §7.3).
*/}}
{{- define "mimic.valkeyMaxmemory" -}}
{{- $limit := required "valkey.resources.limits.memory is required" .Values.valkey.resources.limits.memory -}}
{{- $bytes := include "mimic.memoryBytes" (dict "name" "valkey.resources.limits.memory" "value" $limit) | int64 -}}
{{- div (mul $bytes 3) 4 -}}
{{- end -}}

{{/* Pod Security "restricted" container settings (spec §11). */}}
{{- define "mimic.containerSecurity" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
runAsNonRoot: true
capabilities:
  drop: [ALL]
seccompProfile:
  type: RuntimeDefault
{{- end -}}

{{- define "mimic.valkeyExporterImage" -}}
{{ .Values.valkey.metrics.image.repository }}:{{ .Values.valkey.metrics.image.tag }}{{ with .Values.valkey.metrics.image.digest }}@{{ . }}{{ end }}
{{- end -}}

{{/* The exporter's Secret: valkey.metrics.existingSecret (#399), else the chart's own (spec §10.7). */}}
{{- define "mimic.valkeyExporterSecret" -}}
{{ .Values.valkey.metrics.existingSecret | default (printf "%s-valkey-exporter" .Release.Name) }}
{{- end -}}

{{/*
loadTest.metricsFrom as JSON peers of the generator NetworkPolicy (spec §10.7): the value when set;
else, with metrics.podMonitor.enabled or the bundled Prometheus (monitoring.prometheus.enabled, #379), the namespace
peer of networkPolicy.metricsNamespaceSelector (the release namespace when that is empty); else none ("[]").
*/}}
{{- define "mimic.loadMetricsFrom" -}}
{{- if .Values.loadTest.metricsFrom -}}
{{- toJson .Values.loadTest.metricsFrom -}}
{{- else if or (include "mimic.podMonitorEnabled" .) .Values.monitoring.prometheus.enabled -}}
{{- $sel := .Values.networkPolicy.metricsNamespaceSelector | default (dict "matchLabels" (dict "kubernetes.io/metadata.name" .Release.Namespace)) -}}
{{- toJson (list (dict "namespaceSelector" $sel)) -}}
{{- else -}}
[]
{{- end -}}
{{- end -}}

{{/*
MIMIC_LOAD_NETWORK_POLICY of the controller (spec §10.2, §7.8): the peers of each run's generator
NetworkPolicy as JSON. metricsFrom is the same helper the load test admission policy reads
(mimic.loadMetricsFrom), so the two cannot diverge.
*/}}
{{- define "mimic.loadNetworkPolicy" -}}
{{- $controller := dict "app.kubernetes.io/instance" .Release.Name "app.kubernetes.io/name" "mimic-controller" -}}
{{- dict "controllerLabels" $controller "dnsNamespace" .Values.loadTest.dnsSelector.namespace "dnsLabels" .Values.loadTest.dnsSelector.podLabels "metricsFrom" (include "mimic.loadMetricsFrom" . | fromJsonArray) | toJson -}}
{{- end -}}

{{/* The host name of Valkey pod <i> with valkey.ha.enabled: what its Sentinel and its replica announce (spec §7.3, HA-13). */}}
{{- define "mimic.valkeyPodHost" -}}
{{ .root.Release.Name }}-valkey-{{ .index }}.{{ .root.Release.Name }}-valkey-headless.{{ .root.Release.Namespace }}.svc
{{- end -}}

{{/* MIMIC_VALKEY_SENTINELS: the 3 Sentinels, on port 26379. */}}
{{- define "mimic.valkeySentinels" -}}
{{- $hosts := list -}}
{{- range $i := until 3 -}}
{{- $hosts = append $hosts (printf "%s:26379" (include "mimic.valkeyPodHost" (dict "root" $ "index" $i))) -}}
{{- end -}}
{{ join "," $hosts }}
{{- end -}}
