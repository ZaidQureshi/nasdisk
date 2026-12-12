# nasdisk app

A window for using nasdisk: it lists the drives on this computer with their
state, cache and write log, mounts and unmounts them, shows a drive's
settings, and walks through adding a drive in five steps (the NAS, the
volume, where the cache goes and how big, the drive letter or folder, and a
review before anything changes).

**Work in progress.** On Windows the app lists drives, mounts and unmounts
them, shows a drive's settings, sets a drive up (Add a drive), and gives a
drive a cache of another size or on another disk, grows it once its
volume is bigger on the NAS, or removes it (Manage). On Linux and macOS it
lists, mounts and unmounts; setting drives up, resizing caches, growing
and removing drives there come later ([docs/linux.md](../docs/linux.md) and
[docs/macos.md](../docs/macos.md) have the commands). Try every screen
with `--demo`, which shows made-up drives and changes nothing.

```
cargo run --release -- --demo
```

## Installing

The Windows release has the app beside `nasdisk.exe`. Run from where it
was unzipped, the app offers **Install nasdisk**: one run of `nasdisk
app-install` with administrator rights copies nasdisk and the app to
`C:\Program Files\nasdisk`, adds nasdisk to the Start menu and to
Installed apps, and the app offers to switch to the installed copy. Over
an older version, a nasdisk.exe that a mounted drive still runs moves
aside (Windows lets a running program's file be renamed, not replaced):
the drive keeps running it until it is unmounted, and Windows deletes it
when it restarts.

Uninstall in Installed apps opens the app at Uninstall nasdisk
(`nasdisk-app --uninstall`). Once the drives are removed, it runs `nasdisk
app-uninstall`, which takes the entries away and deletes the programs (the
ones in use, the app and nasdisk itself, when Windows restarts).

## How it works

The app never has administrator rights. It reads through nasdisk commands
that need none (`nasdisk drives --json`, `nasdisk local-disks --json`,
`nasdisk nas-find --json`, which gets the CHAP secret on its standard
input) and the status file each drive's service rewrites every second. Each change
runs nasdisk once with administrator rights, which the system asks for:
User Account Control on Windows, polkit (`pkexec`) on Linux, the password
dialog on macOS.

Setting a drive up, resizing its cache, growing it and removing it are one
such run each: `nasdisk setup`, `nasdisk resize-cache`, `nasdisk grow` and
`nasdisk remove`, which take a request of `key = value` lines (`nasdisk
--help` lists them). On Windows the app makes a pipe that only
administrators can open, starts `nasdisk setup --pipe NAME` through User
Account Control, checks that the program at the other end is the one it
started, sends the request (the CHAP secret never goes on a command line)
and shows each step as nasdisk reports it. nasdisk checks every value
again, looks at the volume itself, chooses every path, and undoes what it
did if a step fails. A new cache starts empty: `resize-cache` writes
everything back to the NAS first (refused while a program has a file open
on the drive), makes the new cache, and mounts the drive again if it was
mounted. `grow` unmounts the drive, has Windows read the NAS volume's size
again, makes the drive as big as the volume (`nasdisk image-grow`; what
it holds stays, and its cache stays warm), mounts it and grows its
partition and file system.

Mounting and unmounting ask for nothing on Windows for the account that
set the drive up: setup lets that account (the one running the app at the
other end of the pipe) start the drive's service, send it nasdisk's stop
request and read its settings, so the app runs `nasdisk mount` and
`nasdisk unmount` as that account. `nasdisk drives --json` says for which
drives this works (`mount_without_admin`). For a drive set up by hand or by
another account, mounting goes through User Account Control, and Manage
offers `nasdisk allow-mount`, which asks once and gives the account the
same permission.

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
`nasdisk nas-find` print (against `nasdisk ram-target` as the NAS), and on
Windows, when the tests run as an administrator (as on CI, where no prompt
appears), another sends `nasdisk setup`, `remove`, `mount`, `unmount` and
`allow-mount` requests through the pipe. The setup itself, on a real
Windows iSCSI initiator, is tested end to end by
`scripts/e2e-windows-setup.ps1`, which also mounts and unmounts the drive
as the same account without its administrator rights, resizes its cache
and moves it to another disk, grows it after the stand-in NAS's volume
grows, installs nasdisk over the nasdisk.exe the drive runs (checking the
Start menu and Installed apps entries) and uninstalls it.

Releases carry THIRD-PARTY-NOTICES.txt beside the app: the licence texts of
every crate it is built from, and of the font, from
`scripts/third-party-notices.py`.
