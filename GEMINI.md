# Instructions for Google Antigravity

This repository is collaboratively developed by **Google Antigravity** (using Gemini models and, where available, Claude models) and **Claude Code**. Both providers are authorized participants and may work in parallel on separate branches/worktrees or alternate across usage/quota limits (`Claude -> quota -> Gemini -> quota -> Claude`).

## Shared Contract (Source of Truth)

[`AGENTS.md`](AGENTS.md) is loaded automatically alongside this file and is the single source of truth for all provider-neutral engineering rules, architecture constraints, TDD requirements, verification gates, security baseline, and quality standards. Do not duplicate or contradict `AGENTS.md` here.

For Claude Code's reciprocal configuration (`.claude/` agents, hooks, settings, and Claude model tiers), see [`CLAUDE.md`](CLAUDE.md).

Only tasks explicitly enrolled in the IMP-016 pilot use [`.agents/workflow.md`](.agents/workflow.md#applicability-and-pilot-enrollment)
and its role skills until IMP-016 is `adopted`. Other tasks keep the existing procedure; loading this file does not enroll a task.

## Antigravity Configuration

- **Custom sub-agents**: `.agents/agents/` (`architect`, `spec-writer`, `rust-dev`, `ops`, `code-critic`, `reviewer`, `ci-triage`, `security-auditor`, `repo-explorer`, `retrospective`, `agent-maintainer`). Each defines an explicit `model` tier (`pro` or `flash` — never `inherit`) and `commandExecutionPolicy: sandbox`.
- **Shared skills**: `.agents/skills.json` mounts `.claude/skills/` (`deliver-feature`, `kind-e2e`, `bench`, `session-handover`, `retrospective`, `rust-proxy-dev`, `worktree-isolation`, `graphify-nav`) with zero duplication.
- **Safety hooks**: `.agents/hooks.json` enforces parity with Claude Code:
  - `.agents/hooks/guard-command.sh` (`PreToolUse` on `run_command`) blocks pushes to `main`, force pushes, remote deletions, direct `gh pr merge`, `scripts/e2e*.sh` without `CLUSTER=` or targeting `mimic-e2e`, `mimic-e2e` cluster deletion, and release tags / `gh release create`.
  - `.agents/hooks/guard-read.sh` (`PreToolUse` on `read_file`) blocks reads of `.env*`, `.claude/settings.local.json`, and SSH/`gh`/Docker/kube credentials.
- **Policy and templates**: [`.claude/skills/deliver-feature/references/policy.md`](.claude/skills/deliver-feature/references/policy.md) applies identically to Antigravity sessions.

## Model Selection, Orchestrator, and Swarm Discipline

Follow the authoritative allocation matrix in [`docs/agents/model-allocation.md`](docs/agents/model-allocation.md):

- **Session default (Orchestrator)**: Prefer `Orchestrator (Neon)` (`gemini-pro-orchestrator-neon`: Gemini 4 Neon planner + Gemini 4 Hydrogen executor) for day-to-day feature work. Use standalone `gemini-4-neon-high` (or `claude-opus-5-6-high`) only when every intermediate step demands deep reasoning (architecture, concurrency races, security audits).
- **Custom sub-agent tiers (`agy 1.5.25`)**: Antigravity sub-agent YAML frontmatter accepts `pro` and `flash` tiers (and `invoke_subagent` also accepts `flash_lite`). Exact model IDs are not supported in sub-agent frontmatter; keep `.agents/agents/<name>/agent.md` `pro`/`flash` tiers intact as the supported schema.
  - `pro`: `architect`, `spec-writer`, `code-critic`, `security-auditor`.
  - `flash`: `rust-dev`, `ops`, `reviewer` (use `/swarm` with `gemini-4-neon-medium` or `claude-opus-5-6-medium` on high-risk/security/concurrency PRs), `ci-triage`, `repo-explorer`, `retrospective`, `agent-maintainer`.
  - **Observed runtime mapping**: In `agy 1.5.25`, `invoke_subagent` tier `pro` maps to `gemini-4-hydrogen-tiered-xhigh` and `flash` maps to `gemini-4-hydrogen-tiered-high`, and frontmatter `model:` takes precedence over `invoke_subagent(Model=...)`. When exact frontier models (`gemini-4-neon-high`, `claude-opus-5-6-high`, `gemini-4-neon-medium`) are required per role, use `/swarm` with explicit `model` pinning per worker, `Orchestrator (Neon)` for the main session, or standalone `agy --agent <name> --model <exact-id>`.
- **Swarm worker pinning**: If `/swarm` is explicitly invoked by the user, ALWAYS pass an explicit `model` per worker (`gemini-4-hydrogen-medium` / `gemini-4-hydrogen-high` for routine implementation/tests/docs; `gemini-4-neon-medium` / `claude-opus-5-6-medium` for verifiers/auditors on high-risk diffs). Never let Swarm workers silently inherit a frontier parent model.
- **Escalation & visibility**: Escalate a `flash` agent to `pro` on concurrency/untrusted-byte parsers or after 2 failed attempts, passing prior attempts and exact logs. Report agent name, provider, model/tier, selection reason, escalation status, and quota status on every substantial task.

## Worktrees, Graphify, Handovers, and Attribution

- **Isolation**: Use `invoke_subagent` with `Workspace: "share"` or `"branch"`, or dedicated Git worktrees under `.claude/worktrees/<id>` (or `.agents/worktrees/<id>`), ensuring one writer per branch/worktree. Never run `docker build`, `scripts/e2e*.sh`, or `scripts/bench.sh` from sub-agents; run them serially from the main coordinating session.
- **Graphify**: If local `graphify-out/` exists, check commit freshness (`git rev-parse HEAD` vs `graphify-out/GRAPH_REPORT.md`) before querying; see [`docs/agents/graphify.md`](docs/agents/graphify.md) and the `graphify-nav` skill.
- **Handovers & retrospectives**: Before starting, read any active handover in `docs/agents/handovers/`. Before pausing or on quota exhaustion (`agy usage`), update the handover (`session-handover` skill). After substantial tasks, run the `retrospective` skill.
- **Commit attribution**: End commits with a `Co-Authored-By` trailer naming the active model (for example `Co-Authored-By: Gemini 4 Neon <noreply@google.com>`, `Co-Authored-By: Gemini 4 Hydrogen <noreply@google.com>`, or `Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>`).
