#!/usr/bin/env bash
# INJ-17: the mimic-init image runs as UID 65532 by default, has no shell, prints its version,
# and carries iptables-restore and ip6tables-restore with the nft backend.
# DCP-03: the image runs nft, so each library of nft is in the image.
# Usage: scripts/check-init-image.sh <image>
set -euo pipefail
image=${1:?usage: check-init-image.sh <image>}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)

fail() { echo "FAIL inj_17: $*" >&2; exit 1; }

user=$(docker inspect --format '{{.Config.User}}' "$image")
[[ $user == 65532:65532 ]] || fail "image user is '$user', want 65532:65532"

for shell in /bin/sh /bin/bash /busybox/sh; do
  if docker run --rm --entrypoint "$shell" "$image" -c true >/dev/null 2>&1; then
    fail "$shell exists in the image"
  fi
done

out=$(docker run --rm --entrypoint /usr/local/bin/mimic-init "$image" --version)
[[ $out == "mimic-init $version" ]] || fail "mimic-init --version printed '$out', want 'mimic-init $version'"

for restore in iptables-restore ip6tables-restore; do
  out=$(docker run --rm --entrypoint "/usr/sbin/$restore" "$image" --version)
  [[ $out == *"(nf_tables)"* ]] || fail "$restore is not the nft backend: '$out'"
done
echo "ok inj_17: user 65532, no shell, mimic-init $version, nft backend"

out=$(docker run --rm --entrypoint /usr/sbin/nft "$image" --version) ||
  { echo "FAIL dcp_03: nft --version failed" >&2; exit 1; }
echo "ok dcp_03: $out"

# DCP-03: the scan and the SBOM see only what dpkg metadata lists (the distroless status.d form).
# Each file that the image adds to its runtime base, except mimic's own binary, is a file of a
# listed package: its MD5 is in the md5sums or in the Conffiles of that package.
base=$(sed -n 's/^ARG RUNTIME_IMAGE=//p' "$(dirname "$0")/../Dockerfile")
platform=$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$image")
work=$(mktemp -d)
cids=()
trap 'docker rm -f "${cids[@]}" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
for side in base image; do
  ref=${!side}
  cids+=("$(docker create --platform "$platform" "$ref" /never-started)")
  mkdir "$work/$side"
  docker export "${cids[-1]}" | tar -x -C "$work/$side"
done

status=$work/image/var/lib/dpkg/status.d
# A stanza of the base that changed would give the base's files the wrong version.
for stanza in "$work"/base/var/lib/dpkg/status.d/*; do
  cmp -s "$stanza" "$status/${stanza##*/}" ||
    { echo "FAIL dcp_03: the base's status.d/${stanza##*/} changed" >&2; exit 1; }
done
for stanza in "$status"/*; do
  [[ $stanza == *.md5sums ]] && continue
  grep -qx "Package: ${stanza##*/}" "$stanza" || continue
  cat "$stanza"
  cat "$stanza.md5sums" 2>/dev/null || true
done >"$work/listed"

added=0
unlisted=()
while IFS= read -r -d '' file; do
  cmp -s "$work/image/$file" "$work/base/$file" && continue
  added=$((added + 1))
  sum=$(md5sum <"$work/image/$file")
  grep -qF "${sum%% *}" "$work/listed" || unlisted+=("/$file")
done < <(cd "$work/image" && find . -type f ! -path './usr/local/bin/mimic-init' \
  ! -path './var/lib/dpkg/status.d/*' -printf '%P\0')
((added > 0)) || { echo "FAIL dcp_03: found no file that the image adds to $base" >&2; exit 1; }
((${#unlisted[@]} == 0)) || {
  echo "FAIL dcp_03: ${#unlisted[@]} of $added added files are in no package of status.d:" >&2
  printf '  %s\n' "${unlisted[@]}" >&2
  exit 1
}
echo "ok dcp_03: each of the $added added files is a file of a package in status.d"
