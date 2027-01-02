#!/usr/bin/env bash
# Runs a script as root in one throwaway virtual machine (#860): a real boot of Debian 13 with systemd, cloud-init, nft
# and its own kernel, for the tests that a container cannot do.
#   scripts/vm-run.sh [--copy PATH]... SCRIPT [ARG]...
# Example: scripts/vm-run.sh --copy target/vm/dist scripts/vm/boot-guest.sh
#
# In the guest, /root/vm holds SCRIPT and a copy of each PATH (a file or a directory, under its base name). SCRIPT runs
# there with bash, as root, with no standard input. The guest reaches the Internet (apt-get). Nothing reaches the guest.
#
# Reboot: SCRIPT exits 194. The harness reboots the guest and runs SCRIPT again with the same arguments. VM_BOOT is 0 in
# the first run, 1 after the first reboot, and so on (5 at most). The disk of the guest stays. Do not run `reboot` in SCRIPT.
#
# Exit status: the status of SCRIPT. 125: the harness failed (no /dev/kvm, another VM runs, no boot, the SSH connection was
# lost). 2: usage. After each other status than 0, the console log of the guest is in $VM_CACHE/console.log.
#
# VM_OS=fedora boots Fedora 45 in place of Debian 13, for a test that needs its packages (Podman 6: scripts/e2e-compose-vm.sh).
#
# Environment: VM_CPUS (2, at most 4), VM_MEM (4096 MiB, at most 6144), VM_DISK (20G, sparse), VM_TIMEOUT (1800 s, the
# life of the VM), VM_CACHE (target/vm: the verified image, and the files of the VM while it runs).
#
# Host: Linux amd64 with rootless Podman, curl and a /dev/kvm that the user can open. No root and no QEMU package: QEMU
# runs in a rootless container with /dev/kvm as its only device, user-mode networking and no display. The container name
# `mimic-vm` is the lock: a second VM is refused. The harness deletes the container and the files of the VM at its exit.
set -euo pipefail

case ${VM_OS:-debian} in
  debian)
    BUILD=20261130-2678
    IMAGE=debian-13-genericcloud-amd64-$BUILD.qcow2
    URL=https://cloud.debian.org/images/cloud/trixie/$BUILD/$IMAGE
    SHA512=f5bb8e84eb2b99de53f38b2cfaad68364bdcebace3007235c367678f03b628d18b09fc20ee214c25c85a6f3e6eb4cdb68fce9978337e8939ca1f35d76ecf8407
    ;;
  fedora) # the SHA-256 of the signed CHECKSUM file of Fedora was verified when this pin was made
    IMAGE=Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2
    URL=https://dl.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/$IMAGE
    SHA512=5fdd9f8fe2c4668d2abc3b7e1b5e2a5d68334bbb42c0d1807848d09aa9fdfa733641d6665695da58da2bf2c0f864e3a6313adc65072dbd906448dbe96fbe6874
    ;;
  *) echo "usage: VM_OS must be debian or fedora" >&2; exit 2 ;;
esac
NAME=mimic-vm

here=$(cd "$(dirname "$0")" && pwd)
export VM_CPUS=${VM_CPUS:-2} VM_MEM=${VM_MEM:-4096} VM_DISK=${VM_DISK:-20G} VM_TIMEOUT=${VM_TIMEOUT:-1800}
VM_CACHE=${VM_CACHE:-$here/../target/vm}

usage() { echo "usage: vm-run.sh [--copy PATH]... SCRIPT [ARG]... ($*)" >&2; exit 2; }
fail() { echo "FAIL vm-run: $*" >&2; exit 125; }
log() { echo "vm-run: $*" >&2; }

