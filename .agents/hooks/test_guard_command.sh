#!/usr/bin/env bash
# Self-test for .agents/hooks/guard-command.sh.
# Feeds Antigravity PreToolUse JSON payloads and verifies decision == allow|deny.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0

check() { # expected-decision command
  local want=$1 cmd=$2 out got
  out=$(jq -n --arg c "$cmd" '{toolCall:{name:"run_command",args:{CommandLine:$c}}}' | "$here/guard-command.sh")
  got=$(jq -r '.decision // "INVALID"' <<<"$out" 2>/dev/null || echo "INVALID")
  if [[ $got != "$want" ]]; then
    echo "FAIL want=$want got=$got cmd=$cmd out=$out"
    fail=1
  else
    echo "ok   $want $cmd"
  fi
}

# Must deny
check deny 'git push origin main'
check deny 'git push origin HEAD:main'
check deny 'cd x && git push -q origin main'
check deny 'git push --force origin feat'
check deny 'git push -f origin feat'
check deny 'git push --force-with-lease'
check deny 'git push origin +feat'
check deny 'git push origin --delete feat'
check deny 'git push origin :feat'
check deny 'git push origin feat:main'
check deny 'git push origin main:main'
check deny 'git push -d origin feat'
check deny 'git push -uf origin feat'
check deny 'git push --mirror'
check deny 'git push --all origin'
check deny 'git -c user.name=x push origin main'
check deny 'gh pr merge 12 --merge'
check deny 'gh release create v0.3.0'
check deny 'git push origin v0.2.0'
check deny 'git push origin refs/tags/v0.3.0'
check deny 'git push --tags origin'
check deny 'git push --follow-tags origin feat'
check deny 'kind delete cluster --name mimic-e2e'
check deny 'kind delete cluster -n mimic-e2e'
check deny 'kind delete cluster --name="mimic-e2e"'
check deny 'kind delete clusters --all'
check deny 'scripts/e2e.sh'
check deny 'KEEP_CLUSTER=0 scripts/e2e.sh'
check deny 'cd w && CLUSTER=mimic-e2e scripts/e2e-load.sh --suite'
check deny 'CLUSTER="mimic-e2e" scripts/e2e.sh'
check deny 'export CLUSTER=mimic-e2e; scripts/e2e.sh'
check deny 'scripts/e2e.sh; export CLUSTER=mimic-e2e2'
check deny 'nohup scripts/e2e.sh'
check deny 'CLUSTER=mimic-e2e scripts/e2e-autoscaling.sh'
check deny 'bash -x scripts/e2e.sh'
check deny 'E2E_SUITE=core scripts/e2e.sh'
check deny 'scripts/e2e-journey.sh'
check deny 'CLUSTER=mimic-e2e scripts/e2e-journey.sh'

# Must allow
check allow 'cd w && CLUSTER=mimic-e2e2 timeout 5400 scripts/e2e.sh'
check allow 'E2E_SUITE=core CLUSTER=mimic-e2e2 scripts/e2e.sh'
check allow 'CLUSTER=mimic-journey scripts/e2e-journey.sh'
check allow 'export CLUSTER=mimic-e2e2; scripts/e2e.sh'
check allow 'nohup CLUSTER=mimic-e2e2 scripts/e2e.sh'
check allow 'scripts/e2e-autoscaling.sh'
check allow 'bash -n scripts/e2e.sh'
check allow 'git push origin v2-ingest'
check allow 'git push -q -u origin mesh/456-gateway'
check allow 'git push -u origin feat'
check allow 'git push origin HEAD:mesh/457-http'
check allow 'git pull --no-rebase origin main && cargo test && git push'
check allow 'git push -u origin feat && echo v1'
check allow 'bash .claude/skills/deliver-feature/ship.sh 583'
check allow 'kind delete cluster --name mimic-e2e2'
check allow 'gh pr view 12 --json state'
check allow 'git log --oneline main'

exit $fail
