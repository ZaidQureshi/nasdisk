# nasdisk app

A window for using nasdisk: it lists the drives on this computer with their
state, cache and write log, mounts and unmounts them, shows a drive's
settings, and walks through adding a drive in five steps (the NAS, the
volume, where the cache goes and how big, the drive letter or folder, and a
review before anything changes).

**Work in progress.** Today the app lists drives, mounts, unmounts, shows a
drive's settings, and finds the volumes a NAS offers (Add a drive's first
two steps). Setting up a drive, resizing its cache, growing it and
removing it come next; until then the app says so, and
[docs/install.md](../docs/install.md) has the commands. Try every screen
with `--demo`, which shows made-up drives and changes nothing.

```
cargo run --release -- --demo
```

## How it works

The app never has administrator rights. It reads through nasdisk commands
that need none (`nasdisk drives --json`, `nasdisk local-disks --json`,
`nasdisk nas-find --json`, which gets the CHAP secret on its standard
input) and the status file each drive's service rewrites every second. Each change
runs nasdisk once with administrator rights, which the system asks for:
User Account Control on Windows, polkit (`pkexec`) on Linux, the password
dialog on macOS.

It runs the `nasdisk` beside it, else the one `NASDISK_BIN` names, else the
installed one (`C:\Program Files\nasdisk\nasdisk.exe`,
`/usr/local/bin/nasdisk`), else the one on the `PATH`.

## Third-party code

nasdisk itself (the command line program and the service) uses only Rust's
standard library. The app is a workspace of its own, with its own
`Cargo.lock`, so the window's libraries stay here: [egui](https://github.com/emilk/egui)
and what it draws with (wgpu: Direct3D 12 on Windows, Metal on macOS,
Vulkan on Linux, or the CPU where there is no graphics card), plus serde
for reading what nasdisk prints. CI checks that each of them is under an
open source licence (`scripts/check-licences.py app/Cargo.toml`).

The app draws its text with [Inter](https://github.com/rsms/inter) 4.0,
under the SIL Open Font License 1.1 ([fonts/LICENSE-Inter.txt](fonts/LICENSE-Inter.txt)).
egui's own fonts are left out: one of them is under the Ubuntu Font
Licence, which is not an open source licence.

## Tests

```
cargo test
```

`tests/ui.rs` clicks through the window against the demo, without a screen,
and compares a screenshot of each screen with `tests/snapshots` on Linux
(other systems draw text slightly differently). After a change to how a
screen looks, `UPDATE_SNAPSHOTS=force cargo test` draws them again; look at
them before committing. On Linux the tests need a Vulkan driver, which
`mesa-vulkan-drivers` provides on the CPU.

With `NASDISK_BIN` naming a built nasdisk, one test also checks that the
app reads what the real `nasdisk drives`, `nasdisk local-disks` and
`nasdisk nas-find` print (against `nasdisk ram-target` as the NAS).
