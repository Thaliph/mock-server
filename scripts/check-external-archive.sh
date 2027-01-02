#!/usr/bin/env bash
# VM-15 (spec §7.11, #586): the release archive of a virtual machine.
#   scripts/check-external-archive.sh <dir>/mimic-external-<version>-linux-<amd64|arm64>.tar.gz
# Checks, in order: the SHA-256 file next to the archive; the files of the archive (exactly the two
# binaries, the four units, the drop-in and the example environment, under one directory); the two
# binaries are static ELF files of the architecture (no PT_INTERP, no DT_NEEDED); systemd-analyze
# verify accepts the units and the drop-in with no message, and finds no ordering cycle in a boot with
# cloud-init; the settings of §7.11 in the units, the drop-in and the example environment.
# Exit 0 when all pass, 1 at the first failure (one line naming it), 2 on a usage error.
# Tests: scripts/test_check_external_archive.sh.
set -euo pipefail
archive=${1:-}
[[ -f $archive ]] || { echo "usage: check-external-archive.sh <archive.tar.gz>" >&2; exit 2; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -1)

fail() { echo "FAIL vm_15: $*" >&2; exit 1; }

name=$(basename "$archive" .tar.gz)
case $name in
  "mimic-external-$version-linux-amd64") arch=amd64 machine="Advanced Micro Devices X86-64" ;;
  "mimic-external-$version-linux-arm64") arch=arm64 machine=AArch64 ;;
  *) fail "archive name $name.tar.gz is not mimic-external-$version-linux-<amd64|arm64>.tar.gz" ;;
esac

[[ -f $archive.sha256 ]] || fail "no $name.tar.gz.sha256 next to the archive"
(cd "$(dirname "$archive")" && sha256sum --quiet -c "$name.tar.gz.sha256" >/dev/null 2>&1) \
  || fail "the SHA-256 does not match $name.tar.gz"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Files: regular files only, all under the directory <name>/.
files=(mimic-sidecar mimic-init mimic-redirect.service mimic-sidecar.service mimic-sidecar.socket mimic-ports.service
  mimic-app.conf mimic.env.example)
