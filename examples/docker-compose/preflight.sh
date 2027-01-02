#!/usr/bin/env bash
# Read-only preflight check for Docker Compose mode (spec §7.12, DCP-27, #993).
# Verifies Linux container runtime, Docker Compose v2, CAP_NET_ADMIN, and kernel nf_tables support
# using one ephemeral read-only mimic-init container before creating Compose containers.
set -euo pipefail

script_dir=$(cd "$(dirname "$0")" && pwd)
docker_bin=${DOCKER_CMD:-docker}

if ! command -v "$docker_bin" >/dev/null 2>&1; then
  echo "preflight failed: container runtime '$docker_bin' was not found on PATH" >&2
  exit 1
fi

if [[ -n ${MIMIC_INIT_IMAGE:-} ]]; then
  init_image=$MIMIC_INIT_IMAGE
else
  compose_override="$script_dir/compose.mimic.yaml"
  if [[ ! -f $compose_override ]]; then
    echo "preflight failed: MIMIC_INIT_IMAGE is unset and $compose_override was not found" >&2
    exit 1
  fi
  init_image=$(sed -n 's/.*\${MIMIC_INIT_IMAGE:-\([^}]*\)}.*/\1/p' "$compose_override" | head -n 1)
  if [[ -z $init_image ]]; then
    echo "preflight failed: could not resolve default MIMIC_INIT_IMAGE from $compose_override" >&2
    exit 1
  fi
fi

if ! os_type=$("$docker_bin" info --format '{{.OSType}}' 2>&1); then
  echo "preflight failed: cannot reach container runtime with '$docker_bin info': $os_type" >&2
  exit 1
fi
os_type=$(printf '%s' "$os_type" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')
if [[ $os_type != "linux" ]]; then
  echo "preflight failed: Docker Compose mode requires a Linux container host (got OSType='$os_type')" >&2
  exit 1
fi

if ! compose_version=$("$docker_bin" compose version --short 2>&1); then
  echo "preflight failed: Docker Compose v2 plugin is required ('$docker_bin compose version --short' failed): $compose_version" >&2
  exit 1
fi

if ! check_output=$("$docker_bin" run --rm \
  --read-only \
  --security-opt no-new-privileges:true \
  --cap-drop ALL \
  --cap-add NET_ADMIN \
  --user 0 \
  -e MIMIC_REDIRECT_TARGET=netns \
  -e MIMIC_REDIRECT_ACTION=check \
  "$init_image" 2>&1); then
  echo "preflight failed: nftables/capability check failed using $init_image" >&2
  printf '%s\n' "$check_output" >&2
  exit 1
fi

echo "preflight passed: os=linux compose=$compose_version image=$init_image"
