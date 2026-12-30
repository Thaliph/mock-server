---
name: retrospective
description: >-
  Run an evidence-based post-task retrospective after substantial engineering work on mimic.
  Records raw observations in docs/agents/observations/, classifies root causes, audits model
  cost/quality fit, and proposes reviewable improvements in docs/agents/improvements.md.
---

# Post-Task Retrospective

For enrolled IMP-016 pilot tasks only, use [agent-retrospective](../agent-retrospective/SKILL.md) for report aggregation.
Until IMP-016 is `adopted`, other tasks retain this skill unchanged. The pilot uses this same observation archive and adoption policy.

## Purpose

Continuously improve the multi-provider agent team using verified execution evidence while
preventing knee-jerk instruction edits and context bloat.

## Activation Conditions

- After completing a feature PR, milestone, multi-step bug fix, complex debugging session, or
  workflow migration.
- After a task suffered repeated retries, model escalation, quota handoff friction, or context
  loss.
- Skip for trivial one-line edits, typo fixes, or pure Q&A sessions.

## Required Context

- Task objective, issue/PR number, and handover file (if any).
- Actual Git commits and `git diff --stat`.
- Agent/sub-agent execution reports (providers, models/tiers, escalations, quota hits).
- Exact test, lint, and CI logs observed (including failures and retries).

## Procedure

1. **Collect evidence** (do not rely on memory):
   - Inspect `git log` / `git diff --stat`, PR comments (`<!-- mimic-critique -->`,
     `<!-- mimic-review -->`), handover files, and tool/test outputs.
2. **Write a raw observation record**:
   - Create `docs/agents/observations/YYYY-MM-DD--<task-id>.md` using
     [`docs/agents/observations/TEMPLATE.md`](../../../docs/agents/observations/TEMPLATE.md).
   - Answer all 14 retrospective questions truthfully, including duration, agents/models used,
     incorrect assumptions, failures, retries, handover/context quality, test sufficiency, and
     whether a cheaper model would have worked or escalation helped.
3. **Classify every failure or friction point** using the 6-way taxonomy in
   [`docs/agents/feedback-loop.md`](../../../docs/agents/feedback-loop.md):
   - `temporary-failure`
   - `model-specific-mistake`
   - `tooling-issue`
   - `architectural-problem`
   - `recurring-process-weakness`
   - `inappropriate-model-assignment`
4. **Propose improvements responsibly**:
   - Do **not** edit `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, safety hooks, permissions, or
     `docs/agents/model-allocation.md` from a single unvalidated failure.
   - If the issue is reproducible or recurring across observations, append a `proposed` entry to
     [`docs/agents/improvements.md`](../../../docs/agents/improvements.md) with: evidence link,
     proposed change, expected benefit, verification method, and revert plan.
   - For high-impact changes (agent responsibilities, permissions, model policy, safety rules),
     mark `Review required: maintainer` and wait for approval before applying.
5. **Guard against instruction bloat**:
   - Before adding new rules, check whether an existing rule can be tightened or an obsolete note
     removed.

## Expected Outputs

- One observation file: `docs/agents/observations/YYYY-MM-DD--<task-id>.md`.
- Optional `proposed` entry in `docs/agents/improvements.md` when evidence warrants a change.

## Verification Steps

- Confirm all 14 questions in `TEMPLATE.md` are answered with concrete evidence (or `unknown` if
  genuinely unobservable — never fabricated).
- Confirm every failure has a root-cause category from the 6-way taxonomy.
- Confirm no unauthorized edits were made to safety hooks, permissions, or model allocation policy.

## Known Limitations

- Wall-clock duration and exact token counts are not always exposed uniformly across Claude Code
  and Antigravity; record observable approximations and mark unobservable metrics `not observable`.

## Recommended Model Tier

- **Antigravity**: `flash` (`gemini-4-hydrogen-medium`) via the `retrospective` sub-agent.
- **Claude Code**: `haiku` (`low`) via the `retrospective` sub-agent.
