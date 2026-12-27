#!/usr/bin/env bash
# INJ-17: the mimic-init image runs as UID 65532 by default, has no shell, prints its version,
# and carries iptables-restore and ip6tables-restore with the nft backend.
# DCP-03: the image runs nft, so each library of nft is in the image.
# DCP-02: with the target netns, `hold` and `install` work on the real kernel.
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

# DCP-02: `mimic-init` with the target netns, on the kernel of this machine. Each container has its
# own network namespace, or joins one of this script. None is privileged or in a host namespace.
fail() { echo "FAIL dcp_02: $*" >&2; exit 1; }
busybox=busybox:musl@sha256:80e38f9a1b39188b8bdb28879178edb322a4402b081a9aedda1924609decd6f6
name=mimic-dcp-02-$$
holder=$name-holder
trap 'docker rm -f "${cids[@]}" "$holder" "$name-servers" "$name-plain" >/dev/null 2>&1 || true; docker network rm "$name" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
docker network create "$name" >/dev/null
# The options of the holder in the override file (spec §7.12).
opts=(--user 0:0 --cap-drop ALL --security-opt no-new-privileges --read-only
  -e MIMIC_REDIRECT_TARGET=netns -e "MIMIC_EXCLUDE_INBOUND_PORTS=9090,8081")
holder_opts=("${opts[@]}" --cap-add NET_ADMIN)

wait_holding() { # <number of starts>
  for _ in $(seq 100); do
    [[ $(docker logs "$holder" 2>&1 | grep -c '"message":"holding"') == "$1" ]] && return
    sleep 0.2
  done
  docker logs "$holder" >&2
  fail "the holder did not log 'holding' for start $1"
}

# The rules of DCP-01 as `nft` lists them. `nft` can print the priority -100 as dstnat.
cat >"$work/want" <<'RULES'
table inet mimic {
chain inbound {
type nat hook prerouting priority dstnat; policy accept;
fib daddr type local tcp dport != { 8081, 9090 } redirect to :15006
}
chain outbound {
type nat hook output priority dstnat; policy accept;
meta skuid 1337 return
ip daddr != 127.0.0.0/8 fib daddr type local tcp dport != { 8081, 9090 } redirect to :15006
ip6 daddr != { ::1, fe80::/10 } fib daddr type local tcp dport != { 8081, 9090 } redirect to :15006
oifname "lo" return
tcp dport 53 return
ip daddr 169.254.0.0/16 return
ip6 daddr fe80::/10 return
ip daddr 100.100.100.200 return
ip6 daddr fd00:ec2::254 return
ip6 daddr fd20:ce::254 return
ip6 daddr fd00:c1::a9fe:a9fe return
ip6 daddr fd00:42::42 return
ip6 daddr fd00:a9fe:a9fe::1 return
meta l4proto tcp redirect to :15001
}
chain filter {
type filter hook output priority filter; policy accept;
meta skuid != 1337 udp dport 443 reject
}
}
RULES
check_rules() { # <when>
  # The command of the health check, in the container, with its capabilities.
  docker exec "$holder" nft list table inet mimic >"$work/table" || fail "$1: no table inet mimic"
  sed -e 's/^[[:space:]]*//' -e '/^$/d' -e 's/priority -100;/priority dstnat;/' "$work/table" |
    diff "$work/want" - >&2 || fail "$1: the rules are not the rules of DCP-01"
}

docker run -d --name "$holder" --network "$name" "${holder_opts[@]}" \
  -e MIMIC_REDIRECT_ACTION=hold "$image" >/dev/null
wait_holding 1
check_rules "after the start"

# capset acts on one thread, and the logger has its own: read each thread of PID 1. The bounding set
# shows that the container had NET_ADMIN (bit 12).
docker run --rm --network none --cap-drop ALL --pid "container:$holder" "$busybox" \
  sh -c 'cat /proc/1/task/*/status' >"$work/threads"
threads=$(grep -c '^CapEff:' "$work/threads")
((threads >= 2)) || fail "found $threads thread, want the main thread and the logger"
[[ $(grep -c '^CapBnd:[[:space:]]0000000000001000$' "$work/threads") == "$threads" ]] ||
  fail "the bounding set is not NET_ADMIN only"
[[ $(grep -cE '^Cap(Inh|Prm|Eff|Amb):[[:space:]]0000000000000000$' "$work/threads") == $((4 * threads)) ]] ||
  { grep '^Cap' "$work/threads" >&2; fail "a thread of the holder keeps a capability"; }

