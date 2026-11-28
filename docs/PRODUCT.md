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

## The service mesh

The mesh exists to make mimic safe in production. It lets mimic run in a production cluster with no
effect on the traffic, and route the calls of a workload to its mocks. Each mesh feature must serve
this purpose. A mesh feature that is only useful as a general service mesh is not in scope now.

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

1. **The SRE journey.** Run the full journey on a demo application:
   1. install mimic;
   2. discover the application in production (mode `none`, then `discovery`);
   3. read its APIs and its external services in the UI;
   4. export the OpenAPI description;
   5. mock the external services.

   Each gap becomes an issue.
2. **gRPC field names** from server reflection (#462).
3. **Autoscaling on the admission contract** with KEDA (#455), to merge from 2026-11-30, when
   its pinned KEDA release leaves the cooldown.
4. **The GatewayClass and Gateway reconciler** (#456), to finish. The gateway data plane (#457, #458)
   is parked.

## Next

- **Multiple environments.** A dev environment reuses the discovery and the mocks of production.
  A team can then test against the real behaviour of production dependencies, with no access to
  them.

## Later (roadmap, not scheduled)

- Many clusters and many clouds in one mesh.
- SaaS, serverless and black-box infrastructure between our services, as members of the mesh.
- A security guard on the traffic the mesh sees. A first version with deterministic pattern rules is
  in #581. The Laya model was measured and is not usable on CPU (#580).

## How we work

- The spec comes first, then the tests, then the code (`CLAUDE.md`).
- Small pull requests to `main`. No stacked branches.
- A weekly status issue gives the goal, what is done, what is next, what is blocked, and the
  decisions that the maintainer must make.
