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
# The e2e scripts default to the maintainer's cluster mimic-e2e: an agent must name its own cluster.
while IFS= read -r seg; do
  # Only a run counts: the command word, after VAR=value words, `timeout N`, `cd x` is gone,
  # and an optional `bash`/`sh`, is the script. `bash -n`, `shellcheck`, `grep` do not count.
  run=$(sed -E 's/^[[:space:]]*//; s/^([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*//; s/^timeout[[:space:]]+[^[:space:]]+[[:space:]]+//; s/^([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*//; s/^(bash|sh)[[:space:]]+//' <<<"$seg")
  grep -Eq '^([^[:space:]]*/)?scripts/e2e(-load)?\.sh([[:space:]]|$)' <<<"$run" || continue
  grep -Eq '(^|[[:space:]])CLUSTER=' <<<"$seg" || block "scripts/e2e*.sh without CLUSTER= (use CLUSTER=mimic-e2e2)"
  grep -Eq '(^|[[:space:]])CLUSTER=mimic-e2e([[:space:]]|$)' <<<"$seg" && block "scripts/e2e*.sh on the maintainer's cluster mimic-e2e"
done < <(sed -E 's/(&&|\|\||;|\|)/\n/g' <<<"$cmd")
# Release tags need the maintainer's go (policy.md).
grep -Eq '(^|[[:space:]])git([[:space:]]+-[Cc][[:space:]]+[^[:space:]]+)*[[:space:]]+push\b.*([[:space:]]|refs/tags/)v[0-9]' <<<"$cmd" \
  && block "pushing a release tag (needs the maintainer's go)"
exit 0
