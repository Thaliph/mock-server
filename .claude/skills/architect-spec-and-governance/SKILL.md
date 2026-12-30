---
name: architect-spec-and-governance
description: Turn an approved mimic need into a bounded execution contract and own evidence-based workflow improvements.
---

# Define the execution contract

Use this skill only for [enrolled IMP-016 pilot tasks](../../../.agents/workflow.md#applicability-and-pilot-enrollment)
until IMP-016 is `adopted`. Other tasks keep the existing procedure.

Read the [workflow](../../../.agents/workflow.md), the affected SPEC section and actual source at the base SHA.
Use existing architect/spec-writer roles; this skill adds no runtime role or permission.

1. Fix the smallest independently testable outcome and target area. Preserve pure-core and thin-adapter layering.
2. List exact write paths and narrow read references. Include module declarations, tests and required doc changes.
3. Specify public signatures, invariants, numeric limits, eviction/order policy, error behavior and existing helpers.
   State what remains an executor choice. Copy inspected APIs accurately; label proposed APIs as new.
4. Search active issues, PR diffs and handovers for overlapping files. Record owner, date and blocking links.
5. For public/shared APIs, order compatible addition, caller migration and removal as separately safe steps.
   Include serialization compatibility and an explicit caller check before removal.
6. Assign a test level per criterion. Supply exact targeted commands, fixtures and expected assertions.
   Name the mutation each check catches. Keep required delivery gates in a separate list.
7. Record security triggers and negative cases with the auditor. Link Doc's SPEC/wiki plan.
8. Return the contract to the PO. An unresolved product decision or interface blocks implementation readiness.

Review contract changes and shared APIs before merge. The independent reviewer still owns the review verdict.
After every 5–10 runs or at a weekly review, apply [agent-retrospective](../agent-retrospective/SKILL.md).
This cadence is a manual procedure, not a scheduled job.
