# M7 — Repeatable qualification and release decision

**Coordination owner:** `codex` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 6 open records: 4 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am7-release-qualification%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Compile real evidence against one candidate and decide pilot and final release independently.

Executable K01–K24 register, operational envelope, benchmark, durable requalification, independent release and production decisions. No auto-tag, no merge authorization.

## Integration prerequisites

Required M0–M3 and M5 outcomes, M4/M6 planned final product scope; qualification scope must be decided relative to the existing #874 candidate gate. M4/M6 planned features do not bypass P0 freeze. #1091 only uses real candidate evidence.

#1091 depends on native list on #1071; #1117 integrates after #1091 and lanes; #844 is distinct cross-mesh benchmark; #1089 single-product envelope. Maintainer alone approves release and production decision.

```mermaid
flowchart TB
 A[Candidate SHA and image digests] --> B[Execute required scenario lanes]
 B --> C[Sanitized immutable evidence register #1091]
 C --> D{Missing stale failed or mixed evidence?}
 D -- Yes --> E[Blocked or failed: explicit next action]
 D -- No --> F[Independent review and risk decision]
 F --> G[Exact head CI and release dry run]
 G --> H[Maintainer GO and signed tag]
 H --> I[Verify published artifacts and wiki]
 C --> J[Repeatable regression gate #1117]
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#844](https://github.com/Thaliph/mock-server/issues/844) | bench: comparative mesh performance benchmark on Online Boutique (bare vs Mimic vs Istio sidecar/ambient vs Linkerd) | execution | `codex` | Unclaimed at baseline | See issue / design |
| [#874](https://github.com/Thaliph/mock-server/issues/874) | Release: v1.0.0-beta.1, the first complete version of mimic | release_decision | `maintainer` | Unclaimed at baseline | #844, #470, #1091 |
| [#1071](https://github.com/Thaliph/mock-server/issues/1071) | Production readiness: qualify installation, isolation, recovery and operations across Kubernetes, Compose and VMs | rollup | `chef` | Unclaimed at baseline | See issue / design |
| [#1089](https://github.com/Thaliph/mock-server/issues/1089) | qualification(load): measure useful throughput, latency and resource limits under strict isolation | execution | `gemini` | Unclaimed at baseline | #1075 |
| [#1091](https://github.com/Thaliph/mock-server/issues/1091) | qualification: assemble the K01–K24 evidence register and make the pilot decision reproducible | execution | `codex` | Protected `agent:codex` | #1073, #1083, #1085, #1086, #1087, #1088, #1089, #1090, #1080, #1084 |
| [#1117](https://github.com/Thaliph/mock-server/issues/1117) | qualification: make the release evidence register a repeatable regression gate | execution | `codex` | Unclaimed at baseline | #1091, #875, #1083, #1085, #1086, #1087, #1088, #1089, #1090, #1080, #1084 |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] All K01–K24 plus platform addenda, immutable actual artifact mapping; complete record with failed rows is valid evidence but not a go. Reject duplicates, missing/run-zero, stale/mixed candidate, skips and misleading simulations.
- [ ] Predeclare thresholds for capacity and benchmark: useful RPS, errors/refusals, p50/p95/p99 overhead and CPU/RSS/pressure, repeated comparable runs, independent egress counters. No claim beyond measured environment.
- [ ] Repeat evidence after relevant candidate changes and policy triggers; test checker failure and two candidate manifests; maintain negative controls, retention and retest triggers. #874 exact main CI, dry run, sign-off and verify signed image/chart/VM/wikis.

**Gate:** K01–K24 register, supported platform addenda, measured limits and benchmark, repeatable regression evidence, no required P0 open, exact candidate CI, dry-run, signed artifacts, maintainer GO/tag.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)


## Approved V1 scope addendum (2027-01-01)

Initial baseline count above is unchanged; +1 approved execution records, target 7 issue records in this milestone. [Addendum scope, dependency diagrams and proof](V1_SCOPE_ADDENDUM.md) and [machine-readable IDs](scope-addendum-v1.json). No active claim moved.

| Issue | Outcome | Preferred owner | New prerequisite |
|---|---|---|---|
| [#1119](https://github.com/Thaliph/mock-server/issues/1119) | qualification(controller): control-plane scale, watch fairness and reconnect storms | `codex` | See issue / original gate |

Complete the new bounded ACs and actual gate evidence on the reviewed candidate, without bypassing the existing next-RC P0 freeze or release authority. For JWT/Wasm in M3 use the separate spec/implementation/evidence ordering and security boundaries in the addendum. Ambient, multicluster and serverless are out of V1.

## Qualification inputs — 2027-01-01

Approved initial targets: P99 added E2E <=10ms nominal, 50ms diagnostic; **WARNING: production architectural scale 3,000–4,000 pods/5,000 useful RPS is unqualified and not a V1 lab gate**; lab nominal 100 useful RPS and aim up to ~100 actual meshed pods within safe host capacity, report independent axes; 52m/64Mi per-proxy target, stages and controls. #844/#1089/#1119 distinguish vendor/data/control-plane axes. #1117 sustained one-hour reference, longer optional. Record queue/pool/worker actual configuration, throughput, retries, useful/error rates and case-bound resource evidence.

[Approved initial targets and pending limits](QUALIFICATION_TARGETS.md) · [machine-readable target](qualification-targets-v2.json).

[Proposed independent persona trials](PERSONA_TRIALS.md) assess cold-start workflows against existing milestone evidence; no new issue, no invented results.
