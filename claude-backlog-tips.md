# Mimic — CTO Improvement Backlog for Coding Agents

**Repository:** <https://github.com/Thaliph/mock-server>  
**Product:** Mimic  
**Review baseline:** 28 November 2026  
**Purpose:** Turn the project vision into an actionable engineering, product, documentation, security and operations improvement programme.

> **Important context for every agent:** Mimic is a side project created to solve a real need in the maintainer's enterprise. The long-term service mesh is intentional. Mocking is not meant to remain a standalone mock-server feature bolted onto a proxy: **mocking should be a first-class capability and asset of the mesh**. The goal is not to build a generic Istio replacement. The goal is an opinionated mesh whose distinctive capability is to observe, capture, version and serve realistic dependency mocks as part of normal traffic routing.

This document is a backlog and set of design constraints, not permission to implement every idea immediately. Start with an evidence-based audit, identify existing work, and implement small, reviewable increments. Do not duplicate existing controls or documentation merely because they appear below.

---

## 0. Executive direction

### 0.1 Product thesis

Mimic should help platform engineers and SREs understand, control and test workload-to-workload and workload-to-dependency traffic without requiring application-code changes.

The core product loop is:

1. **Observe** workload traffic and discover services, APIs and dependencies.
2. **Capture** representative interactions under explicit data-governance rules.
3. **Curate** captured interactions into reusable, immutable mock assets.
4. **Route** traffic through the mesh to either live services or mock assets.
5. **Validate** behavior with deterministic integration tests, isolated load tests and controlled fault scenarios.
6. **Operate** the same policies and assets consistently across environments.

The mesh is the common execution and policy layer for these actions. It is not a separate roadmap whose features can grow without strengthening this loop.

### 0.2 Architectural principle

Treat a mock as a **virtual mesh destination backed by a versioned interaction asset**, rather than simply a special branch inside an egress proxy.

The intended conceptual model is:

```text
Workload
  └── Mesh policy / route
        ├── Live service destination(s)
        └── Mock destination
              └── Mock asset (immutable version)
                    ├── request match rules
                    ├── recorded response variants
                    ├── latency / timing data
                    ├── redaction metadata
                    ├── provenance and capture metadata
                    └── compatibility information
```

This is a target domain model, not a prescription to add a new CRD immediately. First determine which concepts need independent lifecycle, ownership, permissions and versioning. Avoid adding Kubernetes resources where a field or reference on an existing resource is sufficient.

### 0.3 Product guardrails

Every proposed feature must satisfy at least one of these objectives:

- Makes traffic observation or dependency discovery safer or more useful.
- Makes mock assets more faithful, reproducible, portable or governable.
- Makes routing between live and mocked destinations safer and more understandable.
- Improves workload isolation, testing or load-testing outcomes.
- Makes the mesh materially easier to deploy, secure, troubleshoot or operate.

Do not implement generic service-mesh features merely to match Istio/Linkerd feature lists. Each feature needs a concrete Mimic user journey and a measurable acceptance criterion.

---

## 1. What is already strong — preserve it

The repository already has several good foundations. Agents must preserve these unless a specific ADR explains why a change is needed:

- **Spec-first development:** `docs/SPEC.md` is declared the behavioral source of truth; acceptance criteria have stable IDs and tests are written before implementation.
- **Separation of pure logic and I/O:** `mimic-core` is kept free of Tokio, I/O and clocks; process plumbing belongs in `mimic-runtime`.
- **Deterministic output:** ordered collections are used where serialized output must be stable.
- **Rust quality gates:** formatting, Clippy with warnings denied, workspace tests and a pinned toolchain.
- **Kubernetes end-to-end testing:** Helm/kind validation and load-test workflows are part of CI.
- **Fuzzing:** HTTP framing and discovery-related components already have fuzz targets and corpus handling.
- **Supply-chain/security checks:** pinned GitHub Actions, dependency checks, secret scanning, container/config scanning, and signed release artifacts are present.
- **Operational primitives:** health/readiness endpoints, structured logs, Prometheus metrics, graceful shutdown, resource bounds and a Helm chart are already specified.
- **Mesh design discipline:** the mesh design document discusses goals/non-goals, failure modes, performance budgets and security notes.

Do not create parallel policies, scripts or documents for things that are already implemented. Improve the existing source of truth and add tests proving it remains true.

---

## 2. Priority model

Use these priorities when creating issues and planning work:

| Priority | Meaning | Rule |
|---|---|---|
| **P0 — Trust and safety** | A defect could expose sensitive data, break workload traffic, silently call a real dependency during mock mode, or make upgrades unsafe. | Fix or explicitly document before production use. |
| **P1 — Product correctness** | A user cannot reliably complete the observe → capture → mock → route → validate workflow. | Fix before broadening feature scope. |
| **P2 — Operability and maintainability** | Deployment, debugging, upgrades, performance or contributor workflow is unnecessarily difficult. | Address incrementally. |
| **P3 — Expansion** | New protocols, multi-cluster, advanced policies or broader platform capabilities. | Only after P0/P1 contracts are proven. |

Every issue must include:

- User/problem statement.
- Why the change belongs in Mimic.
- Scope and explicit non-goals.
- Relevant spec section and acceptance-criterion IDs.
- Security and failure-mode implications.
- Test plan, including the test level.
- Documentation and migration impact.
- Performance/resource impact, where applicable.
- Rollback or feature-disable strategy.

---

# 3. Product and domain-model improvements

## P0/P1 — Clarify the relationship between mesh, capture and mocking

### 3.1 Define the traffic state model precisely

The current product has `none`, `discovery` and `mock` modes, while mesh behavior is independently enabled/disabled. Preserve the useful separation, but ask the architect to validate whether the current public model makes the independent dimensions obvious to users.

Document and test these as distinct concerns:

- **Proxy/mesh participation:** whether a workload participates in mesh routing and traffic policy.
- **Observation/capture:** whether traffic is observed and whether interaction data is retained.
- **Mock selection:** whether a destination resolves to a live endpoint or a mock asset.
- **Policy execution:** routing, retries, timeouts, circuit breaking, mirroring, admission and fault behavior.

Do not silently overload one mode flag with multiple responsibilities. If the current three-mode model remains the best UX, document its state machine and the independent mesh kill switches clearly.

**Acceptance criteria:**

- One normative state-transition table exists.
- Every combination that is supported or rejected is documented.
- Mode changes have defined propagation time, restart behavior and failure behavior.
- A controller outage or sidecar restart cannot silently change a workload from mock to live traffic.
- Tests cover concurrent resources requesting different modes and all precedence rules.

### 3.2 Make mock assets first-class domain objects

Ask the architect to define the lifecycle of a mock asset before adding more mock features.

At minimum, specify:

- **Capture/session:** when, where and from which workload/version the interactions were observed.
- **Recording set:** raw or normalized interaction samples after redaction and validation.
- **Mock asset:** curated, immutable, versioned and deployable test data derived from one or more recording sets.
- **Mock destination:** the logical destination identity to which the mesh routes requests.
- **Mock policy:** which callers, routes, methods, headers or environments use the asset.
- **Mock execution result:** hit, miss, ambiguous match, invalid request, synthetic failure or configured passthrough.

