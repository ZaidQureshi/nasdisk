# Phase 0 proofs for Linux and macOS

Small throwaway programs that test the risky parts of the Linux and macOS
design before any real code depends on them. They are a separate Cargo
workspace, so the release build and the main CI never build them. They will
be deleted once the real frontends exist.

| Proof | What it answers | Where it runs |
|---|---|---|
| `nbd-proof` | Can a user-mode program serve a disk through the Linux kernel's own NBD driver, with no listening port, and take the device back after a crash without an unmount? How fast is it? | GitHub's x86-64 and ARM64 Linux runners, then a real ARM64 machine |
| `nfs-proof` | Can macOS mount a disk image that a user-mode NFSv3 server exports over a root-only Unix socket? Do APFS flushes reach the server as NFS COMMITs? Does the volume survive a server restart and a long pause? How fast is it? | GitHub's macOS 15, 26 and 27 runners (Apple silicon), plus a Linux client check |
| `iscsi-proof` | Can a small user-mode iSCSI initiator (sharing the target's PDU and CHAP code) log in to the NAS, read and write, survive a dropped connection, and fence an old session by logging in again with its ISID? How fast is it? | Self-test against this repository's target on Linux, macOS and Windows runners, then one run from a PC against the NAS test volume |

## nbd-proof

`nbd-proof attach` creates Unix socket pairs, hands one end of each to the
kernel over generic netlink (`NBD_CMD_CONNECT`) and serves the NBD
transmission protocol on the other end, from a file. `nbd-proof reattach`
hands new sockets to a device whose server died (`NBD_CMD_RECONFIGURE`).

`scripts/nbd-proof.sh` runs the whole proof as root and writes a summary:

```sh
cd proofs && cargo build --release
sudo modprobe nbd
sudo scripts/nbd-proof.sh target/release/nbd-proof /tmp/nbd-proof-results
```

It formats the served disk with ext4, kills the server during copies, holds
requests for 45 seconds, lets a dead-connection timeout expire and measures
speed with `fio`. The served disk lives in `/dev/shm`; nothing else on the
machine is touched.

On a machine where nothing should be installed, `scripts/nbd-proof-docker.sh`
runs the same proof in a throwaway privileged Docker container that brings
Rust, `fio` and e2fsprogs. The machine needs only Docker and an nbd module
for its running kernel; the container loads the module if needed and
unloads it again at the end:

```sh
proofs/scripts/nbd-proof-docker.sh ../nbd-results
```

## nfs-proof

`nfs-proof serve` is a minimal NFSv3 server (with MOUNT v3 and a port mapper
stub) that exports one file, `disk.img`, from a fixed-size store. It listens
on a Unix socket (mode 600) and, for comparison, on a loopback TCP port. A
control socket lets the test script read counters, make the server answer
"try again later" (`NFS3ERR_JUKEBOX`) for a while, or slow every request
down. With `--volatile-unstable yes` it keeps unstable writes in memory until
a COMMIT, so a server restart loses exactly what the client never committed,
the way a real write-back server would.

`scripts/nfs-proof-macos.sh` runs the macOS proof as root:

```sh
cd proofs && cargo build --release
sudo scripts/nfs-proof-macos.sh target/release/nfs-proof /tmp/nfs-proof-results
```

It mounts the export with `mount_nfs` over the Unix socket, attaches
`disk.img` as a raw disk with `diskutil image attach` (or `hdiutil` where that
is missing), formats it APFS, copies and verifies files across a full detach
and re-attach, checks which `fsync` variants turn into COMMITs, kills and
restarts the server during a copy, pauses it for 60 seconds, measures speed,
and runs the server as a LaunchDaemon that ejects the volume when launchd
stops it. Everything lives under `/private/tmp/nfsproof`; the script
unmounts and removes it at the end.

`scripts/nfs-proof-linux.sh` checks the same server from the Linux kernel's
NFS client, as a second opinion on the protocol code.

## iscsi-proof

`iscsi-proof run` logs in to a target with one-way CHAP and checks, in
order: the volume's identity and limits (READ CAPACITY, VPD pages, write
cache), reads, writes with SYNCHRONIZE CACHE and FUA read back block by
block, UNMAP, NOP keep-alive over an idle period, a dropped connection
followed by a new login, fencing (a second login with the first session's
ISID must stop the first session's writes, RFC 7143 session
reinstatement), and speed.

It writes only with `--write yes` and a matching `--expect-serial`, and
only to a scratch range (256 MiB from the middle of the volume by
default) that it saves to the results folder first and writes back at
the end. If a run dies in between, `iscsi-proof restore --backup
DIR/scratch-backup.bin` (with the same login options) writes it back.

`iscsi-proof selftest` runs every step against this repository's own
target in memory, with CHAP. That target does not reinstate sessions, so
there the fence step reports INFO and shows what happens without a fence.

From Windows, `scripts/iscsi-proof-windows.ps1` builds the proof and runs
it with the NAS settings the trial scripts use (`scripts/trial.local.psd1`).
