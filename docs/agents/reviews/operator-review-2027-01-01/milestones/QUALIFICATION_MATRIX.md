# Qualification matrix — measurement definitions and maintainer inputs

**State: questions issued 2027-01-01; quantitative targets pending maintainer response.** Never infer thresholds from a historical benchmark or a chart request. Freeze the answers and test configuration before recording an eligible result. This page supplements [Evidence](EVIDENCE.md), #844 comparative benchmark, #1089 data-plane capacity, #1119 control-plane scale, #1120 upgrade, #1088 resilience, #1117 repeatable regression and #1091 existing register. No production guarantee.

| ID | Measure and unit | Where / how | Acceptance to agree |
|---|---|---|---|
| Q-LAT | P50/P95/P99 end-to-end response latency (ms); P99 overhead ms and percent | Repeat same client scenario with same workload/network/protocol/payload/concurrency/logging, bare vs Mimic modes. Start at client send, end at response complete. Compare scenario distributions: ΔP99 = P99(mesh) - P99(bare); ratio = ΔP99/P99(bare). Do not sum percentiles or claim the delta equals one proxy hop. Report error/refusal and useful RPS with the histogram. Distinguish response-head/TTFB from full completion, and gRPC stream semantics. Proxy spans and app/backend span explain component portions when instruments actually exist. | Maximum allowed ΔP99 (absolute or relative) for none/discovery/mTLS; feature-off/on tracing, capture, JWT/Wasm optional as approved; same load and success envelope. Pending. |
| Q-CAP | Nominal and burst capacity (pods, useful request/s), concurrency/stream count and duration | Controlled synthetic cluster, same operation mix, offered vs useful success, explicit refusals/misses/errors and actual attempt/receipt/terminal counts; control-plane proxy population tested separately. Candidate target for discussion: 2,600 proxies and 5,000 useful req/s (illustrative, not measured). | Nominal, burst rate/duration, success/error budget, safe stop threshold and supported fixture. Pending. |
| Q-RES | Proxy CPU (mCPU) and memory working set/RSS (MiB), idle and under load, peak/P95, throttle/OOM | Per sidecar container, actual consumption (for example cgroup/Prometheus CPU rate in cores ×1000, memory metric semantics documented), separate request/limit from consumption; include control plane/store separately. Chart baseline requests 50m/64Mi per proxy, not measured usage. Use multiple repeats, record overhead and feature mode. | CPU/RAM envelope idle and loaded at agreed Q-CAP stage, headroom/throttling/OOM limit; pending. |
| Q-CONV | Config/endpoint/policy propagation P99 and maximum (seconds) | Timestamp API object accepted/generation, controller view created, each target ready sidecar observedGeneration/effective policy or matched view applied, then synthetic data-path probe. Publish API→controller and controller→sidecar and total where measurable, population/clock method, unknown or removed targets separate. Security revoke/withdrawal is a separate stricter scenario; use independent receiver counters. | Nominal/under churn update delay, max stale allowed, revocation bound and outage behavior. Pending. |
| Q-REC | Recovery time (RTO seconds), tolerated data loss (RPO changes/records or time), useful errors/transition | Measure failure injection timestamp to stable useful success + current state. Distinguish controller/Valkey loss, restarts of running and cold proxies, cert/key revocation/restore, safe upgrade. Capture unsent reports vs durable pinned assets separately. In strict mock failure, no real fallback even if expected requests fail closed. Use actual candidate/synthetic receiver and backup checksum; restore on separate disposable environment. | RTO per failure scenario and tolerated disruption/loss by data type. Pending. |
| Q-SOAK | Sustained test duration and trend (hours, error rate, p99, CPU/RSS and store growth) | Use approved disposable environment with target stages, repeated synthetic traffic, rollout/policy changes and failure/recovery, controlled cost/stop guards. Report actual duration and drift, not a short smoke as soak. Repeat at relevant candidate change. | 24/48/72 h candidate options; predeclared growth/error/overhead and resource stop thresholds. Pending. |
| Q-ISO | Unauthorized real egress receipts | Independent network enforcement and synthetic sink counts, positive control must reach receiver, negative/strict path must remain zero; compare before/during/after churn, stale/missing coverage and mode switch. | **Zero forbidden real receipts** in claimed strict isolated scenario. No claim beyond test boundary. |
| Q-SUP | Supported combination coverage | Versioned matrix actual supported packaged Kubernetes/CNI/PSA/IPv4/6/workload/protocol, supported Linux Compose/Podman and VM/systemd/arch; declared unsupported vs unknown vs tested. | Specific required combinations to qualify before release; pending. |

## Output per run

Start and end UTC timestamp, test ID, exact candidate/image digests, environment/config identity, independent receiver counters, sample count, histogram bucket/measurement semantics, offered/useful/attempt/refusal/terminal rates, actual results and agreed bounds, exact commands and pass/fail/blocked/not-run/N/A. When N/A justify why. Distinguish hardware and runtime limits. Save versioned sanitized data and raw aggregate output, not raw user traffic. Follow [EVIDENCE.md](EVIDENCE.md).

## Maintainer answer form

```text
Q-LAT P99 overhead by mode:
Q-CAP nominal / burst:
Q-RES CPU/RAM per proxy:
Q-CONV config/revocation:
Q-REC RTO/RPO by failure and data type:
Q-SOAK duration/limits:
Q-SUP required platform/runtime matrix:
```

Record the approved values in a new dated revision, and link affected issues without modifying active claims. Do not invent missing limits or call a run eligible for those criteria until the input exists. Independent reviewer checks the selected values and scenario comparability. Do not turn a pilot recommendation into critical-production acceptance.
