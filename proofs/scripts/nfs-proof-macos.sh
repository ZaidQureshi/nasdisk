#!/bin/bash
# Phase 0b proof: can macOS use a disk whose blocks come from a user-mode
# program, through its own NFS client and its own disk image driver?
#
#   sudo proofs/scripts/nfs-proof-macos.sh <nfs-proof binary> [results dir]
#
# Written for the bash 3.2 that macOS ships. Everything lives under
# /private/tmp/nfsproof and /Volumes/NasProof; a LaunchDaemon named
# org.nasdisk.proof is installed for one step and removed again.
set -uo pipefail

abspath() { (cd "$(dirname "$1")" && echo "$(pwd)/$(basename "$1")"); }
BIN=$(abspath "$1")
OUT=${2:-nfs-proof-results}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
BASE=/private/tmp/nfsproof
STORE=$BASE/store.img
SIZE=${SIZE:-2G}
SOCK=$BASE/nfs.sock
CTL=$BASE/ctl.sock
NFSMNT=$BASE/mnt
WORK=$BASE/work
PORT=${PORT:-20490}
VOL=NasProof
APFS=/Volumes/$VOL
LABEL=org.nasdisk.proof
PLIST=/Library/LaunchDaemons/$LABEL.plist
SUMMARY=$OUT/summary.md
LOG=$OUT/log.txt

# One write verifier for every server start: acknowledged writes reach the
# store file before the reply, so a killed server loses none of them, as
# the real daemon's write log keeps them. (A server that does lose them
# must change its verifier, and the macOS client then has to send them
# all again; in the first CI run that took longer than 25 minutes.)
VERIFIER=$(( $(date +%s) * 1000 + RANDOM ))
PASSED=0
FAILED=0
SERVER_PID=
DISK=
TRANSPORT=tcp
UNIX_FORM=
ATTACH=

mkdir -p "$BASE" "$NFSMNT" "$WORK"
: > "$LOG"
{
  echo "# NFS proof on macOS $(sw_vers -productVersion) ($(sw_vers -buildVersion)), $(uname -m)"
  echo
  echo "| Step | Result | Detail |"
  echo "|---|---|---|"
} > "$SUMMARY"

now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
result() { # result PASS|FAIL|INFO step detail
  echo "| $2 | $1 | $3 |" >> "$SUMMARY"
  log "$1: $2: $3"
  case $1 in PASS) PASSED=$((PASSED + 1)) ;; FAIL) FAILED=$((FAILED + 1)) ;; esac
}
stat_get() { "$BIN" ctl --control "$CTL" stats 2>/dev/null | sed -n "s/^$1=//p"; }
mib_per_s() { awk -v b="$1" -v a="$2" -v c="$3" 'BEGIN { if (c - a > 0) printf "%.0f", b / 1048576 / (c - a); else print "?" }'; }

start_server() {
  local out
  out="$OUT/server-$(date +%s).out"
  rm -f "$SOCK" "$CTL"
  "$BIN" serve --store "$STORE" --size "$SIZE" --tcp "127.0.0.1:$PORT" --unix "$SOCK" --control "$CTL" \
    --log "$OUT/events.log" --verifier "$VERIFIER" > "$out" 2>&1 &
  SERVER_PID=$!
  local i=0
  while [ $i -lt 100 ]; do
    grep -q '^serving' "$out" && break
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
    i=$((i + 1))
  done
  if ! grep -q '^serving' "$out"; then
    log "server did not start: $(cat "$out")"
    return 1
  fi
  log "server pid $SERVER_PID: $(head -1 "$out")"
}

kill_server() {
  kill -9 "$SERVER_PID" 2>/dev/null
  wait "$SERVER_PID" 2>/dev/null
}

