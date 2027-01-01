# mimic: product goal, scope and roadmap

This page is the short version of the project. `docs/SPEC.md` gives the full behaviour and the
acceptance criteria. When this page and the spec do not agree, the spec is correct and this page
must be fixed.

## The goal

Many SREs and Kubernetes administrators are responsible for applications that they did not write.
mimic helps them to understand these applications and to operate them safely.

With mimic, an SRE can do these four things:

1. See the APIs that each workload exposes (HTTP and gRPC).
2. See the external services that each workload calls, and how it calls them.
3. Mock those external services, from the recorded calls, for tests and load tests.
4. Enable those capabilities on qualified supported paths, without application-code changes and with measured, bounded live-path overhead. Critical production use requires actual release qualification.

The application code does not change. A sidecar observes the traffic, and the controller merges what
the sidecars see.

## The service mesh, and mocks as mesh destinations

mimic is an opinionated service mesh. Its distinctive capability is to observe, capture, version
and serve realistic dependency mocks as part of normal traffic routing. It is not a replacement for
a general-purpose mesh (Istio, Linkerd).

The product loop is:

1. **Observe** the traffic: discover the workloads, their APIs and their dependencies.
2. **Capture** representative calls, under explicit data rules (redaction, retention).
3. **Curate** the captured calls into reusable, versioned mock assets.
4. **Route** each call through the mesh to a live service or to a mock.
5. **Validate** behaviour with deterministic tests, isolated load tests and controlled faults.
6. **Operate** the same policies and assets in each environment.

The target model: a mock is a **mesh destination backed by a versioned mock asset**. A route sends
a call to live endpoints or to a mock destination. The asset holds the match rules, the recorded
responses, the latencies, the redaction metadata and the provenance. This is a direction, not a
commitment to new CRDs: a field on an existing resource is preferred when it is sufficient.

Every feature must make one of these better: observation and discovery, the fidelity and governance
of mock assets, the safety of routing between live and mock destinations, isolated tests and load
tests, or the deployment and operation of the mesh. A mesh feature that does none of these is out of
scope.

**Safety rules:**