A recording should not automatically become a production-usable mock without validation. Treat capture and publication as distinct actions, even if the first version automates them.

**Acceptance criteria:**

- Assets have stable IDs and immutable versions or content hashes.
- Provenance identifies source workload, capture period, software version and redaction policy version without storing unnecessary personal data.
- An asset can be promoted between environments without recapturing production traffic.
- Users can identify which asset/version served a mocked request without exposing request/response secrets in logs.
- An asset can be revoked or deleted according to retention and access policy.

### 3.3 Define mock matching and miss semantics

Do not let matching fallback behavior accidentally create convincing but incorrect tests.

Specify:

- Exact matching and canonicalization rules.
- Which headers, query parameters and body fields participate in matching.
- How volatile values, redacted values and typed placeholders are handled.
- Match precedence when multiple examples qualify.
- Deterministic selection when multiple response variants exist.
- Whether repeated requests rotate, sample, or select a stable response.
- How recorded latency is represented: fixed value, empirical distribution, percentile, or bounded sample.
- Whether response headers, status, trailers and gRPC metadata are replayed.
- How request-body and response-body limits affect replay fidelity.

**Default safety rule:** a mock miss must not silently reach a real external dependency. The default should be an explicit, observable synthetic failure (for example a documented 503/mock-miss response). Live passthrough must be an explicit, narrowly scoped policy with a conspicuous status/metric and a clear security warning.

Avoid “most common status code” or any fallback that can conceal a mismatch unless the user deliberately selects that strategy and the UI clearly labels it as approximate.

**Acceptance criteria:**

- Mock hit/miss/ambiguous/invalid/passthrough outcomes are distinct in metrics and access logs.
- Strict mock mode has an automated test proving zero network connection to the real destination on a miss.
- Matching is deterministic for the same asset version and request.
- Match behavior is documented with examples and edge cases.

### 3.4 Define stateful simulation as a deliberate extension

Stateless record/replay is useful but cannot model workflows such as create → read → update → delete.

Do not immediately build a full simulator. First document the gap and define extension points for:

- Scenario/session identity.
- Correlation IDs and extracted resource identifiers.
- Ordered interactions or state transitions.
- Stateful response templates.
- Reset/isolation boundaries between test runs.

Ship stateful behavior only when the enterprise use case proves the need and the model can remain deterministic under parallel load.

### 3.5 Define the mesh feature boundary

The mesh should be opinionated and deliberately smaller than a general-purpose service mesh.

For every feature, identify the Mimic-specific value:

- Service discovery and endpoint selection should make mock/live routing possible and reliable.
- Retries and outlier detection should protect the caller from transport-level failures without creating retry storms.
- Timeouts and circuit breakers should be consistent with mock policy semantics.
- Mirroring should have explicit recording/privacy behavior and must not accidentally duplicate side effects.
- Fault injection should have deterministic scope, activation windows and obvious telemetry.
- Admission control should expose a clear contract and avoid creating unsafe scaling loops.
- Gateway support should exist only if it strengthens the product's workload/dependency workflow.

For every mesh capability, specify whether it applies to live traffic, mocked traffic, mirrored traffic, synthetic failures and load-test traffic. Avoid relying on implicit exceptions.

---

# 4. Architecture and design patterns

## P1 — Make the hot path and control plane boundaries explicit

### 4.1 Keep the data plane independent from the control plane

The sidecar must continue serving traffic from its last valid local state if the controller is temporarily unavailable, within documented freshness limits.

Target principles:

- The request hot path must not require a synchronous controller call.
- Configuration and mesh views are fetched/pushed asynchronously and applied atomically.
- A sidecar validates a complete snapshot before replacing the active snapshot.
- Each snapshot has a version, creation/fetch time and validation status.
- Stale-state behavior is explicit and observable.
- Controller restarts must not cause every sidecar to reconnect simultaneously; use jitter and bounded backoff.
- Configuration distribution must be bounded by payload size, update rate and number of watchers.

**Acceptance criteria:**

- No controller or Valkey round trip is required for an individual proxied request.
- A malformed update cannot partially overwrite active configuration.
- Last-known-good configuration behavior is tested during controller and store outages.
- Stale view age and rejected update count are observable.

### 4.2 Keep domain logic in pure, testable modules

Preserve `mimic-core` as a pure logic boundary. Consider explicit modules for:

- `mesh_model`: workload, service and destination identities.
- `routing`: route evaluation and backend choice.
- `mock_model`: asset metadata and version model.
- `matching`: request normalization and deterministic matching.
- `replay`: response/latency decision logic.
- `policy`: retries, timeouts, breaker and fault policy decisions.
- `redaction`: deterministic transformations and typed placeholders.

This is a conceptual split, not a requirement to create a crate/module for each row. Split only when it reduces coupling or makes testing clearer.

### 4.3 Use declarative desired state with reconciliation

For Kubernetes-managed state:

- Define desired state in CRDs or existing config resources.
- Define observed state in controller status with explicit conditions.
- Make reconciliation idempotent.
- Use `metadata.generation` and `status.observedGeneration` where relevant.
- Report conditions such as `Accepted`, `Programmed`, `Ready`, `Degraded` and `Stale` with stable reason codes.
- Never report `Ready` merely because an object parsed; report whether it has been applied by the relevant data plane.
- Avoid writing status on every reconcile if nothing changed.

Do not create a CRD for each internal object. Add a CRD only when an object needs an independent Kubernetes lifecycle, RBAC boundary, ownership, validation or GitOps workflow.

### 4.4 Define stable identity and naming

Avoid using pod IPs, transient endpoint addresses or display names as durable asset identity.

Define canonical identities for:

- Cluster.
- Namespace.
- Workload/deployment and workload revision.
- Service and logical destination.
- Mock asset and version.
- Capture run.
- Route/policy.

Document how identity behaves when a Deployment is renamed, recreated, rolled out or moved between namespaces/clusters.

### 4.5 Bound all resource use

Every network-facing or user-controlled collection needs explicit limits:

- Maximum request and response bytes buffered.
- Maximum header count and size.
- Maximum active connections and streams.
- Maximum in-flight captures and replay lookups.
- Maximum mock asset size and number of variants.
- Maximum endpoints, routes, policies and watch connections.
- Maximum queued writes and pending controller reports.
- Maximum retries, retry budget and retry duration.
- Maximum mirror fan-out.
- Maximum per-workload and per-namespace storage.

Use backpressure or a documented rejection behavior when a limit is reached. Never silently grow an unbounded queue or buffer.

### 4.6 Make cancellation and async behavior safe

For Rust async code, require:

- Cancellation-safe connection/request handling.
- Explicit deadlines for upstream connects, reads, writes and control-plane calls.
- No lock held across `.await` unless justified and documented.
- No blocking filesystem/CPU-heavy work on Tokio executor threads.
- Bounded channels and semaphores for concurrency.
- Explicit shutdown/drain behavior.
- Error types that preserve operation context without leaking secrets.
- No panic on malformed external input; validate and return a typed error.

Use `unsafe` only through a separately reviewed, documented exception. The workspace currently forbids unsafe code; preserve that default.

---

# 5. Security, privacy and enterprise controls

## P0 — Treat Mimic as a privileged security boundary

Mimic observes application traffic and can terminate TLS. It must be treated as security-sensitive infrastructure, not as a harmless test helper.

### 5.1 Create a maintained threat model

Create `docs/security/THREAT_MODEL.md` using STRIDE or an equivalent structured method.

Cover at least:

- Malicious or compromised application workload.
- Malicious namespace user creating/changing Mimic CRDs, Services or HTTPRoutes.
- Compromised sidecar or init container.
- Compromised controller/webhook.
- Compromised Valkey or object store.
- Malicious or malformed HTTP/gRPC client and upstream server.
- Poisoned or oversized captured request/response.
- Unauthorized access to the controller UI/API.
- Cross-namespace and cross-tenant information disclosure.
- CA/private-key theft, misuse or stale trust bundles.
- Supply-chain compromise of images, Helm chart, dependencies or CI actions.
- Denial of service through connections, streams, payloads, watchers, retries, mirrors or reconciliation loops.

For each threat, record asset, attacker capability, impact, current mitigation, residual risk, detection and proposed treatment.

### 5.2 Define data classification and capture policy

Create a data inventory that identifies every place captured material can exist:

- Sidecar memory and local temporary state.
- Controller memory.
- Valkey keys and persistence files.
- Logs and metrics.
- UI/API responses and exports.
- Backups and support bundles.
- Future object/blob storage, if introduced.

Define categories such as:

- Public metadata.
- Operational metadata.
- Confidential request/response content.
- Secrets and credentials (must not be retained).
- Personal data / regulated data (disabled or explicitly governed by policy).

Define default collection behavior, per-namespace opt-in, per-destination exclusions, retention, deletion, backup retention and access authorization.

**Acceptance criteria:**

- The default configuration does not capture content unless the user explicitly enables the relevant mode.
- Sensitive values are redacted before leaving the sidecar and redacted again at the controller boundary.
- Redaction rules are versioned and idempotent.
- A redaction-policy change has a clear migration/reprocessing story for existing recordings.
- A user can delete a capture/asset and understand whether copies remain in persistence or backups.

### 5.3 Strengthen redaction beyond field-name matching

Field-name rules are necessary but insufficient. Add a layered approach:

1. Known credential patterns and sensitive header names.
2. User-configurable field/path deny lists.
3. Typed placeholder replacement that preserves schema/format where possible.
4. Configurable body-capture exclusions by destination, route, content type and size.
5. Optional deterministic hash/tokenization for values that need correlation but should not be retained in plaintext.
6. Canary-based regression tests with synthetic secrets and personal-data patterns.
7. Clear warning that arbitrary personal data cannot be reliably identified by generic redaction.

Do not claim GDPR, PCI DSS or other compliance merely because a redactor exists. Provide controls and evidence that customers can use in their own compliance programme.

### 5.4 Define encryption and key lifecycle

Document and implement, as appropriate:

- TLS for controller, sidecar, store and UI/API communication.
- Encryption at rest for persistent recordings and backups, using Kubernetes/cloud storage capabilities or application-level encryption where needed.
- CA seed/private-key access restricted to the minimum identity.
- CA rotation and trust-bundle overlap behavior.
- Certificate expiry monitoring and renewal failure handling.
- Secret rotation for Valkey and controller credentials.
- No secret values in logs, error messages, metric labels, traces or crash artifacts.

### 5.5 Add authorization boundaries

Define the authorization model before adding more UI or APIs.

At minimum, consider roles for:

- Platform administrator.
- Namespace/workload operator.
- Capture/recording viewer.
- Mock asset publisher.
- Mock asset consumer.
- Load-test operator.
- Read-only auditor.

Specify which user/service account can:

- Inject a workload.
- Change a workload mode.
- Read discovered APIs.
- Read or export recordings.
- Publish/modify/delete mock assets.
- Route workloads to assets.
- Configure cross-namespace routes or references.
- Start load tests or set admission contracts.

The controller UI/API must not rely solely on obscurity, port-forward access or namespace naming as an authorization boundary.

### 5.6 Audit high-impact operations

Create structured audit events for mode changes, mock publication, asset promotion/deletion, route changes, policy changes, load-test starts, data exports and authorization failures.

Audit events should include actor identity, resource identity, action, result, timestamp and correlation ID, but never captured payloads or secrets.

### 5.7 Review Kubernetes privileges continuously

For every container and controller permission:

- Document why it is required.
- Scope RBAC to the narrowest resources and verbs.
- Disable service-account token automount where not needed.
- Use projected, audience-bound tokens where service authentication is needed.
- Keep privileged capabilities in the smallest init container possible.
- Run regular containers non-root, read-only-root-filesystem where feasible, with seccomp and dropped capabilities.
- Define NetworkPolicies for controller, sidecar admin ports, Valkey and metrics.
- Validate behavior under Pod Security Admission restricted/baseline profiles and document required exceptions.

### 5.8 Publish security limitations honestly

Document unsupported or partially supported cases such as certificate pinning, upstream mTLS, unsupported TLS versions, non-HTTP protocols, QUIC/HTTP/3 behavior and any bypass paths.

A bypass is a product behavior and potential security boundary. It must be observable and testable, not just a log line.

---

# 6. Reliability and failure behavior

## P0 — No silent mode changes and no surprising real traffic

### 6.1 Publish a failure-mode matrix

Maintain one matrix for the sidecar, controller, webhook, store and mock path.

Include at least:

| Failure | Required design decision |
|---|---|
| Sidecar process exits | Does redirected workload traffic fail, bypass or recover? Define per mode and explain any node-level dependency. |
| Sidecar restarts | Preserve last-known mode and last-known valid policy; never interpret missing state as permission to call live dependencies. |
| Controller unavailable | Continue using last-known-good state with bounded staleness and clear metrics. |
| Valkey unavailable | Define which control-plane features degrade; mesh traffic should not unexpectedly depend on the store for each request. |
| Webhook unavailable | Define pod admission failure policy, scope, timeout and operational bypass. |
| Invalid config update | Keep last-known-good config; expose a rejected condition and reason. |
| Mock asset missing/corrupt | Strict mock failure; no silent live fallback. |
| Mock match missing | Explicit synthetic response by default; optional audited passthrough only. |
| Stale service endpoints | Avoid dialing stale pod IPs beyond the documented bound; use a safe fallback or explicit error. |
| No ready endpoints | Return a documented response and metric. |
| Store full / quota exceeded | Reject new capture with visible signal; do not corrupt or evict arbitrary data silently. |
| Node drain / pod termination | Bound drain time, preserve correctness and make incomplete upload visible. |
| CA rotation failure | Do not silently disable TLS verification or widen trust. |