# nfs_mount [extra mount options]: mounts with the transport found in step 1.
nfs_mount() {
  local extra=${1:-}
  local opts="vers=3,hard,locallocks,nobrowse,mutejukebox,rsize=${RWSIZE:-1048576},wsize=${RWSIZE:-1048576}"
  [ -n "$extra" ] && opts="$opts,$extra"
  if [ "$TRANSPORT" = unix ]; then
    case $UNIX_FORM in
      fh) mount_nfs -o "proto=ticotsord,port=$SOCK,fh=$("$BIN" handle),$opts" "<$SOCK>:/nasdisk" "$NFSMNT" ;;
      *) mount_nfs -o "proto=ticotsord,port=$SOCK,mountport=$SOCK,$opts" "<$SOCK>:/nasdisk" "$NFSMNT" ;;
    esac
  else
    mount_nfs -o "tcp,port=$PORT,mountport=$PORT,$opts" 127.0.0.1:/nasdisk "$NFSMNT"
  fi >> "$LOG" 2>&1
}

nfs_unmount() {
  umount "$NFSMNT" >> "$LOG" 2>&1 || umount -f "$NFSMNT" >> "$LOG" 2>&1
}

# attach_image [tool]: attaches $NFSMNT/disk.img without mounting; sets DISK.
attach_image() {
  local tool=${1:-$ATTACH} out
  if [ "$tool" = diskutil ]; then
    out=$(diskutil image attach --noMount "$NFSMNT/disk.img" 2>&1)
  else
    out=$(hdiutil attach -imagekey diskimage-class=CRawDiskImage -nomount "$NFSMNT/disk.img" 2>&1)
  fi
  local rc=$?
  echo "$out" >> "$LOG"
  DISK=$(echo "$out" | grep -o '/dev/disk[0-9]*' | head -1)
  [ $rc -eq 0 ] && [ -n "$DISK" ]
}

detach_image() {
  [ -n "$DISK" ] || return 0
  diskutil eject "$DISK" >> "$LOG" 2>&1 || hdiutil detach -force "$DISK" >> "$LOG" 2>&1
  DISK=
}

# Full cycle: everything out to the server, then back in with cold caches.
cycle() {
  detach_image
  nfs_unmount
  purge
  nfs_mount && attach_image && diskutil mountDisk "$DISK" >> "$LOG" 2>&1 && [ -d "$APFS" ]
}

verify() { # verify DIR: checksums of DIR against the source tree
  (cd "$1" && shasum -a 256 -c "$OUT/src.sha256" > /dev/null 2>> "$LOG")
}

snapshot() { "$BIN" ctl --control "$CTL" stats 2>/dev/null > "$1"; }
delta() { # delta BEFORE AFTER KEY
  awk -F= -v k="$3" 'FNR == NR { if ($1 == k) a = $2; next } $1 == k { print $2 - a }' "$1" "$2"
}

cleanup() {
  [ -n "${WATCHDOG:-}" ] && kill "$WATCHDOG" 2>/dev/null
  launchctl bootout system/$LABEL > /dev/null 2>&1
  rm -f "$PLIST"
  [ -n "$DISK" ] && hdiutil detach -force "$DISK" > /dev/null 2>&1
  umount -f "$NFSMNT" > /dev/null 2>&1
  [ -n "$SERVER_PID" ] && kill -9 "$SERVER_PID" 2>/dev/null
}
trap cleanup EXIT

# diagnose FILE: what the machine is doing, for a step that hangs.
diagnose() {
  {
    echo "== $(date)"
    echo "== last log lines"; tail -n 15 "$LOG"
    echo "== server stats"; "$BIN" ctl --control "$CTL" stats 2>&1
    echo "== processes"; ps -axww -o pid,ppid,stat,etime,command | grep -vE 'ps -axww|grep' | grep -E 'nfs|mount|disk|hdi|cp |sync|dd |launchctl|bash' | head -n 60
    echo "== mounts"; mount
    echo "== nfsstat -m"; nfsstat -m 2>&1
    echo "== diskutil list"; diskutil list 2>&1 | head -n 60
    echo "== kernel log"; log show --last 5m --style compact --predicate 'eventMessage CONTAINS[c] "nfs" OR sender CONTAINS[c] "diskimage"' 2>&1 | tail -n 80
  } > "$1" 2>&1
}

