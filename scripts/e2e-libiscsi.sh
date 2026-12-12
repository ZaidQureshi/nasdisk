#!/bin/sh
# Runs the libiscsi compliance suites for the SCSI commands Windows uses
# against `nasdisk serve`, with a file as the NAS volume and CHAP on.
# Needs the libiscsi tools (Debian/Ubuntu: apt install libiscsi-bin).
# LOG_SIZE=64M runs them against a write-back cache.
#
#   [LOG_SIZE=64M] scripts/e2e-libiscsi.sh [path/to/nasdisk]
set -eu

BIN=${1:-target/debug/nasdisk}
[ -x "$BIN" ] || { echo "build first: cargo build (or pass the binary)" >&2; exit 2; }
command -v iscsi-test-cu >/dev/null || { echo "iscsi-test-cu not found (libiscsi-bin)" >&2; exit 2; }

DIR=$(mktemp -d)
PORT=$((20000 + $$ % 20000))
trap 'kill "$PID" 2>/dev/null || true; rm -rf "$DIR"' EXIT INT TERM

LOG_SIZE=${LOG_SIZE:-0}
CACHE_SIZE=64M
[ "$LOG_SIZE" = 0 ] || CACHE_SIZE=160M
truncate -s 65M "$DIR/nas.img"
cat > "$DIR/nasdisk.conf" <<CONF
nas_path = $DIR/nas.img
nas_sector = 4096
cache_path = $DIR/cache.bin
cache_size = $CACHE_SIZE
log_size = $LOG_SIZE
listen = 127.0.0.1:$PORT
allowed_pids = any
chap_secret_file = $DIR/chap.txt
name = libiscsi
frontend = iscsi
CONF
"$BIN" chap-create -c "$DIR/nasdisk.conf" >/dev/null
"$BIN" cache-create -c "$DIR/nasdisk.conf" >/dev/null
"$BIN" image-format -c "$DIR/nasdisk.conf" --yes-destroy-data >/dev/null
"$BIN" serve -c "$DIR/nasdisk.conf" 2>"$DIR/serve.log" &
PID=$!
for _ in $(seq 50); do grep -q "serving " "$DIR/serve.log" && break; sleep 0.1; done

URL="iscsi://nasdisk%$(cat "$DIR/chap.txt")@127.0.0.1:$PORT/iqn.2026-12.local.nasdisk:libiscsi/0"
FAILED=0
for t in TestUnitReady Inquiry Mandatory ModeSense6 ReadCapacity10 ReadCapacity16 \
         Read6 Read10 Read12 Read16 Write10 Write12 Write16 Verify10 Verify12 Verify16 \
         WriteVerify10 WriteVerify12 WriteVerify16 Unmap; do
    if out=$(iscsi-test-cu -d -s -f -t "SCSI.$t" "$URL" 2>&1); then
        echo "ok    SCSI.$t"
    else
        echo "FAIL  SCSI.$t"; echo "$out" | tail -20; FAILED=1
    fi
done
kill -TERM "$PID"; wait "$PID" || FAILED=1
grep -q "closed: the cache map was saved" "$DIR/serve.log" || { echo "serve did not close cleanly"; FAILED=1; }
grep "totals:" "$DIR/serve.log" | sed 's/^ *[0-9.]* INFO  //'
exit $FAILED
