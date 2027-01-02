# CTO demo and release readiness evidence

Proposed presentation checklist, not a record of successful test execution. Owner: product coordination; existing task owners retain their responsibilities. No new issue or change to V1 acceptance rules. Keep a reproducible documented workflow for any candidate; don't sell a future feature as working.

## Prepare a 10–15 minute target demo

Use a disposable local lab, a pinned supported chart/image set and synthetic two-service fixture. The published beta's [quick-start](https://github.com/Thaliph/mock-server/blob/v1.0.0-beta.1.rc.1/docs/wiki/Quick-start.md) uses `front` and `users`, with documented commands; for a different candidate, use its own tagged/current reviewed docs, exact API and commands. The duration is a demo objective, not measured install time. Rehearse on clean infrastructure and record actual elapsed time with image pulls separately. Do not use any real supplier or credentials.

| Step | What reviewer sees | Proof to capture |
|---|---|---|
| 1. Install | Candidate, environment, official commands, healthy controller, enrolled workload coverage; explicit prerequisites | Terminal/health/status, install elapsed, actual versions/digests, privileges and configuration |
| 2. Discover | Existing test runner calls front, which calls users; distinct inbound/outbound APIs and canonical route rather than IDs | Actual API or UI output, OpenAPI and counters; sanitize payload; positive controlled receiver count |
| 3. Capture & curate | Approved session, masked example, versioned asset and provenance | Exact fixture identity/checksum, no secrets, intentional data retention |
| 4. Replay | Select strict mock or precisely declared supported mock scope; repeat the same test, show same expected response with real dependency isolated | Actual effective generation/coverage, independent real receiver counters before/after, one intentionally mismatched request fails observably; no unauthorized receipts |
| 5. Operate | Compare ordinary live path, visible metrics; demonstrate supported topology/traces when truly available, then a controlled dependency failure | Real latency/throughput/error and resource snapshots; known fault visible; actual spans only if instrumented; independent egress/recovery data |
| 6. Reuse and release | Same logical asset in one other supported runtime if qualified; show candidate/qualification, rollback, restore and clean removal | Exact artifact/environment/authority mapping, QA and SRE evidence; measured cleanup and no persisting interception; actual release decision stays with maintainer |

If a step is not yet implemented or qualified, be explicit: live demo of currently available capabilities only, limitation and linked plan for missing ones. Concept pictures are welcome to preview direction but are not evidence.

## Screenshots to collect at the candidate

- Terminal or setup screen: official install instructions, health and actual runtime versions.
- API discovery: inbound/outbound for known fixture, route template and example.
- Real topology: selected link with source/destination, traffic and state; optional target concept if not implemented, labelled separately.
- Replay: effective mode, versioned asset, successful test result and independent receiver zero, plus nonmatching call.
- Observability: actual Grafana or other supported backend readout showing meaningful latency, useful rate and resource consumption; actual correlated trace if implemented and observed.
- Release gate: immutable candidate and qualification result matrix; rollback outcome and known limits.

Store sanitized screenshots with candidate, date, run ID and source output. Replace concept screenshots in [CTO pitch](CTO_PITCH.md) only after inspecting real evidence. Don't present fake UI data, example values or design screenshots as live. Use the actual screenshot only after checking no internal endpoints, auth tokens, actual customer data or unredacted payloads are visible.

## Evidence table for the final presentation

Populate once the exact candidate has been exercised; do not infer pass from merged issues.

| Measure | Target or question | Observed result / evidence |
|---|---|---|
| Install and clean uninstall | supported matrix / no hidden residual network impact | Not measured |
| First isolated replay | elapsed time, manual minutes and clarification count | Not measured |
| Strict mock | zero forbidden upstream receipts, valid positive control | Not measured |
| Live path | <=10ms added E2E complete P99, equivalent bare vs mesh; 50ms diagnostic only | Not measured |
| Local load | 100 useful RPS for 1h, aim 100 meshed pods within safe host capacity | Not measured |
| Resource | 52 mCPU / 64 MiB per-sidecar nominal at declared workload | Not measured |
| Policy convergence | P99 <10s normal, zero forbidden strict transitions | Not measured |
| Recovery/rollback | actual measured failure and restore; no numerical RTO yet | Not measured |
| Cross-runtime | actual supported environment combinations and logical fixture mapping | Not measured |
| Product value | lab usage, repeatability and setup effort; future pilot for actual cost, no monetary claim today | Lab results not measured; financial baseline not available |

**WARNING:** 3,000–4,000 meshed pods and 5,000 RPS is an unqualified architecture goal. Not a demo or lab pass criterion. Report actual lab cap and explicit gaps. [Qualification](../milestones/QUALIFICATION_TARGETS.md), [support matrix issue #1125](https://github.com/Thaliph/mock-server/issues/1125), [release issue #874](https://github.com/Thaliph/mock-server/issues/874), [persona trials](../milestones/PERSONA_TRIALS.md).

## Presentation gate

An RC can be demonstrated honestly as an RC; a stable V1 or production-ready label requires all applicable accepted release and security gates, evidence and maintainer authorization. Each slide claim must have an exact evidence link or be labelled goal, concept, hypothesis or untested. Do not contact outside companies, tag, merge or deploy as part of this demo preparation. After the maintainer approves an external pilot, recruit real users and collect independent feedback without public disclosure of company-specific results.
