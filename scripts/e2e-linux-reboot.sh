#!/usr/bin/env bash
# Restart test of the Linux service: the machine restarts while the drive
# is mounted and in use.
#
#   sudo NAS_SETTINGS=FILE WIPE_NAS_VOLUME=yes scripts/e2e-linux-reboot.sh prepare path/to/nasdisk DIR
#     (systemd restarts the machine REBOOT_DELAY seconds later, 20 by default)
#   sudo scripts/e2e-linux-reboot.sh check DIR
#   sudo scripts/e2e-linux-reboot.sh cleanup DIR    (removes everything, after a failure)
#
# FILE holds the nas_* lines of a nasdisk configuration, as for
# e2e-linux-nbd.sh, for a volume on another machine (the restart ends
# everything that runs on this one); WIPE_NAS_VOLUME=yes confirms that the
# volume may be wiped. The script refuses a volume that holds anything but
# a blank disk or an earlier run of these tests, and refuses a machine
# where nasdisk is installed already. DIR keeps the results.
#
# prepare installs nasdisk-e2eboot.service with a mount unit, puts ext4 on
# the drive and copies the test data to it twice: "before", synced, and
# "unsynced", left in the page cache. Then it starts programs as services
# of their own, with nothing ordering them against the drive, as for
# programs that know nothing of it: one copies the data every 2 s or so
# ("during-N"), and (HOLD=yes, the default) one holds a file open on the
# drive and takes 5 s to exit when told to stop, so that the drive is still
# in use when systemd unmounts it. Then it asks systemd to restart the
# machine.
#
# check, after the restart:
#   new boot  the machine restarted
#   shutdown  serve released the drive at the shutdown (syncing the file
#             system first if it was still mounted) and systemd stopped the
#             service within its stop timeout, without killing it
#   boot      the service started by itself and serves the drive, and the
#             mount unit mounted it; when, after the kernel started
#   before    every file written and synced before the restart verifies
#   unsynced  every file that was only in the page cache verifies: the
#             shutdown wrote it to the drive
#   during    every copy finished before the restart verifies
#   fsck      the file system is clean
#   detach    nasdisk detach writes everything back to the NAS; uninstall
#             and the script remove everything, the nbd module too if it
#             was not loaded before prepare
#
# Sizes (environment): DATA_MIB (512) of test data in BIG_MIB (16) files
# plus SMALL_FILES (300) small ones; CACHE_SIZE (4G), LOG_SIZE (1G).
# BOOT_WAIT (300) is how long check waits for the drive after the restart.
# Needs root, systemd and e2fsprogs. Results land in DIR/summary.md;
# OWNER=uid:gid hands DIR to that user after each step.
set -uo pipefail

CMD=${1:-}
case "$CMD" in
  prepare)
    BIN=$(readlink -f "${2:-/nonexistent}")
    OUT=${3:-}
    ;;
  check | cleanup) OUT=${2:-} ;;
  *)
    sed -n '2,/^set -uo/{/^set -uo/d;s/^# \{0,1\}//;p;}' "$0" >&2
    exit 2
    ;;
esac
if [ -z "$OUT" ]; then
  echo "name a results directory" >&2
  exit 2
fi
if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
mkdir -p "$OUT" && OUT=$(readlink -f "$OUT")

