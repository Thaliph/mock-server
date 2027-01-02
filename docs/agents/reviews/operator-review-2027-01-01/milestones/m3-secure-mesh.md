# M3 — Secure mesh, policy and resilience

**Coordination owner:** `claude` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 15 open records: 12 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am3-secure-mesh%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Finish current secure-mesh SPEC (identity, mTLS in modes, access rules, namespace consent, workloads, stable CRDs) and prove already-built traffic controls.

Workload identity, permissive/strict and failure behaviors, authorization report then enforce, namespace scope, StatefulSets and Argo Rollouts, CRD stability. Current routing/circuit breaking/retries/outlier/canary/mirror exist and require real evidence rather than blanket reimplementation.

## Integration prerequisites

Actual numbered MTL/AZP/XNS/CRV design steps determine ordering, not a calendar. Pure policy/consent may start ahead of strict mTLS. Runtime proof requires M1 and actual nodes.

#928 children #1099–1102 sequential; #929 children #1103–1105 follow MTL steps 11/12/15/19/25; #927/#930 active protected. #470 guided mesh verification and #1086 remain distinct. References: Istio [Circuit Breaking](https://istio.io/latest/docs/tasks/traffic-management/circuit-breaking/), Linkerd [Authorization Policy](https://linkerd.io/docs/features/server-policy/), [Retries & Timeouts](https://linkerd.io/docs/features/retries-and-timeouts/). Do not copy their default policies; use Mimic SPEC.

