# M8 — Future architecture and explorations

**No open implementation issues are assigned to M8.** This is a research notebook, not a delivery milestone, claim queue, release prerequisite or roadmap commitment. The maintainer promoted Guard v0 #581 into M3 (V1 foundation) and removed historical weekly status #763 from all milestones. The original [64-record baseline](baseline.json) and [13-task approved V1 scope addendum](scope-addendum-v1.json) are immutable history; [reclassification](scope-reclassification-m8.json) defines the current state: 77 records, 68 execution tasks, 7 rollups, 1 maintainer release decision, 1 historical status outside the milestones, **0 M8 tasks**. All future concepts below are out of V1. Do not create GitHub work items, allocate delivery owners, or implement a feature here until its objective and scope are approved.

## 1. Multicluster — intended next major initiative after the sidecar V1

The direction is to preserve one logical service/dependency identity and safely coordinate multiple independently operated clusters/networks. Do not prematurely choose multi-primary, primary-remote, global controller or gateway topology.

Research questions:
- Service discovery/locality: how to discover and version remote endpoints; cluster/namespace/workload identity; name conflicts, DNS, Service/EndpointSlice, reachability across overlapping networks.
- Trust and network: identity/trust domains, CA/signing-root rotation and trust federation, mutual auth, east-west connectivity vs direct paths, explicit network containment and cross-cluster authorization.
- Policy/state: configuration ownership and conflict resolution, cluster-local defaults, remote stale/partial/partitioned views, control-plane failure isolation; locality and failover (zone/region/cloud) with evidence and no unintended real traffic.
- Mock assets: version and destination mapping, allowed capture/import/export and provenance across networks, test isolation and portability; live-vs-mock decision scoped to the calling environment.
- Qualification: partition, asymmetric reachability, reconnect storm, wrong identity, revoked policy, remote endpoint withdrawal, failover/restore, repeated measured resource budgets.

