---
name: graphify-nav
description: >-
  Check freshness of, query, and maintain the optional local Graphify codebase knowledge graph
  (graphify-out/) for mimic. Use during codebase exploration or impact analysis when .venv/bin/graphify
  and graphify-out/graph.json are present locally.
---

# Graphify Codebase Navigation

## Purpose

Use the local `graphify` (`graphifyy`) AST + Markdown knowledge graph safely as a fast codebase
navigation index without trusting stale graphs or noisy vendored JS nodes.

## Activation Conditions

- Exploring unfamiliar areas of `mimic`, tracing cross-module callers/impact, or finding spec
  sections quickly.
- Checking whether local `graphify-out/` needs refreshing after `HEAD` moves.
- Only when `.venv/bin/graphify` and `graphify-out/graph.json` exist locally (both are excluded
  via `.git/info/exclude` and are NOT committed to Git).

## Required Context

- Current `HEAD` commit (`git rev-parse --short HEAD`).
- Presence of `.venv/bin/graphify` and `graphify-out/GRAPH_REPORT.md`.

## Procedure

1. **Check availability and freshness FIRST**:
   ```bash
   git rev-parse --short HEAD
   grep -E "Built from commit:" graphify-out/GRAPH_REPORT.md 2>/dev/null || echo "missing"
   ```
   - If `.venv/bin/graphify` or `graphify-out/graph.json` is missing: skip Graphify and fall back
     to `git grep` and direct `read_file`.
   - If the built commit differs from `HEAD` (or `origin/main` when exploring latest `main`):
     treat the graph as **stale**. Either note the staleness and use `git grep`/`read_file`, or
     refresh it locally (zero LLM API cost) when on the target commit:
     ```bash
     .venv/bin/graphify update .
     ```
2. **Query via CLI (zero API cost, works in both Claude Code and Antigravity)**:
   ```bash
   .venv/bin/graphify explain "MeshState"
   .venv/bin/graphify path "MeshState" "Redactor"
   .venv/bin/graphify section "docs/SPEC.md#7.9 The mesh view (M1)"
   ```
3. **Filter out known noise**:
   - Ignore high-degree hubs from vendored Swagger UI assets
     (`crates/mimic-controller/ui/vendor/swagger-ui/swagger-ui-bundle.js`, minified tokens like
     `22551`, `49568`, `Og`, `dk`, `ek`).
   - Treat `[INFERRED]` edges (such as `capture_logs()` or `fixture_mesh()` test-wide edges) as
     leads only, never as proof.
4. **Always verify in real source code**:
   - Open every cited file with `read_file` before making any architectural claim or code edit.
5. **Optional Antigravity MCP setup**:
   - See [`docs/agents/graphify.md`](../../../docs/agents/graphify.md) for optional user-local
     `~/.gemini/config/mcp_config.json` registration of `.venv/bin/graphify-mcp`. Do NOT commit
     machine-local `.venv` absolute paths into shared repo config.

## Expected Outputs

- Verified `path:line` navigation pointers grounded in actual source files, plus an explicit
  freshness note if `graphify-out/` was stale.

## Verification Steps

- Confirm `Built from commit` was checked against `git rev-parse HEAD`.
- Confirm every symbol/path reported to the user or coordinator was verified directly via
  `read_file` or `git grep`.

## Known Limitations

- Local-only tool (`.venv/` and `graphify-out/` are excluded in `.git/info/exclude`); absent on
  CI runners and fresh clones until installed.
- Currently built from detached commit `63555ab3` (95 commits behind `origin/main` `54b205a` as
  of 2026-12-05), so it does not index newer PRs (`#601`–`#633`, including `THM`, `MWC`, `MTC`,
  `FMM`) or unmerged feature worktrees (`#635`, `#607`, `#462`, `#456`).
- Vendored `swagger-ui-bundle.js` pollutes community hubs unless excluded in a `.graphifyignore`
  or filtered mentally.

## Recommended Model Tier

- **Antigravity**: `flash` (`gemini-4-hydrogen-medium`) via `repo-explorer`.
- **Claude Code**: `haiku` (`low`) via `repo-explorer`.
