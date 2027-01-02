# Continuous security stream

This is a permanent cross-cutting workstream for Mimic, before and after stable V1. It is not a milestone, a new product feature, or a separately counted release backlog. The maintainer's release/exception authority and [shared engineering contract](../../AGENTS.md) remain unchanged. This operating proposal uses local and existing GitHub tooling; it creates no support or remediation SLA.

## One queue, one ledger, one owner

- [Open security issues](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3Asecurity) is the common entry point for Codex, Claude Code and Antigravity/Gemini. Use the existing `security` label in addition to the issue's own native milestone, priority and singular `owner:*` preference. The stream never changes issue ownership or priority automatically. An active `agent:*` label is the actual claim; do not touch an active issue or branch without documented handover. Historical rollups and their children are not separate execution effort.
- [Open security risk inventory](SECURITY_STATUS.md) is the authoritative CVE and accepted-risk ledger; [threat model](THREAT_MODEL.md), [SPEC](../SPEC.md) §11 and [security reporting policy](../../SECURITY.md) are the other source documents. Do not copy their CVE tables into a second register. Each remediation PR updates the affected entry with evidence and release status.
- [Security and P0 queue](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3Asecurity+label%3AP0), [dependency update PRs](https://github.com/Thaliph/mock-server/pulls?q=is%3Apr+is%3Aopen+label%3Adependencies), [CI actions](https://github.com/Thaliph/mock-server/actions), and [repository security](https://github.com/Thaliph/mock-server/security) are complementary views, not duplicate tasks or GitHub Projects. Access to private alerts/advisories depends on authorization.

## Responsibility across orchestrators

| Role | Responsibility |
|---|---|
| Available orchestrator (any provider) | Check the queue, active claims, pending review and expiry deadlines before selecting a task. Find existing remediation by advisory/component/digest, link duplicate scan evidence, and route free work by skills and urgency. |
| Single executor | Claim one concrete fix using repository rules, verify actual affected/released artifacts and source, make SPEC-first changes when behavior changes, and produce independently reproducible negative and positive evidence. |
| Independent security auditor / verifier | Assess reachability, relevant threats, scope and evidence at the exact candidate. Prefer cross-provider review when available, otherwise an independent authorized reviewer; do not make a provider quota a dependency. No self-approval. |
| Chef / coordinator | Maintain the cross-milestone view, follow open risks, deadlines and handovers, bring decisions to maintainer, and avoid competing claims or duplicate issue creation. |
| Maintainer | Decide temporary security acceptance, any exceptional cooldown deviation, coordinated disclosures and release decisions. No agent may extend an exception, skip a required check, or downgrade a finding solely to obtain green CI. |

## Operating cadence

Proposed working rhythm (not an externally promised SLA):

- **On every implementation session:** read relevant threats and accepted limits, check affected dependency/image pins and current security tasks. Follow the [security-review trigger list](../../.claude/skills/deliver-feature/references/policy.md#security-review-triggers).
- **Continuous / daily coordination:** check new public scanner results, advisories the maintainer has authorized, security-related CI failures and expiry dates. Escalate credible critical/exploitable or release-blocking risk immediately; otherwise report only material changes. No automatic external contact or private advisory disclosure.
- **Weekly:** one available orchestrator does the full hygiene review: pending dependency PRs, Rust/Cargo and fuzz, vendored h2 and UI, GitHub Actions, product/monitoring/Valkey/base images, artifact digests, signing, open exceptions and supported released versions. The existing Dependabot weekly schedule and 14-day cooldown are the starting policy; compare real findings and scans, not just package version counts. Do not blindly merge Dependabot PRs.
- **Monthly:** review unresolved findings and risk ageing, threat model drift, authorization/identity, capture privacy/retention, strict network isolation, ingress/egress, extension boundaries and evidence of negative cases. Correct stale risk records in a reviewed PR. See [V1 qualification and evidence](../agents/reviews/operator-review-2027-01-01/milestones/QUALIFICATION_TARGETS.md).
- **Before each candidate release:** verify actual candidate commit and signed artifact digests, applicable security scans, independent review, supported release scope, accepted risks with unexpired explicit decisions, relevant regression controls and release gate. A green CI with a narrow exception is not evidence that the underlying advisory is fixed; a patch on main is not a published fix.

## Intake, remediation and closure

1. Deduplicate by advisory or threat, affected component, pin/digest and actual fix, not by scanner job. If the same image blocks four PRs, keep one remediation and link the four failed jobs; the existing issue remains the primary record. Newly discovered vulnerabilities not yet public must go through [private disclosure](../../SECURITY.md), never a public issue or public comment.
2. Record advisory/source, affected artifact and release, observed severity and known reachability, scanner version/time and exact evidence, current status, mitigation, fixed version if known, responsible owner and next check. Use synthetic data for reproducers. Never publish exploit detail or secrets.
3. Classify **unreviewed**, **open/exposed**, **temporarily accepted**, **fixed on main**, **fixed in released artifacts**, or **not affected with evidence**. Distinguish severity from priority, and exposure from a scanner result. Support the latest release according to SECURITY.md.
4. An exception requires a maintainer decision, narrow identity/path, rationale and independently reviewed exploitability/limitation, expiry date, remediation plan and explicit follow-up. At least 48 hours before a known expiry, escalate a still-open exception. Do not extend or remove checks to manufacture a pass. If a security fix must bypass normal cooldown, use the existing explicit decision process rather than creating a permanent exception.
5. The fix is done when exact-head required checks and appropriate security review pass, the release/affected versions and ledger are up to date, the expected negative control is meaningful, and a residual risk is documented. Release authorization remains separate. Closed planning issues are not a security guarantee.

## Scope of the security stream

These V1 concerns overlap their existing milestones, but continuing security maintenance outlives them:

- **Supply chain / known risks:** #1022, #1023, `images/trivyignore.yaml`, `deny.toml`, Dependabot, CI and release signatures.
- **Strict containment / workload identity / authorization:** #1074, #1075, #1078, #1085, #1118, #927, #928, #929, #1099–1105. Existing active/unmigrated #927/#1085 remain in their current workflow, even where an issue does not yet have the filter label.
- **Data and console:** #1087, #1121, #1124; private recordings, per-tenant access, retention and audit.
- **Controlled egress:** #877, #1114–1116.
- **Request identity / bounded extension and deterministic Guard:** #581, #1126–1130; explicit auth decision and sandbox safety. A non-security Wasm hook cannot bypass security boundary.
- **Conditional risk from a regression:** #1136 is a CI defect today. If the architect demonstrates a runtime resource-limit defect, use the existing security audit and issue rather than a duplicate.

### Initial watch, January 2027

PR #1131 updates the k8s-sidecar image and removes obsolete exceptions. Its exact-head scan passed with two scoped exceptions, CVE-2026-154739 and CVE-2026-154740, listed as Open in [SECURITY_STATUS.md](SECURITY_STATUS.md) and expiring on 2027-01-20 in [trivyignore.yaml](../../images/trivyignore.yaml). Track through #1022/#1023; check upstream corrected package and pinned image, independent review and removal of exceptions, and evidence of scans on the actual candidate. This is a risk-tracking example, not acceptance by this document.

## Copyable orchestrator task

> Read AGENTS.md, the security policy, SECURITY_STATUS.md and current security workstream. Check actual GitHub issues, current main and latest supported release, open PRs, claims, scan/expiry evidence and relevant threat model. Deduplicate before any new work. Pick one free task with explicit validation and independent auditor when required; preserve owner preference, milestone and active claims. Do not alter exemptions, bypass cooldown, publish private vulnerabilities, merge or release outside the established approval process. Report exact candidate, evidence, remaining risks, next expiry and the next eligible action. Use existing tools and no unnecessary spend.
