#!/usr/bin/env bash
# The local mode with Docker Compose (#585) in a throwaway Fedora VM (scripts/vm-run.sh), with the Podman 6, the Docker
# Engine and the Docker Compose of the distribution.
# Usage: IMAGE=… INIT_IMAGE=… scripts/e2e-compose-vm.sh suite|restart IMAGE_TAR
#   suite    scripts/e2e-compose.sh on rootless Podman. For a machine with an older Podman, as the runners of CI.
#   restart  a restart of the Docker daemon, then a reboot with Docker and with rootless Podman. CI does not run it.
# IMAGE_TAR is the output of docker save "$IMAGE" "$INIT_IMAGE". The environment of vm-run.sh applies too.
set -euo pipefail
cd "$(dirname "$0")/.."

if (( $# != 2 )) || [[ $1 != suite && $1 != restart ]] || [[ ! -f $2 || -z ${IMAGE:-} || -z ${INIT_IMAGE:-} ]]; then
  sed -n '4,7s/^# //p' "$0" >&2
  exit 2
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar -czf "$work/repo.tar.gz" examples/docker-compose deploy/helm/mimic/dashboards scripts/e2e scripts/e2e-compose.sh docs/wiki/Docker-Compose.md
cp "$2" "$work/images.tar"
VM_OS=fedora scripts/vm-run.sh --copy "$work/repo.tar.gz" --copy "$work/images.tar" \
  scripts/e2e/compose/guest.sh "$1" "$IMAGE" "$INIT_IMAGE"
