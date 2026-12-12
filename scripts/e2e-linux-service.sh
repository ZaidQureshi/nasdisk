#!/usr/bin/env bash
# End-to-end test of the Linux service (systemd):
#
#   sudo scripts/e2e-linux-service.sh [path/to/nasdisk] [results dir]
#
# By default `nasdisk ram-target` stands in for the NAS. With
# NAS_SETTINGS=FILE the test runs against a real NAS volume instead: FILE
# holds the nas_* lines of a nasdisk configuration, as for
# e2e-linux-nbd.sh, and WIPE_NAS_VOLUME=yes must confirm that the volume
# may be wiped. The script refuses a volume that holds anything but a
# blank disk or an earlier run of these tests.
#
# It installs nasdisk-e2esvc.service with a mount unit, a udev rule and
# /usr/local/bin/nasdisk, and removes them all at the end; it refuses to
# run on a machine where nasdisk is installed already. It checks:
#
#   install   the unit starts, serves /dev/nasdisk/e2esvc, and mounts it
#   refusals  a plain systemctl stop is refused; nasdisk stop is refused
#             while the drive is mounted
#   crash     serve killed during a copy: systemd starts it again, it takes
#             the device back, the copy finishes, every file verifies
#   restart   nasdisk service restart during a copy: the same, in place
#   watchdog  serve frozen: systemd's watchdog ends it and starts it again
#   shutdown  SIGTERM, as at shutdown, with a file open on the drive: serve
#             syncs the file system and detaches anyway; what was written
#             before verifies afterwards
#   late NAS  the drive and its mount start while the NAS is away for
#             longer than systemd waits for a device by default (90 s), as
#             at a boot without the NAS (an iptables rule drops this
#             machine's packets to the NAS portal, and is removed after):
#             both wait, and the drive mounts once the NAS answers
#   low memory  with swap off and all but about 2 GiB of memory held by
#             another program, 768 MiB are written to the drive and synced:
#             the kernel writes its dirty pages through serve while it is
#             short of memory, and nothing hangs. Only with STRESS_TEST=yes,
#             the default with the ram-target alone: it would squeeze
#             whatever else the machine runs.
#   detach    nasdisk detach writes everything back and the unit ends
#             cleanly; uninstall removes everything
#
# Needs root, the nbd module, e2fsprogs and iptables. Results land in
# summary.md; OWNER=uid:gid hands the results dir to that user at the end.
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/nasdisk}")
OUT=$(mkdir -p "${2:-svc-e2e-results}" && readlink -f "${2:-svc-e2e-results}")
NAS_SETTINGS=${NAS_SETTINGS:-}
WATCHDOG_TEST=${WATCHDOG_TEST:-yes}
LATE_NAS_SECS=${LATE_NAS_SECS:-100}
if [ -n "$NAS_SETTINGS" ]; then STRESS_TEST=${STRESS_TEST:-no}; else STRESS_TEST=${STRESS_TEST:-yes}; fi
CACHE_SIZE=${CACHE_SIZE:-1536M}
LOG_SIZE=${LOG_SIZE:-256M}
OWNER=${OWNER:-}
LABEL=e2e-trial
NAME=e2esvc
CONF=/etc/nasdisk/$NAME.conf
SECRET=/etc/nasdisk/$NAME-nas-chap.txt
STATE=/var/lib/nasdisk-e2e
# Not under /mnt: GitHub's runners list a disk for /mnt in fstab that
# some of them lack, and a mount below it needs that mount.
MNT=/srv/nasdisk-e2e
UNIT=nasdisk-$NAME.service
MOUNT_UNIT=$(systemd-escape --path --suffix=mount "$MNT")
DEV=/dev/nasdisk/$NAME
DEV_UNIT=$(systemd-escape --path --suffix=device "$DEV")
DROPIN_DIR=/etc/systemd/system/$DEV_UNIT.d
NAS_PORT=3272
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
NAS_PID=
NAS_BLOCKED=
NBD_LOADED=
PASSED=0
FAILED=0
T0=$(date '+%Y-%m-%d %H:%M:%S')

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
if [ -n "$NAS_SETTINGS" ]; then
  NAS_SETTINGS=$(readlink -f "$NAS_SETTINGS")
  if [ "${WIPE_NAS_VOLUME:-}" != yes ]; then
    echo "NAS_SETTINGS names a real NAS volume, which this test wipes: set WIPE_NAS_VOLUME=yes" >&2
    exit 2
  fi
