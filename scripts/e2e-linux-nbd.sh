#!/usr/bin/env bash
# End-to-end test of nasdisk on Linux, through the kernel's NBD driver.
#
#   sudo scripts/e2e-linux-nbd.sh [path/to/nasdisk] [results dir]
#
# By default `nasdisk ram-target` stands in for the NAS (a RAM disk with
# 4 KiB blocks and CHAP, as a TrueNAS zvol). With NAS_SETTINGS=FILE the
# test runs against a real NAS volume instead: FILE holds the nas_* lines
# of a nasdisk configuration (nas_serial, nas_target, nas_portal,
# nas_chap_user, nas_chap_secret_file, nas_initiator_name), and
# WIPE_NAS_VOLUME=yes must confirm that the volume may be wiped. The
# script refuses a volume that holds anything but a blank disk or an
# earlier run of this test.
#
# serve logs in to the NAS with its built-in initiator and serves the disk
# as /dev/nbdN. On it the script puts ext4 and checks, in the order of the
# trials on real hardware:
#
#   A  serve killed during a copy: the next serve takes the device back,
#      the copy finishes, every file verifies
#   B  nasdisk stop while the drive is mounted: refused, serve keeps going
#   C  stop and warm start: every file verifies
#   F  the NAS away during a copy (OUTAGES: "pause" stops the RAM-disk
#      NAS, "block" drops this machine's packets to the NAS portal with an
#      iptables rule, removed afterwards): the copy finishes
#   D  detach, empty the cache, cold start: fsck is clean, every file
#      verifies (read from the NAS), and again from the SSD cache
#   H  speeds: the NAS read directly (bench-nas), reads through serve from
#      the NAS and from the SSD cache, a burst of direct writes
#
# Every check reads the files back with VERIFY_THREADS readers at once,
# on a fresh mount, so nothing comes from the page cache; the script never
# drops the machine's page cache as a whole.
#
# Sizes (environment): DATA_MIB of test data in BIG_MIB files plus
# SMALL_FILES small ones, CACHE_SIZE, LOG_SIZE, OUTAGE_SECS, BURST_MIB.
# Needs root, the nbd module, mkfs.ext4 and fsck.ext4 (e2fsprogs), and
# iptables for "block". Every step prints PASS or FAIL; results land in
# summary.md in the results directory.
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/nasdisk}")
OUT=$(mkdir -p "${2:-nbd-e2e-results}" && readlink -f "${2:-nbd-e2e-results}")
NAS_SETTINGS=${NAS_SETTINGS:-}
NAS_SIZE=${NAS_SIZE:-1537M}
DATA_MIB=${DATA_MIB:-384}
BIG_MIB=${BIG_MIB:-8}
SMALL_FILES=${SMALL_FILES:-500}
CACHE_SIZE=${CACHE_SIZE:-1536M}
LOG_SIZE=${LOG_SIZE:-256M}
OUTAGE_SECS=${OUTAGE_SECS:-20}
BURST_MIB=${BURST_MIB:-256}
KILL_AFTER=${KILL_AFTER:-1}
VERIFY_THREADS=${VERIFY_THREADS:-8}
LABEL=e2e-trial
NAME=e2e
MNT="$OUT/mnt"
CONF="$OUT/nasdisk.conf"
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PORT=${NAS_PORT:-3271}
NAS_IQN=iqn.2026-12.local.nasdisk:e2e-nas
NAS_SERIAL=NASDISKE2E0001
if [ -n "$NAS_SETTINGS" ]; then OUTAGES=${OUTAGES:-block}; else OUTAGES=${OUTAGES:-pause block}; fi

NAS_PID=
SERVE_PID=
SERVES=0
DEV=
PASSED=0
FAILED=0
BLOCK_RULE=
DATA_BYTES=0

