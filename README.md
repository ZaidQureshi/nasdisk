# nasdisk

nasdisk gives a Windows PC one ordinary local disk that is really stored on a
NAS, with a local SSD acting as a transparent read and write cache in front of
it. The NAS keeps the capacity; the SSD gives you local speed for whatever you
use most.

It runs entirely in user mode and needs no third-party kernel driver, so
Secure Boot, Memory Integrity (HVCI) and anti-cheat software are unaffected:

```
 Windows apps ── NTFS volume ── Microsoft iSCSI Initiator (inbox, signed)
                                     │  127.0.0.1:3260
                                     ▼
                     nasdisk service: our own iSCSI target
                       ├─ SSD write log + read cache (partition or file)
                       └─ NAS backend: an iSCSI LUN on TrueNAS (a sparse zvol)
```

## Status

Early software, in daily use by its author. Version 0.1 has:

- **A read cache** on the SSD: misses are read from the NAS in 64 KiB units
  and kept in 256 KiB lines (S3-FIFO eviction). A clean shutdown saves the
  cache map, so the next start is warm.
- **Write-back** (optional): writes complete once the SSD's write log has
  them and are copied to the NAS in the background, in an order that keeps
  the NAS volume a valid crash state at all times. A crash simulator checks
  this across power cuts at any I/O, NAS crashes and loss of the SSD. See
  [docs/write-back.md](docs/write-back.md). Without a write log the cache
  is write-through and the SSD never holds data the NAS lacks.
- **A Windows service** that starts at boot, logs in to the NAS itself,
  survives NAS reboots and network drops, dismounts cleanly at shutdown,
  and reports through a status command, the event log and alerts. See
  [docs/hardening.md](docs/hardening.md).
- TRIM all the way to the NAS, so deleted files free pool space.

Only TrueNAS has been tested as the NAS, and only x64 Windows 10 and 11.
Linux (x86-64 and ARM64) and macOS (15 or newer) are clients too, and
experimental: nasdisk logs in to the NAS with an iSCSI initiator built
into it, and gives the drive to Linux through the kernel's NBD driver and
to macOS as a disk image from its own NFS server, with a service (systemd,
launchd) that serves it from boot. See [docs/linux.md](docs/linux.md) and
[docs/macos.md](docs/macos.md).

## Install

Download the signed `nasdisk.exe` from the
[releases](https://github.com/ZaidQureshi/nasdisk/releases) and follow
[docs/install.md](docs/install.md): a zvol and iSCSI share on the NAS, a
configuration file, and `nasdisk service install`.

## Using it

Everything is driven by one configuration file per drive:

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
chap_secret_file = games-chap.txt
```

The main commands (`nasdisk --help` lists them all):

```
nasdisk list-disks                                   # find the NAS disk's serial
nasdisk chap-create  -c games.conf                   # loopback login secret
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
- `crates/nasdisk-engine`: the cache engine, write log, writeback and the
  crash simulator.
- `crates/nasdisk`: the command-line tool and Windows service.
- `scripts/`: PowerShell trials that test nasdisk end to end on a real
  Windows PC against a TrueNAS test LUN (`trial-*.ps1`; copy
  `trial.local.example.psd1` to `trial.local.psd1` for your NAS's settings,
  and put [DiskSpd](https://github.com/microsoft/diskspd) in `tools/diskspd`),
  a loopback benchmark (`bench-loopback.ps1`), the libiscsi test suite
  runner, and the local signing script.

## Building

Rust 1.81 or newer, no dependencies outside the standard library. On
Windows, the MSVC toolchain and the Visual Studio Build Tools (C++ workload)
are needed.

```
cargo build --release
cargo test
scripts/e2e-libiscsi.sh     # Linux, with the libiscsi tools installed
```

The tests include end-to-end runs of `nasdisk serve` (Linux): a small
initiator writes and reads at random against a model of the disk across clean
restarts and kills. Releases are built, signed and published by GitHub
Actions; see [docs/releasing.md](docs/releasing.md).

`nasdisk ram-target --size 8G` serves a RAM disk with no authentication
on 127.0.0.1:3260, to measure the loopback path on its own.

## Safety

A misconfigured iSCSI connection can attach the wrong disk. nasdisk finds
the NAS disk by serial number and refuses anything that is not on the iSCSI
bus; `image-format` shows what is on the volume and writes nothing without
`--yes-destroy-data`. The scripts identify disks by vendor, serial number and
size and refuse to touch anything else. The disk nasdisk serves has the
vendor `NASDISK` and a serial number derived from the volume's UUID.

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
