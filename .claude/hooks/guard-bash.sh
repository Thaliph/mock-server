#!/usr/bin/env bash
# PreToolUse hook for the Bash tool (.claude/settings.json). It blocks the shell commands that the
# agent policy (.claude/skills/deliver-feature/references/policy.md) forbids, whatever agent runs
# them. Thin adapter over scripts/lib/guard-command.sh.
# The command arrives as JSON on stdin (tool_input.command). Exit 2 blocks the call and the
# message on stderr goes back to the agent; exit 0 allows it.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
lib=$(cd "$here/../.." && pwd)/scripts/lib/guard-command.sh

command -v jq >/dev/null || { echo "blocked by .claude/hooks/guard-bash.sh: jq is missing" >&2; exit 2; }
[[ -x $lib ]] || { echo "blocked by .claude/hooks/guard-bash.sh: shared guard $lib is missing" >&2; exit 2; }

cmd=$(jq -r '.tool_input.command // ""')
if ! reason=$("$lib" "$cmd" 2>&1 >/dev/null); then
  echo "blocked by .claude/hooks/guard-bash.sh: $reason" >&2
  exit 2
fi

exit 0
