# ADR: Business-Level Rate Limiting and Quotas in the mimic Mesh

- **Status**: Proposed (decision record only; no data-plane implementation yet)
- **Tracking issue**: [#1006](https://github.com/Thaliph/mock-server/issues/1006)
- **Related documents**: [`docs/PRODUCT.md`](../PRODUCT.md), [`docs/SPEC.md`](../SPEC.md), [`docs/design/mimic-mesh.md`](mimic-mesh.md), [`docs/design/access-rules.md`](access-rules.md)

## 1. Context

The mimic controller already enforces a **per-source IP token bucket** on the sidecar API (`MIMIC_SIDECAR_API_RATE`). That limit protects the control plane, not application services in the mesh.

Operators also need **business-level rate limiting and quotas** on mesh traffic (for example, per tenant, per plan tier, or per API route) to protect upstream services from noisy callers and runaway retries. Before any code is written, the project must agree on:

- the quota key model and cardinality bounds,
- the window and burst algorithm,
- local per-sidecar versus global enforcement,
- failure behavior (fail-open vs fail-closed),
- priority classes and shedding order,
- the HTTP `429` and gRPC `RESOURCE_EXHAUSTED` wire contract,
- reference traffic accounting and acceptance tests.

## 2. Decision Summary

1. **Two-phase architecture**:
   - **Phase 1 (default)**: **Local per-sidecar** enforcement in the receiver (destination) sidecar, using a pure GCRA / token-bucket limiter inside `crates/mimic-core`. There is **no Valkey call** on the request hot path and **zero upstream calls** on a local refusal.
   - **Phase 2 (opt-in)**: **Distributed / global** quotas coordinated by the controller through periodic lease grants backed by Valkey. Sidecars still enforce leases locally in memory and never block a request on a Valkey round-trip.
2. **Bounded quota keys**: A quota key is a fixed tuple `(namespace, service, route_template, business_key)`. Business keys come strictly from an explicit **allowlist** of non-secret headers (or future verified JWT claims) and are bounded in memory; overflow maps to a shared `other` bucket (or fails closed when configured).
3. **Explicit failure semantics**: Invalid configuration is rejected at the CRD / controller boundary. At runtime, each rule declares its failure mode for missing keys, controller disconnect, and state-table saturation.
4. **Deterministic refusal contract**: Refused HTTP requests return `429 Too Many Requests` with an integer `Retry-After` header and a static bounded body. Refused gRPC requests return `RESOURCE_EXHAUSTED`. No upstream connection or retry is made for a locally refused request.
5. **No secrets in telemetry**: Business key values are never emitted as raw Prometheus metric labels or logs when unapproved. Metrics count admitted and refused requests by bounded labels (`service`, `rule`, `priority`, `result`, `reason`).

## 3. Non-Goals

- Replacing an external API gateway or WAF for public internet DDoS mitigation.
- Billing-grade, strongly consistent global counters across multi-region clusters.
- Per-request synchronous calls to Valkey or the controller on the hot path.
- Distributed tracing (mimic emits structured JSON logs and Prometheus metrics only).
- Adding secrets, bearer tokens, cookies, or raw authorization headers as quota keys.

## 4. Quota Key Model

Each quota rule defines how requests are grouped into buckets:

| Dimension | Source | Bounds | Notes |
|---|---|---|---|
| `namespace` | Destination Service namespace | Valid DNS-1123 label (<= 63 bytes) | Always scoped by the receiver Service |
| `service` | Destination Service name | Valid DNS-1123 label (<= 63 bytes) | Matches `MimicConfig` target conventions |
| `route_template` | Normalized route template from mesh routing | Max 128 bytes; unmatched routes map to `other` | Never raw paths with IDs |
| `business_key` | Optional allowlisted non-secret header (e.g. `x-tenant-id`, `x-plan`) | Max 64 bytes; ASCII printable without control chars | Rejected if name matches built-in secret rules or `spec.discovery.redact` |

### Cardinality Limits

- Each sidecar holds at most `MAX_BUCKETS_PER_RULE` active entries (proposed default: `1024`, hard cap: `4096`) and at most `MAX_TOTAL_BUCKETS` across all rules (proposed default: `8192`).
- Buckets use bounded LRU eviction of idle entries (`idle_ttl = 2 * window`).
- When the table is full and no idle entry can be evicted:
  - `overflow: bucket_other` (default): route new keys into a shared `other` bucket with the rule's limit (prevents unbounded memory growth and prevents memory-exhaustion bypasses of an existing key).
  - `overflow: fail_closed`: refuse new unknown keys with `429` (`reason: quota_table_full`).
- Raw `business_key` values MUST NOT appear in Prometheus metric labels. Logs emit a truncated hash or `"present"`/`"missing"` only when needed for debugging.

## 5. Time Windows and Burst Handling

Phase 1 uses the **Generic Cell Rate Algorithm (GCRA)** — mathematically equivalent to a token bucket — implemented as pure Rust in `crates/mimic-core`:

- **No I/O, no wall clock**: callers pass `now_nanos: u64` (monotonic clock in `mimic-sidecar`, deterministic fake clock in tests).
- **Integer arithmetic only**: no floating-point drift.
  - `rate`: admitted requests per `window` (`u32`, `1..=1_000_000`).
  - `window`: duration in seconds (`1..=86_400`, e.g. `1s`, `60s`, `3600s`).
  - `emission_interval_ns = (window_ns + rate - 1) / rate` (or exact scaled `u128` nanosecond division using `ceil`).
  - `burst`: maximum instantaneous requests allowed above steady pace (`u32`, `1..=100_000`, default `rate` or explicit smaller value).
  - `delay_variation_tolerance_ns = emission_interval_ns * burst`.
- **Single integer state per bucket**: stores `tat_ns: u128` (theoretical arrival time) and `last_seen_ns: u64`. Memory overhead is under 48 bytes per bucket plus key bytes.
- **Retry-After calculation**: on refusal (`new_tat > now + tolerance`), wait duration is `ceil((tat - now - tolerance) / 1_000_000_000)`, clamped to at least `1` second for HTTP `Retry-After` (integer seconds).

### Alternative Rejected: Fixed-Window Counter

Fixed-window counters allow a 2x boundary spike (full limit at `t = 59.9s` and full limit at `t = 60.1s`). GCRA enforces smooth steady rate with an explicit, bounded `burst` parameter and O(1) memory per key.

## 6. Local vs Global Enforcement

| Aspect | Phase 1: Local per-sidecar (default) | Phase 2: Distributed / global (opt-in) |
|---|---|---|
| Enforcement point | Destination sidecar in memory | Destination sidecar using leased local allowances |
| Hot-path dependency | None (pure in-memory check) | None (background async lease sync only) |
| Effective cluster limit | `limit * ready_replicas` | Approximately `global_limit` within lease window |
| Latency overhead | Sub-microsecond (in-process lock/shard) | Same on hot path; lease renewal off hot path |
| Valkey outage impact | None | Reverts to configured `onControllerDisconnect` policy |
| Implementation scope | First milestone after ADR approval | Separate milestone after Phase 1 metrics are proven |

### Phase 2 Lease Design (Future Scope)

- Sidecars request token batches (`lease_size`) from the controller over the existing authenticated sidecar API (no direct Valkey access from sidecars).
- The controller atomically debits a Valkey key (`INCRBY` / Lua script with `PX` TTL) and returns the granted batch plus remaining TTL.
- If the controller is unreachable when a lease expires, each sidecar applies `onControllerDisconnect`:
  - `local_fallback`: divide the rule limit by last known replica count (minimum `1`), never exceed local safety cap.
  - `fail_open`: admit traffic while logging a single warning per streak and incrementing `mimic_mesh_quota_requests_total{result="bypass",reason="controller_disconnect"}`.
  - `fail_closed`: refuse requests with `429` (`reason: quota_unavailable`).

## 7. Failure Behavior Matrix

| Failure condition | Default behavior | Allowed override | Reason label |
|---|---|---|---|
| Invalid CRD / config at admission | Rejected by CRD CEL / controller validation | None (never silently accepted) | `invalid_config` |
| Invalid header value on an already-synced sidecar | Refuse key extraction, keep last valid config | None | `invalid_rule` |
| Missing business key header on request | `missingKey: default_bucket` (uses `_missing` key) | `missingKey: bypass` or `missingKey: reject` | `missing_key` |
| Business key matches secret redaction rules | Rejected at config time; never extracted at runtime | None | `forbidden_key` |
| Bucket table full (all entries active) | `overflow: bucket_other` | `overflow: fail_closed` | `quota_table_full` |
| Controller disconnected (Phase 1 local) | Continue enforcing last received rules | None | N/A |
| Controller disconnected (Phase 2 global) | `onControllerDisconnect: local_fallback` | `fail_open` or `fail_closed` | `controller_disconnect` |
| Clock jump backward (monotonic prevents this) | No-op (`saturating_sub`) | None | N/A |

## 8. Priority Classes and Shedding Order

Each rule may classify requests into one of three ordered priority classes (default: `normal`):

1. `critical` (highest): health-independent control or checkout flows. Protected by a reserved share (or higher burst threshold).
2. `normal` (default): standard user traffic.
3. `bulk` (lowest): background jobs, exports, batch syncs. Shed first under contention.

When a shared service-level quota reaches utilization threshold (e.g., `80%` for `bulk`, `95%` for `normal`), lower-priority requests are refused before higher-priority requests. Priority is derived from an allowlisted rule match (route template or non-secret header), never from untrusted free-form client headers claiming `critical` without rule authorization.

## 9. HTTP `429` and gRPC `RESOURCE_EXHAUSTED` Contract

### Upstream Isolation Guarantee

When the sidecar refuses a request due to a quota limit:

- **Zero upstream connections** are opened.
- **Zero upstream bytes** are sent.
- **Zero automatic retries** are triggered (neither caller-side nor receiver-side).
- Admission completes immediately in the sidecar and records the refusal in metrics and access logs.

### HTTP Response

- Status: `429 Too Many Requests`
- Headers:
  - `Content-Type: text/plain; charset=utf-8`
  - `Retry-After: <integer seconds >= 1>`
  - `Cache-Control: no-store`
  - `X-Mimic-Quota-Reason: <bounded static token>` (e.g. `rate_exceeded`, `quota_table_full`, `priority_shed`)
- Body: static bounded string (`rate limit exceeded\n`). **Never** echoes request headers, paths, or business key values.

### gRPC Response

- Status code: `RESOURCE_EXHAUSTED` (`8`).
- Trailers: `grpc-status: 8`, `grpc-message: rate limit exceeded` (static ASCII).
- HTTP/2 headers returned immediately without forwarding to the upstream app.

## 10. Reference Traffic Scenario and Accounting

### Reference Scenario

Consider a service `payments` with one replica in Phase 1 (local enforcement) and a rule:

- `quota_key`: `(namespace="shop", service="payments", route_template="POST /v1/charges", business_key="x-tenant-id")`
- `rate = 10`, `window = 1s`, `burst = 5`, `priority = normal`, `overflow = bucket_other`

Suppose tenant `tenant-a` sends **20 concurrent requests** at `t = 0s` while the bucket is empty:

- **Admitted**: `5` requests (initial `burst = 5`). Wait queue is zero; all `5` reach the upstream app.
- **Refused**: `15` requests return `429 Too Many Requests` with `Retry-After: 1` (or exact ceiling seconds).
- **Upstream calls observed**: exactly `5`. Zero of the `15` refused requests reach the upstream app.
- **Accounting invariant**: `admitted (5) + refused (15) == total_evaluated (20)`.
- At `t = 0.1s` (one emission interval `100ms` later), `1` more request for `tenant-a` is admitted.

### Proposed Telemetry

Metrics (registered in `mimic-sidecar`, bounded labels only):

- `mimic_mesh_quota_requests_total{service, rule, priority, result, reason}`
  - `result`: `admitted` | `refused` | `bypass`
  - `reason`: `ok` | `rate_exceeded` | `priority_shed` | `quota_table_full` | `missing_key` | `controller_disconnect`
- `mimic_mesh_quota_active_buckets{service}` (gauge bounded by `MAX_TOTAL_BUCKETS`).
- `mimic_mesh_quota_table_evictions_total{service}` (counter).

Structured access log fields on refusal (no secret or raw business key):

- `quota_rule`, `quota_result="refused"`, `quota_reason`, `quota_retry_after_s`.

## 11. Security and Abuse Considerations

- **Secret leakage**: Quota key header allowlists MUST pass the same secret-exclusion checks as `spec.mock.matchHeaders` (built-in secret patterns plus `spec.discovery.redact`).
- **Cardinality / memory DoS**: An attacker sending random `x-tenant-id` values cannot allocate unbounded memory because bucket tables are hard-capped and evict LRU entries / fold overflow into `other`.
- **Priority spoofing**: Clients cannot self-promote to `critical` unless an operator-defined rule matches an authenticated/allowlisted attribute.
- **Reflection / echoing**: Static `429` body and bounded static reason header prevent header injection and secret reflection.
- **Safe defaults**: Quotas are **opt-in** per Service via `MimicConfig`; existing deployments without quota rules have zero behavior or memory impact.
- **Rule evaluation order**: Quotas run **after** authentication/authorization rules (`MimicAccessPolicy`) and **before** upstream connection establishment or retries.

## 12. Proposed Acceptance Criteria (`QTA-01`..`QTA-08`)

These criteria are **proposals** to add to `docs/SPEC.md` §12 when implementation begins:

| ID | Level | Criterion |
|---|---|---|
| `QTA-01` | **U** | Pure GCRA limiter in `mimic-core` uses integer nanoseconds and fake clock input; admits exactly `burst` requests at `t = 0`, refuses request `burst + 1`, and admits one more after `ceil(window / rate)`. |
| `QTA-02` | **U** | Quota key builder accepts allowlisted non-secret headers, rejects built-in and `spec.discovery.redact` secret names, bounds key length to 64 bytes, and folds overflow into `other` or returns `quota_table_full` when `fail_closed`. |
| `QTA-03` | **U** | Priority shedding refuses `bulk` and `normal` traffic at configured utilization thresholds while still admitting `critical` requests within the reserved allowance. |
| `QTA-04` | **U** | HTTP `Retry-After` is always an integer `>= 1`; `429` body is static and never echoes request headers or key values. gRPC refusal returns `RESOURCE_EXHAUSTED` (`8`). |
| `QTA-05` | **I** | In the reference scenario (20 concurrent requests, `rate=10/s`, `burst=5`), the sidecar admits `5`, refuses `15` with `429` and `Retry-After`, records `admitted=5` and `refused=15`, and the mock upstream receives **exactly 5** requests (zero upstream calls on local refusal). |
| `QTA-06` | **I** | An attacker sending 10,000 distinct `x-tenant-id` values keeps sidecar bucket count `<= MAX_TOTAL_BUCKETS` and never panics or exceeds memory limits. |
| `QTA-07` | **I** | No raw `business_key` value appears in Prometheus `/metrics` output or structured JSON logs. |
| `QTA-08` | **C/E** | CRD schema validates bounds (`rate`, `window`, `burst`, header allowlist pattern), rejects secret header names or negative values, and Phase 1 continues enforcing last known rules when the controller disconnects. |

## 13. Next Steps After Approval

1. Confirm `MimicConfig` CRD field names and default bounds (`MAX_BUCKETS_PER_RULE`, `MAX_TOTAL_BUCKETS`).
2. Add `QTA-01`..`QTA-08` to `docs/SPEC.md` §12 before writing code.
3. Implement Phase 1 (pure `mimic-core::mesh::quota` + receiver sidecar enforcement + metrics + unit/integration tests).
4. Evaluate real-world metrics before starting Phase 2 (controller/Valkey lease distribution).
