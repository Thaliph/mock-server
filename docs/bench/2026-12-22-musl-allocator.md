# musl allocator of the VM sidecar (#586, step 9)

The VM release archive (spec §7.11, VM-15) ships a static `mimic-sidecar` for the musl target, with
the default musl allocator (mallocng). The sidecar of the image uses glibc. The maintainer decided on
2026-12-17 (decision 9 of SPEC §12.50): ship the musl allocator, measure it, and add a faster
allocator only if the numbers need it. This page is that measurement.

```sh
scripts/bench-allocator.sh <out dir>        # ROUNDS=5 RATE=200 DURATION=20s CONNECTIONS=8 CPUS=2
```

The script needs Docker only (no cluster). Its header describes the set-up.

## Conditions

| Date | Machine | Load during the run | Sources |
|---|---|---|---|
| 2026-12-22 | Intel i7-8750H @ 2.20 GHz, 12 threads, rustc 1.99.1, release profile | **not quiet**: load average 19 to 27 (builds and tests of other agents) | branch `vm/586-s9-release-archive` (v0.2.0-alpha.3) |

The load of the machine makes single runs noisy, so the two variants alternate in each of 5 rounds,
and the tables give the median of the 5 rounds. A first run of 3 rounds (load average 25) gave the
same picture.

## Proxy: the sidecar of a VM

A container plays the VM (2 CPUs, `NET_ADMIN` only). `mimic-init` with the target `host` redirects
the outbound TCP of UID 2000 to the sidecar (UID 1337, mode `discovery`). fortio, as UID 2000, calls a
fortio server in a second container over HTTP/1.1 keep-alive with 8 connections. Each round runs
20 s at 200 rps (latency), then 20 s at the highest rate (throughput). The sidecar counter
`mimic_http_requests_total{direction="outbound"}` confirms that each request went through the sidecar.

| | glibc (image) | musl (archive) | musl / glibc |
|---|---|---|---|
| 200 rps, p50 | 0.60 ms | 0.59 ms | same |
| 200 rps, p99 | 2.37 ms | 2.40 ms | same (the p99 of single runs goes from 1 to 10 ms with the load) |
| highest rate, median of 5 | 16 050 rps | 12 721 rps | 0.79 |
| highest rate, best of 5 | 17 936 rps | 16 677 rps | 0.93 |
| highest rate, p50 | 0.56 ms | 0.58 ms | same |
| RSS after the runs (VmHWM, median) | 14.5 MiB | 11.6 MiB | 0.80 |

Without the sidecar (UID 0 is not redirected), 200 rps gives p50 0.85 ms and p99 7.9 ms in the same
container: at this rate the hop of the sidecar is below the noise of the machine.

Per run (rps, p50 ms, p99 ms; no error in any run):

| Round | glibc 200 rps | musl 200 rps | glibc highest | musl highest |
|---|---|---|---|---|
| 1 | 199, 0.90, 6.38 | 199, 0.59, 2.11 | 15 700, 0.56, 2.55 | 12 721, 0.58, 2.92 |
| 2 | 199, 0.58, 1.00 | 199, 1.21, 4.99 | 17 894, 0.55, 1.85 | 8 915, 0.70, 4.19 |
| 3 | 199, 0.60, 1.97 | 199, 0.59, 1.73 | 17 936, 0.55, 1.97 | 15 375, 0.55, 2.21 |
| 4 | 199, 0.67, 4.07 | 199, 0.73, 9.85 | 13 740, 0.59, 2.99 | 11 953, 0.59, 3.01 |
| 5 | 199, 0.59, 2.37 | 199, 0.58, 2.40 | 16 050, 0.56, 2.48 | 16 677, 0.54, 1.82 |

## Pure code: the mesh benches of `mimic-core`

The criterion benches `mesh_view`, `mesh_route`, `mesh_lb` and `mesh_admission`, built for
`x86_64-unknown-linux-gnu` and `x86_64-unknown-linux-musl` in the same container (2 CPUs,
`--warm-up-time 1 --measurement-time 3`). The values are the criterion estimates. These benches also
measure the string and memory functions of the libc, not only the allocator.

| Bench | glibc | musl | musl / glibc |
|---|---|---|---|
| `mesh_lb_pick` (6 cases) | 26.5 to 66.5 ns | 29.4 to 45.1 ns | 0.68 to 1.26 (no allocation: noise) |
| `mesh_admission/admit-release` | 27.7 ns | 29.0 ns | 1.05 |
| `mesh_outlier/record-10000-50pct-ejected` | 38.6 ns | 60.8 ns | 1.58 |
| `mesh_route/select_last_100_rules` | 1.99 µs | 3.94 µs | 1.98 |
| `mesh_route/build_100_rules` | 80.9 µs | 316.6 µs | 3.91 |
| `mesh_fault/decide_16_faults_16_headers_none_holding` | 1.77 µs | 3.11 µs | 1.76 |
| `mesh_fault/decide_16_faults_16_headers_first_item_fails` | 487.6 ns | 972.0 ns | 1.99 |
| `view_1000_services_10000_endpoints` (`mesh_view`) | 18.1 ms | 27.0 ms | 1.49 |

Code that allocates in a loop is 1.5 to 4 times slower with musl. Code that does not allocate is the
same.

## Decision: keep the musl allocator

The numbers do not need a faster allocator for the first version of the VM integration:

- At the rates of the sidecar budgets (SPEC §12.19, up to 200 rps), the latency of the musl sidecar
  is the same as the glibc sidecar.
- The musl sidecar uses about 3 MiB less memory.
- The cost is at saturation: about 7 % (best of 5) to 21 % (median of 5) fewer requests per second
  on 2 CPUs. A VM gets this limit only near 10 000 rps through one sidecar (the lowest musl round
  gave 8 915 rps).
- This run measures plain HTTP/1.1 only. An external sidecar also intercepts TLS, and this page has
  no figure for that.
- The slow paths in the pure code are mesh paths: the view, the routes, the faults and the outlier
  detection. An external sidecar pulls no mesh view (§7.11), so these paths do not run on a VM.

Measure again, and add an allocator (for example `mimalloc` as the `#[global_allocator]` of the musl
build only, with the 14-day cooldown and `deny.toml`), when one of these occurs:

- mesh membership of a VM (v2, §7.11 "Out of scope") makes the mesh paths run on a VM;
- a VM user reports a throughput or CPU limit of the sidecar.