mkdir -p "$MNT"
: > "$LOG"
{
  echo "# nasdisk end to end on $(uname -m), kernel $(uname -r)"
  echo
  echo "$("$BIN" --version 2>&1); NAS: $([ -n "$NAS_SETTINGS" ] && echo "a real NAS volume" || echo "ram-target")"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
mibps() { awk -v m="$1" -v a="$2" -v b="$3" 'BEGIN { printf "%.0f MiB/s", m / 1048576 / (b - a) }'; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    [ "$SERVES" -gt 0 ] && grep -vE 'INFO  last [0-9]+ s:' "$OUT/serve-$SERVES.log" | tail -n 15 | tee -a "$LOG"
  fi
}
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}
# wait_job PID SECONDS: the job's exit status, or 124 once SECONDS passed
# (the job is killed then).
wait_job() {
  local left=$(($2 * 10))
  while kill -0 "$1" 2> /dev/null; do
    if [ "$left" -le 0 ]; then
      kill -9 $(pgrep -P "$1") "$1" 2> /dev/null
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
  for _ in $(seq $(($2 * 10))); do
    kill -0 "$1" 2> /dev/null || return 0
    sleep 0.1
  done
  return 1
}

nas_start() {
  printf 'e2e-nas-secret01\n' > "$OUT/nas-chap.txt"
  "$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size "$NAS_SIZE" --block-size 4096 \
    --serial "$NAS_SERIAL" --iqn "$NAS_IQN" --chap-user nas --chap-secret-file "$OUT/nas-chap.txt" \
    > "$OUT/ram-target.log" 2>&1 &
  NAS_PID=$!
  for _ in $(seq 100); do
    grep -q "serving a" "$OUT/ram-target.log" && return 0
    sleep 0.1
  done
  return 1
}

# The NAS portal's address and port (one per line), from the configuration.
portal() {
  local p
  p=$(sed -n 's/^ *nas_portal *= *//p' "$CONF" | tr -d ' ')
  case "$p" in
    \[*\]:*) echo "${p%:*}" | tr -d '[]'; echo "${p##*:}" ;;
    \[*\]) echo "$p" | tr -d '[]'; echo 3260 ;;
    *:*) echo "${p%:*}"; echo "${p##*:}" ;;
    *) echo "$p"; echo 3260 ;;
  esac
}

# Drops this machine's packets to the NAS portal, or lets them through again.
block_nas() {
  local addr port
  { read -r addr; read -r port; } < <(portal)
  BLOCK_RULE="OUTPUT -p tcp -d $addr --dport $port -m comment --comment nasdisk-e2e -j DROP"
  # shellcheck disable=SC2086
  iptables -I $BLOCK_RULE
}
unblock_nas() {
  # shellcheck disable=SC2086
  [ -n "$BLOCK_RULE" ] && iptables -D $BLOCK_RULE && BLOCK_RULE=
}

# serve_start: starts serve and waits until it serves /dev/nbdN (in DEV).
serve_start() {
  SERVES=$((SERVES + 1))
  local out="$OUT/serve-$SERVES.log"
  "$BIN" serve -c "$CONF" > "$out" 2>&1 &
  SERVE_PID=$!
  for _ in $(seq 600); do
    DEV=$(sed -n 's/.*serving the disk as \(\/dev\/nbd[0-9]*\).*/\1/p' "$out" | head -1)
    if [ -n "$DEV" ]; then
      udevadm settle 2> /dev/null || sleep 0.5
      return 0
    fi
    kill -0 "$SERVE_PID" 2> /dev/null || break
    sleep 0.1
  done
  log "serve $SERVES did not start:"
  tail -n 20 "$out" | tee -a "$LOG"
  return 1
}

serve_log() { cat "$OUT/serve-$SERVES.log"; }

# The NBD devices this test's serve has attached (its backend names the
# drive), connected or waiting for serve to come back.
our_devices() {
  local b
  for b in /sys/block/nbd*/backend; do
    [ -r "$b" ] && grep -q "^nasdisk:$NAME:" "$b" 2> /dev/null && basename "$(dirname "$b")"
  done
}

# wait_released SECONDS: until no device of this test is attached (a
# device stays attached while a program such as udev has it open).
wait_released() {
  for _ in $(seq $(($1 * 10))); do
    [ -z "$(our_devices)" ] && return 0
    sleep 0.1
  done
  return 1
}

