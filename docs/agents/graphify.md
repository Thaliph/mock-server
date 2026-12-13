# Graphify in `mimic` — Investigation & Usage Guide

## 1. What Graphify Is Here

**Graphify** (`graphifyy`, Apache-2.0, `https://github.com/Graphify-Labs/graphify`) is
**not** a Rust feature branch or runtime component of `mimic`. It is an **optional local
developer/agent codebase-intelligence tool** installed outside Git version control to turn the
repository's code and Markdown docs into a queryable AST + relationship knowledge graph.

- Graphify is not referenced by `mimic` runtime code or CI workflows.
- When installed locally, Graphify lives strictly in two Git-excluded directories (configured in
  `.git/info/exclude`):
  - `.venv/` (Python virtual environment containing `graphifyy`, `.venv/bin/graphify`,
    `.venv/bin/graphify-mcp`, and tree-sitter grammars including `tree-sitter-rust`).
  - `graphify-out/`:
    - `graph.json` (AST + inferred relationship graph)
    - `graph.html` (interactive visualization)
    - `GRAPH_REPORT.md` (summary of community hubs, god nodes, surprising connections, gaps, and
      the `Built from commit:` header)
    - `manifest.json`, `.graphify_build_state.json`, `.graphify_partition_cache.json`, `cache/ast/`

---

## 2. Operational Caveats

1. **Freshness relative to `HEAD` and `origin/main`**:
   - `graphify-out/GRAPH_REPORT.md` records `Built from commit: <sha>` for whichever checkout built
     it.
   - Because `graphify-out/` is local and untracked, it does **not** automatically update when
     `origin/main` advances, nor does it index unmerged branches in `.claude/worktrees/*` or
     `.agents/worktrees/*`.
   - Always compare `Built from commit:` against `git rev-parse --short HEAD` (and `origin/main`)
     before relying on graph output.
2. **Vendored JS noise**:
   - `crates/mimic-controller/ui/vendor/swagger-ui/swagger-ui-bundle.js` creates hundreds of
     minified JS community hubs (`22551`, `49568`, `Og`, `dk`) and spurious `[INFERRED]` links
     (e.g., `docs/design/mimic-mesh.md -> swagger-ui-bundle.js`) unless excluded.
3. **Not required by shared agent workflows**:
   - `agy mcp list` shows no Graphify MCP server by default.
   - Do not run `graphify antigravity install` into tracked repo files (it writes Graphify-managed
     files into `.agents/rules/` and `~/.gemini/config/skills/`).
   - Because `.venv/` and `graphify-out/` are machine-local and absent in CI or fresh clones,
     hard-requiring Graphify in shared repo instructions would break portability.

---

## 3. How Graphify Fits into the Multi-Provider Agent Workflow

Graphify is integrated as an **optional, freshness-checked navigation accelerator** via the shared
[`graphify-nav`](../../.claude/skills/graphify-nav/SKILL.md) skill (usable by both Claude Code and
Antigravity):

- **Always check freshness first**: compare `git rev-parse --short HEAD` against
  `Built from commit:` in `graphify-out/GRAPH_REPORT.md`.
- **Zero-cost CLI queries** (preferred for portability in both Claude and Antigravity):
  ```bash
  .venv/bin/graphify explain "MeshState"
  .venv/bin/graphify path "MeshState" "Redactor"
  .venv/bin/graphify section "docs/SPEC.md#7.9 The mesh view (M1)"
  ```
- **Zero-cost refresh** (once `/home/master/mock-server` is updated to latest `origin/main`):
  ```bash
  .venv/bin/graphify update .
  ```
- **Never commit `.venv/` or `graphify-out/`** (they remain locally excluded in `.git/info/exclude`).
- **Always verify in real source files**: Graphify edges (especially `[INFERRED]`) are leads only,
  never authoritative proof.

---

## 4. Optional Local Antigravity MCP Registration (Machine-Local Only)

If you want Antigravity to expose Graphify's MCP query tools natively on this workstation, add a
machine-local entry to `~/.gemini/config/mcp_config.json` (do NOT commit workstation-specific
`.venv` paths into the repository):

```json
{
  "mcpServers": {
    "graphify": {
      "command": "/home/master/mock-server/.venv/bin/graphify-mcp",
      "args": ["/home/master/mock-server/graphify-out/graph.json"]
    }
  }
}
```

## 5. What Remains Optional / Unfinished for Graphify

1. Keep `/home/master/mock-server` on the target commit (e.g. `origin/main`) and run
   `.venv/bin/graphify update .` whenever `graphify-out/` falls behind.
2. Exclude `crates/mimic-controller/ui/vendor/` from Graphify scans (`IMP-004`) to eliminate
   minified Swagger UI hub noise.
3. Optionally register `graphify-mcp` in user-local `~/.gemini/config/mcp_config.json`.
