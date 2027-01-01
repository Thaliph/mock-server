# M8 — Unscheduled and historical work

**Coordination owner:** `chef` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 2 open records: 0 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am8-deferred%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Preserve proposals and historical status without making them release obligations.

Historical status and unscheduled experimental guard. Neither belongs to the mandatory final delivery denominator.

## Integration prerequisites

No execution before explicit scope decision.

#581 is explicitly unscheduled; #763 is historical. Keep out of the execution progress denominator.

```mermaid
flowchart LR
 A[Historical item or unscheduled idea] --> B{Explicit approved scope?}
 B -- No --> C[Retain without implementation]
 B -- Yes --> D[Refine a bounded task and evidence]
 D --> E[Change log to frozen baseline]
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#581](https://github.com/Thaliph/mock-server/issues/581) | Proposal: guard v0 — normalised pattern rules in the sidecar, optional sampled detect-only classifier | deferred_or_historical | `chef` | Unclaimed at baseline | See issue / design |
| [#763](https://github.com/Thaliph/mock-server/issues/763) | Status — week of 2026-12-14 | deferred_or_historical | `chef` | Unclaimed at baseline | See issue / design |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] No silent promotion, no hidden scope expansion. Status is historical, not a feature delivery.
- [ ] If later scheduled, a new criterion, test scope and owner are required before execution.

**Gate:** Explicit future decision or archival only; no implementation by default.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)
