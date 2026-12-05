#!/usr/bin/env bash
# Antigravity PreToolUse hook for run_command (.agents/hooks.json).
# Mirrors .claude/hooks/guard-bash.sh and addresses known edge cases tracked in issue #600.
# Reads camelCase JSON payload on stdin (toolCall.args.CommandLine) and emits JSON on stdout:
#   {"decision":"allow"}                       -> delegate to default permission policy
#   {"decision":"deny","reason":"..."}         -> hard-block the tool call (exit 0)
set -uo pipefail

deny() {
  local reason="blocked by .agents/hooks/guard-command.sh: $1"
  jq -n --arg r "$reason" '{decision: "deny", reason: $r}'
  exit 0
}

allow() {
  echo '{"decision":"allow"}'
  exit 0
}

command -v jq >/dev/null || {
  echo '{"decision":"deny","reason":"blocked by .agents/hooks/guard-command.sh: jq is missing"}'
  exit 0
}

cmd=$(jq -r '.toolCall.args.CommandLine // ""')

# Check each shell segment independently so chains like `git pull origin main && git push` work,
# and so non-push segments containing `v1` do not trigger false positives (#600).
while IFS= read -r seg; do
  if grep -Eq '(^|[[:space:]])git([[:space:]]+-[Cc][[:space:]]+[^[:space:]]+)*[[:space:]]+push\b' <<<"$seg"; then
    grep -Eq -- '(--force\b|--force-with-lease\b|--mirror\b|--all\b|--delete\b|[[:space:]]-[a-zA-Z]*[fd][a-zA-Z]*\b|[[:space:]]\+[^[:space:]]+|[[:space:]]:[^[:space:]]+)' <<<"$seg" \
      && deny "force push, mirror, all, or remote deletion"
    grep -Eq '[[:space:]]([^[:space:]]*:)?(refs/heads/)?main([[:space:]]|$)' <<<"$seg" \
      && deny "push to main (open a pull request)"
    grep -Eq -- '(--tags\b|--follow-tags\b|([[:space:]]|refs/tags/)v[0-9])' <<<"$seg" \
      && deny "pushing release tags (requires explicit maintainer approval)"
  fi
done < <(sed -E 's/(&&|\|\||;|\|)/\n/g' <<<"$cmd")

grep -Eq '(^|[;&|[:space:]])gh[[:space:]]+pr[[:space:]]+merge\b' <<<"$cmd" \
  && deny "gh pr merge (use bash .claude/skills/deliver-feature/ship.sh <pr>)"

grep -Eq '(^|[;&|[:space:]])gh[[:space:]]+release[[:space:]]+create\b' <<<"$cmd" \
  && deny "gh release create (requires explicit maintainer approval)"

grep -Eq 'kind[[:space:]]+delete[[:space:]]+cluster.*(--name|-n)[[:space:]=]+["'\'']?mimic-e2e["'\'']?([[:space:]]|$)' <<<"$cmd" \
  && deny "deleting the maintainer's kind cluster mimic-e2e"

grep -Eq 'kind[[:space:]]+delete[[:space:]]+clusters' <<<"$cmd" \
  && deny "deleting all kind clusters"

# Guard e2e script invocations: must specify CLUSTER=<non-mimic-e2e>.
# Allow `export CLUSTER=mimic-e2e2; scripts/e2e.sh` while still blocking `mimic-e2e`.
exported_cluster=""
if grep -Eq '(^|[;&|[:space:]])export[[:space:]]+CLUSTER=' <<<"$cmd"; then
  exported_cluster=$(sed -En 's/.*export[[:space:]]+CLUSTER=["'\'']?([^"'\'' ;&|]+)["'\'']?.*/\1/p' <<<"$cmd" | tail -n 1)
fi

while IFS= read -r seg; do
  # Syntax checks (`bash -n`, `sh -n`) never execute the script.
  grep -Eq '^[[:space:]]*(bash|sh)[[:space:]]+-[a-zA-Z]*n[a-zA-Z]*[[:space:]]+' <<<"$seg" && continue
  run=$(sed -E \
    's/^[[:space:]]*//; s/^([A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]*)[[:space:]]+)*//; s/^timeout([[:space:]]+-[a-zA-Z]+([[:space:]]+[^[:space:]]+)?)*[[:space:]]+[^[:space:]]+[[:space:]]+//; s/^([A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]*)[[:space:]]+)*//; s/^(bash|sh)([[:space:]]+-[exuo]+)*[[:space:]]+//' <<<"$seg")
  grep -Eq '^([^[:space:]]*/)?scripts/e2e(-load|-autoscaling)?\.sh([[:space:]]|$)' <<<"$run" || continue
  seg_cluster=$(sed -En 's/.*(^|[[:space:]])CLUSTER=["'\'']?([^"'\'' ;&|]+)["'\'']?.*/\2/p' <<<"$seg")
  eff_cluster="${seg_cluster:-$exported_cluster}"
  [[ -n $eff_cluster ]] || deny "scripts/e2e*.sh without CLUSTER= (use CLUSTER=mimic-e2e2)"
  [[ $eff_cluster != "mimic-e2e" ]] || deny "scripts/e2e*.sh on the maintainer's cluster mimic-e2e"
done < <(sed -E 's/(&&|\|\||;|\|)/\n/g' <<<"$cmd")

allow
