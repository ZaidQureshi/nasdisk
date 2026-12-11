#!/usr/bin/env bash
# Phase 0a proof: does a disk served through the Linux kernel's NBD driver
# behave the way the nasdisk design needs?
#
#   sudo proofs/scripts/nbd-proof.sh <nbd-proof binary> [results dir]
#
# Needs root, the nbd module (modprobe nbd), mkfs.ext4, fsck.ext4, fstrim
# and fio. It uses /dev/shm for the served disk and /var/tmp for test data.
# Every step prints PASS or FAIL; results land in summary.md.
set -uo pipefail

BIN=$(readlink -f "$1")
OUT=$(mkdir -p "${2:-nbd-proof-results}" && readlink -f "${2:-nbd-proof-results}")
STORE=${STORE:-/dev/shm/nbd-proof.img}
SIZE=${SIZE:-3G}
WORK=${WORK:-/var/tmp/nbd-proof}
FIO_SECS=${FIO_SECS:-15}
MNT=/mnt/nbd-proof
STALL=/run/nbd-proof.stall
BACKEND="nbd-proof-$$"
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"

SERVER_PID=
INDEX=
DEV=
PASSED=0
FAILED=0

mkdir -p "$WORK" "$MNT"
: > "$LOG"
{
  echo "# NBD proof on $(uname -m), kernel $(uname -r)"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else FAILED=$((FAILED + 1)); fi
}
stat_get() { sed -n "s/^$1=//p" "$OUT/stats.txt" 2>/dev/null | head -1; }
dmesg_mark() { dmesg | wc -l; }
dmesg_since() { dmesg | tail -n +"$(( $1 + 1 ))"; }

# start_server attach|reattach CONNS [extra attach options]
start_server() {
  local mode=$1 conns=$2
  shift 2
  local out
  out="$OUT/server-$mode-$(date +%s%N).out"
  rm -f "$STALL"
  if [ "$mode" = attach ]; then
    "$BIN" attach --store "$STORE" --size "$SIZE" --backend "$BACKEND" --conns "$conns" \
      --stats "$OUT/stats.txt" --stall-file "$STALL" "$@" > "$out" 2>&1 &
  else
    "$BIN" reattach --store "$STORE" --index "$INDEX" --backend "$BACKEND" --conns "$conns" \
      --stats "$OUT/stats.txt" --stall-file "$STALL" > "$out" 2>&1 &
  fi
  SERVER_PID=$!
  local i
  for i in $(seq 1 100); do
    grep -q "attached index=" "$out" && break
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then
      log "server exited: $(cat "$out")"
      return 1
    fi
    sleep 0.1
  done
  grep -q "attached index=" "$out" || { log "server did not attach: $(cat "$out")"; return 1; }
  INDEX=$(sed -n 's/.*index=\([0-9]*\).*/\1/p' "$out" | head -1)
  DEV=/dev/nbd$INDEX
  for i in $(seq 1 50); do
    [ "$(blockdev --getsize64 "$DEV" 2>/dev/null || echo 0)" -gt 0 ] && break
    sleep 0.1
  done
  log "$mode: $DEV with $conns connection(s), server pid $SERVER_PID"
}

kill_server() {
  kill -9 "$SERVER_PID" 2>/dev/null
  wait "$SERVER_PID" 2>/dev/null
}

detach() {
  [ -n "$INDEX" ] || return 0
  "$BIN" detach --index "$INDEX" >> "$LOG" 2>&1
  wait "$SERVER_PID" 2>/dev/null
  INDEX=
}

cleanup() {
  rm -f "$STALL"
  mountpoint -q "$MNT" && umount -l "$MNT"
  if [ -n "$INDEX" ]; then "$BIN" detach --index "$INDEX" > /dev/null 2>&1; fi
  [ -n "$SERVER_PID" ] && kill -9 "$SERVER_PID" 2>/dev/null
  rm -f "$STORE"
}
trap cleanup EXIT

verify() { # verify DIR: checksums of DIR against the source tree
  (cd "$1" && sha256sum -c --quiet "$OUT/src.sha256") >> "$LOG" 2>&1
}

