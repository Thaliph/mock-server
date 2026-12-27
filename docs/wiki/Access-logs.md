# Access logs

Audience: ops and developers reading the traffic of a pod.

Each sidecar writes one JSON line per HTTP exchange and one per opaque or TLS connection, when it ends,
on its stdout (`target` `access`, level `INFO`). **Access logs are on by default** with `MIMIC_LOG=info`.
You need no extra flag to confirm that traffic goes through the sidecar proxy.

Read the access logs on each platform:

- **Kubernetes:**

  ```bash
  kubectl -n demo logs -f deploy/front -c mimic-sidecar | jq -c 'select(.target == "access")'
  ```

- **Virtual machine:**

  ```bash
  journalctl -u mimic-sidecar -f -o cat | jq -c 'select(.target == "access")'
  ```

- **Docker Compose:**

  ```bash
  docker compose logs -f --no-log-prefix front-mimic | jq -c 'select(.target == "access")'
  ```

To keep only access logs and warnings, set `MIMIC_LOG=warn,access=info`. To turn access logs off, set
`MIMIC_LOG=info,access=off`.

A pod with several replicas has one stream per pod: use `kubectl logs <pod>` for each, or `-l app=front`
(one stream per matching pod, each line still JSON). Lines are dropped, not blocked, when stdout cannot keep
up: `mimic_log_lines_dropped_total` counts them.

## The two messages

| `message` | Written for | Example fields |
|---|---|---|
| `http exchange` | one HTTP/1 or HTTP/2 request and its response, inbound or outbound | `method`, `path`, `status`, `duration_ms` |
| `connection` | one opaque TCP connection or one TLS connection that is not decrypted | `sni`, `interception`, `duration_ms`, `bytes_in` |

A line appears when the exchange or the connection ends, so a long-lived request (a stream, a WebSocket
tunnel) is logged late, with its full duration. Each line also has `timestamp` (UTC), `level` (`INFO`),
`target` (`access`) and `message`.

## Sample lines

