#!/bin/bash
# End-to-end test of the macOS service: `nasdisk service install` and the
# LaunchDaemon it writes, with launchd running serve.
#
#   sudo scripts/e2e-macos-service.sh [path/to/nasdisk] [results dir]
#
# `nasdisk ram-target` stands in for the NAS. The configuration, the CHAP
# secret and the cache live in /private/etc/nasdisk-e2esvc (only root may
# change what the service runs from); the program is installed as
# /usr/local/bin/nasdisk. The script checks:
#
#   install     install --start serves the disk; APFS is made on it
#   crash       serve killed during a copy: launchd starts it again, it
#               takes the disk back, the copy finishes, every file verifies
#   stop busy   nasdisk stop while a program has a file open: refused,
#               naming it; the service keeps running
#   restart     service restart during a copy: a new serve takes over, the
#               volume stays mounted, every file verifies
#   stop        nasdisk stop: the disk is ejected; launchd leaves the
#               service stopped
#   start       service start: serve attaches and mounts the disk again;
#               every file verifies (from the SSD cache)
#   shutdown    SIGTERM, as at shutdown, with a file open and writes not
#               yet synced: serve syncs, ejects by force and ends within
#               launchd's 60 s; after a start the APFS check is clean and
#               every file, the last one too, verifies
#   late NAS    service start while the NAS is away: the service waits,
#               and serves once the NAS is back
#   uninstall   stops the service, ejects the disk, removes the daemon;
#               nothing is left
#
# Written for the bash 3.2 that macOS ships.
set -uo pipefail

abspath() { (cd "$(dirname "$1")" && echo "$(pwd)/$(basename "$1")"); }
BIN=$(abspath "${1:-target/release/nasdisk}")
OUT=${2:-svc-e2e-results}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
NAS_SIZE=${NAS_SIZE:-1025M}
DATA_MIB=${DATA_MIB:-192}
BIG_MIB=${BIG_MIB:-8}
SMALL_FILES=${SMALL_FILES:-200}
CACHE_SIZE=${CACHE_SIZE:-1024M}
LOG_SIZE=${LOG_SIZE:-128M}
LATE_SECS=${LATE_SECS:-40}
VERIFY_THREADS=${VERIFY_THREADS:-4}
LABEL=e2e-trial
NAME=e2esvc
JOB=org.nasdisk.$NAME
TARGET=system/$JOB
PLIST=/Library/LaunchDaemons/$JOB.plist
INSTALLED_BIN=/usr/local/bin/nasdisk
VOLNAME=nasdisk-e2esvc
VOL=/Volumes/$VOLNAME
RUN_DIR=/private/var/run/nasdisk
EXPORT_MNT=$RUN_DIR/$NAME
SOCK=$RUN_DIR/$NAME.sock
DIR=/private/etc/nasdisk-e2esvc
CONF=$DIR/$NAME.conf
STATUS=$DIR/$NAME.status
SVC_LOG=$DIR/$NAME.log
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PORT=${NAS_PORT:-3273}
NAS_IQN=iqn.2026-12.local.nasdisk:svc-nas
NAS_SERIAL=NASDISKSVC0001

NAS_PID=
PASSED=0
FAILED=0
HOLDER=
WATCHDOG=
DEV=
HAD_BIN=no
[ -e "$INSTALLED_BIN" ] && HAD_BIN=yes

: > "$LOG"
{
  echo "# nasdisk service end to end on macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m)"
  echo
  echo "$("$BIN" --version 2>&1); NAS: ram-target"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    tail -n 15 "$SVC_LOG" 2> /dev/null | tee -a "$LOG"
    diagnose "$OUT/failed-$FAILED.txt"
  fi
}
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}
tmo() { perl -e 'alarm shift; exec @ARGV or die "cannot run $ARGV[0]: $!\n"' "$@"; }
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
# wait_for SECONDS command...: until the command succeeds.
wait_for() {
  local i=0 limit=$(($1 * 5))
  shift
  while [ $i -lt $limit ]; do
    "$@" > /dev/null 2>&1 && return 0
    sleep 0.2
    i=$((i + 1))
  done
  return 1
}
# wait_job PID SECONDS: the job's exit status, or 124 once SECONDS passed.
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

