# M2 — Discovery, canonical endpoints and replay fidelity

**Coordination owner:** `claude` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 6 open records: 6 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am2-mock-fidelity%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Stable endpoint identity, transparent exact/lenient decisions, privacy and cross-environment replay fidelity.

Canonical endpoint identity, declared vs inferred routes, bounded capture/redaction, exact/lenient behavior and replay/privacy. No broad wildcard; no claimed exact match for unknown input. Existing #986 is the baseline; no duplicate implementation.

## Integration prerequisites

M1 before any runtime strict campaign; unit fixtures independent. Keep active matching/redaction work protected.

#1106 then #1107; #1068/#1070 and #988/#1061 are active; #1087 is final data qualification not duplicate implementation.

```mermaid
flowchart LR
 A[Observed HTTP or gRPC] --> B[Redact and bound]
 B --> C[Canonical route contract]
 C --> D[Curated versioned asset]
 D --> E{Incoming request}
 E --> F[Exact or explicit lenient]
 E --> G[Miss or incomplete]
 F --> H[Replay synthetic response]
 G --> I[Observable strict refusal]
 I -. no real fallback .-> J[Isolated synthetic upstream]
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#988](https://github.com/Thaliph/mock-server/issues/988) | mock: expose match tier breakdown per run and support lenient match thresholds | execution | `gemini` | Protected `agent:gemini` | See issue / design |
| [#1068](https://github.com/Thaliph/mock-server/issues/1068) | mock: a sample recorded before `matchHeaders` can answer in place of the one with the right header value | execution | `claude` | Protected `agent:claude` | See issue / design |
| [#1069](https://github.com/Thaliph/mock-server/issues/1069) | discovery: `redact` and `tls.exclude` of a namespace policy (`deployment: "*"`) are silently ignored | execution | `claude` | Protected `agent:claude` | See issue / design |
| [#1087](https://github.com/Thaliph/mock-server/issues/1087) | qualification(data): prove capture privacy, exact replay and trace continuity with synthetic canaries | execution | `claude` | Unclaimed at baseline | See issue / design |
| [#1106](https://github.com/Thaliph/mock-server/issues/1106) | discovery: verify one canonical endpoint identity across dynamic IDs and protocols | execution | `claude` | Unclaimed at baseline | #986 |
| [#1107](https://github.com/Thaliph/mock-server/issues/1107) | mock: verify exact tier fidelity for incomplete and structured requests | execution | `claude` | Unclaimed at baseline | #1106 |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] Synthetic 10,000 dynamic IDs, static sibling retained, protocol/method distinction and report caps. Compare counts to expected canonical identities; reject raw-ID explosion.
- [ ] Test completeness and match tiers with controls. Explicit miss returns specified refusal; zero unexpected real receipts, positive receive control; no personal raw ID or secret in retained evidence.
- [ ] Run #1087 HTTP/HTTPS/gRPC redaction, export/import, retention, corrupt digest and application trace continuity with collector receipt. Record unsupported cases distinctly.

**Gate:** Synthetic protocol and high-cardinality fixture; contract/observed distinction; strict misses and no forbidden upstream receipt; verified redaction.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)


## Approved V1 scope addendum (2027-01-01)

Initial baseline count above is unchanged; +1 approved execution records, target 7 issue records in this milestone. [Addendum scope, dependency diagrams and proof](V1_SCOPE_ADDENDUM.md) and [machine-readable IDs](scope-addendum-v1.json). No active claim moved.

| Issue | Outcome | Preferred owner | New prerequisite |
|---|---|---|---|
| [#1124](https://github.com/Thaliph/mock-server/issues/1124) | security(data): tenant-scoped capture quotas, retention and storage isolation | `claude` | See issue / original gate |

Complete the new bounded ACs and actual gate evidence on the reviewed candidate, without bypassing the existing next-RC P0 freeze or release authority. For JWT/Wasm in M3 use the separate spec/implementation/evidence ordering and security boundaries in the addendum. Ambient, multicluster and serverless are out of V1.

## Qualification inputs — 2027-01-01

Data policy: ephemeral discovery/report/mock records reconstructible and loss tolerated; no automatic recovery of deleted pinned digest from traffic. Explicitly retained/exported redacted assets can be restored. In strict mock, missing data or Valkey reset results in visible fail-closed miss, never live fallback. Tenant isolation/retention and independent receiver evidence still required.

[Approved initial targets and pending limits](QUALIFICATION_TARGETS.md) · [machine-readable target](qualification-targets-v2.json).
