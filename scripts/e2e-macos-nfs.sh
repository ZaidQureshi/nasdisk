#!/bin/bash
# End-to-end test of nasdisk on macOS: serve's own NFS server, the disk
# image macOS attaches from it, and APFS on that disk.
#
#   sudo scripts/e2e-macos-nfs.sh [path/to/nasdisk] [results dir]
#
# `nasdisk ram-target` stands in for the NAS (a RAM disk with 4 KiB blocks
# and CHAP, as a TrueNAS zvol). serve runs as root, as it must on macOS,
# and attaches the disk as /dev/diskN; the script makes APFS on it and
# checks, in the order of the Linux test:
#
#   A  serve killed during a copy: the next serve takes the NFS mount and
#      the attached disk back, the copy finishes, every file verifies
#   B  nasdisk stop while a program has a file open on the drive: refused,
#      naming the program; serve keeps going, the volume stays mounted
#   C  stop with the volume mounted and nothing open: the disk is ejected
#      and the export unmounted; warm start: every file verifies, from the
#      SSD cache
#   F  the NAS away (its process stopped) for OUTAGE_SECS during a copy:
#      the copy finishes, every file verifies
#   E  the disk ejected outside serve, as Finder does: serve ends by
#      itself and leaves nothing behind
#   D  detach, empty the cache, cold start: the APFS check is clean, every
#      file verifies (read from the NAS), and again from the SSD cache
#   H  speeds: reads through serve from the NAS and from the SSD cache, a
#      burst of writes until on stable storage (F_FULLFSYNC of that file;
#      sync(1) would wait for every disk of the machine)
#
# Every check reads the files back with VERIFY_THREADS readers at once,
# after the disk was unmounted and mounted again, so nothing comes from the
# file cache. Sizes (environment): DATA_MIB of test data in BIG_MIB files
# plus SMALL_FILES small ones, CACHE_SIZE, LOG_SIZE, OUTAGE_SECS, BURSTS of
# BURST_MIB each.
# Every step prints PASS or FAIL; results land in summary.md in the results
# directory. Written for the bash 3.2 that macOS ships.
set -uo pipefail

abspath() { (cd "$(dirname "$1")" && echo "$(pwd)/$(basename "$1")"); }
BIN=$(abspath "${1:-target/release/nasdisk}")
OUT=${2:-nfs-e2e-results}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
NAS_SIZE=${NAS_SIZE:-1537M}
DATA_MIB=${DATA_MIB:-384}
BIG_MIB=${BIG_MIB:-8}
SMALL_FILES=${SMALL_FILES:-500}
CACHE_SIZE=${CACHE_SIZE:-1536M}
LOG_SIZE=${LOG_SIZE:-256M}
OUTAGE_SECS=${OUTAGE_SECS:-45}
BURST_MIB=${BURST_MIB:-256}
BURSTS=${BURSTS:-5}
# A burst this slow (seconds) stalled: normal ones take 0.3 to 3.5 s here.
BURST_STALL=${BURST_STALL:-10}
KILL_AFTER=${KILL_AFTER:-1}
VERIFY_THREADS=${VERIFY_THREADS:-4}
LABEL=e2e-trial
NAME=e2e
VOLNAME=nasdisk-e2e
VOL=/Volumes/$VOLNAME
RUN_DIR=/private/var/run/nasdisk
EXPORT_MNT=$RUN_DIR/$NAME
SOCK=$RUN_DIR/$NAME.sock
CONF="$OUT/nasdisk.conf"
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PORT=${NAS_PORT:-3271}
NAS_IQN=iqn.2026-12.local.nasdisk:e2e-nas
NAS_SERIAL=NASDISKE2E0001

NAS_PID=
SERVE_PID=
SERVES=0
DEV=
PASSED=0
FAILED=0
DATA_BYTES=0
HOLDER=
WATCHDOG=

