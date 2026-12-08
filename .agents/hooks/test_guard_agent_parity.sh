#!/usr/bin/env bash
# Deterministic parity, frontmatter, confidence-contract, and rule-size check for mimic's Claude (.claude/)
# and Antigravity (.agents/) agent configs, plus negative-case self-tests. Executed automatically by ci/hooks.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)

check_parity() {
  local target_root=$1
  python3 -I - "$target_root" <<'PY'
import re
import sys
from pathlib import Path

root = Path(sys.argv[1])
agents_dir = root / ".agents" / "agents"
claude_dir = root / ".claude" / "agents"
allocation_doc = root / "docs" / "agents" / "model-allocation.md"

errors = []

if not agents_dir.is_dir():
    errors.append(f"missing directory: {agents_dir}")
if not claude_dir.is_dir():
    errors.append(f"missing directory: {claude_dir}")
if errors:
    for err in errors:
        print(f"FAIL {err}", file=sys.stderr)
    sys.exit(1)

antigravity_names = sorted(p.name for p in agents_dir.iterdir() if p.is_dir())
claude_names = sorted(p.stem for p in claude_dir.glob("*.md"))

if antigravity_names != claude_names:
    only_ag = sorted(set(antigravity_names) - set(claude_names))
    only_cl = sorted(set(claude_names) - set(antigravity_names))
    if only_ag:
        errors.append(f"agents in .agents/agents/ missing from .claude/agents/: {only_ag}")
    if only_cl:
        errors.append(f"agents in .claude/agents/ missing from .agents/agents/: {only_cl}")


def parse_frontmatter(path: Path):
    text = path.read_text(encoding="utf-8")
    m = re.match(r"^---\n(.*?)\n---\n", text, re.S)
    if not m:
        return None, text
    fm = {}
    current_list_key = None
    for raw in m.group(1).splitlines():
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        if current_list_key and re.match(r"^\s+-\s+\S", raw):
            fm[current_list_key].append(raw.split("-", 1)[1].strip())
            continue
        current_list_key = None
        kv = re.match(r"^([A-Za-z0-9_-]+):(.*)$", raw)
        if not kv:
            return None, text
        key, val = kv.group(1), kv.group(2).strip()
        if val == "":
            fm[key] = []
            current_list_key = key
        elif val.startswith("[") and val.endswith("]"):
            items = [x.strip() for x in val[1:-1].split(",") if x.strip()]
            fm[key] = items
        else:
            fm[key] = val.strip("'\"")
    return fm, text


allocation_text = allocation_doc.read_text(encoding="utf-8") if allocation_doc.is_file() else ""
if not allocation_text:
    errors.append(f"missing or empty: {allocation_doc}")

for name in antigravity_names:
    ag_file = agents_dir / name / "agent.md"
    if not ag_file.is_file():
        errors.append(f"missing Antigravity agent file: {ag_file.relative_to(root)}")
    else:
        fm, body = parse_frontmatter(ag_file)
        if fm is None:
            errors.append(f"invalid YAML frontmatter in {ag_file.relative_to(root)}")
        else:
            if fm.get("name") != name:
                errors.append(f"{ag_file.relative_to(root)}: frontmatter name={fm.get('name')!r} != {name!r}")
            if not fm.get("description"):
                errors.append(f"{ag_file.relative_to(root)}: missing description")
            if fm.get("model") not in ("pro", "flash"):
                errors.append(f"{ag_file.relative_to(root)}: model={fm.get('model')!r} must be 'pro' or 'flash'")
            if fm.get("commandExecutionPolicy") != "sandbox":
                errors.append(
                    f"{ag_file.relative_to(root)}: commandExecutionPolicy={fm.get('commandExecutionPolicy')!r} != 'sandbox'"
                )
            tools = fm.get("tools")
            if not isinstance(tools, list) or not tools:
                errors.append(f"{ag_file.relative_to(root)}: missing non-empty tools list")
        if "Confidence" not in body and "policy.md" not in body:
            errors.append(f"{ag_file.relative_to(root)}: missing Confidence/policy.md reporting reference")

    if allocation_text and not re.search(rf"\b{re.escape(name)}\b", allocation_text):
        errors.append(f"agent {name!r} missing from docs/agents/model-allocation.md")

for name in claude_names:
    cl_file = claude_dir / f"{name}.md"
    fm, body = parse_frontmatter(cl_file)
    if fm is None:
        errors.append(f"invalid YAML frontmatter in {cl_file.relative_to(root)}")
    else:
        if fm.get("name") != name:
            errors.append(f"{cl_file.relative_to(root)}: frontmatter name={fm.get('name')!r} != {name!r}")
        if not fm.get("description"):
            errors.append(f"{cl_file.relative_to(root)}: missing description")
        if not fm.get("model"):
            errors.append(f"{cl_file.relative_to(root)}: missing model")
    if "Confidence" not in body and "policy.md" not in body:
        errors.append(f"{cl_file.relative_to(root)}: missing Confidence/policy.md reporting reference")

cap_bytes = 24576
sizes = []
for rule_name in ("AGENTS.md", "CLAUDE.md", "GEMINI.md"):
    p = root / rule_name
    if not p.is_file():
        errors.append(f"missing core rule file: {rule_name}")
        continue
    sz = p.stat().st_size
    sizes.append(f"{rule_name}={sz}B")
    if sz >= cap_bytes:
        errors.append(f"{rule_name} is {sz} bytes (>= {cap_bytes} byte 24 KB truncation cap)")

if errors:
    for err in errors:
        print(f"FAIL {err}", file=sys.stderr)
    sys.exit(1)

print(
    f"check-agent-parity: {len(antigravity_names)} agents in parity "
    f"({', '.join(antigravity_names)}); rule sizes: {', '.join(sizes)} (< {cap_bytes}B)"
)
PY
}

# 1. Live repository must pass.
check_parity "$ROOT"

# 2. Negative-case self-tests in a temporary copy.
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

make_copy() {
  local dst=$1
  rm -rf "$dst"
  mkdir -p "$dst/.agents" "$dst/.claude" "$dst/docs/agents"
  cp -a "$ROOT/.agents/agents" "$dst/.agents/"
  cp -a "$ROOT/.claude/agents" "$dst/.claude/"
  cp "$ROOT/docs/agents/model-allocation.md" "$dst/docs/agents/"
  cp "$ROOT/AGENTS.md" "$ROOT/CLAUDE.md" "$ROOT/GEMINI.md" "$dst/"
}

expect_fail() {
  local label=$1 dir=$2
  if check_parity "$dir" >/dev/null 2>&1; then
    echo "FAIL negative test '$label' unexpectedly passed" >&2
    exit 1
  fi
  echo "ok   negative test: $label"
}

make_copy "$TMP/missing-claude"
rm "$TMP/missing-claude/.claude/agents/ops.md"
expect_fail "missing .claude counterpart" "$TMP/missing-claude"

make_copy "$TMP/inherit-model"
sed -i 's/^model: flash$/model: inherit/' "$TMP/inherit-model/.agents/agents/ops/agent.md"
expect_fail "model: inherit in .agents" "$TMP/inherit-model"

make_copy "$TMP/missing-confidence"
sed -i '/Confidence/d; /policy\.md/d' "$TMP/missing-confidence/.claude/agents/ops.md"
expect_fail "missing Confidence reference" "$TMP/missing-confidence"