- In mock mode, an HTTP or gRPC call that the mocks do not match must never reach a real
  dependency silently. A miss gives an explicit, observable answer. A live passthrough is an
  explicit, narrow policy. Today, opaque TCP still goes to the real destination, and the spec's
  fallback answer differs from this rule: the gap analysis (#598) lists both.
- A controller outage or a sidecar restart must never change a workload from mock to live.

## Product value and adoption (maintainer direction, January 2027)

Mimic should be a controllable network foundation on which applications can run: incoming and outgoing API discovery, reusable network-native mocks, explicit traffic policies and interoperable telemetry. The platform supplies the mechanism; developer and QA teams supply the scenarios and test intent. The same logical assets and policy model should travel across supported Linux Compose, VM and Kubernetes workflows, with explicit mappings and measured platform coverage, not an identical network or hybrid federation promise.

The first adoption goal is a repeatable isolated dependency test, with demonstrably lower coordination effort and no unauthorized real calls in the protected scope. Future agent-to-agent and tool testing belongs to M8 research. Existing test runners remain user-supplied; native scenario imports and orchestration are exploration, not V1 delivery requirements.

See the [product narrative, customer roles and ROI hypotheses](agents/reviews/operator-review-2027-01-01/product/PRODUCT_POSITIONING.md), [CTO presentation](agents/reviews/operator-review-2027-01-01/product/CTO_PITCH.md) and [demo evidence checklist](agents/reviews/operator-review-2027-01-01/product/CTO_DEMO.md). Illustrative savings and concept art are not measured results; use actual pilot evidence before business claims.

## What is delivered

| Area | Delivered | Where |
|---|---|---|
| Injection, proxy, TLS interception | F0–F3 | §4, §5 |
| Discovery of inbound APIs, merge, OpenAPI and UI | F4–F6, F15 | §6, §7 |
| Recording of external calls, shared per deployment | F7–F9 | §6.1, §7.7 |
| Mock mode and load tests | F10, F11 | §7.8, §8 |
| Typed placeholders for redacted values | F13 | §6 |
| gRPC framing, redaction, recording and mock | F14 | §6.2–§6.4 |
| Mesh: mode `none`, view, load balancing, retries, routes, timeouts, mirrors, outlier detection, breaker, faults, admission contract and signals | M0–M5 | §7.9 |
| Gateway, pinned recordings and several environments | #456–#458, #611, #709 | wiki: Gateway, Multi-environment |
| Virtual machines and Docker Compose | #586, #585 | §7.11, §7.12 |

Last release: `v1.0.0-beta.1.rc.1` (2026-12-24), the first release candidate of the beta (#874).

## Now

1. **The first beta (#874).** Publish and check the release candidate. A failure in real use comes before all other work.
2. **The bug that can make a call real:** #900. One case is still open: the first start of a pod while the controller does
   not answer.
3. **The benchmark** against Istio and Linkerd (#844).

[`docs/agents/project-state.md`](agents/project-state.md) has the full list, with the decisions of the maintainer.

## Next

- The issues with the labels `P1` to `P3`, in bundles.

## The stable v1: a secure mesh

The maintainer decided on 2026-12-24 that the stable v1 has a secure mesh. The beta stops when this work is done, in this
order:

1. Correct the safety bugs. #890 and #865 are corrected. #900 has one open case.
2. Give each application an identity: a short-lived certificate with the name of the application, and automatic rotation.
   The name comes from its Deployment or Rollout, or from a label. mimic does not manage Kubernetes service accounts.
3. Encrypt the traffic between meshed pods (mTLS). First, a mode that accepts cleartext and mTLS. Then, a strict mode.
   Discovery and mock must continue to work.
4. Add authorization policies by identity, then by method and path, with a mode that only reports.
5. Include the calls between namespaces in the mesh by default. Today a workload must declare them.
6. Complete the gateway: HTTP/2 over TLS (#816) and redirects. Both are delivered.
7. Prove that application traces cross mimic (#876). Done, but not with a real Dynatrace: it needs a tenant.
8. Make the format of the custom resources stable. They are `v1alpha1` today. The contract is `docs/SPEC.md` §7.16. The freeze
   waits for the fields of the items 3 to 5.
9. Publish the benchmark (#844), measured again with mTLS.

The design of the items 2 and 3 is [`design/mesh-security.md`](design/mesh-security.md), and their contract is `docs/SPEC.md`
§7.13. The design of the item 4 is [`design/access-rules.md`](design/access-rules.md), and its contract is `docs/SPEC.md` §7.14.
The design of the item 5 is [`design/mesh-namespaces.md`](design/mesh-namespaces.md), and its contract is §7.15.
None of the items 2 to 5 exists today. Until they are delivered, the documentation must say that mimic has no mTLS.

## Refined V1 target (maintainer planning decisions, 2027-01-01)

The [V1 scope addendum](agents/reviews/operator-review-2027-01-01/milestones/V1_SCOPE_ADDENDUM.md) and [M8 correction](agents/reviews/operator-review-2027-01-01/milestones/M8_SCOPE_CORRECTION.md) define the planned final sidecar mesh. Add the secure operator console and production qualification, native opt-in spans, interactive topology, the controlled egress gateway (#877), bounded JWT and Wasm, and deterministic Guard v0 (#581). For Guard v0 the optional sampled classifier is detect-only and conditioned on measured feasibility; #580 remains historical no-go evidence, not proof of production efficacy. Existing released features, SPEC contracts, next-candidate P0 gate and release authority remain unchanged until the relevant reviewed implementation steps.

## Later (M8 exploration only, no scheduled delivery issues)

1. Multicluster and multicloud mesh — next major research goal after the V1 sidecar foundation.
2. Hybrid VM and Docker Compose discovery and possible secure mesh federation. V1 supports their existing separate workflows; cross-world membership is not promised.
3. Ambient dataplane exploration and serverless/black-box workload adapters (sidecar, explicit proxy, or framework integration as supported).
4. Agent-to-agent mesh, protocol discovery and stateful dependency mocking, quality and regression evaluation, safe tool effects, queuing, on-demand sessions, checkpoint/resume and idle lifecycle. Investigate integration boundaries with existing orchestrators rather than making mimic a general-purpose scheduler by default.

See the [future architecture research notebook](agents/reviews/operator-review-2027-01-01/milestones/m8-deferred.md). M8 intentionally has zero implementation issues; these are neither accepted designs nor V1 obligations.

**Not goals now:** replacing Istio, Linkerd or Envoy; a general gateway for every protocol;
perfect automatic anonymisation of personal data; a full environment simulation from stateless
replay; mTLS or zero-trust claims before the mesh enforces workload identity; a new database or broker
without a measured need.

## How we work

- The spec comes first, then the tests, then the code (`AGENTS.md`).
- Small pull requests to `main`. No stacked branches.
- A weekly status issue gives the goal, what is done, what is next, what is blocked, and the
  decisions that the maintainer must make.