fi
# The test installs nasdisk and removes it at the end: not where it is
# installed for real.
if [ -e /usr/local/bin/nasdisk ] || compgen -G "/etc/systemd/system/nasdisk-*.service" > /dev/null; then
  echo "nasdisk is installed on this machine already (/usr/local/bin/nasdisk or a nasdisk-*.service); this test" \
    "would replace it" >&2
  exit 2
fi

: > "$LOG"
touch "$OUT/.started"
{
  echo "# nasdisk service end to end on $(uname -m), kernel $(uname -r), $(systemctl --version | head -1)"
  echo
  echo "$("$BIN" --version 2>&1); NAS: $([ -n "$NAS_SETTINGS" ] && echo "a real NAS volume" || echo "ram-target")"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
# What systemd and udev make of the units and the device, after a failure.
diagnose() {
  echo "== systemd and udev"
  systemctl status "$UNIT" "$MOUNT_UNIT" "$DEV_UNIT" --no-pager -l -n 0
  systemctl show "$DEV_UNIT" -p LoadState -p ActiveState -p SubState -p JobRunningTimeoutUSec -p DropInPaths -p SysFSPath
  systemctl show "$MOUNT_UNIT" -p Requires -p BindsTo -p After -p RequiresMountsFor
  systemctl list-dependencies "$MOUNT_UNIT" --no-pager
  systemctl list-jobs --no-pager
  systemctl --failed --no-pager
  grep -v '^#' /etc/fstab
  findmnt --target "$MNT"
  for d in /sys/block/nbd*; do
    [ -e "$d/pid" ] && { echo "-- $d: pid $(cat "$d/pid"), backend $(cat "$d/backend" 2> /dev/null)"; udevadm info --query=property "/dev/${d##*/}" | grep -E 'DEVLINKS|SYSTEMD|TAGS|ID_FS_TYPE'; }
  done
  journalctl --since "$T0" --no-pager -o short-precise _PID=1 | grep -E 'nasdisk|nbd|\.mount|\.device' | tail -n 40
}
result() { # result PASS|FAIL step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  if [ "$1" = PASS ]; then PASSED=$((PASSED + 1)); else
    FAILED=$((FAILED + 1))
    journalctl -u "$UNIT" --since "$T0" --no-pager -o cat | grep -vE 'INFO  last [0-9]+ s:' | tail -n 15 | tee -a "$LOG"
    diagnose 2>&1 | tee -a "$LOG"
  fi
}
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}
main_pid() { systemctl show -p MainPID --value "$UNIT"; }
# wait_for SECONDS command...: until the command succeeds.
wait_for() {
  local n=$(($1 * 10))
  shift
  for _ in $(seq "$n"); do
    "$@" > /dev/null 2>&1 && return 0
    sleep 0.1
  done
  return 1
}
# A new serve process (not $1) runs and systemd calls the unit active.
new_serve() { local p; p=$(main_pid); [ "$p" != 0 ] && [ "$p" != "$1" ] && [ "$(systemctl is-active "$UNIT")" = active ]; }
journal_has() { journalctl -u "$UNIT" --since "$1" --no-pager -o cat | grep -q "$2"; }