diagnose() {
  {
    echo "== $(date)"
    echo "== last log lines"; tail -n 20 "$LOG"
    echo "== service log"; tail -n 60 "$SVC_LOG" 2>&1
    echo "== service stderr"; tail -n 20 "$SVC_LOG.stderr" 2>&1
    echo "== status"; cat "$STATUS" 2>&1
    echo "== launchctl print"; launchctl print "$TARGET" 2>&1 | head -n 60
    echo "== processes"
    ps -axww -o pid,ppid,stat,etime,command | grep -E 'nasdisk|nfs|mount|disk|hdi|cp |shasum|sync|dd ' | grep -vE 'ps -axww|grep'
    local pid
    pid=$(serve_pid)
    if [ -n "$pid" ] && kill -0 "$pid" 2> /dev/null; then
      echo "== where serve $pid waits in the kernel"
      stuck_threads "$pid"
    fi
    echo "== mounts"; mount
    echo "== hdiutil info"; out_within 20 hdiutil info
    echo "== diskutil list"; out_within 20 diskutil list | head -n 80
    echo "== kernel log (5 min)"
    out_within 60 log show --last 5m --style compact \
      --predicate 'process != "log" AND (eventMessage CONTAINS[c] "nfs" OR sender CONTAINS[c] "diskimage" OR eventMessage CONTAINS[c] "I/O error")' 2>&1 | tail -n 60
  } > "$1" 2>&1
}

st() { sed -n "s/^$1 = //p" "$STATUS" 2> /dev/null | head -1; }
serve_pid() { st pid; }
job_state() { launchctl print "$TARGET" 2> /dev/null | awk -F' = ' '$1 ~ /^\tstate$/ { print $2; exit }'; }
job_running() { [ "$(job_state)" = running ]; }
vol_dev() { mount | awk -v m="$VOL" '$3 == m { print $1; exit }'; }
vol_mounted() { [ -n "$(vol_dev)" ]; }
export_mounted() { mount | grep -q " on $EXPORT_MNT ("; }
image_attached() { out_within 30 hdiutil info | grep -q "$EXPORT_MNT/disk.img"; }
leftovers() {
  local l=""
  export_mounted && l="$l export mounted at $EXPORT_MNT;"
  image_attached && l="$l disk image attached;"
  [ -e "$SOCK" ] && l="$l socket $SOCK left;"
  vol_mounted && l="$l volume mounted at $VOL;"
  echo "$l"
}
# The served disk, from the status file: "/dev/disk5 mounted at ...".
status_dev() { st drive | grep -o '^/dev/disk[0-9]*'; }
# serving_pid_other_than PID: a serve other than PID is serving the drive.
# serving_other_than PID: a serve other than PID is serving. The status
# file is read once: a new serve rewrites it at any moment, and reading
# the state from the old one and the pid from the new one would pass.
serving_other_than() {
  local s state pid
  s=$(cat "$STATUS" 2> /dev/null)
  state=$(printf '%s\n' "$s" | sed -n 's/^state = //p' | head -1)
  pid=$(printf '%s\n' "$s" | sed -n 's/^pid = //p' | head -1)
  [ "$state" = serving ] && [ -n "$pid" ] && [ "$pid" != "$1" ]
}

