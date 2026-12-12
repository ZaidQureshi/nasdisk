#!/usr/bin/env bash
# Runs the restart test (e2e-linux-reboot.sh) in a virtual machine that
# really restarts, for CI: QEMU with KVM boots an Ubuntu cloud image, and
# `nasdisk ram-target` on this machine stands in for the NAS (the virtual
# machine reaches it at 10.0.2.2, QEMU's address for this machine's
# loopback, so it keeps serving while the virtual machine restarts).
#
#   scripts/e2e-linux-reboot-vm.sh path/to/nasdisk [results dir]
#
# The test runs once for each of HOLDS ("no yes"): at the restart the drive
# is in use by a copy, then also held open, so that systemd cannot unmount
# it. Needs an x86_64 machine with /dev/kvm usable, qemu-system-x86_64,
# qemu-img, cloud-localds, ssh and curl. IMAGE_URL overrides the cloud
# image; the virtual machine's console lands in vm-console.log.
set -uo pipefail

BIN=$(readlink -f "${1:?usage: $0 path/to/nasdisk [results dir]}")
OUT=$(mkdir -p "${2:-reboot-vm-results}" && readlink -f "${2:-reboot-vm-results}")
ROOT=$(cd "$(dirname "$0")/.." && pwd)
IMAGE_URL=${IMAGE_URL:-https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img}
HOLDS=${HOLDS:-no yes}
VM_MEM=${VM_MEM:-4096}
NAS_PORT=3273
SSH_PORT=2222
WORK=$OUT/vm
NAS_PID=
FAILED=0