For each row, specify: detection, user-visible symptom, traffic impact, recovery, metric/log, runbook, and test.

### 6.2 Clarify fail-open versus fail-closed semantics

Do not choose one global behavior and assume it is correct for every mode.

- **Live/none mode:** decide whether availability of the proxy is mandatory and what bypass options are technically safe. If fail-open requires a node agent or another privileged component, document its cost rather than pretending the current architecture can provide it.
- **Discovery mode:** decide whether capture failure should degrade to byte-for-byte forwarding. Prefer losing telemetry over breaking business traffic when this can be done without violating the network interception model.
- **Mock mode:** fail closed on missing/corrupt mock data by default. A real network call must require explicit policy.
- **Security-sensitive destinations:** never silently bypass TLS validation or redaction.

Add a simple, tested operational kill switch and a documented rollback procedure. Verify that rollback removes interception rules safely and does not leave a pod in a half-configured state.

### 6.3 Make recording delivery reliable without depending on pod termination timing

The README currently warns that an injected application must exit on `SIGTERM` for its sidecar to ship the final discovery report within the remaining grace period. Treat this as a user-visible reliability constraint.

Improve the design so correctness does not depend on the app leaving enough termination grace period for the sidecar:

- Ship bounded batches continuously, not only at process exit.
- Acknowledge accepted reports.
- Make report ingestion idempotent.
- Persist pending state locally only if the durability and storage boundary are clear.
- Define backpressure and drop policy when the controller is unavailable.
- Keep termination flush best-effort and bounded.
- Expose last successful upload, pending bytes, dropped reports and upload failures.

Avoid an unbounded local queue or writing sensitive unredacted data to an unexpected disk location.

### 6.4 Test control-plane failure and recovery

Automate tests for:

- Controller restart during traffic.
- Valkey restart and data restore.
- Webhook rolling upgrade.
- Sidecar restart while workload remains alive.
- Pod termination under load.
- Node drain and rescheduling.
- Network partition and DNS failure.
- Stale/invalid mesh view.
- Mock asset update during active traffic.
- Certificate rotation during active connections.

Test both steady state and recovery convergence.

### 6.5 Treat upgrades and CRD changes as production operations

Document:

- Supported upgrade paths.
- CRD conversion/versioning rules.
- Backward compatibility of config and stored assets.
- Helm rollback limitations.
- Controller/sidecar version skew behavior.
- Image/chart digest verification.
- Backup and restore of store data and encryption keys.
- Recovery from interrupted upgrade.

Never rely on an undocumented assumption that all sidecars restart simultaneously with the controller.

---

# 7. Mesh design improvements

## P1 — Make mesh policy predictable and interoperable

### 7.1 Adopt Gateway API deliberately

Where Gateway API is used, document exactly which resources, channels and versions are supported. Keep the compatibility matrix current.

For every supported route feature, define:

- Accepted/rejected conditions.
- Field precedence.
- Cross-namespace reference rules.
- Behavior when CRDs are absent or upgraded.
- Whether the policy applies to live and/or mocked traffic.
- Whether unsupported fields cause rejection or partial programming.

Do not silently ignore unsupported route fields if users could infer that the policy is active. Surface status conditions and warnings.

### 7.2 Specify route precedence and policy composition

Define deterministic precedence between:

- Workload defaults.
- Service-level rules.
- Destination-specific mock selection.
- HTTPRoute rules.
- Mimic-specific policy/CRD fields.
- Namespace or cluster defaults.

Document conflict resolution and reject ambiguous configurations where practical.

### 7.3 Protect retries from amplification

For retries, specify:

- Which failures are retryable (transport failure versus application status).
- Maximum attempts and total retry deadline.
- Retry budget relative to original traffic.
- Backoff and jitter.
- Idempotency requirements and safe methods.
- Per-route and per-workload limits.
- Metrics for original requests versus attempts.

Never retry non-idempotent operations automatically unless the policy explicitly accepts the risk. Ensure mirrors and retries cannot multiply traffic without a bound.

### 7.4 Define load balancing behavior

Document algorithm, connection-pool behavior, slow start, endpoint ejection and recovery. Ensure the algorithm behaves predictably with low traffic and few endpoints.

Test:

- One endpoint.
- Two endpoints.
- Uneven endpoint readiness.
- Endpoint churn and IP reuse.
- Slow and refusing endpoints.
- Long-lived connections.
- Large endpoint sets.

### 7.5 Make circuit-breaker and outlier behavior understandable

Expose current state, thresholds, ejection duration, half-open/probe behavior and recovery conditions. Distinguish:

- Connection-level errors.
- Timeouts.
- Explicit upstream 5xx responses.
- Synthetic Mimic failures.
- Mock misses.

Do not feed synthetic mock failures into live-service outlier detection unless deliberately specified.

### 7.6 Make mirroring safe

Mirroring can duplicate non-idempotent actions and leak payloads to shadow destinations.

Require:

- Explicit mirror opt-in.
- Bounded fan-out and concurrency.
- Clear timeout and drop behavior.
- No impact on primary response latency beyond a measured bound.
- Clear rules on whether mirrored requests are captured or excluded.
- Redaction applied before any mirror destination receives data, where required by policy.
- Metrics separating primary and mirrored traffic.

### 7.7 Model workload identity honestly

IP-based endpoint identity is not equivalent to authenticated workload identity. Document the current limits, including what happens when an IP is reused before endpoint updates converge.

Do not claim zero-trust mesh or service-to-service authorization until workload identity and authentication are actually enforced. Consider service-account identity and mTLS as a future, separately scoped security milestone, not an incidental feature.

### 7.8 Keep mesh kill switches independent and testable

Provide:

- Cluster-level mesh disable.
- Workload-level mesh disable.
- Mock disable or forced-live behavior, with explicit confirmation and audit where it can cause real external calls.
- Discovery/capture disable.

Each switch must have documented propagation bounds, status and rollback behavior.

---

# 8. Storage, data lifecycle and scaling

## P1 — Make captured data a managed product asset

### 8.1 Define the storage contract

Valkey is currently used for shared discovery/recording state and has persistence/resource choices in the Helm chart. Review whether all content belongs in a key-value store as the product grows.

Evaluate a split if needed:

- Valkey for hot metadata, coordination, lookup indexes and short-lived state.
- Durable object storage for larger immutable recording/mock bundles.
- A relational database only if transactional ownership, query needs or audit workflows justify it.

Do not add PostgreSQL, S3 or another dependency just because it is common. Write an ADR comparing operational cost, persistence, consistency, backup, query model and side-project maintenance burden.

### 8.2 Define lifecycle and quotas

Every capture and asset should have:

- Owner/namespace.
- Creation time and source.
- Retention class/expiry.
- Size and interaction-count limits.
- Status and validation results.
- Version and content digest.
- Deletion state.

Enforce quotas at namespace/workload level and provide clear feedback when limits are reached.

