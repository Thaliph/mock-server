# Retrospective Observation: 2026-12-05 — antigravity-onboarding

- **Date**: `2026-12-05`
- **Task / Issue / PR**: `antigravity-onboarding` (multi-provider workflow migration)
- **Branch / Commit range**: `tooling/antigravity-onboarding` based on `origin/main` (`54b205a`)
- **Handover file**: `none (PR branch ready for merge)`
- **Retrospective author**: `main coordinator / antigravity / Gemini 4 Neon (High)`

## 14-Point Execution Review

1. **Original objective**: Onboard Google Antigravity into the Claude-Code-developed `mimic` repository with shared/reciprocal instructions, Antigravity sub-agent/skill/hook parity, strict cost-aware model allocation, Graphify investigation, persistent handovers, and a continuous improvement feedback loop — without modifying application code.
2. **Completed?**: `yes` — all deliverables created and verified on branch `tooling/antigravity-onboarding` (PR `#640`) based on `origin/main` (`54b205a`).
3. **Duration**: `not observable` (single interactive session).
4. **Agents, providers, and models involved**:
   - `main coordinator` — `antigravity` — `Gemini 4 Neon (High)` (`pro`) — chosen by user for full-repository architectural discovery and workflow migration — `escalation: none` — `quota: ok (98% 5h / 99% weekly remaining)`
5. **Useful tools and skills**: Built-in `agy-customizations` and `antigravity-guide` skills; official live `.md` docs fetched from `antigravity.google/docs/*.md`; `agy models`, `agy agents`, `agy usage`, `gh issue view`, `gh pr list`; bash self-test harnesses for hooks.
6. **Incorrect assumptions**:
   - Initially expected Graphify to live on an unmerged feature branch; actual discovery proved Graphify is a local-only Python venv (`.venv/bin/graphify` v0.9.125) and `graphify-out/` directory excluded in `.git/info/exclude`, built from detached commit `63555ab3` (95 commits behind `origin/main`).
   - Initially placed custom agents at `.agents/agents/<name>.md` with `mainAgent: false`; live `agy agents` verification showed `agy 1.5.25` discovers `<name>/agent.md` and only lists agents with `mainAgent: true`.
   - Initially expected `invoke_subagent` tier `pro` to route to Gemini Neon and `Model=` to override frontmatter; live `agy 1.5.25` transcript verification showed `pro` maps to `gemini-4-hydrogen-tiered-xhigh`, `flash` maps to `gemini-4-hydrogen-tiered-high`, and frontmatter `model:` takes precedence over `invoke_subagent(Model=...)` — so exact frontier models require `/swarm` with explicit `model` pinning, `Orchestrator (Neon)`, or standalone `agy --agent <name> --model <exact-id>`.
7. **Failures occurred** (6-way taxonomy):
   - `[tooling-issue]` `.agents/hooks/guard-command.sh` initially blocked `bash -n scripts/e2e.sh` because its flag-stripping regex stripped `-n`. Fixed and covered by `test_guard_command.sh`.
   - `[tooling-issue]` `.agents/hooks/guard-read.sh` initially missed `~/.ssh/config` because unquoted `${path#~/}` expanded `~` to `$HOME`. Fixed with `${path#\~/}` and covered by `test_guard_read.sh`.
   - `[tooling-issue]` Running `agy` and `gh` inside the default terminal sandbox failed because mise-installed binaries live outside the sandbox allowlist; single-purpose unsandboxed invocations succeeded cleanly.
8. **Unnecessary retries?**: `no` — each rerun fixed a concrete test or discovery failure.
9. **Context loss or poor handover?**: `no` (first run establishing the handover mechanism; existing paused work on `#635` and `#607` relied on manual GitHub issue comments and left root `HEAD` 95 commits behind `origin/main`).
10. **Test sufficiency**: All 3 hook test suites (`test_guard_command.sh`, `test_guard_read.sh`, `test_guard_bash.sh`), JSON syntax validation, frontmatter/cross-reference validation, `scripts/test_ci_plan.py` (36 tests), and live `agy agents` discovery (10/10 agents) passed. End-to-end live `invoke_subagent` / `PreToolUse` hook execution inside a *new* Antigravity session remains to be verified on next session launch.
11. **Was the assigned model appropriate?**: `yes` — repository-wide methodology assessment, hook design, and schema verification warranted `pro` (`Gemini 4 Neon`).
12. **Would a cheaper model have been sufficient?**: `yes` for writing repetitive agent/doc boilerplate after the design was settled; future sessions should default to `Orchestrator (Neon)` so `Gemini 4 Hydrogen` writes routine docs and tests.
13. **Did escalation to a stronger model improve the outcome?**: `n/a` (started on `pro`).
14. **Actionable improvement idea for next execution**: Once this onboarding PR merges onto `origin/main`, test live `PreToolUse` hook blocking and `invoke_subagent` tier routing (`flash` vs `pro`) in a fresh `agy` session, and advance root checkout to `origin/main` before refreshing `graphify-out/`.

## Proposed Follow-Up

- `IMP-003` (backport `#600` fixes via shared `scripts/lib/guard-command.sh`) was already adopted in PR `#640`. Only `IMP-004` (exclude `crates/mimic-controller/ui/vendor/` from Graphify scans) remains proposed in `docs/agents/improvements.md` for maintainer review.
