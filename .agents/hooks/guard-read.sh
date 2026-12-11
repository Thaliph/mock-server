#!/usr/bin/env bash
# Antigravity PreToolUse hook for file-read and search tools (.agents/hooks.json).
# Mirrors .claude/settings.json permissions.deny so sensitive credential files are never read.
set -uo pipefail

deny() {
  local reason="blocked by .agents/hooks/guard-read.sh: $1"
  jq -n --arg r "$reason" '{decision: "deny", reason: $r}'
  exit 0
}

allow() {
  echo '{"decision":"allow"}'
  exit 0
}

command -v jq >/dev/null || {
  echo '{"decision":"deny","reason":"blocked by .agents/hooks/guard-read.sh: jq is missing"}'
  exit 0
}

command -v realpath >/dev/null || {
  echo '{"decision":"deny","reason":"blocked by .agents/hooks/guard-read.sh: realpath is missing"}'
  exit 0
}

payload=$(cat)
path=$(jq -r '.toolCall.args.Path // .toolCall.args.TargetFile // .toolCall.args.SearchPath // ""' <<<"$payload")
cwd=$(jq -r '.cwd // ""' <<<"$payload")

[[ -n $path ]] || allow

home_dir="${HOME:-/nonexistent}"
if [[ $home_dir != "/nonexistent" ]]; then
  home_dir=$(realpath -m -- "$home_dir")
fi

# Normalize leading ~/ (and ~) to $HOME
if [[ $path == "~" ]]; then
  path="$home_dir"
elif [[ $path == "~/"* ]]; then
  path="${home_dir}/${path#\~/}"
fi

if [[ $cwd == "~" ]]; then
  cwd="$home_dir"
elif [[ $cwd == "~/"* ]]; then
  cwd="${home_dir}/${cwd#\~/}"
fi

# Resolve relative paths against .cwd before canonicalizing
if [[ $path != /* && -n $cwd ]]; then
  path="${cwd%/}/${path}"
fi

canon=$(realpath -m -- "$path")

# Block .env and .env.* as basename or any path component (e.g. /.env/ or /.env/.)
if [[ $canon =~ (^|/)\.env(\.[^/]*)?(/|$) ]]; then
  deny "reading .env files is forbidden"
fi

# Block Claude local settings
if [[ $canon == *"/.claude/settings.local.json" || $canon == *"/.claude/settings.local.json/"* ]]; then
  deny "reading .claude/settings.local.json is forbidden"
fi

# Block host credential paths (mirrors .claude/settings.json)
case "$canon" in
  "${home_dir}/.ssh"|"${home_dir}/.ssh/"*)
    deny "reading ~/.ssh credentials is forbidden"
    ;;
  "${home_dir}/.config/gh"|"${home_dir}/.config/gh/"*)
    deny "reading ~/.config/gh credentials is forbidden"
    ;;
  "${home_dir}/.docker/config.json"|"${home_dir}/.docker/config.json/"*)
    deny "reading ~/.docker/config.json is forbidden"
    ;;
  "${home_dir}/.kube/config"|"${home_dir}/.kube/config/"*)
    deny "reading ~/.kube/config is forbidden"
    ;;
esac

allow
