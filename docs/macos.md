# nasdisk on macOS (experimental)

On macOS, nasdisk logs in to the NAS volume itself, with an iSCSI
initiator built into it, and gives the disk to macOS as `/dev/diskN`: it
runs a small NFS server of its own on a private socket, mounts it with
macOS's NFS client, and has macOS attach the one file there, `disk.img`,
as a raw disk image. The volumes on it mount under `/Volumes` and show up
in Finder as an external disk. There is no kernel extension, nothing to
allow in System Settings, and nothing listens on any network port.

```
 programs ── APFS ── /dev/diskN (macOS's disk image driver)
                         │  disk.img, over NFS on a socket only root can open
                         ▼
                 nasdisk serve
                   ├─ SSD write log + read cache (a file)
                   └─ built-in iSCSI initiator ── TrueNAS zvol
```

`nasdisk serve` runs the drive in a terminal until you stop it;
`nasdisk service install` makes it a LaunchDaemon that serves the drive
from boot (step 5). The NAS volume format and the cache are the same as on
Windows and Linux.

This is experimental. It is tested on GitHub's macOS 15, 26 and 27
machines (Apple silicon, virtual): serve killed and started again, refused
and forced ejects, the NAS away, the service. Not yet tested on a real
Mac: a restart or shutdown with the drive in use, sleep and wake, and a
laptop moving between networks.

## What you need

- macOS 15 or newer, Apple silicon or Intel.
- An administrator account (serve runs as root, with `sudo`).
- Room for the cache file on the Mac's internal SSD.
- A TrueNAS zvol shared over iSCSI, as in [install.md](install.md) step 1,
  with one difference: the allowed initiator is nasdisk's own name (below),
  not a Windows one.

## 1. On the NAS

Make a sparse zvol (64K blocks) and an iSCSI target with a **Device**
extent, as in [install.md](install.md), with CHAP. In **Initiators**, allow
only this Mac's nasdisk initiator name,
`iqn.2026-12.local.nasdisk.client:<name>`, where `<name>` is the Mac's
local host name in lower case (System Settings > General > Sharing >
Local hostname, without `.local`; `scutil --get LocalHostName` prints it).
Or choose a name yourself and set it as `nas_initiator_name`.

Note the volume's serial number: TrueNAS shows it on the extent's page.
Share each zvol with one computer only.

## 2. Install the program

Build it (`cargo build --release`, then copy `target/release/nasdisk`), or
download the release for macOS from the command line, so that macOS does
not mark it as downloaded from the internet:

```
curl -LO https://github.com/ZaidQureshi/nasdisk/releases/download/vX.Y.Z/nasdisk-vX.Y.Z-macos-universal.tar.gz
tar -xzf nasdisk-vX.Y.Z-macos-universal.tar.gz
sudo mkdir -p /usr/local/bin
sudo cp nasdisk-vX.Y.Z-macos-universal/nasdisk /usr/local/bin/
```

The program is not signed with an Apple Developer ID. A copy downloaded
with a browser carries a quarantine mark and macOS refuses to run it;
`xattr -d com.apple.quarantine nasdisk` removes the mark.

## 3. Configure

`/etc/nasdisk/data.conf`, for example (`sudo mkdir /etc/nasdisk` first):

```
# The NAS volume: its serial number, target and portal, and the login.
nas_serial = 0123456789abcdef
nas_target = iqn.2005-10.org.freenas.ctl:nasdisk-data
nas_portal = 192.0.2.10
nas_chap_user = nasdisk
nas_chap_secret_file = /etc/nasdisk/data-nas-chap.txt

# The cache on the SSD, and its write log (0 = write-through).
cache_path = /Library/Application Support/nasdisk/data-cache.bin
cache_size = 200G
log_size = 8G

name = data
```

Put the NAS's CHAP secret (12 to 16 characters) alone in
`nas_chap_secret_file`, readable only by root (`sudo chmod 600`).

Keep the cache out of Time Machine, which would otherwise copy all of it:
`sudo tmutil addexclusion -p "/Library/Application Support/nasdisk"`.

## 4. Prepare, serve and format

```
sudo nasdisk cache-create -c /etc/nasdisk/data.conf
sudo nasdisk image-format -c /etc/nasdisk/data.conf --yes-destroy-data --label data
sudo nasdisk serve -c /etc/nasdisk/data.conf
```

