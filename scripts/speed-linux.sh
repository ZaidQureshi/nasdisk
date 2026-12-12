#!/usr/bin/env bash
# Speed of reads from the SSD cache through nasdisk's Linux drive
# (/dev/nbdN), next to the same reads from a file on the disk that holds
# the cache: the Linux counterpart of the Windows drive tests of
# speed-variants.ps1.
#
#   sudo scripts/speed-linux.sh [path/to/nasdisk] [results dir]
#
# By default `nasdisk ram-target` stands in for the NAS, as in
# e2e-linux-nbd.sh. With NAS_SETTINGS=FILE the test runs against a real NAS
# volume instead: FILE holds the nas_* lines of a nasdisk configuration,
# and WIPE_NAS_VOLUME=yes must confirm that the volume may be overwritten.
# The script refuses a volume that holds anything but a blank disk or an
# earlier run of this test.
#
# It makes the cache and formats the volume, times reads straight from the
# NAS (bench-nas), serves the drive and writes SPAN of random data to it,
# waits for the write log to empty and reads it all once, so that all of
# it is in the SSD cache. It writes as much to a file beside the cache,
# then runs each test ROUNDS times on the drive and on the file:
#
#   4K random reads at queue depth 4, then 32, one job (as on Windows)
#   1 MiB sequential reads at queue depth 8, one job (as on Windows)
#   4K random reads, 4 jobs at queue depth 32 each
#
# with fio (libaio, direct I/O), RAMP seconds of warm-up and RUNTIME
# seconds measured. serve restarts (a warm start: the cache stays) before
# each round's runs on the drive.
#
# VARIANTS compares settings of the drive in one run, on the same data:
# "name:setting, setting; name:setting", for example
# "base:; w32:workers = 32". Each round runs every variant (serve restarts
# with its settings) and the file once, in an order that turns from round
# to round. EXTRA_CONF adds lines to every variant's configuration.
#
# At the end it trims what it wrote (TRIM_AT_END=no keeps it on the
# volume), detaches the drive and removes the cache and the file. Results:
# summary.md (averages, each variant's speed as a share of the file's, p99
# and the CPU serve used), results.csv (every run), the fio output and
# serve's logs. Needs root, the nbd module, fio and jq. The last line
# printed is "speed-linux: done, exit code N".
set -uo pipefail

BIN=$(readlink -f "${1:-target/release/nasdisk}")
OUT=$(mkdir -p "${2:-speed-linux-results}" && readlink -f "${2:-speed-linux-results}")
NAS_SETTINGS=${NAS_SETTINGS:-}
SPAN=${SPAN:-16G}
CACHE_SIZE=${CACHE_SIZE:-32G}
LOG_SIZE=${LOG_SIZE:-4G}
ROUNDS=${ROUNDS:-3}
RUNTIME=${RUNTIME:-20}
RAMP=${RAMP:-5}
TRIM_AT_END=${TRIM_AT_END:-yes}
EXTRA_CONF=${EXTRA_CONF:-}
VARIANTS=${VARIANTS:-}
LABEL=speed-trial
NAME=speed
CONF="$OUT/nasdisk.conf"
BASE_CONF="$OUT/base.conf"
STATUS="$OUT/$NAME.status"
CACHE="$OUT/cache.bin"
LOCAL="$OUT/local.bin"
SUMMARY="$OUT/summary.md"
CSV="$OUT/results.csv"
LOG="$OUT/log.txt"
NAS_PORT=${NAS_PORT:-3272}
NAS_IQN=iqn.2026-12.local.nasdisk:speed-nas
NAS_SERIAL=NASDISKSPEED001

# id|name|fio options|what to compare (iops or mibs)
TESTS=(
  "4k-qd4|4K random QD4|--rw=randread --bs=4k --iodepth=4 --numjobs=1|iops"
  "4k-qd32|4K random QD32|--rw=randread --bs=4k --iodepth=32 --numjobs=1|iops"
  "1m-seq-qd8|1M sequential QD8|--rw=read --bs=1m --iodepth=8 --numjobs=1|mibs"
  "4k-qd32x4|4K random QD32, 4 jobs|--rw=randread --bs=4k --iodepth=32 --numjobs=4|iops"
)

