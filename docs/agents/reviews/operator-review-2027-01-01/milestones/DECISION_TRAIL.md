# Issue decision trail — cold-start context

This record explains why each tracked issue is in the roadmap, the bounded alternative chosen, and where an agent can reconstruct the decision **without access to private conversation history**. It is an English, public-safe synthesis of the existing repo decisions, issue bodies and maintainer-approved V1 planning changes, not a verbatim transcript, new SPEC or evidence of behavior.

## Decision chronology

1. **2026-12-24 secure mesh decision.** The product began as discovery/capture/mock/load testing and expanded to a sidecar mesh. Existing routing, retries, breaker/outlier, admission, gateway, gRPC and monitoring were built. Stable V1 should secure the actual data path: workload identity, mTLS modes, authorization, cross-namespace contract and CRD stability. Preserve distinct next-RC release gate and SPEC.
2. **Outside-in production review, 2027-01-01:** repository and operator review identified real API-only admission (not running nodes), fail-open injection, partial/adapted Compose and a limited VM guest, ambiguous freshness/coverage and actual replay behavior. #1071 established K01–K24 and native dependencies. Choice: use existing qualification work and synthetic counters rather than equate Helm success or a code change with production readiness. Add control-plane and platform evidence separately.
3. **Operator UX / audit:** current UI/map has evidence and filters, but interaction, consistent snapshot, true metric semantics and trustworthy read-only access matter. Existing route normalization and trace pass-through are not absent; verify canonical identity and real replay, native proxy spans and explicit observed/declared distinctions. Visual mockups are illustrative, not runtime screenshots. Existing six dashboards are to be qualified, not copied from scratch.
4. **Delivery governance:** preferred owner and milestone label distinct from actual provider claim. A quota does not block a free task; never mutate an active claim. Freeze initial 64 issue denominator, avoid duplicating #1071 or numbered design steps. Add 13 explicitly approved production/JWT/Wasm execution issues as change control. User intent is a fully documented issue-to-evidence chain. No broad scope creep, no version date promise.
5. **Current V1 target:** sidecars only; secure mesh, truthful operator console, tracing, controlled egress, reproducible upgrades, scale, strict safety, tenant privacy, support matrix, bounded JWT and Wasm; Guard v0 #581 was promoted to M3 (deterministic detection, sampled classifier conditional and detect-only). Ambient, multicluster, hybrid federation, serverless and A2A/MCP/session research stay in empty implementation M8. Status #763 is historical outside the delivery plan. Current 77 records / 68 execution tasks.
6. **Agent-first handoff:** orchestrator picks eligible issue, calls architect for verification, asks only for unresolved product thresholds or capability choices. Exact allowlist/test commands are pending on some issues; never pretend they are validated. Documentation must serve cold-start agents and humans. See [Qualification matrix](QUALIFICATION_MATRIX.md) and [Agent start guide](AGENT_HANDOFF.md).

7. **Initial qualification decisions, 2027-01-01:** [versioned target record](QUALIFICATION_TARGETS.md) supplies 10 ms added E2E P99, 50 ms diagnostic threshold, fleet design target vs limited measured lab, 52m/64Mi per sidecar under declared workload, P99 config convergence <10s, one-hour sustained reference, explicit external destinations and zero forbidden real receipts. Valkey reports/mock loss tolerated by default; exact retained assets/authority/recovery distinct; no hidden live fallback. This supersedes earlier pending quantities and longer-soak proposal. Actual thresholds requiring evidence and support outcomes remain pending.

## Per-issue context

### Issue 470

