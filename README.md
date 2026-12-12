# nasdisk

nasdisk gives a computer one ordinary local disk that is really stored on a
NAS, with a local SSD acting as a transparent read and write cache in front
of it. The NAS keeps the capacity; the SSD gives you local speed for
whatever you use most. It runs on Windows, Linux and macOS.

All of it runs in user mode, with no third-party kernel driver or kernel
extension. On Windows, Secure Boot, Memory Integrity (HVCI) and
anti-cheat software are unaffected. Each system gets the disk through a
driver it already has:

```
 Windows: apps ── NTFS ── Microsoft iSCSI Initiator (inbox) ── 127.0.0.1 ──┐
 Linux:   apps ── ext4 ── kernel NBD driver (in-tree) ── a socket pair ────┤
 macOS:   apps ── APFS ── disk image driver ── NFS on a root-only socket ──┤
                                                                           ▼
                       nasdisk serve: the same engine on every system
                         ├─ SSD write log + read cache (file or partition)
                         └─ NAS: an iSCSI volume on TrueNAS (a sparse zvol)
```

On Windows, nasdisk reaches the NAS volume through Windows' own iSCSI
initiator; on Linux and macOS it logs in to it with an iSCSI initiator
built into it. On Linux and macOS nothing listens on a network port; on
Windows the loopback target listens on 127.0.0.1 only.

## Status

Early software, in daily use by its author on Windows. Version 0.1 has:

- **A read cache** on the SSD: misses are read from the NAS in 64 KiB units
  and kept in 256 KiB lines (S3-FIFO eviction). A clean shutdown saves the
  cache map, so the next start is warm.
- **Write-back** (optional): writes complete once the SSD's write log has
  them and are copied to the NAS in the background, in an order that keeps
  the NAS volume a valid crash state at all times. A crash simulator checks
  this across power cuts at any I/O, NAS crashes and loss of the SSD. See
  [docs/write-back.md](docs/write-back.md). Without a write log the cache
  is write-through and the SSD never holds data the NAS lacks.
- **A service** that serves the drive from boot, logs in to the NAS
  itself, survives NAS reboots and network drops, hands the drive over
  cleanly at shutdown, restarts after a crash without the drive going
  away, and reports through a status command and its log (on Windows
  also the event log and alerts).
- TRIM all the way to the NAS, so deleted files free pool space.

| | Windows | Linux | macOS |
| --- | --- | --- | --- |
| Versions | 10 and 11, x64 | 5.15 or newer, x86-64 and ARM64 | 15 or newer, Apple silicon and Intel |
| The disk | an iSCSI disk, from the inbox initiator over 127.0.0.1 | `/dev/nbdN`, through the kernel's NBD driver | `/dev/diskN`, a disk image macOS attaches from serve's own NFS server |
| Service | Windows service | systemd unit, and a mount unit | LaunchDaemon |
| State | in daily use | experimental: tested in CI and on a real ARM64 machine with a TrueNAS volume, restarts with the drive in use included | experimental: tested in CI on GitHub's macOS 15, 26 and 27 machines (virtual); not yet on a real Mac |
| Guide | [docs/install.md](docs/install.md) | [docs/linux.md](docs/linux.md) | [docs/macos.md](docs/macos.md) |

Only TrueNAS has been tested as the NAS. More on how the Windows service
rides out outages, restarts and shutdowns: [docs/hardening.md](docs/hardening.md).

## Install