```mermaid
flowchart TD
 A[Workload identity and mTLS modes #927] --> B[Strict MTL Step 19]
 C[Pure access and view #1099] --> D[Report policy #1100]
 B --> D
 D --> E[Enforce and revoke #1101]
 E --> F[Promotion and rollback #1102]
 H[Namespace consent #1103] --> I[Views and route #1104]
 A --> I
 I --> J[Dial and default #1105]
 B --> J
 A --> K[StatefulSet / Rollout #931 #932]
 F --> L[Mesh qualification #1086]
 J --> L
 K --> L
 M[CRD stable #930] --> L
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#470](https://github.com/Thaliph/mock-server/issues/470) | Epic: the mimic mesh, gRPC and the explorer UI | rollup | `chef` | Unclaimed at baseline | See issue / design |
| [#927](https://github.com/Thaliph/mock-server/issues/927) | feat(mesh): mTLS data plane, modes, and operations (MTL steps 7-25) | execution | `claude` | Protected `agent:claude` | See issue / design |
| [#928](https://github.com/Thaliph/mock-server/issues/928) | feat(mesh): access rules between applications (MimicAccessPolicy, AZP steps 1-12) | rollup | `claude` | Unclaimed at baseline | See issue / design |
| [#929](https://github.com/Thaliph/mock-server/issues/929) | feat(mesh): calls between namespaces in the mesh by default (XNS steps 1-7) | rollup | `claude` | Unclaimed at baseline | See issue / design |
| [#930](https://github.com/Thaliph/mock-server/issues/930) | feat(crds): stable custom resources v1alpha1 to v1 (CRV steps 1-7) | execution | `claude` | Protected `agent:claude` | See issue / design |
| [#931](https://github.com/Thaliph/mock-server/issues/931) | feat(mesh): StatefulSets in the mesh (MTL steps 21-23, STS-01 to STS-07) | execution | `claude` | Unclaimed at baseline | See issue / design |
| [#932](https://github.com/Thaliph/mock-server/issues/932) | feat(mesh): Argo Rollouts in the mesh (MTL steps 26-27, ROL-01 to ROL-04) | execution | `claude` | Unclaimed at baseline | See issue / design |
| [#1086](https://github.com/Thaliph/mock-server/issues/1086) | qualification(mesh): measure routing, retries and withdrawal with identifiable live backends | execution | `codex` | Unclaimed at baseline | See issue / design |
| [#1099](https://github.com/Thaliph/mock-server/issues/1099) | mesh(access): steps 1–2 — pure access rules and view format 3 | execution | `claude` | Unclaimed at baseline | See issue / design |
| [#1100](https://github.com/Thaliph/mock-server/issues/1100) | mesh(access): steps 3–6 — report-only policy distribution and status | execution | `claude` | Unclaimed at baseline | #1099 |
| [#1101](https://github.com/Thaliph/mock-server/issues/1101) | mesh(access): steps 7–10 — enforce connections, HTTP and tunnel revocation | execution | `claude` | Unclaimed at baseline | #1100 |
| [#1102](https://github.com/Thaliph/mock-server/issues/1102) | mesh(access): steps 11–12 — enable enforce, qualify upgrade and rollback | execution | `claude` | Unclaimed at baseline | #1101 |
| [#1103](https://github.com/Thaliph/mock-server/issues/1103) | mesh(namespaces): step 1 — consent model, config and resolved references | execution | `claude` | Unclaimed at baseline | See issue / design |
| [#1104](https://github.com/Thaliph/mock-server/issues/1104) | mesh(namespaces): steps 2–4 — namespace views, routing and observed pull state | execution | `claude` | Unclaimed at baseline | #1103 |
| [#1105](https://github.com/Thaliph/mock-server/issues/1105) | mesh(namespaces): steps 5–7 — secure dial, cluster scope and default promotion | execution | `claude` | Unclaimed at baseline | #1104 |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] Valid/expired/unknown identity; permissive/strict modes and controller loss; actual mesh connection and negative receipt using real pods. Record certificate rotation/deadline without key material.
- [ ] Authorization report does not enforce; enforcement allows/denies correct identity/port/method and revocation affects existing tunnels per SPEC. Namespace closed/allowed/unknown, same-name services and withdrawal; no leakage.
- [ ] Use identifiable backends (2→1→0→2), observe attempts/receipts, breaker trip/recover, retries and no replay after application 5xx, route canary/mirror, timeout and no duplicate side effects. Keep resource and failure thresholds defined before runs.

**Gate:** Numbered SPEC contracts fulfilled; valid/invalid identity, strict/permissive, policy and withdrawal, existing connection handling, retry/breaker, canary/mirror, rollback with real node evidence.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)


## Approved V1 scope addendum (2027-01-01)

Initial baseline count above is unchanged; +6 approved execution records, target 21 issue records in this milestone. [Addendum scope, dependency diagrams and proof](V1_SCOPE_ADDENDUM.md) and [machine-readable IDs](scope-addendum-v1.json). No active claim moved.

| Issue | Outcome | Preferred owner | New prerequisite |
|---|---|---|---|
| [#1122](https://github.com/Thaliph/mock-server/issues/1122) | qualification(gateway-api): publish supported conformance profile and reproducible results | `gemini` | See issue / original gate |
| [#1126](https://github.com/Thaliph/mock-server/issues/1126) | mesh(jwt): define request authentication and explicit authorization contract | `claude` | See issue / original gate |
| [#1127](https://github.com/Thaliph/mock-server/issues/1127) | mesh(jwt): implement bounded opt-in validation and policy integration | `claude` | #1126 |
| [#1128](https://github.com/Thaliph/mock-server/issues/1128) | qualification(jwt): prove request identity, policy, key rotation and failure behavior | `codex` | #1127 |
| [#1129](https://github.com/Thaliph/mock-server/issues/1129) | mesh(wasm): bounded V1 extension feasibility and sandbox contract | `claude` | See issue / original gate |
| [#1130](https://github.com/Thaliph/mock-server/issues/1130) | mesh(wasm): implement and qualify one opt-in bounded non-security extension hook | `claude` | #1129 |

Complete the new bounded ACs and actual gate evidence on the reviewed candidate, without bypassing the existing next-RC P0 freeze or release authority. For JWT/Wasm in M3 use the separate spec/implementation/evidence ordering and security boundaries in the addendum. Ambient, multicluster and serverless are out of V1.


## Approved M8 reclassification — V1 Guard v0

[Scope correction](M8_SCOPE_CORRECTION.md): existing [#581](https://github.com/Thaliph/mock-server/issues/581) is now M3, priority P1, preferred `owner:claude`, execution work; no duplicate ticket. M3 current target count is 22 records (19 execution). Deterministic bounded normalized detection is the foundation, optional sampled classifier detect-only and gated on independent accuracy/resource/privacy evidence; no generic AI firewall or future agent protocol support claimed. Historical #579/#580 spike is context, not production proof. Guard cannot bypass mTLS/JWT/authorization/strict mock. Exact rule grammar, default-off/detect behavior, held-out corpus, false-positive/negative counts, resource budget and rollback must be refined; no adaptive inline blocking without reviewed explicit scope/failure policy. Coordinate #1123/#1124, #1089 and #1117; existing active mTLS/CRD claims untouched.