while read -r entry; do
  entry=${entry%/}
  [[ $entry == "$name" ]] && continue
  [[ $entry == "$name/"* ]] || fail "unexpected file ${entry} outside $name/"
  base=${entry#"$name/"}
  [[ " ${files[*]} " == *" $base "* ]] || fail "unexpected file $base"
done < <(tar -tzf "$archive")
tar -xzf "$archive" -C "$work" --no-same-owner
dir=$work/$name
for file in "${files[@]}"; do
  [[ -f $dir/$file && ! -L $dir/$file ]] || fail "missing $file"
done

# Static binaries of the architecture. readelf output is captured first, so that a match cannot
# close the pipe early.
for bin in mimic-sidecar mimic-init; do
  header=$(readelf -hW "$dir/$bin" 2>&1) || fail "$bin is not an ELF file"
  [[ $header == *"Machine:"*"$machine"* ]] || fail "$bin is not an $arch binary"
  program_headers=$(readelf -lW "$dir/$bin" 2>&1)
  [[ $program_headers != *INTERP* ]] || fail "$bin has a PT_INTERP segment"
  dynamic=$(readelf -dW "$dir/$bin" 2>&1 || true)
  [[ $dynamic != *NEEDED* ]] || fail "$bin has a DT_NEEDED entry"
done

# systemd-analyze verify, in a root that holds the binaries and the units as the operator installs
# them, plus an app unit with the drop-in. It exits 0 on warnings, so any message fails. The root
# also gets the system units of the host (sysinit.target and the others that a service needs).
root=$work/root
units=$root/etc/systemd/system
mkdir -p "$root/usr/local/bin" "$root/bin" "$units/app.service.d" "$root/usr/lib/systemd"
cp -R /usr/lib/systemd/system "$root/usr/lib/systemd/"
cp "$dir/mimic-sidecar" "$dir/mimic-init" "$root/usr/local/bin/"
printf '#!/bin/sh\n' > "$root/usr/local/bin/app"
chmod 0755 "$root/usr/local/bin/app"
cp "$root/usr/local/bin/app" "$root/bin/true"
cp "$dir"/mimic-{redirect,sidecar,ports}.service "$dir/mimic-sidecar.socket" "$units/"
cp "$dir/mimic-app.conf" "$units/app.service.d/"
printf '[Service]\nExecStart=/usr/local/bin/app\n' > "$units/app.service"
analyze=$(cd "$work" && systemd-analyze verify --root="$root" \
  mimic-redirect.service mimic-sidecar.service mimic-sidecar.socket mimic-ports.service app.service 2>&1) \
  || fail "systemd-analyze verify failed: $analyze"
[[ -z $analyze ]] || fail "systemd-analyze verify printed: $analyze"

# The boot of a cloud image: cloud-init (ordering of the Debian and Ubuntu unit) and
# systemd-networkd, with the units of mimic enabled. systemd breaks a cycle by deleting a boot job.
# Only the cycle counts here: the units of the host name programs that the root does not hold.
cat > "$units/cloud-init.service" <<'UNIT'
[Unit]
DefaultDependencies=no
After=systemd-networkd-wait-online.service
Before=network-online.target sysinit.target shutdown.target
Conflicts=shutdown.target
[Service]
Type=oneshot
ExecStart=/usr/local/bin/app
UNIT
mkdir "$units/multi-user.target.wants"
for enabled in "$units"/{cloud-init,mimic-redirect,mimic-sidecar,app}.service \
  "$root"/usr/lib/systemd/system/systemd-networkd{,-wait-online}.service; do
  ln -s "${enabled#"$root"}" "$units/multi-user.target.wants/"
done
boot=$(cd "$work" && systemd-analyze verify --root="$root" multi-user.target 2>&1 || true)
[[ $boot != *"ordering cycle"* ]] || fail "$(grep "ordering cycle" <<<"$boot")"

# values <file> <key>: the values of every `key=` line, one per line (comments are not lines). As
# systemd does, it accepts spaces before the key and around `=`.
values() { sed -nE "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*//p" "$1"; }
# want <file> <key> <value>: exactly one `key=` line, with this value.
want() {
  [[ $(values "$1" "$2") == "$3" && $(values "$1" "$2" | wc -l) == 1 ]] \
    || fail "$(basename "$1"): want $2=$3 on exactly one line"
}
# none <file> <key>: no `key=` line.
none() { [[ $(values "$1" "$2" | wc -l) == 0 ]] || fail "$(basename "$1"): $2 is set"; }
# lists <file> <key> <word>: the `key=` lines hold the word.
lists() {
  [[ " $(values "$1" "$2" | tr '\n' ' ') " == *" $3 "* ]] || fail "$(basename "$1"): want $2=$3"
}

# Both units: the sandbox, and no other command than ExecStart= (a `+` prefix would escape it).
for unit in "$dir/mimic-redirect.service" "$dir/mimic-sidecar.service"; do
  for setting in EnvironmentFile=/etc/mimic/mimic.env NoNewPrivileges=yes ProtectSystem=strict \
    ProtectHome=yes PrivateTmp=yes PrivateDevices=yes ProtectKernelTunables=yes ProtectControlGroups=yes \
    ProtectKernelModules=yes ProtectKernelLogs=yes RestrictNamespaces=yes RestrictSUIDSGID=yes LockPersonality=yes \
    SystemCallArchitectures=native "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK"; do
    want "$unit" "${setting%%=*}" "${setting#*=}"
  done
  for key in AmbientCapabilities ExecCondition ExecStartPre ExecStartPost ExecStop ExecStopPost; do
    none "$unit" "$key"
  done
done

unit=$dir/mimic-sidecar.service
for setting in Type=notify Restart=always "Requires=mimic-sidecar.socket mimic-redirect.service" User=mimic \
  Sockets=mimic-sidecar.socket \
  CapabilityBoundingSet= StateDirectory=mimic StateDirectoryMode=0755 StartLimitIntervalSec=0 \
  ExecStart=/usr/local/bin/mimic-sidecar; do
  want "$unit" "${setting%%=*}" "${setting#*=}"
done
none "$unit" ExecReload
lists "$unit" After mimic-redirect.service
lists "$unit" After mimic-sidecar.socket

unit=$dir/mimic-redirect.service
for setting in Type=oneshot RemainAfterExit=yes CapabilityBoundingSet=CAP_NET_ADMIN \
  ExecStart=/usr/local/bin/mimic-init ExecReload=/usr/local/bin/mimic-init \
  "Environment=MIMIC_REDIRECT_TARGET=host MIMIC_REDIRECT_ACTION=install" DefaultDependencies=no \
  Conflicts=shutdown.target PartOf=nftables.service ReloadPropagatedFrom=nftables.service \
  Requires=mimic-sidecar.socket; do
  want "$unit" "${setting%%=*}" "${setting#*=}"
done
lists "$unit" After nftables.service
lists "$unit" After local-fs.target
lists "$unit" After mimic-sidecar.socket
lists "$unit" Before shutdown.target
none "$unit" User

# The ports that systemd holds (#867), and the unit that their connections activate.
unit=$dir/mimic-sidecar.socket
[[ $(values "$unit" 'Listen[A-Za-z]*' | tr '\n' ' ') == "127.0.0.1:15001 [::1]:15001 0.0.0.0:15006 [::]:15006 " ]] \
  || fail "mimic-sidecar.socket: want ListenStream= for the four proxy addresses only"
for setting in DefaultDependencies=no Conflicts=shutdown.target "Before=sysinit.target shutdown.target" \
  BindIPv6Only=ipv6-only FreeBind=yes Backlog=1024 Service=mimic-ports.service; do
  want "$unit" "${setting%%=*}" "${setting#*=}"
done
unit=$dir/mimic-ports.service
for setting in Type=oneshot RemainAfterExit=yes ExecStart=/bin/true BindsTo=mimic-sidecar.socket; do
  want "$unit" "${setting%%=*}" "${setting#*=}"
done

unit=$dir/mimic-app.conf
want "$unit" Wants mimic-sidecar.service
want "$unit" Requires mimic-redirect.service
want "$unit" After "mimic-redirect.service mimic-sidecar.service"
none "$unit" BindsTo
bundle=/var/lib/mimic/trust/host
for env in "SSL_CERT_FILE=$bundle/ca-bundle.pem" "REQUESTS_CA_BUNDLE=$bundle/ca-bundle.pem" \
  "CURL_CA_BUNDLE=$bundle/ca-bundle.pem" "NODE_EXTRA_CA_CERTS=$bundle/node-extra-ca.pem"; do
  grep -qx "Environment=$env" "$unit" || fail "mimic-app.conf: want $env"
done
java="-Djavax.net.ssl.trustStore=$bundle/truststore.p12 -Djavax.net.ssl.trustStoreType=PKCS12"
java+=" -Djavax.net.ssl.trustStorePassword=mimic"
grep -qxF "Environment=\"JAVA_TOOL_OPTIONS=$java\"" "$unit" \
  || fail "mimic-app.conf: want JAVA_TOOL_OPTIONS=$java"
want "$dir/mimic.env.example" MIMIC_ADMIN_ADDR 127.0.0.1:15100

echo "ok vm_15: $name.tar.gz holds static $arch binaries and units that pass the checks of §7.11"
