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
- **Status**: `adopted` (in PR `#640`, merge commit `8d962c11`)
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

### IMP-005 — Check uncommitted diffs in `scripts/check-test-messages.sh` (2026-12-06)
- **Status**: `adopted` (in PR `#747`, merge commit `210bfb43`)
- **Category**: `tooling-issue`
- **Evidence**: `scripts/check-test-messages.sh origin/main` previously inspected only committed
  `origin/main..HEAD` changes, yielding false passes when workers ran it before committing
  (`#651` `ci/lint` failure).
- **Change**: Extended `scripts/check-test-messages.sh` to diff `BASE` against the working tree
  (scanning committed, staged, and unstaged `.rs` changes) plus untracked non-ignored `.rs` files,
  reading files from `git rev-parse --show-toplevel` so subdirectory runs also work. Added
  uncommitted/staged/untracked/default-base/subdir regression tests in
  `scripts/test_check_test_messages.sh`.
- **Verification**: `bash scripts/test_check_test_messages.sh` and
  `bash scripts/check-test-messages.sh origin/main` pass.
- **Revert condition**: Revert the script and test changes without affecting CI or application crates.

### IMP-009 — Deterministic `.agents/` / `.claude/` agent parity and rule-size check (2026-12-06)
- **Status**: `adopted` (in PR `#664`, merge commit `2aba6a0e`)
- **Category**: `tooling-issue`
- **Evidence**: Two independent retrospective observations (`#187` and `#189`) requested an automated
  check enforcing 1:1 parity between `.agents/agents/<name>/agent.md` and `.claude/agents/<name>.md`,
  valid YAML frontmatter, confidence reporting references, `model-allocation.md` coverage, and the
  24 KB rule-file truncation cap.
- **Change**: Added `.agents/hooks/test_guard_agent_parity.sh` (runs automatically in `ci/hooks` via
  `.agents/hooks/test_guard_*.sh` and includes 3 negative-case self-tests in `mktemp -d`), keeping
  `scripts/ci_plan.py` and `docs/SPEC.md` untouched so changes trigger only `gate_hooks` + `gate_docs`.
- **Verification**: `bash .agents/hooks/test_guard_agent_parity.sh` passes (live repo + 3 negative cases).
- **Revert condition**: Remove `.agents/hooks/test_guard_agent_parity.sh` without affecting
  application crates or runtime behavior.

---

## Proposed Improvements (Awaiting Maintainer Review)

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

### IMP-010 — Require degraded/unready-source checks in `security-auditor` pre-merge audits (2026-12-10)
- **Status**: `proposed` (Review required: maintainer; from PR `#743` / `2026-12-10--autonomous-swarm-2026-12-09-10.md` Proposal A)
- **Category**: `recurring-process-weakness`
- **Evidence**: Three security audit findings (`#718`, `#727`, `#731`) shared the same failure mode:
  failing open to a weaker rule set when a rule/policy source or cache (`MimicWorkload` cache) is
  unsynced or unready.
- **Proposed change**: Add to the `security-auditor` checklist a required check of every rule or
  policy source that can be unready (cache not synced, store empty), and require a test that runs
  the export or pin path with the source unready.
- **Verification**: The `#731` red test (pin route, unsynced cache) fails before the fix and passes
  after.
- **Revert condition**: Remove the checklist line; no code impact.

### IMP-011 — Deterministic proptest-seed and CI timing-margin check (`scripts/check-test-determinism.sh`) (2026-12-10)
- **Status**: `proposed` (Review required: maintainer; from PR `#743` / `2026-12-10--autonomous-swarm-2026-12-09-10.md` Proposal B)
- **Category**: `tooling-issue`
- **Evidence**: Four second-round review findings in the 2026-12-09–10 queue (`#696` random
  `Config::default()` proptest seed, `#700` `<150 ms` timing margin, `#707` arithmetic rounding,
  `#708` untested `div_ceil`/`None` branch).
- **Proposed change**: Add `scripts/check-test-determinism.sh` (wired into CI via
  `scripts/ci_plan.py` / `ci/hooks`) failing on `Config::default()` in proptest without a fixed
  seed and on `Duration` margins below `150 ms` in `fnd_` and `*_deadline` tests.
- **Verification**: Negative self-test in `mktemp -d` for each rule (matching
  `test_guard_agent_parity.sh`).
- **Revert condition**: Delete the script and its CI step; no runtime effect.

### IMP-012 — SHA-pin cooldown/audit coverage for Dependabot `github-actions` and named-branch check on main checkout (2026-12-10)
- **Status**: `proposed` (Review required: maintainer; from PR `#743` / `2026-12-10--autonomous-swarm-2026-12-09-10.md` Proposal C)
- **Category**: `architectural-problem`
- **Evidence**: PR `#724` pinned a 5-hour-old non-release commit SHA from `main`, bypassing
  `.github/dependabot.yml` `github-actions` cooldown (which counts release age); additionally, the
  local main checkout was left on detached HEAD (`87e8ca18`) alongside `review-733`.
- **Proposed change**: (1) Require a `security-auditor` pass or a 14-day commit age for Dependabot
  `github-actions` SHA pins that are not release tags; (2) restore a named branch on the main
  checkout before queue runs.
- **Verification**: `scripts/check-cooldown.py` fails on a SHA pin newer than 14 days without a
  release tag, with a negative test.
