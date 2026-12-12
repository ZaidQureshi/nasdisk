#!/usr/bin/env bash
# Fails if a Linux program needs a newer glibc than MAX, so that a release
# build still runs on the oldest systems it is meant for:
#
#   scripts/check-glibc.sh PROGRAM MAX       (for example: 2.34)
set -euo pipefail
prog=$1
max=$2
need=$(objdump -T "$prog" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -uV | tail -n 1)
libs=$(objdump -p "$prog" | awk '/NEEDED/ { printf " %s", $2 }')
echo "$prog needs glibc $need or newer, and the libraries$libs"
if [ "$(printf '%s\n%s\n' "$need" "$max" | sort -V | tail -n 1)" != "$max" ]; then
  echo "that is newer than glibc $max: build it on an older system" >&2
  exit 1
fi
