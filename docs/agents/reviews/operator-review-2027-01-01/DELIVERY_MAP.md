# Mimic delivery map — January 1, 2027

> **Delivery roadmap updated on 2027-01-01:** The owner-approved [milestone index](milestones/README.md), [frozen issue denominator](milestones/baseline.json) and [evidence contract](milestones/EVIDENCE.md) supersede the earlier 44-issue assignment proposal below. The interactive graph, opt-in proxy spans and controlled egress gateway are now planned final-product tracks; current SPEC, P0 freeze and release authority remain unchanged. The original source review and mockups are historical evidence/design context, not revised runtime claims.

Snapshot: main `47f276ef4093322e3685e292a98b68759f0200dc`, 44 open issues and 18 open PRs. This is a proposed routing map, not a new backlog or a claim. GitHub issue state and the latest handover always win. Follow [project state](../../project-state.md), [model allocation](../../model-allocation.md), [AGENTS.md](../../../../AGENTS.md), and [policy](../../../../.claude/skills/deliver-feature/references/policy.md). Existing native sub-issues and dependencies in #1071 are authoritative. Re-read all active claims before changing ownership. This map does not replace the numbered mesh SPEC sequence or the maintainer's release decision.

## Outcome

Ship a reproducible release candidate without silently reaching a real dependency during a strict mock campaign. Finish the stable v1 security contract and record evidence of safe operation in supported environments. Keep a narrower pilot decision separate from critical production qualification. No broad scope expansion before the P0 gate; new UI/trace capabilities need explicit release-scope review.

## Milestones and views

