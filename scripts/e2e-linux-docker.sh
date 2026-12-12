#!/usr/bin/env bash
# Runs the end-to-end test (e2e-linux-nbd.sh) in a throwaway privileged
# Docker container, for a Linux machine on which nothing should be
# installed: the container brings Rust, e2fsprogs and iptables, and the
# machine needs only Docker and an nbd module for its running kernel.
#
#   scripts/e2e-linux-docker.sh [results dir]
#
# The test's settings come from the environment, as for e2e-linux-nbd.sh:
# NAS_SETTINGS, WIPE_NAS_VOLUME, DATA_MIB, BIG_MIB, SMALL_FILES,
# CACHE_SIZE, LOG_SIZE, OUTAGE_SECS, OUTAGES, BURST_MIB, KILL_AFTER and
# VERIFY_THREADS. The NAS_SETTINGS file and the CHAP secret file it names
# are handed to the container read-only, at the same paths.
#
# The container has a network of its own (Docker's default bridge), so the
# iptables rule of the "block" outage only cuts the container off from the
# NAS: the machine's own firewall is not touched. The container sees the
# machine's /dev (the nbd device nodes appear there when the module loads)
# and /lib/modules (read-only); it loads the nbd module if it isn't loaded,
# and unloads it at the end if it loaded it. The cache file and the test
# data live in the results dir (default: nbd-e2e beside the repository)
# while the test runs and are removed at its end; the results stay, owned
# by the calling user. The image is removed at the end if it wasn't on the
# machine before. The last line printed is "e2e-linux-docker: done, exit
# code N" (2: no nbd module, 3: docker needs a password, 4: not enough free
# space for the cache and the test data).
set -uo pipefail

say() { echo "[$(date +%T)] $*"; }
PASS_VARS="NAS_SETTINGS WIPE_NAS_VOLUME DATA_MIB BIG_MIB SMALL_FILES CACHE_SIZE LOG_SIZE OUTAGE_SECS OUTAGES BURST_MIB KILL_AFTER VERIFY_THREADS"

# --- Inside the container ----------------------------------------------------
if [ "${1:-}" = --inside ]; then
  trap 'chown -R "$OWNER" /out 2> /dev/null' EXIT
  export DEBIAN_FRONTEND=noninteractive
  say "installing the build and test tools in the container"
  apt-get update -qq > /dev/null &&
    apt-get install -y -qq --no-install-recommends ca-certificates curl gcc libc6-dev \
      e2fsprogs kmod util-linux procps iptables > /dev/null || { say "apt-get failed"; exit 10; }
  if ! command -v cargo > /dev/null; then
    if [ ! -f "$HOME/.cargo/env" ]; then
      curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal > /dev/null 2>&1 ||
        { say "installing Rust failed"; exit 11; }
    fi
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
  fi
  # A copy, so that the build writes nothing into the caller's clone.
  mkdir -p /work && tar -C /src --exclude=target -cf - Cargo.toml Cargo.lock crates scripts | tar -C /work -xf - ||
    { say "copying the sources failed"; exit 12; }
  say "building nasdisk with $(rustc --version)"
  (cd /work && CARGO_TARGET_DIR=/build cargo build -q --release --locked -p nasdisk) ||
    { say "the build failed"; exit 12; }
  loaded=no
  if [ ! -d /sys/module/nbd ]; then
    modprobe nbd || { say "modprobe nbd failed"; exit 13; }
    loaded=yes
    say "loaded the nbd module"
  fi
  rc=0
  /work/scripts/e2e-linux-nbd.sh /build/release/nasdisk /out || rc=$?
  if [ $loaded = yes ]; then
    sleep 2
    if rmmod nbd; then say "unloaded the nbd module"; else say "could not unload the nbd module"; fi
  fi
  exit $rc
fi

# --- On the machine ------------------------------------------------------------
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/../nbd-e2e}
IMAGE=${IMAGE:-ubuntu:24.04}
KERNEL=$(uname -r)
done_with() {
  say "e2e-linux-docker: done, exit code $1"
  exit "$1"
}

say "machine: $(uname -srm); $(. /etc/os-release 2> /dev/null && echo "$PRETTY_NAME")"
say "cpus $(nproc), memory $(free -g | awk '/Mem:/ { print $2 " GiB, available " $7 " GiB" }')"
if [ -d /sys/module/nbd ]; then
  say "the nbd module is already loaded (or built in); it stays loaded"
elif module=$(find "/lib/modules/$KERNEL" -name 'nbd.ko*' 2> /dev/null | head -1) && [ -n "$module" ]; then
  say "nbd module for kernel $KERNEL: $module"
else
  say "no nbd module for kernel $KERNEL; nothing was run"
  done_with 2
fi
if ! docker info > /dev/null 2>&1; then
  say "docker is not usable by $(id -un) without a password; nothing was run"
  done_with 3
fi

mkdir -p "$OUT" && OUT=$(cd "$OUT" && pwd)
# The cache file and the test data, with 2 GiB to spare.
need=$((($(numfmt --from=iec "${CACHE_SIZE:-1536M}") >> 20) + ${DATA_MIB:-384} + 2048))
free=$(df --output=avail -B1M "$OUT" | tail -n 1 | tr -d ' ')
say "results in $OUT ($free MiB free there; the test needs about $need MiB while it runs)"
if [ "$free" -lt "$need" ]; then
  say "not enough free space in $OUT; nothing was run"
  done_with 4
fi

mounts=(-v /dev:/dev -v /lib/modules:/lib/modules:ro -v "$ROOT":/src:ro -v "$OUT":/out)
if [ -n "${NAS_SETTINGS:-}" ]; then
  NAS_SETTINGS=$(readlink -f "$NAS_SETTINGS")
  secret=$(sed -n 's/^ *nas_chap_secret_file *= *//p' "$NAS_SETTINGS" | sed 's/ *$//')
  mounts+=(-v "$NAS_SETTINGS:$NAS_SETTINGS:ro")
  case "$secret" in
    "") ;;
    /*) mounts+=(-v "$secret:$secret:ro") ;;
    *)
      say "nas_chap_secret_file in $NAS_SETTINGS must be an absolute path; nothing was run"
      done_with 1
      ;;
  esac
  say "NAS: $(sed -n 's/^ *nas_target *= *//p' "$NAS_SETTINGS") at $(sed -n 's/^ *nas_portal *= *//p' "$NAS_SETTINGS")"
fi
envs=(-e OWNER="$(id -u):$(id -g)")
for v in $PASS_VARS; do
  [ -n "${!v:-}" ] && envs+=(-e "$v=${!v}")
done

had_image=no
docker image inspect "$IMAGE" > /dev/null 2>&1 && had_image=yes
rc=0
# The machine's host name, so that the default initiator name is the one
# nasdisk uses on this machine outside the container.
docker run --rm --privileged --hostname "$(hostname)" "${mounts[@]}" "${envs[@]}" \
  "$IMAGE" bash /src/scripts/e2e-linux-docker.sh --inside || rc=$?

if [ $had_image = no ]; then docker image rm "$IMAGE" > /dev/null 2>&1 && say "removed the image $IMAGE"; fi
say "afterwards: nbd module $([ -d /sys/module/nbd ] && echo loaded || echo 'not loaded')," \
  "nbd devices attached: $(cat /sys/block/nbd*/pid 2> /dev/null | wc -l)"
[ -f "$OUT/summary.md" ] && cat "$OUT/summary.md"
done_with $rc