nas_start() {
  "$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size "$NAS_SIZE" --block-size 4096 \
    --serial "$NAS_SERIAL" --iqn "$NAS_IQN" --chap-user nas --chap-secret-file "$DIR/nas-chap.txt" \
    > "$OUT/ram-target.log" 2>&1 &
  NAS_PID=$!
  wait_for 10 grep -q "serving a" "$OUT/ram-target.log"
}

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
  rm -f "$OUT"/manifest.part.*
  awk -v n="$VERIFY_THREADS" -v out="$OUT/manifest.part." '{ print > (out sprintf("%03d", (NR - 1) % n)) }' \
    "$OUT/manifest.txt"
}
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
remount() {
  # purge empties the file cache, the NFS client's copy of disk.img too.
  tmo 120 diskutil unmountDisk "$DEV" >> "$LOG" 2>&1 && purge && tmo 120 diskutil mountDisk "$DEV" >> "$LOG" 2>&1 &&
    wait_for 30 vol_mounted
}
# verify_dirs STEP DETAIL DIR...: a fresh mount, then every file of each DIR.
verify_dirs() {
  local step=$1 detail=$2 d ok=yes
  shift 2
  remount || log "remount failed"
  for d in "$@"; do verify "$VOL/$d" >> "$LOG" 2>&1 || ok=no; done
  if [ $ok = yes ]; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}

cleanup() {
  [ -n "$WATCHDOG" ] && kill "$WATCHDOG" 2> /dev/null
  [ -n "$HOLDER" ] && kill "$HOLDER" 2> /dev/null
  [ -n "$NAS_PID" ] && kill -CONT "$NAS_PID" 2> /dev/null
  if [ -f "$PLIST" ]; then
    log "uninstalling what is left of the service"
    tmo 180 "$BIN" service uninstall -c "$CONF" >> "$LOG" 2>&1 || {
      out_within 60 launchctl bootout "$TARGET" >> "$LOG"
      rm -f "$PLIST"
    }
  fi
  if image_attached || export_mounted; then
    log "removing what is left by force:$(leftovers)"
    [ -n "$DEV" ] && out_within 30 hdiutil detach -force "$DEV" >> "$LOG"
    out_within 30 umount -f "$EXPORT_MNT" >> "$LOG"
  fi
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  [ "$HAD_BIN" = no ] && rm -f "$INSTALLED_BIN"
  cp "$SVC_LOG" "$SVC_LOG.stderr" "$STATUS" "$OUT/" 2> /dev/null
  rm -rf "$DIR" "$OUT/src" "$OUT"/manifest.part.*
}
trap cleanup EXIT

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
log "nasdisk service end-to-end test: $BIN on macOS $(sw_vers -productVersion), $(uname -m)"
(
  sleep "${WATCHDOG_SECS:-1500}"
  diagnose "$OUT/watchdog.txt"
) &
WATCHDOG=$!

# Setup.
if [ -e "$PLIST" ] || [ -e "$DIR" ] || [ -e "$VOL" ] || export_mounted; then
  result FAIL setup "an earlier run left $PLIST, $DIR, $VOL or $EXPORT_MNT"
  exit 1
fi
mkdir -m 755 "$DIR"
printf 'e2e-svc-secret01\n' > "$DIR/nas-chap.txt"
chmod 600 "$DIR/nas-chap.txt"
if ! nas_start; then
  result FAIL setup "ram-target did not start"
  exit 1
fi
cat > "$CONF" << EOF
nas_serial = $NAS_SERIAL
nas_target = $NAS_IQN
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = $DIR/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.nasdisk.client:e2esvc
cache_path = $DIR/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
stats_interval = 10
EOF
chmod 644 "$CONF"
check setup "cache and volume created" sh -c "'$BIN' cache-create -c '$CONF' && '$BIN' image-format -c '$CONF' --yes-destroy-data --label $LABEL"
make_data

# install --start.
if out=$(tmo 300 "$BIN" service install -c "$CONF" --start 2>&1); then
  echo "$out" >> "$LOG"
  DEV=$(status_dev)
  if [ -n "$DEV" ] && job_running && [ -x "$INSTALLED_BIN" ]; then
    result PASS install "$(echo "$out" | tail -n 1)"
  else
    result FAIL install "dev '$DEV', job $(job_state), program $(ls -l "$INSTALLED_BIN" 2>&1)"
  fi
else
  result FAIL install "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
  exit 1
fi
check plist "launchd's own parser reads the daemon" plutil -lint "$PLIST"
check mkfs "APFS on $DEV" tmo 600 diskutil eraseDisk APFS "$VOLNAME" GPT "$DEV"
if ! wait_for 30 vol_mounted; then
  result FAIL mount "the new volume is not mounted at $VOL"
  exit 1
