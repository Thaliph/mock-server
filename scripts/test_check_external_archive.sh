#!/usr/bin/env bash
# Tests of scripts/check-external-archive.sh (VM-15, spec §7.11, #586). Each case builds an archive
# from deploy/vm/ and two small hand-made ELF files (no compiler needed), breaks one thing, and
# expects the check to exit 1 with the message of that thing. The good archive must pass.
#   scripts/test_check_external_archive.sh
set -euo pipefail
cd "$(dirname "$0")/.."
check=scripts/check-external-archive.sh
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

# elf <path> <machine> [interp|needed]: a minimal static ELF64 executable for the machine
# (62 x86-64, 183 AArch64), with a PT_INTERP segment or a DT_NEEDED entry when asked.
elf() {
  python3 -I - "$@" <<'PY'
import struct, sys
path, machine, extra = sys.argv[1], int(sys.argv[2]), (sys.argv[3] if len(sys.argv) > 3 else "")
base, phsize = 0x400000, 56
phnum = 1 + (extra != "")
data_off = 64 + phnum * phsize
payload, phs = b"", []
if extra == "interp":
    payload = b"/lib/ld-musl-x86_64.so.1\0"
    phs.append(struct.pack("<IIQQQQQQ", 3, 4, data_off, base + data_off, base + data_off, len(payload), len(payload), 1))
elif extra == "needed":
    strtab = b"\0libc.so\0"
    str_off = data_off + 4 * 16
    dyn = struct.pack("<qQqQqQqQ", 1, 1, 5, base + str_off, 10, len(strtab), 0, 0)
    payload = dyn + strtab
    phs.append(struct.pack("<IIQQQQQQ", 2, 6, data_off, base + data_off, base + data_off, len(dyn), len(dyn), 8))
size = data_off + len(payload)
load = struct.pack("<IIQQQQQQ", 1, 5, 0, base, base, size, size, 0x1000)
header = b"\x7fELF\x02\x01\x01" + b"\0" * 9 + struct.pack(
    "<HHIQQQIHHHHHH", 2, machine, 1, base + data_off, 64, 0, 0, 64, phsize, phnum, 64, 0, 0)
with open(path, "wb") as f:
    f.write(header + load + b"".join(phs) + payload)
PY
  chmod 0755 "$1"
}

# stage <arch>: a directory with the files of a good archive; prints its path.
stage() {
  local arch=$1 machine=62 dir
  [[ $arch == arm64 ]] && machine=183
  dir=$work/case/mimic-external-$version-linux-$arch
  rm -rf "$work/case"
  mkdir -p "$dir"
  cp deploy/vm/mimic-{redirect,sidecar,ports}.service deploy/vm/mimic-sidecar.socket deploy/vm/mimic-app.conf \
    deploy/vm/mimic.env.example "$dir/"
  elf "$dir/mimic-sidecar" "$machine"
  elf "$dir/mimic-init" "$machine"
  echo "$dir"
}

