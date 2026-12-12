#!/usr/bin/env bash
# End-to-end test of nasdisk on Linux, through the kernel's NBD driver.
#
#   sudo scripts/e2e-linux-nbd.sh [path/to/nasdisk] [results dir]
#
# `nasdisk ram-target` stands in for the NAS (a RAM disk with 4 KiB blocks
# and CHAP, as a TrueNAS zvol); serve logs in to it with its built-in
# initiator and serves the disk as /dev/nbdN. On that disk the script puts
# ext4 and checks, in the order of the trials on real hardware:
#
#   A  serve killed during a copy: the next serve takes the device back,
#      the copy finishes, every file verifies
#   B  nasdisk stop while the drive is mounted: refused, serve keeps going
#   C  stop and warm start: every file verifies
#   F  the NAS stops answering for 20 s during a copy: the copy finishes
#   D  detach, empty the cache, cold start: fsck is clean, every file
#      verifies (read from the NAS), and again from the SSD cache
#   H  rough speeds (meaningless as absolutes: the NAS is a RAM disk on the
#      same machine)
#
# Needs root, the nbd module, mkfs.ext4 and fsck.ext4 (e2fsprogs). Uses
# about 2.5 GiB of memory and 2 GiB in the results directory. Every step
# prints PASS or FAIL; results land in summary.md there.
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/nasdisk}")
OUT=$(mkdir -p "${2:-nbd-e2e-results}" && readlink -f "${2:-nbd-e2e-results}")
NAS_SIZE=${NAS_SIZE:-1537M}
DATA_MIB=${DATA_MIB:-384}
PAUSE_SECS=${PAUSE_SECS:-20}
MNT="$OUT/mnt"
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

