---
name: doc-sync
description: Identify and verify SPEC, wiki and agent documentation changes for a mimic task.
---

# Keep the contract and documentation together

Use this skill only for [enrolled IMP-016 pilot tasks](../../../.agents/workflow.md#applicability-and-pilot-enrollment)
until IMP-016 is `adopted`. Other tasks keep the existing procedure.

Inputs: the outcome, affected interfaces and base SHA. Follow [the workflow](../../../.agents/workflow.md)
and [writing rules](../../../docs/WRITING.md).

1. For a behavioral change, give the actual SPEC section anchor and §12 criterion IDs.
   Update the spec before code, in the same allowlist or in an explicitly merged prerequisite.
2. List affected user pages, examples and `MIMIC_*` configuration references. Record `not applicable` with a reason otherwise.
3. Add a short Mermaid sequence diagram when a change affects interactions across more than two components.
   Show failure and trust boundaries. Keep it in the issue/design doc; do not copy it into each provider file.
4. During review, compare documented defaults, status codes, limits and failure behavior with code and tests.
5. Check changed relative links, Markdown anchors and YAML. Run the existing applicable docs checks.
6. Return changed pages, evidence and remaining gaps. Never claim documentation for a feature that has not shipped.

Governance-only work links the agent contract and records SPEC as not applicable; do not add process rules to the product spec.
