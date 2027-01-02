# Mimic — own the network foundation

**Product narrative, maintainer direction, January 2027.** Draft for review, not a release announcement. The technical contract lives in [SPEC](../../../../SPEC.md), the actual release docs and the [approved V1 roadmap](../milestones/README.md). No new delivery issue or commitment is created by this document.

## Why Mimic exists

Applications depend on networks that their operators often cannot fully observe, reproduce or control. A test environment can still depend on a real provider, a developer may need another team to build a bespoke stub, and platform engineers can be accountable for behaviour without owning application source code. This creates coordination delay, duplicated work and ambiguous failure modes.

Mimic makes realistic dependency mocks a network capability rather than a separate application project. An explicit sidecar foundation lets the platform observe supported inbound and outbound traffic, switch approved destinations from live to replay, apply network safety policies and expose evidence of what happened. It brings the same operational model from a developer's supported Linux Compose/VM environment to Kubernetes without requiring application-code changes on the supported path.

**One-line pitch:** A programmable sidecar network that makes API discovery, dependency mocking and operational visibility part of the application platform.

**First use case:** test one service against its observed dependencies without having to assemble a new mock-server application or coordinate every dependency team. Developers and QA still own test intent, functional assertions and representative traffic; the platform supplies the capture/replay and safety primitives. Captured responses do not automatically become correct test fixtures.

## Who buys, adopts and uses it

| Audience | Problem to solve | What V1 should make possible / demonstrate | Candidate extensions (not approved scope) |
|---|---|---|---|
| CTO / engineering leadership | High coordination costs, unreliable test environments and fragmented foundations | One repeatable, measurable workflow; evidence of low overhead and safe rollout; supported platform matrix | Pilot ROI dashboard, enterprise support offer; decide after interviews |
| Kubernetes platform engineer | Manage workloads without owning source; install and operate with clear rules | Helm/GitOps-compatible configuration, discovery, isolation, mTLS/policy and controlled upgrades in the qualified scope | Templates and self-service enrollment, fleet policy reports |
| Application developer | Dependency unavailable, local setup differs from deployment | Use supported Compose or VM; discover and replay with versioned assets; carry equivalent config intent into Kubernetes | Devcontainer templates, local fixture exchange, existing runner adapters |
| QA / performance engineer | Test environment depends on other teams or real suppliers | Capture, curate, replay, assert and load test the target service with independent upstream receipts | Import/export or references to Bruno, Postman and k6 scenarios; scenario lifecycle integration |
| SRE / on-call | Unknown ingress/egress, diagnose errors and saturation | Topology, canonical route identity, proxy metrics and trace correlation; failure, recovery, bounded queues | SLO-oriented views and runbook links |
| Security / governance | Unapproved destination, data capture, cross-tenant exposure | Explicit policies, protected scope, demonstrable no unauthorized receipts, redaction/retention and audit evidence | Policy reporting workflow, organizational approval integration |
| Release manager | Unknown dependency impact during deployment, hard to reproduce failures | Candidate identity, repeatable pre-release checks, versioned fixtures, upgrade/rollback evidence; support existing deployment workflow | Optional release-gate integration, scenario/artifact manifest and automated evidence export |
| Automation consumer / AI test agent | Unreliable docs, implicit operations, no machine-verifiable evidence | Discover supported commands and schemas, run authorized capture/replay, interpret outputs and clean up | Typed workflow API, structured result manifest, safe agent-consumable examples |
| AI application / agent developer (next target) | External agent/tool calls hard to reproduce, nondeterministic outputs, session life cycle | Today only the documented ordinary supported HTTP/gRPC flows: no A2A-aware semantic claim | A2A/MCP discovery, typed test doubles, controlled tool side effects, queue/on-demand session handling, correlation, cancellation, quality evaluation. M8 research after V1 |

Start with platform/SRE and QA champions who already have a problematic dependency and an isolated test environment. The CTO is the sponsor, not the daily user. Recruit the developer and release manager as beneficiaries early. Do not equate simulated persona reviews with real customer research.

## A shared workflow, not another silo

```mermaid
flowchart LR
 P[Platform: authorized enrollment and policies] --> D[Developer or QA runs existing tests]
 D --> A[Observe inbound and outbound APIs]
 A --> C[Curate redacted versioned mock asset]
 C --> R[Replay selected dependency in isolated test]
 R --> Q[QA: assertions and independent receipts]
 R --> S[SRE: latency, topology, metrics and recovery]
 Q --> G[Release manager: candidate evidence]
 S --> G
 X[Security: identity, destinations, retention] --> P
 X --> C
 X --> R
 G --> H[Reviewed release decision]
```

The same logical dependency, policy intent and mock asset can be mapped to supported environments. Runtime wiring differs: Kubernetes controller and injection, Compose network configuration, and Linux VM systemd units/controller are not identical; compatibility is proven through the V1 matrix, not assumed. Cross-environment federation/discovery as one mesh remains M8. An environment-specific mapping is reviewed, not blindly copied.

