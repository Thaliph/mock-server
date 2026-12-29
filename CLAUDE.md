# Instructions for Claude Code

This repository is collaboratively developed by **Claude Code** and **Google Antigravity** (using Gemini models and, where available, Claude models). Both providers are authorized participants and may work in parallel on separate branches/worktrees or alternate across usage/quota limits (`Claude -> quota -> Gemini -> quota -> Claude`).

## Shared Contract (Source of Truth)

Read [`AGENTS.md`](AGENTS.md) first, from its section "Start Here" — it is the single source of truth for all provider-neutral engineering rules, architecture constraints, TDD requirements, verification gates, security baseline, and quality standards.

For Google Antigravity's reciprocal configuration (`.agents/` sub-agents, hooks, skills, Orchestrator, and Gemini model tiers), see [`GEMINI.md`](GEMINI.md).

Only tasks explicitly enrolled in the IMP-016 pilot use [`.agents/workflow.md`](.agents/workflow.md#applicability-and-pilot-enrollment)
and its role skills until IMP-016 is `adopted`. Other tasks keep the existing procedure; loading this file does not enroll a task.

## Claude Code Configuration

- **Sub-agents**: `.claude/agents/` (`architect`, `spec-writer`, `rust-dev`, `ops`, `code-critic`, `reviewer`, `ci-triage`, `security-auditor`, `repo-explorer`, `retrospective`, `agent-maintainer`).
- **Skills**: `.claude/skills/` (`deliver-feature`, `kind-e2e`, `bench`, `session-handover`, `retrospective`, `rust-proxy-dev`, `worktree-isolation`, `graphify-nav`). These are shared with Antigravity via `.agents/skills.json`.
- **Policy and templates**: [`.claude/skills/deliver-feature/references/policy.md`](.claude/skills/deliver-feature/references/policy.md) defines authority, brief/report formats, security review triggers, and commit attribution.
- **Safety enforcement**:
  - `.claude/hooks/guard-bash.sh` (tests: `test_guard_bash.sh`) blocks pushes to `main`, force pushes, remote deletions, direct `gh pr merge`, `scripts/e2e*.sh` without `CLUSTER=` (or targeting `mimic-e2e`), `mimic-e2e` cluster deletion, and release tag pushes.
  - `.claude/settings.json` denies `Read` on `.env*`, `.claude/settings.local.json`, and SSH/`gh`/Docker/kube credentials.

## Claude Model Allocation & Escalation

Follow the full cross-provider matrix in [`docs/agents/model-allocation.md`](docs/agents/model-allocation.md):

- **Frontier (`opus`, `high`)**: `architect`, `spec-writer`, `code-critic`, `reviewer` (for high-risk/spec PRs), `security-auditor`.
- **Standard (`sonnet`, `high`/`medium`)**: `rust-dev` (`high`), `ops` (`medium`), and routine `reviewer` passes when appropriate. Escalate `rust-dev` to `opus` for concurrent data-plane code, untrusted-byte parsers, or repeated test failures, writing the reason in the brief.
- **Lightweight (`haiku`, `low`)**: `ci-triage`, `repo-explorer`, `retrospective`.
- Use the 5.6 models only (`opus` or `sonnet`), never 5.5 and never Fable. A resumed agent keeps its old model: start a new one.
- At most three concurrent implementation sub-agents, each in its own worktree under `.claude/worktrees/<id>`.

## Handovers, Quota Limits, and Attribution

- Before pausing or when approaching a Claude usage limit, write or update the task's handover file under `docs/agents/handovers/` using the `session-handover` skill so a Gemini/Antigravity (or next Claude) session can resume immediately without conversation history.
- Before starting work on an existing branch/issue, check `docs/agents/handovers/` and recent GitHub issue comments first.
- After every substantial task, run a retrospective (`retrospective` skill) and log raw observations in `docs/agents/observations/`.
- End commits with the `Co-Authored-By` trailer of the actual Claude model used (for example `Co-Authored-By: Claude Sonnet 5.6 <noreply@anthropic.com>`).
