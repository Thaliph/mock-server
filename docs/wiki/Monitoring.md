# Monitoring

mimic exposes Prometheus
metrics on its admin port, and the chart can scrape them. A **bundled Prometheus and Grafana** are an option for a
demo or a dev cluster. A production install brings its own monitoring and uses the ServiceMonitor and the
PodMonitors instead.

## Read the telemetry

This section is the one place that lists all that a person or an agent can read from mimic. The examples use the
[Quick start](Quick-start) services on Kubernetes: the sidecar of `front` in the namespace `demo`, and the controller
in `mimic-system`. Open the ports first:

```bash
kubectl -n demo port-forward deploy/front 15100:15100 >/dev/null &
kubectl -n mimic-system port-forward deploy/mimic-controller 8080:8080 8081:8081 >/dev/null &
```

On the other platforms, only the address changes:

| Signal | Kubernetes, after the port-forwards | Virtual machine | Docker Compose |
|---|---|---|---|
| Logs of the sidecar | `kubectl -n demo logs deploy/front -c mimic-sidecar` | `journalctl -u mimic-sidecar -o cat` | `docker compose logs --no-log-prefix front-mimic` |
| Logs of the controller | `kubectl -n mimic-system logs deploy/mimic-controller` | In the cluster | `docker compose logs --no-log-prefix mimic-controller` |
| Metrics and health of the sidecar | `http://localhost:15100` | `http://127.0.0.1:15100` on the machine | `http://localhost:15100`, but only in the network of `front` (below) |
| Metrics and health of the controller | `http://localhost:8081` | In the cluster | Not published. `docker compose ps` shows the health. |
| Discovered APIs | `http://localhost:8080` | In the cluster | `http://localhost:8080`, namespace `local` |

