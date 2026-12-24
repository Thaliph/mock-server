#!/bin/sh
# The main process of the QEMU runner (scripts/vm-run.sh, #860): makes the key, the cloud-init seed and the overlay disk
# in /vm, then becomes QEMU. The SSH port of the guest is only on the loopback address of this container.
set -eu
exec > /vm/qemu.log 2>&1
ssh-keygen -q -t ed25519 -N '' -C mimic-vm -f /vm/key
mkdir /vm/seed
printf 'instance-id: mimic-vm\nlocal-hostname: mimic-vm\n' > /vm/seed/meta-data
cat > /vm/seed/user-data <<YAML
#cloud-config
disable_root: false
ssh_pwauth: false
users:
  - name: root
    ssh_authorized_keys: ["$(cat /vm/key.pub)"]
YAML
genisoimage -quiet -volid cidata -joliet -rock -output /vm/seed.iso /vm/seed/user-data /vm/seed/meta-data
qemu-img create -q -f qcow2 -F qcow2 -b /base.qcow2 /vm/disk.qcow2 "$VM_DISK"
# cache=unsafe: no flush to the disk of the host. The disk is thrown away, and a reboot of the guest keeps its data.
# The time limit ends the VM also when scripts/vm-run.sh was killed and could not clean up.
exec timeout "$VM_TIMEOUT" nice -n 10 qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp "$VM_CPUS" -m "$VM_MEM" \
  -display none -monitor none -serial file:/vm/console.log \
  -drive file=/vm/disk.qcow2,if=virtio,discard=unmap,cache=unsafe -drive file=/vm/seed.iso,if=virtio,format=raw,readonly=on \
  -netdev user,id=net0,hostfwd=tcp:127.0.0.1:2222-:22 -device virtio-net-pci,netdev=net0 -device virtio-rng-pci
