#!/usr/bin/env bash
# Tests of guard-bash.sh: each case feeds a Bash tool call and checks allow (0) or block (2).
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0
check() { # expected-exit command
  local got
  jq -n --arg c "$2" '{tool_input:{command:$c}}' | "$here/guard-bash.sh" 2>/dev/null; got=$?
  if [[ $got != "$1" ]]; then echo "FAIL want $1 got $got: $2"; fail=1; else echo "ok   $1 $2"; fi
}
check 2 'git push origin main'
check 2 'git push origin HEAD:main'
check 2 'cd x && git push -q origin main'
check 2 'git push --force origin feat'
check 2 'git push -f origin feat'
check 2 'git push --force-with-lease'
check 2 'git push origin +feat'
check 2 'git push origin --delete feat'
check 2 'git push origin :feat'
check 2 'gh pr merge 12 --merge'
check 2 'kind delete cluster --name mimic-e2e'
check 2 'git push origin feat:main'
check 2 'git push origin main:main'
check 2 'git push -d origin feat'
check 2 'git push -uf origin feat'
check 2 'git push --mirror'
check 2 'git push --all origin'
check 2 'git -c user.name=x push origin main'
check 2 'kind delete cluster -n mimic-e2e'
check 2 'kind delete clusters --all'
check 2 'scripts/e2e.sh'
check 2 'KEEP_CLUSTER=0 scripts/e2e.sh'
check 2 'cd w && CLUSTER=mimic-e2e scripts/e2e-load.sh --suite'
check 2 'git push origin v0.2.0'
check 2 'git push origin refs/tags/v0.3.0'
check 2 'git push --tags origin'
check 2 'git push --follow-tags origin feat'
check 2 'gh release create v0.3.0'
check 2 'scripts/e2e.sh; export CLUSTER=mimic-e2e2'
check 2 'nohup scripts/e2e.sh'
check 2 'CLUSTER=mimic-e2e scripts/e2e-autoscaling.sh'
check 2 'export CLUSTER=mimic-e2e; scripts/e2e.sh'
check 2 'bash -x scripts/e2e.sh'
check 0 'cd w && CLUSTER=mimic-e2e2 timeout 5400 scripts/e2e.sh'
check 0 'export CLUSTER=mimic-e2e2; scripts/e2e.sh'
check 0 'nohup CLUSTER=mimic-e2e2 scripts/e2e.sh'
check 0 'scripts/e2e-autoscaling.sh'
check 0 'bash -n scripts/e2e.sh'
check 0 'git push origin v2-ingest'
check 0 'git push -q -u origin mesh/456-gateway'
check 0 'git push -u origin feat'
check 0 'git push origin HEAD:mesh/457-http'
check 0 'git pull --no-rebase origin main && cargo test && git push'
check 0 'bash .claude/skills/deliver-feature/ship.sh 583'
check 0 'kind delete cluster --name mimic-e2e2'
check 0 'gh pr view 12 --json state'
check 0 'git log --oneline main'
exit $fail
