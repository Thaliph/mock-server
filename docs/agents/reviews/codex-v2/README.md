# Codex V2 Independent Review Artifacts (Reference for Claude Code & Gemini)

This directory stores the text, UI prototype, specification tables, Grafana dashboard JSONs, and reference Rust snippets from the independent Codex V2 external review provided by the maintainer on 2026-12-28.

Both **Claude Code** (`agent:claude`) and **Google Antigravity / Gemini** (`agent:gemini`) work in parallel on `mimic`. These files are committed here so every agent shares the same review findings, UI mockups, and KPI catalog without relying on private conversation history.

> **Important notes:**
> - Raw files in `reports/`, `specs/`, `grafana/`, `rust/`, and `ui/` keep their original French text as received. All **new** code, specs (`docs/SPEC.md`), pull requests, issues, and user documentation MUST be written in **English** (ASD-STE100 style for specs and wiki; see `docs/WRITING.md`).
> - These artifacts are **advisory reference inputs**, not approved specs. Always follow spec-first TDD (`docs/SPEC.md` → RED test → GREEN code) when implementing any item.
> - Large binary files (PNG screenshots, PDF reports, raw log archives) were intentionally omitted to keep repository history small.

## Directory Guide

| Path | Contents |
|---|---|
| `ui/Console-Mimic.html` | Offline interactive 10-screen UI console prototype (tabs and SVG arrows work offline; numbers are examples). |
| `rust/console.rs` | Reference Rust generator for `Console-Mimic.html`. |
| `rust/decisions.rs` | Reference examples for mesh access-log routing decisions (`#969` / `#999`). |
| `rust/regression_961.rs` | Regression test reproducer for `/ui/map` volume accounting after `#961`. |
| `rust/mesure_{carte,controleur,proxy}.rs` | Reference measurement snippets used during the V2 review. |
| `reports/DEV-HANDOFF.md` | Engineering handoff summary from the review. |
| `reports/Revue.md` | Full French V2 review report. |
| `reports/Exploitation.md` | Operations & asset import notes. |
| `reports/Recette-securite.md` | Proposed defensive security acceptance checks (to be verified before release). |
| `specs/Plan-produit.csv` | Prioritized 26-row product plan (`P0`–`P2`) mapping domains, issues, and acceptance ideas. |
| `specs/Suivi-40.csv` | 40-item tracking matrix from the review. |
| `specs/Catalogue-KPI.csv` | Proposed KPI catalog and PromQL definitions. |
| `specs/KPI-initiaux-24.csv` | Initial 24 core indicators. |
| `specs/alertes.yml` | Proposed Prometheus alert rules. |
| `specs/profil-externe-pr1000.yaml` | Example Helm profile for external monitoring. |
| `grafana/mimic-v2-*.json` | 10 proposed Grafana V2 dashboards (diagnostic, flux, resilience, discovery, mock, charge, controle, signaux, gateway, valkey). |

## Status Mapping Against `main` (`69aeae5`)

### Merged on `main`

- `#960` (fixes `#956`): parameterize short mixed-alphanumeric path IDs.
- `#961` (fixes `#957`): resolve EndpointSlice pod IPs and `origin.dst` on `/ui/map`.
- `#964` (fixes `#958`/`#959`): enable bundled monitoring by default, auto-detect monitor CRDs, single-page K8s quickstart.
- `#997` (fixes `#965`, `#982`, `#996`): `none`/`discovery` mode panel, diagnostic dashboard, fault ratio PromQL.
- `#998`: cleartext load credential warnings and Valkey exporter scrape status.
- `#999` (fixes `#969`): explicit outbound routing decision in mesh access logs.
- `#1001`: preserve Service nodes, resolution quality, edge authority filter, gRPC error accounting, and report status on `/ui/map`.
- `#1008`: Helm monitoring guardrails, custom monitor labels, and `mimic-gateway` scrape target.
- `#1009` (P0 `#970`): separate useful 2xx RPS/counts from refusals and enforce failure thresholds.
- `#1010`: skip unrelated builds and cluster tests for docs-only changes.
- `#1011` (P0 `#966`, `MWC-05`): per-pod UID injection coverage in `status.mode.coverage`.
- `#1012`: restored green `lint` in `ui/map/tests.rs`.
- `#1013`: opt-in PR e2e suites via `run-e2e` label (keeps compile, tests, chart, fuzz, security on every PR).
- `#1014` (`#927` MTL Step 12) and `#951` (`#927` MTL Step 10): MTL Steps **1–12** are all on `main`.
- `#1016` (P0 `#967`, `LDT-22`): isolated load profile preflight and runtime guard (`spec.isolation`).