Download the program for your system from the
[releases](https://github.com/ZaidQureshi/nasdisk/releases) and follow its
guide: a zvol and iSCSI share on the NAS, a configuration file, and
`nasdisk service install`.

- Windows: `nasdisk-vX.Y.Z-windows-x64.zip`, with a signed `nasdisk.exe`;
  [docs/install.md](docs/install.md).
- Linux: `nasdisk-vX.Y.Z-linux-x86_64.tar.gz` or
  `nasdisk-vX.Y.Z-linux-arm64.tar.gz` (glibc 2.34 or newer);
  [docs/linux.md](docs/linux.md).
- macOS: `nasdisk-vX.Y.Z-macos-universal.tar.gz`, one program for Apple
  silicon and Intel, signed ad hoc (there is no Apple Developer ID yet);
  [docs/macos.md](docs/macos.md).

Every download is listed in `SHA256SUMS.txt` and carries a GitHub build
provenance attestation ([docs/releasing.md](docs/releasing.md) shows how to
check them).

## Using it

Everything is driven by one configuration file per drive. On Windows:

```
name = games
nas_serial = 0123456789abcdef           # the NAS volume's SCSI serial
nas_target = iqn.2005-10.org.freenas.ctl:games
nas_portal = 192.0.2.10
nas_chap_user = mypc
nas_chap_secret_file = nas-chap.txt
cache_path = games-cache.bin
cache_size = 64G
log_size = 8G                           # 0 for a write-through cache
chap_secret_file = games-chap.txt       # Windows only: the loopback login
```

The Linux and macOS guides show theirs, which are the same but for
`chap_secret_file`. The main commands (`nasdisk --help` lists them all; on
Linux and macOS run them with `sudo`):

```
nasdisk list-disks                                   # Windows: find the NAS disk's serial
nasdisk chap-create  -c games.conf                   # Windows: loopback login secret
nasdisk image-format -c games.conf --yes-destroy-data
nasdisk cache-create -c games.conf
nasdisk service install -c games.conf --start        # serve from boot
nasdisk status -c games.conf
nasdisk stop   -c games.conf
nasdisk detach -c games.conf                         # write everything back, release
```

`nasdisk serve -c games.conf` serves the disk in a console instead of as a
service, until Ctrl+C or `nasdisk stop`.

## Code

- `crates/iscsi-target`: a small iSCSI target (RFC 7143) that serves one block
  device: discovery, one-way CHAP, immediate and unsolicited data, R2T,
  residuals, task management, and the SCSI block commands Windows uses
  (READ/WRITE 6/10/12/16, VERIFY, WRITE AND VERIFY, SYNCHRONIZE CACHE, UNMAP,
  INQUIRY with the VPD pages for 512e disks and thin provisioning, MODE SENSE,
  READ CAPACITY, REPORT LUNS). On Windows it can refuse connections that do
  not come from the kernel's iSCSI initiator.
- `crates/iscsi-initiator`: a small iSCSI initiator (RFC 7143) for one LUN,
  with one session and one connection and one-way CHAP, that nasdisk uses
  to reach the NAS on Linux and macOS.
- `crates/nasdisk-engine`: the cache engine, write log, writeback and the
  crash simulator.
- `crates/nasdisk`: the command-line tool; the Windows, systemd and launchd
  services; and the Linux NBD and macOS NFS front ends.
- `scripts/`:
  - end-to-end tests of the drive and its service on Linux
    (`e2e-linux-*.sh`, including a machine restart with the drive in use)
    and macOS (`e2e-macos-*.sh`), with `nasdisk ram-target` standing in
    for the NAS; see [docs/linux.md](docs/linux.md) and
    [docs/macos.md](docs/macos.md);
  - PowerShell trials that test nasdisk end to end on a real Windows PC
    against a TrueNAS test LUN (`trial-*.ps1`; copy
    `trial.local.example.psd1` to `trial.local.psd1` for your NAS's
    settings, and put [DiskSpd](https://github.com/microsoft/diskspd) in
    `tools/diskspd`), and a loopback benchmark (`bench-loopback.ps1`);
  - the libiscsi test suite runner, the local signing script, and helpers
    for the Linux release build.

## Building

Rust 1.81 or newer, no dependencies outside the standard library. On
Windows, the MSVC toolchain and the Visual Studio Build Tools (C++ workload)
are needed; on macOS, the Xcode command line tools.

```
cargo build --release
cargo test
scripts/e2e-libiscsi.sh     # Linux, with the libiscsi tools installed
```

The tests include end-to-end runs of `nasdisk serve` (Linux): a small
initiator writes and reads at random against a model of the disk across clean
restarts and kills. CI runs the tests on Windows, Linux (x86-64 and ARM64)
and macOS, the Linux and macOS end-to-end tests of the drive and its
service, and a restart of a Linux virtual machine with the drive in use.
Releases are built, signed and published by GitHub Actions; see
[docs/releasing.md](docs/releasing.md).

`nasdisk ram-target --size 8G` serves a RAM disk with no authentication
on 127.0.0.1:3260, to measure the loopback path on its own, or to stand in
for the NAS in tests.

## Safety

A misconfigured iSCSI connection can attach the wrong disk. On Windows,
nasdisk finds the NAS disk by serial number and refuses anything that is
not on the iSCSI bus; on Linux and macOS, its initiator refuses a LUN
whose serial number is not `nas_serial`. `image-format` shows what is on
the volume and writes nothing without `--yes-destroy-data`. On Windows
the disk nasdisk serves has the vendor `NASDISK` and a serial number
derived from the volume's UUID, and the trial scripts identify disks by
vendor, serial number and size and refuse to touch anything else.

Share each NAS volume with one computer only: two computers using the same
volume destroy its contents.

## Reporting problems

Bugs and questions: [GitHub issues](https://github.com/ZaidQureshi/nasdisk/issues).
Security problems: see [SECURITY.md](SECURITY.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
