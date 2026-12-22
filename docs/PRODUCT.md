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
4. Do these things in production, with no change to the application and no impact on its traffic.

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

## What is delivered

| Area | Delivered | Where |
|---|---|---|
| Injection, proxy, TLS interception | F0–F3 | §4, §5 |
| Discovery of inbound APIs, merge, OpenAPI and UI | F4–F6, F15 | §6, §7 |
| Recording of external calls, shared per deployment | F7–F9 | §6.1, §7.7 |
| Mock mode and load tests | F10, F11 | §7.8, §8 |
| Typed placeholders for redacted values | F13 | §6 |
| gRPC framing, redaction, recording and mock | F14 | §6.2–§6.4 |
| Mesh: mode `none`, view, load balancing, retries, routes, timeouts, mirrors, outlier detection, breaker, faults, admission contract and signals | M0–M5 (except #455) | §7.9 |

Last release: `v0.2.0-alpha.3` (2026-11-12). The next release comes after the review of the SRE
journey (below).

## Now

1. **Trust the mock and mesh contract (gap analysis first).** Compare what is built with the
   maintainer's backlog of 2026-11-28 (#598): the traffic state model, the mock asset lifecycle, the
   behaviour on a mock miss, the failure modes, the threat model and the data inventory. Each real
   gap becomes a small issue.
2. **The SRE journey.** Run the full journey on a demo application:
   1. install mimic;
   2. discover the application in production (mode `none`, then `discovery`);
   3. read its APIs and its external services in the UI;
   4. export the OpenAPI description;
   5. mock the external services, and prove that the real dependency is not called.

   Each gap becomes an issue.
3. **gRPC field names** from server reflection (#462).
4. **Autoscaling on the admission contract** with KEDA (#455), to merge after its pinned KEDA
   release leaves the cooldown.
5. **The GatewayClass and Gateway reconciler** (#456), to finish. The gateway data plane (#457, #458)
   is parked.

## Next

- **Multiple environments.** A dev environment reuses the discovery and the mocks of production.
  A team can then test against the real behaviour of production dependencies, with no access to
  them.

## Later (roadmap, not scheduled)

In this order, unless the maintainer changes it:

1. VM integration: the sidecar on virtual machines (#586). Planned on 2026-12-17: design
   `docs/design/vm-integration.md`, criteria §12.50 of the spec.
2. A local mode with docker-compose for developers (#585). Required for the next project of the
   maintainer. Planned on 2026-12-22: design `docs/design/docker-compose.md`, criteria §12.52 of
   the spec.
3. Many clusters and many clouds in one mesh.
4. SaaS, serverless and black-box infrastructure between our services, as members of the mesh.
5. A security guard on the traffic the mesh sees. A first version with deterministic pattern rules
   is in #581. The Laya model was measured and is not usable on CPU (#580).

**Not goals now:** replacing Istio, Linkerd or Envoy; a general gateway for every protocol;
perfect automatic anonymisation of personal data; a full environment simulation from stateless
replay; mTLS or zero-trust claims before workload identity is enforced; a new database or broker
without a measured need.

## How we work

- The spec comes first, then the tests, then the code (`CLAUDE.md`).
- Small pull requests to `main`. No stacked branches.
- A weekly status issue gives the goal, what is done, what is next, what is blocked, and the
  decisions that the maintainer must make.