### 8.3 Separate mutable capture from immutable published asset

A capture can still be in progress and incomplete. A published asset should be stable for reproducible tests.

Define atomic publication:

1. Validate capture completeness.
2. Apply/verify redaction.
3. Normalize and index interactions.
4. Compute content digest.
5. Publish immutable asset version.
6. Update references/policies atomically.

Never partially publish an asset that sidecars may read while it is being built.

### 8.4 Add backup/restore and disaster-recovery evidence

Document what must be backed up together: data, metadata, encryption keys, CA material and configuration. Define RPO/RTO targets appropriate to an alpha side project and validate actual restore, not only backup creation.

### 8.5 Protect against unbounded cardinality

Metrics and indexes must not use arbitrary URLs, request IDs, user IDs, pod IDs or payload values as labels. Keep detailed identifiers in access logs or a controlled query interface, not metric labels.

---

# 9. Performance and capacity engineering

## P1/P2 — Turn performance claims into reproducible evidence

The mesh design already has performance budgets and a benchmark harness. Preserve this practice and make results reproducible across releases.

### 9.1 Standard benchmark profiles

Define a small reference matrix:

- Direct application baseline.
- Sidecar pass-through (`none`).
- Discovery/capture.
- Mock replay.
- Mesh-routed live traffic.
- Retry/outlier/breaker enabled.
- Admission contract enabled.
- HTTP/1.1, HTTP/2 and supported gRPC cases.
- Small, medium and bounded-large request/response bodies.
- Short and long-lived connections.
- Low, normal and saturation load.

Track at least throughput, p50/p95/p99 latency, CPU, RSS, allocations where practical, open connections, queue depth, network bytes and error rate.

### 9.2 Make benchmark results comparable

Each published result must state:

- Machine/runner CPU and memory.
- Kubernetes/kind version.
- Rust/toolchain and build profile.
- Sidecar/controller/chart version.
- Request shape and payload size.
- Offered load and duration.
- Warm-up and sample method.
- Backend latency.
- Number of pods and endpoints.

Store machine-readable results and summarize regressions in release notes.

### 9.3 Define budgets by mode and feature

A single global “low overhead” claim is not useful. Define a budget for each mode and identify which component consumes it.

Fail a feature issue when it exceeds the agreed budget unless the product owner explicitly accepts the trade-off and the documentation/ADR records why.

### 9.4 Add saturation and memory-pressure tests

Test full buffers, full Valkey, slow controller, slow upstream, connection storms, large headers, large bodies, slow readers, slow writers, many endpoints and frequent config updates.

The expected outcome must be bounded degradation, not process OOM or cluster instability.

---

# 10. Observability and troubleshooting

## P1 — Make every important state visible without leaking payloads

### 10.1 Standardize metrics

Keep metric names, units and labels consistent. Suggested groups:

- `mimic_proxy_*`: connection and request behavior.
- `mimic_discovery_*`: capture attempts, accepted/rejected/dropped reports.
- `mimic_mock_*`: hits, misses, ambiguous matches, passthroughs, lookup latency and asset version state.
- `mimic_mesh_*`: routing, endpoint freshness, retries, ejections, breaker state, mirrors, route programming.
- `mimic_control_plane_*`: reconciliation, watch lag, config publication and API/webhook health.
- `mimic_storage_*`: bytes, quota, persistence, write failures and retention/deletion.
- `mimic_load_test_*`: offered load, response latency, throughput and errors.

Use low-cardinality labels such as outcome, protocol, mode and bounded reason code. Do not place raw path, host, user ID, request ID or asset content into labels.

### 10.2 Add end-to-end correlation

Provide a request/capture correlation identifier that connects sidecar access logs, controller ingestion and mock lookup diagnostics. It must not be a metric label and must not contain customer data.

OpenTelemetry traces can be considered later, but do not add trace infrastructure until the required value and privacy implications are clear. The current product can remain logs-and-metrics-first if that is an explicit product decision.

### 10.3 Define error taxonomy

Create stable reason codes for:

- Connection refused/reset/timeout.
- No route/no endpoint.
- Stale endpoint/view.
- Retry exhausted/budget exhausted.
- Circuit open/endpoint ejected.
- Mock hit/miss/ambiguous/invalid asset.
- Capture rejected/limited/redaction failure.
- Store unavailable/full.
- Config rejected/stale.
- Policy conflict/unsupported field.

Each reason needs a user-friendly explanation, a metric value and troubleshooting guidance.

### 10.4 Improve diagnostics without exposing captured traffic

Provide a read-only diagnostic view that can answer:

- Is this workload injected?
- Which sidecar version is running?
- Which mode and mesh policy are active?
- How old is the current view/config?
- Which route/backend/mock asset would be selected?
- Why was a request rejected or sent to a particular destination?
- Is a mock asset ready and compatible?
- Are there pending reports or quota errors?

Do not show raw bodies by default. Access to sensitive captured data must be separately authorized and audited.

### 10.5 Make status actionable

Use stable status conditions and reason codes. Avoid a single `Ready=false` that forces operators to inspect logs to discover the cause.

---

# 11. Kubernetes, Helm and infrastructure practices

## P1 — Make installation safe, predictable and GitOps-friendly

### 11.1 Maintain an explicit compatibility matrix

Document supported versions of:

- Kubernetes.
- Helm.
- Gateway API CRDs and channels.
- Valkey.
- Prometheus Operator integration (if enabled).
- Supported Linux kernel/iptables backends.
- Container runtime/distribution assumptions.

Test the minimum supported and one current supported version. Do not increase minimum Kubernetes version without a clear product reason and migration notice.

### 11.2 Provide development and production Helm profiles

Keep default values safe for local evaluation. Provide a documented production overlay with:

- Multiple controller replicas.
- Pod anti-affinity/topology spread and PDBs where appropriate.
- Resource requests/limits based on benchmarks.
- Persistent storage and backup guidance.
- NetworkPolicies.
- Explicit security contexts.
- Pod Security Admission guidance.
- Existing Secret support and rotation instructions.
- Metrics/scrape configuration.
- Ingress/UI exposure disabled or secured by default.
- Image digest pinning and signature verification.

Do not call a values file “production-ready” unless it has been exercised in a realistic cluster and its assumptions are documented.

### 11.3 Harden the admission webhook

The webhook is critical because it can affect pod creation. Specify and test:

- Failure policy and timeout.
- Replica availability and disruption behavior.
- Certificate creation, renewal and rotation.
- Scope/namespace selectors and a safe opt-out.
- Webhook behavior during controller upgrades.
- API server connectivity and failure modes.
- Whether injection is idempotent and safe under repeated admission.
- How to recover if the webhook blocks workload rollout.

Maintain an explicit “emergency disable injection” runbook.

### 11.4 Validate chart behavior under GitOps

Test `helm template`, install, upgrade, rollback and uninstall. Validate behavior under Argo CD/Flux-style repeated renders, existing Secrets, externally managed CRDs, pre-existing metrics APIs and pre-existing NetworkPolicies.

