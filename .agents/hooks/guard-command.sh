#!/usr/bin/env bash
# Antigravity PreToolUse hook for run_command (.agents/hooks.json).
# Thin adapter over scripts/lib/guard-command.sh.
# Reads camelCase JSON payload on stdin (toolCall.args.CommandLine) and emits JSON on stdout:
#   {"decision":"allow"}               -> delegate to default permission policy
#   {"decision":"deny","reason":"..."} -> hard-block the tool call (exit 0)
# Note: in live Antigravity 1.5.25 PreToolUse docs, "allow" delegates to default policy
# (distinct from "auto_approve").
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
lib=$(cd "$here/../.." && pwd)/scripts/lib/guard-command.sh

command -v jq >/dev/null || {
  echo '{"decision":"deny","reason":"blocked by .agents/hooks/guard-command.sh: jq is missing"}'
  exit 0
}
[[ -x $lib ]] || {
  jq -n --arg r "blocked by .agents/hooks/guard-command.sh: shared guard $lib is missing" '{decision: "deny", reason: $r}'
  exit 0
}

cmd=$(jq -r '.toolCall.args.CommandLine // ""')
if ! reason=$("$lib" "$cmd" 2>&1 >/dev/null); then
  jq -n --arg r "blocked by .agents/hooks/guard-command.sh: $reason" '{decision: "deny", reason: $r}'
  exit 0
fi

echo '{"decision":"allow"}'
exit 0
