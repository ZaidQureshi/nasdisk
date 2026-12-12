# nasdisk on Linux (experimental)

On Linux, nasdisk logs in to the NAS volume itself, with an iSCSI
initiator built into it, and gives the disk to Linux as `/dev/nbdN`
through the kernel's own NBD driver. No other package (open-iscsi, nbd
client) is needed, and nothing listens on any network port.

```
 programs ── ext4/xfs/btrfs ── /dev/nbdN (kernel NBD driver, in-tree)
                                   │  a private socket pair
                                   ▼
                   nasdisk serve
                     ├─ SSD write log + read cache (file or partition)
                     └─ built-in iSCSI initiator ── TrueNAS zvol
```

`nasdisk serve` runs the drive in a terminal until you stop it;
`nasdisk service install` makes it a systemd service that serves the drive
from boot and mounts it (step 6). The NAS volume format and the cache are
the same as on Windows.

## What you need

- Linux 5.15 or newer, x86-64 or ARM64, with the `nbd` module. Most
  distributions build it; on some Ubuntu kernels it is in
  `linux-modules-extra-$(uname -r)`. nasdisk loads it when needed.
- Root (attaching an NBD device needs `CAP_SYS_ADMIN`).
- glibc 2.34 or newer for the release program (or build it yourself).
- An SSD file system for the cache file (ext4, xfs or btrfs; nasdisk turns
  copy-on-write off for it on btrfs), or a spare partition.
- A TrueNAS zvol shared over iSCSI, as in [install.md](install.md) step 1,
  with one difference: the allowed initiator is nasdisk's own name (below),
  not a Windows one.

## 1. On the NAS

Make a sparse zvol (64K blocks) and an iSCSI target with a **Device**
extent, as in [install.md](install.md), with CHAP. In **Initiators**, allow
only this computer's nasdisk initiator name,
`iqn.2026-12.local.nasdisk.client:<host name>` (the first label of
`hostname`, lower case), or whatever you set as `nas_initiator_name`.

Note the volume's serial number: TrueNAS shows it on the extent's page.
Share each zvol with one computer only.

## 2. Install the program

Download the release for your machine (`uname -m` prints `x86_64` or
`aarch64`; the release calls the latter `arm64`) and put the program on
the path:

```
curl -LO https://github.com/ZaidQureshi/nasdisk/releases/download/vX.Y.Z/nasdisk-vX.Y.Z-linux-arm64.tar.gz
tar -xzf nasdisk-vX.Y.Z-linux-arm64.tar.gz
sudo install -m 755 nasdisk-vX.Y.Z-linux-arm64/nasdisk /usr/local/bin/
```

The release program needs glibc 2.34 or newer (Ubuntu 22.04, Debian 12,
Fedora 35, RHEL 9 or later). Or build it yourself: `cargo build --release`,
then copy `target/release/nasdisk`.

## 3. Configure

`/etc/nasdisk/data.conf`, for example:

```
# The NAS volume: its serial number, target and portal, and the login.
nas_serial = 0123456789abcdef
nas_target = iqn.2005-10.org.freenas.ctl:nasdisk-data
nas_portal = 192.0.2.10
nas_chap_user = nasdisk
nas_chap_secret_file = /etc/nasdisk/data-nas-chap.txt

# The cache on the SSD, and its write log (0 = write-through).
cache_path = /var/lib/nasdisk/data-cache.bin
cache_size = 200G
log_size = 8G

name = data
```

Put the NAS's CHAP secret (12 to 16 characters) alone in
`nas_chap_secret_file`, readable only by root (`chmod 600`).

`cache_path` may also be a partition (`/dev/disk/by-partuuid/...`): the
cache then takes all of it, and nobody can mount it while nasdisk uses it.

## 4. Prepare the volume and the cache

```
sudo nasdisk cache-create -c /etc/nasdisk/data.conf
sudo nasdisk image-format -c /etc/nasdisk/data.conf --yes-destroy-data --label data
```

`image-format` wipes the NAS volume. `cache-create` reserves the cache
file's space up front; for a partition it needs `--replace` to confirm
that everything on it goes.

## 5. Serve, format and mount

```
sudo nasdisk serve -c /etc/nasdisk/data.conf
```

It prints `serving the disk as /dev/nbd0` once the drive is there. In
another terminal, the first time only:

```
sudo mkfs.ext4 /dev/nbd0
```

Then mount it as any disk: `sudo mount /dev/nbd0 /mnt/data`.

## 6. Run it as a service

Once the drive works, let systemd serve it from boot and mount it. Unmount
it and stop the console serve first (`sudo nasdisk stop -c FILE`), then:

```
sudo nasdisk service install -c /etc/nasdisk/data.conf --start --mount /mnt/data
```

This writes the following, and `sudo nasdisk service uninstall -c FILE`
removes it all again (the cache and the NAS volume stay as they are):

- `/usr/local/bin/nasdisk`, the program the service runs.
- `nasdisk-data.service`, which serves the drive from boot.
- With `--mount DIR`: `mnt-data.mount`, which mounts the drive at DIR once
  it is served (`--mount-options OPTS` sets the options), and a drop-in
  that lets this mount wait for the drive for as long as the NAS takes.