`image-format` wipes the NAS volume. serve prints
`serving the disk as /dev/disk5` (or another number) once the drive is
there. In another terminal, the first time only, make a volume on it:

```
sudo diskutil eraseDisk APFS Data GPT /dev/disk5
```

It mounts at `/Volumes/Data`. From then on serve mounts the drive's
volumes itself whenever it attaches the disk.

## 5. Run it as a service

Once the drive works, let launchd serve it from boot. Stop the console
serve first (`sudo nasdisk stop -c FILE`), then:

```
sudo nasdisk service install -c /etc/nasdisk/data.conf --start
```

This writes `/usr/local/bin/nasdisk`, the program the service runs, and
`/Library/LaunchDaemons/org.nasdisk.data.plist`.
`sudo nasdisk service uninstall -c FILE` stops the drive and removes the
daemon again (the program, the cache and the NAS volume stay as they are).

The service runs as root and does what its configuration says, so the
configuration file and its folders must be writable by root only.

What the service does:

- It starts at boot and waits for the NAS for as long as it takes;
  `nasdisk status -c FILE` says what it waits for. Its log is `data.log`
  beside the configuration (a crash's last words go to `data.log.stderr`).
- If serve crashes, launchd starts it again within seconds and it takes
  the disk back: the volumes stay mounted, and programs only see a pause.
- `sudo nasdisk stop -c FILE` ejects the drive and stops the service; it
  is refused while a program has a file open on the drive, and names the
  program. Ejecting the drive in Finder does the same. Either way launchd
  leaves the service stopped until `sudo nasdisk service start -c FILE`
  or the next boot.
- At shutdown or restart, launchd gives the service 60 seconds: serve has
  every volume on the drive write what it holds into the cache, then
  ejects the drive, even if a program still has a file open on it.
- To upgrade, run `sudo nasdisk service install -c FILE` with the new
  program, then `sudo nasdisk service restart -c FILE`: the new program
  takes the drive over without an eject.

## Everyday use

- `nasdisk status -c FILE` shows what serve is doing: the disk, where its
  volumes are mounted, the NAS link, the cache and how much of the write
  log is not yet on the NAS.
- `sudo nasdisk stop -c FILE` ejects the drive and stops serve (refused
  while it is in use, as above). Writes still in the log go to the NAS at
  the next start.
- `sudo nasdisk detach -c FILE` does the same and first writes everything
  back to the NAS, so the volume no longer depends on this cache.
- If serve crashes or is killed, the drive stays attached and mounted;
  what reads or writes it waits until the next `nasdisk serve` takes it
  back (the service does this by itself).
- If the NAS goes away, writes keep going into the SSD's write log while
  it has room, and reads the cache cannot answer wait for the NAS. After
  `nas_wait` seconds (default 15) macOS is told to try again later, which
  it does without an error; after `nas_fail_fast` seconds (default 120)
  they fail with an I/O error.
- Spotlight indexes the drive like any other disk; `sudo mdutil -i off
  /Volumes/Data` turns that off.
- Leave `/private/var/run/nasdisk` alone: it holds serve's socket and the
  hidden NFS mount the disk image is attached from.

## Uninstalling

```
sudo nasdisk detach -c /etc/nasdisk/data.conf
sudo nasdisk service uninstall -c /etc/nasdisk/data.conf
```

`detach` ejects the drive (refused while a program has a file open on
it) after writing everything back to the NAS. Then delete the cache file
and `/usr/local/bin/nasdisk`. The data stays on the NAS volume; to use it
again, set nasdisk up with the same volume and skip `image-format`.

## Testing on a Mac

`scripts/e2e-macos-nfs.sh` runs nasdisk end to end with `nasdisk
ram-target` standing in for the NAS: serve killed during a copy and taken
back, a stop refused while a file is open, stop and warm start, the NAS
away during a copy, an eject in the way Finder does it, detach and a cold
start with `diskutil verifyVolume`, with every file checked by hash and
the speeds reported, and bursts of writes, each timed until it is on
stable storage (one that stalls fails the test).
`scripts/e2e-macos-service.sh` tests the service: install, a crash, a
refused stop, a restart in place, stop and start, a shutdown with a file
open, a start while the NAS is away, and uninstall.
Both run as root, make APFS volumes named `nasdisk-e2e` and
`nasdisk-e2esvc`, and remove everything at the end; CI runs them on
macOS 15, 26 and 27.
