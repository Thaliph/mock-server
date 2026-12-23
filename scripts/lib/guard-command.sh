#!/usr/bin/env bash
# Shared command guard for Claude Code (.claude/hooks/guard-bash.sh) and
# Google Antigravity (.agents/hooks/guard-command.sh).
# Reads the command string from $1 (or stdin when no argument is passed).
# Exits 0 if allowed; prints the block reason to stderr and exits 2 if blocked.
set -uo pipefail

if [[ $# -ge 1 ]]; then
  cmd=$1
else
  cmd=$(cat)
fi

block() {
  echo "$1" >&2
  exit 2
}

# Containers that reach the host, and host session commands: these need quote-aware parsing.
command -v python3 >/dev/null || block "python3 is missing"
reason=$(python3 -I "$(dirname "${BASH_SOURCE[0]}")/guard-containers.py" <<<"$cmd" 2>&1) || block "${reason:-guard-containers.py failed}"

exported_cluster=""

# Split command on &&, ||, ;, | into segments and track `export CLUSTER=<val>` sequentially.
while IFS= read -r seg; do
  if grep -Eq '(^|[[:space:]])unset[[:space:]]+([^[:space:]]+[[:space:]]+)*CLUSTER\b' <<<"$seg"; then
    exported_cluster=""
  fi
  if grep -Eq '(^|[[:space:]])export[[:space:]]+([^[:space:]]+[[:space:]]+)*CLUSTER=' <<<"$seg"; then
    exported_cluster=$(sed -En 's/.*(^|[[:space:]])export[[:space:]]+([^[:space:]]+[[:space:]]+)*CLUSTER=("([^"]*)"|'\''([^'\'']*)'\''|([^[:space:]"'\'']*)).*/\4\5\6/p' <<<"$seg" | tail -n 1)
  fi

  # Guard `git ... push` segments.
  if grep -Eq '(^|[[:space:]])git([[:space:]]+-[Cc][[:space:]]+[^[:space:]]+)*[[:space:]]+push\b' <<<"$seg"; then
    grep -Eq -- '(--force\b|--force-with-lease\b|--mirror\b|--all\b|--delete\b|[[:space:]]-[a-zA-Z]*[fd][a-zA-Z]*\b|[[:space:]]\+[^[:space:]]+|[[:space:]]:[^[:space:]]+)' <<<"$seg" \
      && block "force push, mirror, all, or remote deletion"
    grep -Eq '[[:space:]]([^[:space:]]*:)?(refs/heads/)?main([[:space:]]|$)' <<<"$seg" \
      && block "push to main (open a pull request)"
    grep -Eq -- '(--tags\b|--follow-tags\b|refs/tags/v[0-9]|(^|[[:space:]:])v[0-9]+\.[0-9]+)' <<<"$seg" \
      && block "pushing release tags (requires explicit maintainer approval)"
  fi

  # Guard gh pr merge, gh release create, and kind delete cluster(s) on mimic-e2e.
  grep -Eq '(^|[[:space:]])gh[[:space:]]+pr[[:space:]]+merge\b' <<<"$seg" \
    && block "gh pr merge (use bash .claude/skills/deliver-feature/ship.sh <pr>)"
  grep -Eq '(^|[[:space:]])gh[[:space:]]+release[[:space:]]+create\b' <<<"$seg" \
    && block "gh release create (requires explicit maintainer approval)"
  grep -Eq 'kind[[:space:]]+delete[[:space:]]+cluster.*(--name|-n)[[:space:]=]+["'\'']?mimic-e2e["'\'']?([[:space:]]|$)' <<<"$seg" \
    && block "deleting the maintainer's kind cluster mimic-e2e"
  grep -Eq '(^|[[:space:]])kind[[:space:]]+delete[[:space:]]+clusters\b' <<<"$seg" \
    && block "deleting all kind clusters"

  # Guard e2e script invocations: strip leading whitespace, env vars, nohup, and timeout ...
  run=$(sed -E 's/^[[:space:]]+//' <<<"$seg")
  for _ in 1 2 3 4 5; do
    prev=$run
    run=$(sed -E \
      's/^([A-Za-z_][A-Za-z0-9_]*=("[^"]*"|'\''[^'\'']*'\''|[^[:space:]]*)[[:space:]]+)+//; s/^nohup[[:space:]]+//; s/^timeout([[:space:]]+((-k|-s|--kill-after|--signal)[[:space:]]+[^[:space:]]+|--?[a-zA-Z-]+(=[^[:space:]]+)?))*[[:space:]]+[^[:space:]]+[[:space:]]+//' <<<"$run")
    [[ $run == "$prev" ]] && break
  done

  # Syntax checks (`bash -n`, `sh -n`) never execute the script.
  grep -Eq '^(bash|sh)([[:space:]]+-[a-zA-Z]+)*[[:space:]]+-[a-zA-Z]*n[a-zA-Z]*([[:space:]]|$)' <<<"$run" && continue

  # Strip optional `bash|sh [-exuo]*` shell wrapper.
  run=$(sed -E 's/^(bash|sh)([[:space:]]+-[exuo]+)*[[:space:]]+//' <<<"$run")

  if grep -Eq '^([^[:space:]]*/)?scripts/e2e-autoscaling\.sh([[:space:]]|$)' <<<"$run"; then
    # e2e-autoscaling.sh uses its own mimic-autoscaling cluster by default; only block explicit mimic-e2e.
    if grep -Eq '(^|[[:space:]])CLUSTER=' <<<"$seg"; then
      eff_cluster=$(sed -En 's/.*(^|[[:space:]])CLUSTER=("([^"]*)"|'\''([^'\'']*)'\''|([^[:space:]"'\'']*)).*/\3\4\5/p' <<<"$seg" | tail -n 1)
    else
      eff_cluster="$exported_cluster"
    fi
    [[ $eff_cluster != "mimic-e2e" ]] || block "scripts/e2e-autoscaling.sh on the maintainer's cluster mimic-e2e"
  elif grep -Eq '^([^[:space:]]*/)?scripts/e2e(-load|-journey)?\.sh([[:space:]]|$)' <<<"$run"; then
    # e2e.sh, e2e-load.sh, and e2e-journey.sh default to mimic-e2e; require a non-empty, non-mimic-e2e CLUSTER.
    if grep -Eq '(^|[[:space:]])CLUSTER=' <<<"$seg"; then
      eff_cluster=$(sed -En 's/.*(^|[[:space:]])CLUSTER=("([^"]*)"|'\''([^'\'']*)'\''|([^[:space:]"'\'']*)).*/\3\4\5/p' <<<"$seg" | tail -n 1)
    else
      eff_cluster="$exported_cluster"
    fi
    [[ -n $eff_cluster ]] || block "scripts/e2e*.sh without CLUSTER= (use CLUSTER=mimic-e2e2)"
    [[ $eff_cluster != "mimic-e2e" ]] || block "scripts/e2e*.sh on the maintainer's cluster mimic-e2e"
  fi
done < <(sed -E 's/(&&|\|\||;|\|)/\n/g' <<<"$cmd")

exit 0