# wait_max PID SECS: waits for a background job and sets RC to its exit
# status; returns 1, leaving the job running, if SECS pass first.
wait_max() {
  local pid=$1 limit=$2 i=0
  while kill -0 "$pid" 2> /dev/null; do
    [ $i -ge $((limit * 2)) ] && return 1
    sleep 0.5
    i=$((i + 1))
  done
  wait "$pid"
  RC=$?
  return 0
}

# If a step hangs, record what the machine is doing before CI gives up.
(
  sleep "${WATCHDOG_SECS:-1080}"
  diagnose "$OUT/watchdog.txt"
) &
WATCHDOG=$!

log "binary $BIN, results $OUT"
log "$(uname -a)"
log "model $(sysctl -n hw.model), cpus $(sysctl -n hw.ncpu), memory $(( $(sysctl -n hw.memsize) / 1073741824 )) GiB"
{
  echo "== diskutil image"; diskutil image 2>&1 | head -40
  echo "== diskutil image attach"; diskutil image attach 2>&1 | head -60
} >> "$OUT/tools.txt"

# Test data: 24 files of 16 MiB and 600 small ones, about 400 MiB.
mkdir -p "$WORK/src/big" "$WORK/src/small"
for i in $(seq 1 24); do dd if=/dev/urandom of="$WORK/src/big/f$i" bs=1m count=16 2> /dev/null; done
for i in $(seq 1 600); do dd if=/dev/urandom of="$WORK/src/small/f$i" bs=1k count=$((RANDOM % 60 + 4)) 2> /dev/null; done
(cd "$WORK/src" && find . -type f -print0 | xargs -0 shasum -a 256) > "$OUT/src.sha256"
log "test data: $(du -sh "$WORK/src" | cut -f1)"

rm -f "$STORE"
start_server || exit 1

# --- 1. Mount over TCP, then over the Unix socket --------------------------
step="1a. NFS mount over TCP on 127.0.0.1"
if nfs_mount && [ "$(stat -f %z "$NFSMNT/disk.img" 2>/dev/null)" -gt 0 ]; then
  result PASS "$step" "disk.img is $(stat -f %z "$NFSMNT/disk.img") bytes; $(nfsstat -m 2>/dev/null | grep -o 'rsize=[0-9]*,wsize=[0-9]*' | head -1)"
  nfsstat -m >> "$LOG" 2>&1
  nfs_unmount
else
  result FAIL "$step" "see log.txt"
fi

step="1b. NFS mount over a Unix socket"
TRANSPORT=unix
mounted=
for form in mountport fh; do
  UNIX_FORM=$form
  log "trying the Unix socket mount, form $form"
  if nfs_mount && [ "$(stat -f %z "$NFSMNT/disk.img" 2>/dev/null)" -gt 0 ]; then
    mounted=$form
    break
  fi
done
if [ -n "$mounted" ]; then
  result PASS "$step" "works with $( [ "$mounted" = fh ] && echo 'a given file handle (fh=)' || echo 'mountport= on the same socket'); MOUNT calls seen: $(stat_get mount_calls)"
  nfsstat -m >> "$LOG" 2>&1
  nfs_unmount
else
  result FAIL "$step" "no form worked; the rest uses TCP"
  TRANSPORT=tcp
fi

# --- 2. Attach the image, make APFS ----------------------------------------
nfs_mount || { log "mount failed"; exit 1; }
step="2a. Attach with diskutil image attach"
if attach_image diskutil; then
  result PASS "$step" "$DISK"
  ATTACH=diskutil
  detach_image
else
  result INFO "$step" "did not work here: $(tail -1 "$LOG")"