say() { echo "[$(date +%T)] $*"; }
SSH_OPTS=(-q -i "$WORK/key" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5
  -o BatchMode=yes -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
vm() { ssh "${SSH_OPTS[@]}" -p "$SSH_PORT" e2e@127.0.0.1 "$@"; }
vm_put() { scp "${SSH_OPTS[@]}" -P "$SSH_PORT" "$@" e2e@127.0.0.1:; }
vm_get() { scp "${SSH_OPTS[@]}" -P "$SSH_PORT" -r "e2e@127.0.0.1:$1" "$2"; }
boot_id() { vm cat /proc/sys/kernel/random/boot_id 2> /dev/null; }
# wait_ssh SECONDS: until the virtual machine answers.
wait_ssh() {
  local t=$((SECONDS + $1))
  while [ $SECONDS -lt "$t" ]; do
    vm true && return 0
    sleep 3
  done
  return 1
}

cleanup() {
  if [ -f "$WORK/qemu.pid" ]; then
    kill "$(cat "$WORK/qemu.pid")" 2> /dev/null
    rm -f "$WORK/qemu.pid"
  fi
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rm -f "$WORK/disk.qcow2" "$WORK/base.img"
}
trap cleanup EXIT

if [ "$(uname -m)" != x86_64 ] || [ ! -w /dev/kvm ]; then
  say "needs an x86_64 machine with /dev/kvm usable by $(id -un)"
  exit 2
fi
mkdir -p "$WORK"

# The NAS.
(umask 077 && printf 'e2e-nas-secret03\n' > "$WORK/nas-chap.txt")
"$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size 2G --block-size 4096 --serial NASDISKBOOT001 \
  --iqn iqn.2026-12.local.nasdisk:boot-nas --chap-user nas --chap-secret-file "$WORK/nas-chap.txt" \
  > "$OUT/ram-target.log" 2>&1 &
NAS_PID=$!
cat > "$WORK/nas.conf" << EOF
nas_serial = NASDISKBOOT001
nas_target = iqn.2026-12.local.nasdisk:boot-nas
nas_portal = 10.0.2.2:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = /home/e2e/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.nasdisk.client:vm
EOF

# The virtual machine: the cloud image, a disk on top of it, and a
# cloud-init seed with a user for ssh.
say "downloading $IMAGE_URL"
curl -fsSL --retry 3 -o "$WORK/base.img" "$IMAGE_URL" || { say "download failed"; exit 1; }
qemu-img create -q -f qcow2 -b "$WORK/base.img" -F qcow2 "$WORK/disk.qcow2" 16G || exit 1
rm -f "$WORK/key" "$WORK/key.pub"
ssh-keygen -q -t ed25519 -N '' -f "$WORK/key" || exit 1
cat > "$WORK/user-data" << EOF
#cloud-config
users:
  - name: e2e
    sudo: ALL=(ALL) NOPASSWD:ALL
    shell: /bin/bash
    lock_passwd: true
    ssh_authorized_keys:
      - $(cat "$WORK/key.pub")
EOF
printf 'instance-id: nasdisk-e2e\nlocal-hostname: nasdisk-e2e\n' > "$WORK/meta-data"
cloud-localds "$WORK/seed.img" "$WORK/user-data" "$WORK/meta-data" || exit 1
say "starting the virtual machine"
qemu-system-x86_64 -machine q35,accel=kvm -cpu host -smp 2 -m "$VM_MEM" \
  -drive file="$WORK/disk.qcow2",if=virtio,format=qcow2 \
  -drive file="$WORK/seed.img",if=virtio,format=raw \
  -netdev user,id=n0,hostfwd=tcp:127.0.0.1:$SSH_PORT-:22 -device virtio-net-pci,netdev=n0 \
  -display none -serial file:"$OUT/vm-console.log" -pidfile "$WORK/qemu.pid" -daemonize || exit 1
if ! wait_ssh 600; then
  say "the virtual machine did not answer ssh within 10 minutes"
  tail -n 40 "$OUT/vm-console.log"
  exit 1
fi
vm 'cloud-init status --wait > /dev/null 2>&1; uname -a; systemctl --version | head -1'
if ! vm 'modinfo nbd > /dev/null 2>&1'; then
  say "nbd is not in the base module package; installing linux-modules-extra"
  vm 'sudo apt-get update -q > /dev/null && sudo apt-get install -y -q "linux-modules-extra-$(uname -r)" > /dev/null' ||
    { say "no nbd module for the virtual machine's kernel"; exit 1; }
fi
vm_put "$BIN" "$ROOT/scripts/e2e-linux-reboot.sh" "$WORK/nas.conf" "$WORK/nas-chap.txt" || exit 1
vm 'chmod 755 nasdisk e2e-linux-reboot.sh && chmod 600 nas-chap.txt' || exit 1

for hold in $HOLDS; do
  res=results-hold-$hold
  say "restart test with HOLD=$hold: prepare"
  before=$(boot_id)
  vm "sudo NAS_SETTINGS=/home/e2e/nas.conf WIPE_NAS_VOLUME=yes HOLD=$hold DATA_MIB=128 BIG_MIB=8 SMALL_FILES=200 \
    CACHE_SIZE=1G LOG_SIZE=256M OWNER=e2e:e2e ./e2e-linux-reboot.sh prepare ./nasdisk ./$res"
  rc=$?
  if [ $rc != 0 ]; then
    say "prepare failed (exit $rc)"
    vm_get "$res" "$OUT/"
    FAILED=1
    break
  fi
  say "waiting for the restart"
  t=$((SECONDS + 600))
  now=$before
  while [ $SECONDS -lt $t ]; do
    sleep 3
    now=$(boot_id) && [ -n "$now" ] && [ "$now" != "$before" ] && break
  done
  if [ -z "$now" ] || [ "$now" = "$before" ]; then
    say "the virtual machine did not come back from the restart within 10 minutes"
    tail -n 60 "$OUT/vm-console.log"
    FAILED=1
    break
  fi
  say "restarted; check"
  vm "sudo OWNER=e2e:e2e ./e2e-linux-reboot.sh check ./$res"
  rc=$?
  vm_get "$res" "$OUT/"
  if [ $rc != 0 ]; then
    say "check failed (exit $rc); removing what is left"
    vm "sudo ./e2e-linux-reboot.sh cleanup ./$res"
    FAILED=1
  fi
done
for s in "$OUT"/results-hold-*/summary.md; do [ -f "$s" ] && cat "$s"; done
say "e2e-linux-reboot-vm: done, $([ $FAILED = 0 ] && echo passed || echo failed)"
[ $FAILED = 0 ]
