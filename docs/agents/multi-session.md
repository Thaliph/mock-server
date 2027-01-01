# Multi-Session and Multi-Provider Coordination Strategy

This document defines how **Claude Code**, **Google Antigravity** and **Codex**
coordinate across concurrent sessions and alternating quota handoffs on `mimic`.

---

## 1. Core Architecture: One Coordinator, Isolated Writers

- **One main coordinating session per active workstream** plans, delegates, integrates branches,
  runs machine-global verification (`docker build`, `scripts/e2e*.sh`, `scripts/bench.sh`), and
  merges via `bash .claude/skills/deliver-feature/ship.sh <pr>`.
- **Specialised sub-agents** start with clean context, narrow briefs (`policy.md`), explicit
  file-ownership boundaries, and explicit model tiers (`docs/agents/model-allocation.md`).
- **One writer per branch and per Git worktree at a time.** Never let two sessions or sub-agents
  silently edit the same file or share a mutable working directory.
- **At most three concurrent implementation writers** at once (maintainer decision of 2026-12-10),
  each in its own worktree under `.claude/worktrees/<id>` (shared worktree root ignored by
  `.gitignore` and `.git/info/exclude`) or an Antigravity `Workspace: "share"` / `"branch"`
  workspace.

---

## 2. Sequential vs Parallel Decision Matrix

| Situation | Mode | Rationale |
|---|---|---|
| Steps modify disjoint files/crates or separate GitHub issues | **Parallel** (separate branches & worktrees) | Zero merge conflict risk; fast throughput |
| Read-only tasks (exploration, code critique, PR review, CI triage, audit) alongside a writer | **Parallel** (`Workspace: "inherit"` read-only, or ephemeral detached worktree for running tests) | Safe because readers never mutate the writer's branch |
| Steps modify overlapping files, shared types in `mimic-core`, or `docs/SPEC.md` | **Sequential** | Prevents conflicting edits and broken intermediate invariants |
| Local `docker build`, `scripts/e2e*.sh`, or `scripts/bench.sh` | **Strictly Sequential (main session only)** | Shared Docker cargo cache mount, fixed ports, CPU noise, and kind cluster state |
| Feature step waiting on architect criteria or product decision | **Sequential** | Spec-first contract prevents wasted implementation |

---

## 3. Operating Mode A: Providers Working in Parallel

Providers can work simultaneously on **separate issues/branches**:

1. **Claim distinct branches & worktrees** before editing:
   - Example: Claude Code owns issue `#635` on branch `ha/635-resilient-injection` in
     `.claude/worktrees/635`; Antigravity owns issue `#607` on branch `msx/607-strict` in
     `.claude/worktrees/607`.
   - Each creates/updates its own handover file:
     - `docs/agents/handovers/635--ha-635-resilient-injection.md`
     - `docs/agents/handovers/607--msx-607-strict.md`
   - Because each handover is keyed by `<task-id>--<branch-slug>.md`, parallel sessions never
     overwrite each other's handover files.
2. **Coordinate shared machine resources**:
   - Local Valkey (`127.0.0.1:16432`) can be shared by read/unit/integration tests (started once via
     `test-valkey.sh`).
   - Never run two `docker build` or `scripts/e2e*.sh` jobs simultaneously across Claude and
     Antigravity sessions. Check `docker ps` / `kind get clusters` before starting a cluster run,
     and always pass `CLUSTER=mimic-e2e2` (or a dedicated `CLUSTER=mimic-e2e3` only if the
     maintainer explicitly allows it; never touch `mimic-e2e`).
3. **Cross-provider review advantage**:
   - A PR authored by Claude can be critiqued/reviewed/audited by Antigravity (Gemini 4 Neon), and
     a PR authored by Gemini can be reviewed/audited by Claude Code (Claude Opus 5.6), catching
     single-model blind spots while sharing the exact same `<!-- mimic-critique -->` and
     `<!-- mimic-review: APPROVE|REQUEST_CHANGES -->` markers that `ship.sh` expects.

---

## 4. Operating Mode B: Alternating Providers Across Usage/Quota Limits

