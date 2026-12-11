#!/usr/bin/env bash
# Runs the NBD proof (nbd-proof.sh) in a throwaway privileged Docker
# container, for a Linux machine on which nothing should be installed: the
# container brings Rust, fio and e2fsprogs, and the machine needs only Docker
# and an nbd module for its running kernel.
#
#   proofs/scripts/nbd-proof-docker.sh [results dir]
#
# The container sees the machine's /dev (the nbd device nodes appear there
# when the module loads) and /lib/modules (read-only). It loads the nbd
# module if it isn't loaded, and unloads it at the end if it loaded it. The
# served disk lives in a 4 GiB tmpfs of the container and the test data in
# the container's own layer, so both go with the container. The results land
# in the results dir (default: nbd-results beside the repository), owned by
# the calling user. The image is removed at the end if it wasn't on the
# machine before. The last line printed is "nbd-proof-docker: done, exit
# code N".
set -uo pipefail

say() { echo "[$(date +%T)] $*"; }

# --- Inside the container ----------------------------------------------------
if [ "${1:-}" = --inside ]; then
  trap 'chown -R "$OWNER" /out 2> /dev/null' EXIT
  export DEBIAN_FRONTEND=noninteractive
  say "installing the build and test tools in the container"
  apt-get update -qq > /dev/null &&
    apt-get install -y -qq --no-install-recommends ca-certificates curl gcc libc6-dev \
      fio e2fsprogs kmod util-linux procps python3 > /dev/null || { say "apt-get failed"; exit 10; }
  if ! command -v cargo > /dev/null; then
    if [ ! -f "$HOME/.cargo/env" ]; then
      curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal > /dev/null 2>&1 ||
        { say "installing Rust failed"; exit 11; }
    fi
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
  fi
  # A copy, so that the build writes nothing into the caller's clone.
  mkdir -p /work && tar -C /src --exclude=target -cf - Cargo.toml crates proofs | tar -C /work -xf - ||
    { say "copying the sources failed"; exit 12; }
  say "building nbd-proof with $(rustc --version)"
  (cd /work/proofs && CARGO_TARGET_DIR=/build cargo build -q --release -p nbd-proof) ||
    { say "the build failed"; exit 12; }
  loaded=no
  if [ ! -d /sys/module/nbd ]; then
    modprobe nbd || { say "modprobe nbd failed"; exit 13; }
    loaded=yes
    say "loaded the nbd module"
  fi
  rc=0
  STORE=/store/nbd-proof.img /work/proofs/scripts/nbd-proof.sh /build/release/nbd-proof /out || rc=$?
  if [ $loaded = yes ]; then
    sleep 2
    if rmmod nbd; then say "unloaded the nbd module"; else say "could not unload the nbd module"; fi
  fi
  exit $rc
fi

# --- On the machine ------------------------------------------------------------
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT=${1:-$ROOT/../nbd-results}
IMAGE=${IMAGE:-ubuntu:24.04}
KERNEL=$(uname -r)

say "machine: $(uname -srm); $(. /etc/os-release 2> /dev/null && echo "$PRETTY_NAME")"
say "cpus $(nproc), memory $(free -g | awk '/Mem:/ { print $2 " GiB, available " $7 " GiB" }')"
if [ -d /sys/module/nbd ]; then
  say "the nbd module is already loaded (or built in); it stays loaded"
elif module=$(find "/lib/modules/$KERNEL" -name 'nbd.ko*' 2> /dev/null | head -1) && [ -n "$module" ]; then
  say "nbd module for kernel $KERNEL: $module"
else
  say "no nbd module for kernel $KERNEL; nothing was run"
  say "nbd-proof-docker: done, exit code 2"
  exit 2
fi
if ! docker info > /dev/null 2>&1; then
  say "docker is not usable by $(id -un) without a password; nothing was run"
  say "nbd-proof-docker: done, exit code 3"
  exit 3
fi
had_image=no
docker image inspect "$IMAGE" > /dev/null 2>&1 && had_image=yes

mkdir -p "$OUT" && OUT=$(cd "$OUT" && pwd)
say "results in $OUT"

rc=0
docker run --rm --privileged --network host \
  -v /dev:/dev -v /lib/modules:/lib/modules:ro \
  --tmpfs /store:rw,size=4g \
  -v "$ROOT":/src:ro -v "$OUT":/out \
  -e OWNER="$(id -u):$(id -g)" -e FIO_SECS="${FIO_SECS:-15}" \
  "$IMAGE" bash /src/proofs/scripts/nbd-proof-docker.sh --inside || rc=$?

if [ $had_image = no ]; then docker image rm "$IMAGE" > /dev/null 2>&1 && say "removed the image $IMAGE"; fi
say "afterwards: nbd module $([ -d /sys/module/nbd ] && echo loaded || echo 'not loaded')," \
  "nbd devices connected: $(cat /sys/block/nbd*/pid 2> /dev/null | wc -l)"
say "nbd-proof-docker: done, exit code $rc"
exit $rc
