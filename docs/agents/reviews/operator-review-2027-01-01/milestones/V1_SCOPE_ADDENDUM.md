# V1 target extension — production sidecar mesh (approved 2027-01-01)

> **Later correction:** [M8 scope correction](M8_SCOPE_CORRECTION.md) promotes the existing #581 to V1/M3 and excludes historical #763 from all milestones. Current total remains 77, with 68 execution tasks. This approved 13-issue addendum and its original counts below are retained as history; M8 is now empty of issues.

## Change control

The maintainer approved the production gaps and bounded JWT/Wasm tracks. The original [64-record baseline](baseline.json) is immutable. This [machine-readable addendum](scope-addendum-v1.json) adds **13 execution tasks (#1118–1130)**. Combined target inventory: **77 issues at this snapshot; 67 execution tasks, 7 rollups, 1 maintainer release decision, 2 historical/deferred**. Keep changes separate from actual defect intake. No claims/PRs of active work transferred. Owners remain preferred, not live claims; exact architect paths/tests pending in new tasks before ready. This is a roadmap decision, not a normative SPEC or an authorization to merge, release or deploy.

**Explicit V1 boundary:** classic sidecar mesh; secure workload identity and mTLS, authorization policy, actual UI and proxy status/telemetry/traces, controlled egress, reproducible operating scenarios in supported Kubernetes/Compose/Linux VM, plus the eight production gaps and bounded optional JWT/Wasm capability. **Excluded: ambient, multicluster, serverless mesh expansion.** Multicluster is a later product milestone with its own design, not an implicit cross-cluster claim. No promise of parity with general-purpose Istio or arbitrary plugin ABI. Keep the existing next-RC #874 gate and no-open-P0/no-new-feature rule; final expanded V1 target includes these tracks after required candidate stabilization and reviewed SPEC decisions. The maintainer owns release/production decisions.

## Milestone counts

| Milestone | Initial scope | Approved addition | Total |
|---|---:|---:|---:|
| [m0-ci-candidate](m0-ci-candidate.md) | 6 | +0 | 6 |
| [m1-install-coverage](m1-install-coverage.md) | 7 | +1 | 8 |
| [m2-mock-fidelity](m2-mock-fidelity.md) | 6 | +1 | 7 |
| [m3-secure-mesh](m3-secure-mesh.md) | 15 | +6 | 21 |
| [m4-observability](m4-observability.md) | 11 | +2 | 13 |
| [m5-platform-operations](m5-platform-operations.md) | 7 | +2 | 9 |
| [m6-egress-gateway](m6-egress-gateway.md) | 4 | +0 | 4 |
| [m7-release-qualification](m7-release-qualification.md) | 6 | +1 | 7 |
| [m8-deferred](m8-deferred.md) | 2 | +0 | 2 |

## Approved new work (one owner per task)

| Issue | Outcome | Owner | Milestone | Prerequisite |
|---|---|---|---|---|
| [#1118](https://github.com/Thaliph/mock-server/issues/1118) | security(install): define opt-in protected enrollment and continuous containment | `claude` | [m1-install-coverage](m1-install-coverage.md) | See task / existing contract |
| [#1119](https://github.com/Thaliph/mock-server/issues/1119) | qualification(controller): control-plane scale, watch fairness and reconnect storms | `codex` | [m7-release-qualification](m7-release-qualification.md) | See task / existing contract |
| [#1120](https://github.com/Thaliph/mock-server/issues/1120) | qualification(upgrade): version-skew compatibility, canary and graceful drain | `codex` | [m5-platform-operations](m5-platform-operations.md) | See task / existing contract |
| [#1121](https://github.com/Thaliph/mock-server/issues/1121) | ui(operations): secure read-only operator console and scoped diagnostic access | `claude` | [m4-observability](m4-observability.md) | See task / existing contract |
| [#1122](https://github.com/Thaliph/mock-server/issues/1122) | qualification(gateway-api): publish supported conformance profile and reproducible results | `gemini` | [m3-secure-mesh](m3-secure-mesh.md) | See task / existing contract |
| [#1123](https://github.com/Thaliph/mock-server/issues/1123) | observability(metrics): stable RED and saturation contract, route cardinality and completion | `codex` | [m4-observability](m4-observability.md) | See task / existing contract |
| [#1124](https://github.com/Thaliph/mock-server/issues/1124) | security(data): tenant-scoped capture quotas, retention and storage isolation | `claude` | [m2-mock-fidelity](m2-mock-fidelity.md) | See task / existing contract |
| [#1125](https://github.com/Thaliph/mock-server/issues/1125) | qualification(platform): versioned supported runtime and compatibility matrix | `codex` | [m5-platform-operations](m5-platform-operations.md) | See task / existing contract |
| [#1126](https://github.com/Thaliph/mock-server/issues/1126) | mesh(jwt): define request authentication and explicit authorization contract | `claude` | [m3-secure-mesh](m3-secure-mesh.md) | See task / existing contract |
| [#1127](https://github.com/Thaliph/mock-server/issues/1127) | mesh(jwt): implement bounded opt-in validation and policy integration | `claude` | [m3-secure-mesh](m3-secure-mesh.md) | #1126 |
| [#1128](https://github.com/Thaliph/mock-server/issues/1128) | qualification(jwt): prove request identity, policy, key rotation and failure behavior | `codex` | [m3-secure-mesh](m3-secure-mesh.md) | #1127 |
| [#1129](https://github.com/Thaliph/mock-server/issues/1129) | mesh(wasm): bounded V1 extension feasibility and sandbox contract | `claude` | [m3-secure-mesh](m3-secure-mesh.md) | See task / existing contract |
| [#1130](https://github.com/Thaliph/mock-server/issues/1130) | mesh(wasm): implement and qualify one opt-in bounded non-security extension hook | `claude` | [m3-secure-mesh](m3-secure-mesh.md) | #1129 |

### Existing qualifications strengthened, not duplicated

- #1075/#1085: continuous strict load and actual injection/network control; #1118 specifies the opt-in protected enrollment profile while keeping ordinary fail-open unchanged.
- #1088/#1086/#930: storage/mesh/CRD existing scope is kept. #1120 adds mixed-version lifecycle, actual canary/drain and safe rollback; protected #930 is not modified.
- #1089/#844: data-plane capacity and cross-vendor benchmark stay distinct; #1119 adds control-plane scale/fairness and reconnect storm evidence.
- #1098/#1108/#1109/#1076/#1077/#1090: visual/operational views consume truthful existing data; #1121 secures console and #1123 supplies stable metric semantics. Active #1007/#1079 remain protected.
- #1087/#1088/#1113: privacy, store and asset evidence remain; #1124 adds multi-tenant fairness/storage governance, #1125 documents supported-platform matrix with evidence from #1080/#1084/#1085/#1086.
- #1117: qualification runner includes a repeatable one-hour sustained synthetic soak baseline (later approved target) when the environment, time budget and stop conditions are approved; record blocked/not-run if unavailable; no actual customer load or unbounded expenditure.

## Target delivery sequence (no dates)

```mermaid
flowchart TD
 B[Current candidate and required CI] --> S[Strict coverage and bounded enrollment]
 B --> C[Control-plane scale and version-skew plan]
 S --> M[Stable mTLS / policies / namespace / CRD]
 M --> G[Gateway API conformance]
 M --> J[Request authentication spec and JWT]
 M --> W[Wasm feasibility and bounded optional extension]
 S --> D[Canonical assets and tenant isolation]
 D --> P[Supported platform lifecycle and compatibility]
 C --> R[Upgrade, soak and final qualification]
 M --> R
 J --> R
 W --> R
 G --> R
 P --> R
 B --> O[Secure console / truthful telemetry]
 O --> R
 S --> E[Controlled egress gateway]
 E --> R
 R --> A[Maintainer final V1 decision]
```

Design/refinement and isolated fixtures may start in parallel; functional integration follows numbered SPEC dependencies and the P0 freeze. No ambient or multi-cluster fork.

## A bounded JWT capability, separate from workload identity

```mermaid
flowchart LR
 A[Workload connection] --> B[mTLS peer identity]
 A --> C[HTTP request JWT authentication]
 K[Approved issuer and bounded key cache] --> C
 C --> D{Verified, missing or invalid}
 D --> E[Explicit request authorization policy]
 B --> E
 E -- permitted --> F[Normal route or mock]
 E -- denied --> G[Defined 401/403 and sanitized signal]
 F --> H[Metrics and trace metadata without tokens]
```

#1126 design → #1127 opt-in implementation → #1128 actual issuer/traffic qualification. Missing credential behavior is explicit and evaluated by authorization policy; validating a signature alone is not authorization. Do not expose tokens/claims in capture or telemetry, do not implement own crypto, no dynamic untrusted key URL, no request-path network blocking on a cache miss. The operator console's authentication (#1121) is a different boundary. [Istio RequestAuthentication](https://istio.io/latest/docs/reference/config/security/request_authentication/) is a reference, not a commitment to its CRD. Exact library, policy API, supported protocols and key failure semantics require architecture and independent security review.

## A bounded, optional Wasm capability

```mermaid
flowchart LR
 A[Approved module artifact] --> B[Digest and provenance verification]
 B --> C[Restricted instance / fuel / memory / timeout]
 P[Built-in identity / authz / strict mock decision] --> E[Allowed non-security metadata hook]
 C --> E
 E --> F[Bounded approved metadata]
 E -- trap or limit --> G[Defined safe outcome]
 F --> H[Sanitized measurement]
```

#1129 design and feasibility → #1130 implement and qualify one non-security metadata extension if accepted. A runtime is meaningful overhead and supply-chain/sandbox surface, not a free feature. Define supported ABI/hook, explicitly no unrestricted file/network/WASI host access, no secrets, no ability to override built-in identity/authorization/mock isolation, signed/pinned module contract, per-request/instance limits and agreed fail behavior. Compare off/on p99, CPU, RSS and binary size; trap/timeout/bad import tests and safe rollback. If feasibility or security budget fails, document and return to maintainer rather than quietly ship unsafe extensibility. [Proxy-Wasm ABI](https://github.com/proxy-wasm/spec) and [Istio TrafficExtension](https://istio.io/latest/docs/reference/config/proxy_extensions/traffic_extension/) are useful references, not promises of compatibility.

## Evidence contract for the final target

Use [EVIDENCE.md](EVIDENCE.md), #1091 existing register, and #1117 recurring regression gate. Predeclare quantitative criteria before actual performance, upgrade, soaks and qualification runs. Control-plane scale is separate from application traffic: watchers, API/TokenReview, Valkey/cache fairness, config convergence and actual sidecar/mTLS version identities as applicable. A representative target is thousands of proxies; actual exercised scale and limitations are mandatory. Never extrapolate a benchmark beyond the measured configuration. Secure UI proof includes cross-namespace refusal and auth expiration, Gateway API proof includes official supported profile results, metrics proof includes true window data and bounded labels, storage proof includes multi-tenant fairness and purge/backup limits, and platform proof identifies supported vs not tested and explicitly unsupported. Repeated evidence remains durable and sanitized. No secret, raw traffic or live customer target.

The original #874 release decision remains the next candidate gate, not authority to claim stable expanded V1 or tag. No new issue becomes an implementation claim merely from this roadmap.


[Initial qualification targets](QUALIFICATION_TARGETS.md) define numeric objectives and lab/design separation, external destination control and Valkey recovery boundary; they do not represent measured performance.
