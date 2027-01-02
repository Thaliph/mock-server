# Mock mode

With `spec.mode: mock` on a `MimicWorkload`, the outbound
calls of its Deployment's pods are answered from the egress the pods already hold (see
[Egress endpoint](Egress-endpoint)). The real destination is not called: a load test can run against its
own app without hitting a provider, paying for its calls or hitting its rate limits.

Step 3 of [Get started](Home#get-started). The examples use the [Quick start](Quick-start) apps in the namespace
`demo`: `front`, which calls `users`, so `front` is the one that is mocked. Its `MimicWorkload` needs the
recorded calls to `users` (the outbound rows of its `endpoints` list).

## Try it: `front` without `users`

First a call in discovery, to compare. The client reaches `front`; `front` calls `users`. The caller of
`front` never sees the headers of the answer of `users` (`front` returns only its status and body), so the
second command makes the call from `front`'s own container, to see what its app gets:

```bash
kubectl -n demo exec client -- python3 -c '
import urllib.request
print(urllib.request.urlopen("http://front.demo.svc:8080/front/users/7", timeout=10).read().decode())'
kubectl -n demo exec deploy/front -c app -- python3 -c '
import urllib.request
r = urllib.request.urlopen("http://users.demo.svc:8080/users/7", timeout=10)
print(r.status, r.headers.get("x-mimic-match"), r.read().decode())'
# {"id": "7", "name": "user 7", "active": true, "score": 1.5}
# 200 None {"id": "7", ...}
```

Switch `front` to mock and wait until its pod follows (up to one pull interval; the wait loop is
[below](#turn-it-on-and-off)). This page asks for an id that was never recorded, so it also sets the
[match policy](#match-policy) `lenient`:

```bash
kubectl -n demo patch mimicworkload front --type merge -p '{"spec":{"mode":"mock","mock":{"match":"lenient"}}}'
for i in $(seq 60); do
  kubectl -n demo get mimicworkload front -o json |
    jq -e '.status.mode | .mode == "mock" and .otherPods == 0 and .pods == 1' >/dev/null && break
  sleep 3
done
```

Now switch `users` off, and call `front` again. It still answers: its sidecar answers the call to `users` from
the recording.

```bash
kubectl -n demo scale deploy/users --replicas=0
kubectl -n demo exec client -- python3 -c '
import urllib.request
print(urllib.request.urlopen("http://front.demo.svc:8080/front/users/7", timeout=10).read().decode())'
kubectl -n demo exec deploy/front -c app -- python3 -c '
import urllib.request
r = urllib.request.urlopen("http://users.demo.svc:8080/users/99", timeout=10)
print(r.status, r.headers.get("x-mimic-match"), r.read().decode())'
# 200 fallback {"id": "...", "name": "user ...", ...}
```

The answer is a recorded one: its body is a sample of `GET /users/{users_id}`, so the id may not be the one
you asked for, and it is serialised again (compact, sorted keys), not byte for byte. `x-mimic-match` says it
was mocked, and which tier matched: `exact`, `endpoint` or `fallback`, depending on how close your request is
to a recorded one. With the Quick start traffic and an id it never sent, you get `fallback`. It is visible to the
app that made the call, here `front`'s app.

If the answer is `599` with `x-mimic-miss: 1`, there are three causes:

- The match policy is `strict`, the default. It answers only a request that was recorded, with the same id. The access
  line has `"mock_miss":"no_match"`.
- The sidecar does not have the recording yet. Wait one minute, then try again.
- On a virtual machine or with Docker Compose, the sidecar did not get its mode from the controller yet. The access line has
  `"mock_miss":"mode_unknown"`. See [Virtual machines](VM#outages-restarts-and-changes).

To see all the calls without a recording, see [Find the calls to record](#find-the-calls-to-record).

The same fact is in the access log of `front`'s
sidecar, the line has a `mock` field:

```bash
kubectl -n demo logs deploy/front -c mimic-sidecar | grep '"mock"' | tail -n 2
```

Switch `users` back on:

```bash
kubectl -n demo scale deploy/users --replicas=2
kubectl -n demo rollout status deploy/users --timeout=3m
```

`front` stays in mock for the [Load test](Load-test), which needs it. To go back to live calls (the `users` pods
must be running first): `kubectl -n demo patch mimicworkload front --type merge -p '{"spec":{"mode":"discovery"}}'`.

## Turn it on and off

```bash
# the Quick start apps (demo/front calls demo/users); replace the namespace and the name with your own MimicWorkload
kubectl -n demo patch mimicworkload front --type merge -p '{"spec":{"mode":"mock"}}'
kubectl -n demo patch mimicworkload front --type merge -p '{"spec":{"mode":"discovery"}}'
```

- **The switch is live.** Pods pick the mode up from the sidecar's next egress pull (`MIMIC_EGRESS_PULL_INTERVAL`,
  60 s by default): within one interval a pod answers from its snapshot, and back in discovery it records again.
  No pod is restarted. Connections that are open at the switch follow the rules below.
- **Convergence and `ModeApplied`.** `kubectl -n demo get mimicworkload front` prints `Mode`,
  `Mode pods` and `Applied`. `status.observedGeneration` tracks the last spec generation that the
  status pass read. `status.mode.readyReplicas` shows the ready replicas of the Deployment, `pods`
  shows how many follow the effective mode, and `otherPods` shows how many still carry another mode.
  Condition `ModeApplied` is `True` (`PodsFollowing`) when `pods` equals `readyReplicas` and
  `otherPods` is `0`. Otherwise it is `False` with `PodsNotFollowing` (some pods still pull the old
  mode), `PodsWithoutSidecar` (fewer sidecar pods than `readyReplicas`), or `NoPulls` (zero pods
  pulled within `MIMIC_STATUS_POD_WINDOW`). A load test can start when `ModeApplied` is `True`. To
  wait for it from a shell (the [Quick start](Quick-start) app, `front` with 1 replica; it takes up
  to one pull interval, and gives up after 3 minutes):

  ```bash
  kubectl -n demo patch mimicworkload front --type merge -p '{"spec":{"mode":"mock"}}'
  for i in $(seq 60); do
    kubectl -n demo get mimicworkload front -o json |
      jq -e '.status.mode | .mode == "mock" and .otherPods == 0 and .pods == 1' >/dev/null && break
    sleep 3
  done
  kubectl -n demo get mimicworkload front -o jsonpath='{.status.mode}{"\n"}'   # {"mode":"mock","otherPods":0,"pods":1,"readyReplicas":1}
  ```

  An app that makes no outbound calls, like `users`, has nothing to mock: the switch is valid, but only an
  app that calls others, like `front`, shows the effect.
- **New pods** start in the right mode: the webhook sets `MIMIC_MODE` (and the latency factor and passthrough
  list) on the sidecar of every pod it creates in mock.
- **Several MimicWorkloads** for one Deployment: the Deployment is in mock if any of them says so.

## What a mocked call gets

The sidecar answers from the **egress snapshot** of its own Deployment, and from nothing else:

1. **Match.** The request's authority, method, path and query are compared with the recorded endpoints. By default,
   header values are not compared, so credentials and request ids do not turn a match into a miss. To match on
   specific non-secret business headers (such as tenant or API version), list them in `spec.mock.matchHeaders`.
   The first tier that gives a sample wins: `exact` (same fields and body), `endpoint` (the sample sharing the
   most fields), `fallback` (the endpoint's most frequent status). The answer carries
   `x-mimic-match: exact|endpoint|fallback`.
2. **Answer.** The recorded status and headers, and the recorded body serialised again. Redacted values come back
   as their placeholder (`{"access_token": "mimic-token"}`, `set-cookie: sid=mimic-cookie`); mimic never rebuilds
   a secret and no Secret replaces a placeholder in a mock answer. A request field that holds a placeholder is
   not compared, so an app that sends `Authorization: Bearer mimic-token` still matches. A test that needs real
   values uses the [load test](Load-test) credentials instead.
3. **Latency.** A delay drawn from the recorded latency histogram of the endpoint, times the latency factor
   (`spec.mock.latencyFactor`, default 1, capped at 300 s). `0` answers at once.
4. **Miss.** No authority, endpoint or matching status: `599` with `x-mimic-miss: 1` and an empty body, at once.
   The destination is still not called. Each distinct miss is logged once per mock period (WARN `mock miss`, the
   path without its query).

## Match tier breakdown

Each sidecar counts mocked requests by match tier (`exact`, `endpoint`, `fallback`, and `miss`) under
redacted endpoint keys and posts snapshots to the controller (`POST /v1/workloads/<dep>/match-breakdown`).
Read the merged deployment breakdown and check optional lenient thresholds (`0` to `1000` permille) with:

```bash
curl -s 'localhost:8080/v1/workloads/demo/front/match-breakdown?maxApproximatePermille=200' | jq
```

## Find the calls to record

The controller keeps a list of the calls that got `599` because the recording does not have them. The page of the service
in the UI shows it as "Calls without a recording". To read the list with `curl`, open the port of the controller as in
[Reading the API](Reading-the-API), then do:

```bash
curl -s localhost:8080/v1/workloads/demo/front/missing | jq
```

```json
{
  "calls": [
    {
      "authority": "users.demo.svc:8080",
      "count": 3,
      "last_seen": "2026-12-29T15:04:05Z",
      "method": "GET",
      "pods": 1,
      "reason": "no_match",
      "template": "/users/{users_id}"
    }
  ],
  "truncated": false
}
```

| `reason` | Meaning | What to do |
|---|---|---|
| `authority` | There is no recording of this destination. | Record the call. |
| `endpoint` | There is a recording of the destination, but not of this path and method. | Record the call. |
| `no_match` | There is a recording of the endpoint, but not of this request. | Record the call, or set `spec.mock.match: lenient`. |
| `connect`, `upgrade` | The call opens a tunnel or a WebSocket. mimic cannot mock it. | Let the destination pass: see [Settings](#settings). |

To record the calls, set the mode to `discovery`, do the calls again, then set the mode to `mock`. The list stays while you
record. It becomes empty when the pod goes into `mock` again.

- A new call is in the list after 30 seconds at most (`MIMIC_DISCOVERY_PUSH_INTERVAL`).
- The list has the 64 latest calls. `truncated` is `true` when there were more.
- The list has no header, no query and no body. An identifier or a secret that mimic recognises in the path is replaced by a name, for example
  `{users_id}`.
- The controller forgets the list of a pod 24 hours after its last change.
- With Docker Compose, two containers of one service share one entry: the list is that of the container that wrote last.

## Match policy

`spec.mock.match` sets how strictly the sidecar matches a request in `mock`. It has two values:

- **`strict`** (the default). The sidecar answers only on an `exact` match. An `endpoint` or `fallback`
  tier is a miss: the sidecar answers `599` with `x-mimic-miss: 1`, logs `mock_miss: no_match` on the
  access line, increments `mimic_mock_miss_total{reason="no_match"}`, and logs a deduplicated WARN
  `mock miss` (`reason: no_match`).
- **`lenient`**. The sidecar tries `exact`, then `endpoint`, then `fallback`.

Changing `spec.mock.match` takes effect at the next egress pull (`MIMIC_EGRESS_PULL_INTERVAL`), with no
pod restart. When several `MimicWorkload`s name one Deployment, `strict` wins over `lenient`.

Limits (§11.1):

- Existing `MimicWorkload`s without `spec.mock.match` become `strict` after upgrade.
- A running pod keeps its old sidecar (which applies `lenient`) until the pod is recreated.
- If a sidecar misses a pull, it keeps its last `spec.mock.match` policy until the next pull succeeds.

### Match headers

`spec.mock.matchHeaders` is an opt-in list of non-secret business request header names (at most 16 names, each
1–64 ASCII letters, digits or `-`). When set, the sidecar compares each allowlisted header as
`request.header/<lower-name>` in addition to path, query and body fields.

- Secret header names (`authorization`, `cookie`, `x-api-key`, `x-auth-token`, `x-signature`, and any name in
  `spec.discovery.redact`) are always rejected.
- Values of allowlisted headers still pass through all value-based redaction rules and URL redaction. A redacted
  value becomes a placeholder and is ignored during comparison.
- Changes take effect on the next egress pull (`Mimic-Mock-Match-Headers`), with no pod restart.
- When several `MimicWorkload`s name one Deployment, mimic uses the sanitized, sorted, deduplicated union
  (capped at 16 entries).
- Set the list **before** you record. A sample recorded before has a placeholder instead of the header value, so it
  matches every value. After a change of the list, record **all** the calls again in `discovery`. For a call that you did
  not record again, an old sample can still answer with the data of another tenant.
- With `match: strict`, a call without the header, or with a value that has no sample, is a miss. An endpoint keeps at
  most 20 samples: with more values than that, some are misses. Do not list a header that changes in each call, such as
  a request id.

### gRPC calls

A unary gRPC call (HTTP/2, `content-type: application/grpc`) is matched on its method path, then on its first
request message (the fields of the message, by field number, like the fields of a JSON body; fields that vary
between calls are not compared, so with few recorded calls the first sample answers). The answer is status `200`,
the recorded headers, the recorded **response message** framed as gRPC expects (5-byte prefix, uncompressed,
`content-type: application/grpc`), and the recorded trailers: `grpc-status`, `grpc-message` and the others, in
HTTP/2 trailers. A recorded error (`grpc-status` other than 0, no message) is answered with its status and message
and no message. `-bin` trailers are not replayed, and neither are `grpc-encoding` and `grpc-accept-encoding` (the
frame is never compressed). A trailer whose value no transport can send is dropped, `grpc-status` stays a valid
number (else `0`), and the sidecar writes one WARN `mock trailer invalid` with the names (never the values) when it
installs the set. `application/grpc` and `application/grpc+proto` are one media type for matching.

The message is what was recorded, so it is redacted: a JWT, a token, a card or any high-entropy value is the
placeholder (`mimic-jwt`, `mimic-token`, `mimic-secret`…), sent as a string in that field. A client that reads the
field as a string gets the placeholder; one that reads it as a number sees an unknown field and so the default
value. A call whose message was never recorded (a compressed message under an encoding other than `gzip`, over
256 KiB, or recorded by a release before F14) gets one empty message and `grpc-status: 0`. A method that was never
recorded is a miss: `599`, which a gRPC client sees as an HTTP error. The sidecar asks the controller for the
egress set of `format` 2 (the one with the messages); against a controller of an earlier release (it answers `400`)
it falls back to `format` 1 and gRPC calls get the empty message.

**Server streaming.** A call that was recorded as a stream (one request message, several response messages) is
replayed as one: the first message right after the head, then each next message after its recorded delay
multiplied by the latency factor (the pace is the recorded one, rounded up to a latency bucket, not drawn), then
the trailers. The answer has no `content-length`. The whole replay is capped at 300 s, and one stream holds one
timer and one pending slot (`mimic_mock_pending`) until it ends. When the client cancels the call (`RST_STREAM`)
or closes the connection the replay stops at once and nothing more is written. Client and bidirectional streams
are not replayed as sequences: the sample of such a call answers as a unary one (its first response message).

An empty snapshot (nothing recorded yet) misses every call. Turn the mode on once the Deployment has traffic
behind it: [Egress aggregation](Egress-aggregation) shows what has been recorded.

## Databases and other TCP protocols

mimic mocks HTTP and gRPC only. It cannot answer for a database, a cache or a message broker. In the modes `none` and
`discovery`, all these connections go to the real server.

> **Warning:** in `mock`, a cleartext connection to a database goes to the **real** database by default. A load test
> then writes real data. Use a test database, or set `spec.mock.tcp` to `refuse`.

| Protocol of the connection | In `mock`, by default | With `spec.mock.tcp: refuse` | To let it through |
|---|---|---|---|
| Cleartext, or TLS that starts later (`STARTTLS`): PostgreSQL, MySQL, Redis, Kafka, SMTP | Goes to the real server | Closed | The IP address in `spec.mock.passthrough` |
| TLS from the first byte: Redis with `rediss://`, MongoDB Atlas, Kafka with TLS | **Closed** | **Closed** | The host name in `spec.mock.passthrough` |
| HTTP: Elasticsearch, ClickHouse on its HTTP port | Mocked | Mocked | The host name in `spec.mock.passthrough` |
| UDP, DNS included | Goes to the real server | Goes to the real server | Not necessary |
| UDP to port 443 (HTTP/3) | Refused in each mode | Refused in each mode | Not possible: the client uses TCP |

Also know these points:

- mimic records no query. It writes one `connection` [access line](Access-logs) for each connection.
- If the server speaks first (MySQL, SMTP), each new connection waits 1 s more in `mock`. With `refuse`, a client that
  waits for the server is closed after 30 s.
- A cleartext connection has no host name, so only an IP address matches it. For a Service, use its ClusterIP. The pod
  addresses of a headless Service change.
- If the client of a TLS database does not trust the CA of mimic, its first connection fails. Then put the host name in
  `spec.tls.exclude` too.
- mimic does not mock DNS. The name of a mocked host must have an address, or the application never connects.

This example closes all the databases, except one. The name `orders-db` is the Service of that database:

```bash
DB=$(kubectl -n demo get service orders-db -o jsonpath='{.spec.clusterIP}')
kubectl -n demo patch mimicworkload front --type merge \
  -p '{"spec":{"mock":{"tcp":"refuse","passthrough":["'"$DB"'"]}}}'
kubectl -n demo rollout restart deploy/front
```

`spec.mock.tcp` is live. `spec.mock.passthrough` applies only to new pods, so the restart is necessary. The patch
replaces the old list.

To see the real servers that a mocked service reached:

```bash
kubectl -n demo get mimicworkload front -o jsonpath='{.status.mode.relayed}{"\n"}'   # ["10.96.12.34:5432"]
```

**On a virtual machine and with Docker Compose,** `spec.mock.passthrough` is live too: the sidecar applies it with its
next pull, without a restart. The sidecar does not save the list. After a restart, until it reaches the controller, it
answers or closes the calls to these destinations like the other calls. If a destination must stay real also when the
controller is down, put it in the variable `MIMIC_MOCK_PASSTHROUGH` of the sidecar. It is a list with commas, and it adds
to the list of the `MimicWorkload`:

- on a virtual machine, in `/etc/mimic/mimic.env`. Then run `systemctl restart mimic-sidecar.service`;
- with Docker Compose, in `environment` of `front-mimic`. Then run `docker compose up -d`.

## Connections

| Connection | In mock |
|---|---|
| HTTP/1.x and HTTP/2 (cleartext, or TLS intercepted) | Answered by the sidecar. Keep-alive and pipelining work; `CONNECT` and upgrades are misses. |
| TLS intercepted (on a name the sidecar intercepts) | Decrypted and answered the same way. The leaf certificate is issued for the name; no handshake with the destination. |
| TLS passed through (excluded, or not intercepted) | Closed. Nothing reaches the destination. |
| Non-HTTP TCP (databases, brokers) | Relayed to the real destination and recorded as a tunnel: mimic cannot answer them. |
| `spec.mock.passthrough` destinations | Handled as in discovery: really called and recorded. If the destination is in the mesh view, the mesh routes the connection: its routes, retries, mirrors, breaker, outlier detection and faults apply ([Mesh](Mesh#passthrough-destinations-in-mock)). A connection silent for 1 s, or to an opaque port, keeps the byte relay. |

Nothing is connected for an HTTP or TLS connection: the sidecar waits for the first bytes to tell them apart.
A server-first protocol that sends nothing within 1 s is connected to, as in discovery.

## The setting `spec.mock.tcp`

`spec.mock.tcp` sets how the sidecar handles non-HTTP TCP connections in `mock`. It has two values:

- **`relay`** (the default). The sidecar connects and relays opaque TCP tunnels as in discovery.
  Each relayed destination (`<ip>:<port>`) is counted in `mimic_mock_relayed_total{port}`, logged
  once per mode period as INFO `tcp relayed in mock`, and sent to the controller in `Mimic-Relayed`.
- **`refuse`**. The sidecar closes `tcp` connections at once without connecting, and closes
  `silent` connections if the client sends non-HTTP bytes, closes, or stalls. Each close logs
  `result: mock_closed` and INFO `tcp refused in mock`, and counts in
  `mimic_mock_connections_total{decision="closed"}`.

To allow one opaque destination while `spec.mock.tcp` is `refuse`, add its IP entry to
`spec.mock.passthrough`: the sidecar handles it as `passthrough` instead of `tunnel`.

`status.mode.relayed` lists up to 8 relayed destinations from the active pods in `mock`;
`status.mode.relayedTruncated` is `true` when more than 8 destinations exist.

Limits (§11.1):

- A `silent` connection that later sends HTTP still makes one TCP handshake with the destination
  under `relay`.
- `spec.mock.tcp: refuse` closes existing relayed tunnels within 1 s; switching back to `relay`
  applies to new connections.

## Switching on open connections

- **To mock.** A request read after the switch is answered by mock, never forwarded. The destination connection
  of an HTTP/1 keep-alive connection is closed after the answers already sent; an HTTP/2 connection carries on
  with mocked streams. Open TLS tunnels that mock would not keep are closed (`mock_closed`); non-HTTP TCP
  tunnels keep flowing.
- **Back to discovery.** A mocked HTTP/1 connection finishes the answers already pending, then closes; a mocked
  HTTP/2 connection gets `GOAWAY`. The next connection is forwarded and recorded again.

## Limits and rollback

- Mocked exchanges are **not recorded**: a mock never feeds its own snapshot.
- Mock answers only what was recorded. A path, method or authority that was never called in discovery is a miss.
- A sidecar keeps its mode through a container restart (state file in the pod's `mimic-trust` volume). When the
  controller is unreachable, a pod keeps its current mode; a controller outage does not turn a load test into
  real egress.
- **Roll back only out of mock.** A chart rollback that removes `spec.mode` and the status fields, while pods
  are still in mock, leaves pods that forward for real when they are recreated.
- Personal data that no detector catches is replayed to the app that made the call, as recorded (see
  [Security](Security)).

## Settings

| Where | Setting | Default | Meaning |
|---|---|---|---|
| `MimicWorkload` | `spec.mode` | `none` | `none`, `discovery` or `mock`. Leave `mock` for `discovery` or `none` and mocked connections close once their answers are sent. A pod in `none` records nothing, so a deployment must be in `discovery` first to have recordings to mock. |
| `MimicWorkload` | `spec.mock.match` | `strict` | `strict` (only `exact` matches; others get `599` `no_match`) or `lenient` (tries `exact`, `endpoint`, `fallback`). |
| `MimicWorkload` | `spec.mock.latencyFactor` | `1` | Multiplies the recorded latency (0 to 100). |
| `MimicWorkload` | `spec.mock.passthrough` | empty | Destinations that stay real in mock. Applies to new pods. On a virtual machine or with Docker Compose, it applies [without a restart](VM#keys-that-add-to-a-variable). |
| `MimicWorkload` | `spec.mock.tcp` | `relay` | `relay` (allow opaque TCP tunnels and report them in `status.mode.relayed`) or `refuse` (close opaque TCP without connecting). |
| Sidecar | `MIMIC_MOCK_TCP` | `relay` | Startup opaque TCP policy before the first egress pull (`relay` or `refuse`). |
| Sidecar | `MIMIC_MOCK_MAX_PENDING` | `1024` | Pending mocked answers; more get `599` with reason `overload`. |
| Controller | `MIMIC_STATUS_POD_WINDOW` | `5m` | How recent a pod's last pull must be to count in `Mode pods`. |

Full list: [Configuration](Configuration).
