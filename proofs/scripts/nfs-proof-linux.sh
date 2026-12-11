#!/usr/bin/env bash
# A quick check of nfs-proof's server against a second NFS client, Linux's,
# before the macOS run: mount over TCP, put ext4 on the image through a loop
# device, copy and verify, then kill and restart the server during a copy.
#
#   sudo proofs/scripts/nfs-proof-linux.sh <nfs-proof binary> [results dir]
#
# Needs root, mount.nfs (nfs-common) and mkfs.ext4.
set -uo pipefail

BIN=$(readlink -f "$1")
OUT=$(mkdir -p "${2:-nfs-proof-linux}" && readlink -f "${2:-nfs-proof-linux}")
BASE=/var/tmp/nfsproof
STORE=$BASE/store.img
CTL=$BASE/ctl.sock
NFSMNT=/mnt/nfsproof-nfs
FSMNT=/mnt/nfsproof-fs
PORT=20490
SUMMARY=$OUT/summary.md
LOG=$OUT/log.txt
PASSED=0
FAILED=0
SERVER_PID=
LOOP=

mkdir -p "$BASE" "$NFSMNT" "$FSMNT"
: > "$LOG"
printf '# NFS server check with the Linux client, kernel %s\n\n| Step | Result | Detail |\n|---|---|---|\n' "$(uname -r)" > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
result() {
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else FAILED=$((FAILED + 1)); fi
}
stat_get() { "$BIN" ctl --control "$CTL" stats 2>/dev/null | sed -n "s/^$1=//p"; }

start_server() {
  local out="$OUT/server-$(date +%s%N).out"
  "$BIN" serve --store "$STORE" --size 1G --tcp "127.0.0.1:$PORT" --control "$CTL" --volatile-unstable yes > "$out" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 100); do grep -q '^serving' "$out" && break; sleep 0.1; done
  grep -q '^serving' "$out" || { log "server: $(cat "$out")"; return 1; }
}

up() {
  mount -t nfs -o "vers=3,proto=tcp,port=$PORT,mountport=$PORT,mountproto=tcp,nolock,hard,rsize=1048576,wsize=1048576" \
    127.0.0.1:/nasdisk "$NFSMNT" >> "$LOG" 2>&1 &&
    LOOP=$(losetup -f --show "$NFSMNT/disk.img") && log "loop device $LOOP"
}

down() {
  mountpoint -q "$FSMNT" && umount "$FSMNT"
  [ -n "$LOOP" ] && losetup -d "$LOOP"
  LOOP=
  mountpoint -q "$NFSMNT" && umount "$NFSMNT"
}

cleanup() {
  down > /dev/null 2>&1
  [ -n "$SERVER_PID" ] && kill -9 "$SERVER_PID" 2>/dev/null
}
trap cleanup EXIT

mkdir -p "$BASE/src"
for i in $(seq 1 16); do head -c 16M /dev/urandom > "$BASE/src/f$i"; done
(cd "$BASE/src" && sha256sum f*) > "$OUT/src.sha256"
verify() { (cd "$1" && sha256sum -c --quiet "$OUT/src.sha256") >> "$LOG" 2>&1; }

rm -f "$STORE"
start_server || exit 1

step="1. Mount, ext4 through a loop device, copy, verify from the server"
if up && mkfs.ext4 -q -F "$LOOP" >> "$LOG" 2>&1 && mount "$LOOP" "$FSMNT" && cp -a "$BASE/src" "$FSMNT/a" && sync &&
   down && up && mount "$LOOP" "$FSMNT" && verify "$FSMNT/a"; then
  result PASS "$step" "commits seen: $(stat_get nfs_COMMIT), MOUNT calls: $(stat_get mount_calls)"
else
  result FAIL "$step" "see log.txt"
fi

step="2. Kill the server during a copy, restart after 5 s"
if mountpoint -q "$FSMNT"; then
  "$BIN" ctl --control "$CTL" delay 20 > /dev/null
  (cp -a "$BASE/src" "$FSMNT/b" && sync) > "$OUT/copy-b.out" 2>&1 &
  copy=$!
  sleep 2
  lost=$(stat_get pending_bytes)
  kill -9 "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null
  sleep 5
  start_server
  wait "$copy"; rc=$?
  ok=1
  [ "$rc" -eq 0 ] || ok=0
  down
  resent=$(stat_get write_stable_bytes)
  up && mount "$LOOP" "$FSMNT" && verify "$FSMNT/b" || ok=0
  umount "$FSMNT" && fsck.ext4 -fn "$LOOP" >> "$LOG" 2>&1 || ok=0
  detail="uncommitted bytes lost with the server: ${lost:-?}; written again after the restart: ${resent:-?} bytes stable, $(stat_get write_unstable_bytes) unstable; copy rc $rc"
  if [ $ok = 1 ]; then result PASS "$step" "$detail; fsck clean; checksums match"; else result FAIL "$step" "$detail"; fi
fi

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
cat "$SUMMARY"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then cat "$SUMMARY" >> "$GITHUB_STEP_SUMMARY"; fi
[ "$FAILED" -eq 0 ]
