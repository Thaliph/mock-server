# Hand-written h2 forwarding for the h2c hop (#493)

> Design note, 2026-12-10. Issue #493, follow-up of #490. It changes no behaviour and adds no
> criterion. The spec (`docs/SPEC.md` §4.1) is the contract. The spec wins where this page differs.

## Recommendation

**No-go.** A hand-written relay on the `h2` crate does not make the h2c hop faster for the
traffic that #493 targets. A micro-benchmark (below) measured the change:

- With 1 KiB bodies, the hop CPU falls by 2 %. The hop latency stays the same (±5 %).
- With 64 KiB bodies, the hop CPU falls by about 11 %. The latency of one run falls by 18 %.
- #493 expected −30 %. The micro-benchmark projects 0 to 5 % on the 200 rps h2c bench (1 KiB).
  This is a projection: `scripts/bench.sh` was not run.

The change has a high cost and a high risk:

- It is a second HTTP/2 relay, next to the `hyper` stacks that stay for the mock, the
  refusals and the mesh-routed connections.
- It replaces code that already passes the PRX, GRP, MCK, LDT and ADM tests.
- It adds flow-control and reset logic that we must write and keep correct.

On kind, the h2c pair adds 2.76 ms (#439). The sidecar's own code takes 5 to 9 µs per exchange
(#439, #490). A 5 % cut of the part of the hop that is not the pod legs is less than 15 µs.
The bench cannot show a change of that size. Close #493 with this note. Open it again only when
one of the conditions of "When to look again" is true.

## The question

#490 measured one h2c sidecar on loopback. Hot, it adds about 160 µs over a plain call.
About 40 µs of that is the L4 floor (`copy_bidirectional`). #490 put the rest on `hyper` and
`h2`, which run two times per hop (a server stack and a client stack). #493 asked if a relay
that uses `h2` directly removes enough of that cost:

- no `hyper` `Request` and `Response` round trip;
- no task and no body wrapper per stream;
- the streams mapped 1:1, and the headers and trailers observed in place.

## Measurement

The harness is a scratch crate. It is not in the repository, and its source is on #493. It
runs on loopback, on a 12-core machine. No kind run and no `scripts/bench.sh` run were made.
It uses the versions of `Cargo.lock`: `h2` 0.4.20, `hyper` 1.12.0, `tokio` 1.54.1.

- The client is a `hyper` h2c client. It sends a `GET` and reads a body of 1 KiB or 64 KiB.
- The server is a `hyper` h2c server with no service time.
- The relay runs on a runtime of its own, one worker per core, as the sidecar binary does.
- The relays have no observation. Each one is the smallest correct relay of its kind.
- Each connection carries one stream at a time. There is no run with many streams on one
  connection.
- No profiler ran (`perf` is not installed). The split of the cost is not measured.

| Variant | What it does |
|---|---|
| `plain` | No relay. |
| `l4` | `tokio::io::copy_bidirectional`. Nothing parsed. |
| `hyper` | As `crates/mimic-sidecar/src/h2.rs`, without observation: a `hyper` server connection and a `hyper` client connection. The request is forwarded as received. The harness does not set `auto_date_header(false)`, which `h2.rs` sets. The server sends `date`, so the effect is small. |
| `h2-spawn` | Hand-written: `h2::server` and `h2::client`, one task per stream. The DATA frames are pumped under flow control. The connection settings are the `hyper` defaults. |
| `h2-inline` | As `h2-spawn`, but the stream futures run in the connection task (`FuturesUnordered`): no task per stream. |

Hop cost = the variant minus `plain`. CPU is the CPU time of the process per request. It
includes the client and the server, so only the difference between variants is meaningful.

**1 KiB, 8 connections, closed loop, 40 000 requests per variant, 4 rounds:**

| Variant | CPU per request | Hop CPU | Hop CPU against `hyper` |
|---|---|---|---|
| `plain` | 126 to 130 µs | — | — |
| `l4` | 231 to 232 µs | +104 µs | — |
| `hyper` | 370 to 375 µs | +245 µs | — |
| `h2-spawn` | 364 to 369 µs | +239 µs | −2 % |
| `h2-inline` | 396 to 402 µs | +271 µs | +11 % |

**1 KiB, one request at a time, the variants take turns (4 runs of 20 000 requests), p50:**

| Variant | Run 1 | Run 2 | Run 3 | Run 4 |
|---|---|---|---|---|
| `plain` | 215 µs | 184 µs | 285 µs | 307 µs |
| `l4` | 312 µs | 270 µs | 369 µs | 385 µs |
| `hyper` | 426 µs | 363 µs | 559 µs | 606 µs |
| `h2-spawn` | 429 µs | 362 µs | 568 µs | 593 µs |
| `h2-inline` | 424 µs | 357 µs | 620 µs | 660 µs |

Runs 1 to 3 used the default settings of `h2`, and run 4 used the `hyper` settings. A 1 KiB body
fits in both windows. The hop of `h2-spawn` is within 5 % of the hop of `hyper` in each run
(run 4: 286 µs against 299 µs, 4.3 %).

**64 KiB, same settings on both relays:**

| Variant | CPU per request (2 rounds) | Hop CPU | p50, variants take turns (1 run) |
|---|---|---|---|
| `plain` | 279 to 294 µs | — | 509 µs |
| `l4` | 587 to 604 µs | +309 µs | 974 µs |
| `hyper` | 723 to 730 µs | +440 µs | 1140 µs |
| `h2-spawn` | 678 to 679 µs | +392 µs (−11 %) | 1026 µs (hop −18 %) |
| `h2-inline` | 723 to 738 µs | +444 µs | 1176 µs |

An earlier 64 KiB run used the default settings of `h2` (a stream window of 65 535 bytes). In
that run the hand-written relays were 20 % slower than `hyper`. The settings are a part of the
design, not a detail.

### Why the gain is small

The cost is in the `h2` crate: `h2-spawn` costs the same as `hyper`. A hand-written relay keeps
the `h2` crate on both sides. We did not profile the split. We expect these parts:

- two HPACK decodes and two HPACK encodes per request;
- the frame codec, two times;
- the stream store of each connection, behind one lock per connection;
- the wake-ups between the connection task and the stream tasks.

For HTTP/2, the `hyper` layer above `h2` is thin. `hyper` already pipes a body into a
`SendStream` under flow control, as the hand-written pump does. With one stream at a time per
connection, the task per stream is not a cost: `h2-inline` removes it and is slower. With many
streams per connection, one shared task is expected to be worse, not better.

## Where the observation hooks go

The table is the map that a go must follow. Today all the hooks are in
`crates/mimic-sidecar/src/h2.rs` (`forward`) and `crates/mimic-sidecar/src/exchange.rs`
(`Tracker`, the body wrappers).

| Hook | Today (`hyper`) | Hand-written relay |
|---|---|---|
| Access line, RED metrics, `mimic_proxy_overhead_seconds` | `Tracker::start` on the request, `Tracker::answered` on the response, the end in the response body wrapper | The same calls on the request HEADERS, the response HEADERS, and the last DATA frame, the trailers or the reset |
| Discovery recording (§6) | The request and response body wrappers copy the body into the `Tap` (capture limit) | The pump copies each DATA chunk into the `Tap` before `send_data` |
| gRPC trailers and messages (#461, #463) | `grpc-status` from the response headers (trailers-only) or the trailers; message capture from the body copy | The same values from the HEADERS frame and from `RecvStream::trailers` |
| Load marker (§7.8) | `screen` on the request headers, before the stream is forwarded; `mark_answer` on the response headers | The same, before `send_request` and before `send_response` |
| Admission (§4.1) | `admit` before the destination is opened; `SlotBody` holds the slot until the response ends | `admit` before `send_request`; the stream future holds the slot |
| `x-mimic-*` strip | `strip_mimic` on the response headers | The same, before `send_response` |
| Switch to mock (§8) | A new stream goes to `mock::Conn::serve`, which takes a `hyper` request | **Problem:** the mock takes `Request<Incoming>`. A raw `h2` stream needs a second entry in the mock, or the switch closes the connection |
| PRX-22 (`rejected`) | `finish` reads the `h2::Error` of the server connection | `accept` returns the same `h2::Error` |
| Mesh routing, retries, mirrors, faults, timeouts | Not on this path. A mesh-routed connection goes through `mesh/serve.rs` and `mesh/pool.rs` | No hook. These stay on `hyper` (see below) |

## Flow control, resets and GOAWAY between the two connections

The two connections have separate flow-control windows and separate settings. The relay must
connect them stream by stream:

1. The relay reads a DATA chunk from one side.
2. It waits for send capacity on the other side (`reserve_capacity`, `poll_capacity`).
3. It sends the chunk.
4. Then it releases the same number of bytes on the side it read from (`release_capacity`).

So the relay holds at most one chunk per stream. A slow reader slows its writer, end to end.

| Event | Action of the relay |
|---|---|
| The client resets a stream (`RST_STREAM`) | Reset the destination stream with `CANCEL`. End the access line as a client reset. |
| The destination resets a stream with `REFUSED_STREAM` | Reset the client stream with `REFUSED_STREAM`, so that the client can send the request again. |
| The destination resets a stream with another code | Reset the client stream with the same code. |
| The destination sends `GOAWAY` with a last stream id | Reset the client streams above that id with `REFUSED_STREAM`. Then send a graceful `GOAWAY` to the client, as `graceful_shutdown` does today. |
| The client sends `GOAWAY` | Open no new destination stream. Let the open streams end. Then close the destination connection. |
| `SIGTERM` (PRX-13) | Send a graceful `GOAWAY` to the client. Let the open streams end within `MIMIC_SHUTDOWN_GRACE`. |
| `SETTINGS`, `PING`, `WINDOW_UPDATE`, `PRIORITY` | Each `h2` connection answers its own. The relay forwards none, as today (accepted limit of §4.1). |

The relay must set the `hyper` values on purpose, because the defaults of `h2` 0.4.20 are
different. The defaults of `h2` 0.4.20:

- stream and connection windows 65 535 bytes;
- no limit on `max_concurrent_streams`;
- header list 16 MiB;
- send buffer 400 KiB.

The `hyper` 1.12.0 values that differ from the `h2` defaults:

- server: `max_concurrent_streams` 200, stream window 1 MiB, connection window 1 MiB, header
  list 16 KiB;
- client: stream window 2 MiB, connection window 5 MiB, send buffer 1 MiB, header list 16 KiB.

The reset limits are `h2` defaults, and `hyper` keeps them: `reset_stream_max` 50,
`max_pending_accept_reset_streams` 20, `max_local_error_reset_streams` 1024.

## What stays on `hyper`

A go changes only the h2c and intercepted HTTP/2 byte relay (`h2.rs`). These stay on `hyper`:

- the mesh-routed connections (`mesh/serve.rs`, `mesh/pool.rs`, `mesh/replay.rs`). A
  mesh-routed request needs the whole request for a retry or a mirror, and each try can go to
  a different pod and connection. A 1:1 stream map does not apply.
- the mock (`mock.rs`) and the refusals (`refuse.rs`). They answer, they do not forward.
- the app health probes (`probes.rs`).

So the outbound sidecar of a meshed pair keeps `hyper`, and only the inbound sidecar changes.

## Risks

| Risk | Detail | Size |
|---|---|---|
| Smuggling | Both sides are HTTP/2, and `h2` checks both sides: pseudo-headers, connection-specific fields, and `content-length` against the DATA frames. There is no downgrade to HTTP/1 on this path. A hand-written relay must reset a stream that `send_request` refuses. It must not drop the error. | Low |
| Flow-control deadlock | Windows connect only through `release_capacity`. If the relay releases before it sends, the memory has no bound. If it never releases on an error path, the stream and the connection window stall. A stream that stalls can hold the connection window of the client. `hyper` has this property today, with stream window = connection window = 1 MiB. | Medium |
| Memory per stream | A stream holds one chunk (up to 16 KiB) and its observation state. The bound is `max_concurrent_streams` × (send buffer + chunk). The defaults of `h2` (no limit on concurrent streams) remove this bound. | Medium |
| Rapid reset and CONTINUATION floods | The limits are `h2` defaults, so a relay on `h2` gets them. `hyper` sets only `max_local_error_reset_streams`, to 1024, the `h2` default. The relay must not lower or remove a limit. | Low |
| Two relays | The mock switch takes a `hyper` request. Two code paths for one behaviour can diverge, and every PRX, GRP, MCK, LDT and ADM test of h2c must run on the new path. | High |

## When to look again

- A bench on kind shows that the part of the h2c hop that is not the pod legs is more than
  25 % of the pair.
- Large h2c bodies (64 KiB and more) become a product goal. The gain is then about 11 % of the
  hop CPU.
- `hyper` or `h2` changes its HTTP/2 design in a way that moves the cost.

The only design that can reach −30 % does not end HTTP/2 in the sidecar. It is a byte relay
with a passive frame reader, as the HTTP/1 codec is. It can observe, but it cannot change a
header or answer a stream. So it does not apply to the load marker, the admission, the
`x-mimic-*` strip or the mock switch. It also needs a hand-written HPACK decoder of untrusted
bytes. That is a separate experiment and a product decision, not a part of #493.

## Steps if the maintainer decides go

The criteria prefix is `H2F` (§12, a new section). The existing PRX, GRP, MCK, LDT and ADM
tests must stay unchanged and green at each step. Steps 2 to 6 hit the security-review trigger
"a parser of untrusted bytes or a resource limit".

1. Spec and criteria `H2F-01` to `H2F-1x`: settings parity, flow control, the reset and
   `GOAWAY` table, memory per stream. Add the `h2-spawn` variant to `tests/perf_hop.rs`.
2. A frame relay for a connection with no tap, no load marker, no strip and no mock: the
   pump and the reset map (`H2F` flow-control and reset criteria, PRX-13, PRX-22).
3. The access line, the RED metrics and the overhead metric on the new relay (PRX criteria of
   h2c).
4. The discovery tap and the gRPC trailers (GRP, discovery criteria of h2c).
5. The load marker, the admission and the strip (LDT, ADM criteria of h2c).
6. The mock switch: a second entry in `mock::Conn` for raw `h2` streams (MCK-12, MCK-16).
7. Remove the `hyper` relay. Run `scripts/bench.sh` at 200 rps h2c before and after. Write
   the results in `docs/bench/`.