copies=()
while [[ ${1:-} == --* ]]; do
  [[ $1 == --copy && $# -ge 2 ]] || usage "unknown or incomplete option $1"
  [[ -e $2 ]] || usage "no file $2"
  copies+=("$2")
  shift 2
done
[[ -f ${1:-} ]] || usage "no script ${1:-}"
script=$1
shift
[[ $VM_CPUS =~ ^[1-4]$ ]] || usage "VM_CPUS must be 1 to 4"
[[ $VM_MEM =~ ^[1-9][0-9]{2,3}$ ]] && (( VM_MEM <= 6144 )) || usage "VM_MEM must be 100 to 6144 (MiB)"
[[ $VM_TIMEOUT =~ ^[1-9][0-9]*$ ]] || usage "VM_TIMEOUT must be a number of seconds"

[[ -r /dev/kvm && -w /dev/kvm ]] || fail "this user cannot open /dev/kvm: the host has no KVM, or the user is not in the group kvm"
[[ $(uname -m) == x86_64 ]] || fail "the image is for amd64 only"
[[ $(podman info --format '{{.Host.Security.Rootless}}') == true ]] || fail "rootless Podman is necessary"
if podman container exists "$NAME"; then
  fail "another VM of this harness runs (container $NAME). If its harness was killed: podman rm -f $NAME"
fi

mkdir -p "$VM_CACHE"
VM_CACHE=$(cd "$VM_CACHE" && pwd)
# download <url> <file>: `--retry` of curl does not cover a transfer that the server cuts in the middle (exit status 18), so
# each new try continues the file. The hash of the caller finds a file that is not right.
download() {
  local try status
  for try in 1 2 3 4 5; do
    status=0
    curl -fsSL --retry 3 -C - -o "$2" "$1" || status=$?
    [[ $status != 0 ]] || return 0
    # 33: the server cannot resume. The next try starts again.
    [[ $status != 33 ]] || : > "$2"
    log "download try $try failed at $(stat -c %s "$2") bytes"
    sleep $((try * 2))
  done
  return 1
}
verified() { echo "$SHA512  $1" | sha512sum --quiet -c - >/dev/null 2>&1; }
if ! verified "$VM_CACHE/$IMAGE"; then
  log "download $URL"
  part=$(mktemp "$VM_CACHE/download.XXXXXX")
  download "$URL" "$part" && verified "$part" || { rm -f "$part"; fail "the download failed, or its SHA-512 is wrong"; }
  mv "$part" "$VM_CACHE/$IMAGE"
fi
podman build -t localhost/mimic-vm-runner "$here/vm" > "$VM_CACHE/runner.log" 2>&1 || fail "the build of the QEMU runner failed: $VM_CACHE/runner.log"

container=""
work=$(mktemp -d "$VM_CACHE/run.XXXXXX")
cleanup() {
  local status=$?
  trap - EXIT
  [[ -z $container ]] || podman rm -f -t 0 "$container" >/dev/null 2>&1 || true
  if [[ $status != 0 && -f $work/console.log ]]; then
    mv -f "$work/console.log" "$VM_CACHE/console.log"
    log "exit $status; the console log is $VM_CACHE/console.log"
  fi
  rm -rf "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

container=$(podman run -d --rm --name "$NAME" --device /dev/kvm -e VM_CPUS -e VM_MEM -e VM_DISK -e VM_TIMEOUT \
  -v "$work:/vm" -v "$VM_CACHE/$IMAGE:/base.qcow2:ro" localhost/mimic-vm-runner) \
  || fail "the QEMU container did not start (does another VM run?)"

# guest <command>: runs it in the guest. ssh joins its arguments with spaces, so the caller quotes them for the guest.
# It waits for a background job, so that a signal runs the cleanup at once and not after the command.
guest() {
  podman exec -i "$container" ssh -i /vm/key -p 2222 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o LogLevel=ERROR -o ConnectTimeout=5 -o ServerAliveInterval=10 -o ServerAliveCountMax=6 root@127.0.0.1 "$@" <&0 &
  wait $!
}
# booted <old boot id>: waits for a guest with another boot ID, then for the end of its boot (also with failed units).
booted() {
  local id deadline=$((SECONDS + 180))
  until id=$(guest cat /proc/sys/kernel/random/boot_id </dev/null 2>/dev/null) && [[ -n $id && $id != "$1" ]]; do
    (( SECONDS < deadline )) || fail "the guest did not boot in 180 s"
    podman container exists "$container" || fail "QEMU stopped: $(tail -n 5 "$work/qemu.log")"
    sleep 1
  done
  guest 'timeout 120 cloud-init status --wait >/dev/null; timeout 120 systemctl is-system-running --wait >/dev/null' </dev/null || true
  boot_id=$id
}

booted ""
log "the guest is up, $SECONDS s after the start"
for path in "$script" ${copies[@]+"${copies[@]}"}; do
  tar -C "$(dirname "$path")" -cf - "$(basename "$path")" | guest 'mkdir -p /root/vm && tar -xf - --no-same-owner -C /root/vm' \
    || fail "the copy of $path failed"
done

command=$(printf '%q ' bash "$(basename "$script")" "$@")
for (( boot = 0; ; boot++ )); do
  status=0
  guest "cd /root/vm && VM_BOOT=$boot $command" </dev/null || status=$?
  [[ $status == 194 ]] || break
  (( boot < 5 )) || fail "the script asked for more than 5 reboots"
  log "reboot the guest"
  guest systemctl reboot </dev/null >/dev/null 2>&1 || true
  booted "$boot_id"
done
[[ $status != 255 ]] || fail "the SSH connection was lost, or the script exited 255"
exit "$status"
