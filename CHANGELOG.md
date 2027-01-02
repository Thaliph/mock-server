# Changelog

All notable changes to mimic are documented in this file. The format follows
[Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). The reference for behaviour is
[`docs/SPEC.md`](docs/SPEC.md).

## [Unreleased]

### Added

- **UI saved filters, retention-window indicators, keyboard navigation, and non-color cues (`EXP-28`, #1007).**
  `GET /v1/map` now includes `retention` (`windowed_hours`, `report_retention_seconds`, `out_of_retention`,
  `boundary_reason`). The UI persists filter state under `mimic.ui.filters.v1` (URL wins) across tab navigation, adds
  Reset, Copy link, and Reduced motion controls, displays a live retention boundary notice (`#map-retention`), adds a
  skip link, keyboard shortcuts (`1`–`4`, `/`, `?`, `Escape`), focusable SVG links, `prefers-reduced-motion: reduce`,
  and non-color status badges (`[ERR]`, `[WARN]`, `[MOCK]`, `[OK]`, `[RUN]`).
- **Paths that you declare (#986).** `spec.discovery.paths` of a `MimicWorkload` holds the paths that you know, such as
  `/products/{sku}`, for the calls that the service gets and, with `<host>:<port>` before the path, for the calls that it
  makes. They come before the automatic templates: short values become one endpoint, and a fixed route such as
  `/products/product-search-1` keeps its own. The read API now tells why a segment is a parameter. The read API and the
  page of the deployment show the places that are near the limit before their paths merge.
- **Match tier breakdown API and lenient load-test thresholds (`MCK-27`, #988).** Sidecars now record per-endpoint
  mock match tiers (`exact`, `endpoint`, `fallback`, `miss`) under redacted bounded keys and push snapshots to
  `POST /v1/workloads/{deployment}/match-breakdown`. The controller stores per-pod `:match_breakdown`, exposes read-only
  `GET /v1/workloads/{namespace}/{deployment}/match-breakdown` (optional `maxApproximatePermille`,
  `maxFallbackPermille`, `maxMissPermille` query parameters), and evaluates optional immutable
  `MimicLoadTest` `spec.thresholds.{maxApproximatePercent,maxFallbackPercent}` on `Completed` runs.
- **Count of the requests that reached the app (#977).** The new metric `mimic_inbound_delivered_total{protocol,mesh_tls}`
  counts an inbound HTTP request when the sidecar has written it to the app. A failed connection or a refused request does
  not count. So the tries of the caller, the deliveries and the final status are three separate counts. The dashboard
  `mimic-diagnostic` shows them, and the wiki page Monitoring says how to read them.
- **Read-only Compose `nftables` and capability preflight check (#993).** Added
  `MIMIC_REDIRECT_TARGET=netns MIMIC_REDIRECT_ACTION=check` in `mimic-init` (runs `nft -c -f -` with structured
  `cause`, `hint`, `cap_net_admin`, and sanitized `error` diagnostics without changing rules), pure classifiers in
  `mimic_core::redirect`, and `examples/docker-compose/preflight.sh` to validate Linux runtime, Compose v2,
  `CAP_NET_ADMIN`, and kernel `nf_tables` support before starting Compose containers.
- **Opt-in allowlisted business header matching in mock mode (#989).** `MimicWorkload` adds `spec.mock.matchHeaders`
  (up to 16 non-secret ASCII header names, delivered in `Mimic-Mock-Match-Headers` without pod restart). Allowlisted
  headers are kept in outbound request samples and compared as `request.header/<lower-name>` while built-in secret
  names, `spec.discovery.redact` names, value detectors and URL redaction remain enforced.
- **Isolated e2e section baselines, 5-suite CI split, and `ci-ok` failure breakdown (#875).** `scripts/e2e.sh` now
  splits the Kubernetes e2e suites into five shards (`core`, `discovery`, `mock`, `mesh`, `resilience`), adds
  `--list-sections` / `--section <name>`, and resets Helm values to the baseline chart between sections when a prior
  section installed overrides (`CHART_DIRTY` / `ensure_baseline_chart`). `ci-ok` now prints `FAILED:` vs `CANCELLED:`
  job lists separately and writes a Markdown summary to `GITHUB_STEP_SUMMARY`. Added
  `scripts/check-timing-flake.sh` to repeat timing-sensitive `cargo test` runs pinned to 2 CPUs (`taskset -c 0,1`).
- **Per-stage discovery sample retention and truncation metrics (#987).** Sidecars now count `413`-stripped samples
  per direction in `mimic_discovery_samples_total{direction,result="stripped"}`, and the controller store now exposes
  `mimic_store_samples_total{direction,result}` (`observed`, `retained`, `dropped_budget`, `dropped_endpoint_limit`,
  `dropped_authority_limit`, `evicted`) backed by `Bounded.samples` in `mimic-core`.
- **Time-bounded namespace discovery policy (`DSC-26`, #985).** Added support for `MimicWorkload` with
  `spec.deployment: "*"`, `spec.discovery.until` (UTC RFC 3339 deadline required for namespace-level `discovery`),
  and `spec.discovery.excludeDeployments`. `spec.mode: mock` is forbidden on `"*"`, concrete `MimicWorkload`s and
  exclusions always override the default, and the earliest non-expired deadline wins across multiple `"*"` policies.
  The controller sends `Mimic-Discovery-Until` on `200`, `304`, and authorized `500`/`503`/`507` egress responses; the
  webhook sets `MIMIC_DISCOVERY_UNTIL` for injected pods; and the sidecar persists the deadline and switches `discovery`
  to `none` (`source: expiry`) when `now >= until`, even when the controller is disconnected.
- **Per-caller circuit breaker saturation and outlier recovery metrics (#1005).** Sidecars now expose
  `mimic_mesh_breaker_max_requests{service}`, `mimic_mesh_breaker_active_slots{service}`,
  `mimic_mesh_breaker_streaming_slots{service}`, `mimic_mesh_breaker_refusals_total{backend,cause}`, and
  `mimic_mesh_outlier_restorations_total{backend,cause}` so local caller saturation, long-lived streaming slots,
  `breaker-open` refusal causes, and outlier recoveries remain visible per caller pod with 5-minute view-leave eviction.
- **Identity of a load test run (#991).** Each run has a run id, the first 12 hex digits of its uid. The generator metrics
  (label `run`), the dashboard, the page and the read API use it, so two runs with one name stay apart. The controller also
  gives the final results of the last runs as metrics, so a run that is shorter than the scrape interval is in the dashboard.
- **OTLP collector passthrough preflight check (#984).** Added `mimic_core::mock::otlp::check_otlp_passthrough` and
  read-only `GET /v1/workloads/{namespace}/{deployment}/otlp-preflight` to verify `spec.mock.passthrough` (HTTP, HTTPS,
  cleartext gRPC ClusterIP, gRPC+TLS SNI, malformed entries) and optional strict load isolation `allowedPassthrough`
  before mock or load runs.
- **Per-parent Gateway API `HTTPRoute` diagnostic view (#1004).** Added `mimic_core::gateway::diagnose::diagnose_routes`
  and read-only `GET /v1/gateway/routes` (`?namespace=<ns>`) to report `accepted`, `resolved_refs`, `programmed`,
  listener `allowedRoutes`/hostname checks, backend status (`RefNotPermitted`, `BackendNotFound`, `invalid_kind`), and
  observed traffic separately from GAMMA mesh `Service` parents.
- **Capped open-model load-test default and closed-loop refusal backoff (#992).** `MimicLoadTest` adds immutable
  `spec.model` (`open` | `closed`, default `open`) and `spec.maxConsecutiveRefusals`. Omitting `spec.rate` in `open`
  mode derives `min(MIMIC_LOAD_MAX_RATE, max(pods, concurrency * 10))` with `missed` tracking. Setting `spec.model: closed`
  enables exponential refusal backoff (`10 ms` to `1000 ms`, reset on non-refused answers) and optional per-worker stop.
- **Map namespace and time-window filtering with freshness indicators (#973).** `GET /v1/map` and `/ui/map` now accept
  `?namespace=<ns>` (enforced against `MIMIC_UI_AUTHZ_POLICY` when enabled) and `?window=cumulative|5m|15m|1h|24h`,
  backed by bounded 1-minute outbound call buckets in Valkey (`:map_buckets`, 25 h field TTL), and return `window`,
  `data_source`, `namespace`, and `freshness` (`generated_at`, `latest_push_at`, `age_seconds`, `mesh_synced`).
- **Pre-run weighted traffic coverage for load tests (#990).** `plan::plan` and `MimicLoadTest.status.coverage` now
  report `totalExchanges`, `coveredExchanges`, `skippedExchanges`, `coveragePermille`, `coveragePercent`, and
  `skippedByReason` alongside `status.skipped` before the Job starts and preserve it on terminal status.
- **Calls that the recording does not have (#1027).** A service in `mock` answers `599` to a call that it did not record.
  The controller now keeps the list of these calls, and `GET /v1/workloads/<ns>/<dep>/missing` gives it: the authority, the
  method, the path without its identifiers, the reason, the number of calls and the time of the last one. The page of the
  service in the UI shows the list too.
- **Optional Grafana `cluster` filter variable (#983).** All six shipped dashboards now expose a multi-value
  `Cluster` variable (`allValue: ".*"`) and scope selectors with `cluster=~"$cluster"`. Single-cluster Prometheus
  instances without a `cluster` label continue to match all series, while multi-cluster instances keep identically
  named workloads separate.
- **VM diagnostic checklist and recovery runbooks (#994).** [Virtual machines](docs/wiki/VM.md) now includes a
  five-step diagnostic checklist (units/UID/sockets, `nftables` redirect rules, CA trust, controller/credential checks,
  and canary traffic) and recovery runbooks for VM reboots, token/CA/seed rotation, and controller loss.
- **Custom resources (#930).** The CRDs now list the version `mimic.platform.io/v1` beside `v1alpha1`. **The API server does
  not serve `v1` yet:** continue to write `v1alpha1`. This first step makes it safe to go back from a later release that
  serves `v1`.
- **Durations of `MimicConfig` (#930).** `loadBalancer.slowStart`, `retryBudget.window` and
  `outlierDetection.baseEjectionTime` also accept hours and minutes, for example `1m30s`. The limits do not change.
  Before you go back to an older release, write these durations in seconds again (`90s`): its CRD refuses each edit of an
  object that has the new form.
- **Conditions of `MimicConfig` (#930).** Each condition of the status now has `lastTransitionTime` and `message`, as a standard
  Kubernetes condition. During the update of the controller, an old pod can log `MimicConfig status not applied`. The new
  pod then writes the status. The settings of the mesh do not change.
- **Results of `MimicLoadTest` (#930).** The CRD now describes each field of `status.results`, so `kubectl explain` shows them.
  The values do not change.
- **Receiver of the mesh (step 7).** The inbound side of the sidecar now recognises mesh TLS 1.3 connections with ALPN
  `mimic-mesh/1`, checks the caller certificate and negotiated ALPN, logs `mesh_tls: true` and `peer` on access lines,
  treats a missing `close_notify` as a reset, and serves `503` `connect-failed` inside the encrypted stream when the
  app refuses the connection. **The traffic between pods stays plain:** no pod carries the receiver mark yet, and callers
  do not open mesh connections yet.
- **Gateway.** An `HTTPRoute` rule can have the filter `RequestRedirect`, for example to send HTTP to HTTPS. The gateway
  answers the client itself. The sidecars still refuse a route with this filter.
- **Gateway (#816).** The `HTTPS` listeners serve HTTP/2, so browsers and gRPC clients can use them. A backend that knows
  only HTTP/1.1 needs no change: the gateway sends it HTTP/1.1. A Service port with
  `appProtocol: kubernetes.io/h2c` gets HTTP/2 from the gateway, for each client.
- **Gateway (#816).** The gateway closes an HTTP/2 client connection that resets or breaks more than 100 requests,
  plus 10 each second. An upload that an HTTP/1.1 backend answers before its end counts too. Before, one connection could make the gateway open backend connections without a limit.
- **Authority of the mesh.** The first part of the encryption between pods. The controller creates an authority and keeps
  it in the new Secret `<release>-mesh-ca`. **The traffic between pods stays plain:** no pod gets a certificate yet. The
  new chart value `mesh.tls.mode` accepts only `off`. New metrics: `mimic_mesh_ca_ready` and
  `mimic_mesh_ca_expiry_timestamp_seconds`.
  - **Upgrade:** `helm uninstall` keeps this Secret, which holds a private key. The wiki page Install gives the command
    that deletes it. If you do not use the chart, set `MIMIC_MESH_CA_SECRET` on the controller: without it, the
    controller exits `2` with the mesh on.
  - **Some options of Helm, such as `--force`, empty or delete the Secrets of the controller.** The section Upgrade of
    the wiki page Install names them, and the page Operations gives the backup of these Secrets.
- **Traces of the application (#876).** Tests now prove that the trace headers of OpenTelemetry, Zipkin (B3) and Dynatrace
  cross the sidecar and the gateway without a change, and that an application with OpenTelemetry shows one complete trace.
  mimic itself did not change. The page [Monitoring](docs/wiki/Monitoring.md#traces-of-your-application) says what you see,
  also in `mock`. Not tested: a real Dynatrace.

- **Name of the application of a pod.** The second part of the encryption between pods. **The traffic between pods stays
  plain.** With the mesh on, the webhook writes the annotation `mimic.platform.io/mesh-application` on each new injected pod. The
  name is that of the Deployment, or the value of the new label `mimic.platform.io/application` in the pod template. A wrong
  value does not stop the injection or the mocks: the pod gets the annotation `mimic.platform.io/mesh-skipped`.
  - **Upgrade:** a new `ValidatingAdmissionPolicy`, `<release>-mesh-marks`, applies to each user. It refuses a false name on a new
    pod, and a change of the name or of the label `mimic.platform.io/gateway` on a pod that exists. It refuses the label
    `mimic.platform.io/mesh-tls`, which a later version uses. It does not apply in the release namespace and in the `kube-*`
    namespaces that mimic excludes. With `mesh.enabled: false`, there is no policy and no annotation.
  - **Upgrade, with another scheduler than the one of Kubernetes:** some schedulers, for example Volcano, copy the annotations of a
    pod to its binding. The policy refuses this binding, and the new injected pods stay `Pending`. Add the user of the
    scheduler to the new chart value `mesh.trustedSchedulers` in the same upgrade. The section Upgrade of the wiki page
    Install gives the check.
- **The controller watches the pods of the cluster.** The third part of the encryption between pods. **The traffic between pods
  stays plain,** and nothing uses the pods yet. The controller asks for their metadata only, and keeps the names, the keys of
  mimic and the owner of each pod that runs. `mimic_mesh_objects` has the new `kind` `pod`.
  - **Upgrade:** with `mesh.enabled` (the default), the ClusterRole of the controller gets `list` and `watch` on `pods` in each
    namespace. RBAC cannot limit this to the metadata, so a stolen token of the controller can read whole pods. With
    `mesh.enabled: false`, there is no rule and no request. If the rule is absent, the controller works as before, and
    writes a WARN `mesh watch error` each 10 s.
- **Certificates of the mesh.** The fourth part of the encryption between pods. **The traffic between pods stays plain.**
  The sidecar API has the new route `POST /v1/mesh/certificate`: a pod gets a certificate of 24 h for its own application, and no field of the request can change the name. New metric: `mimic_mesh_certificates_total`.
  The new chart value `mesh.tls.trustDomain` (`MIMIC_MESH_TRUST_DOMAIN`, default `cluster.local`) is the first part of each
  identity.
  - **Upgrade:** nothing to do. With `mesh.enabled: false`, the route answers `404`.
- **Each new sidecar gets a certificate.** The fifth part of the encryption between pods. **The traffic between pods stays plain,**
  and nothing uses the certificate yet. With the mesh on, a sidecar asks the controller for a certificate at start and after 7 to
  8 hours. The private key stays in its memory. Without a certificate, the pod starts, becomes Ready and serves its traffic as
  before. New metrics of the sidecar: `mimic_mesh_certificate_requests_total`, `mimic_mesh_certificate_expiry_timestamp_seconds` and
  `mimic_mesh_trust_root`. New path on its admin port: `/readyz/mesh`, which no probe uses yet.
  - **Upgrade:** a running pod changes only when you restart it. A sidecar that gets no certificate writes one WARN
    `mesh certificate request failed`, and tries again after at most 60 s. The wiki page Troubleshooting gives the causes.
- **Docker Compose (#1026).** The new optional file `compose.mimic-monitoring.yaml` adds Prometheus and Grafana to a
  project, on `http://localhost:3000`. The home page shows all the intercepted services: their state and mode, the calls,
  the errors and the response times of each dependency, and the calls that the mock does not know.

### Fixed

- **`spec.mock.matchHeaders` also compares a header with many values (#1068).** A header with many values, such as a tenant,
  was not compared after three calls. A sample recorded before the header was in the list could answer in place of the
  sample with the right value.
- **Gateway.** The memory of a gateway pod stays in its documented limit when many HTTP/2 clients send large request
  heads or bodies that wait. **New limits for HTTP/2, in the gateway, the sidecars and the controller:** a head or trailers have at most
  128 field lines, and the trailers of a request at most 8 field lines and 1 KiB. A request head over the limit gets
  `431`. For the other cases, the stream is reset, so a response of a pod over the limit is an error. In the gateway, an
  HTTP/2 request head is at most 48 KiB (it was 64 KiB), the heads in progress on one connection use at most 96 KiB of
  memory, a request with a head of more than about 15 KiB (less with many field lines) is not mirrored, and a request with a method of more than
  64 bytes gets `400`.
  - **Upgrade:** the memory rule is now `gateway.maxConnections` × 768 KiB + 48 MiB (it was 384 KiB), and the default
    memory limit of a gateway pod is `448Mi` (it was `256Mi`). The memory request does not change. If you set
    `gateway.resources.limits.memory` yourself, the chart and the controller refuse a limit that is too small: 512
    connections need `432Mi`.
- **Status of `HTTPRoute`, `Gateway` and `GatewayClass` (#1038).** When the two replicas of the controller did not have the
  same view of the cluster for some time, each one replaced the status of the other without end. A replica now writes the
  same status again after 30 seconds at the earliest. A status that another tool changes comes back in this time too.
- **Limit of the notes of the pulls.** The controller notes when each pod last pulled its recordings. In a namespace, it now
  does this for the deployments that a `MimicWorkload` names, and for `MIMIC_STORE_MAX_DEPLOYMENTS` other deployments at
  most. You can raise this variable. The answers to the pods do not change.
- **Gateway.** `mimic_mesh_requests_total` and `mimic_mesh_request_duration_seconds` now count the requests that the
  gateway refuses, such as `no-route`. For the answers `no-backend` and `invalid-backend`, the label `backend` is now `none`
  and `invalid`, as in the sidecars. **Check your alerts** if they use the old values.
- **Gateway (#816).** A gRPC request to a backend that knows only HTTP/1.1 no longer sends client bytes to it, and no
  longer ejects its pods. The gateway waits for the `SETTINGS` of the pod.
- **Gateway and mesh (#816).** A body is no longer lost when the pod answered in HTTP/1.0 with `keep-alive`.
- **Private keys in the log of the controller.** When the API server gave an answer that was not a valid Secret, the
  controller wrote the whole answer in a WARN line, with the TLS seed or the key of the webhook certificate. No line
  holds an answer now. A request for one of these Secrets ends after 10 s.
- **Docker Compose (#891).** The controller writes a WARN when the workload name of a sidecar is in no item of the
  workloads file, with the names that the items name. Before, only the INFO line of the request said `forbidden`.
- **Mode (#900).** A sidecar gets its mode also when the controller cannot reach Valkey. Before, a service in `mock` whose
  sidecar never got a first answer stayed in `discovery` and made real calls.
- **Mode.** When the controller lists the `MimicWorkload`s again, a service in `mock` no longer looks like `none` for a
  moment. Before, a sidecar that asked in that moment made real calls until its next pull.
- **Docker Compose and VMs (#900).** At its first start, a sidecar makes no real call before the controller gives it its
  mode. `/readyz` answers `503` until then, so Docker Compose does not start the service, and systemd waits before it starts
  the application. Before, the sidecar was ready at once in `discovery`, and the calls of a service in `mock` were real.
  With a wrong workload name, `docker compose up` now fails. In Kubernetes nothing changes: the webhook gives the mode to
  each pod. **Upgrade:** a sidecar that was always in `discovery` has no saved mode, so it must reach the controller
  once after the upgrade. Or set `MIMIC_MODE` for the sidecar.
- **Webhook (#890).** More than 64 names in `spec.discovery.redact`, over several `MimicWorkload`s of one deployment, no longer
  stop its new pods. A pod takes up to 1024 names.
- **Gateway (#865).** After a change of the listeners, `Programmed` is `True` only when no old pod is left. Before, it could
  be `True` while the Service still sent connections to pods that did not listen on a new port.
- **Watches of the controller.** The controller does not read the field `managedFields` of the objects that it watches. One
  object that it cannot read does not stop the list of the others: the controller leaves it out, and writes the WARN
  `object not readable, skipped` with its kind, its namespace and its name.
  An object that is left out has no effect: the application of a `MimicWorkload` that is left out is no longer mocked.
- **Gateway.** The end of a `GatewayClass` reaches the controller at once. Before, the controller continued to serve the
  Gateways of a deleted class until its next full list.
- **Logs.** The lines of the Kubernetes client under `ERROR` do not reach the log, with each value of `MIMIC_LOG`. They
  can hold whole objects of the cluster. The controller writes its own line for a watch that fails.

### Security

- **Zeroized mesh key generation (#934).** `MeshKey::generate` now draws scalar bytes into `zeroize::Zeroizing` and
  encodes temporary PKCS#8 DER bytes with `p256::SecretKey` and `SecretDocument` (`ZeroizeOnDrop`) instead of leaving an
  unzeroized `ring::pkcs8::Document` buffer on the stack.
- **Images of the monitoring (#1022).** Prometheus 3.17.0, Grafana 13.3.3 and Redis exporter 1.100.0. CI now scans the images of
  other projects that the chart installs, each week and when a pin changes. `images/trivyignore.yaml` lists the CVEs that remain,
  with a reason and an end date for each one.
- **Valkey image (#808).** The chart and the Docker Compose example use a new build of the Valkey image, with the fixes of
  busybox (CVE-2026-38754 and CVE-2026-124747) for amd64 and arm64. The two exceptions of the image scan are removed.

## [1.0.0-beta.1.rc.1] - 2026-12-24

**What this release is.** The first release candidate of the mimic 1.0.0 beta, for first users. mimic records the
HTTP and gRPC APIs of a service and the calls that it makes, then mocks these calls. It runs in three places:

- **Kubernetes**, with the Helm chart. Only here: the mesh between the services, the gateway and the load tests.
- **A Linux virtual machine**, with systemd units. The controller stays in a cluster.
- **Docker Compose** on a laptop, with no cluster.

It is a **beta**: do not use it for a critical production service. It has **no mTLS** between the services, and it
creates **no traces** (OpenTelemetry). Read the upgrade notes before you upgrade from 0.2.0-alpha.3.

### Upgrade notes

- **Upgrade from 0.2.0-alpha.3.** Use the command of the wiki page Install, with `--reset-then-reuse-values` (Helm 3.14 or
  later). Running pods keep the old sidecar until you restart them. Upgrade the controller first, then restart the
  pods. There is no upgrade from the legacy `v0.1.0`.

- **The mesh is on by default (#443).** After the restart of a pod, its sidecar balances the HTTP calls to the
  Services of the same namespace over the pods, and tries some failed calls again, in each mode. It also removes the
  `x-mimic-*` fields from the responses of the application. To keep the old behaviour, set `mesh.enabled=false`.

- **The webhook fails open (#635).** In 0.2.0-alpha.3, Kubernetes refused a new pod while the controller was down. Now
  the pod starts **without a sidecar**, and its calls are real, also if its Deployment is in `mock`. The metric
  `mimic_status_pods_without_sidecar` counts these pods. See "Pods without a sidecar" in the wiki page Operations.

- **Find pods without a sidecar after this upgrade (#881).** The old controller pods have no `preStop` sleep, so
  this upgrade can still admit pods without a sidecar. After it, list them (wiki "Operations", "Pods without a
  sidecar"; a `MimicWorkload` shows `ModeApplied` `False`, reason `PodsWithoutSidecar`) and run
  `kubectl rollout restart` of their deployments.

- **The controller exits `2` when `MIMIC_STORE_TTL` is less than 3 times `MIMIC_STATUS_INTERVAL` (#611).**
  A pinned mock asset stays in Valkey only while a status pass moves its expiry again. The check keeps
  a margin of three passes. The defaults (`30d` and `30s`) are far inside the limit, and the chart does not
  set `MIMIC_STORE_TTL`. If you set a custom `MIMIC_STORE_TTL`, check it against `MIMIC_STATUS_INTERVAL`
  before you upgrade.

- **Match policy `strict` is the new default (#607).** `spec.mock.match` defaults to `strict`. Existing
  `MimicWorkload` objects without `spec.mock.match` become `strict` at upgrade, so unrecorded request
  shapes or IDs in `mock` return `599` (`no_match`) instead of `endpoint` or `fallback`. To keep
  the old behaviour, set `spec.mock.match: lenient` on the `MimicWorkload`. A running pod keeps its
  old sidecar, which applies `lenient`, until the pod is recreated.

- **Mode `none` is the new default (#439).** A Deployment injected by label with no `MimicWorkload` is now in
  `none`: proxied, nothing recorded, no report shipped, outbound TLS passed through. It was in `discovery`. To
  record it, create a `MimicWorkload` with `spec.mode: discovery`; pods follow within one egress pull interval,
  with no restart. `MimicWorkload`s created before this release keep the `spec.mode: discovery` the API server
  stored at their creation (defaults are persisted on write), so they keep recording. `none` means "proxy only,
  nothing recorded"; it does not mean "no mesh" (the mesh has its own switches, see below).
  The persisted `discovery` is not a manifest default: recreating a `MimicWorkload` from a manifest without
  `spec.mode` (a GitOps prune and resync, delete and apply, a PUT) gives `none`. Set `spec.mode: discovery`
  explicitly in your manifests.

- The gRPC messages and trailers are stored in a key of their own (`mimic:v1:{<ns>/<dep>}:grpc`); `:report` and `:outbound` keep the formats that 0.2.0-alpha.3 reads, so a rolling controller upgrade or a rollback keeps every workload served and only loses the gRPC data (the keys expire after `MIMIC_STORE_TTL`).

- **Roll back only out of `mock`.** Set each `MimicWorkload` to `discovery` before a `helm rollback`.

- **The CRDs are `v1alpha1`.** They can change incompatibly before `1.0.0`. Helm keeps them after an uninstall.

### Features

Some entries describe one step of a feature. An entry above completes them, for example the routing of the gateway.

- **Pinned recordings, with export and import (#611, #709).** You can pin the recorded egress of a Deployment as an
  immutable set with a SHA-256 digest, and select it with `spec.mock.asset`. You can export it as a file and import it
  in another cluster (`assets.import.enabled` and `spec.mock.assetImport`, off by default). See the wiki page
  Multi-environment.

- **High availability of Valkey (#635).** With `valkey.ha.enabled`, the chart runs three Valkey pods, each with a
  Sentinel. It is off by default, and the production overlay sets it on.

- **Local mode with Docker Compose (#585).** A developer can use mimic on a laptop, with no cluster: discovery, the
  UI, mock and the import of a mock asset. One override file adds the controller, Valkey, and a sidecar beside each
  selected service. The services do not change. The example is `examples/docker-compose/`. It runs on Docker Engine
  and on rootless Podman 6 or later, on Linux. The parts are: `mimic-init hold`, which installs the redirection in the
  network namespace of one service and stops when it cannot; the controller with `MIMIC_PLATFORM=local`, which reads its
  workloads from a file, follows its changes, and needs no Kubernetes API; `MIMIC_UI_PEERS`; `MIMIC_CONTROLLER_CA_FILE`
  for the sidecar; and the health check `--ready` of the controller and the sidecar. Docker Desktop and `--scale` are not supported. See the wiki page
  "Docker Compose".

- **Workloads on virtual machines (#586).** A workload outside Kubernetes can use mimic for discovery and mock.
  The VM runs `mimic-init` (`nft` rules, `MIMIC_REDIRECT_TARGET=host`) and `mimic-sidecar` in the role
  `external` as systemd services. The controller gets a second HTTPS listener for the VMs, off by default
  (chart `vm.enabled`, `vm.sourceRanges`; `vm.enabled` needs
  `networkPolicy.enabled=true`). A VM authenticates with a service account token that is bound to a
  Secret, and `MimicWorkload.spec.vm.serviceAccountName` permits it. The status counts instances
  (`status.mode.instances`, `otherInstances`). See the wiki page "Virtual machines".
  Mesh membership and load tests of a VM are not in this version.

- **Gateway HTTPS listeners (#458).** The mimic Gateway now supports `protocol: HTTPS` listeners
  with `tls.mode: Terminate` and same-namespace `Secret` `certificateRefs` (up to 16 distinct
  Secrets per Gateway, mounted read-only by the kubelet at `/var/run/mimic/certs/<secret>` with
  mode `0440` and `fsGroup: 65532`; zero Secret RBAC on the controller). Includes SNI listener
  selection with `421` `misdirected` enforcement, hot certificate rotation
  (`MIMIC_GATEWAY_CERT_POLL`, atomic `..data` reads), TLS 1.2 and 1.3 (AEAD with ECDHE, ALPN
  `http/1.1`, no early data, no client certificate), a 4-turn handshake CPU cap, VAP `mimic-cert-*`
  rules, and metrics `mimic_gateway_tls_handshakes_total{result}` and
  `mimic_gateway_certificates{state}`.

- **gRPC field names from server reflection (#462).** When an inbound `h2c` call gets an
  `application/grpc` or `application/grpc+proto` response, the sidecar runs one bounded reflection
  lookup (`v1` then `v1alpha`, at most 4 ports, 2 s timeout, 1 MiB total responses, local original
  destination only, never outbound). While the lookup runs, gRPC exchanges of that port drop as
  `reflection_pending` in `mimic_discovery_exchanges_total`. Field names feed the name rules of
  redaction and travel on inbound samples in `request.fields` and `response.fields` (report version 3,
  stored in Valkey `:grpc`). The controller validates `fields` (`malformed` on error), re-redacts
  with them, and emits property `title` in OpenAPI documents. New sidecar metric
  `mimic_grpc_reflection_total{result}` (`loaded`, `unavailable`, `timeout`, `too_large`, `invalid`,
  `limit`).
- **Passthrough connections in mode `mock` go through the mesh (#549).** A connection to a
  `spec.mock.passthrough` destination that is in the mesh view now gets the mesh policies in `mock`, as in
  `discovery`: routes, retries, mirrors, the breaker, outlier detection and faults. Cleartext HTTP/1 and `h2c`
  (PR #720), intercepted TLS, TLS passed through and opaque TCP (PR #729) all take this path. The SNI decides
  once per connection. A load test in `mock` now also reaches route backends and mirror Services of a
  passthrough destination, and retries add requests. A connection that is silent for 1 s and a connection to an
  opaque port keep the byte relay. No new variable, metric or log field.
- **Resources for the injected `mimic-init` (#477).** The chart value `inject.initResources` (default requests
  `10m` / `16Mi`, limits `100m` / `32Mi`, also set in `values-production.yaml`) reaches the webhook as
  `MIMIC_INJECT_INIT_RESOURCES`, and the webhook sets it on `mimic-init`. Namespaces with a LimitRange or a
  ResourceQuota that needs requests and limits now admit injected pods. A value that is not JSON for `resources`
  makes the controller exit `2`, as for `MIMIC_INJECT_SIDECAR_RESOURCES`.
- Opaque TCP policy in `mock` (#608): added `spec.mock.tcp` (`relay` default, or `refuse` to close
  opaque TCP without connecting) and sidecar startup `MIMIC_MOCK_TCP`; added
  `mimic_mock_relayed_total{port}`, `Mimic-Relayed`, and `status.mode.relayed` /
  `status.mode.relayedTruncated`; opaque traffic to a `spec.mock.passthrough` IP entry now counts as
  `passthrough` instead of `tunnel`.
- `MimicWorkload` `ModeApplied` condition (#606): added `status.observedGeneration`,
  `status.mode.readyReplicas`, condition `ModeApplied` (`PodsFollowing`, `PodsNotFollowing`,
  `PodsWithoutSidecar`, `NoPulls`), printer column `Applied`, and
  `mimic_status_deployment_reads_total{result}`.

- Autoscaling on the admission contract (#455, M5), with KEDA's Prometheus scaler on `mimic_admission_utilization`.
  Mimic installs neither KEDA nor a `ScaledObject` and its controller gains no RBAC: reviewed examples ship in
  `deploy/autoscaling/`, outside the chart. `keda-values.yaml` installs the chart `keda` 2.21.1, pinned by the
  SHA-256 of its archive and its three images by digest, with Secrets read in KEDA's namespace only, no `*/*` or
  `*/scale` rule, no aggregation to the default roles, and KEDA's NetworkPolicies plus egress to the API server on
  TCP 443 and 6443. `scaledobject.yaml` scales `shop/cart` on
  `sum(mimic_admission_utilization{job="mimic-sidecar",namespace="shop",deployment="cart"})` with `threshold: "0.7"`
  and `AverageValue` (70 % of the contract per pod), `minReplicaCount: 1`, `maxReplicaCount` set, no `fallback`, and
  `ignoreNullValues: "false"`, so that without a contract the HPA reports `FailedGetExternalMetric` and holds its
  replicas. It reads the bundled Prometheus; `scaledobject-external.yaml` reads an external one through a
  `ClusterTriggerAuthentication` whose token and CA are in a Secret of KEDA's namespace. New chart value
  `monitoring.prometheus.queryFrom`: NetworkPolicy peers admitted to port 9090 of the bundled Prometheus besides
  Grafana, for the KEDA operator (each peer reads every series). `keda-auth-policy.yaml`, a
  `ValidatingAdmissionPolicy` applied with the external variant, refuses a `ScaledObject` or `ScaledJob` whose
  trigger uses that credential with another `serverAddress`, another type, `unsafeSsl` or a `FromEnv` key, so the
  token reaches the configured address only. `keda-scaledobject-editor.yaml` is a ClusterRole granting `scaledobjects`
  only, to bind per namespace. The bundled Prometheus bounds each query: `--query.timeout=15s`,
  `--query.max-samples=5000000` and `--query.max-concurrency=4`. KEDA 2.21 needs Kubernetes 1.34 or later. No new
  `MIMIC_*` variable, metric or Rust code. See Autoscaling on the admission contract in the wiki page Monitoring.

- The mimic Gateway: GatewayClass `mimic` and the Gateway reconciler (#456, M6, off by default). With
  `gateway.enabled`, the chart creates the GatewayClass `mimic` (`controllerName: mimic.platform.io/gateway-controller`).
  Each `Gateway` of a mimic class in a namespace of `gateway.namespaces` gets a gateway Deployment, Service and
  PodDisruptionBudget named `<gateway>-mimic` (GEP-1762, a hashed form for a long or dotted name), owned by the
  Gateway. The controller applies them by server-side apply (field manager `mimic-gateway`) and writes the standard
  status: `Accepted`, `Programmed`, the listeners and `status.addresses`. The gateway pods run `mimic-sidecar` with
  `MIMIC_ROLE=gateway`: HTTP/1.1 and HTTP/2 with prior knowledge on the `HTTP` listener ports, every request answered
  `404` `x-mimic-error: no-route` until routing (#457); HTTPS listeners come with #458. Replicas come from the
  annotation `mimic.platform.io/replicas` in `spec.infrastructure.annotations` (default 2, no HPA). The controller
  refuses, never applies in part: `spec.tls`,
  `spec.addresses`, `spec.allowedListeners`, `spec.infrastructure.labels` and other annotations, unknown fields,
  listener `filters`, `allowedRoutes.namespaces.from: Selector`, and protocols other than `HTTP`. It never changes or
  deletes an object of the generated name that it does not manage (`Programmed: False`, `Invalid`, WARN
  `gateway object not managed`). A Gateway of a mimic class in a namespace that is not listed gets no status, and the
  controller keeps only the namespace, name and class of the Gateways it does not serve. New chart values
  `gateway.enabled`, `gateway.namespaces`, `gateway.serviceType` (`ClusterIP`, `NodePort`, `LoadBalancer`),
  `gateway.maxReplicas` (10), `gateway.maxConnections` (512, the connection cap of each gateway pod),
  `gateway.admittedAnnotations` (`[]`) and `gateway.resources` (limit memory `256Mi`); the chart fails without
  `mesh.enabled`, `image.digest`, a namespace, the Gateway API CRDs or `limits.memory`, and when
  `gateway.maxConnections` × 384 KiB + 32 MiB does not fit `limits.memory` (covering kernel socket buffers bound
  at 16 KiB `SO_RCVBUF`/`SO_SNDBUF`, 8 HTTP/2 streams (#765), 16 KiB HTTP/2 send buffer, and write-stalled HTTP/2 read
  backpressure, #745). New controller variables
  `MIMIC_GATEWAY_NAMESPACES`, `MIMIC_GATEWAY_SERVICE_TYPE`, `MIMIC_GATEWAY_MAX_REPLICAS`,
  `MIMIC_GATEWAY_MAX_CONNECTIONS`, `MIMIC_GATEWAY_RESOURCES`;
  new sidecar variables `MIMIC_ROLE`, `MIMIC_GATEWAY_PORTS`, `MIMIC_GATEWAY_HEADER_TIMEOUT`,
  `MIMIC_GATEWAY_IDLE_TIMEOUT`. New metrics `mimic_gateway_reconciles_total{result}` and
  `mimic_gateway_gateways{state}`; the gateway pods give `component="gateway"`. **New RBAC** (only with
  `gateway.enabled`): `get`, `list`, `watch` on `gateways` and `gatewayclasses` and `patch` on `gatewayclasses/status`,
  cluster-wide; `patch` on `gateways/status` and `get`, `create`, `patch`, `delete` on `deployments`, `services` and `poddisruptionbudgets` through a
  ClusterRole `<release>-gateway` bound by a RoleBinding in each listed namespace only. No Secret, pod or Namespace
  read is added. **New admission policy** `<release>-gateway` (`failurePolicy: Fail`): the controller can write only
  labelled gateway objects of the fixed shape (the chart image by digest, no volume, no token, no host access, no
  capability) in the listed namespaces, checked by key allowlists and exact label sets; it admits no annotation
  that the controller adds, but the keys of `gateway.admittedAnnotations`. Gateway pods run as UID 65532 under Pod Security `restricted`. Delete the
  Gateways before you disable the gateway or unlist a namespace: their objects stay unreconciled otherwise. See the
  wiki pages Gateway, Security, Monitoring and Troubleshooting.

- The gateway routes HTTP (#457, M6, with `gateway.enabled`). The gateway pods now send each request to a backend
  of the `HTTPRoute`s that attach to their Gateway, with the routing of the mesh: weights, retries, timeouts, mirrors,
  the breaker, ejection and the header modifiers. The controller attaches the routes (`allowedRoutes` `Same` and `All`,
  `hostnames`, `sectionName`, `port`) and writes the status of each route (`Accepted`, `ResolvedRefs`, reasons
  `NoMatchingParent`, `NotAllowedByListeners`, `NoMatchingListenerHostname`) and `attachedRoutes` of each listener. The
  most specific listener hostname wins first, then the most specific route hostname. A backend in another namespace
  needs a ReferenceGrant. The edge refuses with `400` `invalid-request` (both `Content-Length` and `Transfer-Encoding`,
  an ambiguous host, dot segments, `\` and `#` in the path) and with `501` `unsupported` (`Upgrade`, `CONNECT`) before any
  backend. The gateway removes every `x-mimic-*` field and `mimic-load-run` from requests, and every `x-mimic-*` field
  from responses. It adds no forwarding field. **New sidecar API endpoint** `GET /v1/gateways/<gateway>/view?format=1`
  (the gateway view, long poll, the same token rules as the mesh view). **New variables**, set by the controller on the
  gateway pods: `MIMIC_CONTROLLER_URL`, `MIMIC_CONTROLLER_CA` and `MIMIC_GATEWAY_NAME`. **New sidecar variables**
  `MIMIC_GATEWAY_STREAM_IDLE_TIMEOUT` (`300s`) and `MIMIC_GATEWAY_DRAIN_DELAY` (`5s`), not set by the controller. A
  gateway pod is ready only when every listener is bound and it holds a view. New metrics: `direction="gateway"` on
  `mimic_http_requests_total` and its companions, with the winning hostname as `authority`. **Policy change:** the
  admission policy `<release>-gateway` now admits exactly three more things on the gateway Deployment: the three
  variables above (with the exact URL of the controller, a PEM CA of at most 16 KiB and the Gateway name), the
  projected volume `mimic-token` (audience `mimic.platform.io`, 3600 s, one source) and its read-only mount at
  `/var/run/secrets/mimic.platform.io`. The pod still has no Kubernetes API token, and #457 adds no RBAC rule. The
  gateway Deployments roll at upgrade. **Memory check:** the check of `gateway.maxConnections` is now
  `gateway.maxConnections` × 384 KiB + 48 MiB against `gateway.resources.limits.memory` (it was 32 MiB), so the
  default `512` and `256Mi` use 240 MiB. A chart with a smaller limit fails at `helm template`. See the wiki pages
  Gateway, Security, Monitoring and Troubleshooting.

- Admission signalling (#454, M5). New sidecar metrics: `mimic_admission_requests_total{result}` (`admitted`,
  `queued`, `overloaded`, `queue-timeout`, `cancelled`; demand is `admitted + overloaded + queue-timeout`) and
  `mimic_admission_in_flight_seconds_total`, from the first contract applied; the gauges `mimic_admission_in_flight`,
  `mimic_admission_queue_depth`, `mimic_admission_limit{kind}` and `mimic_admission_utilization`, only while a
  contract is in force (absent without one, never 0). The utilisation is
  `max(avg(in flight) / concurrency, avg(demand) / rps)` over a 15 s exponentially weighted average, refused demand
  included and not capped at 1, the signal #455 will scale on. The metrics are taken from the admission counts on
  one 100 ms timer, never on the request path. One INFO `admission contract changed` per change of the contract in
  force, with `concurrency`, `rps`, their `previous_*` values and the view's `etag`. The `x-mimic-error` reasons are
  one table, shared by the answer, the access line's `reason` and the metric labels; the attempt outcomes keep their
  M2 spelling (`queue_timeout`). `mimic_load_inbound_total` gains `refused_admission`, and `forwarded` counts only
  what reached the app. Load tests no longer stop `Unverified` at an inbound refusal of the target's sidecar
  (`503` `overloaded`, `queue-timeout` or `connect-failed`, bound to the target's pod and address): it is counted in
  a new `mimicErrors` map of the results, in total and per endpoint, and in `mimic_load_requests_total{result}`. It
  counts in `requests` and `rps`, not in `statuses` nor the latency, and never verifies a target. Dashboards:
  `mimic-sidecar` gains the rows *Mesh* and *Admission*, `mimic-mock-load` the panel "Admission by result". No new
  `MIMIC_*` variable, RBAC rule or chart value. See Admission metrics in the wiki page Monitoring and Finding and
  setting the contract in the wiki page Load test.

- Admission contract in the inbound sidecar (#453, M5): `admission` (`concurrency` 1 to 100 000, `rps` 1 to
  1 000 000, both required) on a `MimicConfig` that targets a Deployment, carried into the view and enforced **per
  pod** by each pod's inbound sidecar, without a restart. A request is admitted while fewer than `concurrency` are in
  flight and a token is left in a bucket of rate `rps` and size `max(1, ⌈rps / 10⌉)`; otherwise it waits in a FIFO
  queue of `max(1, ⌈concurrency / 10⌉)` places, refused `queue-timeout` after 150 ms or `overloaded` at once when the
  queue is full (neither configurable). A request holds its slot until its response is complete, so long-lived
  responses hold it for their whole life. HTTP/1 request heads are held whole until admitted; `h2c` streams are
  metered from their headers; inbound TLS, opaque TCP, admin-port probes and upgraded bytes are not metered. The
  refusal is the sidecar's own `503` with `x-mimic-error`, `x-mimic-endpoint`, `x-mimic-origin: inbound; pod=<name>`
  and `content-length: 0`; the app sees nothing of it, meshed callers retry it on another pod for every method, and
  callers without a sidecar get it as it is. Each refusal has an inbound access line with `reason` and counts in
  `mimic_http_requests_total` and `mimic_discovery_exchanges_total{result="synthetic"}`; one WARN
  `admission contract unknown` when a new pod has no view after `MIMIC_MESH_STARTUP_WAIT`. Without a contract nothing
  changes. See Admission contract in the wiki page Mesh.

- Fault injection in the sidecar (#452, M4): `faults` on a `MimicConfig` that targets a Service (at most 16, each
  with an optional `match`, one Gateway API `HTTPRouteMatch`, and `abort` (`percent`, `status` 200 to 599) and/or
  `delay` (`percent`, `fixed` 1 ms to 60 s)). Every injected caller's sidecar applies the faults of the drawn
  backend Service to its mesh-routed requests: the first fault whose `match` holds, in the config's order, with the
  abort and the delay drawn independently and an abort winning. An abort is answered at once with the configured
  status and `x-mimic-error: fault-injected`, without any try, breaker slot, retry budget, mirror, outlier outcome
  or record; a delay is waited inside the breaker slot, before the first try, and counts against the route's
  `request` timeout, never `backendRequest`. Mocked calls, L4 connections, `Upgrade`, `CONNECT`, mirror copies,
  stale views, inbound traffic and passthrough connections accepted in mode `mock` (#549) are never faulted. New
  metric `mimic_mesh_faults_total{service,kind}`, `reason="fault-injected"` in `mimic_mesh_requests_total`, access
  fields `fault` and `fault_delay_ms`. See Fault injection and its resilience-test recipe in the wiki page Mesh.

- Outlier detection and circuit breaker in the sidecar (#451, M4): `outlierDetection` (`consecutiveFailures` 5,
  `consecutive5xx` 0 = off, `baseEjectionTime` 30 s, `maxEjectionPercent` 50) and `circuitBreaker`
  (`maxRequests` 1024, `maxConnections` 1024) on a `MimicConfig` that targets a Service. A pod whose connects
  fail, or whose connections are reset before any response head, is ejected by the caller's sidecar for
  `baseEjectionTime` doubling up to 300 s, at most `⌊n × maxEjectionPercent / 100⌋` of a port at a time; admission
  refusals, timeouts and refused streams are neutral. A request over `maxRequests` of its caller pod, or with every
  endpoint ejected, is answered `503` `x-mimic-error: breaker-open` without any try. `maxConnections` replaces the
  fixed 1024 HTTP/1 connections per pool. New metrics `mimic_mesh_ejections_total{backend,reason}` and
  `mimic_mesh_ejected_endpoints{backend}`, `reason` in access lines, INFO lines `endpoint ejected` and
  `endpoint restored`, WARN `breaker open`, bench setups `mesh-eject` and `mesh-breaker`. State and counts are per
  caller pod. See Outlier detection and circuit breaker in the wiki page Mesh.

- Request mirroring in the sidecar (#450, M3): the `RequestMirror` filters of an `HTTPRoute` rule send a copy of
  the requests it routes (a `percent` or `fraction` of them, at most 16 mirrors per rule) to a pod of the mirror
  Service, in the protocol of the app, on connections of their own. The copy has the head of the primary's first
  try (before the modifier when the mirror is written before it), the whole body and its trailers, or is skipped:
  bodies share the replay buffer of retries (`MIMIC_MESH_RETRY_BUFFER`, `_TOTAL`). The response is discarded; a copy
  is never retried, never falls back and is never mirrored again, and ends at the earliest of 10 s and the rule's
  timeouts. At most 256 copies are in flight per mirror Service port and 1024 per sidecar. New metric
  `mimic_mesh_mirrored_total{backend,result}` (`sent`, `error`, `skipped_body`, `skipped_limit`), access line
  field `mirrored`, bench setup `mesh-mirror`. **Copies carry the caller's credentials, unredacted, to the mirror's
  pods**; loops across apps are not detected. See Mirroring in the wiki page Mesh.

- Route timeouts in the sidecar (#449, M3): `timeouts.request` (the whole call: every try, the pauses, the fallback
  and the response up to its last byte) and `timeouts.backendRequest` (one try) of an `HTTPRoute` rule are applied.
  Before the response head the sidecar answers `504` with `x-mimic-error: timeout`; after it the app's HTTP/1
  connection is closed or its HTTP/2 stream reset. A timeout is never retried and asks nothing of the retry
  budget; `0s` or no value means no timeout, and there is no default. Access lines gain `result: timeout` and
  `timeout`; `mimic_mesh_attempts_total` has `result="timeout"` and `mimic_mesh_requests_total` `reason="timeout"`.
  See Timeouts in the wiki page Mesh.

- Routing by `HTTPRoute` in the sidecar (#448, M3): for a Service port that has routes the sidecar matches each
  request (path, method, headers, query parameters, the Gateway API's precedence), draws a backend by weight and
  sends the request to a pod of that backend with the backend's retry policy and budget, and applies the
  `RequestHeaderModifier` and `ResponseHeaderModifier` of the rule; Upgrade, `CONNECT` and L4 are not routed.
  **Behaviour change: a request that no rule of a routed port matches is answered `404` with
  `x-mimic-error: no-route`** (the default of Istio and Linkerd); a catch-all rule naming the Service itself gives
  the old behaviour back. A rule with no weight above 0 answers `500` `no-backend`, a drawn invalid backend `500`
  `invalid-backend`. Access lines gain `route` and `rule`; `mimic_mesh_requests_total` has `route` (at most 256
  values, then `other`) and new `reason` values. Upgrade the sidecars after the controller. See the canary
  walkthrough in the wiki page Mesh.

- Gateway API `HTTPRoute` in the controller (#447, M3): the controller reads `HTTPRoute`s whose `parentRefs` name a
  Service (GAMMA), compiles and validates them, puts them in the views of the callers they apply to (producer routes
  of the Service's namespace; consumer routes of the caller's own namespace) and reports `Accepted` and
  `ResolvedRefs` in `status.parents[]` (`controllerName: mimic.platform.io/mesh`; other controllers' entries are
  kept). A route with an unsupported field is `UnsupportedValue` and in no view; a backend of another namespace
  needs a `ReferenceGrant` `from` `HTTPRoute` (`RefNotPermitted` without). **The sidecar reads and checks routes
  but does not apply them yet** (#448 to #450): traffic is unchanged. New metrics `mimic_mesh_gateway_api_present`,
  `mimic_mesh_routes`, `mimic_mesh_route_status_total` and `kind="httproute"` on `mimic_mesh_objects`. New RBAC
  (with `mesh.enabled`): `get`, `list`, `watch` on `httproutes` and `patch` on `httproutes/status`
  (`gateway.networking.k8s.io`), nothing else on that group but `referencegrants` `get`, `list`, `watch`.
  **Prerequisite (optional):** the Gateway API standard-channel CRDs, version 1.2 or later (tested v1.7.0); without
  them the controller logs `gateway api crds missing` and the mesh works without routes and without
  `ReferenceGrant` consent. Upgrade the controller before the sidecars: an older sidecar refuses a view that holds
  `routes`. Route header and query values reach the views of the pods the route applies to: put no credential in a
  `RequestHeaderModifier`.

- Retry policy and budget per Service (#446, M2): `MimicConfig` targeting a Service gains `retries` (0 to 10,
  default 3; `0` also stops the fallback to the ClusterIP) and `retryBudget` (`percent` 20, `minPerSecond` 10,
  `window` 10s). Each caller pod keeps one budget per Service: a retry is granted while retries in the window
  stay within `percent` of the requests plus `minPerSecond` per second; the defaults allow 100 retries per 10 s
  plus 20 % of the requests. A refused retry returns the failure as is, is counted in
  `mimic_mesh_retry_budget_exhausted_total{backend}` and logged as the warning `retry budget exhausted` (at most
  once per second per backend). The view's `policy` carries both fields: upgrade the controller before the
  sidecars, since a sidecar refuses a view without them.
- Retries of mesh-routed requests (#445, M2): a request whose failure happened before the app could process it
  is tried again on another pod, at most 3 times (4 tries), then on the original destination when every try
  failed to connect. Retried: connect failures and refused HTTP/2 streams for every method, a trusted refusal
  (`503` with `x-mimic-error: overloaded` or `queue-timeout` and `x-mimic-endpoint` naming the pod of the try,
  cleartext only) for every method, and a close or reset before any response head for `GET`, `HEAD`, `OPTIONS`,
  `TRACE`, `PUT` and `DELETE`. A response of an app is never retried. Request bodies are held for replay up to
  `MIMIC_MESH_RETRY_BUFFER` (64Ki) per request and `MIMIC_MESH_RETRY_BUFFER_TOTAL` (8Mi) in all. The access line
  gains `attempts`; new metrics `mimic_mesh_attempts_total`, `mimic_mesh_retries_total`,
  `mimic_mesh_retries_skipped_total`, `mimic_mesh_retry_buffer_bytes`. The retry budget is #446 (below).
- **Meshed sidecars remove `x-mimic-*` fields from app responses** (#445, M2): with `MIMIC_MESH=on` (and a view
  that does not say `"mesh": false`) the inbound side removes every response field whose name starts with
  `x-mimic-`, so that only a sidecar writes them; counted in `mimic_mesh_stripped_headers_total`. A response the
  sidecar cannot frame then closes the inbound connection (`mimic_mesh_unframed_closes_total`). With the mesh off
  the relay is byte-exact as before.
- The sidecar follows its mesh view (#442, M1): with a controller URL it long-polls
  `GET /v1/workloads/<deployment>/mesh` (backoff 1 to 30 s with jitter, token read again for each request, view
  validated and bounded, an older generation refused), keeps the last view in `/mimic/state/mesh.json` for a
  container restart, and classifies each outbound connection as in the view or unscoped
  (`mimic_mesh_unscoped_connections_total`). The mode of the view is applied like a pulled mode. No traffic
  changes: every byte still goes to its original destination. New metrics `mimic_mesh_view_pulls_total`,
  `mimic_mesh_view_age_seconds`, `mimic_mesh_view_services`, `mimic_mesh_view_endpoints`; new variables
  `MIMIC_MESH`, `MIMIC_MESH_STALE_AFTER`, `MIMIC_MESH_STARTUP_WAIT` (chart: `mesh.enabled`, `mesh.staleAfter`,
  `mesh.startupWait`, written to the sidecars by the webhook). `/readyz` waits for the first view, at most
  `MIMIC_MESH_STARTUP_WAIT`. Pods injected before this release have no `MIMIC_MESH` and keep today's behaviour (the sidecar's own default is `off`) until they are recreated.
- The controller serves the mesh view (#441, M1): both replicas watch Services, EndpointSlices, Deployment metadata,
  `MimicConfig`s, `MimicWorkload`s and, when its CRD exists, `ReferenceGrant`s, and a sidecar fetches its own
  deployment's view with `GET /v1/workloads/<deployment>/mesh?format=1` (long-poll, `ETag`, gzip, debounced,
  cached, with a watch budget of its own). `MimicConfig` statuses (`Accepted`, `ResolvedRefs`, `RefNotPermitted`
  without a `ReferenceGrant`) are written by server-side apply, field manager `mimic-mesh`. Chart: `mesh.enabled`
  (`false` sets `MIMIC_MESH=off`: `404`, nothing watched) and the bounds; the ClusterRole gains read-only watches
  on those kinds and `patch` on `mimicconfigs/status`. No Secret access. Nothing consumes the view until #442.
- `MimicConfig` CRD and the pure mesh view (#440, M1): the chart installs `mimicconfigs.mimic.platform.io` (kept on
  uninstall; no controller acts on it yet) and `mimic-core` gains `mesh::policy` and `mesh::view`, the scoped
  view of a deployment with the consent rule for destinations of other namespaces (a `ReferenceGrant` from
  `MimicConfig` to `Service` in the destination's namespace). Nothing changes at run time before the controller
  and sidecar use them (#441, #442).
- Mode `none` (#439): `spec.mode` accepts `none`, `discovery` and `mock` and defaults to `none` for new objects. The
  effective mode of a Deployment is `mock` over `discovery` over `none`. A sidecar in `none` records nothing,
  intercepts no TLS (`interception: mode_none`) and ships nothing, still pulls its mode and follows a switch without
  a restart; new metric `mimic_mode{mode}` and `none` in `mimic_mock_mode_switches_total{to}`; `status.mode` counts
  `none` pods.

- Client-side load balancing, step 1 (#443, M1): an outbound connection to a Service of the mesh view whose client
  speaks cleartext HTTP/1 or `h2c` is balanced per request over the pod IPs of the Service (power of two choices on
  the least request, slow start for new pods, pools per pod with `MIMIC_MESH_POOL_IDLE_TIMEOUT`). Discovery still
  records one exchange under the app's authority; the access line gains `backend` and `upstream`; new metrics
  `mimic_mesh_requests_total`, `mimic_mesh_request_duration_seconds`, `mimic_mesh_endpoint_requests_total`,
  `mimic_mesh_endpoint_in_flight` (pods capped by `MIMIC_METRICS_MAX_ENDPOINTS`, evicted 5 minutes after they leave
  the view). Everything else, and every connection with the mesh switched off (`MIMIC_MESH=off`, `"mesh": false`), keeps
  the byte relay. A mesh-routed HTTP/1 connection has the accepted limits of spec §4.1 (header order across names,
  chunk extensions, hop-by-hop fields consumed, a rejected request answered `400`). A pod that cannot be connected is replaced by another endpoint once, then by the original ClusterIP (`mimic_mesh_fallbacks_total`), and a view older than `MIMIC_MESH_STALE_AFTER` is not used for pod addresses; there is no other retry until #445. A client silent for 50 ms after connecting stays on the byte relay. Ports 25, 587, 3306, 4444, 5432, 6379, 9300, 11211, 22 and 21 are opaque (byte relay, no detection wait; `MIMIC_MESH_OPAQUE_PORTS`).
- The inbound sidecar of a meshed pod answers `503` with `x-mimic-error: connect-failed`, `x-mimic-endpoint` (its own pod address) and `x-mimic-origin: inbound; pod=<name>` when its app refuses the connection, on cleartext HTTP/1 and `h2c` (#518, spec §4.1): the caller's sidecar retries it on another pod for every method (`result="app_refused"`), counted `mimic_mesh_inbound_refusals_total`. Over TLS and with the mesh off the connection is still reset.

- The controller container declares the read API port `mimic-ui` (8080/TCP) in the pod spec, for information: it stays on loopback and no Service exposes it (#437).
- The Map tab (#468): a deterministic layered graph of which deployment calls which, built from the stored outbound counters (exchanges and share of 5xx per edge) and the Services the controller watches, with external hosts as leaves, Services of other namespaces that the caller does not declare flagged `not declared`, links to the Workloads and Endpoints tabs, a bounded size (1000 deployments, 200 other nodes, 2000 edges) and every name escaped; new read route `GET /v1/map` (JSON, or SVG with `?format=svg`). No new Kubernetes permission.
- Map tab follow-ups (#505): `GET /v1/map` reads the stored outbound calls of the first 1000 deployments only and logs a failed read at WARN; `mimic.js` also refuses links with `..`, `.` (percent-encoded too), `//` or a backslash and a root that is not an SVG-namespace `svg`.
- The UI is an explorer with four tabs (Map, Workloads, Endpoints, Load tests; the first and the last two are placeholders). The Workloads tab lists every deployment with its mode, pods and last push and links the `MimicWorkload` and `MimicLoadTest` that configure it, each with its spec as read-only YAML and its status conditions; new read routes `GET /v1/resources` and `GET /v1/workloads/<ns>/<dep>/resources` (#465).
- Production overlay `deploy/helm/mimic/values-production.yaml` (#438): three controllers spread over zones and nodes, a priority class, requests and limits on every rendered container, images by digest, the Valkey exporter and the PodMonitors on, bundled monitoring and load tests off. The chart gains `controller.topologySpreadConstraints`, `controller.priorityClassName` and `valkey.priorityClassName`, empty by default.
- Benchmarks of the sidecar: `scripts/bench.sh` runs fortio against an echo server with and without the
  sidecar at 50, 100 and 200 rps (never above), records the latencies and the sidecar CPU and RSS in
  `docs/bench/`, and cleans up its namespace on exit. Baseline B0 of 2026-11-12 in `docs/bench/README.md` (#436).
- gRPC unary calls are recorded with their messages: the samples of a gRPC endpoint hold the first request and response message (read without a schema, keyed by field number) and the response trailers, redacted before anything leaves the sidecar (JWTs, tokens, cards, high-entropy values, `-bin` metadata) and again by the controller; the OpenAPI document shows the message, and `mimic_discovery_bodies_total` counts gRPC messages as `parsed`, `opaque`, `too_large` or `encoding`. A report with such a sample is `"version": 3` and the egress set has a `format` 2 (a pull of `format=1`, which sidecars up to 0.2.0-alpha.3 make, is served without the gRPC parts); a sidecar whose controller answers `400` to version 3 posts the report again without them (`mimic_discovery_pushes_total{result="grpc_dropped"}`). Streams, per-field rules, reflection and replay are later steps (#461).
- gRPC server streaming is recorded and replayed (#464): when the request holds one message, the samples of the endpoint hold up to 64 response messages (the first as before, the others as `response.stream` with their delay since the message before, rounded up to a latency bucket, never an exact time), each redacted like a unary message by the sidecar and again by the controller, within 256 KiB of JSON together. The steps are stored in `:grpc` only (`:report` and `:outbound` stay as 0.2.0-alpha.3 reads them) and are part of the unreleased `format` 2 egress set; `format` 1 leaves them out. A mock replays the first message, then each step after its recorded delay times the latency factor, then the trailers, within 300 s; a client cancel stops the replay and frees its timer and pending slot. Client and bidirectional streaming stay passed through.
- Mock mode replays unary gRPC calls: the call is matched on its path and first request message and answered with the recorded (redacted) response message, framed, with `grpc-status`, `grpc-message` and the recorded trailers (an error status without message has no frame); placeholders are replayed as strings, `-bin` trailers are not. The sidecar now pulls the egress set as `format=2` and falls back to `format=1` when the controller answers `400` (a controller up to 0.2.0-alpha.3), where gRPC calls still get the empty message; it asks for `format=2` again every 10 pulls (#463).
- The Endpoints tab lists the inbound and outbound endpoints of a picked deployment (`/ui/endpoints?deployment=<ns>/<dep>`), filtered in the browser by method, template, authority and status class, each row linking to the Swagger UI page of its document (#466).
- The Load tests tab lists the stored runs of every deployment (phase, reason, requests, RPS, p99) and opens a run page with the error kinds and one row per endpoint; it says that load testing is disabled when `loadTest.enabled` is false, read from the new `GET /v1/features` (#467).

#### Security and safety fixes

The tests before this release found these problems. Each of them could send a call to a real service, or show data to
the wrong person. No earlier release has them: in 0.2.0-alpha.3, Kubernetes refused the new pod, and there was no
virtual machine and no Docker Compose. If you ran a build of `main`, read them.

- **Kubernetes: an upgrade or a restart of the controller could create pods without a sidecar (#881).** These pods make
  real calls, also when their Deployment is in `mock`. A controller pod that stops now continues to answer for 5 s, while
  Kubernetes sends the new requests to another pod. Some cases stay, for example the loss of a node, or a controller
  with one replica on a node that you drain: see "Pods without a sidecar" in the wiki page Operations.

- **Virtual machine: another user of the machine could read the traffic of the application (#867, #883).** While the
  sidecar did not run, this user could take its ports, and get the calls with their passwords and tokens. Now systemd
  holds the ports from the boot. During a restart of the sidecar, the calls wait and are not refused.

- **Docker Compose: a service in `mock` could call the real services at its first start (#896).** This occurred when
  Valkey started late. The controller now starts after Valkey is ready. If you copied `compose.mimic.yaml` before this
  release, copy it again.

- **Virtual machine and Docker Compose: three settings had no effect, and mimic gave no error (#887).** These are
  `mock.passthrough` (destinations that stay real), `tls.exclude` (destinations that mimic must not decrypt) and
  `discovery.redact` (more names of fields to hide). They now apply, without a restart of the sidecar.

#### Fixed

- Protocol detection reads the first bytes of a connection once (PRX-34, #788): a `Detector` keeps the point where the last read stopped, and parses a ClientHello only when its records can hold all of it. A 16 KiB request target, method or ClientHello in 1-byte TLS records, sent one byte per read, took 100 to 370 ms of CPU for each connection (release build); it takes less than 0.3 ms. The inbound refusal answer and the passthrough choice of `mock` look for the end of the head in the new bytes only. The verdicts do not change.
- The gateway gives one client connection at most 8 routed requests in flight (GW-76, GW-77, #765): its HTTP/2 `SETTINGS_MAX_CONCURRENT_STREAMS` is 8, not 32 (HTTP/1 has one request at a time). Before, one HTTP/2 connection could hold 32 slots of the in-flight cap (`MIMIC_MAX_CONNECTIONS`) with slow bodies, so 16 slow connections stopped the routing of a pod with the defaults; now it takes 64. The client keeps its other requests until a stream closes; a stream sent before the client reads the gateway's `SETTINGS` can get `REFUSED_STREAM`, which is safe to retry. No new answer, metric or variable.
- The route matcher of the gateway, the mesh and the faults (`GW-80` to `GW-82`, #780) reads the query and the header fields of a request once per selection, not once per match. On a 4 MiB gateway view, a request with a 60 000-byte query took 10.6 billion units of the test counter; it takes 236 thousand. The result does not change (GW-81). The matcher reads every query pair and keeps at most one value for each query item name, so a query item holds on the first valid pair of its name at any position (GW-82, #791: a first version read only the first 128 pairs, so 128 filler pairs before `debug=1` sent the request to a broader route while the backend still read `debug=1`).
- A client can no longer fill the log with refusals (#762): the access lines of the refusals `no-route`, `invalid-request` and `unsupported` of the sidecar and of the gateway are limited to 10 for each pair of `direction` and `reason` in each window of one second, then one WARN `refusal log limit reached` with the count `suppressed` follows. Answers and metrics do not change (spec §9 "Refusal lines").
- The gateway refuses a dot segment with a path parameter (`..;`, `.;x`, `%2e%2e;`, `..%3b`) or next to an encoded slash (`..%2f`) with `400` `invalid-request`, before any backend: a backend that removes parameters or decodes `%2F` first reads it as `..` or `.`. A `;` or `%2F` in other places passes unchanged (GW-78, GW-79, #766, #778).
- Gateway route selection (`GW-75`, #764) reads each entry of the selected listener at most once per request. A view of 4 MiB with 120 nested wildcard hostnames took 11.1 million steps (76 ms in a release build) for one request to a deep host; it takes 92 thousand steps (0.6 ms). The choice does not change.
- `RequestMirror` hot-path latency (`RTE-94`, #542): bodiless mirror copies defer their task spawn until `MirrorGate` opens after answering and counting the primary, `CopyHead` is cloned once and `Sent::Unsent` reuses the unsent request, `MirrorView` precomputes its `<service>:<port>` label with a zero-allocation 1-mirror fast path, `MeshMetrics.series` uses an `RwLock` read fast-path, and outbound mesh `H2Pool` clients use `512 KiB` stream / `1 MiB` connection windows. Both `http1` and `h2c` meet the `RTE-94` ≤ 0.2 ms p50 mirror budget.
- Every TCP socket of the sidecar (accepted, connected to the destination, pass-through) and of the controller's listeners and Valkey connections sets `TCP_NODELAY`: HTTP/2 through the sidecar no longer pays a ~40 ms Nagle and delayed-ACK stall per request (#480).
- The read-only YAML of the resource view escapes U+0085, U+2028 and U+2029 in strings and keys (YAML 1.1 line breaks); the UI router serves the resource view only under `/ui/workloads/<ns>/<dep>/resources/` and the document page only under `/openapi/` (#474).
- gRPC mock replay edges (#489): a replayed answer no longer holds the recorded `grpc-encoding` and `grpc-accept-encoding` (its frame is never compressed); `application/grpc` and `application/grpc+proto` match as one media type; a recorded trailer that no transport can send is dropped, `grpc-status` stays a valid number (else the status of the response header, else `0`), and the sidecar writes one WARN `mock trailer invalid` (names only) when it installs the snapshot; the sidecar records a gRPC response whose `content-type` is not lower case (`Application/GRPC`) as a stream. The 300 s cap of a replayed stream counts from its head, not from the request (documented, no change of behaviour).

#### Documentation

- Wiki "Gateway": routing (#457): a quick start with an `HTTPRoute`, `allowedRoutes`, a ReferenceGrant, the status of
  routes and listeners, what the edge refuses, the stripped and forwarded fields, readiness without a view and a
  NetworkPolicy example; the gateway pod token in Security; `direction="gateway"` in Monitoring; the route reasons in
  Troubleshooting.
- Wiki: new page "Gateway" (enabling, creating a Gateway, the generated objects, replicas, the Service type, the
  status, what is refused) and gateway sections in Configuration, Install, Security, Monitoring and Troubleshooting
  (#456). Design page `docs/design/mesh/m6-gateway.md`.
- Wiki: new page "Mesh" (load balancing, scope, failure behaviour, retries, limits) and mesh sections in Configuration, Monitoring, Access logs, Troubleshooting and Security.
- Wiki "Reading the API": the Endpoints tab and its filters; annotation values of the resource view are shown as set by their authors (#466, #474).
- Wiki "Access logs": every field of the sidecar's access lines, and `jq` recipes for status classes, authorities, slow calls, mock results and load-marked requests (#437).

### Accepted limits

The full list is in
[`docs/SPEC.md`](https://github.com/Thaliph/mock-server/blob/v1.0.0-beta.1.rc.1/docs/SPEC.md#111-accepted-limits) and in the wiki page
[Security](https://github.com/Thaliph/mock-server/wiki/Security). Know these first:

- **mimic is a test tool, not a security boundary.** An application with enough rights in its pod can avoid the sidecar.
- **No mTLS.** The traffic between the services is not encrypted by mimic.
- **No traces.** No test proves yet that the trace headers of an application cross mimic without a change (#876).
- **`mock` answers HTTP and gRPC only.** A cleartext connection to a database reaches the real server, unless
  `spec.mock.tcp` is `refuse`. mimic does not mock DNS.
- **A mock replays recorded samples.** It has no state between two calls.
- **The redaction can miss a value.** It is a list of names and forms. Personal data stays in the recordings.
- **Who can edit a `MimicWorkload` decides the outbound calls** of that Deployment.
- **On a virtual machine and with Docker Compose, the first start in `mock` needs the controller.** Until the sidecar gets
  its mode, it is in `discovery` and the calls are real. A wrong workload name has the same effect. Do the check of the
  wiki page before your first test (#891, #900).
- **With Docker Compose on Docker Engine, each user of the machine can read and change the recordings** in Valkey (#897).
- **On a virtual machine and with Docker Compose,** the mesh, the gateway and the load tests are not available.

## [0.2.0-alpha.3] - 2026-11-11

### Features

- `kubectl get mimicloadtest` shows the p99 latency column as `P99 MICROS` instead of `P99 ΜS`: kubectl upper-cases column names, and the micro sign became a Greek capital Mu (#431).
- Wiki onboarding: a five-page "Get started" path (Install, Quick start, Mock mode, Load test, Reading the API) whose demo injects `front` and `users`, mocks `front` with `users` scaled to 0 and load-tests `front` alone; the load test read API, kind and install accuracy, and plain wording on the user pages.

### Accepted limits

Unchanged from 0.2.0-alpha.2 (see
[`docs/SPEC.md`](https://github.com/Thaliph/mock-server/blob/v0.2.0-alpha.3/docs/SPEC.md#111-accepted-limits)
and the wiki Security page).

### Upgrade notes

- Nothing to migrate from 0.2.0-alpha.2: upgrade with `helm upgrade --version 0.2.0-alpha.3`. The
  printer column rename only changes the output of `kubectl get mimicloadtest`.

## [0.2.0-alpha.2] - 2026-11-11

### Features

- **F13, readable placeholders (#424).** Redacted values are written as a typed placeholder
  `mimic-<type>` (`Bearer mimic-token`, `a=mimic-cookie`, `mimic-jwt`, 13 types in all) instead of
  `<redacted>`, chosen by the rule that fired, never by the value. Mock answers replay the
  placeholders, and a load test sends them by default: `credentials` replaces them with the values of
  a Secret, or the test environment accepts mimic's placeholders (wiki Load test, *Testing with
  credentials*). `<redacted>` remains only in the host of a redacted outbound authority.
- Load test reconciler and read API follow-ups of the F11 reviews (#420, via #425 and #426): the
  generator policy pins `fsGroup` and the credentials Secret mode, the final verdict re-reads the
  posts, outages are logged once per reason, and the e2e checks are tighter.
- The distroless base image moves to a rebuild with the fixed `zlib1g`, and the two Trivy exceptions
  are removed (#371, via #423).
- Dependency: `jsonschema` 0.59.0 to 0.60.2, which fixes a stack overflow on `$ref` cycles (#396).
- CI runs only the jobs a change needs, and `ci-ok` fails closed on any skip its gates did not
  allow (#428, via #429).

### Accepted limits

Unchanged from 0.2.0-alpha.1 (see
[`docs/SPEC.md`](https://github.com/Thaliph/mock-server/blob/v0.2.0-alpha.2/docs/SPEC.md#111-accepted-limits)
and the wiki Security page), plus one: a real value exactly equal to a placeholder (for example
`mimic-token`) is taken for a placeholder, so mock matching skips that field and a load test treats
it as a credential field. Placeholders are public constants, not secrets.

### Upgrade notes

- Data written by 0.2.0-alpha.1 holds `<redacted>`: it is upgraded on read (the field name gives the
  placeholder, else `mimic-secret`) and rewritten at the next push; nothing needs a migration, and
  untouched data expires with `MIMIC_STORE_TTL`.
- A load test without `credentials` now sends placeholders to the endpoints that were skipped as
  `credentials` before: they may answer `4xx` unless the test environment accepts them or a Secret
  is mapped.
- Rolling back to 0.2.0-alpha.1 treats placeholders as ordinary strings and degrades matching, without
  leaking anything (spec §11.1).

## [0.2.0-alpha.1] - 2026-11-11

First pre-release of mimic v2, a ground-up rewrite. It replaces the legacy `v0.1.0` product, which
shares nothing with it. Features are numbered as in the delivery plan (spec §12).

### Features

- **F0, foundations (#233).** Cargo workspace (`mimic-core` pure logic, `mimic-runtime`, thin
  binaries), `MIMIC_*` configuration that exits 2 on an invalid value, JSON logs, `/healthz`,
  `/readyz` and OpenMetrics `/metrics`, graceful `SIGTERM`, distroless non-root multi-arch images,
  the Helm chart with Valkey, a kind end-to-end suite and a CI supply-chain stage (cargo deny,
  zizmor, Trivy, CodeQL, gitleaks, dependency cooldown).
- **F1, injection (#234).** A mutating webhook adds `mimic-init` (traffic redirection) and a native
  sidecar to the pods selected by namespace label, pod label or `MimicWorkload`. Non-HTTP traffic is
  an opaque TCP tunnel. Probes are rewritten so their ports stay reachable.
- **F2, pass-through proxy (#235).** HTTP/1.x and HTTP/2 relayed byte for byte, inbound and
  outbound, with access logs and RED metrics.
- **F3, TLS interception (#236).** Outbound HTTPS is decrypted with a per-deployment CA that the pod
  trusts automatically (trust bundle injected per app image). Interception falls back to pass-through
  whenever it could change what the client or the server sees.
- **F4, ingress endpoint discovery (#237).** Inbound exchanges become endpoints: path templates,
  query, header and body schemas, volatile fields, latency histograms and samples, with credentials
  redacted before anything leaves the pod.
- **F5, collection (#238).** The controller merges the reports of all pods of a Deployment in Valkey,
  exposes them through a read API and writes the `MimicWorkload` status.
- **F6, discovery UI (#239).** An OpenAPI 3.1 document per deployment and port, and a Swagger UI, on
  the read API listener.
- **F7, egress recording (#240).** The sidecar records outbound calls per authority: endpoints,
  samples and latency histograms.
- **F8, egress aggregation (#241).** Sidecars share their egress with the controller, which merges it
  per deployment into outbound documents.
- **F9, egress endpoint (#242).** `GET /v1/workloads/<deployment>/egress` on the sidecar API gives
  every sidecar its deployment's egress set.
- **F10, mock mode (#243).** `spec.mode: mock` on a `MimicWorkload` answers outbound calls from the
  recorded egress instead of calling the real destination, and `discovery` switches back live, with
  convergence in the status.
- **F11, load test of a mocked deployment (#259).** The `MimicLoadTest` CRD (off by default,
  `loadTest.enabled`) runs an Indexed Job that replays the discovered inbound endpoints against the
  pods of one deployment, only while it is in mock, and reports requests, statuses, errors and
  p50/p90/p99/max per endpoint in the status, Valkey, metrics and the UI.
- **Monitoring (#378 to #385, #399, #406).** Optional ServiceMonitor and PodMonitors, the Valkey
  exporter with a read-only ACL user, a bundled Prometheus and Grafana for demos (both off by
  default, no Helm dependency), five provisioned dashboards (Controller, Sidecar traffic, Discovery,
  Mock mode and load tests, Valkey), and the process, limit, store, connection and mock metrics that
  they need.
- **F12, release (#364).** Versioned multi-arch images and chart, a changelog, release notes
  extracted from it, and a wiki that names the release it documents.

### Accepted limits

The full list is in the spec: https://github.com/Thaliph/mock-server/blob/v0.2.0-alpha.1/docs/SPEC.md#111-accepted-limits
and the main ones are summarised on the [wiki Security page](https://github.com/Thaliph/mock-server/wiki/Security).

- Capture is an observability and test tool, not a security boundary: an app container with
  `NET_ADMIN`, or whose image runs as UID 1337 without declaring it, escapes it. A user who can create
  pods in a namespace can pose as another Deployment of the same namespace; treat the namespace as the
  trust boundary.
- Roll back only out of mock: an F9 sidecar has no mock and would call the real destinations.
- Replay fidelity: a mock replays recorded samples chosen per request, with no state across calls and
  no sequence.
- Whoever may create or edit a `MimicWorkload` in a namespace decides the egress of every deployment
  there (mock wins).
- Redaction is a fixed list plus `spec.discovery.redact`; a secret under an unlisted name and in an
  undetected shape can be stored and replayed.
- Load tests: in-flight requests at a switch out of mock can reach real destinations (at most the
  run's concurrency); the app's real datastores and passthrough destinations are loaded too; load and
  credentials travel in cleartext between generator and pods; the generator NetworkPolicy needs a CNI
  that enforces it.
- Release: images are rebuilt from the tagged commit, arm64 is not run on kind (image checks and scan
  only), repository admins can bypass the tag ruleset, and signing depends on the public Sigstore
  service. The wiki is not versioned; `docs/wiki/` at the tag documents the release.

### Upgrade notes

- There is no upgrade from the legacy `v0.1.0`: uninstall it and install fresh.
- A pre-release chart is installed with an explicit version:
  `helm install mimic oci://ghcr.io/thaliph/charts/mimic --version 0.2.0-alpha.1`. Verify the images
  and the chart with `cosign verify` first (wiki Install page).
- Roll back only out of mock: switch every `MimicWorkload` back to `discovery` before a `helm rollback`
  to an earlier release, or pods recreated afterwards forward for real.
- The CRDs are `v1alpha1` and may change incompatibly before `0.2.0`.
- The CRDs and the `MimicWorkload` objects are kept on `helm uninstall`; delete them by hand. The
  Valkey PVC and password Secret are kept too.
- Pods injected before `loadTest.enabled` was turned on need a restart to take part in a load test
  (they must carry the deployment label and the load-aware sidecar). `loadTest.enabled` requires
  `image.digest`, which a released chart has.
- Running pods keep the sidecar version they were created with; `rollout restart` them after an
  upgrade.