fi
mdutil -i off "$VOL" >> "$LOG" 2>&1
mkdir -p "$VOL/.fseventsd" && touch "$VOL/.fseventsd/no_log"

# crash: kill serve during a copy.
old=$(serve_pid)
(cp -R "$OUT/src" "$VOL/a" && sync) > "$OUT/copy-a.log" 2>&1 &
CP=$!
sleep 1
kill -9 "$old"
t0=$(now)
if wait_for 60 serving_other_than "$old"; then
  took=$(secs "$t0" "$(now)")
  if grep -q "took back $DEV" "$SVC_LOG"; then
    result PASS "crash restart" "launchd started serve again ($old -> $(serve_pid)) and it took $DEV back, $took s after the kill"
  else
    result FAIL "crash restart" "the new serve $(serve_pid) did not take $DEV back"
  fi
else
  result FAIL "crash restart" "no new serve 60 s after the kill; job $(job_state)"
fi
if wait_job "$CP" 900; then result PASS "crash copy" "the copy finished"; else
  result FAIL "crash copy" "$(tail -n 3 "$OUT/copy-a.log" | tr '\n' ' ')"
fi
verify_dirs "crash verify" "every file reads back intact" a

# stop while a program has a file open.
(
  exec 3< "$VOL/a/big-1.bin"
  exec sleep 600
) &
HOLDER=$!
sleep 1
pid=$(serve_pid)
if out=$(tmo 180 "$BIN" stop -c "$CONF" 2>&1); then
  result FAIL "stop busy" "stop succeeded: $out"
elif echo "$out" | grep -q "process $HOLDER (/bin/sleep)" && [ "$(serve_pid)" = "$pid" ] && job_running && vol_mounted; then
  result PASS "stop busy" "refused: $(echo "$out" | tail -n 1)"
else
  result FAIL "stop busy" "$out; job $(job_state); mounted: $(vol_dev)"
fi
kill "$HOLDER" 2> /dev/null
wait "$HOLDER" 2> /dev/null
HOLDER=

# restart in place during a copy.
old=$(serve_pid)
(cp -R "$OUT/src" "$VOL/b" && sync) > "$OUT/copy-b.log" 2>&1 &
CP=$!
sleep 1
if out=$(tmo 180 "$BIN" service restart -c "$CONF" 2>&1) && [ "$(serve_pid)" != "$old" ] && vol_mounted; then
  result PASS restart "$(echo "$out" | tail -n 1) (serve $old -> $(serve_pid))"
else
  result FAIL restart "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
  # Without a serve, all that follows would wait on the drive.
  exit 1
fi
if wait_job "$CP" 900; then result PASS "restart copy" "the copy finished"; else
  result FAIL "restart copy" "$(tail -n 3 "$OUT/copy-b.log" | tr '\n' ' ')"
fi
verify_dirs "restart verify" "every file reads back intact" b

# stop: the disk is ejected and launchd leaves the service stopped.
if out=$(tmo 180 "$BIN" stop -c "$CONF" 2>&1); then
  sleep 15
  left=$(leftovers)
  if [ -z "$left" ] && ! job_running; then
    result PASS stop "$out; the disk is ejected and launchd has not started serve again 15 s later"
  else
    result FAIL stop "left:$left job $(job_state)"
  fi
else
  result FAIL stop "$out"
fi

# start: serve attaches and mounts the disk again.
if out=$(tmo 300 "$BIN" service start -c "$CONF" 2>&1) && wait_for 30 vol_mounted; then
  DEV=$(status_dev)
  result PASS start "$(echo "$out" | tail -n 1); $(vol_dev) mounted at $VOL"
else
  result FAIL start "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
fi
if grep -q "warm start" "$SVC_LOG"; then result PASS "start warm" "$(grep -o 'warm start.*' "$SVC_LOG" | tail -n 1)"; else
  result FAIL "start warm" "not a warm start"