NAS_PID=
SERVE_PID=
SERVES=0
SERVE_LOG=
DEV=
FAILED=0
CLK_TCK=$(getconf CLK_TCK)

mkdir -p "$OUT/fio"
: > "$LOG"
log() { echo "[$(date +%T)] $*" | tee -a "$LOG"; }
now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }
mibps() { awk -v m="$1" -v a="$2" -v b="$3" 'BEGIN { printf "%.0f", m / 1048576 / (b - a) }'; }
done_with() {
  log "speed-linux: done, exit code $1"
  exit "$1"
}
# wait_gone PID SECONDS
wait_gone() {
  for _ in $(seq $(($2 * 10))); do
    kill -0 "$1" 2> /dev/null || return 0
    sleep 0.1
  done
  return 1
}

# The variants: names in VNAMES, their settings (one per line) in VCONFS.
VNAMES=()
VCONFS=()
if [ -n "$VARIANTS" ]; then
  IFS=';' read -ra parts <<< "$VARIANTS"
  for p in "${parts[@]}"; do
    p=$(echo "$p" | sed 's/^ *//; s/ *$//')
    [ -z "$p" ] && continue
    vname=${p%%:*}
    vconf=
    [ "$vname" != "$p" ] && vconf=${p#*:}
    if ! [[ "$vname" =~ ^[A-Za-z0-9_-]+$ ]] || [ "$vname" = local ]; then
      echo "variant name \"$vname\": use letters, digits, '-' and '_' (and not \"local\")" >&2
      exit 2
    fi
    VNAMES+=("$vname")
    VCONFS+=("$(echo "$vconf" | tr ',' '\n' | sed 's/^ *//; s/ *$//' | grep -v '^$')")
  done
fi
if [ ${#VNAMES[@]} = 0 ]; then
  VNAMES=(drive)
  VCONFS=("")
fi

nas_start() {
  printf 'speed-nas-secret\n' > "$OUT/nas-chap.txt"
  chmod 600 "$OUT/nas-chap.txt"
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

# write_conf N: the configuration of variant N.
write_conf() {
  {
    cat "$BASE_CONF"
    [ -n "$EXTRA_CONF" ] && echo "$EXTRA_CONF"
    [ -n "${VCONFS[$1]}" ] && echo "${VCONFS[$1]}"
  } > "$CONF"
}

# serve_start: starts serve and waits until it serves /dev/nbdN (in DEV).
serve_start() {
  SERVES=$((SERVES + 1))
  SERVE_LOG="$OUT/serve-$SERVES.log"
  "$BIN" serve -c "$CONF" > "$SERVE_LOG" 2>&1 &
  SERVE_PID=$!
  for _ in $(seq 600); do
    DEV=$(sed -n 's/.*serving the disk as \(\/dev\/nbd[0-9]*\).*/\1/p' "$SERVE_LOG" | head -1)
    if [ -n "$DEV" ]; then
      udevadm settle 2> /dev/null || sleep 0.5
      return 0
    fi
    kill -0 "$SERVE_PID" 2> /dev/null || break
    sleep 0.1
  done
  tail -n 20 "$SERVE_LOG" | tee -a "$LOG"
  return 1
}

# The NBD devices a serve of this test has attached.
our_devices() {
  local b
  for b in /sys/block/nbd*/backend; do
    [ -r "$b" ] && grep -q "^nasdisk:$NAME:" "$b" 2> /dev/null && basename "$(dirname "$b")"
  done
}

# serve_stop: stops serve (the cache stays) and waits for the device to go.
serve_stop() {
  if [ -z "$SERVE_PID" ] || ! kill -0 "$SERVE_PID" 2> /dev/null; then return 0; fi
  if ! "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || ! wait_gone "$SERVE_PID" 30; then
    log "serve did not stop"
    return 1
  fi
  for _ in $(seq 100); do
    [ -z "$(our_devices)" ] && return 0
    sleep 0.1
  done
  log "the device is still attached 10 s after the stop"
  return 1
}

# use_variant N: serve again, with variant N's settings.
use_variant() {
  serve_stop || return 1
  write_conf "$1"
  serve_start || return 1
  grep -q "warm start" "$SERVE_LOG" || log "note: serve $SERVES did not report a warm start"
}

status_value() { sed -n "s/^$1 *= *//p" "$STATUS" 2> /dev/null | head -1; }

# wait_log_empty SECONDS: until serve's write log holds nothing.
wait_log_empty() {
  sleep 2
  for _ in $(seq $(($1 * 2))); do
    [ "$(status_value log_used_bytes)" = 0 ] && return 0
    sleep 0.5
  done
  return 1
}

# CPU time serve has used so far, in clock ticks (all its threads).
serve_ticks() {
  awk '{ print $14 + $15 }' "/proc/$SERVE_PID/stat" 2> /dev/null || echo 0
}

# fill WHERE FILE: writes SPAN of random data from the start of FILE and
# prints the rate in MiB/s.
fill() {
  local t0 t1
  t0=$(now)
  fio --name="fill-$1" --filename="$2" --rw=write --bs=1m --iodepth=8 --direct=1 --ioengine=libaio \
    --size="$SPAN" --refill_buffers --output-format=json --output="$OUT/fio/fill-$1.json" >> "$LOG" 2>&1 ||
    return 1
  t1=$(now)
  mibps "$SPAN_BYTES" "$t0" "$t1"
}

# run_test ROUND WHERE FILE TEST: one fio run; adds a line to the CSV.
run_test() {
  local round=$1 where=$2 file=$3 id name opts json t0 t1 c0 c1 cpu line
  IFS='|' read -r id name opts _ <<< "$4"
  json="$OUT/fio/$round-$where-$id.json"
  c0=$(serve_ticks)
  t0=$(now)
  # shellcheck disable=SC2086
  if ! fio --name="$id" --filename="$file" --direct=1 --ioengine=libaio --size="$SPAN" \
    --time_based --runtime="$RUNTIME" --ramp_time="$RAMP" --group_reporting \
    --output-format=json --output="$json" $opts >> "$LOG" 2>&1; then
    log "FAIL: round $round, $where, $name: fio failed"
    FAILED=$((FAILED + 1))
    return 1
  fi
  t1=$(now)
  c1=$(serve_ticks)
  cpu=0
  if [ "$where" != local ]; then
    cpu=$(awk -v a="$c0" -v b="$c1" -v t="$CLK_TCK" -v s="$(secs "$t0" "$t1")" \
      'BEGIN { if (s > 0) printf "%.0f", (b - a) / t / s * 100; else print 0 }')
  fi
  line=$(jq -r --arg r "$round" --arg w "$where" --arg t "$id" --arg c "$cpu" '.jobs[0].read |
    [$r, $w, $t, (.iops | round), (.bw_bytes / 1048576 | round), (.lat_ns.mean / 1e6 * 1000 | round / 1000),
     ((.clat_ns.percentile["99.000000"] // 0) / 1e6 * 1000 | round / 1000), $c] | join(",")' "$json") || {
    log "FAIL: round $round, $where, $name: cannot read fio's output"
    FAILED=$((FAILED + 1))
    return 1
  }
  echo "$line" >> "$CSV"
  log "round $round, $where, $name: $(echo "$line" | awk -F, '{ printf "%s IOPS, %s MiB/s, mean %s ms, p99 %s ms, serve CPU %s%%", $4, $5, $6, $7, $8 }')"
}

# run_block ROUND WHERE: every test on the file ("local") or on the drive
# with variant WHERE (a number).
run_block() {
  local test
  if [ "$2" = local ]; then
    for test in "${TESTS[@]}"; do run_test "$1" local "$LOCAL" "$test"; done
    return
  fi
  if ! use_variant "$2"; then
    log "FAIL: round $1, ${VNAMES[$2]}: serve did not start with its settings"
    FAILED=$((FAILED + 1))
    return
  fi
  for test in "${TESTS[@]}"; do run_test "$1" "${VNAMES[$2]}" "$DEV" "$test"; done
}

# shellcheck disable=SC2329 # the EXIT trap runs it
cleanup() {
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null; then
    timeout -k 5 600 "$BIN" detach -c "$CONF" >> "$LOG" 2>&1 || "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 ||
      kill -9 "$SERVE_PID"
    wait_gone "$SERVE_PID" 30
  fi
  # A device left by a serve that was killed: one more serve takes it back,
  # and its stop lets it go.
  if [ -n "$(our_devices)" ] && [ -f "$CACHE" ]; then
    log "devices still attached: $(our_devices | tr '\n' ' '); taking them back to let them go"
    serve_start && { "$BIN" stop -c "$CONF" >> "$LOG" 2>&1 || kill -9 "$SERVE_PID"; }
    wait_gone "$SERVE_PID" 30
  fi
  [ -n "$NAS_PID" ] && kill "$NAS_PID" 2> /dev/null
  rm -f "$CACHE" "$LOCAL"
}
trap cleanup EXIT

if [ "$(id -u)" != 0 ]; then
  echo "run as root (sudo)" >&2
  exit 2
fi
for tool in fio jq; do
  command -v $tool > /dev/null || {
    echo "$tool is needed" >&2
    exit 2
  }
done
modprobe nbd 2> /dev/null || true
SPAN_BYTES=$(numfmt --from=iec "$SPAN")
NAS_SIZE=$(((SPAN_BYTES >> 20) + 64))M

# What it runs on.
src=$(df --output=source "$OUT" | tail -n 1)
disk=$(lsblk -no PKNAME "$src" 2> /dev/null | head -1)
model=$([ -n "$disk" ] && tr -s ' ' < "/sys/block/$disk/device/model" 2> /dev/null)
{
  echo "# nasdisk read speed on Linux"
  echo
  echo "$("$BIN" --version 2>&1) on $(uname -m), kernel $(uname -r), $(nproc) CPUs" \
    "($(lscpu 2> /dev/null | sed -n 's/^Model name: *//p' | sort -u | paste -sd/ -))"
  echo
  echo "Cache and local file on $src${model:+ ($model)}. NAS: $([ -n "$NAS_SETTINGS" ] && echo "a real NAS volume" || echo "ram-target")." \
    "$SPAN of data, $ROUNDS rounds, each test $RUNTIME s after $RAMP s of warm-up (fio, libaio, direct I/O)."
  [ -n "$EXTRA_CONF" ] && echo && echo "Extra configuration: $(echo "$EXTRA_CONF" | paste -sd';' -)"
  if [ -n "$VARIANTS" ]; then
    echo
    for i in "${!VNAMES[@]}"; do
      echo "- ${VNAMES[$i]}: $([ -n "${VCONFS[$i]}" ] && echo "${VCONFS[$i]}" | paste -sd';' - || echo "default settings")"
    done
  fi
} > "$SUMMARY"
echo "round,where,test,iops,mib_s,mean_ms,p99_ms,serve_cpu_pct" > "$CSV"
log "nasdisk read speed test: $BIN, results in $OUT; variants: ${VNAMES[*]}"

# The NAS (or its stand-in), the configuration, the cache and the volume.
if [ -n "$NAS_SETTINGS" ]; then
  if [ "${WIPE_NAS_VOLUME:-}" != yes ]; then
    echo "NAS_SETTINGS names a real NAS volume, which this test overwrites: set WIPE_NAS_VOLUME=yes" >&2
    done_with 2
  fi
  grep -E '^ *nas_' "$NAS_SETTINGS" > "$BASE_CONF"
else
  nas_start || {
    log "ram-target did not start"
    done_with 1
  }
  cat > "$BASE_CONF" << EOF
nas_serial = $NAS_SERIAL
nas_target = $NAS_IQN
nas_portal = 127.0.0.1:$NAS_PORT
nas_chap_user = nas
nas_chap_secret_file = $OUT/nas-chap.txt
nas_initiator_name = iqn.2026-12.local.nasdisk.client:speed
EOF
fi
cat >> "$BASE_CONF" << EOF
cache_path = $CACHE
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
name = $NAME
status_path = $STATUS
frontend = nbd
stats_interval = 10
EOF
write_conf 0
if [ -n "$(our_devices)" ]; then
  log "an earlier run's device is still attached: $(our_devices | tr '\n' ' ')"
  done_with 1
fi
info=$("$BIN" image-info -c "$CONF" 2>&1)
rc=$?
echo "$info" >> "$LOG"
if [ $rc != 0 ] || ! echo "$info" | grep -qE "^(blank \(not formatted\)|label: *\"$LABEL\")"; then
  log "refusing to overwrite the NAS volume: it is neither blank nor an earlier run of this test"
  done_with 1
fi
rm -f "$CACHE" "$LOCAL"
if ! { "$BIN" cache-create -c "$CONF" && "$BIN" image-format -c "$CONF" --yes-destroy-data --label $LABEL; } >> "$LOG" 2>&1; then
  log "cannot make the cache or format the volume"
  done_with 1
fi
nas_speed=$("$BIN" bench-nas -c "$CONF" --seconds 10 2>> "$LOG" | tail -n 1 | sed 's/^ *//')
log "NAS read directly (bench-nas, 1 MiB, 4 streams): ${nas_speed:-failed}"

if ! serve_start; then
  log "serve did not attach a device"
  done_with 1
fi
size=$(blockdev --getsize64 "$DEV")
if [ "$size" -lt "$SPAN_BYTES" ]; then
  log "$DEV holds $size bytes, less than SPAN ($SPAN)"
  done_with 1
fi
log "serving as $DEV ($((size >> 20)) MiB)"

# The data: through the drive into the cache (and on to the NAS), and into
# the local file.
t0=$(now)
if ! drive_fill=$(fill drive "$DEV"); then
  log "writing the data to $DEV failed"
  done_with 1
fi
log "wrote $SPAN to $DEV at $drive_fill MiB/s; waiting for the write log to empty"
t1=$(now)
if ! wait_log_empty 3600; then
  log "the write log did not empty within an hour"
  done_with 1
fi
log "write log empty $(secs "$t1" "$(now)") s after the writes ended ($(secs "$t0" "$(now)") s in all)"
# One read of it all: what the cache did not keep comes from the NAS now.
t0=$(now)
if ! fio --name=warm --filename="$DEV" --rw=read --bs=1m --iodepth=8 --direct=1 --ioengine=libaio \
  --size="$SPAN" --output-format=json --output="$OUT/fio/warm.json" >> "$LOG" 2>&1; then
  log "reading the data back from $DEV failed"
  done_with 1
fi
log "read $SPAN back from $DEV at $(mibps "$SPAN_BYTES" "$t0" "$(now)") MiB/s"
if ! local_fill=$(fill local "$LOCAL"); then
  log "writing the local file failed"
  done_with 1
fi
log "wrote $SPAN to $LOCAL at $local_fill MiB/s"

# The tests. Each round runs the file and every variant, starting one
# place further along the list than the round before.
FIRST_TEST_SERVE=$((SERVES + 1))
order=(local "${!VNAMES[@]}")
for round in $(seq "$ROUNDS"); do
  n=${#order[@]}
  for k in $(seq 0 $((n - 1))); do
    run_block "$round" "${order[$(((k + round - 1) % n))]}"
  done
done

# The summary: averages over the rounds.
cols="${VNAMES[*]} local"
{
  echo
  printf '| Test |'
  for c in $cols; do printf ' %s |' "$([ "$c" = local ] && echo "Local file" || echo "$c")"; done
  echo
  printf '|---|'
  for _ in $cols; do printf -- '---|'; done
  echo
  for test in "${TESTS[@]}"; do
    IFS='|' read -r id name _ what <<< "$test"
    awk -F, -v id="$id" -v name="$name" -v what="$what" -v cols="$cols" '
      function commas(x, s, r) {
        s = sprintf("%.0f", x)
        r = ""
        while (length(s) > 3) {
          r = "," substr(s, length(s) - 2) r
          s = substr(s, 1, length(s) - 3)
        }
        return s r
      }
      $3 == id { n[$2]++; iops[$2] += $4; mibs[$2] += $5 }
      END {
        k = split(cols, c, " ")
        ln = n["local"]
        l = ln ? (what == "iops" ? iops["local"] : mibs["local"]) / ln : 0
        line = "| " name
        for (i = 1; i <= k; i++) {
          w = c[i]
          if (!n[w]) { line = line " | -"; continue }
          v = (what == "iops" ? iops[w] : mibs[w]) / n[w]
          cell = commas(v) (what == "iops" ? " IOPS" : " MiB/s")
          if (w != "local" && l > 0) cell = cell sprintf(" (%.2fx)", v / l)
          line = line " | " cell
        }
        print line " |"
      }' "$CSV"
  done
  echo
  echo "In brackets: the speed as a share of the local file's. Below: p99 (the highest of the rounds) and the CPU time serve used during the runs, in % of one CPU."
  echo
  printf '| Test |'
  for c in $cols; do printf ' %s |' "$([ "$c" = local ] && echo "Local file" || echo "$c")"; done
  echo
  printf '|---|'
  for _ in $cols; do printf -- '---|'; done
  echo
  for test in "${TESTS[@]}"; do
    IFS='|' read -r id name _ _ <<< "$test"
    awk -F, -v id="$id" -v name="$name" -v cols="$cols" '
      $3 == id { n[$2]++; if ($7 > p99[$2]) p99[$2] = $7; cpu[$2] += $8 }
      END {
        k = split(cols, c, " ")
        line = "| " name
        for (i = 1; i <= k; i++) {
          w = c[i]
          if (!n[w]) { line = line " | -"; continue }
          cell = p99[w] " ms"
          if (w != "local") cell = cell sprintf(", %.0f%%", cpu[w] / n[w])
          line = line " | " cell
        }
        print line " |"
      }' "$CSV"
  done
  echo
  echo "Writing $SPAN: to the drive $drive_fill MiB/s, to the file $local_fill MiB/s. NAS read directly: ${nas_speed:-failed}."
  for s in $(seq "$FIRST_TEST_SERVE" "$SERVES"); do cat "$OUT/serve-$s.log"; done 2> /dev/null | awk '
    /INFO  last [0-9]+ s: reads/ {
      if (match($0, /[0-9.]+% from the SSD/)) { p = substr($0, RSTART, RLENGTH) + 0; if (!n++ || p < low) low = p }
      if (match($0, /NAS reads [0-9.]+ MiB/)) nas += substr($0, RSTART + 10, RLENGTH - 14)
    }
    END { if (n) printf "During the tests serve read %.1f MiB from the NAS; the SSD served at least %.1f%% of the reads in each 10 s.\n", nas, low }'
} >> "$SUMMARY"

# The end: trim what the test wrote, detach, remove the cache and the file.
if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2> /dev/null && [ "$TRIM_AT_END" = yes ]; then
  if blkdiscard -o 0 -l "$SPAN_BYTES" "$DEV" >> "$LOG" 2>&1; then log "trimmed the $SPAN the test wrote"; else
    log "could not trim what the test wrote"
  fi
fi
t0=$(now)
if out=$(timeout -k 5 3600 "$BIN" detach -c "$CONF" 2>&1) && wait_gone "$SERVE_PID" 30; then
  log "detached in $(secs "$t0" "$(now)") s: $(echo "$out" | tail -n 1)"
else
  log "detach failed: $(echo "$out" | tail -n 2 | tr '\n' ' ')"
  FAILED=$((FAILED + 1))
fi
grep -h "totals:" "$OUT"/serve-*.log >> "$LOG"
rm -f "$CACHE" "$LOCAL"
echo >> "$SUMMARY"
echo "Failed runs or steps: $FAILED." >> "$SUMMARY"
cat "$SUMMARY"
[ "$FAILED" = 0 ] && done_with 0
done_with 1
