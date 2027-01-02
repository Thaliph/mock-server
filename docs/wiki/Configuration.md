# Configuration

Three layers: the `MimicWorkload` (per deployment), the Helm values (per installation), and the
`MIMIC_*` environment variables (what the processes read). Configuration is environment variables
only; an invalid or missing required value stops the process at start with **exit code 2** and a
message naming the variable (`MIMIC_X="value": reason` or `MIMIC_X is required`).

Durations are `<n>ms`, `<n>s`, `<n>m`, `<n>h` or `<n>d` where the range says so. Sizes are `<n>`,
`<n>Ki`, `<n>Mi`.

## `MimicWorkload`

`apiVersion: mimic.platform.io/v1alpha1`, namespaced. Settings under `spec.tls` and `spec.discovery`
apply to pods **created afterwards**: run `kubectl rollout restart` after a change. When several
`MimicWorkload`s name the same Deployment, their lists are merged (sorted, deduplicated).

| Field | Type | Default | Constraints | Meaning |
|---|---|---|---|---|
| `spec.deployment` | string | required | DNS-1123 subdomain (max 253) or `*`, **immutable** | Deployment of the same namespace this resource selects, or `*` for a time-bounded namespace discovery policy (`spec.mode: mock` is forbidden on `*`). |
| `spec.mode` | `none` \| `discovery` \| `mock` | `none` | enum | `none` proxies and records nothing; `discovery` records; `mock` answers the outbound calls of the Deployment's pods from their recorded egress, and the switch is live. See [Mock mode](Mock-mode). |
| `spec.mock.latencyFactor` | number | `1` | 0 to 100, rounded to the hundredth | Multiplies the recorded latency of a mocked answer; `0` answers at once. Applied live: each pod gets it with its next egress pull (`Mimic-Latency-Factor`). |
| `spec.mock.passthrough` | list of string | empty | max 256 entries, the `spec.tls.exclude` grammar | Destinations a mocked pod still reaches for real. Applied to pods created afterwards. On a [virtual machine](VM#keys-that-add-to-a-variable) or with Docker Compose, the sidecar follows the key without a restart. |
| `spec.mock.match` | `strict` \| `lenient` | `strict` | enum | `strict` answers only a recorded request. `lenient` also answers from the nearest recorded one. Applied live. If several `MimicWorkload`s name the Deployment, `strict` wins. See [Mock mode](Mock-mode#match-policy). |
| `spec.mock.tcp` | `relay` \| `refuse` | `relay` | enum | What `mock` does with non-HTTP connections: `relay` connects them to the real server, `refuse` closes them. Applied live. If several `MimicWorkload`s name the Deployment, `refuse` wins. See [Databases](Mock-mode#databases-and-other-tcp-protocols). |
| `spec.mock.asset` | string | none | 64 hexadecimal characters | The digest of a pinned recording. In `mock`, the pods answer from it. See [Multi-environment](Multi-environment). |
| `spec.mock.assetImport` | boolean | `false` | | Permits the import of a recording for the Deployment. See [Multi-environment](Multi-environment). |
| `spec.vm.serviceAccountName` | string | none | DNS-1123 subdomain, max 253 | The ServiceAccount of the workload on [virtual machines](VM). |
| `spec.tls.exclude` | list of string | empty | max 256 entries, each max 253 chars | Names never TLS-intercepted: exact host, `*.example.com` (below, not itself) or IP literal. See [TLS interception](TLS-interception). A union above 256 entries is cut to the first 256 in sorted order (WARN `tls exclude truncated`). On a [virtual machine](VM#keys-that-add-to-a-variable) or with Docker Compose, the sidecar follows the key without a restart. |
| `spec.discovery.redact` | list of string | empty | max 64 entries, each 1-64 chars of `A-Za-z0-9_-` | Extra names redacted by name, lower-cased by the webhook. See [Discovery and redaction](Discovery-and-redaction). On a [virtual machine](VM#keys-that-add-to-a-variable) or with Docker Compose, the sidecar follows the key without a restart. |
| `spec.discovery.paths` | list of string | empty | max 64 entries, each max 256 bytes: `/products/{sku}` or `<host>:<port>/users/{id}` | Paths that you know. They come before the automatic templates. No effect in an item for `*`. See [Paths that you declare](Discovery-and-redaction#paths-that-you-declare). On a [virtual machine](VM#keys-that-add-to-a-variable) or with Docker Compose, the sidecar follows the key without a restart. |
| `spec.discovery.until` | string | none | UTC RFC 3339 timestamp (`...Z`), max 40 chars | Deadline after which `discovery` reverts to `none` even if the controller is disconnected. Required when `spec.deployment` is `*` and `spec.mode` is `discovery`. |
| `spec.discovery.excludeDeployments` | list of string | empty | max 256 DNS-1123 subdomains | Deployment names excluded from a namespace discovery policy (`spec.deployment: "*"`). Across multiple `*` policies, exclusions always win. |

Status (written by the controller only, through the status subresource):

| Field | Meaning |
|---|---|
| `status.discovery.endpoints.inbound` / `.outbound` | Endpoints per direction in the merged report. |
| `status.discovery.totalEndpoints` | Inbound + outbound endpoints; the `Endpoints` column of `kubectl get` (`0` until the controller applies a status). |
| `status.discovery.exchanges` | Exchanges currently held, both directions. Not a running total: it decreases when outbound scopes expire or are evicted. |
| `status.discovery.sampleBytes` | Bytes held by samples. |
| `status.discovery.pods` | Pods whose last push is within `MIMIC_STATUS_POD_WINDOW`. |
| `status.discovery.lastPushTime` | Last applied push, UTC, seconds; absent without data. |

Existing `MimicWorkload`s keep the `spec.mode` stored at their creation (the API server persists defaults when it
writes an object), so the default changing from `discovery` to `none` does not stop them from recording. Only
objects created without `spec.mode` afterwards, and Deployments injected by label with no `MimicWorkload`, are in
`none`. Switching between `none`, `discovery` and `mock` restarts nothing; the sidecar exposes the mode it is in as
`mimic_mode{mode}` and logs `mode changed`.

`kubectl get mimicworkload` prints `Mode`, `Endpoints` (total: inbound + outbound), `Pods`, `Last push` (age) and `Mode pods`
(`status.mode.pods`: pods whose last egress answer carried the effective mode). A deployment without data has zero
counts and no `lastPushTime`.

## Labels and annotations of a pod

You write these labels in the pod template, not on a running pod:

| Label | Values | Effect |
|---|---|---|
| `mimic.platform.io/inject` | `enabled`, `disabled` | Selects the pod, or leaves it out: see [Concepts](Concepts#injection-which-pods). |
| `mimic.platform.io/application` | A DNS-1123 subdomain of 1 to 63 characters, for example `cart` | The name of the application of the pod in the mesh. Without the label, it is the name of the Deployment. |

[Mesh](Mesh#what-is-coming) tells what uses the name of the application today.

Use the label `mimic.platform.io/application` for two cases only:

- two Deployments are one application, for example `pay` and `pay-canary`. Give the two the value `pay`;
- two workloads have one name, but are different applications. Give one of them another value.

**A wrong value does not stop the injection.** The pod has its sidecar, its mode and its mocks, but no application. The
annotation `mimic.platform.io/mesh-skipped: invalid-application` shows it. A value with an upper-case letter or a `_` is wrong.

mimic writes these labels and annotations. Do not write them yourself:

| Key | Kind | Meaning |
|---|---|---|
| `mimic.platform.io/injected` | annotation | The version that injected the pod. |
| `mimic.platform.io/skipped` | annotation | Why the pod has no sidecar: see [Troubleshooting](Troubleshooting#injection). |
| `mimic.platform.io/mesh-application` | annotation | The name of the application (with `mesh.enabled`). |
| `mimic.platform.io/mesh-skipped` | annotation | Why an injected pod has no application (with `mesh.enabled`). |
| `mimic.platform.io/deployment` | label | The Deployment of the pod. |
| `mimic.platform.io/gateway` | label | The Gateway of a [gateway](Gateway) pod. |
| `mimic.platform.io/mesh-tls` | label | The sidecar of the pod can read encrypted connections (with `mesh.enabled`). |

With `mesh.enabled`, the admission policy `<release>-mesh-marks` refuses a wrong value or a change of some of these keys: see
[Security](Security#the-marks-of-the-pods).

## Helm values

Chart `deploy/helm/mimic` (released as `oci://ghcr.io/thaliph/charts/mimic`). Defaults from `values.yaml`.

| Value | Default | Range / notes |
|---|---|---|
| `image.repository` | `ghcr.io/thaliph/mimic` | Holds `mimic-controller` and `mimic-sidecar`. |
| `image.tag` | `""` (chart appVersion) | |
| `image.digest` | `""` | `sha256:...`; takes precedence over `tag`. |
| `image.pullPolicy` | `IfNotPresent` | |
| `imagePullSecrets` | `[]` | |
| `controller.replicas` | `2` | Keep 2 or more: with no controller replica, new pods start without a sidecar. |
| `controller.logLevel` | `info` | `MIMIC_LOG` of the controller (`tracing` filter syntax). |
| `controller.resources` | requests `50m` / `64Mi`; limit memory `768Mi` | Sized for the pushes the body budget lets through at once, each at the store limits, plus allocator headroom. |
| `controller.nodeSelector`, `controller.tolerations` | `{}`, `[]` | |
| `controller.topologySpreadConstraints` | `[]` | Topology spread constraints of the controller pods, passed through as given. The production overlay spreads them over zones and nodes ([Production install](Install#production-install)). |
| `controller.priorityClassName` | `""` | PriorityClass of the controller pods; the class must exist. Empty: none. The production overlay uses `mimic-critical`. |
| `controller.affinity` | `{}` | Empty: preferred pod anti-affinity on `kubernetes.io/hostname`. |
| `controller.webhook.maxConnections` | `256` | 1-65535. `MIMIC_WEBHOOK_MAX_CONNECTIONS`. |
| `controller.webhook.requestTimeout` | `5s` | `<n>s` or `<n>ms`, greater than 0. |
| `controller.sidecarApiPort` | `8444` | Port of the sidecar API; also given to sidecars. |
| `controller.status.interval` | `30s` | 1s-1h. `MIMIC_STATUS_INTERVAL`. |
| `controller.status.podWindow` | `5m` | 1s-24h. `MIMIC_STATUS_POD_WINDOW`. |
| `mesh.enabled` | `true` | Kill switch of the mesh view: `false` sets `MIMIC_MESH=off` on the controller; it serves no view (`404`), watches nothing and its ClusterRole drops the mesh rules. |
| `mesh.staleAfter`, `mesh.startupWait` | `60s`, `2s` | `MIMIC_MESH_STALE_AFTER` and `MIMIC_MESH_STARTUP_WAIT`: the controller hands them to the sidecars it injects, with `MIMIC_MESH` (from `mesh.enabled`). A sidecar's view is stale after `staleAfter` without contact; a sidecar without a view waits `startupWait` for its first one before `/readyz` answers `200`. |
| `mesh.clusterName`, `mesh.watchTimeout`, `mesh.debounce`, `mesh.viewCacheBytes`, `mesh.maxServices`, `mesh.maxEndpoints`, `mesh.maxViewBytes`, `mesh.maxWatches` | `local`, `30s`, `100ms`, `64Mi`, `1024`, `10000`, `4Mi`, `10000` | The variables of the same names below (`MIMIC_CLUSTER_NAME`, `MIMIC_MESH_WATCH_TIMEOUT`, ...). |
| `mesh.trustedSchedulers` | `[]` | User names of the schedulers that copy the annotations of a pod to its binding, for example `system:serviceaccount:<namespace>:<service account>`. The policy `<release>-mesh-marks` does not check their bindings, and refuses the marks in the bindings of each other user. The name must be equal: no group and no pattern. The chart fails if the value is not a list of names. Read the [limit](Security#the-marks-of-the-pods) first. |
| `mesh.tls.mode` | `off` | `MIMIC_MESH_TLS`. `off` is the only value: the chart fails with another one. See [Mesh](Mesh#what-is-coming). |
| `mesh.tls.trustDomain` | `cluster.local` | `MIMIC_MESH_TRUST_DOMAIN`. The trust domain of the identities of the mesh: 1 to 253 characters of `a-z`, `0-9`, `.`, `-` and `_`. The chart fails with another value. See [Mesh](Mesh#configuration). |
| `gateway.enabled` | `false` | The [gateway](Gateway): renders the GatewayClass `mimic`, its RBAC, its admission policy and the `MIMIC_GATEWAY_*` variables. Needs `mesh.enabled`, `image.digest`, a non-empty `gateway.namespaces` and the Gateway API CRDs at install; else the chart fails with a message that names the missing one. |
| `gateway.namespaces` | `[]` | Namespaces whose Gateways get objects. Each must exist at install (the chart renders a RoleBinding in it). `MIMIC_GATEWAY_NAMESPACES`, sorted. |
| `gateway.serviceType` | `ClusterIP` | `ClusterIP`, `NodePort` or `LoadBalancer`. `MIMIC_GATEWAY_SERVICE_TYPE`. |
| `gateway.maxReplicas` | `10` | 1-100. `MIMIC_GATEWAY_MAX_REPLICAS`. |
| `gateway.maxConnections` | `512` | Connections of one gateway pod (`MIMIC_GATEWAY_MAX_CONNECTIONS`). × 768 KiB + 48 MiB must fit `gateway.resources.limits.memory` ([the memory rule](Gateway#the-memory-rule)). |
| `gateway.admittedAnnotations` | `[]` | Annotation keys that a platform webhook adds to the gateway objects; the admission policy admits them. |
| `gateway.resources` | requests `100m` / `128Mi`; limit memory `448Mi` | Resources of the gateway container, with `limits.memory`. `MIMIC_GATEWAY_RESOURCES`. |
| `inject.initImage.repository` | `ghcr.io/thaliph/mimic-init` | |
| `inject.initImage.tag` / `.digest` | `""` / `""` | Tag defaults to the appVersion; digest wins. |
| `inject.sidecarResources` | requests `50m` / `64Mi`; limit memory `128Mi` | Resources of `mimic-sidecar` in injected pods (JSON in `MIMIC_INJECT_SIDECAR_RESOURCES`). |
| `inject.initResources` | requests `10m` / `16Mi`; limits `100m` / `32Mi` | Resources of `mimic-init` in injected pods (JSON in `MIMIC_INJECT_INIT_RESOURCES`). Namespaces with a LimitRange or ResourceQuota that requires requests and limits admit the pod. |
| `inject.sidecarLogLevel` | `info` | `MIMIC_LOG` given to injected sidecars. |
| `valkey.image.repository` / `.tag` / `.digest` | `ghcr.io/thaliph/mimic-valkey` / a date-and-commit tag / pinned index digest | Valkey 9.0 or later is required (hash field expiry). |
| `valkey.existingSecret` | `""` | Secret with key `password`. Empty: the chart creates a random one, kept on upgrade and uninstall. |
| `valkey.persistence.enabled` | `true` | `false`: `emptyDir`, store lost on pod restart. |
| `valkey.persistence.size` | `4Gi` | AOF rewrites need about twice the data. Immutable after install, see the [upgrade note](Install#known-issue-upgrading-a-chart-installed-from-an-earlier-main-build-293). |
| `valkey.persistence.storageClass` | `""` | Empty: cluster default. |
| `valkey.resources` | requests `50m` / `768Mi` (= `maxmemory`); limit memory `1Gi` | `maxmemory` = 75 % of the memory limit (a whole quantity such as `1Gi` is required), policy `noeviction`. |
| `valkey.nodeSelector`, `valkey.tolerations` | `{}`, `[]` | |
| `valkey.priorityClassName` | `""` | PriorityClass of the Valkey pod; the class must exist. Empty: none. The production overlay uses `mimic-critical`. |
| `networkPolicy.enabled` | `true` | Valkey: ingress from the controller only, no egress. Controller: see below. |
| `networkPolicy.webhookFrom` | `[]` | `from` peers for port 8443. Empty: any source (the API server's address depends on the cluster). |
| `networkPolicy.metricsNamespaceSelector` | `{}` | Namespaces allowed to scrape port 8081, in addition to the release namespace. |
| `networkPolicy.sidecarApiFrom` | `[]` | `from` peers for the sidecar API port. Empty: any source (injected pods can be anywhere). |
| `metrics.serviceMonitor.enabled` | `auto` | Prometheus Operator `ServiceMonitor` for the controller admin port (`auto` renders when the CRD exists; `true`/`false` force it). |
| `metrics.serviceMonitor.interval` | `30s` | |
| `monitoring.prometheus.enabled` | `true` | Bundled Prometheus for demo and dev clusters (`values-production.yaml` sets `false`). |
| `monitoring.grafana.enabled` | `true` | Bundled Grafana with five provisioned dashboards (`values-production.yaml` sets `false`). |
| `monitoring.grafana.existingSecret` | `""` | Existing Secret holding `admin-password`. Empty: the chart creates `<release>-grafana-admin`. |
| `monitoring.prometheus.queryFrom` | `[]` | NetworkPolicy `from` peers admitted to TCP 9090 of the bundled Prometheus besides the Grafana pods, rendered only with `networkPolicy.enabled`. Empty: no rule is added. For the KEDA operator: `{namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: keda}}, podSelector: {matchLabels: {app: keda-operator}}}` ([Autoscaling](Monitoring#autoscaling-on-the-admission-contract)). Each peer reads every series. |

The mesh values are the variables of the same name (an invalid one exits the controller with 2); see [Mesh](Mesh).

The production overlay (`values-production.yaml`, [Production install](Install#production-install)) differs from the
defaults in these values only: `image.digest` and `inject.initImage.digest` (set), `controller.replicas` (`3`),
`controller.resources` and `inject.sidecarResources` (CPU limits added), `controller.topologySpreadConstraints`,
`controller.priorityClassName` and `valkey.priorityClassName` (`mimic-critical`), `valkey.persistence.size` (`8Gi`),
`valkey.resources` (`1536Mi` request, `2Gi` limit, 1 CPU limit), `valkey.metrics.enabled` (`true`, with its
`valkey.metrics.resources` CPU limit), `networkPolicy.webhookFrom` (a placeholder `ipBlock`), and
`metrics.serviceMonitor.enabled` and `metrics.podMonitor.enabled` (`true`). `valkey.persistence.storageClass` and
`networkPolicy.webhookFrom` are placeholders to fill in.

The chart does **not** expose `MIMIC_STORE_*`, the other `MIMIC_SIDECAR_API_*` (including `MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD` and `MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT`), `MIMIC_UI_ADDR` or the
sidecar's `MIMIC_DISCOVERY_*` tunables: their defaults apply.

## Environment variables

### Common (every component)

| Variable | Default | Meaning |
|---|---|---|
| `MIMIC_LOG` | `info` | Log filter (`tracing` syntax). No value shows the lines of `kube_client::client` under `ERROR`: they can hold whole objects of the cluster. |
| `MIMIC_ADMIN_ADDR` | sidecar `0.0.0.0:15100`, controller `0.0.0.0:8081` | `/healthz`, `/readyz`, `/metrics`. |
| `MIMIC_SHUTDOWN_GRACE` | `10s` | Maximum drain time after `SIGTERM` (`<n>s` or `<n>ms`). |

### Controller

"Chart" = set by the chart; others keep their default.

| Variable | Default | Range / meaning |
|---|---|---|
| `MIMIC_VALKEY_URL` | required (chart) | `redis://host:port[/db]`, no credentials. |
| `MIMIC_VALKEY_PASSWORD` | empty (chart: from Secret) | |
| `MIMIC_NAMESPACE` | required (chart) | Downward API. |
| `MIMIC_WEBHOOK_ADDR` | `0.0.0.0:8443` | Webhook HTTPS listener. |
| `MIMIC_WEBHOOK_SERVICE` | required (chart) | Service name (certificate SAN). |
| `MIMIC_WEBHOOK_SECRET` | required (chart) | Secret with the webhook CA and certificate. |
| `MIMIC_WEBHOOK_MAX_CONNECTIONS` | `256` | 1-65535. |
| `MIMIC_WEBHOOK_REQUEST_TIMEOUT` | `5s` | `<n>s`/`<n>ms`, > 0. |
| `MIMIC_WEBHOOK_CONFIGURATION` | required (chart) | `MutatingWebhookConfiguration` whose `caBundle` is maintained. |
| `MIMIC_INJECT_SIDECAR_IMAGE` | required (chart) | Sidecar image in injected pods. |
| `MIMIC_INJECT_INIT_IMAGE` | required (chart) | `mimic-init` image. |
| `MIMIC_INJECT_SIDECAR_RESOURCES` | requests `50m`/`64Mi`, limit `128Mi` (JSON) | Sidecar resources. |
| `MIMIC_INJECT_INIT_RESOURCES` | requests `10m`/`16Mi`, limits `100m`/`32Mi` (JSON) | `mimic-init` resources. An invalid value, an invalid quantity, or a request above its limit makes the controller exit `2`. |
| `MIMIC_INJECT_SIDECAR_LOG` | `info` | `MIMIC_LOG` for sidecars. |
| `MIMIC_TLS_CA_SECRET` | required (chart) | Secret holding the TLS seed. |
| `MIMIC_SIDECAR_API_ADDR` | `0.0.0.0:8444` | Sidecar API HTTPS listener. |
| `MIMIC_SIDECAR_API_RATE` | `10` | Requests/s per source address, burst twice that. 1-10000. |
| `MIMIC_SIDECAR_API_MAX_REPORT` | `32Mi` | Largest push body. 64Ki-1Gi. |
| `MIMIC_SIDECAR_API_BODY_BUDGET` | `32Mi` | Push bodies being read at once; at least `MAX_REPORT`, at most 4Gi. |
| `MIMIC_SIDECAR_API_MAX_EGRESS` | `4Mi` | Largest egress set answered; larger gets `507`. 64Ki-1Gi. See [Egress endpoint](Egress-endpoint). |
| `MIMIC_SIDECAR_API_EGRESS_BUDGET` | `32Mi` | Egress sets cached or being sent at once; at least `MAX_EGRESS`, at most 4Gi. |
| `MIMIC_STORE_TTL` | `30d` | Retention after last push / last seen. 10s-365d, and at least 3 times `MIMIC_STATUS_INTERVAL`: the controller exits `2` otherwise. A pinned mock asset keeps its keys only while a status pass moves their expiry again, every `MIMIC_STATUS_INTERVAL`. |
| `MIMIC_STORE_MAX_ENDPOINTS` | `512` | Per direction and deployment. 1-10000. |
| `MIMIC_STORE_MAX_PUSH_ENDPOINTS` | `256` | Per direction in one push; 1-10000, at most `MAX_ENDPOINTS`. |
| `MIMIC_STORE_MAX_LITERALS` | `32` | Literal limit of the store's templating. 2-1000. |
| `MIMIC_STORE_SAMPLE_BUDGET` | `4Mi` | Sample bytes per deployment. 1Mi-1Gi. |
| `MIMIC_STORE_MAX_DEPLOYMENTS` | `50` | Deployments with data per namespace. Also the number of deployments without a `MimicWorkload` whose pulls the controller notes. Raise it to keep data of more deployments: Valkey then needs more memory. 1-100000. |
| `MIMIC_STORE_MAX_ASSETS_PER_DEPLOYMENT` | `8` | Pinned mock assets that a deployment keeps at once. A pin over this number gets `507`. 1-64. |
| `MIMIC_STATUS_INTERVAL` | `30s` | 1s-1h (chart: `controller.status.interval`). |
| `MIMIC_STATUS_POD_WINDOW` | `5m` | 1s-24h (chart: `controller.status.podWindow`). |
| `MIMIC_MESH` | `on` | `on` or `off` (chart: `mesh.enabled`). `off`: `GET /v1/workloads/<deployment>/mesh` and `POST /v1/mesh/certificate` answer `404`, and nothing is watched. |
| `MIMIC_MESH_CA_SECRET` | required with `MIMIC_MESH=on` (chart) | Secret holding the authority of the mesh. See [Operations](Operations#back-up-the-authorities). |
| `MIMIC_MESH_TLS` | `off` | Chart: `mesh.tls.mode`. The controller exits `2` with a value other than `off`. See [Mesh](Mesh#what-is-coming). |
| `MIMIC_MESH_TRUST_DOMAIN` | `cluster.local` | Trust domain of the identities of the mesh (chart: `mesh.tls.trustDomain`). 1 to 253 characters of `a-z`, `0-9`, `.`, `-`, `_`. |
| `MIMIC_CLUSTER_NAME` | `local` | Name of the cluster in the view. 1-63 characters of `a-z`, `0-9`, `-`. |
| `MIMIC_MESH_WATCH_TIMEOUT` | `30s` | A held view request ends `304` after this long without a change. 100ms-10m. |
| `MIMIC_MESH_DEBOUNCE` | `100ms` | Changes are coalesced for this long, doubled up to 1s while they keep arriving. 10ms-1s. |
| `MIMIC_MESH_VIEW_CACHE_BYTES` | `64Mi` | Built views cached per replica, least recently used out first. At least `MIMIC_MESH_MAX_VIEW_BYTES`, at most 4Gi. |
| `MIMIC_MESH_MAX_SERVICES`, `MIMIC_MESH_MAX_ENDPOINTS`, `MIMIC_MESH_MAX_VIEW_BYTES` | `1024`, `10000`, `4Mi` | Bounds of one view: 1-100000, 1-1000000, 64Ki-256Mi. A view over a bound is served truncated (`mimic_mesh_view_truncated_total`). |
| `MIMIC_MESH_STALE_AFTER`, `MIMIC_MESH_STARTUP_WAIT` | `60s`, `2s` | Not used by the controller: written to the sidecars it injects (1s-1h and 0s-1m). The sidecars also read `MIMIC_MESH` (always written by the webhook; `off` when unset) and, when they differ from the defaults, the three bounds above. |
| `MIMIC_SIDECAR_API_MAX_WATCHES` | `10000` | Held view requests at once per replica, 1-1000000; over it `503` with `Retry-After: 1`. |
| `MIMIC_SIDECAR_API_MAX_WATCHES_PER_POD` | `2` | Held view requests at once per pod, 1-100; over it `503` `watch_limit` at once. Not set by the chart. |
| `MIMIC_SIDECAR_API_WATCH_NAMESPACE_PERCENT` | `25` | Share of `MIMIC_SIDECAR_API_MAX_WATCHES` one namespace may hold at once, 1-100 %, at least the per-pod cap. Not set by the chart. |
| `MIMIC_GATEWAY_NAMESPACES` | empty | Namespaces whose Gateways of a mimic class get objects ([Gateway](Gateway)): comma-separated DNS-1123 labels, at most 256, distinct. Empty: no Gateway, GatewayClass, labelled Deployment or Service is watched. Set with `MIMIC_MESH=off`: exit 2 (chart: `gateway.namespaces`). |
| `MIMIC_GATEWAY_SERVICE_TYPE` | `ClusterIP` | `type` of the gateway Services: `ClusterIP`, `NodePort` or `LoadBalancer` (chart: `gateway.serviceType`). |
| `MIMIC_GATEWAY_MAX_REPLICAS` | `10` | Highest `mimic.platform.io/replicas` accepted, 1-100 (chart: `gateway.maxReplicas`). |
| `MIMIC_GATEWAY_MAX_CONNECTIONS` | `512` | `MIMIC_MAX_CONNECTIONS` of the gateway pods, 1-1000000 (chart: `gateway.maxConnections`). Exits 2 when `MIMIC_GATEWAY_RESOURCES` has no memory limit, or when this × 768 KiB + 48 MiB is more than that limit. |
| `MIMIC_GATEWAY_RESOURCES` | `{"requests":{"cpu":"100m","memory":"128Mi"},"limits":{"memory":"448Mi"}}` | Gateway container `resources`, JSON (chart: `gateway.resources`). The gateway image is `MIMIC_INJECT_SIDECAR_IMAGE` and its `MIMIC_LOG` is `MIMIC_INJECT_SIDECAR_LOG`. |
| `MIMIC_UI_ADDR` | `127.0.0.1:8080` | Read API; plain HTTP, loopback peers only. |

### Sidecar

Set by the webhook; the defaults are what it sets unless noted.

| Variable | Default | Meaning |
|---|---|---|
| `MIMIC_INBOUND_ADDRS` | `0.0.0.0:15006,[::]:15006` | Inbound listeners. |
| `MIMIC_OUTBOUND_ADDRS` | `127.0.0.1:15001,[::1]:15001` | Outbound listeners, loopback only. |
| `MIMIC_WORKLOAD` | required | Deployment name. |
| `MIMIC_POD_NAMESPACE`, `MIMIC_POD_NAME`, `MIMIC_POD_IP` | required | Downward API. |
| `MIMIC_APP_PROBES` | `{}` | The app's original probes (JSON). |
| `MIMIC_MAX_CONNECTIONS` | `16384` | Per direction. 1-1000000. |
| `MIMIC_METRICS_MAX_AUTHORITIES` | `50` | Distinct `authority` label values per direction and metric; the rest become `(other)`. 1-10000. Not set by the webhook. |
| `MIMIC_TLS_CA` | empty | Deployment root certificate (PEM). Empty: no interception. |
| `MIMIC_TLS_EXCLUDE` | empty | Exclusions, comma-separated; an invalid entry or more than 256 exits 2. In the role `external`, the entries of the `MimicWorkload` add to it. |
| `MIMIC_CONTROLLER_URL` | set by the webhook | Sidecar API URL. Without it, reports are not shipped. |
| `MIMIC_CONTROLLER_CA` | set by the webhook | CA the sidecar API certificate is verified against. |
| `MIMIC_TLS_TOKEN_FILE` | `/var/run/secrets/mimic.platform.io/token` | Projected token, re-read per request. |
| `MIMIC_TRUST_DIR` | `/mimic` | Trust volume. |
| `MIMIC_TRUST_BINARY` | `/usr/local/bin/mimic-trust` | Tests only; never set by the webhook. |
| `MIMIC_DISCOVERY_MAX_ENDPOINTS` | `256` | Per direction. 1-10000. Not set by the webhook. |
| `MIMIC_DISCOVERY_MAX_LITERALS` | `32` | Literals below a template node before it becomes a parameter. 2-1000. Not set by the webhook. |
| `MIMIC_DISCOVERY_SAMPLE_BUDGET` | `16Mi` | Bytes held by samples. 1Mi-1Gi. Not set by the webhook. |
| `MIMIC_DISCOVERY_CAPTURE_BUDGET` | `8Mi` | Body bytes captured in flight and queued. 1Mi-1Gi. Not set by the webhook. |
| `MIMIC_DISCOVERY_QUEUE` | `1024` | Records waiting for the recorder. 1-65536. Not set by the webhook. |
| `MIMIC_DISCOVERY_PUSH_INTERVAL` | `30s` | 1s-1h. Not set by the webhook. |
| `MIMIC_EGRESS_PULL_INTERVAL` | `60s` | Period of the egress pull. 1s-1h. Not set by the webhook. |
| `MIMIC_EGRESS_MAX_BYTES` | `4Mi` | Largest egress set read. 64Ki-1Gi. Raising it needs a larger sidecar memory limit. Not set by the webhook. |
| `MIMIC_MODE` | `discovery` | `none`, `discovery` or `mock` at start, set by the webhook from the effective mode. Then the controller's answers switch it live. In the role `external` it has no default: without it and without a saved mode, the sidecar is not ready and makes no real call until the first answer. See [Mock mode](Mock-mode). |
| `MIMIC_MESH` | `off` | `on` or `off` (anything else exits 2). `off`: no view is pulled, nothing is classified. The webhook always sets it from the controller's own `MIMIC_MESH`; a pod injected before M1 keeps the default and pulls nothing. See [Mesh](Mesh). |
| `MIMIC_MESH_TLS` | `off` | `off`, `permissive` or `strict` (anything else exits 2). Not set by the webhook: keep `off`, because the [encryption between pods](Mesh#what-is-coming) is not delivered. |
| `MIMIC_MESH_STALE_AFTER` | `60s` | 1s-1h. Set by the webhook. |
| `MIMIC_MESH_STARTUP_WAIT` | `2s` | 0s-1m. Set by the webhook. |
| `MIMIC_MESH_MAX_SERVICES`, `MIMIC_MESH_MAX_ENDPOINTS`, `MIMIC_MESH_MAX_VIEW_BYTES` | `1024`, `10000`, `4Mi` | Same bounds and ranges as the controller's, applied to the view read. Set by the webhook when they differ from the defaults. |
| `MIMIC_MESH_CONNECT_TIMEOUT` | `2s` | Time allowed to connect to a pod, 100ms-10s. Not set by the webhook. |
| `MIMIC_MESH_POOL_IDLE_TIMEOUT` | `90s` | A pooled connection to a pod idle this long is closed, 1s-1h. Not set by the webhook. |
| `MIMIC_MESH_OPAQUE_PORTS` | `25,587,3306,4444,5432,6379,9300,11211,22,21` | Ports whose in-scope connections keep the byte relay with no detection wait: at most 256 numbers from 1 to 65535, or `none`. Not set by the webhook. |
| `MIMIC_MESH_RETRY_BUFFER` | `64Ki` | Request body bytes held per request so that it can be retried (see [Mesh](Mesh#retries)); `<n>`, `<n>Ki`, `<n>Mi`, 0-1Mi (`0`: a request with a body is retried only after a connect failure). Not set by the webhook. |
| `MIMIC_MESH_RETRY_BUFFER_TOTAL` | `8Mi` | Request body bytes held for replay by all requests together; same syntax, 1Mi-64Mi. Sized for the 128 Mi sidecar limit: raising it needs a larger `MIMIC_INJECT_SIDECAR_RESOURCES` memory limit. Not set by the webhook. |
| `MIMIC_METRICS_MAX_ENDPOINTS` | `256` | Endpoints with a label of their own in the per-pod mesh metrics, 1-10000; the next ones are `other`. Not set by the webhook. |
| `MIMIC_MOCK_LATENCY_FACTOR` | `1` | Latency factor until the first pull answer, 0 to 100 with at most 2 fractional digits. Set by the webhook when it is not 1. |
| `MIMIC_MOCK_PASSTHROUGH` | empty | Destinations a mocked pod still reaches for real, the `spec.tls.exclude` grammar. Set by the webhook from `spec.mock.passthrough`. In the role `external`, the entries of the `MimicWorkload` add to it. |
| `MIMIC_MOCK_MAX_PENDING` | `1024` | Mocked requests pending at once; more get `599` (`overload`). 1-65536. Sized with the 128 Mi sidecar limit. |
| `MIMIC_DISCOVERY_REDACT_NAMES` | empty | Set by the webhook from `spec.discovery.redact` of all the `MimicWorkload`s of the deployment. At most 1024 names. In the role `external`, the entries of the `MimicWorkload` add to it. |
| `MIMIC_DISCOVERY_PATHS` | empty | Set by the webhook from `spec.discovery.paths` of all the `MimicWorkload`s of the deployment. At most 64 paths. In the role `external`, the entries of the `MimicWorkload` add to it. |
| `MIMIC_DISCOVERY_UNTIL` | empty | UTC deadline in positive Unix epoch seconds when discovery is time-bounded, set by the webhook from `spec.discovery.until`. An invalid value exits 2. The sidecar persists it and switches `discovery` to `none` (`source: expiry`) when `now >= until`, even without the controller. |

### Gateway role

The gateway Deployment sets `MIMIC_ROLE=gateway` ([Gateway](Gateway#the-gateway-pod)). In this role the sidecar
variables above are ignored and none is required, except `MIMIC_MAX_CONNECTIONS` (over all listeners), which the
controller sets from `gateway.maxConnections`. The common variables apply.

| Variable | Default | Meaning |
|---|---|---|
| `MIMIC_ROLE` | `sidecar` | `sidecar` or `gateway`; anything else exits 2. The webhook never sets `gateway`. |
| `MIMIC_GATEWAY_PORTS` | required in the gateway role | Listener ports, comma-separated: 1 to 64 distinct numbers from 1 to 65535, not the admin port. Set by the controller. |
| `MIMIC_GATEWAY_HEADER_TIMEOUT` | `10s` | Time for a request head on a gateway listener, 1s-5m. Not set by the controller. |
| `MIMIC_GATEWAY_IDLE_TIMEOUT` | `60s` | An idle keep-alive connection of a gateway listener is closed after this time, 1s-1h. Not set by the controller. |

### `mimic-init` and `mimic-trust`

| Variable | Default | Meaning |
|---|---|---|
| `MIMIC_INBOUND_PORT` | `15006` | Inbound redirection target. |
| `MIMIC_OUTBOUND_PORT` | `15001` | Outbound redirection target. |
| `MIMIC_PROXY_UID` | `1337` | UID whose traffic is not redirected. |
| `MIMIC_EXCLUDE_INBOUND_PORTS` | empty | Ports (1-65535) never redirected inbound. |
| `MIMIC_TRUST_CA` | required | Root certificate (PEM). |
| `MIMIC_TRUST_OUT` | required | Output directory. |
| `MIMIC_TRUST_FALLBACK` | `/mimic/bin/fallback-ca.pem` | Store used when the image has none. |

Injected app containers also get `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`,
`NODE_EXTRA_CA_CERTS` and `JAVA_TOOL_OPTIONS`; see [TLS interception](TLS-interception).