NAS_SETTINGS=${NAS_SETTINGS:-}
DATA_MIB=${DATA_MIB:-512}
BIG_MIB=${BIG_MIB:-16}
SMALL_FILES=${SMALL_FILES:-300}
CACHE_SIZE=${CACHE_SIZE:-4G}
LOG_SIZE=${LOG_SIZE:-1G}
HOLD=${HOLD:-yes}
REBOOT_DELAY=${REBOOT_DELAY:-20}
BOOT_WAIT=${BOOT_WAIT:-300}
OWNER=${OWNER:-}
LABEL=e2e-trial
NAME=e2eboot
CONF=/etc/nasdisk/$NAME.conf
SECRET=/etc/nasdisk/$NAME-nas-chap.txt
STATE=/var/lib/nasdisk-e2e-boot
MNT=/srv/nasdisk-e2e-boot
UNIT=nasdisk-$NAME.service
MOUNT_UNIT=$(systemd-escape --path --suffix=mount "$MNT")
DEV=/dev/nasdisk/$NAME
DEV_UNIT=$(systemd-escape --path --suffix=device "$DEV")
WRITER=nasdisk-e2e-writer.service
HOLDER=nasdisk-e2e-holder.service
REBOOTER=nasdisk-e2e-reboot
SUMMARY="$OUT/summary.md"
LOG="$OUT/log.txt"
PASSED=0
FAILED=0

log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
result() { # result PASS|FAIL|INFO step detail...
  local r=$1 step=$2
  shift 2
  echo "| $step | $r | $* |" >> "$SUMMARY"
  log "$r: $step: $*"
  case "$r" in
    PASS) PASSED=$((PASSED + 1)) ;;
    FAIL) FAILED=$((FAILED + 1)) ;;
  esac
}
check() { # check step detail command...
  local step=$1 detail=$2
  shift 2
  if "$@" >> "$LOG" 2>&1; then result PASS "$step" "$detail"; else result FAIL "$step" "$detail"; fi
}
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
# A value that prepare kept in DIR/state.
get() { sed -n "s/^$1=//p" "$OUT/state" 2> /dev/null | tail -n 1; }
verify() { (cd "$1" && timeout -k 5 900 sha256sum --quiet -c "$OUT/manifest.txt"); }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
finish() {
  echo >> "$SUMMARY"
  echo "$1: passed $PASSED, failed $FAILED." >> "$SUMMARY"
  log "$1: passed $PASSED, failed $FAILED"
  [ -n "$OWNER" ] && chown -R "$OWNER" "$OUT"
}

make_data() {
  local n=$((DATA_MIB / BIG_MIB)) i
  rm -rf "$OUT/src"
  mkdir -p "$OUT/src/small"
  for i in $(seq "$n"); do head -c $((BIG_MIB << 20)) /dev/urandom > "$OUT/src/big-$i.bin"; done
  for i in $(seq "$SMALL_FILES"); do head -c $((RANDOM * 3 + 1)) /dev/urandom > "$OUT/src/small/f-$i.bin"; done
  (cd "$OUT/src" && find . -type f -print0 | sort -z | xargs -0 sha256sum) > "$OUT/manifest.txt"
}

# Everything the test installed goes; the NAS volume keeps what it holds.
remove_all() {
  local bin=/usr/local/bin/nasdisk
  [ -x "$bin" ] || bin=$(get bin)
  systemctl stop "$REBOOTER.timer" "$WRITER" "$HOLDER" 2> /dev/null
  if [ -f "/etc/systemd/system/$UNIT" ]; then
    systemctl stop "$MOUNT_UNIT" 2> /dev/null || umount -l "$MNT" 2> /dev/null
    if ! "$bin" service uninstall -c "$CONF" >> "$LOG" 2>&1; then
      systemctl kill -s KILL "$UNIT" 2> /dev/null
      rm -f "/etc/systemd/system/$UNIT" "/etc/systemd/system/$MOUNT_UNIT" "/etc/udev/rules.d/61-nasdisk-$NAME.rules"
      rm -rf "/etc/systemd/system/$DEV_UNIT.d"
      systemctl daemon-reload
    fi
    systemctl reset-failed "$UNIT" "$MOUNT_UNIT" 2> /dev/null
  fi
  rm -rf "$STATE" "$OUT/src" /usr/local/bin/nasdisk "/etc/nasdisk/$NAME".* "$SECRET"
  # A copy the writer began in the bare mount point (see check).
  [ -d "$MNT" ] && ! mountpoint -q "$MNT" && rm -rf "${MNT:?}"/during-*
  rmdir "$MNT" /etc/nasdisk 2> /dev/null
  # The nbd module, if the service loaded it (at install, or at boot) and
  # no device is attached.
  if [ "$(get nbd_before)" = not-loaded ] && [ -d /sys/module/nbd ] && ! compgen -G "/sys/block/nbd*/pid" > /dev/null; then
    rmmod nbd 2> /dev/null && log "unloaded the nbd module"
  fi
  find /var/lib/apport/coredump /var/lib/systemd/coredump /var/crash -maxdepth 1 -type f -name '*nasdisk*' \
    -newer "$OUT/state" -print -delete 2> /dev/null | sed 's/^/removed core dump /' >> "$LOG"
  log "removed the service, its units and files, the cache and the test data"
}