make_data() {
  local src="$OUT/src"
  rm -rf "$src"
  mkdir -p "$src/small"
  local n=$((DATA_MIB / BIG_MIB))
  for i in $(seq "$n"); do
    head -c $((BIG_MIB << 20)) /dev/urandom > "$src/big-$i.bin"
  done
  for i in $(seq "$SMALL_FILES"); do
    head -c $((RANDOM * 3 + 1)) /dev/urandom > "$src/small/f-$i.bin"
  done
  (cd "$src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
  DATA_BYTES=$(find "$src" -type f -printf '%s\n' | awk '{ s += $1 } END { print s + 0 }')
  rm -f "$OUT"/manifest.part.*
  split -n r/"$VERIFY_THREADS" -d -a 3 "$OUT/manifest.txt" "$OUT/manifest.part."
}

# verify DIR: every file of the manifest read back and hashed, by
# VERIFY_THREADS readers at once.
verify() {
  local part pids=() rc=0
  for part in "$OUT"/manifest.part.*; do
    [ -s "$part" ] || continue
    (cd "$1" && timeout -k 5 1800 sha256sum --quiet -c "$part") &
    pids+=($!)
  done
  for part in "${pids[@]}"; do wait "$part" || rc=1; done
  return $rc
}

# A fresh mount, so that what follows reads the drive, not the page cache.
remount() {
  timeout -k 5 300 umount "$MNT" && timeout -k 5 60 mount "$DEV" "$MNT"
}

# verify_timed STEP DETAIL DIR...: checks the files under each DIR and
# leaves the read rate in RATE.
RATE=
verify_timed() {
  local step=$1 detail=$2 t0 d ok=yes
  shift 2
  t0=$(now)
  for d in "$@"; do verify "$MNT/$d" >> "$LOG" 2>&1 || ok=no; done
  RATE=$(mibps $((DATA_BYTES * $#)) "$t0" "$(now)")
  if [ $ok = yes ]; then result PASS "$step" "$detail ($RATE)"; else result FAIL "$step" "$detail"; fi
}

dmesg_mark() { dmesg | wc -l; }
io_errors_since() { # I/O errors and file system complaints since mark $1
  dmesg | tail -n +"$(($1 + 1))" | grep -iE "(I/O error|EXT4-fs (error|warning)|Buffer I/O)" || true
}
kernel_note_since() { # what the kernel said about held and re-sent requests since mark $1
  local d
  d=$(dmesg | tail -n +"$(($1 + 1))")
  echo "kernel: $(echo "$d" | grep -c 'Possible stuck request') stuck-request notes, $(echo "$d" | grep -c 'reconnected socket') reconnects"
}

# copy_with_outage KIND NAME: copies the data to $MNT/NAME while the NAS is
# away for OUTAGE_SECS ("pause" or "block"), and checks the result.
copy_with_outage() {
  local kind=$1 name=$2 step="F $1" mark t0 cp errs
  mark=$(dmesg_mark)
  t0=$(now)
  (cp -r "$OUT/src" "$MNT/$name" && sync -f "$MNT/$name") > "$OUT/copy-$name.log" 2>&1 &
  cp=$!
  sleep 1
  if [ "$kind" = pause ]; then
    kill -STOP "$NAS_PID"
  elif ! block_nas; then
    result FAIL "$step" "cannot add the iptables rule"
  fi
  log "NAS away ($kind) for $OUTAGE_SECS s"
  sleep "$OUTAGE_SECS"
  if [ "$kind" = pause ]; then kill -CONT "$NAS_PID"; else unblock_nas; fi
  log "NAS back"
  if wait_job "$cp" 1800; then
    result PASS "$step copy" "finished in $(secs "$t0" "$(now)") s with the NAS away for $OUTAGE_SECS s"
  else
    result FAIL "$step copy" "cp or sync failed: $(tail -n 3 "$OUT/copy-$name.log" | tr '\n' ' ')"
  fi
  remount
  verify_timed "$step verify" "every file reads back intact" "$name"
  errs=$(io_errors_since "$mark")
  if [ -z "$errs" ]; then result PASS "$step kernel log" "no I/O errors; $(kernel_note_since "$mark")"; else
    result FAIL "$step kernel log" "$(echo "$errs" | head -3 | tr '\n' ' ')"
  fi
  serve_log | grep -E "NAS|logged in" | tail -n 8 >> "$LOG"
}

cleanup() {
  unblock_nas 2> /dev/null
  mountpoint -q "$MNT" && timeout -k 5 150 umount "$MNT"
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
    "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
    wait_gone "$SERVE_PID" 30
  fi
  # A device left waiting for a serve that was killed: one more serve takes
  # it back, and its stop lets it go.
  if [ -n "$(our_devices)" ] && [ -f "$OUT/cache.bin" ]; then
    log "devices still attached: $(our_devices | tr '\n' ' '); taking them back to let them go"
    serve_start && { "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"; }
    wait_gone "$SERVE_PID" 30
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
modprobe nbd 2> /dev/null || true
log "nasdisk end-to-end test: $BIN on $(uname -m), kernel $(uname -r)"
MARK0=$(dmesg_mark)

# Setup: the NAS (or its stand-in), the configuration, the cache and the
# volume.
if [ -n "$NAS_SETTINGS" ]; then
  if [ "${WIPE_NAS_VOLUME:-}" != yes ]; then
    echo "NAS_SETTINGS names a real NAS volume, which this test wipes: set WIPE_NAS_VOLUME=yes" >&2
    exit 2
  fi
  grep -E '^ *nas_' "$NAS_SETTINGS" > "$CONF"
else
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
EOF
fi
cat >> "$CONF" << EOF
cache_path = $OUT/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
frontend = nbd
stats_interval = 10
EOF
if [ -n "$(our_devices)" ]; then
  result FAIL setup "an earlier run's device is still attached: $(our_devices | tr '\n' ' ')"
  exit 1
fi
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
log "test data: $(du -sh "$OUT/src" | cut -f1) in $(wc -l < "$OUT/manifest.txt") files, made in $(secs "$t0" "$(now)") s"

if ! serve_start; then
  result FAIL attach "serve did not attach a device"
  exit 1
fi
result PASS attach "serving as $DEV"
check mkfs "ext4 on $DEV" timeout -k 5 600 mkfs.ext4 -q -F "$DEV"
check mount "mounted" timeout -k 5 60 mount "$DEV" "$MNT"
"$BIN" status -c "$CONF" >> "$LOG" 2>&1

# A: kill serve during a copy.
mark=$(dmesg_mark)
t0=$(now)
(cp -r "$OUT/src" "$MNT/a" && sync -f "$MNT/a") > "$OUT/copy-a.log" 2>&1 &
CP=$!
sleep "$KILL_AFTER"
kill -9 "$SERVE_PID"
wait "$SERVE_PID" 2> /dev/null
killed_at=$(now)
if serve_start && serve_log | grep -q "took back $DEV"; then
  result PASS "A re-attach" "serve $SERVES took back $DEV $(secs "$killed_at" "$(now)") s after the kill"
else
  result FAIL "A re-attach" "serve $SERVES did not take back the device"
fi
if wait_job "$CP" 1800; then
  result PASS "A copy" "finished in $(secs "$t0" "$(now)") s despite the kill"
else
  result FAIL "A copy" "cp or sync failed: $(tail -n 3 "$OUT/copy-a.log" | tr '\n' ' ')"
fi
remount
verify_timed "A verify" "every file reads back intact" a
errs=$(io_errors_since "$mark")
if [ -z "$errs" ]; then result PASS "A kernel log" "no I/O errors; $(kernel_note_since "$mark")"; else
  result FAIL "A kernel log" "$(echo "$errs" | head -3 | tr '\n' ' ')"
fi

# B: stop is refused while the drive is mounted.
if out=$("$BIN" stop -c "$CONF" 2>&1); then
  result FAIL "B stop while mounted" "stop succeeded: $out"
elif echo "$out" | grep -q "mounted at" && kill -0 "$SERVE_PID" 2> /dev/null; then
  result PASS "B stop while mounted" "refused: $(echo "$out" | tail -n 1)"
else
  result FAIL "B stop while mounted" "$out"
fi

# C: stop and warm start.
timeout -k 5 300 umount "$MNT"
udevadm settle 2> /dev/null
if out=$("$BIN" stop -c "$CONF" 2>&1) && wait_gone "$SERVE_PID" 30; then
  result PASS "C stop" "$out"
else
  result FAIL "C stop" "$out"
fi
if wait_released 10; then
  result PASS "C detached" "$DEV was let go"
else
  result FAIL "C detached" "$DEV is still attached 10 s after the stop"
fi
serve_start
warm=$(serve_log | grep -o "warm start: [0-9]* cached lines.*" | head -1)
if [ -n "$warm" ]; then result PASS "C warm start" "$warm"; else
  result FAIL "C warm start" "$(serve_log | grep -E 'cold start|warm start' | head -1)"
fi
timeout -k 5 60 mount "$DEV" "$MNT"
verify_timed "C verify" "every file reads back intact, from the SSD cache" a
warm_restart=$RATE

# F: the NAS away during a copy, each way asked for. The first copy stays
# for D.
n=0
for kind in $OUTAGES; do
  n=$((n + 1))
  copy_with_outage "$kind" "b$n"
  [ "$n" -gt 1 ] && rm -rf "$MNT/b$n"
done
[ -d "$MNT/b1" ] && mv "$MNT/b1" "$MNT/b"

# H: a burst of direct writes, which the write log takes first.
t0=$(now)
timeout -k 5 900 dd if=/dev/zero of="$MNT/burst" bs=4M count=$((BURST_MIB / 4)) oflag=direct status=none &&
  timeout -k 5 900 sync -f "$MNT/burst"
burst=$(mibps $((BURST_MIB << 20)) "$t0" "$(now)")
rm -f "$MNT/burst"

# D: detach, empty the cache, cold start.
timeout -k 5 300 umount "$MNT"
udevadm settle 2> /dev/null
t0=$(now)
if out=$(timeout -k 5 3600 "$BIN" detach -c "$CONF" 2>&1) && echo "$out" | grep -q "^Detached" &&
  wait_gone "$SERVE_PID" 30; then
  result PASS "D detach" "everything written back in $(secs "$t0" "$(now)") s"
else
  result FAIL "D detach" "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
fi
check "D discard" "cache emptied" "$BIN" cache-discard -c "$CONF" --yes
serve_start
if serve_log | grep -q "cold start"; then result PASS "D cold start" "$(serve_log | grep -o 'cold start.*' | head -1)"; else
  result FAIL "D cold start" "not a cold start"
fi
check "D fsck" "ext4 is clean" timeout -k 5 1800 fsck.ext4 -fn "$DEV"
timeout -k 5 60 mount "$DEV" "$MNT"
dirs=(a)
[ -d "$MNT/b" ] && dirs+=(b)
verify_timed "D verify cold" "every file reads back intact, from the NAS" "${dirs[@]}"
cold=$RATE
remount
verify_timed "D verify warm" "and again, from the SSD cache" "${dirs[@]}"
warm=$RATE
result PASS "H speeds" "reading and hashing every file, $VERIFY_THREADS at once: from the NAS $cold, from the SSD cache $warm (and $warm_restart after a restart); a $BURST_MIB MiB burst of direct writes $burst"
timeout -k 5 300 umount "$MNT"
udevadm settle 2> /dev/null
if out=$("$BIN" stop -c "$CONF" 2>&1) && wait_gone "$SERVE_PID" 30; then
  result PASS "end" "stopped: $out"
else
  result FAIL "end" "$out"
fi
grep -h "totals:" "$OUT"/serve-*.log >> "$LOG"
errs=$(io_errors_since "$MARK0")
if [ -n "$errs" ]; then
  log "kernel messages:"
  echo "$errs" | tail -n 20 | tee -a "$LOG"
fi

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
log "passed $PASSED, failed $FAILED"
[ "$FAILED" = 0 ]
