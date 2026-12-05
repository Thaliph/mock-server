# Agent Workflow Improvements Log

This file tracks **validated and proposed improvements** to the `mimic` multi-provider agent
engineering environment. Raw post-task evidence lives separately in `docs/agents/observations/`.

Statuses:
- `proposed`: backed by observation evidence; awaiting review before adoption.
- `adopted`: reviewed, implemented, and active (includes commit/PR reference).
- `reverted`: proved unhelpful or noisy and rolled back.

---

## Adopted Improvements

### IMP-001 — Tiered model allocation across Claude Code roles (2026-11-28)
- **Status**: `adopted` (historical baseline, PR `#583` / commit `f41bad2` & `35778fb`)
- **Category**: `inappropriate-model-assignment`
- **Evidence**: Running Opus on every feature step stalled delivery on Claude usage limits.
- **Change**: Reserved Opus for `architect`, `spec-writer` (large/risky steps only), `code-critic`,
  `reviewer`, and `security-auditor`; moved `rust-dev` and `ops` to Sonnet and `ci-triage` to
  Haiku; capped parallel writers at two.
- **Revert condition**: Revert per-role only if defect rate increases on Sonnet/Haiku steps.

### IMP-002 — Multi-provider Claude/Antigravity parity, hooks, handovers, and model matrix (2026-12-05)
- **Status**: `adopted` (onboarding migration, pending PR onto `origin/main`)
- **Category**: `recurring-process-weakness` / `tooling-issue`
- **Evidence**: Repository previously supported only Claude Code (`.claude/`), lacked Antigravity
  `PreToolUse` command/read safety guards, lacked structured per-task quota handovers (evidenced by
  manual pause comments on `#584`, `#635`, `#607`), and had no Antigravity tier/Orchestrator/Swarm
  model allocation matrix.
- **Change**: Introduced provider-neutral `AGENTS.md`, reciprocal `CLAUDE.md`/`GEMINI.md`, 10
  explicit-tier `.agents/agents/<name>/agent.md` sub-agents (0 `inherit`), `.agents/skills.json` mounting
  shared `.claude/skills/`, `.agents/hooks.json` (`guard-command.sh` + `guard-read.sh` with
  self-tests), collision-free `docs/agents/handovers/`, and this evidence-based feedback loop.
- **Verification**: `agy agents` discovery, `test_guard_command.sh`, `test_guard_read.sh`,
  `test_guard_bash.sh`, and cross-file consistency audit.
- **Revert condition**: Any component can be reverted cleanly via Git without affecting application
  crates or existing `.claude/` functionality.

---

## Proposed Improvements (Awaiting Maintainer Review)

### IMP-003 — Backport `#600` guard-bash edge-case fixes to `.claude/hooks/guard-bash.sh`
- **Status**: `proposed` (Review required: maintainer)
- **Category**: `tooling-issue`
- **Evidence**: GitHub issue `#600` (from PR `#599` review) identified 4 gaps in
  `.claude/hooks/guard-bash.sh` (whole-command tag regex false positives, unguarded
  `gh release create` / `--tags` / `--follow-tags`, quoted `CLUSTER="mimic-e2e"`, and
  `export CLUSTER=...; scripts/e2e.sh` false positive). These are already handled in Antigravity's
  `.agents/hooks/guard-command.sh`.
- **Proposed change**: Apply the same 4 fixes to `.claude/hooks/guard-bash.sh` and extend
  `.claude/hooks/test_guard_bash.sh` in a dedicated PR closing `#600`.
- **Verification**: `bash .claude/hooks/test_guard_bash.sh` passes with all new regression cases.

### IMP-004 — Add `.graphifyignore` (local) to exclude vendored `swagger-ui-bundle.js`
- **Status**: `proposed` (Review required: maintainer)
- **Category**: `tooling-issue`
- **Evidence**: `graphify-out/GRAPH_REPORT.md` shows minified tokens from
  `crates/mimic-controller/ui/vendor/swagger-ui/swagger-ui-bundle.js` (`22551`, `49568`, `Og`,
  `dk`, etc.) dominating community hubs and producing false `INFERRED` cross-links.
- **Proposed change**: Exclude `crates/mimic-controller/ui/vendor/` when refreshing local
  `graphify-out/` so Graphify indexes only mimic's own Rust, Helm, scripts, and docs.
- **Verification**: Rebuild `graphify-out/` on latest `origin/main` and verify zero
  `swagger-ui-bundle.js` hubs appear in `GRAPH_REPORT.md`.