fi
step="2b. Attach with hdiutil, as a raw image"
if attach_image hdiutil; then
  result PASS "$step" "$DISK"
  [ -z "$ATTACH" ] && ATTACH=hdiutil
  detach_image
else
  result FAIL "$step" "$(tail -1 "$LOG")"
fi
[ -n "$ATTACH" ] || { log "no way to attach; stopping"; exit 1; }

step="2c. Erase to APFS and mount"
if attach_image && diskutil eraseDisk APFS "$VOL" GPT "$DISK" >> "$LOG" 2>&1 && [ -d "$APFS" ]; then
  result PASS "$step" "$APFS on $DISK, attached with $ATTACH over $TRANSPORT"
else
  result FAIL "$step" "see log.txt"
  exit 1
fi

# --- 3. Copy, then verify from the server with cold caches -----------------
step="3. Copy, then verify after a full eject and re-attach"
t0=$(now)
if cp -R "$WORK/src" "$APFS/a" && sync && t1=$(now) && cycle && verify "$APFS/a"; then
  result PASS "$step" "copy took $(secs "$t0" "$t1") s; checksums match after the data went to the server and came back"
else
  result FAIL "$step" "see log.txt"
fi

# --- 4. Which durability calls reach the server -----------------------------
fsync_rows() { # fsync_rows LABEL
  "$BIN" fsync-test --dir "$APFS" --control "$CTL" --mb 16 > "$OUT/fsync-$1.txt" 2>&1
  while read -r line; do
    result INFO "4. $1: ${line%% *}" "${line#* }"
  done < "$OUT/fsync-$1.txt"
  snapshot "$OUT/s0"
  diskutil unmountDisk "$DISK" >> "$LOG" 2>&1
  snapshot "$OUT/s1"
  diskutil eject "$DISK" >> "$LOG" 2>&1
  DISK=
  snapshot "$OUT/s2"
  nfs_unmount
  snapshot "$OUT/s3"
  result INFO "4. $1: unmount APFS" "commits +$(delta "$OUT/s0" "$OUT/s1" nfs_COMMIT), unstable bytes +$(delta "$OUT/s0" "$OUT/s1" write_unstable_bytes), stable bytes +$(delta "$OUT/s0" "$OUT/s1" write_stable_bytes)"
  result INFO "4. $1: eject the image" "commits +$(delta "$OUT/s1" "$OUT/s2" nfs_COMMIT), unstable bytes +$(delta "$OUT/s1" "$OUT/s2" write_unstable_bytes), stable bytes +$(delta "$OUT/s1" "$OUT/s2" write_stable_bytes)"
  result INFO "4. $1: unmount NFS" "commits +$(delta "$OUT/s2" "$OUT/s3" nfs_COMMIT), unstable bytes +$(delta "$OUT/s2" "$OUT/s3" write_unstable_bytes), stable bytes +$(delta "$OUT/s2" "$OUT/s3" write_stable_bytes)"
}
fsync_rows "default mount"
if nfs_mount sync && attach_image && diskutil mountDisk "$DISK" >> "$LOG" 2>&1 && [ -d "$APFS" ]; then
  fsync_rows "sync mount"
else
  result FAIL "4. sync mount" "could not mount with sync"
fi
nfs_mount && attach_image && diskutil mountDisk "$DISK" >> "$LOG" 2>&1