fi
verify_dirs "start verify" "every file reads back intact" a b

# shutdown: SIGTERM with a file open and writes not yet synced.
dd if=/dev/urandom of="$OUT/last.bin" bs=1m count=48 2> /dev/null
cp "$OUT/last.bin" "$VOL/last.bin"
(
  exec 3< "$VOL/a/big-2.bin"
  exec sleep 600
) &
HOLDER=$!
sleep 0.5
pid=$(serve_pid)
t0=$(now)
launchctl kill 15 "$TARGET" >> "$LOG" 2>&1
if wait_for 70 sh -c "! kill -0 $pid"; then
  took=$(secs "$t0" "$(now)")
  left=$(leftovers)
  if [ -z "$left" ] && grep -q "shutting down" "$SVC_LOG"; then
    result PASS shutdown "serve synced and ejected the disk with a file open in $took s: $(grep -E 'synced|ejected' "$SVC_LOG" | tail -n 2 | sed 's/^[^ ]* *[0-9.]* //' | tr '\n' ' ')"
  else
    result FAIL shutdown "after $took s, left:$left"
  fi
else
  result FAIL shutdown "serve $pid still runs 70 s after SIGTERM"
fi
kill "$HOLDER" 2> /dev/null
wait "$HOLDER" 2> /dev/null
HOLDER=
sleep 12
if job_running; then result FAIL "shutdown stays" "launchd started serve again"; else
  result PASS "shutdown stays" "launchd left the service stopped after its clean exit"
fi
tmo 300 "$BIN" service start -c "$CONF" >> "$LOG" 2>&1 && wait_for 30 vol_mounted
DEV=$(status_dev)
check "shutdown APFS check" "diskutil verifyVolume finds no problem" tmo 900 diskutil verifyVolume "$VOL"
if cmp -s "$OUT/last.bin" "$VOL/last.bin"; then result PASS "shutdown last file" "the file written just before reads back intact"; else
  result FAIL "shutdown last file" "the file written just before differs or is missing"
fi
verify_dirs "shutdown verify" "every file reads back intact" a b

# late NAS: the service waits for the NAS, then serves.
tmo 180 "$BIN" stop -c "$CONF" >> "$LOG" 2>&1
kill -STOP "$NAS_PID"
tmo 400 "$BIN" service start -c "$CONF" > "$OUT/late-start.log" 2>&1 &
START=$!
sleep "$LATE_SECS"
said=$(st state)
if job_running && [ "$said" = "waiting for the NAS volume" ] && kill -0 "$START" 2> /dev/null; then
  result PASS "late NAS wait" "after $LATE_SECS s the service still waits: $(grep 'waiting for the NAS volume:' "$SVC_LOG" | tail -n 1 | sed 's/.*INFO  //')"
else
  result FAIL "late NAS wait" "job $(job_state), state $said"
fi
kill -CONT "$NAS_PID"
if wait_job "$START" 300 && wait_for 60 vol_mounted; then
  DEV=$(status_dev)
  result PASS "late NAS serve" "$(tail -n 1 "$OUT/late-start.log")"
else
  result FAIL "late NAS serve" "$(tail -n 3 "$OUT/late-start.log" | tr '\n' ' ')"
fi
verify_dirs "late NAS verify" "every file reads back intact" a

# uninstall.
if out=$(tmo 300 "$BIN" service uninstall -c "$CONF" 2>&1); then
  left=$(leftovers)
  if [ -z "$left" ] && [ ! -e "$PLIST" ] && ! launchctl print "$TARGET" > /dev/null 2>&1; then
    result PASS uninstall "$(echo "$out" | tr '\n' ' ')"
  else
    result FAIL uninstall "left:$left plist $([ -e "$PLIST" ] && echo there || echo gone), job $(job_state)"
  fi
else
  result FAIL uninstall "$out"
fi
grep -h "totals:\|NFS requests" "$SVC_LOG" >> "$LOG" 2> /dev/null

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
log "passed $PASSED, failed $FAILED"
[ "$FAILED" = 0 ]