prepare() {
  if [ ! -x "$BIN" ]; then
    echo "no nasdisk program at $BIN" >&2
    exit 2
  fi
  if [ -z "$NAS_SETTINGS" ]; then
    echo "set NAS_SETTINGS: the test needs a NAS volume on another machine" >&2
    exit 2
  fi
  NAS_SETTINGS=$(readlink -f "$NAS_SETTINGS")
  if [ "${WIPE_NAS_VOLUME:-}" != yes ]; then
    echo "NAS_SETTINGS names a NAS volume, which this test wipes: set WIPE_NAS_VOLUME=yes" >&2
    exit 2
  fi
  if [ -e /usr/local/bin/nasdisk ] || compgen -G "/etc/systemd/system/nasdisk-*.service" > /dev/null; then
    echo "nasdisk is installed on this machine already (/usr/local/bin/nasdisk or a nasdisk-*.service); this test" \
      "would replace it" >&2
    exit 2
  fi
  : > "$LOG"
  rm -f "$OUT/during.txt"
  {
    echo "bin=$BIN"
    echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
    echo "hold=$HOLD"
    echo "nbd_before=$([ -d /sys/module/nbd ] && echo loaded || echo not-loaded)"
  } > "$OUT/state"
  {
    echo "# nasdisk restart test on $(uname -m), kernel $(uname -r), $(systemctl --version | head -1)"
    echo
    echo "$("$BIN" --version 2>&1); the drive $([ "$HOLD" = yes ] && echo "held open" || echo "in use by a copy") at the restart"
    echo
    echo "| Step | Result | Detail |"
    echo "|---|---|---|"
  } > "$SUMMARY"
  SCHEDULED=no
  trap '[ "$SCHEDULED" = yes ] || { log "prepare failed: removing everything"; remove_all; finish prepare; }' EXIT

  # The configuration, with a copy of the CHAP secret beside it: the
  # service runs as root, so only root may change either.
  mkdir -p /etc/nasdisk "$STATE"
  chmod 755 /etc/nasdisk
  grep -E '^ *nas_' "$NAS_SETTINGS" | grep -vE '^ *nas_chap_secret_file *=' > "$CONF"
  local secret info rc out dirty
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
  [ "$FAILED" = 0 ] || exit 1

  if out=$("$BIN" service install -c "$CONF" --start 2>&1) && wait_for 30 test -b "$DEV"; then
    result PASS install "$(echo "$out" | tail -n 1) $DEV -> $(readlink -f "$DEV")"
  else
    result FAIL install "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
    exit 1
  fi
  echo "$out" >> "$LOG"
  check mkfs "ext4 on $DEV" timeout -k 5 600 mkfs.ext4 -q -F "$DEV"
  if out=$("$BIN" service install -c "$CONF" --mount "$MNT" 2>&1) && mountpoint -q "$MNT"; then
    result PASS mount "$MOUNT_UNIT mounted $DEV at $MNT"
  else
    result FAIL mount "$(echo "$out" | tail -n 3 | tr '\n' ' ')"
    exit 1
  fi
  echo "$out" >> "$LOG"

  make_data
  check before "$(du -sh "$OUT/src" | cut -f1) in $(wc -l < "$OUT/manifest.txt") files, copied and synced" \
    sh -c "cp -r '$OUT/src' '$MNT/before' && sync -f '$MNT/before'"
  check unsynced "copied again, not synced" cp -r "$OUT/src" "$MNT/unsynced"
  dirty=$(awk '/^Dirty:/ { print int($2 / 1024) }' /proc/meminfo)
  # Programs that use the drive, which systemd stops at the shutdown
  # alongside the drive's mount, in no particular order. The writer makes
  # a copy every 2 s or so, while the drive has room for two more.
  systemd-run --unit="$WRITER" --quiet --collect sh -c \
    'i=0; need=$(($(du -sm "$1" | cut -f1) * 2))
     while [ $i -lt 100 ] && [ "$(df --output=avail -m "$2" | tail -n 1)" -gt $need ]; do
       i=$((i + 1)); cp -r "$1" "$2/during-$i" || exit 1; echo $i >> "$3"; sleep 2
     done
     exec sleep infinity' sh "$OUT/src" "$MNT" "$OUT/during.txt"
  if [ "$HOLD" = yes ]; then
    systemd-run --unit="$HOLDER" --quiet --collect sh -c \
      'trap "sleep 5; exit 0" TERM; exec 3> "$1/held"; while :; do sleep 1; done' sh "$MNT"
  fi
  sleep 2
  if systemctl is-active -q "$WRITER" && { [ "$HOLD" != yes ] || systemctl is-active -q "$HOLDER"; }; then
    result PASS "in use" "$WRITER keeps copying$([ "$HOLD" = yes ] && echo "; $HOLDER holds $MNT/held open")"
  else
    result FAIL "in use" "writer $(systemctl is-active "$WRITER"), holder $(systemctl is-active "$HOLDER")"
    exit 1
  fi

  echo "asked_at=$(date +%s)" >> "$OUT/state"
  if systemd-run --unit="$REBOOTER" --quiet --on-active="${REBOOT_DELAY}s" --timer-property=AccuracySec=1s \
    systemctl reboot; then
    SCHEDULED=yes
    result PASS restart "systemd restarts the machine in $REBOOT_DELAY s; $dirty MiB were dirty in the page cache"
  else
    result FAIL restart "systemd-run could not schedule the restart"
    exit 1
  fi
  finish prepare
}

