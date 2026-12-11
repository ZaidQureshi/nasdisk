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

**Phase 1: read cache, writes go straight through to the NAS.** The SSD
never holds data the NAS lacks, so losing the SSD loses nothing.

**Phase 2 (on this branch, not yet tried on Windows): write-back.** A cache
created with a write log (`cache-create --log-size 8G`) completes writes
once the SSD has them and copies them to the NAS in the background, in an
order that keeps the NAS volume a valid crash state at all times. A crash
simulator checks this across power cuts of the PC at any I/O, NAS crashes
and loss of the SSD; a crash of nasdisk itself loses no completed write.
See [docs/write-back.md](docs/write-back.md). `scripts/trial-phase2.ps1`
tries it on Windows, killing serve in the middle of a copy.

- `crates/iscsi-target`: a small iSCSI target (RFC 7143) that serves one block
  device: discovery, one-way CHAP, immediate and unsolicited data, R2T,
  residuals, task management, and the SCSI block commands Windows uses
  (READ/WRITE 6/10/12/16, VERIFY, WRITE AND VERIFY, SYNCHRONIZE CACHE, UNMAP,
  INQUIRY with the VPD pages for 512e disks and thin provisioning, MODE SENSE,
  READ CAPACITY, REPORT LUNS). On Windows it can refuse connections that do
  not come from the kernel's iSCSI initiator.
- `crates/nasdisk-engine`: the cache engine. Misses are read from the NAS in
  64 KiB units and copied to the SSD in 256 KiB lines (S3-FIFO eviction);
  writes and unmaps invalidate the cached copies and go to the NAS. A clean
  shutdown saves the cache map so the next start is warm; after a crash the
  cache starts empty.
- `crates/nasdisk`: the command-line tool (below).

Planned phases: (3) hardening (a Windows service, read-ahead, a NAS
reboot check for write-back), (4) daily use.

## Using it

Everything is driven by one configuration file:

```
# The NAS volume: the iSCSI disk with this SCSI serial number.
nas_serial = 9d8a0f4ba15f000
cache_path = C:\ProgramData\nasdisk\cache.bin
cache_size = 48G
name = steam
chap_secret_file = C:\ProgramData\nasdisk\loopback-chap.txt
```

From an elevated prompt, once:

```
nasdisk list-disks                                  # find the NAS disk's serial
nasdisk chap-create  -c nasdisk.conf                # secret for the loopback login
nasdisk image-format -c nasdisk.conf --yes-destroy-data
nasdisk cache-create -c nasdisk.conf
```

Then `nasdisk serve -c nasdisk.conf` serves the disk on 127.0.0.1:3260 until
Ctrl+C or `nasdisk stop -c nasdisk.conf`. Log the Windows iSCSI initiator in
to it with one-way CHAP (user `nasdisk`, the secret from the file), and log it
out again before stopping serve. `scripts/trial-phase1.ps1` does all of this
end to end and measures it.

`nasdisk serve` takes the NAS disk offline in Windows (so nothing offers to
initialize it), and locks the cache file and the volume so that a second
process cannot use them.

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
restarts and kills.

Release builds of `nasdisk.exe` are signed with Azure Artifact Signing; see
[docs/signing.md](docs/signing.md).

## The Phase 0 spike target

```
target/release/nasdisk spike-target --size 8G -v
```

This serves an 8 GiB RAM disk as `iqn.2026-12.local.nasdisk:spike` on
127.0.0.1:3260 with no authentication, to measure the loopback path. Its
contents vanish when the process stops.

## Safety

A misconfigured iSCSI connection can attach the wrong disk. nasdisk finds
the NAS disk by serial number and refuses anything that is not on the iSCSI
bus; `image-format` shows what is on the volume and writes nothing without
`--yes-destroy-data`. The scripts identify disks by vendor, serial number and
size and refuse to touch anything else. The disk nasdisk serves has the
vendor `NASDISK` and a serial number derived from the volume's UUID.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