fio_json() { # fio_json FILE EXPR: one value from fio's JSON output (j = the jobs)
  python3 -c "
import json, sys
t = open(sys.argv[1]).read()
j = json.loads(t[t.index('{'):])['jobs']
print($2)" "$1" 2>/dev/null
}

log "binary $BIN, store $STORE ($SIZE), results $OUT"
log "kernel: $(uname -a)"
log "cpus: $(nproc), memory: $(free -g | awk '/Mem:/ { print $2 }') GiB, /dev/shm: $(df -h /dev/shm | awk 'NR == 2 { print $2 }')"
modinfo nbd 2>/dev/null | grep -E '^(filename|version|vermagic)' >> "$LOG"

# Test data: 48 files of 16 MiB and 1,500 small ones, about 860 MiB.
if [ ! -f "$OUT/src.sha256" ] || [ ! -d "$WORK/src" ]; then
  rm -rf "$WORK/src"
  mkdir -p "$WORK/src/big" "$WORK/src/small"
  for i in $(seq 1 48); do head -c 16M /dev/urandom > "$WORK/src/big/f$i"; done
  for i in $(seq 1 1500); do head -c $(( (RANDOM % 60 + 4) * 1024 )) /dev/urandom > "$WORK/src/small/f$i"; done
  (cd "$WORK/src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/src.sha256"
fi
log "test data: $(du -sh "$WORK/src" | cut -f1)"

# --- 1. Attach, ext4, copy, remount, verify --------------------------------
step="1. Attach, make ext4, copy, remount, verify"
if start_server attach 1 --dead-timeout 120; then
  if mkfs.ext4 -q -F "$DEV" >> "$LOG" 2>&1 && mount "$DEV" "$MNT" &&
     t0=$(now) && cp -a "$WORK/src" "$MNT/a" && sync && t1=$(now) &&
     umount "$MNT" && mount "$DEV" "$MNT" && verify "$MNT/a"; then
    result PASS "$step" "copy and sync took $(secs "$t0" "$t1") s; checksums match after remount"
  else
    result FAIL "$step" "see log.txt"
  fi
else
  result FAIL "$step" "could not attach"
fi

# --- 2. sync and fstrim reach the server -----------------------------------
step="2. Flush and trim reach the server"
if mountpoint -q "$MNT"; then
  sleep 1
  f0=$(stat_get flushes); dd if=/dev/urandom of="$MNT/flush.dat" bs=1M count=32 status=none
  sync; sleep 1; f1=$(stat_get flushes)
  rm -rf "$MNT/flush.dat" "$MNT/a"; sync
  t0=$(stat_get trims); fstrim -v "$MNT" >> "$LOG" 2>&1; sleep 1; t1=$(stat_get trims)
  if [ "${f1:-0}" -gt "${f0:-0}" ] && [ "${t1:-0}" -gt "${t0:-0}" ]; then
    result PASS "$step" "flushes $f0 to $f1 after sync, trims $t0 to $t1 after fstrim"
  else
    result FAIL "$step" "flushes $f0 to $f1, trims $t0 to $t1"
  fi
fi

# --- 3. Kill the server while requests are in flight ----------------------
# The stall file makes the server hold the requests it has read, so the
# kill is sure to lose requests the kernel sent but never got answers for.
step="3. Kill with requests in flight during a copy, re-attach after 5 s"
if mountpoint -q "$MNT"; then
  mark=$(dmesg_mark)
  s0=$(stat_get stalled_requests)
  touch "$STALL"
  (cp -a "$WORK/src" "$MNT/b" && sync) > "$OUT/copy-b.out" 2>&1 &
  copy=$!
  sleep 3
  held=$(( $(stat_get stalled_requests) - ${s0:-0} ))
  t_kill=$(now); kill_server
  sleep 5
  t_re=$(now)
  if start_server reattach 1; then
    wait "$copy"; rc=$?
    t_done=$(now)
    ok=1
    [ "$rc" -eq 0 ] || ok=0
    [ "$held" -gt 0 ] || ok=0
    verify "$MNT/b" || ok=0
    umount "$MNT"
    fsck.ext4 -fn "$DEV" >> "$LOG" 2>&1 || ok=0
    mount "$DEV" "$MNT" || ok=0
    dmesg_since "$mark" | grep -iE 'nbd|I/O error|EXT4' >> "$OUT/dmesg-kill.txt"
    errors=$(grep -ciE 'I/O error|Buffer I/O' "$OUT/dmesg-kill.txt")
    [ "$errors" -eq 0 ] || ok=0
    detail="requests held by the server when it was killed: $held; copy rc $rc; copy and sync finished $(secs "$t_re" "$t_done") s after the re-attach; kernel I/O errors: $errors"
    if [ $ok = 1 ]; then result PASS "$step" "$detail; fsck clean; checksums match"; else result FAIL "$step" "$detail"; fi
    rm -rf "$MNT/b"; sync
  else
    result FAIL "$step" "re-attach failed"
  fi
fi

# --- 4. How long a lost request waits after a re-attach --------------------
# One direct 1 MiB write at a time. The server holds a write for 2 s, then
# dies with it; the re-attach comes 5 s later. The slowest write shows when
# the kernel sends a lost request again.
for timeout_ms in default 5000; do
  step="4. Lost write after a kill, io_timeout $timeout_ms"
  mountpoint -q "$MNT" || break
  if [ "$timeout_ms" != default ] && ! echo "$timeout_ms" > "/sys/block/nbd$INDEX/queue/io_timeout"; then
    result FAIL "$step" "could not set io_timeout"
    continue
  fi
  log "io_timeout: $(cat "/sys/block/nbd$INDEX/queue/io_timeout") ms"
  fio --name=pause --filename="$MNT/pause.dat" --size=1G --rw=write --bs=1M --direct=1 --ioengine=psync \
    --time_based --runtime=60 --output-format=json --output="$OUT/fio-pause-$timeout_ms.json" > /dev/null 2>&1 &
  job=$!
  sleep 3
  s0=$(stat_get stalled_requests)
  touch "$STALL"
  sleep 2
  held=$(( $(stat_get stalled_requests) - ${s0:-0} ))
  kill_server
  sleep 5
  if start_server reattach 1; then
    wait "$job"; rc=$?
    max=$(fio_json "$OUT/fio-pause-$timeout_ms.json" "round(j[0]['write']['clat_ns']['max'] / 1e9, 1)")
    err=$(fio_json "$OUT/fio-pause-$timeout_ms.json" "j[0]['error']")
    if [ "$rc" -eq 0 ] && [ "${err:-1}" = 0 ] && [ "$held" -gt 0 ]; then
      result PASS "$step" "no I/O error; slowest write ${max} s, of which 7 s were the hold and the time without a server"
    else
      result FAIL "$step" "fio rc $rc, error ${err:-?}, held $held, slowest write ${max:-?} s"
    fi
  else
    wait "$job"
    result FAIL "$step" "re-attach failed"
  fi
  rm -f "$MNT/pause.dat"
done
[ -n "$INDEX" ] && echo 30000 > "/sys/block/nbd$INDEX/queue/io_timeout" 2>/dev/null

# --- 5. Requests held for 45 s (a NAS outage) ------------------------------
# With the driver's own timeout at 0, a held request must never fail,
# whatever the queue's timer is. Run with the default timer and with the
# short one that step 4 suggests for faster recovery after a crash.
for timeout_ms in default 5000; do
  step="5. Requests held for 45 s during a copy, io_timeout $timeout_ms"
  mountpoint -q "$MNT" || break
  if [ "$timeout_ms" != default ] && ! echo "$timeout_ms" > "/sys/block/nbd$INDEX/queue/io_timeout"; then
    result FAIL "$step" "could not set io_timeout"
    continue
  fi
  log "io_timeout: $(cat "/sys/block/nbd$INDEX/queue/io_timeout") ms"
  rm -rf "$MNT/c"
  sync
  mark=$(dmesg_mark)
  s0=$(stat_get stalled_requests)
  touch "$STALL"; t0=$(now)
  (cp -a "$WORK/src" "$MNT/c" && sync) > "$OUT/copy-c-$timeout_ms.out" 2>&1 &
  copy=$!
  sleep 45
  rm -f "$STALL"; t1=$(now)
  wait "$copy"; rc=$?
  t2=$(now)
  s1=$(stat_get stalled_requests)
  dmesg_since "$mark" | grep -iE 'nbd|I/O error|EXT4|blocked' > "$OUT/dmesg-stall-$timeout_ms.txt"
  stuck=$(grep -c 'Possible stuck request' "$OUT/dmesg-stall-$timeout_ms.txt")
  errors=$(grep -ciE 'I/O error|Buffer I/O|Connection timed out' "$OUT/dmesg-stall-$timeout_ms.txt")
  waited=$(( ${s1:-0} - ${s0:-0} ))
  if [ "$rc" -eq 0 ] && [ "$waited" -gt 0 ] && verify "$MNT/c" && [ "$errors" -eq 0 ]; then
    result PASS "$step" "held $(secs "$t0" "$t1") s; requests that waited: $waited; copy finished $(secs "$t1" "$t2") s after the release; kernel stuck-request notices: $stuck; no I/O errors; checksums match"
  else
    result FAIL "$step" "copy rc $rc, requests that waited $waited, kernel errors $errors, stuck notices $stuck"
  fi
done
[ -n "$INDEX" ] && echo 30000 > "/sys/block/nbd$INDEX/queue/io_timeout" 2>/dev/null
mountpoint -q "$MNT" && umount "$MNT"
detach

# --- 6. No server past a short dead-connection timeout ---------------------
step="6. Dead-connection timeout gives I/O errors, re-attach revives"
if start_server attach 1 --dead-timeout 10; then
  kill_server
  t0=$(now)
  dd if="$DEV" of=/dev/null bs=4096 count=1 iflag=direct skip=$(( RANDOM * 8 )) status=none 2>> "$LOG"
  rc=$?
  t1=$(now)
  if start_server reattach 1 &&
     dd if="$DEV" of=/dev/null bs=4096 count=1 iflag=direct skip=$(( RANDOM * 8 )) status=none 2>> "$LOG"; then
    revived=yes
  else
    revived=no
  fi
  waited=$(secs "$t0" "$t1")
  if [ "$rc" -ne 0 ] && [ "$revived" = yes ]; then
    result PASS "$step" "read failed after ${waited} s with no server (timeout 10 s); read worked after re-attach"
  else
    result FAIL "$step" "read rc $rc after ${waited} s; revived: $revived"
  fi
  detach
else
  result FAIL "$step" "could not attach"
fi

# --- 7. Throughput on the raw device ---------------------------------------
speed() { # speed CONNS
  local conns=$1 name rw bs qd jobs line=""
  start_server attach "$conns" || return 1
  for spec in "seqwrite write 1M 32" "seqread read 1M 32" "randread randread 4k 32" "randwrite randwrite 4k 32"; do
    set -- $spec
    name=$1 rw=$2 bs=$3 qd=$4
    jobs=$conns
    fio --name="$name" --filename="$DEV" --rw="$rw" --bs="$bs" --direct=1 --ioengine=libaio \
      --iodepth=$(( qd / jobs )) --numjobs="$jobs" --group_reporting --time_based --runtime="$FIO_SECS" \
      --size=2G --output-format=json --output="$OUT/fio-$name-$conns.json" > /dev/null 2>&1
    local mbs iops kind
    kind=write; case $rw in *read*) kind=read ;; esac
    mbs=$(fio_json "$OUT/fio-$name-$conns.json" "round(j[0]['$kind']['bw_bytes'] / 1048576)")
    iops=$(fio_json "$OUT/fio-$name-$conns.json" "round(j[0]['$kind']['iops'])")
    line="$line $name ${mbs:-?} MiB/s (${iops:-?} IOPS);"
  done
  detach
  echo "$line"
}
for conns in 1 4; do
  step="7. Speed on the raw device, $conns connection(s), queue depth 32"
  if line=$(speed "$conns"); then
    result PASS "$step" "$(echo "$line" | tail -1)"
  else
    result FAIL "$step" "could not attach"
  fi
done

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
echo
cat "$SUMMARY"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then cat "$SUMMARY" >> "$GITHUB_STEP_SUMMARY"; fi
for f in "$OUT"/dmesg-*.txt; do [ -f "$f" ] && { echo "== $f"; tail -n 40 "$f"; }; done
[ "$FAILED" -eq 0 ]
