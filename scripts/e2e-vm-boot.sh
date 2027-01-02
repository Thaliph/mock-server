#!/usr/bin/env bash
# The release archive of a virtual machine on a real boot (#860, spec §7.11): the real units and binaries, installed as
# docs/wiki/VM.md says, in a Debian 13 VM of scripts/vm-run.sh (its header has the host requirements: /dev/kvm, rootless
# Podman). A fake controller runs in the VM. There is no cluster.
#   scripts/e2e-vm-boot.sh [<archive.tar.gz>] [DIRECTIVE=VALUE]...
# Without an archive, it builds the amd64 archive of this checkout (scripts/build-external-archive.sh, Docker). Each
# DIRECTIVE=VALUE is a setting that the units do not have: the test adds it to both units, one by one, then all together.
# The checks are in scripts/vm/boot-guest.sh. Exit 0 when all pass.
set -euo pipefail
cd "$(dirname "$0")/.."

if [[ ${1:-} == *.tar.gz ]]; then
  archive=$1
  shift
else
  out=$(mktemp -d)
  trap 'rm -rf "$out"' EXIT
  scripts/build-external-archive.sh amd64 "$out"
  archive=$(echo "$out"/*.tar.gz)
fi
scripts/check-external-archive.sh "$archive"

log=$(mktemp)
trap 'rm -rf "$log" ${out:+"$out"}' EXIT
scripts/vm-run.sh --copy "$archive" --copy docs/wiki/VM.md --copy scripts/vm/boot_servers.py --copy scripts/e2e/apps/vm_server.py \
  scripts/vm/boot-guest.sh "$(basename "$archive")" "$@" | tee "$log"
# A harness that loses the status of the guest must not pass.
grep -q '^ok vm_boot: ' "$log" || { echo "FAIL vm_boot: the guest did not reach its last check" >&2; exit 1; }