mkdir -p "$MNT"
: > "$LOG"
{
  echo "# nasdisk end to end on $(uname -m), kernel $(uname -r)"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
mibps() { awk -v m="$1" -v a="$2" -v b="$3" 'BEGIN { printf "%.0f MiB/s", m / (b - a) }'; }
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    [ "$SERVES" -gt 0 ] && grep -vE 'INFO  last [0-9]+ s:' "$OUT/serve-$SERVES.log" | tail -n 15 | tee -a "$LOG"
  fi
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
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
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

# serve_start: starts serve and waits until it serves /dev/nbdN (in DEV).
serve_start() {
  SERVES=$((SERVES + 1))
  local out="$OUT/serve-$SERVES.log"
  "$BIN" serve -c "$CONF" > "$out" 2>&1 &
  SERVE_PID=$!
  for _ in $(seq 300); do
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

# wait_gone PID SECONDS
wait_gone() {
  for _ in $(seq $(($2 * 10))); do
    kill -0 "$1" 2> /dev/null || return 0
    sleep 0.1
  done
  return 1
}

make_data() {
  local src="$OUT/src"
  rm -rf "$src"
  mkdir -p "$src/small"
  local n=$((DATA_MIB / 8))
  for i in $(seq "$n"); do
    head -c $((8 << 20)) /dev/urandom > "$src/big-$i.bin"
  done
  for i in $(seq 500); do
    head -c $((RANDOM * 3 + 1)) /dev/urandom > "$src/small/f-$i.bin"
  done
  (cd "$src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
}

verify() { # verify DIR: every file of the manifest, read back
  (cd "$1" && timeout -k 5 600 sha256sum --quiet -c "$OUT/manifest.txt")
}

drop_caches() { timeout -k 5 300 sync; echo 3 > /proc/sys/vm/drop_caches; }

io_errors_since() { # I/O errors and file system complaints since mark $1
  dmesg | tail -n +"$(($1 + 1))" | grep -iE "(I/O error|EXT4-fs (error|warning)|Buffer I/O)" || true
}
dmesg_mark() { dmesg | wc -l; }

cleanup() {
  mountpoint -q "$MNT" && timeout -k 5 150 umount "$MNT"
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
    "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"
  fi
  [ -n "$NAS_PID" ] && kill -CONT "$NAS_PID" 2> /dev/null
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rm -rf "$OUT/src" "$OUT/cache.bin"
}
trap cleanup EXIT

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
modprobe nbd 2> /dev/null || true
log "nasdisk end-to-end test: $BIN on $(uname -m), kernel $(uname -r)"
MARK0=$(dmesg_mark)

# Setup: the NAS stand-in, the configuration, the cache and the volume.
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
cache_size = 1536M
log_size = 256M
name = e2e
frontend = nbd
stats_interval = 5
EOF
check setup "cache and volume created" sh -c "'$BIN' cache-create -c '$CONF' && '$BIN' image-format -c '$CONF' --yes-destroy-data --label e2e"
make_data
log "test data: $(du -sh "$OUT/src" | cut -f1) in $(wc -l < "$OUT/manifest.txt") files"

if ! serve_start; then
  result FAIL attach "serve did not attach a device"
  exit 1
fi
result PASS attach "serving as $DEV"
check mkfs "ext4 on $DEV" timeout -k 5 300 mkfs.ext4 -q -F "$DEV"
check mount "mounted" timeout -k 5 60 mount "$DEV" "$MNT"
"$BIN" status -c "$CONF" >> "$LOG" 2>&1

# A: kill serve during a copy.
mark=$(dmesg_mark)
t0=$(now)
(cp -r "$OUT/src" "$MNT/a" && sync -f "$MNT/a") > "$OUT/copy-a.log" 2>&1 &
CP=$!
sleep 2
kill -9 "$SERVE_PID"
wait "$SERVE_PID" 2> /dev/null
killed_at=$(now)
if serve_start && serve_log | grep -q "took back $DEV"; then
  result PASS "A re-attach" "serve $SERVES took back $DEV $(secs "$killed_at" "$(now)") s after the kill"
else
  result FAIL "A re-attach" "serve $SERVES did not take back the device"
fi
if wait_job "$CP" 600; then
  result PASS "A copy" "finished in $(secs "$t0" "$(now)") s despite the kill"
else
  result FAIL "A copy" "cp or sync failed: $(tail -n 3 "$OUT/copy-a.log" | tr '\n' ' ')"
fi
check "A verify" "every file reads back intact" verify "$MNT/a"
errs=$(io_errors_since "$mark")
if [ -z "$errs" ]; then result PASS "A kernel log" "no I/O errors"; else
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
if [ -e "$DEV" ] && [ "$(cat "/sys/block/${DEV#/dev/}/size" 2> /dev/null)" != 0 ]; then
  result FAIL "C detached" "$DEV still has a size after the stop"
else
  result PASS "C detached" "$DEV was detached"
fi
serve_start
warm=$(serve_log | grep -o "warm start: [0-9]* cached lines" | head -1)
if [ -n "$warm" ]; then result PASS "C warm start" "$warm"; else
  result FAIL "C warm start" "$(serve_log | grep -E 'cold start|warm start' | head -1)"
fi
timeout -k 5 60 mount "$DEV" "$MNT"
drop_caches
t0=$(now)
check "C verify" "every file reads back intact" verify "$MNT/a"
warm_read=$(mibps "$DATA_MIB" "$t0" "$(now)")

# F: the NAS stops answering during a copy.
mark=$(dmesg_mark)
t0=$(now)
(cp -r "$OUT/src" "$MNT/b" && sync -f "$MNT/b") > "$OUT/copy-b.log" 2>&1 &
CP=$!
sleep 1
kill -STOP "$NAS_PID"
log "NAS paused for $PAUSE_SECS s"
sleep "$PAUSE_SECS"
kill -CONT "$NAS_PID"
log "NAS resumed"
if wait_job "$CP" 600; then
  result PASS "F copy" "finished in $(secs "$t0" "$(now)") s with the NAS away for $PAUSE_SECS s"
else
  result FAIL "F copy" "cp or sync failed: $(tail -n 3 "$OUT/copy-b.log" | tr '\n' ' ')"
fi
check "F verify" "every file reads back intact" verify "$MNT/b"
errs=$(io_errors_since "$mark")
if [ -z "$errs" ]; then result PASS "F kernel log" "no I/O errors"; else
  result FAIL "F kernel log" "$(echo "$errs" | head -3 | tr '\n' ' ')"
fi
serve_log | grep -E "NAS|logged in" | tail -n 8 >> "$LOG"

# H: write speed into the write log, for the record.
t0=$(now)
timeout -k 5 600 dd if=/dev/zero of="$MNT/big" bs=4M count=64 oflag=direct status=none && timeout -k 5 300 sync -f "$MNT/big"
write_speed=$(mibps 256 "$t0" "$(now)")
rm -f "$MNT/big"

# D: detach, empty the cache, cold start.
timeout -k 5 300 umount "$MNT"
udevadm settle 2> /dev/null
t0=$(now)
if out=$(timeout -k 5 900 "$BIN" detach -c "$CONF" 2>&1) && echo "$out" | grep -q "^Detached" && wait_gone "$SERVE_PID" 30; then
  result PASS "D detach" "everything written back in $(secs "$t0" "$(now)") s"
else
  result FAIL "D detach" "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
fi
check "D discard" "cache emptied" "$BIN" cache-discard -c "$CONF" --yes
serve_start
if serve_log | grep -q "cold start"; then result PASS "D cold start" "$(serve_log | grep -o 'cold start.*' | head -1)"; else
  result FAIL "D cold start" "not a cold start"
fi
check "D fsck" "ext4 is clean" timeout -k 5 600 fsck.ext4 -fn "$DEV"
timeout -k 5 60 mount "$DEV" "$MNT"
drop_caches
t0=$(now)
check "D verify cold" "every file reads back intact from the NAS" sh -c "verify() { cd \"\$1\" && timeout -k 5 600 sha256sum --quiet -c '$OUT/manifest.txt'; }; verify '$MNT/a' && verify '$MNT/b'"
cold_read=$(mibps $((DATA_MIB * 2)) "$t0" "$(now)")
drop_caches
t0=$(now)
check "D verify warm" "and again from the SSD cache" sh -c "verify() { cd \"\$1\" && timeout -k 5 600 sha256sum --quiet -c '$OUT/manifest.txt'; }; verify '$MNT/a' && verify '$MNT/b'"
warm_read2=$(mibps $((DATA_MIB * 2)) "$t0" "$(now)")
result PASS "H speeds" "reads through sha256sum: cold $cold_read, warm $warm_read2 (and $warm_read after a restart); direct writes $write_speed"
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
