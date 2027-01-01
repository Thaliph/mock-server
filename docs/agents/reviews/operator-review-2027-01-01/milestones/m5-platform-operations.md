# M5 — Kubernetes, Compose and VM operability

**Coordination owner:** `codex` (one coordinator; individual issue preferred owner remains singular). **Baseline:** 7 open records: 7 execution work items; remaining records are rollups, decisions or deferred/historical. [Live issue filter](https://github.com/Thaliph/mock-server/issues?q=is%3Aissue+is%3Aopen+label%3A%22milestone%3Am5-platform-operations%22) (does not include protected claims which were intentionally left unchanged at baseline; see manifest).

## Outcome and boundaries

Repeatable first run, portable sanitized assets, lifecycle recovery, HA/restore on supported platforms.

Compose/VM/Kubernetes experience and lifecycle, first replay, portability mapping, HA/Valkey restore. No full VM autonomous mesh, no public cluster or live external dependency.

## Integration prerequisites

M1 for K8s target, actual platform prerequisites. M2 for safe portable assets. Work can be parallel in isolated environments; no fake platform parity.

#1080 coordinates #1052, #1084 uses existing VM harness, #1113 separate portability feature/reproduction, #1088 and #1082 documented run. #1087 data proof and #1091 final register.

```mermaid
flowchart TB
 A[One versioned redacted asset] --> B[Validate digest and explicit mapping]
 B --> C[Kubernetes namespace]
 B --> D[Compose project]
 B --> E[VM with controller]
 C --> F[Independent receipts and replay]
 D --> F
 E --> F
 F --> G[Recovery and teardown evidence]
 H[Valkey backup and restore] --> G
```

This diagram is the target control/evidence flow, not a claim about a running environment. Existing SPEC and numbered delivery steps override abstractions.

## Full issue inventory

| Issue | Outcome | Record kind | Preferred owner | Observed claim (baseline) | Evidence prerequisite |
|---|---|---|---|---|---|
| [#993](https://github.com/Thaliph/mock-server/issues/993) | compose: add preflight diagnostic for nftables and kernel permissions before startup | execution | `gemini` | Protected `agent:gemini` | See issue / design |
| [#1080](https://github.com/Thaliph/mock-server/issues/1080) | compose: verify cold HTTPS replay recovery during a controller outage | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#1081](https://github.com/Thaliph/mock-server/issues/1081) | docs: keep repository and published wiki links working from the same sources | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#1082](https://github.com/Thaliph/mock-server/issues/1082) | docs(onboarding): show a first successful replay and distinguish release, main and platform prerequisites | execution | `gemini` | Unclaimed at baseline | See issue / design |
| [#1084](https://github.com/Thaliph/mock-server/issues/1084) | vm: qualify the shipped archive across durable reboot, credential renewal and controller loss | execution | `codex` | Unclaimed at baseline | See issue / design |
| [#1088](https://github.com/Thaliph/mock-server/issues/1088) | qualification(ha): measure Valkey failover, backup restore, upgrade and rollback on a disposable cluster | execution | `codex` | Unclaimed at baseline | See issue / design |
| [#1113](https://github.com/Thaliph/mock-server/issues/1113) | assets: qualify explicit portable authority mapping between Kubernetes, Compose and VM | execution | `codex` | Unclaimed at baseline | See issue / design |

**Owner is a routing preference, not an actual claim.** The coordinator plans the whole milestone, finds the next eligible single-owner issue, checks its latest body/PR/claim and coordinates the independent review. A provider quota is not a dependency. Never rewrite an active task. Where this milestone has a parent/rollup and split children, do not implement both parent and child in different branches.

## Definition of Ready

- [ ] Latest issue, linked design/SPEC and active claim checked. Confirm exactly one outcome, exclusions, approved scope, existing criterion IDs or reserve new ones, exact files, actual commands, test fixture, dependencies/PR overlaps, independent reviewer and security trigger.
- [ ] Define measurable thresholds before the run, including the negative controls and platform prerequisites below. Distinguish prerequisites to write a fixture from prerequisites to integrate.
- [ ] Unknown architecture/design or missing runner is explicitly blocked/pending, not ready. Follow [project state](../../../project-state.md), [AGENTS.md](../../../../../AGENTS.md) and [the standard task form](../../../../../.agents/templates/agent-task-body.md). Existing claim rule and pilot enrollment limits continue.

## Exit evidence / Definition of Done

- [ ] Unmodified supported Compose startup/restart and warm/cold HTTPS replay under controller outage, actual counters and explicit TLS error not silent fallback.
- [ ] Verified signed VM archive, actual guest reboot/renewal, controller outage, restore/removal; no relay/refuse confusion. Kubernetes/Compose/VM limits separate.
- [ ] Portable asset uses explicit approved authority mapping, digest provenance, corrupt/ambiguous mapping refusal; load and restore on supported platform only. HA/storage failover with predeclared tolerated loss and recovery bound.

**Gate:** Separate actual packaged-platform evidence; signed VM reboot/renewal, Compose cold recovery, Valkey outage/backups, explicit mapping, no live fallback, navigation checked.

- [ ] Link exact accepted SPEC/traces/tests, reviewed PR, evidence per [EVIDENCE.md](EVIDENCE.md), failure results, retest triggers, real artifact identity and safe rollback/cleanup. Do not equate closed issue or skipped CI with actual verification.
- [ ] Coordinator checks complete baseline rows and explicit exclusions, independent reviewers accept current heads and applicable security audit; only the repository ship and release processes apply. No automatic release/deploy.

[Roadmap index](README.md) · [Frozen manifest](baseline.json)


## Approved V1 scope addendum (2027-01-01)

Initial baseline count above is unchanged; +2 approved execution records, target 9 issue records in this milestone. [Addendum scope, dependency diagrams and proof](V1_SCOPE_ADDENDUM.md) and [machine-readable IDs](scope-addendum-v1.json). No active claim moved.

| Issue | Outcome | Preferred owner | New prerequisite |
|---|---|---|---|
| [#1120](https://github.com/Thaliph/mock-server/issues/1120) | qualification(upgrade): version-skew compatibility, canary and graceful drain | `codex` | See issue / original gate |
| [#1125](https://github.com/Thaliph/mock-server/issues/1125) | qualification(platform): versioned supported runtime and compatibility matrix | `codex` | See issue / original gate |

Complete the new bounded ACs and actual gate evidence on the reviewed candidate, without bypassing the existing next-RC P0 freeze or release authority. For JWT/Wasm in M3 use the separate spec/implementation/evidence ordering and security boundaries in the addendum. Ambient, multicluster and serverless are out of V1.

## Qualification inputs — 2027-01-01

Valkey is not the source of mesh endpoint selection (Kubernetes watched views); cache/sample loss acceptable by default, pinned assets only explicitly retained/exported. Verify optional persistent/HA restoration, TLS authorities distinct and safe rollback. Measure actual RTO/loss, no numeric failover SLA set yet; maintain live-path security and no hidden mock→live switch. Distinguish supported actual platform tests from simulated/unverified.

[Approved initial targets and pending limits](QUALIFICATION_TARGETS.md) · [machine-readable target](qualification-targets-v1.json).
