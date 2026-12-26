#!/usr/bin/env bash
# The release archive of a virtual machine (spec §7.11, VM-15, #586):
#   scripts/build-external-archive.sh <amd64|arm64> <out dir>
# Builds the static mimic-sidecar and mimic-init (Dockerfile stage `external`, musl target) for the
# platform, adds the units of deploy/vm/, and writes to <out dir>
#   mimic-external-<version>-linux-<arch>.tar.gz and mimic-external-<version>-linux-<arch>.tar.gz.sha256
# The archive is reproducible from the same binaries: sorted names, owner 0, the mtime of the
# commit. On a host of the same architecture, both binaries must print `<binary> <version>`.
# It signs nothing: the release workflow signs the archive (cosign sign-blob).
# Then run scripts/check-external-archive.sh on the archive.
set -euo pipefail
cd "$(dirname "$0")/.."
arch=${1:-}
out=${2:-}
[[ ($arch == amd64 || $arch == arm64) && -n $out ]] \
  || { echo "usage: build-external-archive.sh <amd64|arm64> <out dir>" >&2; exit 2; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name=mimic-external-$version-linux-$arch
mtime=$(git log -1 --format=%ct)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
docker buildx build --platform "linux/$arch" --target external --output "type=local,dest=$work/bin" .

dir=$work/$name
mkdir -p "$dir" "$out"
install -m 0755 "$work/bin/mimic-sidecar" "$work/bin/mimic-init" "$dir/"
install -m 0644 deploy/vm/mimic-redirect.service deploy/vm/mimic-sidecar.{service,socket} deploy/vm/mimic-ports.service \
  deploy/vm/mimic-app.conf deploy/vm/mimic.env.example "$dir/"

host=$(uname -m)
if [[ ($arch == amd64 && $host == x86_64) || ($arch == arm64 && $host == aarch64) ]]; then
  for bin in mimic-sidecar mimic-init; do
    printed=$("$dir/$bin" --version)
    [[ $printed == "$bin $version" ]] || { echo "FAIL vm_15: $bin --version printed '$printed'" >&2; exit 1; }
  done
fi

tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$mtime" --format=gnu \
  -cf - "$name" | gzip -n -9 > "$out/$name.tar.gz"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "built $out/$name.tar.gz"