# --- 5. Kill the server during a copy, restart after 5 s --------------------
step="5. Kill the server during a copy, restart after 5 s"
if [ -d "$APFS" ]; then
  "$BIN" ctl --control "$CTL" delay 40 > /dev/null
  (cp -R "$WORK/src" "$APFS/b" && sync) > "$OUT/copy-b.out" 2>&1 &
  copy=$!
  sleep 3
  before=$(stat_get nfs_WRITE)
  kill_server
  sleep 5
  t_re=$(now)
  start_server
  if ! wait_max "$copy" 180; then
    diagnose "$OUT/stuck-step5.txt"
    result FAIL "$step" "the copy had not finished 180 s after the restart; writes before the kill: ${before:-?}; writes since: $(stat_get nfs_WRITE); stopping here (see stuck-step5.txt)"
    exit 1
  fi
  rc=$RC
  t_done=$(now)
  ok=1
  [ "$rc" -eq 0 ] || ok=0
  cycle || ok=0
  resent=$(stat_get write_stable_bytes)
  verify "$APFS/b" || ok=0
  diskutil verifyVolume "$APFS" >> "$LOG" 2>&1 || ok=0
  detail="writes before the kill: ${before:-?}; written as FILE_SYNC after the restart: ${resent:-?} bytes; copy finished $(secs "$t_re" "$t_done") s after the restart"
  if [ $ok = 1 ]; then result PASS "$step" "$detail; APFS verify clean; checksums match"; else result FAIL "$step" "$detail; copy rc $rc"; fi
  rm -rf "$APFS/b"
else
  result FAIL "$step" "volume not mounted"
fi

# --- 6. "Try later" for 60 s during a copy ----------------------------------
step="6. Server answers try-later for 60 s during a copy"
if [ -d "$APFS" ]; then
  j0=$(stat_get jukebox_replies)
  "$BIN" ctl --control "$CTL" jukebox 60 > /dev/null
  t0=$(now)
  (cp -R "$WORK/src" "$APFS/c" && sync) > "$OUT/copy-c.out" 2>&1 &
  copy=$!
  if ! wait_max "$copy" 240; then
    diagnose "$OUT/stuck-step6.txt"
    result FAIL "$step" "the copy had not finished 240 s after the try-later period began; stopping here (see stuck-step6.txt)"
    exit 1
  fi
  rc=$RC
  t1=$(now)
  ok=1
  [ "$rc" -eq 0 ] || ok=0
  cycle || ok=0
  t2=$(now)
  j1=$(stat_get jukebox_replies)
  [ "$(( ${j1:-0} - ${j0:-0} ))" -gt 0 ] || ok=0
  verify "$APFS/c" || ok=0
  detail="try-later answers: $(( ${j1:-0} - ${j0:-0} )); copy took $(secs "$t0" "$t1") s; eject, re-attach and the data on the server after $(secs "$t0" "$t2") s; copy rc $rc"
  if [ $ok = 1 ]; then result PASS "$step" "$detail; checksums match"; else result FAIL "$step" "$detail"; fi
  rm -rf "$APFS/c"
fi
log show --last 10m --style compact --predicate 'eventMessage CONTAINS[c] "nfs"' 2> /dev/null | tail -n 40 > "$OUT/kernel-nfs.txt"

# --- 7. Deleting files: does anything reach the server? ---------------------
step="7. Delete files"
if [ -d "$APFS" ]; then
  snapshot "$OUT/d0"
  rm -rf "$APFS/a"
  sync
  sleep 5
  snapshot "$OUT/d1"
  result INFO "$step" "NFS v3 has no call that frees space; after deleting $(du -sh "$WORK/src" | cut -f1): writes +$(delta "$OUT/d0" "$OUT/d1" nfs_WRITE), setattr +$(delta "$OUT/d0" "$OUT/d1" nfs_SETATTR), size changes asked: $(stat_get setattr_size_requests)"
fi