[Epic: the mimic mesh, gRPC and the explorer UI](https://github.com/Thaliph/mock-server/issues/470) · m3-secure-mesh · rollup

- **Why:** The original 33 mesh/explorer items were delivered; a final guided operator trial was deliberately retained. Extending the mock tool into a mesh made real traffic behavior and safe upgrade proof essential.
- **Decision / boundary:** Do not reopen or rebuild completed M0–M6 behavior. Use the existing guided acceptance, new secure-mesh lane, #844 and #1086; close only on actual scope evidence.
- **Read first:** #469 docs/design/mimic-mesh.md; #844; #1086; #874; docs/wiki/Mesh.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 581

[guard(v0): bounded normalized pattern detection and optional sampled classifier](https://github.com/Thaliph/mock-server/issues/581) · m3-secure-mesh · execution

- **Why:** The historical model spike #580 was not viable on CPU for inline decisions. Held-out accuracy was not established for the initial pattern corpus. The maintainer later promoted bounded guard v0 to the V1 foundation, not M8.
- **Decision / boundary:** Deterministic normalized rules and explicit detection first; optional sampled classifier stays detect-only outside the request path and must prove latency/accuracy/privacy budgets. No automatic inline model block or generic WAF claim.
- **Read first:** #579 #580; M3; #1123 #1124 #1089 #1117; existing SPEC/security policy. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 763

[Status — week of 2026-12-14](https://github.com/Thaliph/mock-server/issues/763) · historical outside milestones · historical_outside_milestones

- **Why:** This is a weekly status snapshot, not an engineering deliverable.
- **Decision / boundary:** Leave normal status lifecycle and auto-close behavior alone, no milestone, no preferred owner, no execution denominator.
- **Read first:** Historical status body only. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 809

[e2e flake: adm_61 load Job fails with 0 requests (backoffLimit 0, pod logs not dumped)](https://github.com/Thaliph/mock-server/issues/809) · m0-ci-candidate · execution

- **Why:** A failed adm_61 load Job sent zero requests and lacked sufficient diagnostics in the original run; a later comment confirmed log/describe dump code and LDT-05 intentionally keeps backoffLimit=0.
- **Decision / boundary:** Diagnose actual failure with repeatable evidence; do not remove the contract or retry blindly. Classify unrelated CI baseline failures separately.
- **Read first:** Latest issue comment; scripts/e2e-load.sh; LDT-05; #875 #1089. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 844

[bench: comparative mesh performance benchmark on Online Boutique (bare vs Mimic vs Istio sidecar/ambient vs Linkerd)](https://github.com/Thaliph/mock-server/issues/844) · m7-release-qualification · execution

- **Why:** Mimic must quantify the cost of the new sidecar/mesh compared with no mesh and established sidecar alternatives. A historical harness PR was merged without benchmark measurements; a small adapted lab is not a fair comparison.
- **Decision / boundary:** Use the existing dedicated-host comparable methodology, repeated configurations and actual useful RPS; distinguish workload logging, gateway, encryption and overhead. Ambient may be a benchmark comparison only if still explicitly authorized; it is not Mimic V1 architecture. No customer load.
- **Read first:** #885; docs/bench/mesh-comparison.md; #1089; #1119; #874. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 874

[Release: v1.0.0-beta.1, the first complete version of mimic](https://github.com/Thaliph/mock-server/issues/874) · m7-release-qualification · release_decision

- **Why:** The existing first-beta release gate explicitly required no open required P0, Compose CI, benchmark, artifact verification, three install paths and maintainer authorization; release names need SemVer ordering.
- **Decision / boundary:** Keep release decision separate from feature implementation, pilot suitability and expanded V1 target. No tag/merge/deployment authority from roadmap. Exact-head green CI, dry-run, signed artifacts, explicit residual risk.
- **Read first:** Issue comments; docs/agents/project-state.md; #1091 #1117 #470 #844; V1 scope addendum. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 875

[CI: each e2e section starts from a known state, and the slow suites get shorter](https://github.com/Thaliph/mock-server/issues/875) · m0-ci-candidate · execution · protected active claim at snapshot: `agent:gemini`

- **Why:** Current e2e lanes can couple suites and obscure first failure; PR #1063 was observed with a real mock-suite failure and cancelled jobs.
- **Decision / boundary:** Stabilize isolated suite baselines and failure reporting instead of interpreting cancelled/skipped checks as pass or endlessly rerunning. Existing active claim and PR remain.
- **Read first:** #1063; scripts/ci_plan.py; AGENTS.md; #809; M0. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 877

[Egress gateway: one controlled exit for calls that leave the cluster](https://github.com/Thaliph/mock-server/issues/877) · m6-egress-gateway · rollup

- **Why:** The north-south gateway already exists, but controlled outbound entry/exit was a distinct planned feature. Strict mock protection must not be inferred from proxy routing alone.
- **Decision / boundary:** Use one explicit egress boundary and design first. Children #1114–1116 define protocol/identity/containment, implement one approved path, then prove it; do not implement this parent concurrently or claim universal mediation.
- **Read first:** docs/wiki/Gateway.md; #967 #1078; #1114–#1116; V1 planning. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 927

[feat(mesh): mTLS data plane, modes, and operations (MTL steps 7-25)](https://github.com/Thaliph/mock-server/issues/927) · m3-secure-mesh · execution · protected active claim at snapshot: `agent:claude`

- **Why:** The secure-v1 decision requires workload-bound identity and mTLS with compatible modes before strict policy. Main had MTL steps 1–12 in progress and an audit PR; the published beta must not be advertised as already secure.
- **Decision / boundary:** Do not duplicate active numbered MTL implementation or replace internal identity contract. Prove certificate issuance/renewal, trust rotation, permissive/strict, stale/offline behavior, and identity coverage; dependencies on access and namespace steps follow SPEC.
- **Read first:** docs/design/mesh-security.md; SPEC §7.13; #1044 #928 #929 #930. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 928

[feat(mesh): access rules between applications (MimicAccessPolicy, AZP steps 1-12)](https://github.com/Thaliph/mock-server/issues/928) · m3-secure-mesh · rollup

- **Why:** Strong transport identity alone does not control which applications or methods can access a receiver. The approved AZP design is already numbered; report-only is necessary before enforcement.
- **Decision / boundary:** Keep parent rollup; implement #1099→#1100→#1101→#1102 per AZP design and MTL strict prerequisites. JWT later supplies authenticated request identity, not a bypass of peer authorization.
- **Read first:** docs/design/access-rules.md; SPEC §7.14; #927 #1099–#1102 #1126–#1128. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 929

[feat(mesh): calls between namespaces in the mesh by default (XNS steps 1-7)](https://github.com/Thaliph/mock-server/issues/929) · m3-secure-mesh · rollup

- **Why:** Cross-namespace calls currently rely on explicit destinations/consent. Maintainer approved cluster-open default with explicit closure only when secure mesh prerequisites hold.
- **Decision / boundary:** Implement original XNS steps, not arbitrary cross-cluster discovery. #1103→#1104→#1105 respect MTL steps and stable consent boundaries; default promotion ships with required MTL step 25.
- **Read first:** docs/design/mesh-namespaces.md; SPEC §7.15; #927 #1103–#1105. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 930

[feat(crds): stable custom resources v1alpha1 to v1 (CRV steps 1-7)](https://github.com/Thaliph/mock-server/issues/930) · m3-secure-mesh · execution · protected active claim at snapshot: `agent:claude`

- **Why:** Stable CRD API depends on the mTLS/access/namespace fields. Repeated changes to v1alpha1 would otherwise force user migrations without compatibility guarantee.
- **Decision / boundary:** Follow CRV steps and keep the active claim. Qualify conversion, compatibility and rollback against actual old/new candidate versions; do not move a schema change ahead of required fields.
- **Read first:** SPEC §7.16; #927 #928 #929 #1120. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 931

[feat(mesh): StatefulSets in the mesh (MTL steps 21-23, STS-01 to STS-07)](https://github.com/Thaliph/mock-server/issues/931) · m3-secure-mesh · execution

- **Why:** Stateful workloads are part of approved secure V1 but database client-IP semantics matter. Existing decision opts in through the pod template label; preserve named StatefulSet identity and warning.
- **Decision / boundary:** Implement source STS steps 21–23 only; no blanket mesh membership or automatic interception of all databases. Test opt-in, negative non-selected and supported routing/identity.
- **Read first:** docs/design/mesh-security.md §10/14; #927 #1086 #1125. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 932

[feat(mesh): Argo Rollouts in the mesh (MTL steps 26-27, ROL-01 to ROL-04)](https://github.com/Thaliph/mock-server/issues/932) · m3-secure-mesh · execution

- **Why:** Argo Rollouts are a supported target in the intended secure mesh; they must follow the approved same selection rules as Deployments.
- **Decision / boundary:** Use MTL 26–27 and prerequisite steps 5/11/17; validate actual canary and non-selected path. Do not invent a separate rollout controller or modify active MTL work.
- **Read first:** docs/design/mesh-security.md §14/15; #927 #1086 #1125. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 937

[chore(agents): .agents/agents custom subagents fail to start with read_file tool converter error](https://github.com/Thaliph/mock-server/issues/937) · m0-ci-candidate · execution

- **Why:** The mechanism for custom agent startup can fail before work begins because of the recorded converter error. It affects agent delivery, not product networking.
- **Decision / boundary:** Reproduce exact minimal definition/versions; document upstream incompatibility or fix bounded configuration, no broad permission weakening or fictitious successful launch.
- **Read first:** Issue error and reproduction; .agents/agents; .agents/workflow.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 959

[sidecar: optional OpenTelemetry trace span emission (OTLP)](https://github.com/Thaliph/mock-server/issues/959) · m4-observability · rollup

- **Why:** Application trace propagation already exists (#876); a proxy absent from actual trace backend is a distinct product gap. The maintainer later planned native opt-in spans within final V1.
- **Decision / boundary:** Do not redo propagation or equate it with native spans. Parent #959 rolls up spec #1110, implementation #1111 and actual proof #1112; default off, bounded export and privacy.
- **Read first:** docs/wiki/Monitoring.md; #876 #1110–#1112; V1 scope addendum. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 988

[mock: expose match tier breakdown per run and support lenient match thresholds](https://github.com/Thaliph/mock-server/issues/988) · m2-mock-fidelity · execution · protected active claim at snapshot: `agent:gemini`

- **Why:** Strict versus lenient match quality needed visibility and load-test thresholds. Current implementation PR #1061 was observed with failed tests, so existing scope remains in-flight.
- **Decision / boundary:** Preserve active claim and reproduce actual failure; clarify match tier breakdown and explicit lenient acceptance without relabeling a fallback as exact or disabling strict isolation.
- **Read first:** #1061 #1068 #1087 #1107; SPEC mock/load criteria. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 993

[compose: add preflight diagnostic for nftables and kernel permissions before startup](https://github.com/Thaliph/mock-server/issues/993) · m5-platform-operations · execution · protected active claim at snapshot: `agent:gemini`

- **Why:** Compose depends on supported kernel redirect and capability configuration. A sandbox adaptation is not a supported product install; preflight must distinguish rootless/operator environments.
- **Decision / boundary:** Keep existing active preflight PR #1052, provide read-only diagnostics and actionable limits instead of modifying host firewall or weakening isolation. #1080 owns recovery, #1125 matrix.
- **Read first:** #1052; docs/wiki/Docker-Compose.md; #1080 #1125. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1007

[ui: add saved filters, retention-window boundary indicators, keyboard navigation, and non-color cues](https://github.com/Thaliph/mock-server/issues/1007) · m4-observability · execution · protected active claim at snapshot: `agent:gemini`

- **Why:** Existing explorer usability needs saved filters, retention boundaries and non-color/keyboard cues. The interactive graph is a different task.
- **Decision / boundary:** Preserve #1062 and do not duplicate saved filters or change active branch. Use truthful freshness and accessible UI; #1098 owns graph interactions after dependency contracts.
- **Read first:** #1062 #1076 #1077 #1098 #1108 #1109. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1022

[security: the bundled Prometheus and Grafana are on by default, but CI does not scan their images](https://github.com/Thaliph/mock-server/issues/1022) · m0-ci-candidate · execution · protected active claim at snapshot: `agent:claude`

- **Why:** Bundled monitoring images need security scanning; a shared chart-image failure was observed even on existing main, blocking unrelated PR integration.
- **Decision / boundary:** Keep active security owner and separate baseline issue from code regression. Apply real scan/disposition per policy; never disable a scanner to obtain green CI.
- **Read first:** #1092 #1094 #1095; docs/security; AGENTS.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1023

[security: record of the CVEs, and how mimic could be attacked](https://github.com/Thaliph/mock-server/issues/1023) · m0-ci-candidate · execution · protected active claim at snapshot: `agent:claude`

- **Why:** Security findings and accepted threat limitations must remain traceable for a product observing real traffic.
- **Decision / boundary:** Preserve active security owner. Verify finding applicability, remediation/risk and evidence without publishing exploit details or sensitive data. Not a substitute for independent security review.
- **Read first:** docs/security; AGENTS.md; #1022; #1071. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1068

[mock: a sample recorded before `matchHeaders` can answer in place of the one with the right header value](https://github.com/Thaliph/mock-server/issues/1068) · m2-mock-fidelity · execution · protected active claim at snapshot: `agent:claude`

- **Why:** Historical samples recorded before header-aware matching can give a wrong exact result. Header matching support exists; this is a compatibility/correctness gap.
- **Decision / boundary:** Do not reconstruct the matcher or edit active #1070. Test recorded old and new samples and explicit exact/lenient/refusal semantics; no upstream real call in strict fixture.
- **Read first:** #1070 #986 #989 #988 #1087 #1107. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1069

[discovery: `redact` and `tls.exclude` of a namespace policy (`deployment: "*"`) are silently ignored](https://github.com/Thaliph/mock-server/issues/1069) · m2-mock-fidelity · execution · protected active claim at snapshot: `agent:claude`

- **Why:** Namespace wildcard policy may ignore redaction or TLS exclusions. Capture in production makes silent policy differences unacceptable.
- **Decision / boundary:** Keep existing active claim; prove namespace policy/override precedence and negative control using synthetic markers, do not disclose secrets or infer full privacy from one case.
- **Read first:** #985 #1087 #1107 #1124; SPEC discovery policy. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1071

[Production readiness: qualify installation, isolation, recovery and operations across Kubernetes, Compose and VMs](https://github.com/Thaliph/mock-server/issues/1071) · m7-release-qualification · rollup

- **Why:** Outside-in production review found actual API-only admission, adapted Compose and partial VM evidence; chart rendering did not qualify real nodes. A 24-case register was established to avoid reactive issue growth.
- **Decision / boundary:** Parent rollup and source for existing native links; use explicit bounded pilot vs critical-production decision, keep child scopes and evidence register. #1117 reuses later; approved new qualification tracks are linked but do not edit active children.
- **Read first:** #1091 #1117 #1085–#1090 #1080 #1084; existing K01–24. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1072

[docs(install): correct webhook outage behavior and make the post-install canary mandatory in the walkthrough](https://github.com/Thaliph/mock-server/issues/1072) · m1-install-coverage · execution · protected active claim at snapshot: `agent:codex`

- **Why:** Documented webhook refusal was inaccurate: it intentionally fails open and missing sidecars can make real calls. Fresh injection canary is required in onboarding.
- **Decision / boundary:** Correct documentation and targeted regression only in active PR #1092; no unsolicited default webhook policy change. Actual node and strict protection are separate #1085/#1075/#1118.
- **Read first:** #1092; deploy/helm/mimic/templates/webhook.yaml; #1073 #1074 #1085. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1073

[ops(kubernetes): check production prerequisites before Helm install or promotion](https://github.com/Thaliph/mock-server/issues/1073) · m1-install-coverage · execution · protected active claim at snapshot: `agent:codex`

- **Why:** Rendered production chart succeeded but actual storage, monitors, CNI and release ownership can differ. Operators need a repeatable read-only preflight.
- **Decision / boundary:** Use existing active #1094; check prerequisite failures and report unknown honestly, do not prepare/delete infrastructure. Actual canary and CNI proof separate.
- **Read first:** #1094; docs/wiki/Install.md; #1072 #1083 #1085. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1074

[ops(mock): verify a Kubernetes Deployment is fully covered before a mock campaign](https://github.com/Thaliph/mock-server/issues/1074) · m1-install-coverage · execution

- **Why:** ModeApplied/ready alone can be misleading with zero, Pending or stale pods. A strict operator needs actual current UID coverage.
- **Decision / boundary:** Read-only guard for one deployment rather than invent a new controller policy. Current generation and all replicas; negative missing/mixed/unknown; actual independent egress proof #1085.
- **Read first:** #966; SPEC coverage; #1075 #1085 #1118. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1075

[load-test: require current target injection coverage for strict isolation](https://github.com/Thaliph/mock-server/issues/1075) · m1-install-coverage · execution

- **Why:** Strict preflight #967 already guards TCP/passthrough/mirror but coverage can disappear after a run starts. A point-in-time pass is insufficient.
- **Decision / boundary:** Protect start AND continued generator eligibility with reconciliation and bounded abort/cleanup; prove zero forbidden receipts with independent enforcement, preserve ordinary fail-open.
- **Read first:** #967 #1074 #1085 #1118; controller loadtest reconcile; #1089. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1076

[ui(workloads): distinguish mode, injection coverage, ready pods and external instances](https://github.com/Thaliph/mock-server/issues/1076) · m1-install-coverage · execution

- **Why:** A user-facing workload view conflated desired mode, current mode, coverage, ready pods and external instances.
- **Decision / boundary:** Expose measured independent states and freshness, do not make a UI count a containment guarantee; reuse #966/operational guard. Coordinate active explorer UI, keep read-only.
- **Read first:** #966 #1074 #1075 #1007/#1062. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1077

[ui: recover from read API outages and show platform-safe load test guidance](https://github.com/Thaliph/mock-server/issues/1077) · m4-observability · execution

- **Why:** Read API outage returned bare errors and platform UI suggested unsupported load actions. Operators need truthful degraded and disabled states.
- **Decision / boundary:** Show stale/empty/unavailable distinctly and safe platform guidance rather than fake zeros or accidental platform parity. Coordinate existing UI features before edits.
- **Read first:** #1007 #1076 #1098 #1109; docs/wiki/Reading-the-API.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1078

[docs(mock): make real egress visible before the first replay on all three platforms](https://github.com/Thaliph/mock-server/issues/1078) · m1-install-coverage · execution

- **Why:** Real egress may remain in none/discovery/mock for unmeshed/opaque/TLS/passthrough paths. A first successful replay does not imply containment.
- **Decision / boundary:** Document actual supported boundaries and positive/negative receiver counter, transport modes and safe rollback on all platforms; no unsafe unsupported guarantees, no feature duplication.
- **Read first:** #967 #1072 #1074 #1075 #1085 #1087 #1118; docs/wiki/Mock-mode.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1079

[monitoring: provide tested Prometheus alert examples and operator response steps](https://github.com/Thaliph/mock-server/issues/1079) · m4-observability · execution · protected active claim at snapshot: `agent:codex`

- **Why:** Prometheus alerts/recovery steps were missing from chart baseline; actual user reports need actionable failure signals. Local rule proof is not delivery on a real collector.
- **Decision / boundary:** Keep active #1096 and verify rule positive/negative; #1090 owns actual scrape/dashboards/receiver end-to-end. Preserve existing labels and no customer telemetry.
- **Read first:** #1096; docs/wiki/Monitoring.md; #1090 #1123. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1080

[compose: verify cold HTTPS replay recovery during a controller outage](https://github.com/Thaliph/mock-server/issues/1080) · m5-platform-operations · execution

- **Why:** Warm proxy recovery differed from cold HTTPS during controller outage in an adapted lab, with upstream unchanged; not a full supported Compose proof.
- **Decision / boundary:** Use unmodified supported network rules, retained state and synthetic positive/negative counters; preserve fail-closed HTTPS and record recovery, distinguish supported Linux runtimes.
- **Read first:** #993/#1052; #1084 #1125; docs/wiki/Docker-Compose.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1081

[docs: keep repository and published wiki links working from the same sources](https://github.com/Thaliph/mock-server/issues/1081) · m5-platform-operations · execution

- **Why:** A repository/wiki navigation link failed during operator walkthrough; broad possible link-count findings were not confirmed. First-time users need a truthful runnable guide.
- **Decision / boundary:** Validate actual canonical repo and published wiki source links, avoid mass speculative URL rewrites; record exact checked/broken targets and fix with scoped docs.
- **Read first:** docs/wiki; scripts/publish-wiki.sh; #1082. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1082

[docs(onboarding): show a first successful replay and distinguish release, main and platform prerequisites](https://github.com/Thaliph/mock-server/issues/1082) · m5-platform-operations · execution

- **Why:** A first-time operator must be able to identify installed release/main and get one successful replay without guessing config. Earlier findings showed ambiguous readiness/platform limitations.
- **Decision / boundary:** Use supported platform start-to-finish installation and explicit version prerequisites; require positive replay and controlled miss/cleanup with safe boundaries, not a fabricated universal quickstart.
- **Read first:** #1072 #1073 #1078 #1080 #1084 #1125. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1083

[ops: trace a main build to effective controller and sidecar images without exposing secrets](https://github.com/Thaliph/mock-server/issues/1083) · m0-ci-candidate · execution · protected active claim at snapshot: `agent:codex`

- **Why:** A version string did not identify actual running binary because production overlays use image digests. Qualification requires actual artifact identity.
- **Decision / boundary:** Keep active #1095; prove local/CI build commit to deployed controller/sidecar/init image identity without credentials. Never trust a tag or rendered chart alone.
- **Read first:** #1095; #874 #1091; signed-release docs. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1084

[vm: qualify the shipped archive across durable reboot, credential renewal and controller loss](https://github.com/Thaliph/mock-server/issues/1084) · m5-platform-operations · execution

- **Why:** The prior VM trial used local binaries and a memory-backed QEMU guest; did not prove archive, durable reboot, renewal or real controller identity.
- **Decision / boundary:** Test signed archive on supported guest/runtime, reboot and credential renewal/controller loss; distinguish simulated vs real listener and unsupported VM mesh federation. Don't alter host.
- **Read first:** #586 #1080 #1088 #1125; docs/wiki/VM.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1085

[qualification(k8s): exercise real admission, rollout coverage and network containment on nodes](https://github.com/Thaliph/mock-server/issues/1085) · m1-install-coverage · execution

- **Why:** Previous K8s trial had real API/admission but no running nodes; no proof of actual CNI or sidecar interception. Fresh coverage matters.
- **Decision / boundary:** Disposable real-node fixture; positive and forbidden receipts, admission interruption and actual recovery; no API-only pass; #1074/#1075/#1118 are guard contracts.
- **Read first:** #1074 #1075 #1078 #1118 #1125; docs/wiki/Install.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1086

[qualification(mesh): measure routing, retries and withdrawal with identifiable live backends](https://github.com/Thaliph/mock-server/issues/1086) · m3-secure-mesh · execution

- **Why:** EndpointSlice changes showed controller view membership, not actual replica receipts or resilience. Existing routing/retry/breaker implementation should be verified, not rewritten.
- **Decision / boundary:** Two identifiable live backends and withdrawal sequence, retry vs app 5xx, breaker/recovery, canary/mirror, approved namespace refs. New mTLS/policy and extensions have their own lanes.
- **Read first:** #470 #927 #929 #1122 #1120; docs/wiki/Mesh.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1087

[qualification(data): prove capture privacy, exact replay and trace continuity with synthetic canaries](https://github.com/Thaliph/mock-server/issues/1087) · m2-mock-fidelity · execution

- **Why:** Two synthetic marker redaction cases and import default-denial are narrow proof. Cross-protocol exact replay, retained assets, history and application trace delivery need direct evidence.
- **Decision / boundary:** Actual supported HTTP/HTTPS/gRPC and explicit TCP behavior, positive/negative controlled receipts, store lifecycle and redaction, real collector. New matcher fixes/tenant governance and trace exporter separate.
- **Read first:** #1068 #1069 #1106 #1107 #1113 #1124; #959 trace track. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1088

[qualification(ha): measure Valkey failover, backup restore, upgrade and rollback on a disposable cluster](https://github.com/Thaliph/mock-server/issues/1088) · m5-platform-operations · execution

- **Why:** Observed 503 in store loss and Compose volume reuse do not qualify HA or authority recovery. Valkey/CA backups are operational prerequisites.
- **Decision / boundary:** Real isolated failover, RPO/RTO, sequenced writes, restore pinned asset/identity, rollback and supported placement. #1120 owns mixed-version lifecycle; no destructive test on customer cluster.
- **Read first:** #1083 #1084 #1119 #1120; Operations/Install; #1091. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1089

[qualification(load): measure useful throughput, latency and resource limits under strict isolation](https://github.com/Thaliph/mock-server/issues/1089) · m7-release-qualification · execution

- **Why:** Small sequential functional runs do not establish sustainable load, resource envelope or production safety. Product benchmark and control-plane load are distinct.
- **Decision / boundary:** Predeclare traffic, latency and resource thresholds, compare bare/none/discovery and mTLS/features when available, use useful requests and independent upstream counters; separate cross-vendor #844 and control-plane #1119.
- **Read first:** #1075 #844 #1119 #1123 #1117; qualification questionnaire. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1090

[qualification(monitoring): verify six Helm dashboards, scrape discovery and alert delivery end to end](https://github.com/Thaliph/mock-server/issues/1090) · m4-observability · execution

- **Why:** Six dashboard files and a local lab alert did not prove actual Grafana query, Prometheus Operator scrape or receiver delivery.
- **Decision / boundary:** Run actual bundled and external monitoring cases on synthetic traffic; missing vs zero, alert firing/resolved. Metrics semantics #1123; #1079 owns alert implementation.
- **Read first:** #1079 #983 #1123; docs/wiki/Monitoring.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1091

[qualification: assemble the K01–K24 evidence register and make the pilot decision reproducible](https://github.com/Thaliph/mock-server/issues/1091) · m7-release-qualification · execution · protected active claim at snapshot: `agent:codex`

- **Why:** Qualification decision needs exact candidate and K01–24 row evidence; API-only/partial runs or version strings cannot sign off runtime.
- **Decision / boundary:** Preserve active register checker and separate valid complete failed register from eligible release. #1117 will reuse this for repeatability; no automatic release or inflated confidence.
- **Read first:** #1071 K01–24; native dependencies; #874 #1117; EVIDENCE.md. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1098

[ui(map): interactive service topology, consistent snapshot and edge investigation](https://github.com/Thaliph/mock-server/issues/1098) · m4-observability · rollup

- **Why:** Existing map uses SVG/JSON and has filter/freshness work; actual operator needs connection investigation, not a fake graph of counts. The visual mockup is illustrative.
- **Decision / boundary:** Parent only; #1108 bounded same-snapshot graph, #1109 UI interaction and access, #1121 secure console, #1123 truthful metrics. No duplicate saved filter work or fabricated p95/RPS.
- **Read first:** Four review mockups; #1007 #1076 #1077 #1108 #1109 #1121 #1123. Use current issue's original prerequisites, comments and linked PR before claiming.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1099

[mesh(access): steps 1–2 — pure access rules and view format 3](https://github.com/Thaliph/mock-server/issues/1099) · m3-secure-mesh · execution

- **Why:** The parent already defines a pure access logic and format 3 contract; start with independently testable pure code and no controller/sidecar mutation.
- **Decision / boundary:** Build the pure access decision and the versioned view representation specified by the parent, with deterministic results. No controller/sidecar work.
- **Read first:** docs/design/access-rules.md §7, docs/SPEC.md §7.14; crates/mimic-core/src/mesh.rs, mesh/view.rs, mesh/tests_view_v2.rs. Prerequisite/overlap: Parent #928 indicates steps 1–2 can start now; coordinate shared view format with active #927/#1044.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1100

[mesh(access): steps 3–6 — report-only policy distribution and status](https://github.com/Thaliph/mock-server/issues/1100) · m3-secure-mesh · execution

- **Why:** Report-only policy distribution is safer before enforcement; old/new status and view compatibility matter. MTL strict prerequisite is explicit.
- **Decision / boundary:** Deliver format-3 negotiation, controller/CRD report-only workflow, status and readiness semantics. Do not enforce traffic in this work.
- **Read first:** docs/design/access-rules.md §7; docs/SPEC.md §7.14; crates/mimic-controller/src/mesh/{convert,hub,status,watch}.rs (read only until allowlist), crates/mimic-core/src/mesh/view.rs. Prerequisite/overlap: Parent requires MTL step 19 strict; do not start implementation before #927's specific prerequisite is verified. Coordinate #930 schema and #1044.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1101

[mesh(access): steps 7–10 — enforce connections, HTTP and tunnel revocation](https://github.com/Thaliph/mock-server/issues/1101) · m3-secure-mesh · execution

- **Why:** Enforcement changes actual data-plane behavior. Verified policy distribution and peer identity must precede connection/request checks and revocation.
- **Decision / boundary:** Enforce authorized identities and exact request policy at the receiver; apply revocation and caller/load enforcement. Keep report behavior compatible.
- **Read first:** docs/design/access-rules.md §7 and threat model; docs/SPEC.md §7.14; existing sidecar receiver and route matching sources; crates/mimic-core/src/mesh/route.rs. Prerequisite/overlap: MTL step 19 and report distribution verified; #927 active owner not transferred.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1102

[mesh(access): steps 11–12 — enable enforce, qualify upgrade and rollback](https://github.com/Thaliph/mock-server/issues/1102) · m3-secure-mesh · execution

- **Why:** Enforce configuration must not be exposed until behavior proven; enablement and rollback/upgrade evidence are a separate step.
- **Decision / boundary:** Enable the already-specified enforce configuration only after the prior data-plane evidence. Qualify rollout and downgrade; publish operator docs.
- **Read first:** docs/design/access-rules.md §7; docs/SPEC.md §7.14; docs/wiki; existing e2e harness / Helm config. Prerequisite/overlap: All prior #928 steps and MTL prerequisites; #930 conversion compatibility.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1103

[mesh(namespaces): step 1 — consent model, config and resolved references](https://github.com/Thaliph/mock-server/issues/1103) · m3-secure-mesh · execution

- **Why:** Cluster-open default was a specific decision; formalize consent/config behavior without premature cross-namespace traffic enablement.
- **Decision / boundary:** Implement only the pure consent function and configuration/render contract; do not enable cluster-wide routing yet.
- **Read first:** docs/design/mesh-namespaces.md §6; docs/SPEC.md §7.15; crates/mimic-core/src/mesh/tests_consent.rs; controller mesh config. Prerequisite/overlap: Step 1 per parent can start independently; align public schema with #930.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1104

[mesh(namespaces): steps 2–4 — namespace views, routing and observed pull state](https://github.com/Thaliph/mock-server/issues/1104) · m3-secure-mesh · execution

- **Why:** Remote namespace routes/views need correct lookup and bound; preserve names and consent across cache states before dial promotion.
- **Decision / boundary:** Implement hub and views with bounded requested namespaces, route resolution and sidecar pull/loading; no enabling cluster-default in this task.
- **Read first:** docs/design/mesh-namespaces.md §5/6; docs/SPEC.md §7.15; crates/mimic-controller/src/mesh/{hub,table,watch}.rs; core view. Prerequisite/overlap: Parent requires MTL steps 11–12 for these steps; verify landed contract on main and coordinate #927/#1044.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1105

[mesh(namespaces): steps 5–7 — secure dial, cluster scope and default promotion](https://github.com/Thaliph/mock-server/issues/1105) · m3-secure-mesh · execution

- **Why:** Secure dialing/fallback and default switch depend on numbered MTL prerequisites; do not migrate default before strict proof.
- **Decision / boundary:** Complete dial semantics and metrics; qualify and enable the approved default with explicit closure/rollback. Do not implicitly change network policy semantics.
- **Read first:** docs/design/mesh-namespaces.md §6; docs/SPEC.md §7.15; relevant common dial / mesh metrics; #1086 qualification. Prerequisite/overlap: MTL steps 15,19 and ship together with step25 per #929. #928 access rules are not replaced; #1086 verifies overall path.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1106

[discovery: verify one canonical endpoint identity across dynamic IDs and protocols](https://github.com/Thaliph/mock-server/issues/1106) · m2-mock-fidelity · execution

- **Why:** Numeric/UUID normalization already exists; canonical identity mismatches across protocol, declaration and bounded report absorption are hypotheses to reproduce, not grounds for wholesale replacement.
- **Decision / boundary:** Prove canonical route identity is consistent across discovery and export/import/matching. Existing #986 heuristic and declarations already work; reproduce gaps before changing semantics.
- **Read first:** docs/SPEC.md discovery and mock criteria (exact IDs pending); crates/mimic-core/src/discovery/{template,paths,report,egress}.rs; crates/mimic-core/src/mock/index.rs; #986 #1087. Prerequisite/overlap: Coordinate #1068/#1070 and #988/#1061; no overlapping edits while claims active. #1087 remains end-to-end qualification.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1107

[mock: verify exact tier fidelity for incomplete and structured requests](https://github.com/Thaliph/mock-server/issues/1107) · m2-mock-fidelity · execution

- **Why:** A matched route does not establish exact request or complete data. Incomplete/ambiguous inputs need explicit tier and privacy semantics; reproduce actual defect before changes.
- **Decision / boundary:** Prove that an exact match is not claimed for ambiguous/incomplete request representations. Clarify explicit ignore/wildcard and lenient behavior; do not change route recognition silently.
- **Read first:** docs/SPEC.md mock matching sections; crates/mimic-core/src/mock/{signature,index}.rs; discovery/schema.rs, volatile.rs; #1068 #988 #1087. Prerequisite/overlap: Revalidate #1068 and #988 active changes before implementation. This is separate correctness scope, no new matching feature until reproduced.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1108

[ui(map): one bounded topology snapshot and truthful edge details](https://github.com/Thaliph/mock-server/issues/1108) · m4-observability · execution

- **Why:** Current graph and detail can be fetched separately; one truthful bounded snapshot prevents mixed freshness and fake rates. Do not implement browser navigation in same task.
- **Decision / boundary:** Establish a single graph/detail read model; keep existing authz, freshness and retention behavior. Do not implement pan or zoom here.
- **Read first:** crates/mimic-controller/src/ui.rs and ui/tests/map.rs; crates/mimic-core/src/ui/map.rs; existing #973 and #1007/#1062; visual in #1098. Prerequisite/overlap: Coordinate #1076/#1077/#1062; read before touching UI assets. G4 feature track after existing P0 freeze.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1109

[ui(map): accessible interactive service graph and connection investigation](https://github.com/Thaliph/mock-server/issues/1109) · m4-observability · execution

- **Why:** A real operator should select a node or edge and follow route/asset/trace evidence; keep accessible existing filters and no product screenshots inferred from mockups.
- **Decision / boundary:** Render approved topology snapshot as navigable graph; selectable node/edge details and links to endpoints/assets/telemetry where present.
- **Read first:** crates/mimic-controller/ui/mimic.js; ui tests; #1098 mockup, #1076/#1077/#1007; Kiali and Linkerd topology docs. Prerequisite/overlap: Respect #1007 and active #1062. Integrate after agreed read model.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1110

[observability(traces): specify opt-in proxy span contract and privacy budget](https://github.com/Thaliph/mock-server/issues/1110) · m4-observability · execution

- **Why:** Header pass-through #876 is implemented, not native spans. Define separate opt-in span contract and privacy budget before adding exporter.
- **Decision / boundary:** Resolve the additive product/SPEC change for optional OTLP-native proxy spans. No implementation in this design task.
- **Read first:** docs/PRODUCT.md, docs/SPEC.md, docs/wiki/Monitoring.md, #876 #959; OpenTelemetry HTTP semantic conventions and Istio trace overview. Prerequisite/overlap: Current no-native-spans contract remains until product scope is recorded/approved; preserve context pass-through. Plan requested; no merge/tag approval.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1111

[observability(traces): bounded asynchronous opt-in OTLP proxy instrumentation](https://github.com/Thaliph/mock-server/issues/1111) · m4-observability · execution

- **Why:** Native tracing is a potentially expensive sidecar feature; bounded async execution and default-off preserve availability.
- **Decision / boundary:** Implement the accepted span contract using existing runtime/proxy patterns; no broad dashboard overhaul.
- **Read first:** docs/design/proxy-spans.md proposed in predecessor; crates/mimic-sidecar/tests/trace_fields.rs; crates/mimic-runtime and red.rs; OTel semantic conventions. Prerequisite/overlap: Accepted spec, dependency and security review. Coordinate #1087 (pass-through) and #1090 (monitoring) without touching their scope.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1112

[qualification(traces): prove proxy spans, causality and collector failure on real flows](https://github.com/Thaliph/mock-server/issues/1112) · m4-observability · execution

- **Why:** Only collector receipt/parentage and outage tests prove native span value, not headers or config validation alone.
- **Decision / boundary:** Repeatably qualify proxy appearance in actual trace backend on packaged candidate. Do not duplicate exporter implementation.
- **Read first:** #959/#876/#1087/#1090; docs/wiki/Monitoring.md; OTel trace semantics; #1098 trace visual. Prerequisite/overlap: Instrumentation must be merged and candidate identities verified; requires supported collector runtime, not a customer's tenant.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1113

[assets: qualify explicit portable authority mapping between Kubernetes, Compose and VM](https://github.com/Thaliph/mock-server/issues/1113) · m5-platform-operations · execution

- **Why:** Existing versioned asset import does not automatically solve service authority differences across supported environments; test explicit mapping and refuse ambiguity.
- **Decision / boundary:** Investigate and specify bounded explicit destination mapping for one versioned sanitized mock asset. Reuse existing import/export; no VM mesh expansion or automatic discovery federation.
- **Read first:** docs/wiki/Multi-environment.md, #709 #1087; crates/mimic-controller/src/ui/asset_import.rs and ui/tests/asset_import.rs; core discovery/asset paths. Prerequisite/overlap: #1087 data lifecycle qualification remains evidence owner; #1080/#1084 platform recovery. No implicit live fallback.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1114

[mesh(egress): define gateway threat model, traffic boundary and supported protocol contract](https://github.com/Thaliph/mock-server/issues/1114) · m6-egress-gateway · execution

- **Why:** Existing north-south gateway and strict mock are separate; decide supported egress protocols, identity and independent boundary before implementation.
- **Decision / boundary:** Make the previously parked gateway a deliberate design track. Bound the feature to controlled external dependency paths; decide reuse of existing gateway/sidecar without implementing it yet.
- **Read first:** docs/PRODUCT.md, docs/SPEC.md, existing docs/design/mimic-mesh.md, crates/mimic-core/src/gateway.rs; #877 #967 #1078; Istio egress gateway and Linkerd policy docs. Prerequisite/overlap: Do not change existing P0 release gate or promise all outbound calls are intercepted. Product decision to plan, final protocol scope pending design.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1115

[mesh(egress): implement one approved controlled exit path and operator status](https://github.com/Thaliph/mock-server/issues/1115) · m6-egress-gateway · execution

- **Why:** Approved egress scope must prevent surprise fallback; deliver one supported path, not arbitrary routing platform.
- **Decision / boundary:** Implement one bounded protocol path from approved gateway design; keep sidecar interception and mock safety explicit. Split any additional protocol into its own approved issue if genuinely required by design.
- **Read first:** proposed docs/design/egress-gateway.md from predecessor; crates/mimic-core/src/gateway; controller gateway; sidecar route; Gateway API references. Prerequisite/overlap: Approved protocol contract, mesh security prerequisites from design, current P0 gate and policy review.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1116

[qualification(egress): prove gateway containment, recovery and bypass limits](https://github.com/Thaliph/mock-server/issues/1116) · m6-egress-gateway · execution

- **Why:** A gateway configuration alone does not prove universal mediation; actual network enforcement, receiver counts and failure recovery required.
- **Decision / boundary:** Prove the supported gateway path on real nodes with independent enforcement and synthetic receivers; test outage/rollback. No new proxy functionality.
- **Read first:** #877 #1074 #1075 #1085; approved egress design; existing e2e gateway and mock strict qualification. Prerequisite/overlap: Gateway implementation landed, qualification environment and independent confinement available.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1117

[qualification: make the release evidence register a repeatable regression gate](https://github.com/Thaliph/mock-server/issues/1117) · m7-release-qualification · execution

- **Why:** One-off qualification quickly becomes stale. Reuse #1091 checker and runtime lanes with immutable candidate identity and explicit retest policy; no duplicate register or auto-release.
- **Decision / boundary:** After #1091 and qualification commands exist, make their sanitized outputs reproducible for subsequent candidate revisions. This is ongoing integration and lifecycle, not another K01–K24 register.
- **Read first:** #1091 checker and #1071 K01–K24; #1083 provenance; scripts/ci_plan.py, .agents/workflow.md and AGENTS.md; existing release/qualification scripts. Prerequisite/overlap: #1091 checker and qualifying inputs #1085–#1090 #1080 #1084; #875 CI stabilization. Fixture design can start, integration after contracts. No scheduled customer tests.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1118

[security(install): define opt-in protected enrollment and continuous containment](https://github.com/Thaliph/mock-server/issues/1118) · m1-install-coverage · execution

- **Why:** The normal webhook intentionally fails open. Optional protected enrollment is a product boundary decision beyond generator-only strict coverage; preserve ordinary availability.
- **Decision / boundary:** Define and prove one optional protected-enrollment profile for explicitly selected strict namespaces/workloads. Keep the existing default fail-open admission policy and availability behavior; align with #1074/#1075 coverage and independent enforcement. Do not promise universal interception.
- **Read first:** docs/wiki/Operations.md#pods-without-a-sidecar; docs/wiki/Security.md#accepted-limits; #967 #1074 #1075 #1078 #1085; Linkerd HA https://linkerd.io/docs/features/ha/; Istio security https://istio.io/latest/docs/ops/best-practices/security/. Prerequisite/overlap: Coordinate #1074/#1075/#1085; implementation requires the protected profile design and existing strict isolation contract. Existing fail-open default remains unchanged.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1119

[qualification(controller): control-plane scale, watch fairness and reconnect storms](https://github.com/Thaliph/mock-server/issues/1119) · m7-release-qualification · execution

- **Why:** Per-sidecar benchmarks cannot show controller watcher/reconnect/TokenReview/cache fairness or endpoint churn at fleet scale; measure separately, no extrapolated capacity.
- **Decision / boundary:** Measure control plane independently from data-plane throughput (#1089/#844). Build a reproducible synthetic load/churn scenario for thousands of proxies; report supported capacity, not extrapolated guarantees.
- **Read first:** docs/wiki/Operations.md#scaling-the-controller; docs/wiki/Mesh.md#configuration; docs/wiki/Security.md#mesh; controller mesh hub/watch/metrics sources; #1083 #1088 #1089 #844; Istio performance https://istio.io/latest/docs/ops/deployment/performance-and-scalability/. Prerequisite/overlap: Independent synthetic fixture design now; final runtime on exact #1083 artifacts with M1 protections, mTLS variant after #927. #1088 storage HA and #1089 data-plane load are distinct.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1120

[qualification(upgrade): version-skew compatibility, canary and graceful drain](https://github.com/Thaliph/mock-server/issues/1120) · m5-platform-operations · execution

- **Why:** Storage recovery and CRD conversion exist as separate tasks, but mixed control/data versions, streaming drain and canary rollback need explicit actual runtime qualification.
- **Decision / boundary:** Define and rehearse a supported controller/data-plane version-skew matrix and zero-surprise rolling upgrade/recovery sequence. Complement #1088 storage/CA recovery and #930 CRD conversion rather than redo them.
- **Read first:** docs/wiki/Install.md#upgrade; docs/wiki/Operations.md#shutdown and upgrades; #930 #927 #1088 #1086; old closed #115/#93/#188 as historical context; Linkerd upgrade https://linkerd.io/docs/tasks/upgrade/index.html; Istio canary https://istio.io/latest/docs/setup/upgrade/canary/. Prerequisite/overlap: Coordinate #930/#927 active work, #1088 Valkey/authority restore and #1083 provenance. Real integration requires reviewed supported version combinations.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1121

[ui(operations): secure read-only operator console and scoped diagnostic access](https://github.com/Thaliph/mock-server/issues/1121) · m4-observability · execution

- **Why:** Controller UI is loopback/port-forward oriented with existing read authz. Production console needs an approved authenticated access pattern and safe namespace audit, not a parallel identity platform.
- **Decision / boundary:** Specify and deliver one supported production console access pattern for controller UI/API, using existing read authorization (#1003). Prefer an approved external OIDC/auth proxy or existing identity mechanism; do not build a parallel identity platform or expose loopback UI publicly.
- **Read first:** docs/wiki/Reading-the-API.md#reaching-it; docs/wiki/Security.md#rbac; #1003 #1076 #1077 #1098 #1108 #1109; Kiali https://istio.io/latest/docs/ops/integrations/kiali/ and Istio analyze https://istio.io/latest/docs/ops/diagnostic-tools/istioctl-analyze/. Prerequisite/overlap: Design auth boundary before any Service/ingress exposure. Coordinate #1007/#1062 active UI; no write into other branches. Reuse existing RBAC; frontend diagnostic presentation follows MAP-A.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1122

[qualification(gateway-api): publish supported conformance profile and reproducible results](https://github.com/Thaliph/mock-server/issues/1122) · m3-secure-mesh · execution

- **Why:** Gateway API usage is not evidence of official conformance; select supported profiles/features and publish real test results without general compatibility claim.
- **Decision / boundary:** Validate the actual supported Gateway API subset, including service mesh HTTPRoute and ingress controller, against official conformance tests where applicable; no full conformance claim beyond passing profile/features.
- **Read first:** docs/wiki/Gateway.md, docs/wiki/Mesh.md, #470 #1086 #930; Gateway API official https://gateway-api.sigs.k8s.io/docs/conformance/. Prerequisite/overlap: Requires actual supported Kubernetes nodes and Gateway API CRDs, M1 fixture and #930 version freeze for final report. Existing gateway functionality not reimplemented unless deficit is reproduced.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1123

[observability(metrics): stable RED and saturation contract, route cardinality and completion](https://github.com/Thaliph/mock-server/issues/1123) · m4-observability · execution

- **Why:** Existing RED metric may be response-head timing; do not silently relabel as full completion. Attempts/terminal, gRPC and bounded caller/route dimensions must be semantically stable.
- **Decision / boundary:** Define one backward-compatible metrics semantics contract consumed by UI and Grafana. Preserve existing response-head (TTFB) series; add or qualify measured completion and terminal gRPC outcomes as required. No fabricated graph rates.
- **Read first:** docs/wiki/Monitoring.md and Operations.md; crates/mimic-sidecar/src/red.rs; core proxy authority metrics; #977 #983 #1090 #1108 #1111; Linkerd proxy metrics https://linkerd.io/docs/reference/proxy-metrics/; Istio observability https://istio.io/latest/docs/concepts/observability/. Prerequisite/overlap: Coordinate #977 baseline, active #1079 alerting and #1090 dashboard evidence; #1108 consumes this contract without inventing fields. Span pipeline #1110–1112 separate.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1124

[security(data): tenant-scoped capture quotas, retention and storage isolation](https://github.com/Thaliph/mock-server/issues/1124) · m2-mock-fidelity · execution

- **Why:** Existing capture redaction/store bounds do not automatically prove tenant fairness or encrypted storage/purge. Source documented limits drive synthetic test and explicit responsibility.
- **Decision / boundary:** Define and prove tenant/namespace boundaries for capture, asset access and store budgets. Preserve explicit redaction and privacy limits, prevent one busy namespace from silently exhausting every other namespace. Do not imply encryption-at-rest or anonymization not provided.
- **Read first:** docs/wiki/Security.md#accepted-limits; docs/wiki/Operations.md#retention; core discovery/store.rs and controller Valkey; #1087 #1088 #987 #1003 #1113. Prerequisite/overlap: #1087 covers content redaction/replay privacy, #1088 HA/store recovery; this track covers multi-tenant fairness, retention policy and at-rest responsibility. Coordinate existing data control implementations.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1125

[qualification(platform): versioned supported runtime and compatibility matrix](https://github.com/Thaliph/mock-server/issues/1125) · m5-platform-operations · execution

- **Why:** A supported K8s feature cannot imply Compose/VM parity or every CNI/workload/runtime version. Versioned actual evidence matrix prevents false claims.
- **Decision / boundary:** Publish a versioned support contract and repeatable compatibility matrix for sidecar mode Kubernetes, supported Linux Compose/Podman and systemd VM. Consume existing lane evidence; do not re-run every possible combination or promise full capability parity.
- **Read first:** docs/wiki/Install.md#requirements, Docker-Compose.md#not-in-this-version, VM.md, Mesh.md; #1085 #1086 #1080 #1084 #931 #932 #1113 #1091; Kubernetes NetworkPolicy https://kubernetes.io/docs/concepts/services-networking/network-policies/ and Pod Security https://kubernetes.io/docs/concepts/security/pod-security-standards/. Prerequisite/overlap: Consumes existing real runtime lanes not duplicate. Author matrix and scenario design now; final evidence requires current packaged versions. Coordinate #1091 active register without edits.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1126

[mesh(jwt): define request authentication and explicit authorization contract](https://github.com/Thaliph/mock-server/issues/1126) · m3-secure-mesh · execution

- **Why:** Workload mTLS proves peer identity, not end-user JWT. Add separate request auth and explicit authorization contract; no custom crypto/unsafe key discovery.
- **Decision / boundary:** Plan the V1 bounded HTTP request authentication extension. Distinguish workload mTLS identity from end-user JWT identity; use existing MimicAccessPolicy integration after approved design. JWT is not OIDC login for the operator console, not an issuer or token introspection service.
- **Read first:** docs/PRODUCT.md later/no JWT (scope now planned); docs/SPEC.md §7.14 and docs/design/access-rules.md; #928 #1100–1102; Istio RequestAuthentication https://istio.io/latest/docs/reference/config/security/request_authentication/ and AuthorizationPolicy https://istio.io/latest/docs/reference/config/security/authorization-policy/. Prerequisite/overlap: Design can start after checking actual access policy path; implementation integrates after accepted #928 receiver enforcement and agreed product scope. No existing JWT validator claimed.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1127

[mesh(jwt): implement bounded opt-in validation and policy integration](https://github.com/Thaliph/mock-server/issues/1127) · m3-secure-mesh · execution

- **Why:** JWT validation must follow reviewed issuer/key/algorithm/time/policy boundaries and preserve built-in workload enforcement; default-off and no token exposure.
- **Decision / boundary:** Implement the accepted request authentication contract with a maintained verified library and controlled key source, disabled by default; integrate verified claims with approved explicit authorization checks. No independent JWT authz bypass or full external auth system.
- **Read first:** proposed docs/design/request-jwt.md from V1-JWT-SPEC; existing access rules/receiver pipeline and #928; maintained library selection pending dependency/cooldown policy. Prerequisite/overlap: Approved SPEC, actual authorization pipeline merged, #930 CRD compatibility and security review. Do not implement before current P0 gate allows feature additions.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1128

[qualification(jwt): prove request identity, policy, key rotation and failure behavior](https://github.com/Thaliph/mock-server/issues/1128) · m3-secure-mesh · execution

- **Why:** A valid unit signature is insufficient to qualify actual receiver policy and key rotation/outage; test local controlled issuer, rejected actual receipts and privacy.
- **Decision / boundary:** Repeatably qualify optional JWT behavior on actual packaged sidecars with a local synthetic issuer/key server and two controlled workloads; no new validator implementation.
- **Read first:** approved request JWT design; #928/#927, #1086, #1087, #1117 and V1-JWT implementation successor. Prerequisite/overlap: Actual merged validation policy and real protected runtime, approved issuer configuration, no actual external IdP. Existing #1087 data privacy proof is distinct and can consume sanitized evidence.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1129

[mesh(wasm): bounded V1 extension feasibility and sandbox contract](https://github.com/Thaliph/mock-server/issues/1129) · m3-secure-mesh · execution

- **Why:** General Wasm extensibility is costly and broad; a small non-security metadata hook requires measured feasibility, signed/pinned module contract and sandbox first.
- **Decision / boundary:** Evaluate a minimal opt-in WebAssembly extension path for V1; choose an initial non-security use case (e.g. allowlisted metadata classification), before promising general Proxy-Wasm compatibility. No arbitrary plugin execution in production or runtime code yet.
- **Read first:** docs/PRODUCT.md, docs/SPEC.md, AGENTS.md layering and dependency policy; Istio TrafficExtension https://istio.io/latest/docs/reference/config/proxy_extensions/traffic_extension/; Proxy-Wasm ABI https://github.com/proxy-wasm/spec; Wasmtime docs https://docs.rs/wasmtime/latest/wasmtime/trait.ResourceLimiter.html. Prerequisite/overlap: V1 planned bounded optional feature; feasibility/security and performance budget gate before any dependency or runtime hook. No general plugin marketplace and no ambient.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

### Issue 1130

[mesh(wasm): implement and qualify one opt-in bounded non-security extension hook](https://github.com/Thaliph/mock-server/issues/1130) · m3-secure-mesh · execution

- **Why:** Implement only accepted bounded opt-in hook; hostile guest imports/time/memory and failure controls must not bypass built-in auth/mTLS/strict mock. If budget fails, retain blocked evidence.
- **Decision / boundary:** Only if V1-WASM-SPEC is accepted and measured budget feasible: deliver one restricted WebAssembly hook and an example trusted module. No arbitrary user-supplied full L7 filter host, no ability to override security or mock routing, no production activation by default.
- **Read first:** approved docs/design/wasm-extension.md from V1-WASM-SPEC, repo dependency/security policy; Proxy-Wasm reference; current sidecar runtime code; #1089 performance; #1117 repeatable evidence. Prerequisite/overlap: Accepted spec, dependency checks and signed/pinned module contract, measured feasibility and reviewer independence. No feature delivery before current P0 stabilization; M3 security invariants must remain intact.
- **Evidence:** original AC/DoR/DoD remains primary. [Evidence contract](EVIDENCE.md) and [qualification metrics](QUALIFICATION_MATRIX.md); if pending, refine with architect before coding.

