# Continuous Agent Improvement Feedback Loop

This document defines the persistent, evidence-based learning loop for the `mimic` multi-provider
agent team (Claude Code + Google Antigravity). Its objective is a measurably stronger engineering
team after every substantial run — **without** uncontrolled growth of instruction files or
knee-jerk rule edits.

---

## 1. Two-Layer Separation: Observations vs Validated Improvements

Never conflate a raw post-task observation with a permanent policy change.

| Layer | Location | Who Writes | Governance |
|---|---|---|---|
| **Raw observations** | `docs/agents/observations/YYYY-MM-DD--<task-id>.md` | `retrospective` sub-agent (`flash` / `haiku`) or coordinator after any substantial task | Append-only evidence record; does not alter agent behaviour by itself |
| **Validated improvements** | `docs/agents/improvements.md` | Proposed by `retrospective` / coordinator; implemented by `agent-maintainer` (low-risk) or after maintainer approval (high-impact); adopted only after validation & review | Versioned history (`proposed` -> `adopted` -> `reverted` if ineffective); high-impact changes require maintainer approval |

**Confidence signals.** Every agent report ends with `Confidence`, `Confidence gaps` and
`To improve confidence` (`policy.md`, report contract). `retrospective` copies them into the
`## Agent Confidence Signals` table of the observation file. A gap that appears in at least 2
observations becomes a `proposed` entry. `agent-maintainer` implements it, within the safeguards of §4.

---

## 2. Mandatory Retrospective Scope (14 Questions)

Every observation file (`docs/agents/observations/TEMPLATE.md`) answers:

1. What was the original objective?
2. Was it completed?
3. How long did it take (or `not observable`)?
4. Which agents, providers, and models/tiers were involved?
5. Which tools and skills were useful?
6. Which assumptions were incorrect?
7. Which failures occurred?
8. Were there unnecessary retries?
9. Did context loss or poor handovers occur?
10. Were the tests sufficient (and did they catch real mutations)?
11. Was the assigned model appropriate for the task?
12. Would a cheaper model have been sufficient?
13. Did escalation to a stronger model improve the outcome?
14. What concrete action could improve the next execution?

---

## 3. Root-Cause Classification Taxonomy

Every recorded failure or friction point MUST be classified into one of six categories before
proposing any change:

1. **`temporary-failure`**: transient CI/GitHub `5xx`, network blip, or one-off flake -> do NOT
   modify agent instructions; record flakes on issue `#515` if Rust-related.
2. **`model-specific-mistake`**: a single model misread a file or made a reasoning slip -> do NOT
   bloat global rules for a one-off error; track whether it recurs for that tier/model.
3. **`tooling-issue`**: broken hook, script bug, sandbox restriction, stale Graphify index, or
   missing CLI flag -> fix or add a validation/test script.
4. **`architectural-problem`**: tight coupling, missing test helper, or ambiguous spec criterion ->
   file a code/spec follow-up issue rather than patching around it in prompts.
5. **`recurring-process-weakness`**: same mistake observed across >=2 tasks (or a clear structural
   gap such as missing handover fields) -> refine delegation rule, skill, or checklist.
6. **`inappropriate-model-assignment`**: frontier model wasted on mechanical work, OR cheaper model
   repeatedly failed on a task class -> propose an evidence-backed adjustment to
   `docs/agents/model-allocation.md`.

---

## 4. Safeguards & Change Governance

1. **No blind edits after one failure**: One failure logs an observation only. Adopt a workflow
   change only when backed by either (a) a reproducible tooling/safety defect or (b) evidence from
   >=2 observations.
2. **Human review gate for high-impact changes**: Changes to:
   - agent responsibilities or authority (`policy.md`),
   - tool permissions or safety hooks (`.claude/hooks/`, `.agents/hooks/`, `.claude/settings.json`),
   - model allocation policy (`docs/agents/model-allocation.md`), or
   - core rules (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`)
   MUST be logged as `proposed` in `docs/agents/improvements.md` and approved by the maintainer
   (via PR review or explicit sign-off) before adoption.
3. **Reversibility**: Every adopted improvement records its commit SHA, rationale, verification
   signal, and revert condition in `docs/agents/improvements.md`. If an improvement fails to help
   or adds friction, mark it `reverted` and revert the change cleanly.
4. **Anti-bloat & context budget discipline**:
   - Keep `AGENTS.md`, `CLAUDE.md`, and `GEMINI.md` concise (Antigravity truncates any rule file
     above 24 KB and enforces a 20,000-token aggregate rules budget).
   - Prefer tightening or replacing an existing rule/skill step over appending new paragraphs.
   - Prefer deterministic validation scripts (like `scripts/check-test-messages.sh` and
     `test_guard_command.sh`) over long prose reminders.
   - Prune obsolete observations older than 2 milestones or summarize recurring patterns into
     skills/scripts during periodic housekeeping.