# A call to an own address goes to the port of the sidecar, on IPv4 and on IPv6. The network has no
# IPv6, so the test adds an address to the namespace of the holder.
docker run -d --name "$name-servers" --network "container:$holder" --cap-drop ALL --cap-add NET_ADMIN \
  "$busybox" sh -c 'ip -6 addr add fd00:585::1/128 dev lo && mkdir /tmp/app /tmp/sidecar &&
    echo app >/tmp/app/who && echo sidecar >/tmp/sidecar/who &&
    httpd -p 15006 -h /tmp/sidecar && exec httpd -f -p 8000 -h /tmp/app' >/dev/null
call() { # <uid> <address>
  docker run --rm --network "container:$holder" --cap-drop ALL --user "$1" "$busybox" \
    wget -q -T 5 -O - "http://$2:8000/who" 2>&1 || true
}
for _ in $(seq 50); do
  [[ $(call 1000 127.0.0.1) == app ]] && break
  sleep 0.2
done
own4=$(docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$holder")
while read -r uid address want; do
  got=$(call "$uid" "$address")
  [[ $got == "$want" ]] || fail "a call of UID $uid to $address reached '$got', want '$want'"
done <<CALLS
1000 $own4 sidecar
1000 [fd00:585::1] sidecar
1337 $own4 app
1337 [fd00:585::1] app
1000 127.0.0.1 app
1000 [::1] app
CALLS
docker rm -f "$name-servers" >/dev/null

docker restart "$holder" >/dev/null
wait_holding 2
check_rules "after docker restart"
start=$(date +%s%N)
docker stop "$holder" >/dev/null
took=$((($(date +%s%N) - start) / 1000000))
code=$(docker inspect --format '{{.State.ExitCode}}' "$holder")
[[ $code == 0 ]] || fail "docker stop gave the exit code $code, want 0"
((took < 2000)) || fail "docker stop took $took ms, want less than 2000"
echo "ok dcp_02: hold has the rules, no capability in $threads threads, and stops in $took ms"

# Fail closed: with no NET_ADMIN, or if the kernel refuses capset, hold exits 1 and does not hold.
echo '{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[{"names":["capset"],"action":"SCMP_ACT_ERRNO"}]}' \
  >"$work/no-capset.json"
check_refused() { # <text of the error> <docker options>
  local out code=0
  out=$(timeout 60 docker run --rm --name "$name-plain" --network none "${opts[@]}" "${@:2}" \
    -e MIMIC_REDIRECT_ACTION=hold "$image" 2>&1) || code=$?
  [[ $code == 1 ]] || fail "$1: hold exited $code, want 1: $out"
  [[ $(grep -c '"level":"ERROR"' <<<"$out") == 1 && $out == *"$1"* && $out != *holding* ]] ||
    fail "$1: want one ERROR line and no 'holding': $out"
}
check_refused "cache initialization failed: Operation not permitted"
check_refused "cannot drop the capabilities" --cap-add NET_ADMIN \
  --security-opt "seccomp=$work/no-capset.json"
echo "ok dcp_02: hold exits 1 when the rules or the drop of the capabilities fail"

# The rules of another owner of the namespace stay. On Docker, its DNS is in the table ip nat. Podman
# makes no rule in the namespace, so the test adds a table.
docker run -d --name "$name-plain" --network "$name" --cap-drop ALL "$busybox" sleep 600 >/dev/null
ruleset() { # Without the table inet mimic, and without the counters, which traffic changes.
  docker run --rm --network "container:$name-plain" "${holder_opts[@]}" --entrypoint /usr/sbin/nft \
    "$image" list ruleset >"$work/ruleset"
  sed -e '/^table inet mimic {/,/^}/d' -e 's/ counter packets [0-9]* bytes [0-9]*//' "$work/ruleset"
}
ruleset >"$work/before"
if [[ $(docker --version) == podman* ]]; then
  docker run --rm --network "container:$name-plain" "${holder_opts[@]}" --entrypoint /usr/sbin/nft \
    "$image" add table ip other
  ruleset >"$work/before"
else
  grep -qF 127.0.0.11 "$work/before" || fail "found no DNS rule of Docker in the namespace"
fi
[[ -s $work/before ]] || fail "found no rule of another owner in the namespace"
docker run --rm --network "container:$name-plain" "${holder_opts[@]}" "$image" >/dev/null ||
  fail "install failed"
ruleset >"$work/after"
grep -q '^table inet mimic {' "$work/ruleset" || fail "install made no table inet mimic"
diff "$work/before" "$work/after" >&2 || fail "install changed the rules outside inet mimic"
echo "ok dcp_02: install keeps the rules of another owner"
