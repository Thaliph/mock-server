---
name: po-issue-refinement
description: Refine a mimic issue into one testable outcome and check its readiness before assigning an executor.
---

# Refine an issue

Use this skill only for [enrolled IMP-016 pilot tasks](../../../.agents/workflow.md#applicability-and-pilot-enrollment)
until IMP-016 is `adopted`. Other tasks keep the existing procedure.

Use the [canonical workflow](../../../.agents/workflow.md). Inputs: the user need, current issue/comments,
product scope and active ownership. Output: an execution contract in the issue and a justified tier.

1. Check the [short path](../../../.agents/workflow.md#short-path-for-mechanical-changes). Otherwise create a refinement
   draft with the problem, outcome, exclusions and known acceptance criteria; pending design fields are allowed here.
2. Split independent outcomes or conflicting ownership into ordered tasks. Keep necessary tests/docs with their change.
3. Apply the [architect checklist](../architect-spec-and-governance/SKILL.md); never invent technical decisions.
4. Apply [Doc](../doc-sync/SKILL.md) for behavior, contracts, configuration and cross-component flows.
5. Record the security decision and upstream evidence. A sensitive boundary needs a security owner before ready.
6. Choose one tier using the workflow table. Unresolved root cause needs an investigation, not a guessed implementation.
7. Check every DoR field against the base SHA. Add `ready` only after all blockers and pending decisions are resolved.
   Otherwise use `needs:refinement`, state what is missing, and name the next owner.

## Audit an existing issue

- Check the current provider claim; do not rewrite another executor's contract during a run.
- Does one acceptance check prove the outcome? Are exclusions and dependencies explicit?
- Do exact writable paths include tests, exports and required docs? Are reference symbols real?
- Are interface decisions, limits and failure cases fixed at the referenced base?
- Are test commands runnable, scoped and distinct from delivery gates?
- Are PO, architect, Doc and security decisions evidenced, and is the tier justified?

Revalidate changed decisions only. Do not turn a typo fix into four agent launches.
Return the issue URL, state, tier, unresolved decisions and next owner. Never mark unchecked work ready.
