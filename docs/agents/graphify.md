# Graphify in `mimic` — Investigation & Usage Guide

## 1. What Graphify Is Here

**Graphify** (`graphifyy` v0.9.125, Apache-2.0, `https://github.com/Graphify-Labs/graphify`) is
**not** a Rust feature branch or runtime component of `mimic`. It is a **local developer/agent
codebase-intelligence tool** installed outside Git version control to turn the repository's code
and Markdown docs into a queryable AST + relationship knowledge graph.

Verified on 2026-12-05 across all local branches, remote branches, GitHub issues/PRs, git tags,
stashes, and worktrees:
- Zero Git branches, commits, tags, GitHub issues, or GitHub PRs in `Thaliph/mock-server` contain
  or reference Graphify.
- Graphify lives strictly in two local, Git-excluded directories (configured in `.git/info/exclude`):
  - `.venv/` (Python 3.14 virtual environment installed 2026-12-03 07:51 containing `graphifyy`
    v0.9.125, `.venv/bin/graphify`, `.venv/bin/graphify-mcp`, tree-sitter grammars including
    `tree-sitter-rust`).
  - `graphify-out/` (generated 2026-12-03 07:56, ~23 MB):
    - `graph.json` (21.1 MB: 17,878 nodes, 47,028 edges, 767 communities; 89% EXTRACTED, 11% INFERRED)
    - `graph.html` (1.1 MB interactive visualization)
    - `GRAPH_REPORT.md` (119 KB summary of community hubs, god nodes, surprising connections, gaps)
    - `manifest.json`, `.graphify_build_state.json`, `.graphify_partition_cache.json`, `cache/ast/`

---

## 2. Current Status and Findings

1. **Stale relative to `origin/main`**:
   - `graphify-out/GRAPH_REPORT.md` records `Built from commit: 63555ab3` (the detached `HEAD` of
     `/home/master/mock-server`).
   - As of 2026-12-05, `origin/main` is at `54b205a` — **95 commits ahead** of `63555ab`, covering
     11 merged PRs (`#601`, `#604`, `#617` TSM, `#620` MRT, `#622`, `#623` THM, `#625` MWC, `#626`,
     `#630`, `#631` MTC, `#633` FMM) plus 6 active unmerged feature worktrees (`#635`, `#607`,
     `#462`, `#456`, `#457`).
   - Therefore `graphify-out/` currently does **not** know about `docs/security/THREAT_MODEL.md`,
     `ModeApplied` conditions, opaque TCP mock relay/refuse, the failure-mode matrix, or any work
     in `.claude/worktrees/*`.
2. **Vendored JS noise**:
   - `crates/mimic-controller/ui/vendor/swagger-ui/swagger-ui-bundle.js` was indexed alongside
     mimic's Rust code, creating hundreds of minified JS community hubs (`22551`, `49568`, `Og`,
     `dk`) and spurious `[INFERRED]` links (e.g., `docs/design/mimic-mesh.md -> swagger-ui-bundle.js`).
3. **Not yet wired into Antigravity or shared agent workflows**:
   - `agy mcp list` shows `No MCP servers configured.`
   - Neither `.agents/rules/graphify.md` nor `.agents/workflows/graphify.md` has been generated via
     `graphify antigravity install` (note: running `graphify antigravity install` would write
     opinionated Graphify-managed files directly into `.agents/rules/` and `~/.gemini/config/skills/`).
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

1. Advance `/home/master/mock-server` to `origin/main` (when ready) and run `.venv/bin/graphify update .`
   so `graphify-out/` reflects commits `#601`–`#633`.
2. Exclude `crates/mimic-controller/ui/vendor/` from Graphify scans (`IMP-004`) to eliminate
   minified Swagger UI hub noise.
3. Optionally register `graphify-mcp` in user-local `~/.gemini/config/mcp_config.json` (or run
   `.venv/bin/graphify antigravity install` if you want Graphify's built-in always-on rule locally).
