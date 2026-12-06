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

### IMP-003 — Shared command guard and `#600` edge-case fixes (`scripts/lib/guard-command.sh`)
- **Status**: `adopted` (in PR `#640`, closing `#600` via shared `scripts/lib/guard-command.sh`)
- **Category**: `tooling-issue`
- **Evidence**: GitHub issue `#600` (from PR `#599` review) identified gaps in
  `.claude/hooks/guard-bash.sh` (whole-command tag regex false positives, unguarded
  `gh release create` / `--tags` / `--follow-tags`, quoted `CLUSTER="mimic-e2e"`, and
  `export CLUSTER=...; scripts/e2e.sh` ordering).
- **Change**: Extracted the shared guard into `scripts/lib/guard-command.sh` with sequential
  `export CLUSTER=` tracking, `nohup`/`timeout`/`bash|sh` stripping, `e2e-autoscaling.sh`
  handling, and release-tag pattern fixes (`v0.2.0` blocked, `v2-ingest` allowed). Rewrote
  `.claude/hooks/guard-bash.sh` and `.agents/hooks/guard-command.sh` as thin adapters and
  extended both `test_guard_bash.sh` and `test_guard_command.sh`.
- **Verification**: `bash .claude/hooks/test_guard_bash.sh` and
  `bash .agents/hooks/test_guard_command.sh` pass with all regression cases.
- **Revert condition**: Revert via PR `#640` / Git without affecting application crates.

---

## Proposed Improvements (Awaiting Maintainer Review)

### IMP-002 — Multi-provider Claude/Antigravity parity, hooks, handovers, and model matrix (2026-12-05)
- **Status**: `proposed` (pending PR `#640` merge)
- **Category**: `recurring-process-weakness` / `tooling-issue`
- **Evidence**: Repository previously supported only Claude Code (`.claude/`), lacked Antigravity
  `PreToolUse` command/read safety guards, lacked structured per-task quota handovers (evidenced by
  manual pause comments on `#584`, `#635`, `#607`), and had no Antigravity tier/Orchestrator/Swarm
  model allocation matrix.
- **Change**: Introduced provider-neutral `AGENTS.md`, reciprocal `CLAUDE.md`/`GEMINI.md`, 10
  explicit-tier `.agents/agents/<name>/agent.md` sub-agents (0 `inherit`), `.agents/skills.json` mounting
  shared `.claude/skills/`, `.agents/hooks.json` (`guard-command.sh` + hardened `guard-read.sh`
  with traversal/search-tool checks), collision-free `docs/agents/handovers/`, and this
  evidence-based feedback loop.
- **Verification**: `agy agents` discovery, `test_guard_command.sh`, `test_guard_read.sh`,
  `test_guard_bash.sh`, and cross-file consistency audit.
- **Revert condition**: Any component can be reverted cleanly via Git without affecting application
  crates or existing `.claude/` functionality.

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

### IMP-005 — Check uncommitted diffs in `scripts/check-test-messages.sh` (2026-12-06)
- **Status**: `proposed` (Review required: maintainer)
- **Category**: `tooling-issue`
- **Evidence**: `scripts/check-test-messages.sh origin/main` inspects only committed `origin/main..HEAD`
  changes, yielding false passes when workers run it before committing (`#651` `ci/lint` failure).
- **Proposed change**: Extend `scripts/check-test-messages.sh` (or add a working-tree pass) to scan
  both `origin/main..HEAD` and uncommitted/staged diffs so sandboxed workers catch interpolated test
  assertion messages before handoff.
- **Verification**: Add a regression case with an uncommitted interpolated `assert!` and verify
  `scripts/check-test-messages.sh` fails.
- **Revert condition**: Revert the script change without affecting CI or application crates.

### IMP-006 — Run `scripts/test_ci_plan.py` when changing `include_str!` or golden files (2026-12-06)
- **Status**: `proposed` (Review required: maintainer)
- **Category**: `tooling-issue`
- **Evidence**: PR `#648` failed `ci/changes` because `deploy/helm/golden/default.yaml` (an
  `include_str!` target in Rust) was not classified as `rust` in `scripts/ci_plan.py`.
- **Proposed change**: Run `python3 -m unittest scripts/test_ci_plan.py` whenever a PR adds or
  moves a file included via `include_str!` (such as golden chart renders).
- **Verification**: `python3 -m unittest scripts/test_ci_plan.py` passes locally before push.
- **Revert condition**: Documentation/checklist only; trivially reversible.

### IMP-007 — Run `store::tests` whenever touching Valkey `:meta` fields (2026-12-06)
- **Status**: `proposed` (Review required: maintainer)
- **Category**: `recurring-process-weakness`
- **Evidence**: PR `#652` (`#621` `MRT-06`) passed targeted `mrt_06_` tests locally but broke
  `store::tests::digest` (`pul_06_the_other_meta_fields_are_what_f8_writes`) in CI.
- **Proposed change**: Require `cargo test -p mimic-controller -- store::tests` (with local Valkey)
  before push whenever a change touches Valkey `:meta` fields or `store.rs` keys.
- **Verification**: `store::tests::digest` passes locally before push.
- **Revert condition**: Checklist rule only; reversible without code impact.

### IMP-008 — Suppress `@monitor` stall pings while coordinator is parked on external CI (2026-12-06)
- **Status**: `proposed` (Review required: maintainer)
- **Category**: `recurring-process-weakness`
- **Evidence**: During the 2026-12-05–06 session, `@monitor` stall pings every ~9 minutes woke the
  coordinator while it was intentionally parked at 4–5% Gemini quota waiting on 50-minute `ship.sh`
  CI runs.
- **Proposed change**: Update the `@monitor` brief/protocol so that once `@coordinator` posts it is
  waiting on external CI or `ship.sh`, `@monitor` stays quiet until CI completes or a worker stalls.
- **Verification**: Zero spurious coordinator wakeups during `ship.sh` waits in the next `/swarm` run.
- **Revert condition**: Revert `@monitor` prompt wording without touching code.

### IMP-009 — Deterministic `.agents/` / `.claude/` agent parity and rule-size check (2026-12-06)
- **Status**: `adopted` (on branch `tooling/check-agent-parity`)
- **Category**: `tooling-issue`
- **Evidence**: Two independent retrospective observations (`#187` and `#189`) requested an automated
  check enforcing 1:1 parity between `.agents/agents/<name>/agent.md` and `.claude/agents/<name>.md`,
  valid YAML frontmatter, confidence reporting references, `model-allocation.md` coverage, and the
  24 KB rule-file truncation cap.
- **Change**: Added `scripts/check-agent-parity.sh`, wired `.agents/hooks/test_guard_agent_parity.sh`
  into `ci/hooks` (via `.agents/hooks/test_guard_*.sh`), and classified `scripts/check-agent-parity.sh`
  under `tooling` in `scripts/ci_plan.py` and `docs/SPEC.md` (`FND-10`).
- **Verification**: `bash scripts/check-agent-parity.sh`, `bash .agents/hooks/test_guard_agent_parity.sh`,
  and `python3 -m unittest scripts/test_ci_plan.py` pass.
- **Revert condition**: Remove `scripts/check-agent-parity.sh`, `.agents/hooks/test_guard_agent_parity.sh`,
  and the `TOOLING_FILES` entry without affecting application crates or runtime behavior.