: > "$LOG"
{
  echo "# nasdisk end to end on macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m)"
  echo
  echo "$("$BIN" --version 2>&1); NAS: ram-target"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
# fullsync FILE: F_FULLFSYNC (51) on FILE, down to stable storage.
fullsync() {
  tmo 900 perl -e 'open(my $f, ">>", $ARGV[0]) or die "$ARGV[0]: $!\n"; fcntl($f, 51, 0) or die "F_FULLFSYNC: $!\n"' "$1"
}
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
mibps() { awk -v m="$1" -v a="$2" -v b="$3" 'BEGIN { if (b > a) printf "%.0f MiB/s", m / 1048576 / (b - a); else print "?" }'; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    [ "$SERVES" -gt 0 ] && grep -vE 'INFO  last [0-9]+ s:' "$OUT/serve-$SERVES.log" | tail -n 15 | tee -a "$LOG"
    diagnose "$OUT/failed-$FAILED.txt"
  fi
}
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}
# tmo SECONDS command...: runs the command, killing it after SECONDS.
tmo() {
  perl -e 'alarm shift; exec @ARGV or die "cannot run $ARGV[0]: $!\n"' "$@"
}
# out_within SECONDS command...: the command's output, waiting at most
# SECONDS. A command stuck in the kernel (in I/O to a drive whose server
# is gone or stuck) ignores signals, so it is left behind, not waited for.
out_within() {
  local secs=$1 f n=0 p
  shift
  f=$(mktemp)
  "$@" > "$f" 2>&1 &
  p=$!
  while kill -0 "$p" 2> /dev/null && [ $n -lt $((secs * 10)) ]; do
    sleep 0.1
    n=$((n + 1))
  done
  cat "$f"
  if kill -0 "$p" 2> /dev/null; then
    kill -9 "$p" 2> /dev/null
    disown "$p" 2> /dev/null
    echo "(still running after $secs s, left behind)"
  else
    wait "$p" 2> /dev/null
  fi
  rm -f "$f"
}
# stuck_threads PID: where the process's threads wait, from a 2-second
# spindump: its main thread, and every thread that is in the kernel for
# something other than the usual idle waits (locks, sleeps, events, and
# waiting for a connection or a call).
stuck_threads() {
  local raw
  raw=$(mktemp)
  out_within 40 spindump "$1" 2 -o "$raw" > /dev/null
  awk 'function flush() { if (blk != "" && keep) print blk; blk = "" }
    function fname(s) { sub(/^ *\*?[0-9]+ +/, "", s); sub(/ .*/, "", s); return s }
    /^Process: /{flush(); print; next}
    /^  Binary Images:|^Kextstat:/{flush(); next}
    /^  Thread 0x/{flush(); blk = $0; keep = ($0 ~ /Thread name "main"/); call = ""; next}
    blk != "" {
      blk = blk "\n" $0
      # Kernel frames start with "*"; the frame above them is the call.
      if ($0 !~ /^ *\*/) { f = fname($0); if (f != "") call = f; next }
      if (call !~ /^(__psynch_[a-z_]+|__semwait_signal|semaphore_(timed)?wait_trap|kevent(_id|_qos)?|mach_msg(2|_overwrite)?_trap|__workq_kernreturn|__accept|__recvfrom|__recvmsg|__select|__sigsuspend|__sigwait|__ulock_wait2?)$/) keep = 1
    }
    END {flush()}' "$raw"
  rm -f "$raw"
}
# wait_job PID SECONDS: the job's exit status, or 124 once SECONDS passed
# (the job is killed then).
wait_job() {
  local left=$(($2 * 10))
  while kill -0 "$1" 2> /dev/null; do
    if [ "$left" -le 0 ]; then
      pkill -9 -P "$1" 2> /dev/null
      kill -9 "$1" 2> /dev/null
      wait "$1" 2> /dev/null
      return 124
    fi
    sleep 0.1
    left=$((left - 1))
  done
  wait "$1"
}
# wait_gone PID SECONDS
wait_gone() {
  local i=0
  while [ $i -lt $(($2 * 10)) ]; do
    kill -0 "$1" 2> /dev/null || return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

# diagnose FILE: what the machine is doing, for a step that failed or hangs.
diagnose() {
  {
    echo "== $(date)"
    echo "== last log lines"; tail -n 20 "$LOG"
    [ "$SERVES" -gt 0 ] && { echo "== serve $SERVES"; tail -n 40 "$OUT/serve-$SERVES.log"; }
    echo "== status"; "$BIN" status -c "$CONF" 2>&1
    echo "== processes"
    ps -axww -o pid,ppid,stat,etime,command | grep -E 'nasdisk|nfs|mount|disk|hdi|cp |shasum|sync|dd ' | grep -vE 'ps -axww|grep'
    if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
      echo "== where serve $SERVE_PID waits in the kernel"
      stuck_threads "$SERVE_PID"
    fi
    echo "== mounts"; mount
    echo "== nfsstat -m"; nfsstat -m 2>&1
    echo "== hdiutil info"; out_within 20 hdiutil info
    echo "== diskutil list"; out_within 20 diskutil list | head -n 80
    echo "== kernel log (5 min)"
    out_within 60 log show --last 5m --style compact \
      --predicate 'process != "log" AND (eventMessage CONTAINS[c] "nfs" OR sender CONTAINS[c] "diskimage" OR eventMessage CONTAINS[c] "I/O error")' 2>&1 | tail -n 80
  } > "$1" 2>&1
}

nas_start() {
  printf 'e2e-nas-secret01\n' > "$OUT/nas-chap.txt"
  chmod 600 "$OUT/nas-chap.txt"
  "$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size "$NAS_SIZE" --block-size 4096 \
    --serial "$NAS_SERIAL" --iqn "$NAS_IQN" --chap-user nas --chap-secret-file "$OUT/nas-chap.txt" \
    > "$OUT/ram-target.log" 2>&1 &
  NAS_PID=$!
  local i=0
  while [ $i -lt 100 ]; do
    grep -q "serving a" "$OUT/ram-target.log" && return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

# The APFS volume's device (/dev/diskNsM) while it is mounted at $VOL.
vol_dev() { mount | awk -v m="$VOL" '$3 == m { print $1; exit }'; }
# wait_mounted SECONDS: until the volume is mounted at $VOL.
wait_mounted() {
  local i=0
  while [ $i -lt $(($1 * 10)) ]; do
    [ -n "$(vol_dev)" ] && return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}
# Whether the export is still mounted, and the disk image still attached.
export_mounted() { mount | grep -q " on $EXPORT_MNT ("; }
image_attached() { out_within 30 hdiutil info | grep -q "$EXPORT_MNT/disk.img"; }

# serve_start: starts serve and waits until it serves /dev/diskN (in DEV).
serve_start() {
  SERVES=$((SERVES + 1))
  local out="$OUT/serve-$SERVES.log" i=0
  "$BIN" serve -c "$CONF" > "$out" 2>&1 &
  SERVE_PID=$!
  while [ $i -lt 1200 ]; do
    DEV=$(sed -n 's/.*serving the disk as \(\/dev\/disk[0-9]*\).*/\1/p' "$out" | head -1)
    [ -n "$DEV" ] && return 0
    kill -0 "$SERVE_PID" 2> /dev/null || break
    sleep 0.1
    i=$((i + 1))
  done
  log "serve $SERVES did not start:"
  tail -n 20 "$out" | tee -a "$LOG"
  return 1
}

serve_log() { cat "$OUT/serve-$SERVES.log"; }

make_data() {
  local src="$OUT/src" i n
  rm -rf "$src"
  mkdir -p "$src/small"
  n=$((DATA_MIB / BIG_MIB))
  for i in $(seq "$n"); do
    dd if=/dev/urandom of="$src/big-$i.bin" bs=1m count="$BIG_MIB" 2> /dev/null
  done
  for i in $(seq "$SMALL_FILES"); do
    dd if=/dev/urandom of="$src/small/f-$i.bin" bs=$((RANDOM * 3 + 1)) count=1 2> /dev/null
  done
  (cd "$src" && find . -type f -print0 | xargs -0 shasum -a 256) | sort -k 2 > "$OUT/manifest.txt"
  DATA_BYTES=$(find "$src" -type f -print0 | xargs -0 stat -f %z | awk '{ s += $1 } END { print s + 0 }')
  rm -f "$OUT"/manifest.part.*
  awk -v n="$VERIFY_THREADS" -v out="$OUT/manifest.part." '{ print > (out sprintf("%03d", (NR - 1) % n)) }' \
    "$OUT/manifest.txt"
}

# verify DIR: every file of the manifest read back and hashed, by
# VERIFY_THREADS readers at once.
verify() {
  local part pids="" pid rc=0
  for part in "$OUT"/manifest.part.[0-9][0-9][0-9]; do
    [ -s "$part" ] || continue
    (
      cd "$1" || exit 1
      tmo 1800 shasum -a 256 -c "$part" > "$part.out" 2>&1
      rc=$?
      grep -v ': OK$' "$part.out"
      exit $rc
    ) &
    pids="$pids $!"
  done
  for pid in $pids; do wait "$pid" || rc=1; done
  return $rc
}

# A fresh mount, so that what follows reads the drive, not the file cache.
remount() {
  # purge empties the file cache, the NFS client's copy of disk.img too.
  tmo 120 diskutil unmountDisk "$DEV" >> "$LOG" 2>&1 && purge && tmo 120 diskutil mountDisk "$DEV" >> "$LOG" 2>&1 &&
    wait_mounted 30
}

# verify_timed STEP DETAIL DIR...: checks the files under each DIR and
# leaves the read rate in RATE.
RATE=
verify_timed() {
  local step=$1 detail=$2 t0 d ok=yes n=0
  shift 2
  t0=$(now)
  for d in "$@"; do
    verify "$VOL/$d" >> "$LOG" 2>&1 || ok=no
    n=$((n + 1))
  done
  RATE=$(mibps $((DATA_BYTES * n)) "$t0" "$(now)")
  if [ $ok = yes ]; then result PASS "$step" "$detail ($RATE)"; else result FAIL "$step" "$detail"; fi
}

log_mark() { date '+%Y-%m-%d %H:%M:%S'; }
# kernel_since MARK: what the kernel said about NFS, I/O errors and APFS
# errors since MARK. Not what log itself logs: it notes its own arguments,
# and those hold the words searched for. APFS notes from the kernel only:
# daemons log "GetAPFSVolumeRole error" for any disk image, harmlessly.
kernel_since() {
  tmo 120 log show --style compact --start "$1" \
    --predicate 'process != "log" AND (eventMessage CONTAINS[c] "nfs server" OR eventMessage CONTAINS[c] "I/O error" OR (process == "kernel" AND eventMessage CONTAINS[c] "apfs" AND eventMessage CONTAINS[c] "error"))' \
    2> /dev/null | grep -vE '^(Timestamp|Filtering)' || true
}
kernel_note() { # kernel_note STEP MARK: a PASS row, or FAIL when I/O errors were logged
  local k errs
  k=$(kernel_since "$2")
  echo "$k" | tail -n 30 >> "$LOG"
  errs=$(echo "$k" | grep -ci 'I/O error' || true)
  if [ "${errs:-0}" -eq 0 ]; then
    result PASS "$1 kernel log" "no I/O errors; $(echo "$k" | grep -c 'not responding' || true) \"not responding\" notes, $(echo "$k" | grep -ci 'apfs.*error' || true) APFS error notes"
  else
    result FAIL "$1 kernel log" "$(echo "$k" | grep -i 'I/O error' | head -3 | tr '\n' ' ')"
  fi
}

# leftovers: what is still there of this test's drive, if anything.
leftovers() {
  local l=""
  export_mounted && l="$l export mounted at $EXPORT_MNT;"
  image_attached && l="$l disk image attached;"
  [ -e "$SOCK" ] && l="$l socket $SOCK left;"
  [ -n "$(vol_dev)" ] && l="$l volume mounted at $VOL;"
  echo "$l"
}

cleanup() {
  [ -n "$WATCHDOG" ] && kill "$WATCHDOG" 2> /dev/null
  [ -n "$HOLDER" ] && kill "$HOLDER" 2> /dev/null
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
    tmo 120 "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
    wait_gone "$SERVE_PID" 30
  fi
  # A disk left waiting for a serve that was killed: one more serve takes
  # it back, and its stop lets it go.
  if export_mounted && [ -f "$OUT/cache.bin" ]; then
    log "the drive is still there:$(leftovers) taking it back to let it go"
    if serve_start; then
      tmo 120 "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
      wait_gone "$SERVE_PID" 30
    fi
  fi
  if image_attached || export_mounted; then
    log "removing what is left by force:$(leftovers)"
    [ -n "$DEV" ] && out_within 30 hdiutil detach -force "$DEV" >> "$LOG"
    out_within 30 umount -f "$EXPORT_MNT" >> "$LOG"
  fi
  [ -n "$NAS_PID" ] && kill -CONT "$NAS_PID" 2> /dev/null
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rm -rf "$OUT/src" "$OUT/cache.bin" "$OUT"/manifest.part.*
}
trap cleanup EXIT

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
log "nasdisk end-to-end test: $BIN on macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m)"
log "model $(sysctl -n hw.model), cpus $(sysctl -n hw.ncpu), memory $(($(sysctl -n hw.memsize) / 1073741824)) GiB"
MARK0=$(log_mark)
# If a step hangs, record what the machine is doing before CI gives up.
(
  sleep "${WATCHDOG_SECS:-1500}"
  diagnose "$OUT/watchdog.txt"
) &
WATCHDOG=$!

# Setup: the NAS stand-in, the configuration, the cache and the volume.
if [ -e "$VOL" ] || export_mounted; then
  result FAIL setup "$VOL or $EXPORT_MNT is already in use: an earlier run left it"
  exit 1
fi
if ! nas_start; then
  result FAIL setup "ram-target did not start"
  exit 1
fi
cat > "$CONF" << EOF
nas_serial = $NAS_SERIAL
nas_target = $NAS_IQN
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = $OUT/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.nasdisk.client:e2e
cache_path = $OUT/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
frontend = nfs
stats_interval = 10
EOF
info=$("$BIN" image-info -c "$CONF" 2>&1)
rc=$?
echo "$info" >> "$LOG"
if [ $rc != 0 ] || ! echo "$info" | grep -qE "^(blank \(not formatted\)|label: *\"$LABEL\")"; then
  result FAIL setup "refusing to wipe the NAS volume: it is neither blank nor an earlier run of this test"
  exit 1
fi
rm -f "$OUT/cache.bin"
check setup "cache and volume created" sh -c "'$BIN' cache-create -c '$CONF' && '$BIN' image-format -c '$CONF' --yes-destroy-data --label $LABEL"
if nas_speed=$("$BIN" bench-nas -c "$CONF" --seconds 10 2>> "$LOG" | tail -n 1); then
  result PASS "H NAS direct" "sequential 1 MiB reads, 4 streams: $(echo "$nas_speed" | sed 's/^ *//')"
else
  result FAIL "H NAS direct" "bench-nas failed"
fi
t0=$(now)
make_data
log "test data: $(du -sh "$OUT/src" | cut -f1) in $(wc -l < "$OUT/manifest.txt" | tr -d ' ') files, made in $(secs "$t0" "$(now)") s"

if ! serve_start; then
  result FAIL attach "serve did not attach the disk"
  exit 1
fi
result PASS attach "serving as $DEV: $(serve_log | grep -o 'to make one:.*' | head -1)"
check mkfs "APFS on $DEV" tmo 600 diskutil eraseDisk APFS "$VOLNAME" GPT "$DEV"
if wait_mounted 30; then
  result PASS mount "$(vol_dev) mounted at $VOL"
else
  result FAIL mount "the new volume is not mounted at $VOL"
  exit 1
fi
# Spotlight and the file system event log would hold files open on the
# volume, and make the stops below depend on them.
mdutil -i off "$VOL" >> "$LOG" 2>&1
mkdir -p "$VOL/.fseventsd" && touch "$VOL/.fseventsd/no_log"
remount
i=0
until "$BIN" status -c "$CONF" 2> /dev/null | grep -q "mounted at $VOL" || [ $i -ge 50 ]; do
  sleep 0.2
  i=$((i + 1))
done
st=$("$BIN" status -c "$CONF" 2>&1)
echo "$st" >> "$LOG"
if echo "$st" | grep -q "mounted at $VOL"; then
  result PASS status "$(echo "$st" | grep -m1 'mounted at' | sed 's/^ *//')"
else
  result FAIL status "the status does not say where the drive is mounted"
fi

# A: kill serve during a copy.
mark=$(log_mark)
t0=$(now)
(cp -R "$OUT/src" "$VOL/a" && sync) > "$OUT/copy-a.log" 2>&1 &
CP=$!
sleep "$KILL_AFTER"
kill -9 "$SERVE_PID"
wait "$SERVE_PID" 2> /dev/null
killed_at=$(now)
old_dev=$DEV
if serve_start && serve_log | grep -q "took back $old_dev" && serve_log | grep -q "took back the NFS mount"; then
  result PASS "A take back" "serve $SERVES took back the NFS mount and $DEV $(secs "$killed_at" "$(now)") s after the kill"
else
  result FAIL "A take back" "serve $SERVES did not take back the mount and $old_dev"
fi
if wait_job "$CP" 1200; then
  result PASS "A copy" "finished in $(secs "$t0" "$(now)") s despite the kill"
else
  result FAIL "A copy" "cp or sync failed: $(tail -n 3 "$OUT/copy-a.log" | tr '\n' ' ')"
fi
remount
verify_timed "A verify" "every file reads back intact" a
kernel_note A "$mark"

# B: stop is refused while a program has a file open on the drive.
(
  exec 3< "$VOL/a/big-1.bin"
  exec sleep 600
) &
HOLDER=$!
sleep 1
if out=$(tmo 180 "$BIN" stop -c "$CONF" 2>&1); then
  result FAIL "B stop while in use" "stop succeeded: $out"
elif kill -0 "$SERVE_PID" 2> /dev/null && [ -n "$(vol_dev)" ] && echo "$out" | grep -q "refused"; then
  result PASS "B stop while in use" "refused: $(echo "$out" | tail -n 1)"
  if echo "$out" | grep -q "process $HOLDER (/bin/sleep)"; then
    result PASS "B names the program" "the refusal names process $HOLDER (/bin/sleep)"
  else
    result FAIL "B names the program" "process $HOLDER (/bin/sleep) is not named"
  fi
else
  result FAIL "B stop while in use" "serve running: $(kill -0 "$SERVE_PID" 2> /dev/null && echo yes || echo no); mounted: $(vol_dev); $out"
fi
kill "$HOLDER" 2> /dev/null
wait "$HOLDER" 2> /dev/null
HOLDER=

# C: stop with the volume mounted and nothing open, then a warm start.
if out=$(tmo 180 "$BIN" stop -c "$CONF" 2>&1) && wait_gone "$SERVE_PID" 30; then
  result PASS "C stop" "$out"
else
  result FAIL "C stop" "$out"
fi
left=$(leftovers)
if [ -z "$left" ]; then result PASS "C ejected" "$DEV ejected, the export unmounted, the socket removed"; else
  result FAIL "C ejected" "left:$left"
fi
serve_start
warm=$(serve_log | grep -o "warm start: [0-9]* cached lines.*" | head -1)
if [ -n "$warm" ]; then result PASS "C warm start" "$warm"; else
  result FAIL "C warm start" "$(serve_log | grep -E 'cold start|warm start' | head -1)"
fi
if wait_mounted 30; then result PASS "C mount" "serve mounted $(vol_dev) at $VOL"; else
  result FAIL "C mount" "the volume was not mounted"
fi
verify_timed "C verify" "every file reads back intact, from the SSD cache" a
warm_restart=$RATE

# F: the NAS away during a copy.
mark=$(log_mark)
t0=$(now)
(cp -R "$OUT/src" "$VOL/b" && sync) > "$OUT/copy-b.log" 2>&1 &
CP=$!
sleep 1
kill -STOP "$NAS_PID"
log "NAS stopped for $OUTAGE_SECS s"
sleep "$OUTAGE_SECS"
kill -CONT "$NAS_PID"
log "NAS back"
if wait_job "$CP" 1200; then
  result PASS "F copy" "finished in $(secs "$t0" "$(now)") s with the NAS away for $OUTAGE_SECS s"
else
  result FAIL "F copy" "cp or sync failed: $(tail -n 3 "$OUT/copy-b.log" | tr '\n' ' ')"
fi
remount
verify_timed "F verify" "every file reads back intact" b
kernel_note F "$mark"
serve_log | grep -E "NAS|logged in|try later" | tail -n 8 >> "$LOG"

# H: bursts of writes, which the write log takes first, each timed until
# it is on stable storage. The NFS client's call counts and the kernel's
# network buffers go to the log before and after: Apple's NFS client
# builds writes in 16 KB buffers, a scarce pool, and a write that finds
# none waited about 15 s for one before the mount used 128 KiB writes.
{
  echo "== the mount's options and the network buffer pool"
  nfsstat -m 2>&1 | grep -A 10 "^$EXPORT_MNT\| on $EXPORT_MNT"
  sysctl kern.ipc.nmbclusters hw.memsize 2>&1
  sysctl vfs.generic.nfs.client 2>&1 | grep -iE 'async|iod' || true
  echo "== nfsstat -c before the bursts"
  nfsstat -c 2>&1
  echo "== netstat -m before the bursts"
  netstat -m 2>&1
} >> "$LOG"
burst=
slow=0
i=1
while [ $i -le "$BURSTS" ]; do
  rm -f "$OUT/burst-end"
  t0=$(now)
  { tmo 900 dd if=/dev/zero of="$VOL/burst" bs=4m count=$((BURST_MIB / 4)) 2>> "$LOG" \
    && fullsync "$VOL/burst" 2>> "$LOG" && now > "$OUT/burst-end"; } &
  bp=$!
  # A burst still going after 4 s: record where every blocked thread of the
  # machine waits, and what serve's threads do.
  n=0
  while kill -0 "$bp" 2> /dev/null && [ $n -lt 40 ]; do
    sleep 0.1
    n=$((n + 1))
  done
  if kill -0 "$bp" 2> /dev/null; then
    log "burst $i still going after 4 s: sampling serve and the blocked threads"
    netstat -m > "$OUT/burst-$i.netstat.txt" 2>&1
    spindump -notarget 3 -onlyBlocked -o "$OUT/burst-$i.spindump.txt" > /dev/null 2>&1 &
    sp=$!
    sample "$SERVE_PID" 3 -mayDie -file "$OUT/burst-$i-serve.sample.txt" > /dev/null 2>&1
    wait "$sp"
    # Only the threads in NFS, APFS, the disk image driver or the kernel's
    # allocators, with their process.
    awk 'function flush() { if (blk != "" && keep) { if (!shown) { print proc; shown = 1 } print blk } blk = "" }
      /^Process: /{flush(); proc = $0; shown = 0; next}
      /^  Binary Images:|^Kextstat:/{flush(); next}
      /^  Thread 0x/{flush(); blk = $0; keep = 0; next}
      blk != "" {blk = blk "\n" $0; if ($0 ~ /\((nfs|AppleDiskImages2) \+|mbuf_|zalloc|kalloc|vm_page_wait|handle_fullfsync/) keep = 1}
      END {flush()}' "$OUT/burst-$i.spindump.txt" > "$OUT/burst-$i.blocked.txt" 2> /dev/null
  fi
  if wait "$bp"; then
    t1=$(cat "$OUT/burst-end")
    log "burst $i: $BURST_MIB MiB on stable storage in $(secs "$t0" "$t1") s"
    burst="$burst${burst:+, }$(mibps $((BURST_MIB << 20)) "$t0" "$t1")"
    if awk -v a="$t0" -v b="$t1" -v m="$BURST_STALL" 'BEGIN { exit !(b - a >= m) }'; then
      slow=$((slow + 1))
    fi
  else
    burst="$burst${burst:+, }?"
    result FAIL "H burst" "writing $BURST_MIB MiB and F_FULLFSYNC failed: $(tail -n 2 "$LOG" | tr '\n' ' ')"
  fi
  rm -f "$VOL/burst"
  i=$((i + 1))
done
{
  echo "== nfsstat -c after the bursts"
  nfsstat -c 2>&1
  echo "== netstat -m after the bursts"
  netstat -m 2>&1
} >> "$LOG"
if [ "$slow" -gt 0 ]; then
  result FAIL "H burst" "$slow of $BURSTS bursts took $BURST_STALL s or more to reach stable storage: $burst"
fi
serve_log | grep -E "flushing the cache device took|last [0-9]+ s:" | tail -n 6 >> "$LOG"

# E: the disk ejected outside serve.
if tmo 120 diskutil eject "$DEV" >> "$LOG" 2>&1; then
  if wait_gone "$SERVE_PID" 20; then
    wait "$SERVE_PID"
    rc=$?
    if [ $rc = 0 ] && serve_log | grep -q "was ejected"; then
      result PASS "E eject elsewhere" "serve ended by itself (exit 0): $(serve_log | grep -o '/dev/disk[0-9]* was ejected.*' | head -1)"
    else
      result FAIL "E eject elsewhere" "serve exit $rc"
    fi
  else
    result FAIL "E eject elsewhere" "serve still runs 20 s after the eject"
  fi
else
  result FAIL "E eject elsewhere" "diskutil eject failed"
fi
left=$(leftovers)
if [ -z "$left" ]; then result PASS "E nothing left" "the export unmounted, the socket removed"; else
  result FAIL "E nothing left" "left:$left"
fi
if kill -0 "$SERVE_PID" 2> /dev/null; then
  tmo 120 "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
  wait_gone "$SERVE_PID" 30
fi

# D: detach, empty the cache, cold start.
serve_start && wait_mounted 30
t0=$(now)
if out=$(tmo 1800 "$BIN" detach -c "$CONF" 2>&1) && echo "$out" | grep -q "^Detached" && wait_gone "$SERVE_PID" 30; then
  result PASS "D detach" "ejected and everything written back in $(secs "$t0" "$(now)") s"
else
  result FAIL "D detach" "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
fi
check "D discard" "cache emptied" "$BIN" cache-discard -c "$CONF" --yes
serve_start
if serve_log | grep -q "cold start"; then result PASS "D cold start" "$(serve_log | grep -o 'cold start.*' | head -1)"; else
  result FAIL "D cold start" "not a cold start"
fi
wait_mounted 30
check "D APFS check" "diskutil verifyVolume finds no problem" tmo 1800 diskutil verifyVolume "$VOL"
verify_timed "D verify cold" "every file reads back intact, from the NAS" a b
cold=$RATE
remount
verify_timed "D verify warm" "and again, from the SSD cache" a b
warm=$RATE
result PASS "H speeds" "reading and hashing every file, $VERIFY_THREADS at once: from the NAS $cold, from the SSD cache $warm (and $warm_restart after a restart); $BURSTS bursts of $BURST_MIB MiB of writes $burst"
if out=$(tmo 180 "$BIN" stop -c "$CONF" 2>&1) && wait_gone "$SERVE_PID" 30; then
  result PASS "end" "stopped: $out"
else
  result FAIL "end" "$out"
fi
left=$(leftovers)
if [ -z "$left" ]; then result PASS "end clean" "nothing of the drive is left"; else
  result FAIL "end clean" "left:$left"
fi
grep -h "totals:\|NFS requests" "$OUT"/serve-*.log >> "$LOG"
kernel_since "$MARK0" | tail -n 40 > "$OUT/kernel.txt"

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
log "passed $PASSED, failed $FAILED"
[ "$FAILED" = 0 ]
