# Retrospective Observation: 2026-12-29 — issue governance proposal

- **Task**: Maintainer-requested issue workflow proposal; no implementation issue opened.
- **Branch / base**: `agent/governance-issue-contract`, base `0dfc1b764ea00f12cba6bfe593ff894919492808`.
- **Handover**: PR body and structured run report.
- **Author**: Codex / OpenAI / GPT-6; frontier for governance and compatibility decisions.

## 14-Point Execution Review

1. **Objective**: Review the proposed issue process and prepare a shareable governance PR.
2. **Completed?**: Proposal prepared; adoption, independent review and pilot remain pending.
3. **Duration**: Not measured.
4. **Agents/models**: Codex, GPT-6, frontier; no model escalation or observed quota limit.
5. **Useful tools/skills**: GitHub connector, isolated Git worktree, worktree-isolation, retrospective,
   existing docs/hook/CI-plan checks, one-off YAML and relative-link validation.
6. **Incorrect assumptions**: The proposed `.agents/skills/` path is not the existing shared skill source.
   `.agents/skills.json` mounts `.claude/skills/`; retain it. `check-index.sh` checks image manifests, not docs links.
7. **Failures**: `[tooling-issue]` macOS `realpath` rejects `-m` in the unchanged read guard tests.
   The parity self-test also assumes GNU sed. Use the installed GNU tool paths for those tests. `[tooling-issue]` one release-notes test
   returns 127 on both this branch and untouched main: its subprocess fixes PATH to `/usr/bin:/bin`,
   which excludes this host's `sha256sum`. Record the platform prerequisite; do not weaken the test.
8. **Unnecessary retries?**: No unchanged retry. Confirmed the release failure on the base and reran read-guard
   checks with their GNU prerequisite. No production code was changed to satisfy a platform-specific test.
9. **Context/handover**: No context loss. #1027's claim label and older body text disagree; live ownership wins.
10. **Verification**: YAML/form/frontmatter/report parsing and local links pass. CI-plan suite: 74 tests pass.
    Release consistency and 19 threat-model self-tests pass; the threat-model check passes.
    Release-notes suite: 18 pass, 1 platform failure reproduced on main. Hook outcomes and remote CI are
    recorded in the PR. No Rust/e2e run: this proposal changes docs/templates only.
11. **Model fit**: Frontier was appropriate for reconciling conflicting process and authority rules.
12. **Cheaper model**: Mechanical form/link checks and later fixed-contract docs tasks can use a smaller model;
    this is a hypothesis, not a measured capability claim.
13. **Escalation benefit**: Not applicable; no model escalation.
14. **Next improvement**: Pilot five unclaimed tasks and compare total refinement/execution/review effort.
    Do not infer success from a green template parse alone.

## Agent Confidence Signals

| Agent | Task | Confidence | Gap | Proposed improvement |
|---|---|---|---|---|
| Codex | Governance compatibility | medium (80%, coverage estimate) | No completed pilot; release test assumes Linux; independent review pending | Measure five tasks before changing autonomy |

## Proposed follow-up

[IMP-016](../improvements.md#imp-016--bounded-issue-contracts-and-shared-run-feedback-2026-12-29)
records the maintainer-requested proposal and revert condition. The platform observations alone do not authorize
changes to guards, release checks or permissions. No workflow improvement is marked adopted by this observation.

## Review correction — 2026-12-29

Claude's review identified three reproducible process defects in `5986a27`: unconditional pilot entrypoints,
readiness required before the design step, and duplicate reporting without a mechanical short path.
Gemini approved that head but flagged reporting overhead. Its approval did not address those execution defects.
The correction limits obligations to enrolled tasks, restores intake → design → ready, and gives each run one report.
The CLI body mirrors the web form; environment-assigned branches remain valid. A small diff with behavior,
configuration, dependency, security or governance impact is not eligible for the mechanical short path.

This is review rework (`recurring-process-weakness` / `dor_gap`), not pilot success or an autonomy graduation.
The new verification checks form/CLI parity, policy-field coverage, pilot notices, local links and agent parity.
Both providers must review the corrected head under the maintainer's PR-specific merge decision. Earlier verdicts
remain historical evidence; they do not approve the correction. No merge is performed by this task.