Captured from the `mimic-sidecar` container of the injected `frontend` of the
[OpenTelemetry demo](https://github.com/open-telemetry/opentelemetry-helm-charts/tree/main/charts/opentelemetry-demo)
on kind, mimic 0.2.0-alpha.2, as they were logged (one line each, wrapped here for reading):

An inbound request served by the app:

```json
{"timestamp":"2026-11-11T22:30:01.874837Z","level":"INFO","message":"http exchange","direction":"inbound",
 "protocol":"http1","dst":"10.244.0.121:8080","authority":"localhost:8081","method":"GET","path":"/api/cart",
 "status":200,"upgrade":false,"result":"ok","duration_ms":26,"head_ms":26,"bytes_in":0,"bytes_out":24,"target":"access"}
```

An outbound gRPC call forwarded to the real backend (discovery):

```json
{"timestamp":"2026-11-11T22:30:01.872736Z","level":"INFO","message":"http exchange","direction":"outbound",
 "protocol":"h2","dst":"10.96.204.94:8080","authority":"cart:8080","method":"POST",
 "path":"/oteldemo.CartService/GetCart","status":200,"grpc_status":0,"upgrade":false,"result":"ok",
 "duration_ms":22,"head_ms":22,"bytes_in":43,"bytes_out":5,"target":"access"}
```

The same kind of call answered by mimic in mock mode (`mock` names the match tier):

```json
{"timestamp":"2026-11-11T22:32:21.146906Z","level":"INFO","message":"http exchange","direction":"outbound",
 "protocol":"h2","dst":"10.96.105.82:4317","authority":"otel-collector:4317","method":"POST",
 "path":"/opentelemetry.proto.collector.logs.v1.LogsService/Export","status":200,"grpc_status":0,
 "upgrade":false,"result":"ok","duration_ms":58,"head_ms":58,"bytes_in":1648,"bytes_out":5,"mock":"exact",
 "target":"access"}
```

That pod opened no plain TCP or passed-through TLS connection, so it logged no `connection` line; such a line
carries the fields listed for `connection` above (`sni`, `interception`, `result`, `duration_ms`, bytes).

## Fields

Only the fields below are logged. Header values, cookies, query strings and bodies are never logged,
decrypted or not. A field that has no value is absent from the line, not `null`.

| Field | Meaning |
|---|---|
| `direction` | `inbound` (a request to the pod's app) or `outbound` (a request the app makes). |
| `protocol` | HTTP: `http1` or `h2`. Connection: `tls` or `tcp`. |
| `dst` | The original destination, `ip:port`, as the pod saw it before the redirection. |
| `authority` | The target authority, normalised: the absolute-form target of an HTTP/1 request, else the `Host` header; for HTTP/2 `:authority`, else `Host`. The default port is 80, or 443 on an intercepted TLS connection. Absent `Host` gives `dst`. Use it to group by service. Cut to 1024 bytes. |
| `sni` | Connection only, TLS only, when the client sent one. |
| `method` | The HTTP method, at most 64 bytes. |
| `path` | The path without the query string, at most 1024 bytes. Values the redaction detectors recognise are logged as their placeholder (for example `mimic-jwt`, `mimic-card`). |
| `status` | The response status. Absent when no response was sent. |
| `grpc_status` | HTTP/2 only, from the trailers, when present. `0` is OK. |
| `upgrade` | `true` when the exchange became a tunnel (WebSocket, `CONNECT`). Always present on an HTTP exchange. |
| `backend`, `upstream` | Mesh-routed requests (HTTP) and L4-balanced connections only, with `MIMIC_MESH=on` ([Mesh](Mesh)): `backend` is `<namespace>/<name>:<port>` of the Service port, `upstream` the pod `ip:port` of the last try (the ClusterIP after a fallback). `dst` stays the original destination. Absent on relayed connections. |
| `route`, `rule` | Mesh-routed requests (HTTP) that a rule of an `HTTPRoute` matched ([Mesh](Mesh#routes)): `route` is `<namespace>/<name>` and `rule` the index of the rule in it, 0 first. Absent otherwise. `backend` is then the backend Service port the draw chose, and absent on a `no-route`, `no-backend` or `invalid-backend` answer. |
| `mirrored` | Mesh-routed requests with a `RequestMirror` ([Mesh](Mesh#mirroring)): `true` when at least one copy of the request was sent or failed (`sent` or `error` in `mimic_mesh_mirrored_total`), read when the line is written. A copy skipped, not drawn, or still waiting for the end of the body does not count. Absent otherwise. |
| `reason` | Outbound: mesh-routed requests the caller's sidecar answered itself: the `x-mimic-error` value it wrote (`breaker-open`, `no-endpoint`, `connect-failed`, `no-route`, `fault-injected`, ...; [Mesh](Mesh#circuit-breaker), [Mesh](Mesh#fault-injection)). Inbound: requests the pod's [admission contract](Mesh#admission-contract) refused, `overloaded` or `queue-timeout`; the line has `status` 503, `method`, `path`, `duration_ms` and no `upstream`, and the app saw nothing of the request. Absent otherwise (an admitted request has none), also for a trusted refusal passed to the app as received, and for a `fault-injected` answer that came from a pod. A `breaker-open` or `fault-injected` line has `backend` (and `route`, `rule` when a rule matched) but no `upstream` and no `attempts`, and its `duration_ms` is the time to answer, about a millisecond. |
| `fault` | Mesh-routed requests a fault of the backend Service's policy was injected into ([Mesh](Mesh#fault-injection)): `abort` (the line has the configured `status` and `reason: fault-injected`, no `upstream`, no `attempts`) or `delay` (the line is otherwise the request's own: `upstream`, `attempts`, and a `duration_ms` and `head_ms` that include the delay; `result: timeout`, `timeout: request` and no `upstream` nor `attempts` when a route `request` timeout expired during the delay). Absent when no fault matched, or one matched and was not drawn. |
| `fault_delay_ms` | With `fault` `delay` only: the delay injected, in milliseconds (the fault's `fixed`). |
| `attempts` | Mesh-routed requests: the number of tries (1 without a retry, at most 4, see [Mesh](Mesh#retries)). L4-balanced connections: the number of connects tried. Absent on relayed connections. |
| `tls` | `true` when the exchange was decrypted by TLS interception. Absent otherwise. |
| `interception` | Connection only, outbound TLS only: why the connection was not intercepted (a decision other than `intercepted`, which writes exchange lines instead). |
| `result` | How it ended. Exchange: `ok`, `upstream_reset` (the destination reset it), `client_abort` (the app went away), `unframed` (HTTP/1 the codec cannot frame; the rest of the connection is a tunnel), `rejected` (HTTP/2 connection error), `shutdown` (closed at the end of the grace), `timeout` (a route timeout expired, [Mesh](Mesh#timeouts): `status` is `504` before the response head and the pod's status after it). Connection: `ok`, `upstream_reset`, `client_abort`, `shutdown`, `mock_closed` (closed by the mock). |
| `timeout` | With `result` `timeout` only: the route timeout that expired, `request` or `backendRequest`. |
| `mock` | Outbound, in mock mode only: `exact`, `endpoint`, `fallback` or `miss`: the tier of the mock that answered. |
| `mock_miss` | With `mock` `miss`: why the mock had no answer. |
| `load_run` | The uid of the load test run that sent a request carrying the load marker. Absent otherwise. |
| `duration_ms` | Time until the response end (exchange) or the connection end. Absent for `unframed` and `rejected`. |
| `head_ms` | Time until the final response head (not a `1xx`). Absent for `unframed` and `rejected`. |
| `bytes_in` | Request body bytes (exchange), or bytes from the client to the destination (connection). |
| `bytes_out` | Response body bytes (exchange), or bytes from the destination to the client (connection). |

The sidecar's metrics count the same exchanges (`mimic_http_requests_total`, `mimic_http_request_duration_seconds`,
see [Operations](Operations#sidecar)).

## Recipes

Each recipe takes the lines of one pod (or `kubectl logs deploy/<name> -c mimic-sidecar`) and filters them
with `jq`. Replace `demo` and `front`.

Exchanges only, from here on:

```bash
LOGS="kubectl -n demo logs deploy/front -c mimic-sidecar"
$LOGS | jq -c 'select(.message == "http exchange")'
```

By status class, per direction (`status` is absent when no response was sent, so such lines are left out):

```bash
$LOGS | jq -r 'select(.message == "http exchange" and .status != null)
  | "\(.direction) \(.status / 100 | floor)xx"' | sort | uniq -c
```

Only the server errors, with the authority and the path:

```bash
$LOGS | jq -c 'select(.message == "http exchange" and (.status // 0) >= 500) | {authority, method, path, status, result}'
```

By authority, most called first:

```bash
$LOGS | jq -r 'select(.message == "http exchange") | "\(.direction) \(.authority)"' | sort | uniq -c | sort -rn
```

Slow calls, over one second, with the time to the response head:

```bash
$LOGS | jq -c 'select(.message == "http exchange" and (.duration_ms // 0) > 1000) | {authority, path, status, duration_ms, head_ms}'
```

Mock results (mock mode, outbound), and the misses with their reason:

```bash
$LOGS | jq -c 'select(.mock != null) | {authority, path, mock, mock_miss, status}'
```

Load-marked requests (a load test run sent them; the run is named by its uid):

```bash
$LOGS | jq -c 'select(.load_run != null) | {load_run, direction, authority, path, status, duration_ms}'
```

Faulted calls (mesh fault injection, outbound), with the fault and how the call ended:

```bash
$LOGS | jq -c 'select(.fault != null) | {authority, backend, path, status, reason, fault, fault_delay_ms, result, duration_ms}'
```

Inbound requests refused by the pod's admission contract ([Mesh](Mesh#admission-contract)):

```bash
$LOGS | jq -c 'select(.direction == "inbound" and .reason != null) | {method, path, status, reason, duration_ms}'
```

Connections that were not decrypted, with why and how they ended:

```bash
$LOGS | jq -c 'select(.message == "connection") | {direction, dst, sni, interception, result, duration_ms, bytes_out}'
```

## What the lines do not tell

- Bodies, headers and queries: never, so a payload problem needs the app's own logs.
- Requests that the codec or the HTTP/2 stack refused before a stream existed: no line (see the accepted limits in
  the spec, §4.1).
- HTTPS passed through without interception: only a `connection` line (SNI, bytes, duration).
- Refusals (`reason` `no-route`, `invalid-request`, `unsupported` or `misdirected`) and the redirects of a gateway write at most 10 lines per second for each pair
  of `direction` and `reason`: the next refusal of the pair after a full second writes one WARN
  `refusal log limit reached` with the count `suppressed` of the lines not written, and the metrics count every refusal.

See [Troubleshooting](Troubleshooting) for symptoms and [Operations](Operations) for the other log targets.
