#!/usr/bin/env bash
# Antigravity PreToolUse hook for read_file (.agents/hooks.json).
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

path=$(jq -r '.toolCall.args.Path // ""')
base=$(basename "$path")
home_dir="${HOME:-/nonexistent}"

# Normalize leading ~/ to $HOME
if [[ $path == "~/"* ]]; then
  path="${home_dir}/${path#\~/}"
fi

# Block .env and .env.* anywhere
if [[ $base == ".env" || $base == .env.* ]]; then
  deny "reading .env files is forbidden"
fi

# Block Claude local settings
if [[ $path == *"/.claude/settings.local.json" || $path == ".claude/settings.local.json" ]]; then
  deny "reading .claude/settings.local.json is forbidden"
fi

# Block host credential paths (mirrors .claude/settings.json)
case "$path" in
  "${home_dir}/.ssh/"*|"${home_dir}/.ssh")
    deny "reading ~/.ssh credentials is forbidden"
    ;;
  "${home_dir}/.config/gh/"*|"${home_dir}/.config/gh")
    deny "reading ~/.config/gh credentials is forbidden"
    ;;
  "${home_dir}/.docker/config.json")
    deny "reading ~/.docker/config.json is forbidden"
    ;;
  "${home_dir}/.kube/config")
    deny "reading ~/.kube/config is forbidden"
    ;;
esac

allow
