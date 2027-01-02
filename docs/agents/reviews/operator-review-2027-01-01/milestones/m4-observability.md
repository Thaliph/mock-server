# M4 — Explorer, service graph and observability

**Coordination owner:** `gemini` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 11 open records: 9 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am4-observability%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

A usable, truthful topology, endpoint inspection, optional proxy spans, metrics dashboards and tested alerts.

A useful and truthful service map, UI errors, workload/link interactions, dashboards and optional native proxy spans. Existing V2 designs and four mockups are visual reference, not runtime screenshots. Actual observations only, no fake RPS/latency/trace.

## Integration prerequisites

M0 exact candidates. Graph can be refined without changing data plane; span design first and additive scope after existing P0 freeze; trace/monitor qualification requires collector/runtime.

#1098 children #1108→#1109; #959 children #1110→#1111→#1112; #1090 requires #1079; #1077 coordinated with #1062. References: [Istio Observability](https://istio.io/latest/docs/concepts/observability/), [Istio Tracing](https://istio.io/latest/docs/tasks/observability/distributed-tracing/overview/), [Linkerd telemetry](https://linkerd.io/docs/features/telemetry/index.html).

```mermaid
flowchart LR
 A[Sidecar events and metrics] --> B[Collector or Prometheus]
 A --> C[Controller graph snapshot]
 C --> D[Interactive topology and edge detail]
 D --> E[Canonical endpoint and asset]
 B --> F[Grafana / Trace viewer]
 D -. link only if evidence .-> F
 A -. optional bounded OTLP .-> G[Trace collector]
 G --> F
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#959](https://github.com/Thaliph/mock-server/issues/959) | sidecar: optional OpenTelemetry trace span emission (OTLP) | rollup | `codex` | Unclaimed at baseline | See issue / design |
| [#1007](https://github.com/Thaliph/mock-server/issues/1007) | ui: add saved filters, retention-window boundary indicators, keyboard navigation, and non-color cues | execution | `gemini` | Protected `agent:gemini` | See issue / design |
| [#1077](https://github.com/Thaliph/mock-server/issues/1077) | ui: recover from read API outages and show platform-safe load test guidance | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#1079](https://github.com/Thaliph/mock-server/issues/1079) | monitoring: provide tested Prometheus alert examples and operator response steps | execution | `codex` | Protected `agent:codex` | See issue / design |
| [#1090](https://github.com/Thaliph/mock-server/issues/1090) | qualification(monitoring): verify six Helm dashboards, scrape discovery and alert delivery end to end | execution | `gemini` | Unclaimed at baseline | #1079 |
| [#1098](https://github.com/Thaliph/mock-server/issues/1098) | ui(map): interactive service topology, consistent snapshot and edge investigation | rollup | `gemini` | Unclaimed at baseline | See issue / design |
| [#1108](https://github.com/Thaliph/mock-server/issues/1108) | ui(map): one bounded topology snapshot and truthful edge details | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#1109](https://github.com/Thaliph/mock-server/issues/1109) | ui(map): accessible interactive service graph and connection investigation | execution | `gemini` | Unclaimed at baseline | #1108 |
| [#1110](https://github.com/Thaliph/mock-server/issues/1110) | observability(traces): specify opt-in proxy span contract and privacy budget | execution | `codex` | Unclaimed at baseline | See issue / design |
| [#1111](https://github.com/Thaliph/mock-server/issues/1111) | observability(traces): bounded asynchronous opt-in OTLP proxy instrumentation | execution | `codex` | Unclaimed at baseline | #1110 |
| [#1112](https://github.com/Thaliph/mock-server/issues/1112) | qualification(traces): prove proxy spans, causality and collector failure on real flows | execution | `gemini` | Unclaimed at baseline | #1111 |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] Graph/detail single snapshot, restricted namespace, stale/offline/empty/large graph, keyboard and accessibility. Real screenshot plus structured browser checks; no mockup measurements in real data.
- [ ] Verify actual six dashboards, labels, query source/window, missing not zero, histogram semantics, alert firing/resolved receiver, no unauthorized datasource.
- [ ] Optional OTLP default off, trace parentage across two synthetic services with and without app propagation, retry/mirror/mock/refusal, queue limits and collector outage; no secret values; on packaged candidate, actual trace backend evidence. Do not claim app internals.

**Gate:** Graph + detail same snapshot, namespace RBAC, stale/empty/error states, real measured panels/trace, exporter failure non-blocking, visual and machine assertions on disposable environment.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)


## Approved V1 scope addendum (2027-01-01)

Initial baseline count above is unchanged; +2 approved execution records, target 13 issue records in this milestone. [Addendum scope, dependency diagrams and proof](V1_SCOPE_ADDENDUM.md) and [machine-readable IDs](scope-addendum-v1.json). No active claim moved.

| Issue | Outcome | Preferred owner | New prerequisite |
|---|---|---|---|
| [#1121](https://github.com/Thaliph/mock-server/issues/1121) | ui(operations): secure read-only operator console and scoped diagnostic access | `claude` | See issue / original gate |
| [#1123](https://github.com/Thaliph/mock-server/issues/1123) | observability(metrics): stable RED and saturation contract, route cardinality and completion | `codex` | See issue / original gate |

Complete the new bounded ACs and actual gate evidence on the reviewed candidate, without bypassing the existing next-RC P0 freeze or release authority. For JWT/Wasm in M3 use the separate spec/implementation/evidence ordering and security boundaries in the addendum. Ambient, multicluster and serverless are out of V1.
