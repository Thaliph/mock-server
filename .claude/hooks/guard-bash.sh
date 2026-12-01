#!/usr/bin/env bash
# PreToolUse hook for the Bash tool (.claude/settings.json). It blocks the shell commands that the
# agent policy (.claude/skills/deliver-feature/references/policy.md) forbids, whatever agent runs
# them. The command arrives as JSON on stdin (tool_input.command). Exit 2 blocks the call and the
# message on stderr goes back to the agent; exit 0 allows it.
#
# Blocked:
#   - a push to main, a force push, a deletion of a remote branch or tag;
#   - `gh pr merge` typed directly: merges go through .claude/skills/deliver-feature/ship.sh,
#     which checks ci-ok and a current APPROVE first;
#   - deleting the maintainer's kind cluster `mimic-e2e` (agents use mimic-e2e2 and friends).
set -uo pipefail
command -v jq >/dev/null || { echo "blocked by .claude/hooks/guard-bash.sh: jq is missing" >&2; exit 2; }
cmd=$(jq -r '.tool_input.command // ""')
block() { echo "blocked by .claude/hooks/guard-bash.sh: $1" >&2; exit 2; }
# Look at each shell word sequence; a quoted message that mentions a pattern is rare and tolerable.
# Check each command of a chain on its own, so `git pull origin main && git push` is allowed.
while IFS= read -r seg; do
  grep -Eq '(^|[[:space:]])git([[:space:]]+-[Cc][[:space:]]+[^[:space:]]+)*[[:space:]]+push\b' <<<"$seg" || continue
  grep -Eq -- '(--force\b|--force-with-lease\b|--mirror\b|--all\b|--delete\b|[[:space:]]-[a-zA-Z]*[fd][a-zA-Z]*\b|[[:space:]]\+[^[:space:]]+|[[:space:]]:[^[:space:]]+)' <<<"$seg" \
    && block "force push, mirror, all or remote deletion"
  grep -Eq '[[:space:]]([^[:space:]]*:)?(refs/heads/)?main([[:space:]]|$)' <<<"$seg" \
    && block "push to main (open a pull request)"
done < <(sed -E 's/(&&|\|\||;|\|)/\n/g' <<<"$cmd")
grep -Eq '(^|[;&|[:space:]])gh[[:space:]]+pr[[:space:]]+merge\b' <<<"$cmd" \
  && block "gh pr merge (use .claude/skills/deliver-feature/ship.sh <pr>)"
grep -Eq 'kind[[:space:]]+delete[[:space:]]+cluster.*(--name|-n)[[:space:]=]+mimic-e2e([[:space:]]|$)' <<<"$cmd" \
  && block "deleting the maintainer's kind cluster mimic-e2e"
grep -Eq 'kind[[:space:]]+delete[[:space:]]+clusters' <<<"$cmd" \
  && block "deleting all kind clusters"
exit 0