Do not rely on Helm `lookup` behavior without documenting how it behaves in offline rendering and GitOps reconciliation.

### 11.5 Make container images reproducible and minimal

Preserve distroless/non-root images, digest pinning and signed artifacts. Also:

- Produce an SBOM for each release image.
- Publish provenance/attestation linking image digest to source commit and workflow.
- Scan base images and Rust dependencies continuously.
- Keep build and runtime stages separate.
- Ensure no compiler, package manager or debug utility is present in production images unless justified.
- Document how a user verifies image and chart signatures.

### 11.6 Document NetworkPolicy and port requirements

Provide a clear traffic matrix showing source, destination, port, protocol and reason for every required flow. Include controller, sidecar admin/API, Valkey, metrics, DNS, Kubernetes API, Gateway API and optional integrations.

### 11.7 Test cluster upgrades and node operations

Include at least one E2E scenario for a node drain, pod reschedule, controller rolling restart and Helm upgrade while injected workloads are present.

---

# 12. Testing strategy

## P0/P1 — Test behavior, not just implementation details

The current test-first approach is good. Extend it with a consistent testing pyramid and a product-level acceptance journey.

### 12.1 Unit and property tests

Use unit/property tests for:

- Request normalization and match precedence.
- Route selection and policy precedence.
- Retry budgets and backoff calculations.
- Circuit-breaker state transitions.
- Redaction idempotence and placeholder correctness.
- Asset digest/version invariants.
- Snapshot validation and atomic replacement.
- State-machine transition legality.

### 12.2 Protocol and contract tests

Maintain explicit fixtures for:

- HTTP/1.1 framing, chunking, keep-alive and malformed requests.
- HTTP/2 framing, streams, flow control and resets.
- Supported gRPC unary/server-streaming behavior.
- TLS interception and trust-bundle behavior.
- Upstream mTLS, pinned certificates and unsupported TLS paths (assert the documented bypass/failure behavior).
- IPv4 and IPv6.
- Large and malformed headers/bodies.
- Compression and content types.

### 12.3 Mock-fidelity tests

Build a reusable test suite with realistic dependency workflows:

- GET/POST/PUT/PATCH/DELETE.
- Query/header/body matching.
- Redacted and volatile fields.
- Multiple response variants.
- Repeated requests.
- No-match and ambiguous-match behavior.
- Errors, timeouts and latency replay.
- State-dependent workflows.
- Binary payload behavior.
- gRPC metadata/status/trailers where supported.
- Strict mode with proof that no real upstream request occurs.

### 12.4 Kubernetes E2E scenarios

Keep kind as the fast cluster-level check, but make the core user journey executable from a clean cluster:

1. Install chart.
2. Deploy sample workload and dependency.
3. Inject workload.
4. Discover inbound API and outbound dependency.
5. Inspect generated API and dependency information.
6. Capture interactions.
7. Validate/publish mock asset.
8. Configure mesh route to mock asset.
9. Run workload against mock.
10. Run a load test.
11. Verify no real dependency traffic in strict mock mode.
12. Disable/remove Mimic and confirm recovery.

### 12.5 Chaos/fault tests

Inject failure into controller, Valkey, sidecar, DNS, upstream service, storage, webhook and node. Test slow responses, dropped connections, process kill, OOM simulation, full storage and certificate expiry/rotation.

### 12.6 Security regression tests

Use canary secrets and personal-data fixtures. Verify they do not appear in:

- Valkey values.
- Logs.
- Metrics.
- UI/API diagnostic responses.
- Test artifacts.
- Crash artifacts.

Test unauthorized namespace and cross-namespace access. Test malformed CRDs, HTTPRoutes and captured inputs.

### 12.7 Compatibility tests

Use a documented matrix for minimum/current Kubernetes, supported Gateway API version, IPv4/IPv6, supported application image families and common HTTP clients. Clearly mark untested combinations.

### 12.8 Mutation testing as an optional quality signal

For critical pure logic (matching, redaction, route precedence and mode state), consider mutation testing to identify tests that pass despite meaningful logic changes. Keep it bounded; do not make a costly new CI stage a requirement until it proves useful.

---

# 13. Documentation improvements

## P1 — Make documentation task-oriented and consistent

The repository already has `README.md`, `docs/PRODUCT.md`, a large normative `docs/SPEC.md`, design notes and a wiki. Improve discoverability and prevent drift rather than creating duplicate documentation.

### 13.1 Recommended documentation structure

```text
docs/
  PRODUCT.md                    # Product thesis, personas, scope, non-goals, roadmap
  ARCHITECTURE.md               # Top-level architecture and component boundaries
  SPEC.md                       # Index/source of truth or a concise entry point to normative specs
  WRITING.md
  adr/
    0001-*.md
    0002-*.md
  architecture/
    data-plane.md
    control-plane.md
    mock-asset-lifecycle.md
    traffic-state-machine.md
    security-boundaries.md
  specs/
    proxy-and-protocols.md
    discovery-and-capture.md
    mock-assets-and-replay.md
    mesh-routing-and-policies.md
    load-testing.md
    api-and-crd-compatibility.md
  security/
    THREAT_MODEL.md
    DATA_CLASSIFICATION.md
    SECURITY_CONTROLS.md
  operations/
    install.md
    upgrade-and-rollback.md
    backup-and-restore.md
    production-checklist.md
    troubleshooting.md
    failure-modes.md
    capacity-planning.md
    incident-response.md
  testing/
    test-strategy.md
    benchmark-methodology.md
    compatibility-matrix.md
  examples/
    quickstart/
    sample-apps/
    mock-assets/
```

Do not mechanically split the current specification without a migration plan. If `SPEC.md` remains the single normative file, keep it as the source of truth and use the proposed files for explanatory material. If it is split, define a normative-spec index and rules to prevent contradictory copies.

### 13.2 README should answer five questions quickly

The first screen should explain:

1. What Mimic does.
2. Who it is for.
3. The observe → capture → publish mock → route → test workflow.
4. Current project status and limitations.
5. How to try the smallest end-to-end example.

Include one architecture diagram and one short demo. Make alpha limitations and Kubernetes prerequisites visible before installation instructions.

### 13.3 Add a complete quickstart

A quickstart should work from a clean local kind cluster and finish with an observable successful mock request. It should not require the reader to infer undocumented steps.

Include:

- Prerequisites and resource requirements.
- Install.
- Deploy sample app and dependency.
- Enable injection.
- Discover and inspect.
- Record traffic.
- Publish/use a mock asset.
- Switch the route.
- Run a test and prove the real dependency was not called.
- Cleanup and uninstall.

### 13.4 Add an architecture overview

Include:

- C4 context/container diagrams.
- Sequence diagrams for live pass-through, discovery, mock hit, mock miss and mesh route.
- Control-plane state flow.
- Config update/last-known-good flow.
- Sidecar startup, shutdown and failure flow.
- Data lifecycle diagram from capture to deletion.
- Trust boundaries and certificates.

Generate or validate diagrams where feasible so they do not drift from implementation.