# --- 8. Speed ---------------------------------------------------------------
detach_image
nfs_unmount
for RWSIZE in 32768 1048576; do
  step="8. Speed with NFS transfers of $((RWSIZE / 1024)) KiB"
  if nfs_mount && attach_image && diskutil mountDisk "$DISK" >> "$LOG" 2>&1 && [ -d "$APFS" ]; then
    t0=$(now)
    dd if=/dev/zero of="$APFS/speed.dat" bs=1m count=1024 2>> "$LOG"
    sync
    detach_image
    nfs_unmount
    t1=$(now)
    nfs_mount && attach_image && diskutil mountDisk "$DISK" >> "$LOG" 2>&1
    purge
    t2=$(now)
    dd if="$APFS/speed.dat" of=/dev/null bs=1m 2>> "$LOG"
    t3=$(now)
    purge
    t4=$(now)
    dd if="/dev/r${DISK#/dev/}" of=/dev/null bs=1m count=1024 2>> "$LOG"
    t5=$(now)
    result INFO "$step" "write 1 GiB until it is on the server: $(mib_per_s 1073741824 "$t0" "$t1") MiB/s; read the file: $(mib_per_s 1073741824 "$t2" "$t3") MiB/s; read the raw disk: $(mib_per_s 1073741824 "$t4" "$t5") MiB/s"
    rm -f "$APFS/speed.dat"
    detach_image
    nfs_unmount
  else
    result FAIL "$step" "could not mount"
  fi
done
RWSIZE=1048576
kill_server
SERVER_PID=

# --- 9. A LaunchDaemon mounts at boot and ejects on SIGTERM -----------------
cat > "$BASE/daemon.sh" <<EOF
#!/bin/bash
# Started by launchd as root: serve, mount, attach; eject on SIGTERM.
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
log() { echo "[\$(date +%T)] \$*" >> "$BASE/daemon.log"; }
rm -f "$BASE/daemon.ready" "$BASE/daemon.term" "$SOCK" "$CTL"
"$BIN" serve --store "$STORE" --size "$SIZE" --tcp "127.0.0.1:$PORT" --unix "$SOCK" --control "$CTL" > "$BASE/daemon-server.out" 2>&1 &
SP=\$!
for i in \$(seq 1 100); do grep -q '^serving' "$BASE/daemon-server.out" && break; sleep 0.1; done
if [ "$TRANSPORT" = unix ]; then
  if [ "$UNIX_FORM" = fh ]; then
    mount_nfs -o "proto=ticotsord,port=$SOCK,fh=\$("$BIN" handle),vers=3,hard,locallocks,nobrowse,mutejukebox,rsize=1048576,wsize=1048576" "<$SOCK>:/nasdisk" "$NFSMNT" >> "$BASE/daemon.log" 2>&1
  else
    mount_nfs -o "proto=ticotsord,port=$SOCK,mountport=$SOCK,vers=3,hard,locallocks,nobrowse,mutejukebox,rsize=1048576,wsize=1048576" "<$SOCK>:/nasdisk" "$NFSMNT" >> "$BASE/daemon.log" 2>&1
  fi
else
  mount_nfs -o "tcp,port=$PORT,mountport=$PORT,vers=3,hard,locallocks,nobrowse,mutejukebox,rsize=1048576,wsize=1048576" 127.0.0.1:/nasdisk "$NFSMNT" >> "$BASE/daemon.log" 2>&1
fi
log "nfs mount rc \$?"
if [ "$ATTACH" = diskutil ]; then
  out=\$(diskutil image attach --noMount "$NFSMNT/disk.img" 2>&1)
else
  out=\$(hdiutil attach -imagekey diskimage-class=CRawDiskImage -nomount "$NFSMNT/disk.img" 2>&1)
