#!/usr/bin/env bash
# Builds nasdisk in a throwaway Docker container, for a Linux machine
# without Rust:
#
#   scripts/build-linux-docker.sh [out dir]
#
# The program lands in OUT/nasdisk (default: target/docker in the clone),
# owned by the caller. The container builds from a copy of the sources, so
# the clone is only read. IMAGE picks the build system (default
# ubuntu:24.04; ubuntu:22.04 makes a program that also runs on older
# systems, as the release builds do). The image is removed at the end if it
# wasn't on the machine before. The last line printed is
# "build-linux-docker: done, exit code N" (3: docker needs a password).
set -uo pipefail

say() { echo "[$(date +%T)] $*"; }

# --- Inside the container ----------------------------------------------------
if [ "${1:-}" = --inside ]; then
  trap 'chown -R "$OWNER" /out 2> /dev/null' EXIT
  export DEBIAN_FRONTEND=noninteractive
  say "installing the build tools in the container"
  apt-get update -qq > /dev/null &&
    apt-get install -y -qq --no-install-recommends ca-certificates curl gcc libc6-dev > /dev/null ||
    { say "apt-get failed"; exit 10; }
  curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal > /dev/null 2>&1 ||
    { say "installing Rust failed"; exit 11; }
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
  mkdir -p /work && tar -C /src --exclude=target -cf - Cargo.toml Cargo.lock crates | tar -C /work -xf - ||
    { say "copying the sources failed"; exit 12; }
  say "building nasdisk with $(rustc --version)"
  (cd /work && CARGO_TARGET_DIR=/build cargo build -q --release --locked -p nasdisk) ||
    { say "the build failed"; exit 12; }
  cp /build/release/nasdisk /out/nasdisk
  exit 0
fi

# --- On the machine ------------------------------------------------------------
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/target/docker}
IMAGE=${IMAGE:-ubuntu:24.04}
done_with() {
  say "build-linux-docker: done, exit code $1"
  exit "$1"
}

if ! docker info > /dev/null 2>&1; then
  say "docker is not usable by $(id -un) without a password; nothing was built"
  done_with 3
fi
mkdir -p "$OUT" && OUT=$(cd "$OUT" && pwd)
rm -f "$OUT/nasdisk"
had_image=no
docker image inspect "$IMAGE" > /dev/null 2>&1 && had_image=yes
say "building $(git -C "$ROOT" describe --always --dirty 2> /dev/null || echo "the sources in $ROOT") in $IMAGE"
rc=0
docker run --rm -v "$ROOT":/src:ro -v "$OUT":/out -e OWNER="$(id -u):$(id -g)" "$IMAGE" \
  bash /src/scripts/build-linux-docker.sh --inside || rc=$?
if [ $had_image = no ]; then docker image rm "$IMAGE" > /dev/null 2>&1 && say "removed the image $IMAGE"; fi
if [ $rc = 0 ]; then say "built $OUT/nasdisk: $("$OUT/nasdisk" --version 2>&1)"; fi
done_with $rc