### 13.5 Maintain ADRs

Create an ADR for major choices, including:

- Why a sidecar/transparent proxy is used.
- Why/how TLS interception is implemented.
- Why the mesh is intentionally scoped.
- How mocks are represented in the mesh model.
- Why Valkey is used and its storage boundaries.
- Why Gateway API is integrated and which resources are supported.
- Why certain protocols/modes are unsupported.
- Fail-open/fail-closed decisions.
- Whether multi-cluster is a near-term or non-goal.

Each ADR should record context, decision, alternatives, consequences, status and date.

### 13.6 Add operator runbooks

At minimum:

- Controller unavailable.
- Webhook blocks pod creation.
- Sidecar crashes or consumes too much CPU/memory.
- Workload has unexpected connection failures.
- Mock mode calls a real destination (security incident).
- Mock misses unexpectedly.
- Valkey full/unavailable/data corruption.
- Certificate expiry or trust failure.
- Helm upgrade rollback.
- Remove Mimic from a namespace/workload.
- Delete captured data and verify deletion.

### 13.7 Publish a compatibility and limitations page

Be explicit about:

- Supported Kubernetes and Helm versions.
- Supported HTTP/gRPC features.
- Unsupported streaming/protocol behavior.
- TLS interception limitations.
- DNS and UDP behavior.
- Stateful mock limitations.
- Storage limitations.
- Sidecar overhead and measured limits.
- Security and privacy assumptions.

### 13.8 Keep documentation synchronized

Choose one authoritative location per fact. Add a CI check for broken links, stale generated examples and version mismatch between chart, images, README and release notes. The project-status summary should be generated or checked against the release/roadmap source rather than edited independently in several places.

---

# 14. Developer experience and maintainability

## P2 — Reduce maintainer load; do not create process theatre

### 14.1 Keep agent work small and reviewable

- One issue per coherent feature or fix.
- One PR per issue, or a short stack only when dependency order requires it.
- Avoid large “cleanup” PRs mixed with behavior changes.
- Keep generated code and source clearly separated.
- Include migration, test and docs changes in the same PR where they are required for correctness.
- Require an explicit reviewer summary of behavior changes and risk.

### 14.2 Strengthen repository contribution guidance

Ensure the repository has concise and accurate:

- `CONTRIBUTING.md`.
- `CODE_OF_CONDUCT.md` (if accepting community contributions).
- Issue templates for bug, feature, security and support request.
- Pull request template with behavior/security/performance/doc checklist.
- `CODEOWNERS` or an explicit review ownership policy.
- Support policy for alpha releases.
- Release and deprecation policy.

For a side project, the support promise should be realistic. It is better to state “best effort; latest alpha only” than imply enterprise support that one maintainer cannot provide.

### 14.3 Document local development

Provide a single developer command path for formatting, lint, unit tests, kind E2E, load E2E, fuzz target and chart validation. Document required tools and common failures. Keep setup automation small and reproducible.

### 14.4 Use dependency governance proportionately

Continue pinned dependencies/actions and vulnerability checks. Add a lightweight dependency review process for:

- New runtime dependency.
- New Kubernetes/controller-runtime dependency.
- New cryptographic/TLS dependency.
- New parser/protocol implementation.
- New storage dependency.

Record why a dependency is needed, maintenance activity, license, transitive risk and replacement cost. Avoid introducing a framework for a narrow use case without an ADR.

### 14.5 Establish a practical release policy

Define what alpha, beta and stable mean for Mimic:

- Feature completeness and known limitations.
- Compatibility guarantees.
- Supported upgrade paths.
- Security issue response expectations.
- Required test and benchmark evidence.
- Required documentation and release notes.

Do not use a stable-looking version number until the supported contracts are actually stable.

---

# 15. Enterprise use-case validation

## P1 — Prove the project solves the maintainer's actual need

Do not optimize only for technical elegance. Maintain a small set of real enterprise scenarios using synthetic or approved test data.

Create 3–5 representative scenarios, for example:

1. A stateless service calling two HTTP providers.
2. A service using an internal Kubernetes Service and an external SaaS API.
3. A service with an API that is undocumented or partially documented.
4. A workload that must be load-tested without calling a rate-limited provider.
5. A multi-step dependency workflow that exposes the limits of stateless replay.

For each scenario, record:

- Current process without Mimic.
- Time/effort and operational pain.
- Expected Mimic workflow.
- What must be automated.
- What still requires manual curation.
- Success metric.
- Failure consequence.
- Whether the need is frequent enough to justify the feature.

Possible success metrics:

- Time to discover/document a dependency.
- Time to prepare a deterministic integration environment.
- Percentage of observed traffic represented in a validated mock asset.
- Percentage of test requests served by mocks.
- Number of unintended live calls during strict mock runs (target: zero).
- Added p50/p99 latency and CPU/memory overhead.
- Time to diagnose a broken route or missing mock.
- Time to deploy and roll back Mimic.

Do not confuse “feature works in a demo” with “feature saves time in the enterprise workflow.”

---

# 16. Suggested execution roadmap

This sequence is deliberately conservative for a side project. Reprioritize based on actual enterprise incidents and user feedback.

## Phase 0 — Agent audit and gap analysis

**Deliverables:**

- Current implementation map for all sections in this document.
- Evidence links to source, tests, spec and docs.
- List of existing controls that already satisfy each recommendation.
- P0/P1 gaps ranked by user impact and likelihood.
- Proposed issues with acceptance criteria.

**Do not:** refactor the repository or add features during the audit.

## Phase 1 — Trustworthy mock/mesh contract (P0)

1. Specify traffic state machine and precedence.
2. Specify mock asset lifecycle and version semantics.
3. Specify strict mock miss behavior and prove no accidental live traffic.
4. Publish failure-mode matrix and rollback procedure.
5. Create threat model and captured-data inventory.
6. Validate redaction, retention and authorization boundaries.

**Exit gate:** A reviewer can explain exactly when traffic is live, captured or mocked, what happens on every relevant failure, and where sensitive data can exist.

## Phase 2 — End-to-end user journey (P1)

1. Build/maintain one realistic sample application and dependency.
2. Automate clean-cluster observe → capture → publish → route-to-mock → load-test journey.
3. Add UI/API diagnostics for mock status, asset version and match result.
4. Add a strict-mock proof that the upstream receives zero calls.
5. Improve quickstart and operator runbooks from actual test experience.

**Exit gate:** A new engineer can run the end-to-end workflow without maintainer assistance.

## Phase 3 — Reliability and performance proof (P1)

1. Exercise controller/store/webhook/sidecar failures.
2. Improve report shipping and termination behavior.
3. Validate stale-state and recovery semantics.
4. Expand benchmark matrix and store machine-readable results.
5. Test saturation, resource bounds and upgrade/rollback.

**Exit gate:** The system's failure behavior and overhead are measured, documented and repeatable.

## Phase 4 — Enterprise operational readiness (P1/P2)