fi
log "attach: \$out"
DISK=\$(echo "\$out" | grep -o '/dev/disk[0-9]*' | head -1)
diskutil mountDisk "\$DISK" >> "$BASE/daemon.log" 2>&1
log "mountDisk rc \$?"
[ -d "$APFS" ] && echo "\$DISK" > "$BASE/daemon.ready"
on_term() {
  t0=\$(now)
  forced=no
  if ! diskutil unmountDisk "\$DISK" >> "$BASE/daemon.log" 2>&1; then
    forced=yes
    diskutil unmountDisk force "\$DISK" >> "$BASE/daemon.log" 2>&1
  fi
  diskutil eject "\$DISK" >> "$BASE/daemon.log" 2>&1 || hdiutil detach -force "\$DISK" >> "$BASE/daemon.log" 2>&1
  umount "$NFSMNT" >> "$BASE/daemon.log" 2>&1 || umount -f "$NFSMNT" >> "$BASE/daemon.log" 2>&1
  kill \$SP
  t1=\$(now)
  echo "ejected_in=\$(awk -v a=\$t0 -v b=\$t1 'BEGIN { printf "%.1f", b - a }') forced=\$forced" > "$BASE/daemon.term"
  exit 0
}
trap on_term TERM
while :; do sleep 1 & wait \$!; done
EOF
chmod 755 "$BASE/daemon.sh"
cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array><string>/bin/bash</string><string>$BASE/daemon.sh</string></array>
  <key>RunAtLoad</key><true/>
  <key>ExitTimeOut</key><integer>60</integer>
  <key>StandardOutPath</key><string>$BASE/daemon.out</string>
  <key>StandardErrorPath</key><string>$BASE/daemon.out</string>
</dict>
</plist>
EOF
chown root:wheel "$PLIST"
chmod 644 "$PLIST"

daemon_start() {
  rm -f "$BASE/daemon.ready"
  launchctl bootstrap system "$PLIST" >> "$LOG" 2>&1
  local i=0
  while [ $i -lt 120 ] && [ ! -f "$BASE/daemon.ready" ]; do sleep 0.5; i=$((i + 1)); done
  [ -f "$BASE/daemon.ready" ]
}
daemon_stop() { # prints seconds from bootout until the job is gone
  local t0 t1 i=0
  t0=$(now)
  launchctl bootout system/$LABEL >> "$LOG" 2>&1
  while [ $i -lt 140 ] && launchctl print system/$LABEL > /dev/null 2>&1; do sleep 0.5; i=$((i + 1)); done
  t1=$(now)
  secs "$t0" "$t1"
}

step="9a. A LaunchDaemon serves, mounts and attaches"
t0=$(now)
if daemon_start; then
  t1=$(now)
  result PASS "$step" "volume mounted $(secs "$t0" "$t1") s after bootstrap, no prompt"
  step="9b. SIGTERM while idle"
  took=$(daemon_stop)
  if [ -f "$BASE/daemon.term" ] && [ ! -d "$APFS" ]; then
    result PASS "$step" "job gone after ${took} s; $(cat "$BASE/daemon.term")"
  else
    result FAIL "$step" "after ${took} s: term file $( [ -f "$BASE/daemon.term" ] && cat "$BASE/daemon.term" || echo missing ); volume still mounted: $( [ -d "$APFS" ] && echo yes || echo no )"
  fi
  step="9c. SIGTERM while a file is open"
  if daemon_start; then
    echo hold > "$APFS/hold.txt"
    (exec 3< "$APFS/hold.txt"; sleep 300) &
    holder=$!
    sleep 1
    took=$(daemon_stop)
    kill "$holder" 2>/dev/null
    if [ -f "$BASE/daemon.term" ] && [ ! -d "$APFS" ]; then
      result PASS "$step" "job gone after ${took} s; $(cat "$BASE/daemon.term")"
    else
      result FAIL "$step" "after ${took} s: term file $( [ -f "$BASE/daemon.term" ] && cat "$BASE/daemon.term" || echo missing ); volume still mounted: $( [ -d "$APFS" ] && echo yes || echo no )"
    fi
  else
    result FAIL "$step" "the daemon did not mount the second time"
  fi
else
  result FAIL "$step" "no volume after 60 s; see daemon.log"
fi
cp "$BASE"/daemon.log "$BASE"/daemon.out "$OUT/" 2> /dev/null

echo >> "$SUMMARY"
echo "Passed $PASSED, failed $FAILED. INFO rows are measurements." >> "$SUMMARY"
echo
cat "$SUMMARY"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then cat "$SUMMARY" >> "$GITHUB_STEP_SUMMARY"; fi
[ "$FAILED" -eq 0 ]