- **Revert condition**: Remove the check and keep `.github/dependabot.yml` as is.

### IMP-013 — Avoid secret-named parameters on Rust test helpers receiving string literals (2026-12-13)
- **Status**: `proposed` (Review required: maintainer; from `2026-12-13--autonomous-swarm-2026-12-13.md`)
- **Category**: `tooling-issue`
- **Evidence**: PR `#755` (`#462`) triggered 23 CodeQL `rust/hard-coded-cryptographic-value` alerts in
  `crates/mimic-sidecar/tests/discovery_grpc_reflection.rs` because `grpc_call(..., password: &str)`
  used a parameter named `password` for test string literals, requiring commit `4866ca2e` (`field2`)
  and an extra delta review/CI cycle.
- **Proposed change**: Document this rule in `.claude/skills/rust-proxy-dev/SKILL.md` (and/or
  extend `scripts/check-test-messages.sh` or a CodeQL-hygiene check) to warn when test helpers
  accepting string literals use parameter/variable names containing `password`, `secret`, `token`,
  or `key`.
- **Verification**: Negative self-test in `mktemp -d` confirming `grpc_call(..., password: &str)`
  with a literal is flagged while `field2: &str` passes.
- **Revert condition**: Revert doc/check edit without affecting application crates or runtime behavior.

### IMP-014 — Harden `mock_grpc_stream.rs` (`grp_44`) against 2-CPU frame coalescing (2026-12-13)
- **Status**: `proposed` (Review required: maintainer; from `2026-12-13--autonomous-swarm-2026-12-13.md`)
- **Category**: `architectural-problem`
- **Evidence**: `crates/mimic-sidecar/tests/mock_grpc_stream.rs` (`grp_44`, lines 182–185 and
  203–205) asserts per-message receive gaps (`87..=257 ms` at factor 100, `194..=364 ms` at factor
  200). On PR `#752` under 2-CPU CI contention (and earlier in `#515` under parallel workspace
  load), consecutive HTTP/2 DATA frames coalesced on client read (`0 ms` / `11 ms` gaps), failing
  the lower bound.
- **Proposed change**: Harden `grp_44` timing assertions in `mock_grpc_stream.rs` (for example
  checking total elapsed duration or cumulative timestamps `at[i] - at[0]` against the factor-scaled
  lower bound while verifying non-decreasing per-frame ordering, instead of requiring every
  consecutive pair gap to stay uncoalesced on a 2-CPU runner).
- **Verification**: Run `taskset -c 0,1 cargo test -p mimic-sidecar --test mock_grpc_stream` under
  CPU contention (`>=10` iterations) with zero coalescing flakes while preserving failure when
  pacing is removed.
- **Revert condition**: Revert the test assertion change without affecting sidecar runtime code.

### IMP-015 — Guard blocks host-reaching containers and host session commands (2026-12-22)
- **Status**: `proposed` (requested by the maintainer; adopted when the maintainer approves the PR; commit `50f34195`)
- **Category**: `tooling-issue`
- **Evidence**: an agent ran `docker run -d --privileged ... <image with CMD /sbin/init>` on the desktop;
  the container's systemd took tty1 and ended the session. Reproducible safety defect (one is enough).
- **Change**: `scripts/lib/guard-containers.py` (run by `guard-command.sh`) and one rule in `AGENTS.md` §5.
  Not covered: an image whose default CMD is an init, commands inside a script file.
- **Verification**: `test_guard_bash.sh` and `test_guard_command.sh` cases.
- **Revert condition**: it blocks routine work that has no allowed alternative; fix the rule, or revert.

### IMP-016 — Bounded issue contracts and shared run feedback (2026-12-29)

- **Status**: `proposed` — Review required: maintainer. Merge permits the explicitly enrolled five-task pilot only;
  wider adoption requires a later reviewed change setting this entry to `adopted`, with pilot evidence and commit SHA.
- **Category**: `recurring-process-weakness` (structural gap, not a measured model failure).
- **Evidence**: The repository has only a field-report issue form. Existing briefs name paths and checks,
  but no ready-task form captures interface decisions, sign-offs, conflicts and run budgets together.
  Issue #1027 spans core, reports and UI and has a provider claim newer than its “Not claimed” body text.
  The maintainer requested this proposal. No claim is made that the pilot has improved delivery yet.
- **Proposed change**: [Canonical workflow](../../.agents/workflow.md), issue/PR templates, five shared
  role skills, linked provider entrypoints, a worked example and a supervised graduation ledger.
- **Preserved**: spec-first/TDD, workspace delivery checks, two-failure Antigravity escalation,
  six-way retrospective taxonomy, provider claims, security triggers and `ship.sh` merge authority.
- **Verification**: parse YAML/frontmatter, validate new local links/anchors, inspect CI path selection,
  run existing docs/hook checks. Pilot five enrolled unclaimed tasks before wider adoption; measure refinement/reporting time,
  first-pass acceptance, escalation, review rework and CI time before changing thresholds.
- **Revert condition**: additional refinement/review effort outweighs saved execution work, or contracts
  repeatedly become stale. Revert template/skill/entrypoint changes; keep the run evidence.
- **Adoption commit**: pending. No new label provisioning, backlog migration or auto-merge is performed by this PR.