1. Add production Helm profile and NetworkPolicy/port matrix.
2. Validate RBAC and Pod Security requirements.
3. Test backup/restore and secret/certificate rotation.
4. Publish support/compatibility policy.
5. Add actionable diagnostics and audited operations.

**Exit gate:** Platform/SRE teams can deploy, observe, upgrade, troubleshoot and remove Mimic using documentation alone.

## Phase 5 — Deliberate expansion (P2/P3)

Only after phases 1–4:

- Stateful mock scenarios.
- More gRPC streaming semantics.
- Additional protocol support.
- Multi-environment asset promotion.
- Multi-cluster operation.
- Stronger workload identity/mTLS and authorization.
- Gateway data plane or additional Gateway API resources.
- Advanced anomaly/security analytics.

Each expansion requires a problem statement from a real user, a maintenance-cost estimate and an explicit non-goal list.

---

# 17. Agent work protocol

All coding agents must follow this protocol.

## 17.1 Before changing code

1. Read `CLAUDE.md`, `docs/PRODUCT.md`, the relevant `docs/SPEC.md` sections, relevant design docs and existing tests.
2. Search for existing implementation before proposing a new abstraction.
3. State the user problem and the expected behavior change.
4. Identify impacted components, CRDs, API fields, storage schemas and chart values.
5. Identify security, failure, compatibility and performance implications.
6. Propose acceptance criteria with stable IDs.
7. Identify docs and migration changes.

## 17.2 While changing code

- Implement one coherent issue at a time.
- Preserve the pure-core boundary.
- Keep the data plane independent from control-plane availability wherever specified.
- Bound memory, CPU, connections, queues and payload sizes.
- Use typed errors and stable reason codes.
- Do not log request/response bodies, secrets or high-cardinality personal data.
- Do not use panic for malformed external input.
- Keep behavior deterministic where reproducibility matters.
- Do not add a dependency without explaining why.
- Do not silently change a default, CRD field, route precedence or failure mode.
- Do not make a mock miss fall through to a real destination unless the explicit policy says so.
- Do not claim a protocol or security guarantee that tests do not prove.

## 17.3 Before marking work complete

The PR description must include:

- What changed and why.
- Relevant acceptance criteria.
- Tests added and exact commands/results.
- Security review notes.
- Failure-mode changes.
- Performance/resource impact.
- Documentation updated.
- Upgrade/rollback or migration impact.
- Known limitations and follow-up issues.

Run the repository's existing required checks from `CLAUDE.md`. For chart, image, workflow or cluster changes, run the relevant existing chart/security/E2E checks. Do not weaken CI gates to make a PR green without an explicit decision and replacement control.

## 17.4 Agent roles

Use existing specialist agents where practical:

- **Architect:** domain model, boundaries, trade-offs and ADRs.
- **Spec writer:** normative behavior and acceptance criteria.
- **Rust developer:** implementation and unit/property tests.
- **Ops engineer:** Helm, Kubernetes, observability and runbooks.
- **Security auditor:** threat model, data handling, RBAC and attack surface.
- **Code critic/reviewer:** complexity, maintainability, consistency and regression review.
- **CI triage:** pipeline failures and test reliability.

The same agent should not be the sole author and reviewer of a security-sensitive or traffic-path change.

---

# 18. Definition of done for the product

Mimic should not be considered ready for production use merely because its features compile or a demo works.

A production candidate must demonstrate all of the following for the declared supported environment:

- [ ] The user journey is documented and reproducible from a clean cluster.
- [ ] Traffic states and policy precedence are unambiguous.
- [ ] Strict mock mode never contacts a real dependency on a miss.
- [ ] Mock assets are versioned, validated, governed and portable.
- [ ] Data classification, redaction, access and retention are documented and tested.
- [ ] The threat model has been reviewed and residual risks are accepted.
- [ ] Failure-mode behavior is tested for sidecar, controller, webhook and store outages.
- [ ] Upgrade, rollback, restore and uninstall procedures are tested.
- [ ] Resource limits and performance budgets are measured under representative traffic.
- [ ] Metrics and logs explain mock and routing decisions without exposing payloads.
- [ ] Supported Kubernetes/protocol/Gateway API versions are explicit.
- [ ] Security artifacts are verifiable and release provenance is available.
- [ ] Known limitations are visible to operators before adoption.
- [ ] The maintainer's support promise matches the project's actual maintenance capacity.

---

# 19. Explicit non-goals unless new evidence changes the strategy

To protect the project from scope creep, assume these are not goals for the immediate roadmap:

- Replacing every capability of Istio, Linkerd or Envoy.
- Implementing a general-purpose L7/L4 gateway for every protocol.
- Supporting all Kubernetes versions and distributions.
- Automatically anonymizing arbitrary personal data with perfect accuracy.
- Treating captured traffic as a complete API contract without validation.
- Claiming full environment simulation from stateless response replay.
- Adding multi-cluster before single-cluster recovery and asset promotion are proven.
- Adding mTLS/zero-trust claims before workload identity and authorization are implemented and tested.
- Adding a database or message broker without a demonstrated storage/scale requirement.
- Adding AI/ML traffic analysis before deterministic capture, governance and explainability are mature.

These are not necessarily “never” features. They require a new problem statement and a deliberate decision.

---

# 20. Reference documents to read before implementation

- Repository: <https://github.com/Thaliph/mock-server>
- Product goal and roadmap: <https://github.com/Thaliph/mock-server/blob/main/docs/PRODUCT.md>
- Normative specification: <https://github.com/Thaliph/mock-server/blob/main/docs/SPEC.md>
- Mesh design: <https://github.com/Thaliph/mock-server/blob/main/docs/design/mimic-mesh.md>
- Agent/developer instructions: <https://github.com/Thaliph/mock-server/blob/main/CLAUDE.md>
- Security policy: <https://github.com/Thaliph/mock-server/blob/main/SECURITY.md>
- CI workflow: <https://github.com/Thaliph/mock-server/blob/main/.github/workflows/ci.yml>
- Helm defaults: <https://github.com/Thaliph/mock-server/blob/main/deploy/helm/mimic/values.yaml>

External reference projects and specifications to evaluate rather than copy blindly:

- Kubernetes Gateway API: <https://gateway-api.sigs.k8s.io/>
- OpenTelemetry: <https://opentelemetry.io/docs/>
- Envoy documentation: <https://www.envoyproxy.io/docs/envoy/latest/>
- WireMock: <https://wiremock.org/docs/>
- MockServer: <https://www.mock-server.com/mock_server/getting_started.html>
- CNCF project lifecycle: <https://contribute.cncf.io/projects/lifecycle/>

---

## Final instruction to agents

**Do not turn this backlog into a large rewrite.** First produce a gap analysis that distinguishes existing strengths from actual gaps. Then propose the smallest high-value issues in priority order. Protect the core vision: Mimic is an opinionated service mesh in which mock assets are first-class destinations and policies. The objective is not maximum feature count; it is a trustworthy, understandable and useful workflow that an enterprise SRE or platform engineer can operate safely.
