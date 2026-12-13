#!/usr/bin/env bash
# Self-test for .agents/hooks/guard-read.sh.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
fail=0

# Pin HOME so traversal cases targeting /home/master stay deterministic in CI.
export HOME=/home/master

check_payload() { # expected-decision label payload
  local want=$1 label=$2 payload=$3 out got
  out=$(printf '%s' "$payload" | "$here/guard-read.sh")
  got=$(jq -r '.decision // "INVALID"' <<<"$out" 2>/dev/null || echo "INVALID")
  if [[ $got != "$want" ]]; then
    echo "FAIL want=$want got=$got ($label) out=$out"
    fail=1
  else
    echo "ok   $want $label"
  fi
}

check() { # expected-decision path [cwd]
  local want=$1 path=$2 cwd=${3:-} payload
  payload=$(jq -n --arg p "$path" --arg c "$cwd" \
    'if $c == "" then {toolCall:{name:"read_file",args:{Path:$p}}} else {cwd:$c,toolCall:{name:"read_file",args:{Path:$p}}} end')
  check_payload "$want" "$path${cwd:+ (cwd=$cwd)}" "$payload"
}

check deny "/home/master/mock-server/.env"
check deny "/home/master/mock-server/deploy/.env.production"
check deny "/home/master/mock-server/.env/."
check deny "/home/master/mock-server/.env/secret"
check deny "/home/master/mock-server/.claude/settings.local.json"
check deny "${HOME}/.ssh/id_ed25519"
check deny "~/.ssh/config"
check deny "../.ssh/id_ed25519" "/home/master/mock-server"
check deny "../../.ssh/id_ed25519" "/home/master/mock-server/crates"
check deny "${HOME}/.config/gh/hosts.yml"
check deny "${HOME}/.docker/config.json"
check deny "${HOME}/.kube/config"
check deny "/home/master/x/../.kube/config"

check_payload deny "view_file TargetFile=.env" \
  "$(jq -n '{toolCall:{name:"view_file",args:{TargetFile:"/home/master/mock-server/.env"}}}')"
check_payload deny "view_file_outline TargetFile=~/.ssh/id_ed25519" \
  "$(jq -n '{toolCall:{name:"view_file_outline",args:{TargetFile:"~/.ssh/id_ed25519"}}}')"
check_payload deny "view_code_item TargetFile=../../.kube/config (cwd=/home/master/mock-server/a)" \
  "$(jq -n '{cwd:"/home/master/mock-server/a",toolCall:{name:"view_code_item",args:{TargetFile:"../../.kube/config"}}}')"
check_payload deny "grep_search SearchPath=~/.config/gh" \
  "$(jq -n '{toolCall:{name:"grep_search",args:{SearchPath:"~/.config/gh"}}}')"

check allow "/home/master/mock-server/AGENTS.md"
check allow "/home/master/mock-server/.claude/settings.json"
check allow "/home/master/mock-server/docs/SPEC.md"
check allow "/home/master/mock-server/crates/mimic-core/src/lib.rs"
check allow "AGENTS.md" "/home/master/mock-server"
check_payload allow "view_file TargetFile=AGENTS.md" \
  "$(jq -n '{cwd:"/home/master/mock-server",toolCall:{name:"view_file",args:{TargetFile:"AGENTS.md"}}}')"
check_payload allow "grep_search SearchPath=crates/mimic-core" \
  "$(jq -n '{cwd:"/home/master/mock-server",toolCall:{name:"grep_search",args:{SearchPath:"crates/mimic-core"}}}')"

exit $fail
