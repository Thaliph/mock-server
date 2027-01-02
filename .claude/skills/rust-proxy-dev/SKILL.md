---
name: rust-proxy-dev
description: >-
  Project-specific Rust, networking, HTTP/1, HTTP/2, gRPC, TLS, and service-mesh development and
  debugging runbook for mimic. Use when implementing or debugging code in crates/ or fuzz/.
---

# Mimic Rust Proxy & Mesh Development

## Purpose

Capture the concrete Rust workspace conventions, async/networking invariants, Valkey test setup,
flake reproduction, and fuzzing gates specific to `mimic` so both Claude and Gemini agents avoid
recurring CI failures.

## Activation Conditions

- Editing or debugging any crate under `crates/` (`mimic-core`, `mimic-runtime`, `mimic-sidecar`,
  `mimic-controller`, `mimic-init`, `mimic-load`, `mimic-trust`, `mimic-mesh-tls`) or `fuzz/`.
- Writing spec-driven Rust unit, property, or integration tests.
- Investigating a Rust test flake, panic, memory issue, or HTTP/gRPC/TLS proxy bug.

## Required Context

- Relevant section of `docs/SPEC.md` and acceptance criterion IDs (`§12`).
- Step spec comment (`<!-- mimic-step-spec: <n> step <k> -->`), if written.
- Isolated worktree path and local Valkey URL (`MIMIC_TEST_VALKEY_URL`).

## Procedure

1. **Respect crate layering before writing code**:
   - `mimic-core`: pure logic only — NO `tokio`, NO I/O, NO wall clock, NO `HashMap`/`HashSet` in
     serialised structures (use `BTreeMap`/`BTreeSet`).
   - `mimic-runtime`: shared `MIMIC_*` config parsing (invalid exits `2`), JSON `tracing`,
     Prometheus `Metrics`, admin health/readiness, graceful `SIGTERM`.
   - Binaries (`mimic-sidecar`, `mimic-controller`, `mimic-init`, `mimic-load`, `mimic-trust`):
     thin I/O adapters around `mimic-core` and `mimic-runtime`.
2. **Start local Valkey for integration tests**:
   ```bash
   eval "$(bash .claude/skills/deliver-feature/test-valkey.sh)"
   ```
   Pass `MIMIC_TEST_VALKEY_URL` into sub-agent briefs so agents do not respawn containers.
3. **Write red tests first (TDD)**:
   - Include lower-case criterion IDs in test names (`msx_01_...`, `ha_03_...`).
   - Reuse existing helpers (`mimic_runtime::testing`, `tower::ServiceExt::oneshot`, testkits).
   - **Mandatory CI-learned invariants**:
     - Every sidecar test driving the sidecar MUST call `capture_logs()` first, even when asserting
       no log (prevents process-wide tracing callsite disablement).
     - Never fall back to unroutable `10.96.x` Service ClusterIPs outside kind (causes 10 s connect
       timeouts). Use `127.0.0.1` or headless addresses.
     - Keep timing upper bounds >=150 ms above normal execution and below un-fixed failure latency;
       prefer event counters over wall-clock sleeps.
     - Never interpolate raw/secret variables (`{raw}`, `{json}`, `{body}`, `{text}`, `{line}`,
       `{canary}`, `{token}`, `{jwt}`, `{secret}`, `{password}`) into `assert*!` / `prop_assert*!`
       messages.
   - Commit failing tests as `test: <ids> (red)` after confirming they fail for the right reason.
4. **Implement minimal green code**:
   - Workspace forbids `unsafe` (`unsafe_code = "forbid"`).
   - Never `unwrap()` on network, CRD, Valkey, or environment input.
   - Bound every untrusted input (size, count, depth, time); avoid holding locks across `.await`.
   - Any new untrusted-byte parser requires a `fuzz/` target and seed under `fuzz/seeds/`.
   - Any new dependency must satisfy `deny.toml` and `scripts/check-cooldown.py`.
5. **Run all Rust verification gates in one gated command**:
   ```bash
   cargo fmt --all --check \
     && cargo clippy --workspace --all-targets -- -D warnings \
     && scripts/check-test-messages.sh origin/main \
     && timeout 600 cargo test --workspace
   ```
6. **Reproduce timing flakes under CI CPU limits**:
   ```bash
   timeout 600 taskset -c 0,1 cargo test -p <crate> --test <file> <test> -- --test-threads=2
   ```

## Expected Outputs

- Red test commit (`test: <ids> (red)`) followed by minimal green commit (`feat|fix: <what> (<ids>)`).
- Verified output of `fmt`, `clippy`, `check-test-messages.sh`, and `cargo test --workspace`.

## Verification Steps

- All four commands in Step 5 exit `0`.
- `git diff` confirms no `unsafe`, no `HashMap` in serialised outputs, no `mimic-core` I/O imports.
- If a parser/codec changed, confirm its `fuzz/fuzz_targets/*.rs` target compiles/runs when nightly
  is available.

## Known Limitations

- `cargo test --workspace` requires Docker/Valkey on `127.0.0.1:16432` (outside the terminal
  sandbox if Docker socket access is restricted).
- Cluster-only behaviours (iptables, webhook admission, PodSecurity, Sentinel failover) require
  the `kind-e2e` skill run serially by the main session.

## Recommended Model Tier

- **Routine Rust steps / unit tests**: Antigravity `flash` (`gemini-4-hydrogen-high`) / Claude `sonnet` (`high`).
- **Concurrent data-plane, HTTP/2/gRPC framing, TLS, or untrusted-byte parsers**: escalate to
  Antigravity `pro` (`gemini-4-neon-high` or `claude-opus-5-6-medium`) / Claude `opus` (`high`).