- A udev rule that names the drive `/dev/nasdisk/data`, whatever its
  `/dev/nbdN` number. Use that name in your own scripts.

The service runs as root and does what its configuration says, so the
configuration file and its folders must be writable by root only.

What the service does:

- It starts at boot without holding the boot up. While the NAS is away it
  waits, and `systemctl status nasdisk-data` says why; until the drive is
  served, `systemctl is-system-running` says `starting`. Its log is in
  `journalctl -u nasdisk-data`.
- If serve crashes, systemd starts it again within seconds and it takes
  the device back: the mount stays, and programs only see a pause. A
  watchdog ends a serve that hangs for a minute, and the same happens.
- `sudo nasdisk stop -c FILE` stops it, and is refused while the drive is
  mounted or open. A plain `systemctl stop nasdisk-data` is refused
  outright, so that nobody pulls the drive by accident.
  `sudo nasdisk service start -c FILE` starts it again, with its mount.
- At shutdown, systemd unmounts the drive, then stops the service. If
  something still holds the drive then, serve has its file system write
  everything it holds into the cache before it lets the drive go. Nothing
  written is lost; the file system replays its journal at the next mount.
- To upgrade, run `sudo nasdisk service install -c FILE` with the new
  program, then `sudo nasdisk service restart -c FILE`: the new program
  takes the drive over without an unmount.
- serve locks its memory and tells the kernel that it writes a disk for
  it, so that a machine short of memory can still write to the drive.

## Everyday use

- `nasdisk status -c FILE` shows what serve is doing: the device, where it
  is mounted, the NAS link, the cache and how much of the write log is
  not yet on the NAS.
- `sudo nasdisk stop -c FILE` takes the device away and stops serve; it
  is refused while the drive is mounted or open, and says by whom.
  Unmount first. Writes still in the log go to the NAS at the next start.
- `sudo nasdisk detach -c FILE` does the same and first writes everything
  back to the NAS, so the volume no longer depends on this cache.
- If serve crashes or is killed, the drive stays mounted: the kernel holds
  its requests for up to two minutes, and the next `nasdisk serve` takes
  the device back where it was (the service does this by itself).
- If the NAS goes away, writes keep going into the SSD's write log while
  it has room, and reads the cache cannot answer wait for the NAS. After
  `nas_fail_fast` seconds (default 120) they fail with an I/O error.
- Do not put swap on the drive.

## Uninstalling

```
sudo umount /mnt/data
sudo nasdisk detach -c /etc/nasdisk/data.conf
sudo nasdisk service uninstall -c /etc/nasdisk/data.conf
```

Then delete the cache file and `/usr/local/bin/nasdisk`. The data stays
on the NAS volume; to use it again, set nasdisk up with the same volume
and skip `image-format`.

## Testing on a Linux machine

`scripts/e2e-linux-nbd.sh` runs nasdisk end to end through the kernel's
NBD driver: kill serve during a copy, stop while mounted, warm start, NAS
outages, detach and a cold start, with every file checked by hash and the
speeds reported. By default `nasdisk ram-target` stands in for the NAS;
with `NAS_SETTINGS` (a file of `nas_*` lines) and `WIPE_NAS_VOLUME=yes` it
uses a real NAS volume, and refuses one that holds anything but a blank
disk or an earlier run of the test. The script's header lists its
settings.

`scripts/e2e-linux-docker.sh` runs the same test in a throwaway
privileged Docker container that builds nasdisk itself, for a machine on
which nothing should be installed; the machine needs Docker and an nbd
module for its kernel. The container has its own network, so the NAS
outage it causes never touches the machine's firewall.

`scripts/e2e-linux-service.sh` tests the service: install and mount, the
refused stops, a crash, a restart in place, the watchdog, a shutdown with
a file open on the drive, a start while the NAS is away for longer than
systemd waits for a device, detach and uninstall. It installs into `/etc`
and `/usr/local/bin` and removes everything at the end, and refuses a
machine where nasdisk is installed already. It takes `NAS_SETTINGS` and
`WIPE_NAS_VOLUME=yes` as the first test does; its low-memory step (swap
off, nearly all memory held) runs only with the stand-in NAS, or with
`STRESS_TEST=yes`.

`scripts/e2e-linux-reboot.sh` restarts the machine with the drive mounted
and in use: `prepare` installs the service, writes data (some of it left
unsynced in the page cache), starts programs that use the drive, and asks
systemd to restart; `check`, after the restart, looks at how serve
released the drive at the shutdown, waits for the drive and its mount to
come back by themselves, checks every file and the file system, and
removes everything. It needs a NAS volume on another machine
(`NAS_SETTINGS`). CI runs it in a virtual machine that really restarts,
with `scripts/e2e-linux-reboot-vm.sh`.

`scripts/build-linux-docker.sh` builds nasdisk in a throwaway Docker
container, for a machine without Rust.