[Istio multicluster deployment models](https://istio.io/latest/docs/ops/deployment/deployment-models/) and [multicluster prerequisites](https://istio.io/latest/docs/setup/install/multicluster/before-you-begin/) are research references, not the chosen Mimic design.

## 2. Hybrid mesh: VM and Docker Compose federation

The V1 VM sidecar and local Compose workflow remain separate supported operation surfaces (see M5); asset portability alone is not mesh membership. The future target is at minimum mutually discoverable workloads/services across Kubernetes, signed Linux VM workloads, and approved Compose projects, then secure bidirectional communication when applicable.

- Registration, discovery and workload identity outside Kubernetes; trusted bootstrap, CA renewal/revoke, unique stable workload names, tenant/network boundaries and explicit proof of reachability.
- Inventory and lifecycle for ephemeral Compose replicas vs long-lived VM services, local controller vs shared/remote discovery, route resolution, DNS, readiness and deregistration.
- Ingress/egress transport and optional gateway across private networks/firewalls, mTLS and policy parity where possible; cold/offline fallback and no unexpected real dependency.
- Start by proving discovery/identity and visibility; then cross-world routing and controlled mock reuse, not an automatic universal federation. [Istio VM architecture](https://istio.io/latest/docs/ops/deployment/vm-architecture/) and [WorkloadEntry](https://istio.io/latest/docs/reference/config/networking/workload-entry/) are examples.

## 3. Ambient dataplane (exploration only)

A node/shared dataplane could reduce per-pod overhead but changes isolation, capture fidelity and workload identity boundaries. Compare it only once sidecar V1 and multicluster goals are understood: L4 shared proxy vs per-namespace/service L7 layer, granular capture/redaction/mock routing, network interception, CNI/operational cost, blast radius, upgrade and rollback. It is not a V1 objective, no implementation selected.

## 4. Serverless (exploration only)

Can ephemeral functions/services participate in discovery, observability and safe dependency mocking when they cannot install persistent sidecars? Evaluate platform-specific native sidecars where supported, explicit outbound gateway/proxy, lightweight application SDK/framework or instrumentation adapter, and broker/edge integration; none is assumed available on every serverless platform. Questions: startup/cold starts, transient identity/credential issuance, egress routing, cancellation and time limits, scale-to-zero, concurrent invocations, telemetry metadata, safe mock forwarding, separation of platform and application. Avoid a compulsory invasive library; choose a concrete supported runtime and test boundary after V1.

## 5. Agent-to-agent mesh, mocking and quality validation — strategic research

This is a distinct future application of Mimic's observe → capture → curate → mock → validate → operate loop. Start research here when the agentic initiative begins, not with a generic agent orchestrator or a production plugin marketplace. It could become a high-value product track in its own right. Guard v0, secure identity, strict mock containment, telemetry and bounded extension contracts from V1 are foundations, not claims that AI protocol security or evaluation already works.

### Discovery and protocol boundaries
- **Agent2Agent (A2A):** agent identity/capability discovery (Agent Cards), task identity/status and versioning, synchronous/streaming/asynchronous interaction, callbacks/poll/reconnect, cancellation, terminal/approval-required events.
- **Model Context Protocol (MCP):** client-server capabilities, tools/resources/prompts and call lifecycle. Keep A2A collaboration distinct from MCP tool invocation; model-provider APIs likewise separate. Investigate transport and version compatibility (JSON-RPC/HTTP/SSE/gRPC only where specified). Do not assume one network connection is an agent session.
- Canonical directed graph: agent/service/tool/model dependency, dynamic session/task instances, ownership, correlation and authorization. Record configured vs observed links, freshness, logical operations and attempts; explicit discovery consent and tenant isolation.

### Lifecycle and capacity
- Which system owns session/task queue vs network proxy? Evaluate an integration with an existing orchestrator/queue first; do not make Mimic a general job scheduler by default.
- On-demand sessions: queue depth/oldest age, bounded admission and concurrency quotas, warm pool vs per-task isolated runtime, scale-to-zero/idle TTL and cancellation, deadlines and lease/heartbeat, checkpoint/resume after worker loss, deduplicated retries/idempotency and dead-letter/recovery.
- Backpressure and fairness per tenant/model, token/time/cost budgets, queue→start, time-to-first-event, completed-task latency, active/idle sessions, cancellation/timed-out tasks, retries and useful completion. Avoid routing a live tool invocation twice or leaking one agent's context to another; distinguish task ID/context from transport identity.
- Explore what service mesh policy can observe or enforce compared to what control-plane/session scheduler must own. Keep secrets/credentials out of tool traces and durable records.

```mermaid
flowchart TD
 A[Agent client] --> B[Authenticated discovery / agent registry]
 A --> C[Agent task interface]
 C --> D[Admission and bounded queue]
 D --> E[Session scheduler / leased isolated worker]
 E --> F[Agent-to-agent or MCP / model dependency]
 F --> G{Live versus test asset policy}
 G -- approved live --> H[Authorized dependency]
 G -- isolated test --> I[Versioned mock / replay fixture]
 E --> J[Heartbeat checkpoint cancel / idle expiry]
 D --> K[Sanitized lifecycle signals]
 E --> K
 F --> K
 I --> L[Quality and regression evaluation]
 K --> L
```

This diagram illustrates possible responsibility boundaries. No registry, protocol interception, queue or worker scheduler is implemented or selected by it.

### Stateful mocking and evaluation
- A versioned agent/mock scenario should capture an approved **interaction contract**, not a raw conversation history: typed task/message/artifact transitions, stream chunk ordering/timing where relevant, tool request/response shapes, explicit side-effect policies and controlled failures. Replay should model state transitions, cancellation, approval-required paths, timeouts, retries and reconnect; exact bytes only when suitable.
- For nondeterministic model/agent responses, distinguish deterministic replay fixture for reproducible regression from quality evaluation: check schema/constraints, chosen tool and authorization, expected outcomes, tool side effects, latency/cost, safety, and agreed semantic eval rubric. Use labeled synthetic fixtures and repeatable sampling; no pass solely because strings match or a model self-reports success.
- Strict test policy blocks real write-capable tools, outbound calls and model spend unless explicitly authorized; synthetic mock receipts and negative controls prove absence of real side effects. Preserve identity, consent, redaction/retention/purge, isolation of histories and prompt-injection defense. Captured prompts/tool outputs and Agent Card descriptions are untrusted and may contain sensitive data; do not re-execute them as instructions.
- Correlate trace/task transitions and metrics in the UI across agents, tools and queues; bounded fields only, no raw conversations, tokens or unbounded task IDs in metrics by default. Explore [OpenTelemetry semantic conventions](https://opentelemetry.io/docs/specs/semconv/) and GenAI signals with privacy boundaries. Build a benchmark and fault/eval harness after protocol semantics and fixtures are agreed.

Protocol references: [A2A specification](https://a2a-protocol.org/dev/specification/), [Task lifecycle](https://a2a-protocol.org/dev/topics/life-of-a-task/), [MCP architecture](https://modelcontextprotocol.io/docs/2026-07-28/learn/architecture). Revalidate current stable protocol versions at the time of research; these are not an ABI promise.

## Entry rule for future work

Keep **zero delivery issues here** until the maintainer selects the next objective. For each later initiative, write a product problem, explicit non-goals, representative users and concrete supported environment; compare design options, threat model, operability/quality and rollout risks; then create a new scoped milestone with single-owner, bounded DoR/DoD issues and durable evidence. M8 remains an exploratory notebook; none of its topics blocks V1. No private discussion or customer architecture is included in this repository.