make_data() {
  rm -rf "$OUT/src"
  mkdir -p "$OUT/src/small"
  for i in $(seq 24); do head -c $((8 << 20)) /dev/urandom > "$OUT/src/big-$i.bin"; done
  for i in $(seq 300); do head -c $((RANDOM * 3 + 1)) /dev/urandom > "$OUT/src/small/f-$i.bin"; done
  (cd "$OUT/src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
}
verify() { (cd "$1" && timeout -k 5 900 sha256sum --quiet -c "$OUT/manifest.txt"); }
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
# The NAS goes away, or comes back: this machine's packets to its portal
# are dropped.
nas_rule() {
  local addr port
  { read -r addr; read -r port; } < <(portal)
  iptables "$1" OUTPUT -p tcp -d "$addr" --dport "$port" -j DROP -m comment --comment nasdisk-e2esvc
}
# A fresh mount, so that the reads reach the drive.
remount() { systemctl restart "$MOUNT_UNIT" && wait_for 30 mountpoint -q "$MNT"; }
# copy_during NAME ACTION...: copies the data to $MNT/NAME while ACTION
# runs; the copy's exit status.
copy_during() {
  local name=$1 cp
  shift
  (cp -r "$OUT/src" "$MNT/$name" && sync -f "$MNT/$name") > "$OUT/copy-$name.log" 2>&1 &
  cp=$!
  sleep 1
  "$@"
  wait "$cp"
}

cleanup() {
  [ -n "${HOLDER:-}" ] && kill "$HOLDER" 2> /dev/null
  [ -n "${HOG:-}" ] && kill "$HOG" 2> /dev/null && swapon -a 2> /dev/null
  [ -n "$NAS_BLOCKED" ] && nas_rule -D
  if [ -f "/etc/systemd/system/$UNIT" ]; then
    systemctl stop "$MOUNT_UNIT" 2> /dev/null || umount -l "$MNT" 2> /dev/null
    "$BIN" service uninstall -c "$CONF" >> "$LOG" 2>&1 || {
      systemctl kill -s KILL "$UNIT" 2> /dev/null
      rm -f "/etc/systemd/system/$UNIT" "/etc/systemd/system/$MOUNT_UNIT" "/etc/udev/rules.d/61-nasdisk-$NAME.rules"
      rm -rf "$DROPIN_DIR"
      systemctl daemon-reload
    }
  fi
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null && rm -f "$OUT/nas-chap.txt"
  rm -rf "$STATE" "$OUT/src" /usr/local/bin/nasdisk "/etc/nasdisk/$NAME".* "$SECRET"
  rmdir "$MNT" /etc/nasdisk 2> /dev/null
  # Core dumps of the serve the watchdog step ended, if the system keeps
  # them there.
  find /var/lib/apport/coredump /var/lib/systemd/coredump /var/crash -maxdepth 1 -type f -name '*nasdisk*' \
    -newer "$OUT/.started" -print -delete 2> /dev/null | sed 's/^/removed core dump /' >> "$LOG"
  if [ -n "$NBD_LOADED" ]; then sleep 1 && rmmod nbd 2> /dev/null && log "unloaded the nbd module"; fi
  journalctl -u "$UNIT" -u "$MOUNT_UNIT" -u "$DEV_UNIT" --since "$T0" --no-pager > "$OUT/journal.txt" 2>&1
  rm -f "$OUT/.started"
  [ -n "$OWNER" ] && chown -R "$OWNER" "$OUT"
}
trap cleanup EXIT

if [ ! -d /sys/module/nbd ]; then modprobe nbd 2> /dev/null && NBD_LOADED=yes; fi

# The NAS (or the ram-target), the configuration, the cache and the volume.
mkdir -p /etc/nasdisk "$STATE"
chmod 755 /etc/nasdisk
if [ -z "$NAS_SETTINGS" ]; then
  # The ram-target, and settings for it as a real NAS would have them.
  (umask 077 && printf 'e2e-nas-secret02\n' > "$OUT/nas-chap.txt")
  "$BIN" ram-target --listen "127.0.0.1:$NAS_PORT" --size 1537M --block-size 4096 --serial NASDISKSVC0001 \
    --iqn iqn.2026-12.local.nasdisk:svc-nas --chap-user nas --chap-secret-file "$OUT/nas-chap.txt" \
    > "$OUT/ram-target.log" 2>&1 &
  NAS_PID=$!
  wait_for 10 grep -q "serving a" "$OUT/ram-target.log" || { result FAIL setup "ram-target did not start"; exit 1; }
  NAS_SETTINGS=$OUT/nas-settings.conf
  cat > "$NAS_SETTINGS" << EOF
nas_serial = NASDISKSVC0001
nas_target = iqn.2026-12.local.nasdisk:svc-nas
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = $OUT/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.nasdisk.client:svc
EOF
fi
# The service's configuration, with a copy of the CHAP secret beside it:
# the service runs as root, so only root may change either.
grep -E '^ *nas_' "$NAS_SETTINGS" | grep -vE '^ *nas_chap_secret_file *=' > "$CONF"
secret=$(sed -n 's/^ *nas_chap_secret_file *= *//p' "$NAS_SETTINGS" | sed 's/ *$//')
if [ -n "$secret" ]; then
  if ! (umask 077 && cat "$secret" > "$SECRET"); then
    result FAIL setup "cannot read the CHAP secret file $secret"
    exit 1
  fi
  echo "nas_chap_secret_file = $SECRET" >> "$CONF"
fi
cat >> "$CONF" << EOF
cache_path = $STATE/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
stats_interval = 10
EOF
chmod 644 "$CONF"
info=$("$BIN" image-info -c "$CONF" 2>&1)
rc=$?
echo "$info" >> "$LOG"
if [ $rc != 0 ] || ! echo "$info" | grep -qE "^(blank \(not formatted\)|label: *\"$LABEL\")"; then
  result FAIL setup "refusing to wipe the NAS volume: it is neither blank nor an earlier run of these tests"
  exit 1
fi
check setup "cache and volume created" sh -c "'$BIN' cache-create -c '$CONF' && '$BIN' image-format -c '$CONF' --yes-destroy-data --label $LABEL"
make_data

# install: the unit starts and serves /dev/nasdisk/NAME, then mounts it.
if out=$("$BIN" service install -c "$CONF" --start 2>&1) && [ "$(systemctl is-active "$UNIT")" = active ] &&
  wait_for 10 test -b "$DEV"; then
  result PASS "install" "$(echo "$out" | tail -n 1) $DEV -> $(readlink -f "$DEV")"
else
  result FAIL "install" "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
  exit 1
fi
echo "$out" >> "$LOG"
check mkfs "ext4 on $DEV" timeout -k 5 300 mkfs.ext4 -q -F "$DEV"
if out=$("$BIN" service install -c "$CONF" --mount "$MNT" 2>&1) && mountpoint -q "$MNT"; then
  result PASS "mount" "$MOUNT_UNIT mounted $DEV at $MNT"
else
  result FAIL "mount" "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
  exit 1
fi
echo "$out" >> "$LOG"
t=$(systemctl show -p JobRunningTimeoutUSec --value "$DEV_UNIT")
if [ "$t" = infinity ]; then result PASS "device wait" "$DEV_UNIT: JobRunningTimeoutUSec=$t"; else
  result FAIL "device wait" "$DEV_UNIT: JobRunningTimeoutUSec=$t, not infinity"
fi
"$BIN" status -c "$CONF" >> "$LOG" 2>&1
systemctl status "$UNIT" --no-pager >> "$LOG" 2>&1

# refusals
if out=$(systemctl stop "$UNIT" 2>&1); then
  result FAIL "systemctl stop" "was not refused"
elif [ "$(systemctl is-active "$UNIT")" = active ]; then
  result PASS "systemctl stop" "refused: $(echo "$out" | head -n 1)"
else
  result FAIL "systemctl stop" "$out"
fi
if out=$("$BIN" stop -c "$CONF" 2>&1); then
  result FAIL "stop while mounted" "stop succeeded"
elif echo "$out" | grep -q "mounted at $MNT" && [ "$(systemctl is-active "$UNIT")" = active ]; then
  result PASS "stop while mounted" "refused: $(echo "$out" | tail -n 1)"
else
  result FAIL "stop while mounted" "$out"
fi

# crash: kill -9 during a copy; systemd starts serve again.
crash() {
  local old t
  old=$(main_pid)
  t=$(date '+%Y-%m-%d %H:%M:%S')
  kill -9 "$old"
  if wait_for 30 new_serve "$old" && journal_has "$t" "took back"; then
    result PASS "crash restart" "systemd started serve again (pid $old -> $(main_pid)); it took the device back"
  else
    result FAIL "crash restart" "no new serve took the device back"
  fi
}
if copy_during a crash; then result PASS "crash copy" "the copy finished"; else
  result FAIL "crash copy" "$(tail -n 2 "$OUT/copy-a.log" | tr '\n' ' ')"
fi
remount
check "crash verify" "every file reads back intact" verify "$MNT/a"

# restart in place during a copy.
restart_in_place() {
  local old
  old=$(main_pid)
  if out=$("$BIN" service restart -c "$CONF" 2>&1) && new_serve "$old"; then
    result PASS "restart" "$(echo "$out" | tail -n 1)"
  else
    result FAIL "restart" "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
  fi
}
if copy_during b restart_in_place; then result PASS "restart copy" "the copy finished"; else
  result FAIL "restart copy" "$(tail -n 2 "$OUT/copy-b.log" | tr '\n' ' ')"
fi
remount
check "restart verify" "every file reads back intact" verify "$MNT/b"

# watchdog: a frozen serve is ended and started again.
if [ "$WATCHDOG_TEST" = yes ]; then
  old=$(main_pid)
  t=$(date '+%Y-%m-%d %H:%M:%S')
  kill -STOP "$old"
  # WatchdogSec, then SIGABRT, which a stopped process does not take, then
  # SIGKILL after TimeoutStopSec: about 120 s.
  log "serve $old frozen; waiting for the watchdog"
  if wait_for 200 new_serve "$old" && journal_has "$t" "took back"; then
    result PASS "watchdog" "systemd ended the frozen serve $old and started $(main_pid), which took the device back"
  else
    result FAIL "watchdog" "no new serve within 200 s"
    kill -CONT "$old" 2> /dev/null
  fi
  remount
  check "watchdog verify" "every file reads back intact" verify "$MNT/a"
fi

# shutdown: SIGTERM with a file open on the drive.
mkdir -p "$MNT/c" && cp -r "$OUT/src/." "$MNT/c/" && sync -f "$MNT/c"
sleep 1000 > "$MNT/held" &
HOLDER=$!
t=$(date '+%Y-%m-%d %H:%M:%S')
kill -TERM "$(main_pid)"
if wait_for 60 sh -c "[ \"\$(systemctl is-active $UNIT)\" != active ] && [ \"\$(systemctl is-active $UNIT)\" != deactivating ]" &&
  journal_has "$t" "syncing, then detaching it anyway" && journal_has "$t" "detached /dev/nbd"; then
  result PASS "shutdown in use" "serve synced $MNT and detached the drive with a file open; unit $(systemctl is-active "$UNIT")"
else
  result FAIL "shutdown in use" "unit $(systemctl is-active "$UNIT")"
fi
kill "$HOLDER" 2> /dev/null
wait "$HOLDER" 2> /dev/null
HOLDER=
systemctl stop "$MOUNT_UNIT" 2> /dev/null || umount -l "$MNT"
# The service alone first, so that the file system is checked before it
# is mounted again.
systemctl start "$UNIT"
if wait_for 60 test -b "$DEV" && [ "$(systemctl is-active "$UNIT")" = active ]; then
  timeout -k 5 300 fsck.ext4 -fy "$DEV" >> "$LOG" 2>&1
  rc=$?
  if [ $rc -le 1 ]; then result PASS "shutdown fsck" "fsck exit $rc (0 clean, 1 fixed)"; else
    result FAIL "shutdown fsck" "fsck exit $rc"
  fi
else
  result FAIL "shutdown restart" "the unit did not start again"
fi
systemctl start "$MOUNT_UNIT" && wait_for 30 mountpoint -q "$MNT"
check "shutdown verify" "a, b and c read back intact" sh -c "cd '$MNT/a' && sha256sum --quiet -c '$OUT/manifest.txt' && cd '$MNT/b' && sha256sum --quiet -c '$OUT/manifest.txt' && cd '$MNT/c' && sha256sum --quiet -c '$OUT/manifest.txt'"

# late NAS: start the mount (it wants the service) with the NAS away for
# longer than systemd waits for a device by default, as at a boot without
# the NAS. Nothing may fail meanwhile; the drive mounts once it answers.
systemctl stop "$MOUNT_UNIT"
"$BIN" stop -c "$CONF" >> "$LOG" 2>&1
nas_rule -I && NAS_BLOCKED=yes
systemctl start --no-block "$MOUNT_UNIT"
log "the NAS is away; waiting $LATE_NAS_SECS s"
sleep "$LATE_NAS_SECS"
jobs=$(systemctl list-jobs --no-legend 2>&1)
echo "$jobs" >> "$LOG"
if systemctl is-failed -q "$MOUNT_UNIT" "$UNIT" || ! echo "$jobs" | grep -qF "$MOUNT_UNIT"; then
  result FAIL "late NAS wait" "after $LATE_NAS_SECS s: mount $(systemctl is-active "$MOUNT_UNIT"), unit $(systemctl is-active "$UNIT"); jobs: $(echo "$jobs" | tr '\n' ' ')"
else
  result PASS "late NAS wait" "after $LATE_NAS_SECS s the mount still waits; the unit says: $(systemctl show -p StatusText --value "$UNIT")"
fi
nas_rule -D && NAS_BLOCKED=
if wait_for 90 mountpoint -q "$MNT" && [ "$(systemctl is-active "$UNIT")" = active ]; then
  result PASS "late NAS mount" "$MOUNT_UNIT mounted the drive once the NAS answered"
else
  result FAIL "late NAS mount" "mount $(systemctl is-active "$MOUNT_UNIT"), unit $(systemctl is-active "$UNIT")"
fi
check "late NAS verify" "c reads back intact" verify "$MNT/c"

# low memory: the kernel must write its dirty pages to the drive through
# serve while it is short of memory itself. Swap off, so that the memory
# held stays held.
if [ "$STRESS_TEST" = yes ]; then
  rm -rf "$MNT/a" "$MNT/b"
  swapoff -a
  # About 2 GiB stay available: with less, a hosted runner's own agent
  # stalls and the runner is shut down (seen once on ARM). The hog is the
  # first thing the kernel kills if memory does run out.
  hog_mib=$(($(awk '/MemAvailable/ { print int($2 / 1024) }' /proc/meminfo) - 2048))
  python3 -c "
import mmap, sys, time
open('/proc/self/oom_score_adj', 'w').write('1000')
n = $hog_mib << 20
m = mmap.mmap(-1, n)
for i in range(0, n, 4096):
    m[i] = 1
print('held', flush=True)
time.sleep(1200)
" > "$OUT/hog.log" 2>&1 &
  HOG=$!
  old=$(main_pid)
  t=$(date '+%Y-%m-%d %H:%M:%S')
  if wait_for 180 grep -q held "$OUT/hog.log"; then
    log "$hog_mib MiB held; $(awk '/MemAvailable/ { print int($2 / 1024) }' /proc/meminfo) MiB still available"
    t0=$(date +%s)
    if timeout -k 5 600 sh -c "head -c $((768 << 20)) /dev/urandom | tee '$MNT/stress.bin' | sha256sum > '$OUT/stress.sha' && sync -f '$MNT/stress.bin'"; then
      result PASS "low memory" "768 MiB written and synced in $(($(date +%s) - t0)) s with $hog_mib MiB held and swap off"
    else
      result FAIL "low memory" "the write or sync failed or took over 600 s"
    fi
  else
    result FAIL "low memory" "the memory hog did not start: $(tail -n 2 "$OUT/hog.log" | tr '\n' ' ')"
  fi
  kill "$HOG" 2> /dev/null
  wait "$HOG" 2> /dev/null
  HOG=
  swapon -a
  if [ "$(main_pid)" = "$old" ] && ! journal_has "$t" "Main process exited" &&
    ! dmesg | grep -qE "blocked for more than|Out of memory: Killed process [0-9]+ \(nasdisk\)"; then
    result PASS "low memory serve" "serve $old kept running; no hung task, no OOM kill of serve"
  else
    result FAIL "low memory serve" "serve $old -> $(main_pid); $(dmesg | grep -E 'blocked for more than|Out of memory' | tail -n 2 | tr '\n' ' ')"
  fi
  remount
  check "low memory verify" "the 768 MiB read back intact" sh -c "[ \"\$(sha256sum < '$MNT/stress.bin')\" = \"\$(cat '$OUT/stress.sha')\" ]"
  rm -f "$MNT/stress.bin"
fi

# detach, then uninstall.
systemctl stop "$MOUNT_UNIT"
if out=$("$BIN" detach -c "$CONF" 2>&1) && echo "$out" | grep -q "^Detached" &&
  wait_for 30 sh -c "[ \"\$(systemctl is-active $UNIT)\" = inactive ]"; then
  result PASS "detach" "$(echo "$out" | tail -n 1); unit inactive, not failed"
else
  result FAIL "detach" "$(echo "$out" | tail -n 2 | tr '\n' ' '); unit $(systemctl is-active "$UNIT")"
fi
if out=$("$BIN" service uninstall -c "$CONF" 2>&1) && [ ! -e "/etc/systemd/system/$UNIT" ] &&
  [ ! -e "/etc/systemd/system/$MOUNT_UNIT" ] && [ ! -e "/etc/udev/rules.d/61-nasdisk-$NAME.rules" ] &&
  [ ! -e "$DROPIN_DIR" ]; then
  result PASS "uninstall" "$(echo "$out" | tail -n 1)"
else
  result FAIL "uninstall" "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
fi

dmesg | grep -iE "nbd|EXT4-fs (error|warning)|I/O error" | tail -n 30 >> "$LOG"
echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED." >> "$SUMMARY"
log "passed $PASSED, failed $FAILED"
[ "$FAILED" = 0 ]