# pack <dir>: the archive and its SHA-256 file next to it; prints the archive path.
pack() {
  local dir=$1 name
  name=$(basename "$dir")
  tar -C "$(dirname "$dir")" -czf "$work/case/$name.tar.gz" "$name"
  (cd "$work/case" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
  echo "$work/case/$name.tar.gz"
}

# expect <name> <message|ok> <archive>: the check passes (ok), or exits 1 printing the message.
expect() {
  local name=$1 want=$2 archive=$3 out status=0
  out=$("$check" "$archive" 2>&1) || status=$?
  if [[ $want == ok ]]; then
    if [[ $status == 0 ]]; then echo "ok $name"; return; fi
  elif [[ $status == 1 && $out == *"$want"* ]]; then
    echo "ok $name"; return
  fi
  echo "FAIL $name: exit $status, want ${want/ok/0}; output: $out" >&2
  failures=$((failures + 1))
}

# A good archive passes for both architectures.
for arch in amd64 arm64; do
  dir=$(stage "$arch")
  expect "vm_15_good_archive_passes_$arch" ok "$(pack "$dir")"
done

# Files: one missing, one more, a wrong architecture, a wrong SHA-256.
dir=$(stage amd64); rm "$dir/mimic-app.conf"
expect vm_15_missing_file_fails "missing mimic-app.conf" "$(pack "$dir")"
dir=$(stage amd64); echo extra > "$dir/README"
expect vm_15_extra_file_fails "unexpected file README" "$(pack "$dir")"
dir=$(stage amd64); elf "$dir/mimic-init" 183
expect vm_15_wrong_machine_fails "mimic-init is not an amd64 binary" "$(pack "$dir")"
dir=$(stage amd64); archive=$(pack "$dir"); echo "0000  $(basename "$archive")" > "$archive.sha256"
expect vm_15_wrong_checksum_fails "SHA-256 does not match" "$archive"

# Static binaries: no program interpreter, no needed library.
dir=$(stage amd64); elf "$dir/mimic-sidecar" 62 interp
expect vm_15_interp_fails "mimic-sidecar has a PT_INTERP segment" "$(pack "$dir")"
dir=$(stage arm64); elf "$dir/mimic-init" 183 needed
expect vm_15_needed_fails "mimic-init has a DT_NEEDED entry" "$(pack "$dir")"

# systemd-analyze verify: any message fails, also a warning that exits 0.
dir=$(stage amd64); sed -i 's/^Type=notify$/Type=notifyy/' "$dir/mimic-sidecar.service"
expect vm_15_systemd_analyze_warning_fails "systemd-analyze verify" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^Wants=mimic-sidecar.service$/Wantz=mimic-sidecar.service/' "$dir/mimic-app.conf"
expect vm_15_systemd_analyze_drop_in_fails "systemd-analyze verify" "$(pack "$dir")"

# The settings of §7.11 in mimic-sidecar.service.
for setting in Type=notify Restart=always "Requires=mimic-sidecar.socket mimic-redirect.service" \
  Sockets=mimic-sidecar.socket User=mimic NoNewPrivileges=yes \
  CapabilityBoundingSet= ProtectSystem=strict ProtectHome=yes PrivateTmp=yes StateDirectory=mimic \
  StateDirectoryMode=0755 EnvironmentFile=/etc/mimic/mimic.env \
  PrivateDevices=yes ProtectKernelTunables=yes ProtectControlGroups=yes ProtectKernelModules=yes ProtectKernelLogs=yes \
  StartLimitIntervalSec=0 RestrictNamespaces=yes RestrictSUIDSGID=yes LockPersonality=yes \
  SystemCallArchitectures=native "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK"; do
  dir=$(stage amd64); sed -i "/^${setting//\//\\/}\$/d" "$dir/mimic-sidecar.service"
  expect "vm_15_sidecar_without_${setting%%=*}_fails" "mimic-sidecar.service: want ${setting%%=*}=" "$(pack "$dir")"
done
for unit in mimic-redirect.service mimic-sidecar.socket; do
  dir=$(stage amd64); sed -i "/^After=/s/$unit//" "$dir/mimic-sidecar.service"
  expect "vm_15_sidecar_not_after_${unit}_fails" "mimic-sidecar.service: want After=$unit" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i 's/^\[Service\]$/[Service]\nAmbientCapabilities=CAP_NET_ADMIN/' "$dir/mimic-sidecar.service"
expect vm_15_sidecar_ambient_capabilities_fails "mimic-sidecar.service: AmbientCapabilities" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^PrivateTmp=yes$/&\nCapabilityBoundingSet=CAP_SYS_ADMIN/' "$dir/mimic-sidecar.service"
expect vm_15_sidecar_second_bounding_set_fails "mimic-sidecar.service: want CapabilityBoundingSet=" "$(pack "$dir")"

# mimic-redirect.service: oneshot, root with CAP_NET_ADMIN only, no ExecStop.
dir=$(stage amd64); sed -i 's/^CapabilityBoundingSet=CAP_NET_ADMIN$/CapabilityBoundingSet=CAP_NET_ADMIN CAP_SYS_ADMIN/' "$dir/mimic-redirect.service"
expect vm_15_redirect_bounding_set_fails "mimic-redirect.service: want CapabilityBoundingSet=" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's|^ExecStart=/usr/local/bin/mimic-init$|&\nExecStop=/usr/local/bin/mimic-init|' "$dir/mimic-redirect.service"
expect vm_15_redirect_exec_stop_fails "mimic-redirect.service: ExecStop" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^RemainAfterExit=yes$//' "$dir/mimic-redirect.service"
expect vm_15_redirect_without_remain_after_exit_fails "mimic-redirect.service: want RemainAfterExit=" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^\[Service\]$/[Service]\nUser=app/' "$dir/mimic-redirect.service"
expect vm_15_redirect_not_root_fails "mimic-redirect.service: User" "$(pack "$dir")"

# The hardening of the redirect unit, its place in the boot, and its link to nftables.service.
for setting in EnvironmentFile=/etc/mimic/mimic.env NoNewPrivileges=yes ProtectSystem=strict ProtectHome=yes \
  PrivateTmp=yes PrivateDevices=yes ProtectKernelTunables=yes ProtectControlGroups=yes ProtectKernelModules=yes \
  ProtectKernelLogs=yes RestrictNamespaces=yes RestrictSUIDSGID=yes LockPersonality=yes \
  SystemCallArchitectures=native "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK" \
  Conflicts=shutdown.target PartOf=nftables.service ReloadPropagatedFrom=nftables.service \
  Requires=mimic-sidecar.socket ExecReload=/usr/local/bin/mimic-init; do
  dir=$(stage amd64); sed -i "/^${setting//\//\\/}\$/d" "$dir/mimic-redirect.service"
  expect "vm_15_redirect_without_${setting%%=*}_fails" "mimic-redirect.service: want ${setting%%=*}=" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i 's/MIMIC_REDIRECT_TARGET=host/MIMIC_REDIRECT_TARGET=pod/' "$dir/mimic-redirect.service"
expect vm_15_redirect_target_pod_fails "mimic-redirect.service: want Environment=" "$(pack "$dir")"
for target in nftables.service local-fs.target mimic-sidecar.socket; do
  dir=$(stage amd64); sed -i "/^After=/s/$target//" "$dir/mimic-redirect.service"
  expect "vm_15_redirect_not_after_${target%.*}_fails" "mimic-redirect.service: want After=$target" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i '/^Before=/s/ shutdown.target//' "$dir/mimic-redirect.service"
expect vm_15_redirect_not_before_shutdown_fails "mimic-redirect.service: want Before=shutdown.target" "$(pack "$dir")"
# cloud-init of Debian and Ubuntu runs before sysinit.target and after the network: with the default
# dependencies, the redirect unit closes a cycle and systemd deletes a boot job.
dir=$(stage amd64); sed -i '/^DefaultDependencies=no$/d' "$dir/mimic-redirect.service"
expect vm_15_redirect_boot_cycle_with_cloud_init_fails "ordering cycle" "$(pack "$dir")"

# systemd accepts spaces before the key and around `=`, so the check must see these lines too. A
# command with the prefix `+` runs with full privileges.
dir=$(stage amd64); sed -i 's|^RemainAfterExit=yes$|&\nExecStop = /usr/local/bin/mimic-init|' "$dir/mimic-redirect.service"
expect vm_15_redirect_spaced_exec_stop_fails "mimic-redirect.service: ExecStop" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^PrivateTmp=yes$/&\nAmbientCapabilities = CAP_NET_ADMIN/' "$dir/mimic-sidecar.service"
expect vm_15_sidecar_spaced_ambient_capabilities_fails "mimic-sidecar.service: AmbientCapabilities" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^PrivateTmp=yes$/&\n  CapabilityBoundingSet = CAP_SYS_ADMIN/' "$dir/mimic-sidecar.service"
expect vm_15_sidecar_spaced_second_bounding_set_fails "mimic-sidecar.service: want CapabilityBoundingSet=" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^PrivateTmp=yes$/&\nAmbientCapabilities=CAP_SYS_ADMIN/' "$dir/mimic-redirect.service"
expect vm_15_redirect_ambient_capabilities_fails "mimic-redirect.service: AmbientCapabilities" "$(pack "$dir")"
for unit in mimic-redirect mimic-sidecar; do
  for key in ExecCondition ExecStartPre ExecStartPost ExecStopPost; do
    dir=$(stage amd64); sed -i "s|^PrivateTmp=yes\$|&\n$key=+/usr/local/bin/mimic-init|" "$dir/$unit.service"
    expect "vm_15_${unit#mimic-}_${key}_fails" "$unit.service: $key" "$(pack "$dir")"
  done
done

# The sidecar runs as the user mimic: a command prefix (`+`, `!`) would give it root.
for prefix in '+' '!'; do
  dir=$(stage amd64); sed -i "s|^ExecStart=|ExecStart=$prefix|" "$dir/mimic-sidecar.service"
  expect "vm_15_sidecar_exec_start_${prefix}_fails" "mimic-sidecar.service: want ExecStart=" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i 's|^ExecStart=.*|&\nExecReload=+/usr/local/bin/mimic-sidecar|' "$dir/mimic-sidecar.service"
expect vm_15_sidecar_exec_reload_fails "mimic-sidecar.service: ExecReload" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^Wants=mimic-sidecar.service$/&\nBindsTo=mimic-sidecar.service/' "$dir/mimic-app.conf"
expect vm_15_app_binds_to_sidecar_fails "mimic-app.conf: BindsTo" "$(pack "$dir")"

# mimic-sidecar.socket: the four proxy addresses only, early in the boot, and no start of the sidecar.
for address in 127.0.0.1:15001 '[::1]:15001' 0.0.0.0:15006 '[::]:15006'; do
  dir=$(stage amd64); grep -vxF "ListenStream=$address" deploy/vm/mimic-sidecar.socket > "$dir/mimic-sidecar.socket"
  expect "vm_15_socket_without_${address}_fails" "mimic-sidecar.socket: want ListenStream=" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i 's/^FreeBind=yes$/&\nListenDatagram=0.0.0.0:15006/' "$dir/mimic-sidecar.socket"
expect vm_15_socket_other_listener_fails "mimic-sidecar.socket: want ListenStream=" "$(pack "$dir")"
for setting in Conflicts=shutdown.target "Before=sysinit.target shutdown.target" \
  BindIPv6Only=ipv6-only FreeBind=yes Backlog=1024; do
  dir=$(stage amd64); sed -i "/^$setting\$/d" "$dir/mimic-sidecar.socket"
  expect "vm_15_socket_without_${setting%%=*}_fails" "mimic-sidecar.socket: want ${setting%%=*}=" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i '/^DefaultDependencies=no$/d' "$dir/mimic-sidecar.socket"
expect vm_15_socket_default_dependencies_fails "ordering cycle" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^Service=.*/Service=mimic-sidecar.service/' "$dir/mimic-sidecar.socket"
expect vm_15_socket_activates_the_sidecar_fails "mimic-sidecar.socket: want Service=mimic-ports.service" "$(pack "$dir")"
for setting in RemainAfterExit=yes BindsTo=mimic-sidecar.socket; do
  dir=$(stage amd64); sed -i "/^$setting\$/d" "$dir/mimic-ports.service"
  expect "vm_15_ports_without_${setting%%=*}_fails" "mimic-ports.service: want ${setting%%=*}=" "$(pack "$dir")"
done

# mimic-app.conf: the app needs the rules (Requires= and After= on the redirect unit), not the sidecar
# (Wants= and After=), and it has the bundle variables.
dir=$(stage amd64); sed -i '/^Requires=/d' "$dir/mimic-app.conf"
expect vm_15_app_without_requires_redirect_fails "mimic-app.conf: want Requires=mimic-redirect.service" "$(pack "$dir")"
dir=$(stage amd64); sed -i 's/^Wants=mimic-sidecar.service$/&\nRequires=mimic-sidecar.service/' "$dir/mimic-app.conf"
expect vm_15_app_requires_sidecar_fails "mimic-app.conf: want Requires=mimic-redirect.service" "$(pack "$dir")"
dir=$(stage amd64); sed -i '/^Wants=/d' "$dir/mimic-app.conf"
expect vm_15_app_without_wants_sidecar_fails "mimic-app.conf: want Wants=mimic-sidecar.service" "$(pack "$dir")"
for unit in mimic-redirect.service mimic-sidecar.service; do
  dir=$(stage amd64); sed -i "/^After=/s/$unit//" "$dir/mimic-app.conf"
  expect "vm_15_app_not_after_${unit%.service}_fails" "mimic-app.conf: want After=mimic-redirect.service mimic-sidecar.service" "$(pack "$dir")"
done
for var in SSL_CERT_FILE REQUESTS_CA_BUNDLE CURL_CA_BUNDLE NODE_EXTRA_CA_CERTS JAVA_TOOL_OPTIONS; do
  dir=$(stage amd64); sed -i -E "/^Environment=\"?$var=/d" "$dir/mimic-app.conf"
  expect "vm_15_app_without_${var}_fails" "mimic-app.conf: want $var" "$(pack "$dir")"
done
dir=$(stage amd64); sed -i 's/ -Djavax.net.ssl.trustStoreType=PKCS12//' "$dir/mimic-app.conf"
expect vm_15_app_java_without_store_type_fails "mimic-app.conf: want JAVA_TOOL_OPTIONS" "$(pack "$dir")"

# mimic.env.example: the admin listener (/metrics) is on the loopback interface only.
dir=$(stage amd64); sed -i 's/^MIMIC_ADMIN_ADDR=.*/MIMIC_ADMIN_ADDR=0.0.0.0:15100/' "$dir/mimic.env.example"
expect vm_15_env_admin_on_all_interfaces_fails "mimic.env.example: want MIMIC_ADMIN_ADDR=" "$(pack "$dir")"

if [[ $failures != 0 ]]; then
  echo "$failures case(s) failed" >&2
  exit 1
fi
echo "all check-external-archive cases passed"