### Open PRs Currently Owned by Gemini (`agent:gemini`)

- `#1015` (P0 `#1002`): `GW-19` / `GW-59` phase split, `mimic_gateway_connections_total{result}`, peer-filtered stall diagnostics, `scripts/requalify-gateway-budget.sh`.
- `#1020` (P0 `#1003`, supersedes `#1019`): explorer read-only / gated mutation API separation, per-namespace authz, GitOps YAML proposals, redacted audit logs (`UAZ-01`..`UAZ-05`), zero write RBAC on `mimicworkloads`.

### Claimed by Claude Code (`agent:claude`)

- `#927`: mTLS data plane, modes, and operations (MTL Steps 13–25).
- `#930`: stable custom resources `v1alpha1` to `v1` (CRV Steps 1–7).
- `#1023`: security CVE record and threat analysis.

### Unclaimed UI, Observability, and Platform Backlog (Safe to Claim)

- `#973` (`P1`): `ui/map` namespace and time-window filtering with data source and freshness indicators (`specs/Plan-produit.csv` #11).
- `#1007` (`P2`): saved filters, retention-window boundary indicators, keyboard navigation, and non-color cues (`ui/Console-Mimic.html`, `rust/console.rs`, `specs/Plan-produit.csv` #26).
- `#1004` (`P1`): gateway per-parent HTTP route diagnostic view (`specs/Plan-produit.csv` #16).
- `#1005` (`P1`): per-caller circuit breaker saturation, active slots, and outlier ejection recovery (`specs/Plan-produit.csv` #17).
- `#983` (`P1`): optional cluster filter variable on Grafana dashboards (`grafana/`, `specs/Plan-produit.csv` #13).
- `#977` (`P1`): separate source attempt, destination receipt, and terminal status (`specs/Plan-produit.csv` #10).
- `#984`–`#994` (`P1`): discovery, mock, load, Compose, and VM follow-ups.
- `#1006` (`P2`): business-level rate limiting ADR (`specs/Plan-produit.csv` #25).
- Note: `#1021` and `#1022` are duplicate `P1` security issues about scanning bundled Prometheus and Grafana images in CI.

## Key Engineering Decisions to Keep Aligned

1. **Explorer API stays read-only with minimal RBAC (`#1003` / PR `#1020`)**: `mimicworkloads` `ClusterRole` keeps `verbs: [get, list, watch]` only. Any write/delegation workflow lives behind `POST /v1/mutations/v1/workloads/<ns>/<dep>/delegations` (disabled by default via `MIMIC_MUTATION_API=false`, requires `MIMIC_UI_AUTHZ_POLICY` with SHA-256 hashed distinct tokens, returns deterministic YAML proposals for GitOps-managed workloads, and logs redacted audit events with `X-Mimic-Change-Id`).
2. **Format 2 `mesh: false` views (`MTL-38`, spec §7.13)**: `b-off` intentionally retains `services` and `endpoints` so mTLS continues working while routing and header stripping stop (`Table.enabled = false`).
3. **CI policy (`#1013`)**: PRs run compile, tests, chart, fuzz, and security checks; full Kubernetes/Compose/VM e2e runs when labeled `run-e2e`, on `main`, weekly, and on releases.
4. **Parallel claiming**: tag claimed issues and PRs with `agent:claude` or `agent:gemini`, leave a short claim comment (especially on multi-step epics), and remove the label when closing or handing off.
5. **Test & build tips**:
   - Run controller tests with `--bin mimic-controller` (not `--lib`) after `eval "$(bash .claude/skills/deliver-feature/test-valkey.sh)"`.
   - Do not use `include_str!` from Rust tests onto non-Rust files like `deploy/helm/mimic/templates/rbac.yaml` (`test_ci_plan.py` enforces this); read via `CARGO_MANIFEST_DIR` at runtime instead.
   - Avoid high-entropy `api_key=...` string literals in test fixtures (`gitleaks` scans every commit in PR history); assemble synthetic canary values dynamically.
   - Never interpolate raw `{body}` or secret-like variables into `assert!` messages (`scripts/check-test-messages.sh` checks CodeQL cleartext logging).
