---
name: agent-retrospective
description: Aggregate mimic run reports by model and task domain, then propose one measurable workflow improvement.
---

# Improve the next run

Use this skill only for [enrolled IMP-016 pilot tasks](../../../.agents/workflow.md#applicability-and-pilot-enrollment)
until IMP-016 is `adopted`. Other tasks keep the existing procedure.

The architect owns the periodic review. Use the existing [retrospective skill](../retrospective/SKILL.md)
for per-task observations and [feedback policy](../../../docs/agents/feedback-loop.md) for adoption.
Do not create a second observation archive or treat a report as permission to edit policy.

1. During the pilot, collect the enrolled tasks only, including failures and compact short-path reports. Review after
   five tasks; do not enroll more to reach a sample target. After adoption, use weekly or 5–10-run reviews.
2. Deduplicate by issue, branch and head SHA. Count a failed attempt even if its later retry passed.
3. Group by `(actual model or tier, task_domain, skill revision)`. Record sample size and missing reports.
4. Keep the existing six-way root cause. Add one action bucket when useful:

| Action bucket | Meaning | Existing category usually involved |
|---|---|---|
| `dor_gap` | Missing path, bound, signature, helper or criterion | recurring-process-weakness / architectural-problem |
| `skill_gap` | Missing or unclear procedure/tool guidance | recurring-process-weakness / tooling-issue |
| `tier_misrouting` | Capability did not match risk | inappropriate-model-assignment |
| `codebase_friction` | Coupling or missing harness needs code work | architectural-problem |

A transient network error remains `temporary-failure`; do not force it into a process-change bucket.
Distinguish a missing instruction from an instruction an executor failed to follow.

5. Track first-pass acceptance, escalation rate, review rework and escaped regressions. Record refinement time,
   time to merge and CI minutes when observable. These reveal whether cheaper execution merely moved work upstream.
6. Select one supported improvement. Add a `proposed` entry with evidence, expected result and revert condition.
   One failure alone is insufficient unless it proves a reproducible tooling/safety defect.
7. Open a small template/skill/doc PR. Code friction gets a separate implementation issue.
8. Recheck after the next 5–10 runs. Adopt, revise or revert using the existing review policy.

## Supervision and graduation

Track `(skill revision, tier, task domain, risk class)` in the [ledger](../../../.agents/graduation.md).
New or changed pairs start `supervised`: an architect or human checks the first execution contract before work starts.
This does not require the human to approve every routine command.

A clean run has required CI and targeted checks green, independent acceptance, no scope violation, escalation,
skill edit or known escaped regression. Pending CI/review never counts. Deduplicate retries; do not cherry-pick successes.
Reset the streak after a failure, relevant skill change or discovered regression.

After 20 consecutive clean low-risk runs, or 50 medium-risk runs, a pair is eligible for a reviewed autonomy proposal.
High-risk work retains supervision. Store the complete evidence series, not just a count.
Thresholds are pilot settings, not statistical proof. The maintainer reviews any threshold/authority change.

`autonomous` means execution without the extra initial checkpoint. It does not authorize auto-merge.
Independent review, security triggers, green CI, fresh-head approval and `ship.sh` always remain.
Unknown or high-risk steps still stop immediately. No scheduling or automatic graduation is installed by this skill.
