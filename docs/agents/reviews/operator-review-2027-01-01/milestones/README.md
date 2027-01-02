# Mimic — release milestone map and owner routing

> **Agent cold-start handoff:** [Agent guide](AGENT_HANDOFF.md) → [issue-by-issue decision trail](DECISION_TRAIL.md) → [qualification matrix and initial maintainer targets](QUALIFICATION_MATRIX.md). Orchestrator calls architect before claiming/executing; exact unresolved DoR is not ready. Existing active claims remain untouched.

> **Current approved V1:** [V1 scope addendum](V1_SCOPE_ADDENDUM.md) added 13 bounded tasks; [latest M8 correction](M8_SCOPE_CORRECTION.md) promotes #581 Guard v0 to M3 and removes historical #763 from all milestones. Current inventory **77 records / 68 execution tasks / 7 rollups / 1 release decision / 1 historical status outside**. M8 has **0 tasks**; ambient, multicluster, hybrid VM/Compose federation, serverless and agent-to-agent research remain future. No release authorization.

Baseline frozen 2027-01-01 at commit [47f276ef](https://github.com/Thaliph/mock-server/tree/47f276ef4093322e3685e292a98b68759f0200dc): **64 open issue records**, including **54 execution work items, 7 rollups, 1 maintainer release decision, and 2 historical/deferred records**. 19 new bounded tasks #1099–1117 were added to cover existing large tracker steps and explicitly planned gaps. 15 existing provider claims were left unchanged; 49 records have an exact single `owner:*` and `milestone:*` label. The native First stable release milestone #5 remains in place (22 open records at the snapshot). Creating additional native milestones and native dependency links is not exposed by the current GitHub connector, so the versioned milestone docs, label filters and baseline below are the durable fallback. Existing native dependencies remain authoritative. Do not pretend these labels are native milestone objects.

> **Qualification boundary:** [current measurement targets](QUALIFICATION_TARGETS.md): 100 useful RPS nominal, aim 100 meshed pods within safe lab resources. **3,000–4,000 pods / 5,000 RPS is an unqualified design aspiration, NOT a lab acceptance gate.** [Persona trials](PERSONA_TRIALS.md) exercise existing tasks independently.

> **Product and adoption:** [Positioning and customer map](../product/PRODUCT_POSITIONING.md) · [CTO pitch](../product/CTO_PITCH.md) · [Demo and proof checklist](../product/CTO_DEMO.md). These are product and presentation work, not new execution tickets or a release authorization.

## Work map, not dates

```mermaid
flowchart TD
 M0[M0 candidate and CI] --> M1[M1 install and coverage]
 M1 --> M2[M2 mock fidelity]
 M1 --> M3[M3 secure mesh and resilience]
 M2 --> M5[M5 supported platform operations]
 M3 --> M6[M6 controlled egress gateway]
 M0 --> M4[M4 explorer and telemetry]
 M3 --> M7[M7 qualification and release]
 M5 --> M7
 M2 --> M7
 M4 -. planned final scope .-> M7
 M6 -. planned final scope .-> M7
 M7 --> GO[Maintainer GO and signed tag]
 GO -. future research after V1 .-> M8[M8 empty: future architecture and agentic]
```

Overlapping design, fixtures and independent proof are allowed. Integration follows the actual SPEC dependencies. No calendar or quota is a product dependency. The currently approved release path (#874) remains bound to its no-open-P0 rule, signed artifacts and maintainer GO. M4 native spans/map and M6 egress are now planned final-product tracks; they do not bypass the P0 freeze or automatically change the next beta/RC or production decision. Exact supported feature scopes must be recorded through spec-first reviewed changes. M8 is an empty future research notebook, not a delivery obligation. The historical status record #763 is outside the milestones; Guard v0 #581 belongs to M3.

| Milestone | Coordination owner | Current total / execution | Protected claim count | Filter |
|---|---|---:|---:|---|
| [M0 — Candidate integrity and CI](m0-ci-candidate.md) | `codex` | 6 / 6 | 4 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am0-ci-candidate%22) |
| [M1 — Install, injection and strict coverage](m1-install-coverage.md) | `codex` | 8 / 8 | 2 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am1-install-coverage%22) |
| [M2 — Discovery, canonical endpoints and replay fidelity](m2-mock-fidelity.md) | `claude` | 7 / 7 | 3 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am2-mock-fidelity%22) |
| [M3 — Secure mesh, policy and resilience](m3-secure-mesh.md) | `claude` | 22 / 19 | 2 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am3-secure-mesh%22) |
| [M4 — Explorer, service graph and observability](m4-observability.md) | `gemini` | 13 / 11 | 2 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am4-observability%22) |
| [M5 — Kubernetes, Compose and VM operability](m5-platform-operations.md) | `codex` | 9 / 9 | 1 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am5-platform-operations%22) |
| [M6 — Controlled egress gateway](m6-egress-gateway.md) | `claude` | 4 / 3 | 0 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am6-egress-gateway%22) |
| [M7 — Repeatable qualification and release decision](m7-release-qualification.md) | `codex` | 7 / 5 | 1 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am7-release-qualification%22) |
| [M8 — Future architecture and explorations](m8-deferred.md) | — (research only) | 0 / 0 | 0 | [Open label filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am8-deferred%22) |

