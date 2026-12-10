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

**Phase 0 (spike).** Nothing here caches anything yet. The repository has:

- `crates/iscsi-target`: a small iSCSI target (RFC 7143) that serves one block
  device: login without CHAP, discovery, immediate and unsolicited data,
  R2T, residuals, task management, and the SCSI block commands Windows uses
  (READ/WRITE 6/10/12/16, VERIFY, WRITE AND VERIFY, SYNCHRONIZE CACHE, UNMAP,
  INQUIRY with the VPD pages for 512e disks and thin provisioning, MODE SENSE,
  READ CAPACITY, REPORT LUNS). It passes the relevant parts of the libiscsi
  compliance suite (`iscsi-test-cu`).
- `crates/nasdisk`: the command-line tool. For now it has one subcommand,
  `spike-target`, which serves a RAM disk so the loopback path through the
  Windows initiator can be measured.

Planned phases: (1) read cache with write-through, (2) write-back through a
crash-safe SSD log, with a crash simulator, (3) hardening, (4) daily use.

## Building

Rust 1.81 or newer. On Windows, the MSVC toolchain and the Visual Studio Build
Tools (C++ workload) are needed.

```
cargo build --release
cargo test
```

## Trying the spike target

```
target/release/nasdisk spike-target --size 8G -v
```

This serves an 8 GiB RAM disk as `iqn.2026-12.local.nasdisk:spike` on
127.0.0.1:3260 with no authentication. Only bind it to the loopback address.
Its contents vanish when the process stops.

On Linux you can poke at it with the libiscsi tools:

```
iscsi-inq iscsi://127.0.0.1:3260/iqn.2026-12.local.nasdisk:spike/0
iscsi-test-cu -t SCSI.Write10 iscsi://127.0.0.1:3260/iqn.2026-12.local.nasdisk:spike/0
```

Run `nasdisk spike-target --help` for the tuning options (data segment and
burst sizes, queue depth).

## Safety

A misconfigured iSCSI connection can attach the wrong disk. Scripts in this
repository identify disks by vendor, product and serial number
(`NASDISK` / `nasdisk spike` / `NASDISKSPIKE0001` for the spike target) and
refuse to touch anything else.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