Use the existing **First stable release** milestone (#5) for existing release blockers. G0–G3 below are execution gates, not new release tags or separate release approvals. They are allowed to overlap when no file or evidence dependency exists. Keep experiments and non-blocking improvements in a later bundle. Do not assign arbitrary deadlines; evidence, not the number of closed issues, determines progress.

A single GitHub Project, **Mimic delivery**, should read issue and PR metadata from this repository. Proposed fields: Status (Backlog / Ready / In progress / Review / Blocked / Verified / Done), Gate (G0–G4), Priority (P0–P3), Capability (Safety, Mesh, Ops, QA, UI, Docs, Observability), Risk (routine/high), Evidence (not run/partial/verified), Executor (unclaimed / actual claim; do not mirror stale provider guesses), Next action, Blocked reason. Use native milestone, labels, linked PRs and dependencies instead of storing duplicate facts. Suggested views:

| View | Filter | Group / sort |
|---|---|---|
| Ship room | open, G0–G3 | Gate, P0 before P1, blocked/ready, dependency order |
| Available work | Ready, no active claim | Priority then dependency fan-out |
| Active work | In progress or Review | Actual executor; one writer per branch, review by different worker |
| Blocked | Blocked | Blocked reason and next unblocking action |
| Qualification | G3 / #1071 children | K01–K24 evidence, exact revision and platform |
| Later | G4 | Value, risk and explicit product decision |

Use a table grouped by gate as the fallback when Projects API or fields are unavailable. Status and priority are different: P0 with a missing prerequisite is blocked, not automatically ready. A provider quota is not a product dependency.

## Full live-issue routing map

### G0 — unblock delivery and current candidate

**Exit evidence:** Required CI is trustworthy at the exact candidate; remediation or documented security disposition, verified replay/redaction regression, correct install preflight and provenance.

| Issue | Title | Priority | Actual label at snapshot |
|---|---|---|---|
| [875](https://github.com/Thaliph/mock-server/issues/875) | CI: each e2e section starts from a known state, and the slow suites get shorter | P1 | agent:gemini |
| [809](https://github.com/Thaliph/mock-server/issues/809) | e2e flake: adm_61 load Job fails with 0 requests (backoffLimit 0, pod logs not dumped) | P2 | unclaimed at snapshot |
| [1022](https://github.com/Thaliph/mock-server/issues/1022) | security: the bundled Prometheus and Grafana are on by default, but CI does not scan their images | P1 | agent:claude |
| [1023](https://github.com/Thaliph/mock-server/issues/1023) | security: record of the CVEs, and how mimic could be attacked | P1 | agent:claude |
| [1068](https://github.com/Thaliph/mock-server/issues/1068) | mock: a sample recorded before `matchHeaders` can answer in place of the one with the right header value | Not set | agent:claude |
| [1069](https://github.com/Thaliph/mock-server/issues/1069) | discovery: `redact` and `tls.exclude` of a namespace policy (`deployment: "*"`) are silently ignored | Not set | agent:claude |
| [1072](https://github.com/Thaliph/mock-server/issues/1072) | docs(install): correct webhook outage behavior and make the post-install canary mandatory in the walkthrough | P0 | agent:codex |
| [1073](https://github.com/Thaliph/mock-server/issues/1073) | ops(kubernetes): check production prerequisites before Helm install or promotion | P1 | agent:codex |
| [1083](https://github.com/Thaliph/mock-server/issues/1083) | ops: trace a main build to effective controller and sidecar images without exposing secrets | P1 | agent:codex |

### G1 — containment and first safe replay

**Exit evidence:** Canary proves real injection, current-generation mode and coverage; independent network boundary and upstream counters; first replay documented, mock tier and coverage visible.

| Issue | Title | Priority | Actual label at snapshot |
|---|---|---|---|
| [1074](https://github.com/Thaliph/mock-server/issues/1074) | ops(mock): verify a Kubernetes Deployment is fully covered before a mock campaign | P0 | unclaimed at snapshot |
| [1075](https://github.com/Thaliph/mock-server/issues/1075) | load-test: require current target injection coverage for strict isolation | P0 | unclaimed at snapshot |
| [1078](https://github.com/Thaliph/mock-server/issues/1078) | docs(mock): make real egress visible before the first replay on all three platforms | P0 | unclaimed at snapshot |
| [988](https://github.com/Thaliph/mock-server/issues/988) | mock: expose match tier breakdown per run and support lenient match thresholds | P1 | agent:gemini |
| [993](https://github.com/Thaliph/mock-server/issues/993) | compose: add preflight diagnostic for nftables and kernel permissions before startup | P1 | agent:gemini |
| [1076](https://github.com/Thaliph/mock-server/issues/1076) | ui(workloads): distinguish mode, injection coverage, ready pods and external instances | P1 | unclaimed at snapshot |
| [1077](https://github.com/Thaliph/mock-server/issues/1077) | ui: recover from read API outages and show platform-safe load test guidance | P1 | unclaimed at snapshot |
| [1082](https://github.com/Thaliph/mock-server/issues/1082) | docs(onboarding): show a first successful replay and distinguish release, main and platform prerequisites | P2 | unclaimed at snapshot |
| [1081](https://github.com/Thaliph/mock-server/issues/1081) | docs: keep repository and published wiki links working from the same sources | P2 | unclaimed at snapshot |

### G2 — secure mesh contract

**Exit evidence:** Follow the numbered secure-mesh SPEC steps; verify identity, policy, cross-namespace, workloads, stable CRD conversion, positive and negative mesh paths with approved review.

| Issue | Title | Priority | Actual label at snapshot |
|---|---|---|---|
| [927](https://github.com/Thaliph/mock-server/issues/927) | feat(mesh): mTLS data plane, modes, and operations (MTL steps 7-25) | P0 | agent:claude |
| [928](https://github.com/Thaliph/mock-server/issues/928) | feat(mesh): access rules between applications (MimicAccessPolicy, AZP steps 1-12) | P0 | unclaimed at snapshot |
| [929](https://github.com/Thaliph/mock-server/issues/929) | feat(mesh): calls between namespaces in the mesh by default (XNS steps 1-7) | P0 | unclaimed at snapshot |
| [931](https://github.com/Thaliph/mock-server/issues/931) | feat(mesh): StatefulSets in the mesh (MTL steps 21-23, STS-01 to STS-07) | P1 | unclaimed at snapshot |
| [932](https://github.com/Thaliph/mock-server/issues/932) | feat(mesh): Argo Rollouts in the mesh (MTL steps 26-27, ROL-01 to ROL-04) | P1 | unclaimed at snapshot |
| [930](https://github.com/Thaliph/mock-server/issues/930) | feat(crds): stable custom resources v1alpha1 to v1 (CRV steps 1-7) | P0 | agent:claude |
| [470](https://github.com/Thaliph/mock-server/issues/470) | Epic: the mimic mesh, gRPC and the explorer UI | P0 | unclaimed at snapshot |

### G3 — production evidence and operator acceptance

**Exit evidence:** K01–K24 register signed off against the actual candidate, including platform scope, alerts, failure recovery, performance, signed artifacts, and the maintainer's release decision.

| Issue | Title | Priority | Actual label at snapshot |
|---|---|---|---|
| [1079](https://github.com/Thaliph/mock-server/issues/1079) | monitoring: provide tested Prometheus alert examples and operator response steps | P1 | agent:codex |
| [1080](https://github.com/Thaliph/mock-server/issues/1080) | compose: verify cold HTTPS replay recovery during a controller outage | P1 | unclaimed at snapshot |
| [1084](https://github.com/Thaliph/mock-server/issues/1084) | vm: qualify the shipped archive across durable reboot, credential renewal and controller loss | P1 | unclaimed at snapshot |
| [1085](https://github.com/Thaliph/mock-server/issues/1085) | qualification(k8s): exercise real admission, rollout coverage and network containment on nodes | P0 | unclaimed at snapshot |
| [1086](https://github.com/Thaliph/mock-server/issues/1086) | qualification(mesh): measure routing, retries and withdrawal with identifiable live backends | P1 | unclaimed at snapshot |
| [1087](https://github.com/Thaliph/mock-server/issues/1087) | qualification(data): prove capture privacy, exact replay and trace continuity with synthetic canaries | P1 | unclaimed at snapshot |
| [1088](https://github.com/Thaliph/mock-server/issues/1088) | qualification(ha): measure Valkey failover, backup restore, upgrade and rollback on a disposable cluster | P1 | unclaimed at snapshot |
| [1089](https://github.com/Thaliph/mock-server/issues/1089) | qualification(load): measure useful throughput, latency and resource limits under strict isolation | P1 | unclaimed at snapshot |
| [1090](https://github.com/Thaliph/mock-server/issues/1090) | qualification(monitoring): verify six Helm dashboards, scrape discovery and alert delivery end to end | P1 | unclaimed at snapshot |
| [1091](https://github.com/Thaliph/mock-server/issues/1091) | qualification: assemble the K01–K24 evidence register and make the pilot decision reproducible | P0 | unclaimed at snapshot |
| [1071](https://github.com/Thaliph/mock-server/issues/1071) | Production readiness: qualify installation, isolation, recovery and operations across Kubernetes, Compose and VMs | P0 | unclaimed at snapshot |
| [844](https://github.com/Thaliph/mock-server/issues/844) | bench: comparative mesh performance benchmark on Online Boutique (bare vs Mimic vs Istio sidecar/ambient vs Linkerd) | P0 | unclaimed at snapshot |
| [874](https://github.com/Thaliph/mock-server/issues/874) | Release: v1.0.0-beta.1, the first complete version of mimic | P0 | unclaimed at snapshot |

### G4 — experience improvements after the P0 gate (unless expressly promoted)

**Exit evidence:** No unapproved stable-v1 scope increase. Carry planned improvements in a bundle; status/experiment items need not become release prerequisites.

| Issue | Title | Priority | Actual label at snapshot |
|---|---|---|---|
| [1007](https://github.com/Thaliph/mock-server/issues/1007) | ui: add saved filters, retention-window boundary indicators, keyboard navigation, and non-color cues | P2 | agent:gemini |
| [959](https://github.com/Thaliph/mock-server/issues/959) | sidecar: optional OpenTelemetry trace span emission (OTLP) | P2 | unclaimed at snapshot |
| [937](https://github.com/Thaliph/mock-server/issues/937) | chore(agents): .agents/agents custom subagents fail to start with read_file tool converter error | P2 | unclaimed at snapshot |
| [763](https://github.com/Thaliph/mock-server/issues/763) | Status — week of 2026-12-14 | Not set | unclaimed at snapshot |
| [877](https://github.com/Thaliph/mock-server/issues/877) | Egress gateway: one controlled exit for calls that leave the cluster | P2 | unclaimed at snapshot |
| [581](https://github.com/Thaliph/mock-server/issues/581) | Proposal: guard v0 — normalised pattern rules in the sidecar, optional sampled detect-only classifier | P3 | unclaimed at snapshot |

## Dependency and dispatch rules

Native #1071 dependencies: #1085 requires #1074, #1089 requires #1075, #1090 requires #1079; #1091 requires #1073, #1083, #1085, #1086, #1087, #1088, #1089, #1090, #1080, #1084. These are final integration/evidence gates, not blanket restrictions on writing fixtures early. The native issue graph and numbered SPEC mesh steps take precedence; #1071 and #470 are tracking epics, #874 is the release decision, not additional implementation work.

- G0: finish active #1092/#1094/#1095/#1096; inspect #1063 and #1061 exact-head failures, #1070 and #1044 current heads, #1022 scan baseline; recover evidence rather than re-run blindly.
- G1: #1074 and #1075 can be prepared separately with file boundaries; integrate coverage on the target candidate before #1085/#1089. #1078 explains the real-egress boundary; #1082 links a successful first journey. Coordinate #1076/#1077 with #1062 and #1075 with #1061. #1080 depends on a working Compose harness, coordinate with #1052.
- G2: follow #927/#928/#929/#931/#932/#930 numbered steps, not an invented parallel implementation. Independent unit and negative tests may be prepared without editing another active branch.
- G3: qualify real nodes, Compose and VM, benchmark and dashboards only on an isolated environment; never infer runtime from an API-only or mocked network test. #1091 records evidence and unresolved risks; #874 retains its explicit release and tag gate.
- G4: #1007 finishes existing usability improvements; interactive graph and native trace spans remain distinct proposals. #959 already tracks native spans and should not be duplicated.

## Definition of Ready (proposed dispatch checklist)

This checklist supplements the repository claim contract; it does not silently enroll tasks in the IMP-016 pilot or replace any existing DoR.

- [ ] User outcome, scope/non-goals, priority/gate, issue owner, and current spec/criteria (reserve new criterion ID if behavior changes).
- [ ] Dependencies linked; distinguish evidence prerequisite from a file overlap. Check exact main and existing PRs.
- [ ] File boundaries, test fixture, expected result and at least one negative control; declare needed tools/runtime and test isolation.
- [ ] Design reference/versioned PNG if UI; privacy and public-repo redaction applied; acceptance evidence is observable, not just a visual preference.
- [ ] Available executor with suitable capability and quota, one writer, reviewer independent; no active claim conflict.
- [ ] Define rollback/compatibility and stop conditions for high-risk changes.

## Definition of Done

- [ ] Specification change first, failing criterion-named test red before green, exact commands and pass/fail/not run, regression and negative proof. Where runtime is required, use the actual packaged candidate, not an inferred local stand-in.
- [ ] PR linked; inspect changes, exact-head CI and policy review/approval (security audit when required), no hidden skips. Use the existing ship script and release rules.
- [ ] Docs and public sanitized evidence: revision, artifact identity, environment, test data, expected/actual, limits, rollback, screenshots only if actual.
- [ ] Close only after evidence and review required by the issue. If blocked or waiting for approval, retain open status and next action. No provider lock-in and no self-approval.

## Quota-aware dispatch

Provider labels describe actual claims, not permanent assignments or competency. Prefer the best available capability from the existing allocation matrix; use a different worker for independent review, cross-provider when possible and required by policy. At most three code writers and one cluster coordinator. Never take an active claim merely because a provider is presumed unavailable: check the latest claim, PR, handover and actual evidence. Let the active owner checkpoint/release or ask the maintainer to authorize reassignment when the owner cannot respond. A clean handover identifies issue, alias, previous/new provider, branch and SHA, spec/test IDs, exact failed commands, worktree state, remaining work, review scope and explicit release of the claim. If no handover is available, pick another ready independent task; if critical, propose transfer with no reset/force-push/overwrite. Preserve a safe independent test or review lane. Quota reset is not a promise of availability.

## Sources

- [Production qualification](https://github.com/Thaliph/mock-server/issues/1071) and [release gate](https://github.com/Thaliph/mock-server/issues/874).
- [Audit and mockups](README.md); current [V2 explorer review](../codex-v2/README.md).