## Preferred owner vs actual claim
One preferred owner per issue: `owner:claude`, `owner:gemini`, `owner:codex`, `owner:chef` for coordination, or `owner:maintainer` for release decision. Existing `agent:*` labels are actual live claims; never use them as permanent assignments. The baseline lists preferred owners for protected issues only as planning context, **do not mutate them while active**. On a free task, the milestone coordinator checks DoR and the actual available provider: use the preferred capability first; a different qualified provider can claim and hand over cleanly without lowering security review. One writer per branch, at most three writers overall, independent reviewer and required audit. A milestone coordinator is not a second issue owner.

A useful executor prompt is: "Work on milestone `m3-secure-mesh`. Read its document and baseline, check live issues and claims, pick the first dependency-ready free task with your preferred label (or another free qualified task if quota/provider unavailable). Refine incomplete DoR with the architect, implement spec-first with red/green tests, publish durable evidence, request independent review, then proceed to the next eligible task. Do not touch active branches, modify project scope or skip review. Stop on product ambiguity, evidence blocker or release authorization. Report completed issue IDs and next eligible task." Replace milestone ID and provider as needed. Do not tell the executor to open multiple writers on an active task.

## Progress metric that does not move the goalposts

[baseline.json](baseline.json) is a frozen denominator of 64 issue IDs. Initial baseline count **54 execution tasks** is immutable; current approved target is **68** (13 additions and #581 promoted), independently from parent/rollup and release decision; report delivered only with required evidence and actual closed/reviewed state, verified-but-open separately, active/blocked/ready separately. Count all 77 records in the current inventory and maintain tracking of 7 rollups, 1 release decision, and historical #763 outside the milestones. The original 64-row snapshot and 13-row addendum stay unchanged. A new defect discovered after freeze gets a separate change-control line (reason, effect on gate, new issue, owner, evidence), not silently included in the denominator or hidden. An owner changing does not change scope. Do not automatically close parent based on label count: check child proof and original parent acceptance. Report exact head, CI status and availability as observed.

## Durable evidence as the unit of completion

Read [EVIDENCE.md](EVIDENCE.md) before assigning a task. The source of truth is the repository's existing SPEC, policy, [task form](../../../../../.agents/templates/agent-task-body.md) and qualification register (#1071/#1091). The new #1117 adds repeatable cross-candidate evidence verification after those lanes land. Architect fills missing exact allowlist/commands/security decisions: no issue with pending fields is READY. There is no implicit IMP-016 enrollment.

## Existing assets

[Operator experience review](../README.md), [earlier snapshot map](../DELIVERY_MAP.md), [service map](../Mimic-01-Service-Map.png), [endpoint review](../Mimic-02-Endpoint-Review.png), [trace investigation](../Mimic-03-Trace-Investigation.png), [deployment gate](../Mimic-04-Deployment-Gate.png), [ZIP](../Mimic-operator-review.zip). These visuals are illustrative design references, not executed product screenshots.

## Provision the actual GitHub milestones (authenticated gh CLI)

The milestone labels are a connector fallback, not the native GitHub objects shown under the repository's Milestones tab. The authorized repository maintainer or an agent with an already authenticated, appropriately scoped `gh` session can provision all nine native objects from the frozen baseline. Review the script and run in an isolated checkout of this docs branch; no login or token transfer is performed by it. No due date is set.

```sh
cd docs/agents/reviews/operator-review-2027-01-01/milestones
python3 -I test_sync_native_milestones.py
python3 -I sync_native_milestones.py
# Review the dry-run. Then, only as authorized by the maintainer:
python3 -I sync_native_milestones.py --apply
```

The `--create-only --apply` variant provisions just the objects and prints their IDs for connector-based membership assignment. The normal `--apply` creates only missing objects, then assigns eligible **open** issues from the frozen manifest plus approved [V1 scope addendum](scope-addendum-v1.json) and [M8 reclassification](scope-reclassification-m8.json). M8 receives no issues; #763 remains outside and #581 routes to M3. It keeps existing labels, issue content, status, claims, branches and release rules intact. It skips all 15 frozen active claims, any new live claim, direct open PR, closed issue, conflicting label or unrelated existing milestone. GitHub allows one native milestone per issue: a free issue currently in First stable release (#5) migrates to its assigned native thematic milestone, so #5 is not a roll-up of the thematic milestones afterwards. The legacy object and all closed historical memberships remain intact. #874, the baseline and reviewed evidence remain the release gate rather than a misleading native progress percentage. Protected work can be assigned later after its claim safely ends.

Offline guard tests: **21 passed** (frozen manifest, 13-issue addendum, two-record M8 correction, negatives for invalid scope, protected claims and M8 exclusion). Actual API dry-run/create not executed in the unauthenticated cloud environment. Verify the resulting milestone IDs and counts after execution.


**Initial qualification targets:** [dated target contract](QUALIFICATION_TARGETS.md) and [machine-readable values](qualification-targets-v2.json). These supersede the pending questionnaire and longer soak suggestion; actual test and RTO evidence remain pending.