check_after() {
  if [ ! -f "$OUT/state" ]; then
    echo "$OUT holds no restart test (no state file): run prepare first" >&2
    exit 2
  fi
  local bin=/usr/local/bin/nasdisk since j t_stop t_done t_reboot t_end served mounted n ok i rc out how
  {
    echo
    echo "## After the restart"
    echo
    echo "| Step | Result | Detail |"
    echo "|---|---|---|"
  } >> "$SUMMARY"
  if [ "$(cat /proc/sys/kernel/random/boot_id)" = "$(get boot_id)" ]; then
    result FAIL "new boot" "the machine has not restarted since prepare (it restarts $REBOOT_DELAY s after it)"
    finish check
    exit 1
  fi
  result PASS "new boot" "the machine restarted; up $(awk '{ printf "%d", $1 }' /proc/uptime) s"

  # The shutdown, from the journal of the boot before this one, from the
  # moment prepare asked for the restart (that boot may hold earlier runs).
  since="@$(get asked_at)"
  journalctl -b -1 --since "$since" -u "$UNIT" -u "$MOUNT_UNIT" -u "$WRITER" -u "$HOLDER" -u "$REBOOTER.service" \
    -o short-precise --no-pager > "$OUT/shutdown-journal.txt" 2>&1
  journalctl -b -1 --since "$since" -k -o short-precise --no-pager 2> /dev/null |
    grep -E 'nbd|EXT4-fs|I/O error|blocked for more' > "$OUT/shutdown-kernel.txt"
  j=$(journalctl -b -1 --since "$since" -u "$UNIT" -o short-unix --no-pager 2> /dev/null)
  t_stop=$(echo "$j" | grep -m 1 "Stopping $UNIT" | awk '{ print $1 }')
  t_done=$(echo "$j" | grep -E "Stopped $UNIT|$UNIT: Deactivated successfully" | tail -n 1 | awk '{ print $1 }')
  t_reboot=$(journalctl -b -1 --since "$since" -u "$REBOOTER.service" -o short-unix --no-pager 2> /dev/null |
    grep -m 1 Started | awk '{ print $1 }')
  t_end=$(journalctl -b -1 -n 1 -o short-unix --no-pager 2> /dev/null | tail -n 1 | awk '{ print $1 }')
  if [ -z "$j" ] || [ -z "$t_stop" ]; then
    result FAIL shutdown "no journal of the shutdown (journalctl -b -1 shows nothing for $UNIT)"
  elif ! echo "$j" | grep -q "the system is shutting down: releasing the drive" || ! echo "$j" | grep -q "detached /dev/nbd"; then
    result FAIL shutdown "serve did not release the drive at the shutdown; see shutdown-journal.txt"
  elif echo "$j" | grep -qE "$UNIT: (State .stop-sigterm. timed out|Killing process|Main process exited, code=(killed|dumped)|Failed with result)"; then
    result FAIL shutdown "systemd killed serve or the stop failed: $(echo "$j" | grep -E "$UNIT: (State|Killing|Main process|Failed)" | head -n 2 | cut -d' ' -f4- | tr '\n' ' ')"
  elif [ -z "$t_done" ]; then
    result FAIL shutdown "the journal does not show the service stopped; see shutdown-journal.txt"
  else
    if echo "$j" | grep -q "still mounted at .*syncing, then detaching it anyway"; then
      how="the drive was still mounted: serve synced it ($(echo "$j" | grep -c "synced /") file system) and detached it"
    else
      how="the drive was unmounted first; serve detached it"
    fi
    result PASS shutdown "$how; the stop took $(secs "$t_stop" "$t_done") s"
  fi
  if grep -qF -e "Unmounted $MOUNT_UNIT" -e "$MOUNT_UNIT: Deactivated successfully" "$OUT/shutdown-journal.txt"; then
    result INFO "shutdown unmount" "systemd unmounted $MNT before the service stopped"
  else
    result INFO "shutdown unmount" "systemd could not unmount $MNT, which was in use:" \
      "$(grep -iE 'target is busy|Failed unmounting' "$OUT/shutdown-journal.txt" | head -n 1 | cut -d' ' -f6- | head -c 160)"
  fi
  if [ -n "$t_reboot" ] && [ -n "$t_end" ]; then
    result INFO "shutdown time" "the old boot's journal ends $(secs "$t_reboot" "$t_end") s after the restart began;" \
      "kernel: $(grep -c 'I/O error' "$OUT/shutdown-kernel.txt") I/O error lines, $(grep -c 'EXT4-fs' "$OUT/shutdown-kernel.txt") ext4 lines"
  fi

  # The boot: the service starts by itself, then the mount.
  if wait_for "$BOOT_WAIT" sh -c "[ \"\$(systemctl is-active $UNIT)\" = active ] && mountpoint -q '$MNT'"; then
    served=$(systemctl show -p ActiveEnterTimestampMonotonic --value "$UNIT")
    mounted=$(systemctl show -p ActiveEnterTimestampMonotonic --value "$MOUNT_UNIT")
    result PASS boot "the service serves the drive as $(readlink -f "$DEV") ($(secs 0 "${served}e-6") s after the" \
      "kernel started); $MOUNT_UNIT mounted it ($(secs 0 "${mounted}e-6") s)"
  else
    result FAIL boot "after $BOOT_WAIT s: service $(systemctl is-active "$UNIT") ($(systemctl show -p StatusText --value "$UNIT")), mount $(systemctl is-active "$MOUNT_UNIT")"
    journalctl -b -u "$UNIT" -u "$MOUNT_UNIT" --no-pager -o short-precise | tail -n 30 >> "$LOG"
    finish check
    exit 1
  fi
  "$bin" status -c "$CONF" >> "$LOG" 2>&1

  # The data, read from a mount made at boot: nothing comes from the page
  # cache.
  check before "every file synced before the restart reads back intact" verify "$MNT/before"
  check unsynced "every file only in the page cache at the restart reads back intact" verify "$MNT/unsynced"
  n=0
  ok=0
  for i in $(cat "$OUT/during.txt" 2> /dev/null); do
    n=$((n + 1))
    if verify "$MNT/during-$i" >> "$LOG" 2>&1; then ok=$((ok + 1)); fi
  done
  if [ "$ok" = "$n" ]; then
    result PASS during "the $n copies finished before the restart read back intact"
  else
    result FAIL during "$ok of the $n copies finished before the restart read back intact"
  fi

  systemctl stop "$MOUNT_UNIT"
  # The writer is not ordered against the drive's mount, so at the restart
  # it may have begun one more copy just after the unmount took the drive
  # away: that copy went to the bare mount point, on the system disk.
  stray=$(cd "$MNT" 2> /dev/null && ls -d during-* 2> /dev/null | tr '\n' ' ')
  if [ -n "$stray" ] && ! mountpoint -q "$MNT"; then
    result INFO "stray copy" "the writer began ${stray% } in the bare mount point after the drive was unmounted at the restart"
  fi
  timeout -k 5 600 fsck.ext4 -fn "$DEV" >> "$LOG" 2>&1
  rc=$?
  if [ $rc = 0 ]; then result PASS fsck "the file system is clean"; else result FAIL fsck "fsck -fn exit $rc"; fi

  if out=$("$bin" detach -c "$CONF" 2>&1) && echo "$out" | grep -q "^Detached" &&
    wait_for 30 sh -c "[ \"\$(systemctl is-active $UNIT)\" = inactive ]"; then
    result PASS detach "$(echo "$out" | tail -n 1)"
  else
    result FAIL detach "$(echo "$out" | tail -n 2 | tr '\n' ' '); unit $(systemctl is-active "$UNIT")"
  fi
  echo "$out" >> "$LOG"
  if out=$("$bin" service uninstall -c "$CONF" 2>&1); then
    result PASS uninstall "$(echo "$out" | tail -n 1)"
  else
    result FAIL uninstall "$(echo "$out" | tail -n 2 | tr '\n' ' ')"
  fi
  journalctl -b -u "$UNIT" -u "$MOUNT_UNIT" -o short-precise --no-pager > "$OUT/boot-journal.txt" 2>&1
  remove_all
  local left=
  for i in /usr/local/bin/nasdisk "/etc/systemd/system/$UNIT" "/etc/systemd/system/$MOUNT_UNIT" "$SECRET" \
    "/etc/systemd/system/$DEV_UNIT.d" "/etc/udev/rules.d/61-nasdisk-$NAME.rules" "$STATE" "$MNT" /etc/nasdisk/"$NAME".*; do
    [ -e "$i" ] && left="$left $i"
  done
  [ -d "$MNT" ] && left="$left (which holds: $(ls -A "$MNT" | head -n 5 | tr '\n' ' '))"
  if [ "$(get nbd_before)" = not-loaded ] && [ -d /sys/module/nbd ]; then left="$left (the nbd module)"; fi
  if [ -z "$left" ]; then
    result PASS "nothing left" "the service, units, rule, program, configuration, cache and mount point are gone"
  else
    result FAIL "nothing left" "still there:$left"
  fi
  finish check
  [ "$FAILED" = 0 ]
}

case "$CMD" in
  prepare) prepare ;;
  check) check_after ;;
  cleanup)
    remove_all
    [ -n "$OWNER" ] && chown -R "$OWNER" "$OUT"
    ;;
esac