## Where it fits in the stack

- **Can reduce duplicated ad hoc mock infrastructure:** reusable recorded dependency assets where representative faithful replay is supported. It does not replace explicit stateful simulation, functional assertions, protocol-specific mocks or a team's test responsibility.
- **Complements existing API/test tools:** teams can send traffic using tools they already own; the initial product does not import or orchestrate Bruno/Postman collections or arbitrary k6 scripts. Validate specific runner workflows, then consider integration based on demand. No new test framework is required to prove the core value.
- **Operates as its own sidecar-first mesh in the selected scope:** not a wholesale replacement for Istio, Linkerd or Envoy across every protocol and environment, nor a promise of sidecar coexistence. A migration or alternative requires qualification and rollback.
- **Complements observability:** release docs expose Prometheus metrics, optional Grafana and application trace propagation. Native proxy spans, correlated topology and truthful telemetry are V1 work. OpenTelemetry-based pipelines are intended to connect with existing collectors and observability backends (e.g. Grafana stack, Dynatrace, Datadog, cloud vendors); verify signal, exporter, actual backend and version before advertising interoperability. No certified vendor integration claim.
- **Does not replace CI/CD/GitOps, identity platforms or network confinement:** evidence can feed them. Existing independent network policy/enforcement remains required for strict isolation.

## Value and business hypothesis

| Outcome | Measure in pilot | Evidence |
|---|---|---|
| Faster test readiness | median elapsed time to first working isolated test, manual minutes, teams contacted | identical scenario with/without Mimic; repeated first-time persona/external pilot |
| Less duplicated mock work | engineering hours writing/updating bespoke stubs and setup tickets avoided, minus asset review and maintenance | time log or ticket evidence, matched scenario |
| Lower test environment cost | isolated dependency compute/runtime or third-party test charges actually removed | before/after measured usage and actual billing, not assumed |
| Faster investigation and release confidence | time to identify dependency, repeatable pre-release checks, failed cases detected | staged fault and release-manager trial, negative controls |
| Safe traffic and controlled overhead | zero unauthorized upstream receipts in enforced strict scope, P99 incremental latency, error and useful rate, resource consumption, install/rollback success | [qualification targets](../milestones/QUALIFICATION_TARGETS.md), actual candidate SHA/digests and raw aggregates |

A simple, transparent ROI worksheet: gross monthly capacity value = (manual engineering hours avoided × loaded hourly cost) + verified avoided infrastructure and external testing costs. Net = gross minus incremental data/control-plane resource cost, operations, storage, training and maintenance. One-time adoption effort is separate; payback = one-time cost / positive recurring net benefit. Do not count elapsed waiting as engineer-hours without evidence, double-count saved time as cash, or treat speculative avoided incidents as booked savings.

**Current phase: no financial result or estimate.** There is no customer production baseline. Measure usability, active setup effort, reproducibility, test coverage, latency, throughput, resource use and operational friction on controlled lab scenarios. Collect actual commercial inputs only when a real pilot is available. The worksheet above is a future measurement method, not a pricing or savings claim. Lab performance targets are not savings claims, and architectural fleet scale is unqualified.

## Strategy and market entry

The repository is Apache-2.0 at the reviewed release. Maintain adoption through clear docs, a reproducible demo and transparent limits. A low-friction open-source pilot is the initial adoption hypothesis, not a decision on licensing changes or monetization. Potential future support, training or managed governance products require evidence of demand, willingness to pay, operating costs and a separate decision. Do not contact companies on behalf of the maintainer without instruction.

The initial success metric is not stars or number of sidecars. It is the number of **independent teams who can capture and replay a real representative dependency safely and repeat the exercise themselves**, plus measurable impact on effort and isolation. A good pilot conversation starts with one troublesome dependency; collect actual baseline and outcomes. No corporate data, internal topology or credentials in public artifacts.

## Evolution, in order

1. **Proof of concept:** observed API traffic and dependency replay, beta already published. See [release documentation](https://github.com/Thaliph/mock-server/tree/v1.0.0-beta.1.rc.1). Beta is unsuitable for critical production.
2. **Stable V1:** reinforce the network foundation and prove the agreed security, platform, telemetry, mock and release gates. Keep test scenarios supplied by users/runners; Mimic owns the infrastructure and replay behaviour.
3. **After stable V1:** investigate agentic traffic and A2A/MCP semantics, safe agent/tool replay, lifecycle/session routing and quality evaluation. Keep multicluster, hybrid federation, ambient and serverless in M8 research. Prioritize after evidence from pilots, not on features for their own sake.

For future product ideas, ask: does this make the network more controllable, observable and safe for its consumers, or make realistic replay measurably easier? If neither, it does not belong in Mimic. If yes, validate demand, costs, risks and differentiation before proposing a scope addition.

[CTO deck](CTO_PITCH.md) · [Demo and proof checklist](CTO_DEMO.md) · [persona trials](../milestones/PERSONA_TRIALS.md)