With Docker Compose, [Graphs over time](Docker-Compose#graphs-over-time-optional) adds Prometheus and Grafana to the project.
The port 15100 is not published. If the image of `front` has `curl`, use
`docker compose exec front curl -s http://localhost:15100/metrics`. Many small images do not have it: then use the command
in [Docker Compose](Docker-Compose#logs-metrics-and-apis-for-a-program).

### Logs

Each line is one JSON object. A line with `"target":"access"` is one HTTP exchange or one connection of the service:

```bash
kubectl -n demo logs deploy/front -c mimic-sidecar | jq -c 'select(.target == "access")' | tail -n 1
```

```json
{"timestamp":"2026-11-11T22:30:01.874837Z","level":"INFO","message":"http exchange","direction":"inbound","protocol":"http1","dst":"10.244.0.121:8080","authority":"localhost:8081","method":"GET","path":"/api/cart","status":200,"upgrade":false,"result":"ok","duration_ms":26,"head_ms":26,"bytes_in":0,"bytes_out":24,"target":"access"}
```

To see only the problems, use `jq -c 'select(.level == "WARN" or .level == "ERROR")'`. The fields and more filters are
in [Access logs](Access-logs). The messages of mimic itself are in [Operations](Operations#logs).

### Metrics

The format is the Prometheus text format:

```bash
curl -s http://localhost:15100/metrics | grep -E '^mimic_(build_info|mode|http_requests_total)'
```

```text
mimic_build_info{component="sidecar",version="1.0.0-beta.1.rc.1"} 1
mimic_mode{mode="none"} 0
mimic_mode{mode="discovery"} 1
mimic_mode{mode="mock"} 0
mimic_http_requests_total{direction="outbound",protocol="http1",authority="users.demo.svc:8080",status_class="2xx"} 40
```

The controller has its own metrics at `http://localhost:8081/metrics`. All names are in [Operations](Operations#metrics).
To collect them, use the [scrape objects](#scrape-objects-of-a-production-monitoring-stack) or the
[bundled Prometheus](#the-bundled-prometheus-and-grafana).

### Health

```bash
curl -s http://localhost:15100/healthz   # ok
curl -s http://localhost:15100/readyz    # ready
curl -s http://localhost:8081/readyz     # ready, or the status 503 and "not ready: <reason>"
```

The state of each workload is in the cluster. `APPLIED` is `True` when all the pods follow the mode:

```bash
kubectl get mimicworkload --all-namespaces
```

```text
NAMESPACE   NAME    MODE        ENDPOINTS   PODS   LAST PUSH   MODE PODS   APPLIED
demo        front   discovery   4           1      25s         1           True
```

### Discovered APIs

```bash
curl -s http://localhost:8080/v1/workloads/demo/front/endpoints |
  jq -c '.endpoints[] | {direction, authority, method, template, exchanges}'
```

```json
{"direction":"inbound","authority":null,"method":"GET","template":"/front/users/{users_id}","exchanges":40}
{"direction":"outbound","authority":"users.demo.svc:8080","method":"GET","template":"/users/{users_id}","exchanges":40}
```

| Path on port 8080 | Content |
|---|---|
| `/v1/workloads` | Each service that has data |
| `/v1/workloads/<namespace>/<name>/endpoints` | What the service exposes (`inbound`) and calls (`outbound`) |
| `/v1/workloads/<namespace>/<name>/openapi` | The list of the OpenAPI 3.1 documents. Add `/<id>` to read one. |
| `/v1/workloads/<namespace>/<name>/missing` | The calls that got `599` in `mock`: [Find the calls to record](Mock-mode#find-the-calls-to-record) |
| `/v1/map` | The services and the calls between them |
| `/ui/` | The same data in a web page |

The full list is in [Reading the API](Reading-the-API#endpoints).

### What is not there

- **Spans of mimic.** mimic creates no OpenTelemetry span. The traces of your application work: see
  [Traces of your application](#traces-of-your-application). To find one call in the logs of mimic, use the time, the
  `path` and the `status` of its access line. mimic does not log the value of a trace header.
- **The telemetry of your application in `mock`.** Its export to an OpenTelemetry collector is an outbound HTTP or gRPC
  call. mimic mocks it too, and the collector gets nothing. To keep it, put the collector in
  [`spec.mock.passthrough`](Mock-mode#databases-and-other-tcp-protocols). Use its host name for OTLP over HTTP, and its
  ClusterIP for OTLP over cleartext gRPC (port 4317).
- **An export of the logs, and alerts.** mimic writes its logs to stdout, or to the journal of the machine. Collect
  them with your own agent. The chart has no alert rule.

## Traces of your application

If your application already has tracing, its traces continue through mimic. You change nothing. mimic forwards these
headers without a change, over HTTP/1, HTTP/2 and gRPC, through the sidecar and through the [gateway](Gateway):

| Tracing | Headers |
|---|---|
| OpenTelemetry (W3C) | `traceparent`, `tracestate`, `baggage`, and `traceresponse` in the response |
| Zipkin (B3) | `b3`, `x-b3-traceid`, `x-b3-spanid`, `x-b3-parentspanid`, `x-b3-sampled`, `x-b3-flags` |
| Dynatrace | `x-dynatrace`, `traceparent`, `tracestate`, and `server-timing` in the response |
| Others | `uber-trace-id`, `x-request-id` |

**What you see in your tracing tool:**

| Situation | What the trace shows |
|---|---|
| `none` or `discovery` | The complete trace. mimic is not in it: the time that mimic takes is part of the client span. |
| A [retry](Mesh) by mimic | Two server spans under one client span, if the first pod also wrote a span. |
| A mirrored copy | The spans of the mirror are in the same trace, under the same client span. |
| `mock`, the call has a recording | The trace ends in the client span, with the recorded status. There is no server span: mimic did not call the service. |
| `mock`, no recording | The client span has the status `599`. Most tools show it as an error. |

> **Warning: in `mock`, your traces can disappear from your tool.** The export of the traces is also an outbound call, so mimic mocks
> it. Put your collector in `spec.mock.passthrough`: see [What is not there](#what-is-not-there).

A mock answer replays the recorded response headers. If the real service wrote `traceresponse` or `server-timing`, the
answer names the old trace.

**What is tested.** Automatic tests check each header above through the sidecar and the gateway, also after a retry, a
header change of a route and a mirrored copy. Another test runs three applications with the OpenTelemetry SDK for Python
on Kubernetes, and checks one complete trace.

### Validate OTLP passthrough before mock or load runs

Use the read-only controller endpoint to check whether an outbound OTLP collector export bypasses mocking. The endpoint
runs no network call and follows the same `MIMIC_MOCK_PASSTHROUGH` rules as the sidecar:

| Protocol (`protocol=`) | Default port | What `spec.mock.passthrough` must contain |
|---|---|---|
| `http` | `4318` | Collector hostname, `*.suffix` wildcard, or IP address (no scheme, no `:port`) |
| `https` | `4318` | Collector hostname or `*.suffix` wildcard when SNI (`host=`) is sent, or IP when no SNI is sent |
| `grpc-tls` | `4317` | Collector hostname or `*.suffix` wildcard when SNI (`host=`) is sent, or IP when no SNI is sent |
| `grpc` (cleartext `h2c`) | `4317` | Collector ClusterIP only (no hostname, no `:port`) |

When you run a strict `MimicLoadTest` (`spec.isolation.mode: strict`), add the same matching entry to
`spec.isolation.allowedPassthrough`.

```bash
kubectl -n mimic-system port-forward deploy/mimic-controller 8080:8080
curl -s "http://localhost:8080/v1/workloads/demo/front/otlp-preflight?protocol=grpc&ip=10.96.0.42&strict=true&allowed=10.96.0.42"
```

The endpoint returns `400` on invalid parameters, `403` on an unauthorized namespace when `MIMIC_UI_AUTHZ_POLICY` is set,
and `200` JSON with `status` (`allowed`, `not_applicable`, `intercepted`, `invalid_target`, or
`blocked_by_strict_isolation`), `matched_entry`, `required_entry`, `invalid_passthrough_entries`, `reason`, and `hints`.

### With Dynatrace

> **Not tested with a real Dynatrace.** This needs a Dynatrace tenant, and we have none. The `x-dynatrace` header is
> tested. The rest of this section comes from the design of mimic and from the
> [documentation of Dynatrace](https://docs.dynatrace.com/latest/ingest/k8s-reference/workload-mutation). Try it first in a test
> namespace. If you see a problem, [open an issue](https://github.com/Thaliph/mock-server/issues).

The Dynatrace Operator also changes your pods when they start. This is how the two live in one pod:

- **Order of the webhooks.** Kubernetes can call the two webhooks in any order. mimic puts its containers before the other
  init containers of the pod. If Kubernetes calls mimic a second time, mimic changes nothing.
- **Init containers.** Dynatrace adds one, `dynatrace-operator`. If it starts after the sidecar of mimic, its network
  calls go through mimic. In `mock`, a download of the agent can then fail. Put the host of the download in
  `spec.mock.passthrough`, or use the CSI driver of Dynatrace.
- **Certificates.** If Kubernetes calls the webhook of Dynatrace after the one of mimic, `dynatrace-operator` does not get
  the [trust bundle](TLS-interception) of mimic. Its HTTPS calls through mimic can then fail, also in `discovery`.
- **User IDs.** The sidecar of mimic has the UID 1337. The init container of Dynatrace has the UID of your application, or
  1001. Do not give 1337 to it: mimic does not capture the traffic of this UID.
- **The sidecar of mimic is not an application.** Dynatrace says that it does not support native sidecar containers, and
  the sidecar of mimic is one. Exclude it with this annotation on the pod template:
  `container.inject.dynatrace.com/mimic-sidecar: "false"`. We did not check that it also applies to an init container.
- **The data of the agent in `mock`.** The agent in your application sends its data with outbound calls. Put the host of
  your ActiveGate, or of your tenant, in `spec.mock.passthrough`.

## Scrape objects of a production monitoring stack

| Value | Default | What it renders |
|---|---|---|
| `metrics.serviceMonitor.enabled` | `auto` | A ServiceMonitor `<release>-controller` for the controller's admin port (8081). `auto` renders it only when the `monitoring.coreos.com/v1/ServiceMonitor` CRD exists. |
| `metrics.podMonitor.enabled` | `auto` | PodMonitors `<release>-sidecar` (the injected pods, port `mimic-admin` 15100), `<release>-load` (the load generators), and `<release>-gateway` (the gateway pods). `auto` renders them only when the `monitoring.coreos.com/v1/PodMonitor` CRD exists. |
| `valkey.metrics.enabled` | `false` | The Redis exporter next to Valkey (port 9121, a read-only ACL user). Enabling it restarts Valkey once. |

`metrics.serviceMonitor.enabled` and `metrics.podMonitor.enabled` accept `auto`, `true`, or `false`. Any other value
fails the render.

The PodMonitors select pods in **every namespace** by default (`metrics.podMonitor.namespaceSelector: {any: true}`),
since a pod can be injected through a `MimicWorkload` alone. The Prometheus that reads them needs `list` and `watch`
on `pods` in each namespace with injected pods (a ClusterRole, or a Role per namespace). Without that RBAC the
namespace has no target and Prometheus logs forbidden errors. To narrow the scrape, set
`metrics.podMonitor.namespaceSelector.any=false` together with `matchNames`: combining `any: true`
with `matchNames` fails the render, and `matchLabels` is not supported by Prometheus Operator `NamespaceSelector`.

If your Prometheus Operator filters monitors by labels (for example `release: kube-prometheus-stack`), set
`metrics.serviceMonitor.labels` and `metrics.podMonitor.labels` (and optional `annotations`).

## Test alerts before you route them

The repository includes five example alerts in `deploy/monitoring/mimic.rules.yml`.
The chart does not load the file or configure a receiver.
Use a separate Prometheus with synthetic targets first. Keep its notifications away from production receivers.

### Check the labels

1. Inspect the active targets and the result of `count by (cluster, namespace, job) (up)`.
   The [bundled jobs](#the-bundled-prometheus-and-grafana) use `<release>-controller` and `mimic-sidecar`.
   The examples use release `mimic` and namespace `mimic-system`.
   For an external stack, check the labels from the [monitors](#scrape-objects-of-a-production-monitoring-stack).
   Replace the job names in the rules if your Prometheus Operator changes them.
2. Set a stable `cluster` target label on each scrape. Use a distinct value for each cluster.
   A Prometheus external label alone is absent from local queries.
   The rules require `cluster`, `namespace` and `job`. Sidecars also need `deployment`.
3. Give `MimicControllerMissing` one exact selector per expected controller job.
   Replace `pilot` with the cluster name. Copy the rule for each additional cluster, namespace or release.
   A regular expression across clusters can hide the loss of one cluster.
4. Add the target label `isolation="strict"` only to sidecars in a campaign that prohibits real traffic.
   Use your trusted workload inventory to select them. This label does not change traffic.
   The chart does not add it. A deliberate relay outside this selection does not trigger the alert.

### Check the rules

Run the checks from the repository root with `promtool` from your Prometheus version.

```bash
promtool check rules deploy/monitoring/mimic.rules.yml
promtool test rules deploy/monitoring/mimic.rules.test.yml
```

Add the rule file to `rule_files` in your test Prometheus configuration.
Check the configuration with `promtool check config` and the file name. Reload it and inspect the Rules page.
Use a scrape interval of 30 seconds or less. Each condition must stay true for two minutes.
Adjust the selectors, thresholds, windows and `for` periods in a copy. Update the test cases with each change.

| Alert | Condition | Response and recovery check |
|---|---|---|
| `MimicControllerDown` | At least one controller scrape has `up=0`. | Check the target error, controller pods and access to the admin port. Restore the scrape. Verify `up=1` for every expected replica. |
| `MimicControllerMissing` | No `up` series matches the expected job. | Check discovery permissions, selectors and target labels. Restore discovery and compare the targets with the expected replicas. |
| `MimicValkeyDown` | A controller has `up=1` and `mimic_valkey_up=0`. | Pause changes to recordings. Check [Valkey](Operations#valkey), the primary and network access. Restore connectivity. Verify the gauge returns to 1 and the read API works. |
| `MimicNoCA` | The estimated increase of `mimic_tls_connections_total{interception="no_ca"}` is at least three in two minutes. | Pause HTTPS replay. Check the controller connection and [TLS trust](TLS-interception). Restore the certificate path. Repeat a synthetic HTTPS call and check that `no_ca` stops increasing. |
| `MimicUnexpectedRelay` | The relay counter increases over two minutes in a strict scope. | Stop the campaign. Check [mock policy](Mock-mode), TCP refusal and [pods without a sidecar](Operations#pods-without-a-sidecar). Verify coverage and zero upstream calls with a synthetic dependency before you resume. |

The counter rules use `increase` per series before they sum the results. A process restart can reset a counter.
A first event can create the series. A single event or a short burst can escape the alert.
**Stop a strict test on any real call.** Check the upstream counters even when no alert fires.
A missing sidecar emits no series. Check pod coverage and the expected targets separately.
The optional Valkey exporter is unnecessary. The controller can stay Ready during a Valkey outage.

### Rehearse delivery and recovery

1. Use a disposable controller and Valkey with synthetic data. Connect the test Prometheus to a separate Alertmanager.
   Route only to a local test receiver with `send_resolved: true`.
2. Verify `up=1` and `mimic_valkey_up=1` on the same controller. Stop only the disposable Valkey.
   Verify that the gauge falls to zero while the scrape succeeds.
3. Wait for the next evaluation after the hold period. Check that `MimicValkeyDown` fires.
   Confirm that the test receiver gets the firing notification.
4. Start Valkey again. Verify the gauge returns to one and the alert clears.
   Check the resolved notification separately. Record only the alert name and state.
5. Remove the test route and the rule file entry. Reload both configurations and verify the rules are absent.

This rehearsal covers the test receiver. Verify your own notification route separately before you rely on it.

## The bundled Prometheus and Grafana

For demo and dev clusters, both are **on by default** and rendered by the chart's own templates: there is no
Helm dependency, and nothing is vendored into the chart. To also scrape Valkey metrics:

```bash
helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system \
  --reset-then-reuse-values \
  --set valkey.metrics.enabled=true
```

To disable the bundled stack (for example when using `values-production.yaml` or your own Prometheus and Grafana),
set `--set monitoring.prometheus.enabled=false --set monitoring.grafana.enabled=false`.

- **Prometheus** (`<release>-prometheus`): one replica, 24 h of data in an emptyDir of 1 Gi, with no
  persistent volume. Its scrape jobs are the same targets as the ServiceMonitor and the PodMonitors: the
  controller, the injected sidecars, the load generators and, with `valkey.metrics.enabled`, the Valkey
  exporter. It reads pods only (`list` and `watch`), in the whole cluster or in `monitoring.prometheus.namespaces`.
  It has no admin, lifecycle or remote-write endpoint. Each query is bounded, with fixed limits that are not chart
  values: 15 s (`--query.timeout`), 5,000,000 samples (`--query.max-samples`) and 4 queries at once
  (`--query.max-concurrency`), since its queries can come from any `ScaledObject` author through KEDA
  ([Autoscaling](#autoscaling-on-the-admission-contract)).
- **Grafana** (`<release>-grafana`): anonymous access is off, analytics, update checks and plugins are off, and
  nothing calls the internet. The datasource `mimic-prometheus` is provisioned. Dashboards are read from the
  ConfigMaps of the release namespace that carry the label `grafana_dashboard: "1"`. The chart
  adds them: see [Dashboards](#dashboards).
- **Admin password**: the Secret `<release>-grafana-admin` holds it (`admin-password`, 32 characters, kept across
  upgrades). Read it with:

  ```bash
  kubectl -n mimic-system get secret mimic-grafana-admin -o jsonpath='{.data.admin-password}' | base64 -d; echo
  ```

- **Services**: both are `ClusterIP`, and no ingress is rendered. Reach Grafana with a port-forward:

  ```bash
  kubectl -n mimic-system port-forward svc/mimic-grafana 3000:3000
  ```

  Then open `http://localhost:3000`, log in as `admin` with the password above.

## Mesh metrics

The sidecar exposes these only with `MIMIC_MESH=on` ([Mesh](Mesh)); the controller's own are in the second
table. `service` is `<namespace>/<name>`, `backend` is `<namespace>/<name>:<port>`. No label carries a path, a
header value or another caller-controlled string; at most `MIMIC_METRICS_MAX_ENDPOINTS` pods have a label of
their own (the rest are `other`), and the series of a pod or Service port that left the view are removed 5
minutes later.

| Metric (sidecar) | Type | Labels |
|---|---|---|
| `mimic_mesh_requests_total` | counter, one per mesh-routed request | `service`, `route` (the matched route `<namespace>/<name>`, `none` without a match; at most 256 distinct values, the next ones are `other`, and the series of a route that left the view go 5 minutes later), `backend` (`none` without one, `invalid`, `redirect` for a redirect of a gateway), `status_class` (`1xx` to `5xx`, `none`), `reason` (`none`, the `x-mimic-error` of an answer of the sidecar, among them `timeout` (a route timeout expired before the response head, [Mesh](Mesh#timeouts)), `no-route` (no rule of the port's routes matched), `no-backend` (every weight of the rule is 0) and `invalid-backend` (the drawn backend is not valid), `breaker-open` (the circuit breaker answered, [Mesh](Mesh#circuit-breaker)), `fault-injected` (an injected abort, [Mesh](Mesh#fault-injection), with the `status_class` of the configured status), or that of a trusted refusal passed to the app) |
| `mimic_mesh_request_duration_seconds` | histogram, until the response head, spanning every try | `service`, `backend`, `status_class` |
| `mimic_mesh_endpoint_requests_total` | counter, each try written to a pod | `backend`, `endpoint` (`ip:port` or `other`), `status_class` |
| `mimic_mesh_endpoint_in_flight` | gauge, per pod | `backend`, `endpoint` |
| `mimic_mesh_reconnects_total` | counter, requests sent again on a new connection because nothing of them was written | `backend` |
| `mimic_mesh_fallbacks_total` | counter, requests and L4 connections sent to the original destination (the ClusterIP) | `backend` |
| `mimic_mesh_attempts_total` | counter, every try to a pod or to the original destination (a reconnect is not a try) | `backend`, `result` (`ok`, `connect_failed`, `refused_stream`, `reset`, `overloaded`, `queue_timeout`, `timeout`: a route timeout expired before the try's response head) |
| `mimic_mesh_retries_total` | counter, tries after the first | `backend`, `reason` (`connect_failed`, `refused_stream`, `reset`, `app_refused`, `overloaded`, `queue_timeout`) |
| `mimic_mesh_retry_budget_exhausted_total` | counter, retries refused because the retry budget of the Service was used up (see [Mesh](Mesh#retries)) | `backend` |
| `mimic_mesh_retries_skipped_total` | counter, failures of a retried kind that were not retried | `backend`, `reason` (`exhausted`: no try left; `method`: a `reset` of a method that is not idempotent; `buffer`: the body was not held) |
| `mimic_mesh_retry_buffer_bytes` | gauge, request body bytes held for replay, at most `MIMIC_MESH_RETRY_BUFFER_TOTAL` | none |
| `mimic_mesh_mirrored_total` | counter, one per drawn mirror of a routed request ([Mesh](Mesh#mirroring)); the series appears at the first copy | `backend` (the mirror Service port, bounded by the view), `result` (`sent`: a response head came back, any status; `error`: none did, or the deadline passed; `skipped_body`: the body did not fit the replay buffer or did not end in time; `skipped_limit`: no free slot, 256 per mirror Service port and 1024 per sidecar, or, in the gateway, a request head of more than about 15 KiB, or less with many field lines) |
| `mimic_mesh_ejections_total` | counter, one per ejection of a pod by the caller's sidecar ([Mesh](Mesh#outlier-detection)); the series appears at the first ejection | `backend`, `reason` (`consecutive_failures`, `consecutive_5xx`) |
| `mimic_mesh_ejected_endpoints` | gauge, pods of the Service port ejected now, updated every second and at each ejection; 0 for every Service port of the view | `backend` |
| `mimic_mesh_breaker_max_requests` | gauge, configured `circuitBreaker.maxRequests` for this caller pod and Service | `service` |
| `mimic_mesh_breaker_active_slots` | gauge, circuit breaker slots currently held by this caller pod for the Service | `service` |
| `mimic_mesh_breaker_streaming_slots` | gauge, active circuit breaker slots currently held past the response head while streaming an open response body | `service` |
| `mimic_mesh_breaker_refusals_total` | counter, requests refused with `breaker-open` by this caller pod; the series appears at the first refusal | `backend`, `cause` (`max_requests`, `all_ejected`) |
| `mimic_mesh_outlier_restorations_total` | counter, endpoints restored from outlier ejection by this caller pod; the series appears at the first restoration | `backend`, `cause` (`elapsed`, `max_percent`) |
| `mimic_mesh_faults_total` | counter, one per fault injected by the caller's sidecar ([Mesh](Mesh#fault-injection)), a delay cut by a route timeout included; the series appears at the first injection | `service` (the Service whose policy injected it: the drawn backend's, bounded by the view; its series go 5 minutes after it left the view), `kind` (`abort`, `delay`) |
| `mimic_mesh_stripped_headers_total` | counter, `x-mimic-*` fields removed from app responses by the inbound side | none |
| `mimic_mesh_inbound_refusals_total` | counter, inbound connections answered `503` `connect-failed` because the app refused the connection (cleartext HTTP/1 and `h2c`) | none |
| `mimic_mesh_unframed_closes_total` | counter, inbound connections closed because the app sent a response the sidecar cannot frame while the fields are removed | none |
| `mimic_mesh_unscoped_connections_total` | counter, outbound connections whose destination is not a Service port of the view | none |
| `mimic_mesh_view_pulls_total` | counter | `result` (`ok`, `not_modified`, `older`, `invalid`, `error`) |
| `mimic_mesh_view_age_seconds`, `mimic_mesh_view_services`, `mimic_mesh_view_endpoints` | gauges | none |
| `mimic_mesh_certificate_requests_total` | counter, requests of the sidecar for its [certificate](Mesh#what-is-coming) | `result` (`ok`; `error`: no certificate from the controller; `invalid`: the sidecar refused the answer) |
| `mimic_mesh_certificate_expiry_timestamp_seconds` | gauge, the end of the certificate in Unix seconds, 0 without one | none |
| `mimic_mesh_trust_root` | gauge, 1 for each root that the sidecar trusts, at most 4 | `root` (the first 16 characters of the SHA-256 of the root) |

| Metric (controller) | Labels |
|---|---|
| `mimic_mesh_objects` | `kind` (`service`, `endpointslice`, `mimicconfig`, `referencegrant`, `deployment`, `httproute`, `pod`). `pod` does not exist while the controller cannot list the pods |
| `mimic_mesh_gateway_api_present` (gauge, 1 while the `HTTPRoute` CRD is served, else 0) | none |
| `mimic_mesh_routes` (gauge, HTTPRoutes with a Service parent at the last publication) | `state` (`programmed`, `unsupported`) |
| `mimic_mesh_route_status_total` (counter, `status.parents[]` patches of HTTPRoutes) | `result` (`ok`, `conflict`, `error`) |
| `mimic_mesh_view_builds_total` | `result` |
| `mimic_mesh_view_build_duration_seconds`, `mimic_mesh_watches`, `mimic_mesh_view_truncated_total`, `mimic_mesh_view_cache_bytes` | none |
| `mimic_mesh_ca_ready` (gauge, 1 while the authority of the mesh can sign certificates; absent with `MIMIC_MESH=off`) | none |
| `mimic_mesh_ca_expiry_timestamp_seconds` (gauge, the end of the signing root in Unix seconds, 0 while `mimic_mesh_ca_ready` is 0; absent with `MIMIC_MESH=off`) | none |
| `mimic_mesh_certificates_total` (counter, answers of `POST /v1/mesh/certificate`; absent with `MIMIC_MESH=off`) | `result` (`ok`, `invalid`, `unauthorized`, `forbidden`, `unavailable`, `rate_limited`) |

Mirrors: `rate(mimic_mesh_mirrored_total{result!="sent"}[5m])` by `result` shows copies that were lost; `skipped_body`
and `skipped_limit` rising are the bounds of [Mesh](Mesh#mirroring) at work, `error` is the mirror Service failing.

Outlier detection and the breaker: `mimic_mesh_ejected_endpoints` above 0 for a Service port is a pod the caller's
sidecar avoids; `rate(mimic_mesh_ejections_total[10m])` by `reason` shows how often (an ejection time doubles on each
repeat, so a flapping pod shows as a slow rate), and `rate(mimic_mesh_outlier_restorations_total[10m])` by `cause`
shows recoveries (`elapsed` or `max_percent`). To detect local caller saturation instead of an aggregate average,
compare `mimic_mesh_breaker_active_slots / mimic_mesh_breaker_max_requests` per `pod` and `service`, inspect
`mimic_mesh_breaker_streaming_slots` for long-lived responses holding slots past the response head, and check
`rate(mimic_mesh_breaker_refusals_total[5m])` by `backend` and `cause` (`max_requests` or `all_ejected`,
[Troubleshooting](Troubleshooting#mesh)).

Faults: `sum by (service, kind) (rate(mimic_mesh_faults_total[1m]))` is what the faults of [Mesh](Mesh#fault-injection)
inject, per Service. To compute the share per Service and fault kind (close to the `percent` of the fault when it
matches every request; each sidecar draws on its own), match on `service` with `group_left` because the two vectors
have different label sets:
`sum by (service, kind) (rate(mimic_mesh_faults_total[1m])) / on(service) group_left sum by (service) (rate(mimic_mesh_requests_total[1m]))`.
A series that rises outside a planned test is a `MimicConfig` with `faults` left behind. Injected aborts are also in
`mimic_mesh_requests_total{reason="fault-injected"}`.

### Did the other app get my request?

Three counters answer three questions. Read each one on the sidecar in the table.

| Question | Metric | Sidecar |
|---|---|---|
| Did the caller try? | `mimic_mesh_attempts_total{backend,result}`: each try, also `connect_failed` | caller |
| Did the request go to the app? | `mimic_inbound_delivered_total{protocol,mesh_tls}`: the sidecar wrote it to the connection of the app | called pod |
| How did the call end? | `mimic_mesh_requests_total{status_class,reason}`: one for each request, after all its tries | caller |

- Attempts go up and deliveries do not: the requests stop before the app. Look at `result` of the attempts, then at
  `mimic_mesh_inbound_refusals_total` and `mimic_admission_requests_total` of the called pod.
- Deliveries go up and the status is `5xx` or `none`: the app got the requests, and its answer is the problem.
- Deliveries can be more than the calls of one caller: other callers and clients without a sidecar count too. The
  probes that mimic rewrites do not count. The metric has no label for the caller. The access lines of the called pod have it
  (`peer`) when the call used the mutual TLS of the mesh.
- A delivery says that the sidecar wrote the request. It does not say that the app processed it. For HTTP/2, a request
  that waits because the app limits its streams counts already. If the app then closes the connection, it did not get
  this request: compare with the statuses.
- What the sidecar does not read as HTTP has no delivery: `tcp` and `tls` connections, the bytes after an upgrade, and
  an HTTP/1 request with both `Content-Length` and `Transfer-Encoding`.

The dashboard `mimic-diagnostic` shows the attempts and the deliveries side by side, for the selected deployment.

A retry rate to watch: `rate(mimic_mesh_retries_total[5m])` by `reason`; `mimic_mesh_retries_skipped_total`
with `reason="exhausted"` rising means requests ran out of tries; `mimic_mesh_retry_budget_exhausted_total`
rising means the budget refused retries (a Service failing for most of its requests).

## Admission metrics

The sidecar of a pod with an [admission contract](Mesh#admission-contract) exposes these (M5, #454). With
`MIMIC_MESH=off` none exists, and before the first contract applied none exists either. No label but `result` and
`kind`, both fixed lists.

| Metric (sidecar) | Type | Labels |
|---|---|---|
| `mimic_admission_requests_total` | counter, "Requests offered to the admission contract, by result". Each offer counts once, when it ends, in one of `admitted` (at once or from the queue), `overloaded`, `queue-timeout` and `cancelled` (its client left while it was queued); `queued` counts the offers that had to wait, which also end in one of the other four. The five series exist from the first contract applied, at 0, and stay after it is removed | `result` (`admitted`, `queued`, `overloaded`, `queue-timeout`, `cancelled`) |
| `mimic_admission_in_flight_seconds_total` | counter, "Integral of the admitted requests in flight over time, in seconds": its `rate()` is the mean in flight. Exists from the first contract applied | none |
| `mimic_admission_in_flight` | gauge, "Admitted requests in flight"; only while a contract is in force | none |
| `mimic_admission_queue_depth` | gauge, "Requests waiting in the admission queue"; only while a contract is in force | none |
| `mimic_admission_limit` | gauge, "Admission contract in force, by kind"; only while a contract is in force | `kind` (`concurrency`, `rps`) |
| `mimic_admission_utilization` | gauge, "Share of the admission contract used, smoothed over 15 s, refused demand included"; not capped at 1; only while a contract is in force | none |

**Demand** is `admitted` + `overloaded` + `queue-timeout`: a request whose client left while it was queued is not
demand. The refusal values of `result` are the `x-mimic-error` values of the refusals and the `reason` of their
access lines, the same strings. On the caller's side the retries of these refusals keep their M2 spelling in
`mimic_mesh_attempts_total{result}` and `mimic_mesh_retries_total{reason}`: `overloaded` and `queue_timeout`
(`_` for `-`).

**What the utilisation means.** Every 100 ms the sidecar takes two samples from the admission counts: the mean
requests in flight and the demand rate (offers that ended admitted, `overloaded` or `queue-timeout`, per second).
Each moves an average with a 15 s time constant (an exponentially weighted moving average that follows the real
time between two ticks), and

```text
mimic_admission_utilization = max(avg(in flight) / concurrency, avg(demand) / rps)
```

with the contract in force. So:

- `0.7` is 70 % of the contract in use, on its tighter limit.
- **Above 1 is refused demand**: more requests were offered than `rps` admits. It is not capped: at twice the
  contract's `rps` it tends to 2. The in-flight term never exceeds 1, since in flight never exceeds `concurrency`.
- It follows a change with the 15 s constant: a load that stops leaves about 72 % (e^(−1/3)) of the value after
  5 s.
- **Absent without a contract**, not 0: the four gauges exist only while a contract is in force, so a pod without
  one has no utilisation series (an HPA reading it sees no metric rather than 0). The averages start at 0 when a
  contract starts, are kept when its values change (and divided by the new values), and are dropped when it is
  removed. The two counters stay.

Useful queries: `max by (pod) (mimic_admission_utilization)` per pod;
`sum by (result) (rate(mimic_admission_requests_total{result=~"overloaded|queue-timeout"}[5m]))` the refusals;
`rate(mimic_admission_in_flight_seconds_total[5m])` the mean in flight of a pod, against
`mimic_admission_limit{kind="concurrency"}`.

The sidecar also writes one INFO `admission contract changed` each time the contract in force changes (set, given
new values, or removed, also when it comes from the persisted view at start), with `concurrency` and `rps` of the
new contract (absent when it was removed), `previous_concurrency` and `previous_rps` (absent when there was none)
and the view's `etag`. A view that keeps the same contract writes no line, and no line is written per refusal.

## Gateway metrics

The controller exposes these with `gateway.enabled` ([Gateway](Gateway)). No label holds a Gateway name, a
namespace, a hostname or another `spec` value.

| Metric (controller) | Type | Labels |
|---|---|---|
| `mimic_gateway_reconciles_total` | counter, reconciles of the Gateways of a mimic class | `result`: `ok` (the objects and the status are correct, after writes or with none), `invalid` (the Gateway is not accepted, so it has no object), `conflict` (an object of the generated name is not managed), `error` (a request failed) |
| `mimic_gateway_gateways` | gauge, the Gateways of a mimic class in the listed namespaces at the last pass | `state` (`programmed`, `pending`, `not_accepted`) |

The controller probes the `gateways` CRD as it probes the `HTTPRoute` CRD. While the CRD is absent,
`mimic_mesh_gateway_api_present` is 0 and the controller applies, writes and deletes nothing for the gateways.

Useful queries: `sum by (state) (mimic_gateway_gateways)` the Gateways by state, and
`sum by (result) (rate(mimic_gateway_reconciles_total{result=~"conflict|error"}[5m]))` the reconciles that did
not finish. A `pending` count that stays above 0 shows a Gateway that does not become programmed
([Troubleshooting](Troubleshooting#gateway)).

The controller also writes one INFO `gateway programmed` (`gateway`, `generation`) when the `Programmed` condition of
a Gateway changes to `True`.

Each gateway pod serves `/metrics` on its admin port 15100, with `component="gateway"` in `mimic_build_info`.

**Metrics of the gateway pods.** `mimic_http_requests_total`, `mimic_http_request_duration_seconds`,
`mimic_proxy_active_connections` and `mimic_accept_errors_total` count the gateway with `direction="gateway"`. The
`authority` label of `direction="gateway"` is the hostname of the route entry that won, as the view writes it
(`api.example.com`, `*.example.com` or `*`). It is `(other)` when no entry won. It is never the `Host` of the
request, so a client cannot create a series. The `mimic_mesh_*` metrics count as for a sidecar, and their `service`
label is the Gateway, `<namespace>/<name>` ([Mesh](Mesh#observability)). Useful queries:
`sum by (authority, status_class) (rate(mimic_http_requests_total{direction="gateway"}[5m]))` the traffic of each
host, and `rate(mimic_http_requests_total{direction="gateway",status_class="4xx"}[5m])` the refusals, `no-route`
included. Scrape port 15100 of the gateway pods: the pod labels are `app.kubernetes.io/name: mimic-gateway` and
`mimic.platform.io/gateway: <gateway>`. If you use a NetworkPolicy for the gateway pods, admit your monitoring
namespace on that port ([Gateway](Gateway#a-networkpolicy-for-the-gateway-pods)).

## Dashboards

Six dashboards ship with the chart in `deploy/helm/mimic/dashboards/`: `mimic-controller`, `mimic-sidecar`
(traffic), `mimic-discovery`, `mimic-mock-load` (mock mode and load tests), `mimic-valkey`, and `mimic-diagnostic`.
With `monitoring.grafana.enabled`, or `monitoring.dashboards.enabled` for your own Grafana, the chart renders one
ConfigMap per file, labelled `grafana_dashboard: "1"`; `monitoring.dashboards.annotations` is added to each
(for example `grafana_folder: Mimic`). They are tagged `mimic` and read the metrics listed above.

Every dashboard includes a multi-value `Cluster` variable (`cluster`, defaulting to `All` with `allValue: ".*"`)
(#983). On a single-cluster Prometheus without a `cluster` label, `cluster=~".*"` matches every series with no
relabeling. On a multi-cluster Prometheus, select one or more clusters so identically named workloads stay apart.

The `mimic-sidecar` dashboard (variables `cluster`, `namespace` and `deployment`) has two rows for the mesh:

| Row | Panel | Query |
|---|---|---|
| Mesh | Calls by Service and status class | `sum by (service, status_class) (rate(mimic_mesh_requests_total[…]))` |
| Mesh | Call latency p50, p99 by Service | `histogram_quantile` over `mimic_mesh_request_duration_seconds_bucket` by `service` |
| Mesh | Answers of the sidecar by reason | `sum by (reason) (rate(mimic_mesh_requests_total{reason!="none"}[…]))` |
| Mesh | Attempts by backend and result | `sum by (backend, result) (rate(mimic_mesh_attempts_total[…]))` |
| Mesh | Retries by reason, budget exhausted | `mimic_mesh_retries_total` by `reason`; `mimic_mesh_retry_budget_exhausted_total` by `backend` |
| Mesh | Ejections, ejected endpoints (most per pod) | `mimic_mesh_ejections_total` by `backend`; `max by (backend) (mimic_mesh_ejected_endpoints)` |
| Admission | Utilisation per pod | `max by (pod) (mimic_admission_utilization)`, thresholds orange at 0.7 and red at 1 (above 1 is refused demand) |
| Admission | Requests by result | `sum by (result) (rate(mimic_admission_requests_total[…]))` |
| Admission | Refusals by reason | the same, `result=~"overloaded\|queue-timeout"` |
| Admission | In flight (busiest pod), limit | `max(mimic_admission_in_flight)`; `max(mimic_admission_limit{kind="concurrency"})` as a dashed red `limit` |
| Admission | Mean in flight per pod | `sum by (pod) (rate(mimic_admission_in_flight_seconds_total[…]))` |
| Admission | Queue depth (busiest pod) | `max(mimic_admission_queue_depth)` |

The `mimic-mock-load` dashboard has, in its *Load (sidecar)* row, the panel "Admission by result"
(`sum by (result) (rate(mimic_admission_requests_total[…]))`): a load test above the contract shows its
refusals there, next to "Load requests received by result" (`mimic_load_inbound_total`, where they are
`refused_admission`). A pod without a contract shows no admission data.

Its generator panels separate the runs by `load_test` and `run` (the [identity of the run](Load-test#results)). In the row
*Load (controller)*, the panels "Final requests of each run", "Final rate and end state of each run" and "Final latency
p50, p99 of each run" show the final results, also for a run that is shorter than the scrape interval.
The namespace of a run is in `run_namespace` there, because `namespace` is the namespace of the controller.

### Connect your own Prometheus and Grafana

Use your own Prometheus and Grafana instead of the bundled stack for long retention or production use.

**On Kubernetes** (for example, `kube-prometheus-stack` or your own Prometheus Operator and Grafana):

```bash
helm upgrade mimic oci://ghcr.io/thaliph/charts/mimic --version 1.0.0-beta.1.rc.1 -n mimic-system \
  --reset-then-reuse-values \
  --set monitoring.prometheus.enabled=false \
  --set monitoring.grafana.enabled=false \
  --set metrics.serviceMonitor.enabled=true \
  --set metrics.serviceMonitor.labels.release=kube-prometheus-stack \
  --set metrics.podMonitor.enabled=true \
  --set metrics.podMonitor.labels.release=kube-prometheus-stack \
  --set 'networkPolicy.metricsNamespaceSelector.matchLabels.kubernetes\.io/metadata\.name=monitoring' \
  --set valkey.metrics.enabled=true \
  --set monitoring.dashboards.enabled=true \
  --set monitoring.dashboards.annotations.grafana_folder=Mimic
```

- Set `metrics.serviceMonitor.labels` and `metrics.podMonitor.labels` to match your Prometheus Operator's
  `serviceMonitorSelector` / `podMonitorSelector` (for example `release: kube-prometheus-stack`).
- To keep bundled Grafana with an external Prometheus, set `monitoring.grafana.datasourceUrl` and
  `monitoring.grafana.datasourceEgress`; disabling `monitoring.prometheus.enabled` without `datasourceUrl` fails
  the render.
- To restrict `PodMonitor` scraping to specific namespaces, set `metrics.podMonitor.namespaceSelector.any=false`
  together with `matchNames` (`matchLabels` is not supported by Prometheus Operator `NamespaceSelector`).
- Set your Grafana dashboard sidecar to watch ConfigMaps with the label `grafana_dashboard: "1"` in the
  `mimic-system` namespace. You can also import the JSON files from `deploy/helm/mimic/dashboards/` directly in
  the Grafana UI.
- Give your Prometheus RBAC permissions to `list` and `watch` `pods` in the namespaces that `PodMonitor`
  selects (all namespaces by default).
- Set `networkPolicy.metricsNamespaceSelector` to match your Prometheus namespace so NetworkPolicies allow TCP
  port `8081` on the controller, port `9121` on the Valkey exporter, and port `15100` on injected pods, load
  generators, and gateway pods.
- Verify discovery in Prometheus `/targets`: confirm `mimic-controller`, `mimic-sidecar`, `mimic-load`,
  `mimic-gateway`, and `mimic-valkey` (when `valkey.metrics.enabled=true`) are `UP`.

**Outside Kubernetes (standalone Grafana, Docker Compose, or VM):**

- Import the five JSON files from `deploy/helm/mimic/dashboards/` in your Grafana instance and select your
  Prometheus datasource.
- Scrape `/metrics` on controller port `8081` and sidecar port `15100`. On a VM, `127.0.0.1:15100/metrics`
  listens on loopback only, so scrape it with a local Prometheus or metrics agent on the VM.

## Network and an external datasource

With `networkPolicy.enabled` (the default), Prometheus admits queries from the Grafana pods and the peers of
`monitoring.prometheus.queryFrom` only (empty by default, see
[Autoscaling](#autoscaling-on-the-admission-contract)), and Grafana admits the release namespace only. Prometheus reaches the scrape ports, the controller and the Valkey exporter.
Grafana reaches Prometheus, DNS and the API server (its dashboard sidecar watches the ConfigMaps). A port-forward
is not blocked by a NetworkPolicy. Set
`networkPolicy.apiServerCIDR` to narrow the API server egress.

To use a Prometheus outside the release, set `monitoring.grafana.datasourceUrl` **and**
`monitoring.grafana.datasourceEgress`. The second is a list of NetworkPolicy egress rules. Without it, Grafana
cannot reach the external datasource:

```yaml
monitoring:
  grafana:
    datasourceUrl: https://prometheus.example.internal:9090
    datasourceEgress:
      - to: [{ipBlock: {cidr: 10.20.0.0/16}}]
        ports: [{port: 9090, protocol: TCP}]
```

## Autoscaling on the admission contract

A Deployment with an [admission contract](Mesh#admission-contract) can be scaled on `mimic_admission_utilization`
([Admission metrics](#admission-metrics)) with [KEDA](https://keda.sh/) and its Prometheus scaler (M5, #455). A
`ScaledObject` holds one Prometheus trigger; KEDA creates and owns the `autoscaling/v2` HPA, which reads the value as
an `External` metric through KEDA's `v1beta1.external.metrics.k8s.io`. The flow is: the sidecar's gauge, scraped by
Prometheus as job `mimic-sidecar` with the target labels `namespace`, `pod` and `deployment`; the KEDA operator,
which runs the query; KEDA's metrics server; the HPA.

**What mimic ships, and what it does not.** Mimic installs neither KEDA nor a `ScaledObject`: the chart renders no
KEDA object and has no `autoscaling.*` value, and the controller gains no RBAC. The only chart value is
`monitoring.prometheus.queryFrom`. Mimic ships five reviewed example files in `deploy/autoscaling/` of its
repository, outside the chart, so the published chart is unchanged:

| File | What it is |
|---|---|
| `keda-values.yaml` | Values for the chart `keda` **2.21.2**, pinned by version and by the SHA-256 of its archive, with its three images pinned by tag and digest. Secrets are read in KEDA's own namespace only (`permissions.operator.restrict.secret` and `permissions.metricServer.restrict.secret`), there is no `get` on `*/*` and no `*/scale` (`rbac.enabledCustomScaledRefKinds: false`; Deployments and StatefulSets stay scalable), `rbac.aggregateToDefaultRoles` stays `false`, and KEDA's own `kubernetes` NetworkPolicies are on. |
| `scaledobject.yaml` | The `ScaledObject` `cart` of the Deployment `cart` in namespace `shop`, on the bundled Prometheus of release `mimic`. |
| `scaledobject-external.yaml` | The same `ScaledObject` for an external Prometheus, with a `ClusterTriggerAuthentication`. |
| `keda-auth-policy.yaml` | A `ValidatingAdmissionPolicy` and its binding, both `mimic-prometheus-address`, that bind the `ClusterTriggerAuthentication` of the external variant to its address. Always applied with `scaledobject-external.yaml`. |
| `keda-scaledobject-editor.yaml` | A ClusterRole `keda-scaledobject-editor` that grants `scaledobjects` only, to bind per namespace. |

The set-up below (bundled Prometheus, KEDA from the checked archive, `scaledobject.yaml`) is the one the project's kind
end-to-end test runs (`scripts/e2e-autoscaling.sh`).

**Requirements.** KEDA 2.21 supports Kubernetes **1.34 to 1.36**, so autoscaling needs 1.34 or later, above mimic's
own floor of 1.33. The pods must be injected with the mesh on, and the Deployment's name at most 63 characters: a
longer one has no `deployment` label, so it has no series and is never scaled.

### Install KEDA from the checked archive

The `keda` chart of `https://kedacore.github.io/charts` has no OCI artefact, so it is pinned by the SHA-256 of its
archive. Check the archive before installing it, with `keda-values.yaml` from a checkout of the mimic repository:

```bash
curl -fsSLO https://kedacore.github.io/charts/keda-2.21.2.tgz
echo "29e054e2e65804f60c2dc988c0f0f3963217f36785051d558ef7933b806cb622  keda-2.21.2.tgz" | sha256sum -c -
helm install keda ./keda-2.21.2.tgz -n keda --create-namespace -f deploy/autoscaling/keda-values.yaml --wait
```

`sha256sum -c` prints `keda-2.21.2.tgz: OK`; on any other answer, stop. The images are
`ghcr.io/kedacore/keda`, `ghcr.io/kedacore/keda-metrics-apiserver` and `ghcr.io/kedacore/keda-admission-webhooks`,
all `2.21.2` by digest.

**Upgrade from 2.21.1.** With restricted Secret access, a `TriggerAuthentication` outside the KEDA namespace
cannot read a Secret there. The external example uses a `ClusterTriggerAuthentication` with the address policy below.
If you supply service certificates, put the CA that signed `tls.crt` in `ca.crt`. Keep system CA trust off for
the internal metrics connection. See the [KEDA release notes](https://github.com/kedacore/keda/releases/tag/v2.21.2).

**Egress to the API server.** KEDA's `kubernetes` NetworkPolicies admit egress to pods only, and the API server is not
a pod (on kind it is the node's address). Without more, the operator cannot reach it: it crash-loops and never
creates its certificate Secret `kedaorg-certs`. `keda-values.yaml` therefore adds, to the operator, the metrics
server and the webhooks, an egress rule admitting TCP 443 and 6443 to any destination, as mimic's own chart does
while `networkPolicy.apiServerCIDR` is empty. To narrow it, give each rule the API server's address
(`kubectl get endpoints kubernetes`):

```yaml
networkPolicy:
  kubernetes:
    operator:
      extraEgressRules: &apiServerEgress
        - to: [{ipBlock: {cidr: <api-server-address>/32}}]
          ports:
            - {port: 443, protocol: TCP}
            - {port: 6443, protocol: TCP}
    metricsServer:
      extraEgressRules: *apiServerEgress
    webhooks:
      extraEgressRules: *apiServerEgress
```

**TLS.** The operator generates the metrics server's certificate and patches its CA into the `APIService` (KEDA's
default), so the API server verifies it: there is no `insecureSkipTLSVerify`. Check that the `APIService` is
available:

```bash
kubectl get apiservice v1beta1.external.metrics.k8s.io   # AVAILABLE: True
```

### The bundled Prometheus and `queryFrom`

`scaledobject.yaml` queries the bundled Prometheus of release `mimic` in `mimic-system`
(`http://mimic-prometheus.mimic-system.svc:9090`). The KEDA operator runs the scalers, so it is the pod that queries
Prometheus. With `networkPolicy.enabled`, the Prometheus NetworkPolicy admits port 9090 from the Grafana pods only;
`monitoring.prometheus.queryFrom` adds the operator pods:

```yaml
monitoring:
  prometheus:
    enabled: true
    queryFrom:
      - namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: keda}}
        podSelector: {matchLabels: {app: keda-operator}}
```

`queryFrom` is a list of NetworkPolicy `from` peers admitted to TCP 9090 besides the Grafana pods, rendered only with
`networkPolicy.enabled`. Empty (the default), no rule is added. Each peer reads every series (see
[Limits](#limits)). KEDA's own policies admit the operator's egress to Prometheus.

### A cluster that already runs KEDA or another external metrics provider

A cluster can have only one `v1beta1.external.metrics.k8s.io` `APIService`. A cluster that already runs KEDA does not
install `keda-values.yaml`: it uses `scaledobject.yaml` alone, with its own KEDA settings, and `queryFrom` names its
own operator's namespace and labels. A cluster whose external metrics API is served by another provider cannot add
KEDA's next to it.

### An external Prometheus

`scaledobject-external.yaml` is the variant for a Prometheus outside the release. It needs the series of job
`mimic-sidecar` with the labels `namespace` and `deployment`, which the PodMonitor `<release>-sidecar` gives
(`metrics.podMonitor.enabled`, also set by `values-production.yaml`).

- A `ClusterTriggerAuthentication` `mimic-prometheus` takes `bearerToken` and `ca` from the keys `token` and `ca.crt`
  of a Secret `mimic-prometheus-auth` **in KEDA's namespace**.
- The `ScaledObject` adds `authModes: bearer`, an `https://` `serverAddress` (a placeholder: set yours) and
  `authenticationRef: {name: mimic-prometheus, kind: ClusterTriggerAuthentication}`.
- A namespaced `TriggerAuthentication` is not used: its Secret would sit in the app's namespace, which the
  restricted operator cannot read.

Create the Secret out of band; the token is never a value of the file, a `customHeaders` entry or an argument:

```bash
kubectl -n keda create secret generic mimic-prometheus-auth --from-file=token=./token --from-file=ca.crt=./ca.crt
```

An external Prometheus can also scope each query to a namespace: put it behind prom-label-proxy and use KEDA's
`namespace` parameter of the trigger (see [Limits](#limits)). Give it a **read-only** token, scoped by
prom-label-proxy or by the hosted Prometheus, and set its own query limits: the bundled one's do not apply to it.

**Always apply `keda-auth-policy.yaml` with the external variant.** KEDA lets any `ScaledObject` or `ScaledJob` of
any namespace use a `ClusterTriggerAuthentication`, and the Prometheus scaler sends `Authorization: Bearer <token>`
to whatever `serverAddress` the trigger names. Without the policy, whoever can write a `ScaledObject` anywhere
obtains the token. The file holds a `ValidatingAdmissionPolicy` and a `ValidatingAdmissionPolicyBinding`, both named
`mimic-prometheus-address` (`admissionregistration.k8s.io/v1`, GA since Kubernetes 1.30). Its variable `address` is the
literal address of your Prometheus, the same placeholder as the `serverAddress` of `scaledobject-external.yaml`
(`https://prometheus.example.com:9090`): **edit the two together**, to the same value.

```bash
kubectl apply -f deploy/autoscaling/keda-auth-policy.yaml       # address edited
kubectl apply -f deploy/autoscaling/scaledobject-external.yaml  # serverAddress edited to the same value
```

The policy checks `CREATE` and `UPDATE` of `scaledobjects` and `scaledjobs` (`keda.sh`, every version) in every
namespace, with `failurePolicy: Fail` and `validationActions: [Deny]`. A trigger *uses the credential* when its
`authenticationRef` names `mimic-prometheus` with the kind `ClusterTriggerAuthentication` (compared
case-insensitively). Such a trigger is refused unless it:

- is `type: prometheus`;
- has `metadata.serverAddress` exactly equal to `address`;
- has no `metadata.unsafeSsl` other than `"false"`, so the token goes over verified TLS;
- has no metadata key ending in `FromEnv` (KEDA's indirection through the target's environment).

The refusal names the `ClusterTriggerAuthentication` `mimic-prometheus` and the configured address, never the token or the Secret `mimic-prometheus-auth`. A trigger that does
not use the credential is not checked. An update is refused the same way, and the object stays unchanged. A new
policy can take some seconds to be enforced (the kind test waits up to 30 s), and KEDA's operator has no right on
`ValidatingAdmissionPolicy` objects, so it cannot remove it. With the policy, the token goes only to the configured
address, and the author's own query still reads, one aggregate at a time, anything the token can read: hence the
read-only, scoped token.

**To allow the credential in some namespaces only, add the rule to the policy.** Do not put a namespace selector on
the binding. The policy does not check a namespace outside the selector of its binding. In that namespace, a
`ScaledObject` can send the token to any address. Keep the binding as the file gives it, with no selector. Add a
validation to the policy that refuses a reference to `mimic-prometheus` from another namespace. For example, to
allow the namespace `shop` only:

```yaml
    - expression: variables.uses.size() == 0 || request.namespace in ["shop"]
      messageExpression: >-
        "the ClusterTriggerAuthentication mimic-prometheus cannot be used in namespace " + request.namespace
```

### The `ScaledObject`

```yaml
apiVersion: keda.sh/v1alpha1
kind: ScaledObject
metadata:
  name: cart
  namespace: shop
spec:
  scaleTargetRef:
    name: cart
    kind: Deployment
  minReplicaCount: 1
  maxReplicaCount: 4
  triggers:
    - type: prometheus
      metricType: AverageValue
      metadata:
        serverAddress: http://mimic-prometheus.mimic-system.svc:9090
        query: sum(mimic_admission_utilization{job="mimic-sidecar",namespace="shop",deployment="cart"})
        threshold: "0.7"
        ignoreNullValues: "false"
```

Change `name`, `namespace`, `scaleTargetRef.name` and the `namespace` and `deployment` matchers of the query to your
Deployment.

- **The query** sums the gauge over the Deployment's pods. `deployment` is the target label the webhook sets on
  injected pods, and `job="mimic-sidecar"` is the job of the bundled Prometheus and of the PodMonitor
  `<release>-sidecar`. The `job` matcher keeps out a series of the same name from any other scrape job (an app's own
  `/metrics`).
- **Why `0.7` with `AverageValue` and a sum.** With `AverageValue` the HPA wants `ceil(sum / 0.7)` replicas, which is
  the same as an average of 0.7 per pod: 70 % of the contract in use (the `0.7` of
  [Finding and setting the contract](Load-test#finding-and-setting-the-contract)). Since the utilisation counts
  refused demand and is not capped, a load above the contract can grow the Deployment by more than one step at a
  time.
- **`maxReplicaCount` is the bound of what callers can drive.** The utilisation is driven by the callers, so the HPA
  can be pushed up to `maxReplicaCount` (see [Limits](#limits)). Always set it to the cost you accept; the example
  does.
- **`minReplicaCount` is at least 1.** At 0 replicas there is no sidecar to measure demand. There is no scale to zero,
  no `fallback` and no `idleReplicaCount`.

Check what the HPA reads:

```bash
kubectl -n shop get scaledobject cart -o jsonpath='{.status.hpaName}{"\n"}{.status.externalMetricNames[0]}{"\n"}'
kubectl get --raw "/apis/external.metrics.k8s.io/v1beta1/namespaces/shop/<externalMetricNames[0]>?labelSelector=scaledobject.keda.sh/name=cart"
kubectl -n shop describe hpa <hpaName>
```

### No metric: the HPA holds

Without a contract the pods have no utilisation series, so the query is empty. `ignoreNullValues: "false"` makes
that a scaler error, not a 0. KEDA then gives the HPA no metric (its default error behaviour, since there is no
`fallback`), and the HPA sets `ScalingActive` to `False` with reason `FailedGetExternalMetric` and **keeps its
replicas**: neither up nor down on a false 0. This also holds when a contract is removed: the Deployment stays at its
replica count until a contract is back.

- **New pods.** A new pod not yet scraped adds nothing to the sum until its first scrape.
- **The delay from load to scale.** The signal reaches the HPA after the sidecar's 15 s average, one scrape interval
  (`metrics.podMonitor.interval`, 30 s by default) and the HPA sync period (15 s). KEDA runs the query when the HPA
  asks for the metric.

### The `rate()` variant

Instead of the smoothed gauge, a `ScaledObject` can read the admission counters with `rate()`. It uses two triggers,
each with `threshold: "0.7"`, and the HPA follows the larger replica count:

```yaml
  triggers:
    - type: prometheus
      metricType: AverageValue
      metadata:
        serverAddress: http://mimic-prometheus.mimic-system.svc:9090
        query: sum(rate(mimic_admission_requests_total{job="mimic-sidecar",namespace="shop",deployment="cart",result=~"admitted|overloaded|queue-timeout"}[2m])) / max(mimic_admission_limit{job="mimic-sidecar",namespace="shop",deployment="cart",kind="rps"})
        threshold: "0.7"
        ignoreNullValues: "false"
    - type: prometheus
      metricType: AverageValue
      metadata:
        serverAddress: http://mimic-prometheus.mimic-system.svc:9090
        query: sum(rate(mimic_admission_in_flight_seconds_total{job="mimic-sidecar",namespace="shop",deployment="cart"}[2m])) / max(mimic_admission_limit{job="mimic-sidecar",namespace="shop",deployment="cart",kind="concurrency"})
        threshold: "0.7"
        ignoreNullValues: "false"
```

The first is the demand (`admitted + overloaded + queue-timeout`) over the contract's `rps`, the second the mean in
flight over its `concurrency`. The limit gauge is absent without a contract, so both queries are empty then, and the
HPA holds as above. The `[2m]` window is at least four scrape intervals of the default 30 s: keep it at four
intervals or more if you change `metrics.podMonitor.interval`. The variant does not have the sidecar's 15 s
smoothing.

### Who may write `ScaledObject`s

The query of a `ScaledObject` is its author's own, and KEDA cannot scope it to a namespace: whoever can write a
`ScaledObject` reads any series KEDA's Prometheus holds, one aggregate at a time, in the HPA's status. With the
bundled Prometheus that includes other namespaces' series (authorities of the egress, endpoint templates, pod names).
`keda-values.yaml` keeps `rbac.aggregateToDefaultRoles: false`, so the namespace roles `edit` and `admin` do not
grant `keda.sh` objects: granting them is the cluster admin's decision. See [Limits](#limits).

`keda-scaledobject-editor.yaml` is the narrow grant: a ClusterRole `keda-scaledobject-editor` with one rule, `keda.sh`
`scaledobjects`, verbs `get`, `list`, `watch`, `create`, `update`, `patch` and `delete`, with no aggregation. Apply it
once, then bind it per namespace with a RoleBinding:

```bash
kubectl apply -f deploy/autoscaling/keda-scaledobject-editor.yaml
kubectl -n shop create rolebinding keda-scaledobject-editor --clusterrole=keda-scaledobject-editor --user=<subject>
```

Grant this Role only. The other `keda.sh` rights escalate through the operator:

- **`scaledjobs`**: a `ScaledJob` holds a whole Job template, and the operator, which can create Jobs in every
  namespace, creates it. A subject that can write `scaledjobs` runs pods with any ServiceAccount of its namespace,
  within its Pod Security level, without `pods` or `jobs` rights. Grant it only to subjects that can already create
  pods and use every ServiceAccount of the namespace.
- **`triggerauthentications`**: a `TriggerAuthentication` can ask for a `podIdentity` owned by the operator (for
  example `aws` with `identityOwner: keda`), so its scalers use KEDA's cloud identity where one is configured. Grant
  it only when KEDA has no operator-owned pod identity.
- **`clustertriggerauthentications`** is cluster-wide: keep it for cluster admins.

Autoscaling is also only as available as the least trusted `ScaledObject` author (see [Limits](#limits)): give
`ScaledObject` rights to trusted teams only.

## Limits

- The bundled Prometheus reads pod objects, which show literal env values to it. This is accepted for a demo
  (an accepted limit, see [Security](Security#accepted-limits)). It does not scrape the kubelet or cAdvisor, which need `nodes/proxy`: use the `process_*` series.
- The Prometheus data are lost on a pod restart. Grafana's database is in an emptyDir as well.
- Alerting, long-term storage and ingress are out of scope.
- **The admission metrics lag by up to 100 ms and miss the last tick at exit.** They are taken from the admission
  counts every 100 ms, so a scrape can miss the latest 100 ms of requests, and the requests of the last 100 ms
  before the process exits are never exported. The access lines and `mimic_http_requests_total` count every
  refusal at once.
- **Callers drive the utilisation.** `mimic_admission_utilization` counts refused demand and is not capped, by
  design (the autoscaling of #455 scales on it). Any client that can reach a pod IP, meshed or not, and a namespace
  writer that lowers the contract, raise it; an HPA built on it can then be driven up to its `maxReplicas`.
  NetworkPolicy bounds who can reach the pods, `maxReplicas` bounds the cost, and the contract is the namespace's
  own configuration. The app can move only its own pod's signal, by answering slowly or by calling itself; with the
  `ScaledObject` of `deploy/autoscaling/scaledobject.yaml` that is enough to hold the Deployment at
  `maxReplicaCount`, which the example always sets.
- **Whoever can write a `ScaledObject` reads any series KEDA's Prometheus holds** ([above](#who-may-write-scaledobjects)).
  The value shows in the HPA's status, one aggregate at a time, so a `ScaledObject` in one namespace can read another
  namespace's series in the bundled Prometheus. `rbac.aggregateToDefaultRoles: false` keeps `keda.sh` objects out of
  the namespace `edit` and `admin` roles. An external Prometheus can scope the query with KEDA's `namespace`
  parameter behind prom-label-proxy.
- **A `queryFrom` peer reads every series.** The Prometheus HTTP API has no authentication, so the peer given for the
  KEDA operator reads every series too, as Grafana does.
- **KEDA's operator is a cluster-wide scaler.** Its chart grants it, in every namespace: `get`, `list` and `watch` on
  pods, services, ConfigMaps, ServiceAccounts, EndpointSlices, Deployments, ReplicaSets and StatefulSets; `patch` and
  `update` on `deployments/scale` and `statefulsets/scale`; create, update and delete of HPAs and Jobs; patch of
  `APIService` and `ValidatingWebhookConfiguration` objects, for its certificates. `keda-values.yaml` removes the
  Secret rules outside KEDA's namespace and the `*/*` and `*/scale` rules. A compromised operator can still scale any
  Deployment and edit any HPA. It can also disable admission, by patching any `ValidatingWebhookConfiguration`
  (mimic's injection webhook included), or re-point an aggregated API, by patching any `APIService` (Trivy
  KSV-0114). It has no right on `ValidatingAdmissionPolicy` objects, so `keda-auth-policy.yaml` stays in force. KEDA
  is a cluster component you install, not mimic.
- **The KEDA operator pod can reach any pod.** Its chart's `kubernetes` NetworkPolicy admits the operator's egress to every
  pod on every port, since its scalers can query any source; the example keeps it, as a narrower policy would break
  other teams' scalers on a shared KEDA. The Prometheus side is the narrow one: `queryFrom` admits the operator pods
  only.
- **The three KEDA pods can reach any address on TCP 443 and 6443.** `keda-values.yaml` adds one egress rule of TCP
  443 and 6443 with no peer to the operator, the metrics server and the admission webhooks, because the API server is
  not a pod. As with mimic's empty `networkPolicy.apiServerCIDR`, this also admits the internet and every
  host-network address on those ports, until you narrow it with an `ipBlock` of the API server
  ([above](#install-keda-from-the-checked-archive)). On a shared KEDA, 443 also serves other teams' HTTPS scalers, so
  a `ScaledObject` author can make the operator dial any HTTPS address; with `keda-auth-policy.yaml`, no mimic
  credential goes with such a request.
- **A `ClusterTriggerAuthentication` can be used from every namespace.** KEDA binds `mimic-prometheus` neither to
  namespaces nor to a destination. Without `keda-auth-policy.yaml` (not applied, edited out, or its binding deleted),
  whoever can write a `ScaledObject` or `ScaledJob` anywhere obtains the external Prometheus token, with every scope
  its issuer gave it. With the policy, the token goes only to the configured address over verified TLS, and the
  author's own query still reads anything the token can read: use a read-only token, scoped by prom-label-proxy or
  by the hosted Prometheus ([An external Prometheus](#an-external-prometheus)). To allow the credential in some
  namespaces only, add that rule to the policy. Do not put a namespace selector on the binding: the policy does not
  check a namespace outside the selector. The policy covers `ScaledObject` and
  `ScaledJob`, the KEDA kinds whose triggers take a `serverAddress`; a KEDA bump that adds another kind able to
  reference a `ClusterTriggerAuthentication` needs the policy extended.
- **Autoscaling is as available as the least trusted `ScaledObject` author.** One KEDA operator and one Prometheus
  serve every namespace. An author can write expensive PromQL, or a `serverAddress` that answers an endless body with
  a long `timeout` and a short `pollingInterval`. KEDA has no per-namespace quota, and its Prometheus scaler reads the
  body unbounded. The shared Prometheus or the operator then slows down or is OOM-killed, and other namespaces' HPAs
  report `FailedGetExternalMetric` and hold: they do not scale up under load, and nothing scales down on a false 0.
  The bundled Prometheus bounds each query (15 s, 5,000,000 samples, 4 at once); an external Prometheus needs its own
  limits. Give `ScaledObject` rights to trusted teams only.
- **`keda.sh` rights beyond `scaledobjects` escalate through the operator**: `scaledjobs` runs pods by proxy with any
  ServiceAccount of the namespace, `triggerauthentications` can use KEDA's own pod identity, and
  `clustertriggerauthentications` is cluster-wide. Grant `keda-scaledobject-editor` only
  ([Who may write `ScaledObject`s](#who-may-write-scaledobjects)).
- **A namespace writer can feed a fake series.** A pod labelled `mimic.platform.io/deployment: <deployment>` with a
  container port named `mimic-admin` is scraped as job `mimic-sidecar` and can serve any
  `mimic_admission_utilization`. That writer can already edit the `ScaledObject` and the Deployment. The `job` matcher
  keeps out the series of other scrape jobs (an app's own `/metrics` scraped by annotation).
