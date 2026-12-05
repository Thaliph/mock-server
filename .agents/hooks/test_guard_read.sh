#!/usr/bin/env bash
# Self-test for .agents/hooks/guard-read.sh.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0

check() { # expected-decision path
  local want=$1 path=$2 out got
  out=$(jq -n --arg p "$path" '{toolCall:{name:"read_file",args:{Path:$p}}}' | "$here/guard-read.sh")
  got=$(jq -r '.decision // "INVALID"' <<<"$out" 2>/dev/null || echo "INVALID")
  if [[ $got != "$want" ]]; then
    echo "FAIL want=$want got=$got path=$path out=$out"
    fail=1
  else
    echo "ok   $want $path"
  fi
}

check deny "/home/master/mock-server/.env"
check deny "/home/master/mock-server/deploy/.env.production"
check deny "/home/master/mock-server/.claude/settings.local.json"
check deny "${HOME}/.ssh/id_ed25519"
check deny "~/.ssh/config"
check deny "${HOME}/.config/gh/hosts.yml"
check deny "${HOME}/.docker/config.json"
check deny "${HOME}/.kube/config"

check allow "/home/master/mock-server/AGENTS.md"
check allow "/home/master/mock-server/.claude/settings.json"
check allow "/home/master/mock-server/docs/SPEC.md"
check allow "/home/master/mock-server/crates/mimic-core/src/lib.rs"

exit $fail