Expected normal lifecycle:
`Claude works -> quota limit -> Gemini continues -> quota limit -> Claude resumes`

### Outgoing Session (Approaching or Hitting Quota Limit)

1. Stop at the cleanest atomic boundary (do not leave half-edited broken files if avoidable; if
   interrupted mid-edit, record exact dirty files in the handover).
2. Run the minimal relevant check or note explicitly `not run` — never fake green checks.
3. Commit WIP or completed step on the **feature branch** (never `main`) and push if green, or
   clearly document uncommitted state and worktree path.
4. Update `docs/agents/handovers/<task-id>--<branch-slug>.md` using the `session-handover` skill,
   setting:
   - `Status: ready-for-handover`
   - `Quota / interruption note: <provider/model hit limit at ...>`
   - `Last known Git commit: <sha>`
   - Concrete `Next recommended actions` (1–3 actionable steps).
5. If a GitHub issue tracks the task, post a 3–5 line pause comment naming the branch, commit SHA,
   and handover file (matching mimic's existing convention on `#635` and `#607`).

### Incoming Session (Resuming on the Other Provider)

1. **Do NOT rediscover the whole repo.** Read in order:
   - `AGENTS.md` + your provider guide (`GEMINI.md`, `CLAUDE.md` or [Codex](model-allocation.md#codex))
   - The task handover file `docs/agents/handovers/<task-id>--<branch-slug>.md`
   - `git -C <worktree> status -sb` and `git -C <worktree> log -n 5 --oneline`
   - Latest comments on the GitHub issue (`gh issue view <n> --comments`)
2. Verify `Last known Git commit` matches `HEAD` in the named worktree (and check if `origin/main`
   advanced).
3. Follow the [issue claim procedure](project-state.md#3-decisions-of-the-maintainer).
   Claim ownership in the handover (`Active owner`, `Provider`, `Model`, `Status: in-progress`)
   and continue directly from `Next recommended actions`.
4. Do NOT repeat already-verified steps unless new commits or failing checks invalidate them.

---

## 5. Conflict Detection and Ownership Transfer

- **Before creating or editing a worktree**: run `git worktree list` and `git status -sb`. If a
  branch is already checked out in a worktree, inspect that worktree and its handover file before
  touching it.
- **Uncommitted changes found in a worktree**: treat them as active work from another session.
  Never `git reset --hard`, `git checkout -- .`, or `git clean -fd`. Inspect `git diff` and
  consult the handover file or ask the maintainer before modifying.
- **Root checkout rule**: Keep the root checkout clean (historically kept on detached
  `origin/main` as a read reference while feature work runs in `.claude/worktrees/<id>`). Never
  switch branches in the root checkout while sub-agents or parallel sessions reference it.
- **Ownership transfer**: Explicit ownership changes happen by updating `Active owner` and
  `Status` in the task's handover file (and pushing the branch tip when changing machines).

---

## 6. Choosing Antigravity Orchestration Mechanisms

| Mechanism | When to Use on `mimic` | Model Rule |
|---|---|---|
| **Single session + Orchestrator (`Orchestrator (Neon)`)** | Default feature planning + sequential execution | Neon plans, Hydrogen executes |
| **Custom sub-agents (`invoke_subagent`)** | Standard mimic `deliver-feature` pipeline (`architect`, `spec-writer`, `rust-dev`, `ops`, `code-critic`, `reviewer`, `ci-triage`, `security-auditor`, `repo-explorer`, `retrospective`) | Explicit `pro` / `flash` / `flash_lite` tier per matrix |
| **Swarm (`/swarm`, user-invoked only)** | Broad tasks dividing cleanly across independent modules/tests with a live `@verifier` | Explicitly set `model` per worker (`hydrogen` for workers, `neon`/`opus` for high-risk verifier) |
| **Dynamic Workflow (`run_workflow`)** | Programmatic fan-out/aggregation across many files, checks, or review angles | Explicit model tier per stage in script |
| **Boost (`/boost`) / Teamwork (`/teamwork`)** | Only when explicitly requested by user for unusually hard bugs (`/boost`) or multi-milestone projects (`/teamwork`) | Monitor quota closely (`agy usage`) |
