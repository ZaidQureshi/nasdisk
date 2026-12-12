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

> This is the console mode: `nasdisk serve` runs in a terminal (or under
> your own service manager) until you stop it. A systemd unit that starts
> the drive at boot and mounts it is coming next. The NAS volume format
> and the cache are the same as on Windows.

## What you need

- Linux 5.15 or newer, x86-64 or ARM64, with the `nbd` module. Most
  distributions build it; on some Ubuntu kernels it is in
  `linux-modules-extra-$(uname -r)`. nasdisk loads it when needed.
- Root (attaching an NBD device needs `CAP_SYS_ADMIN`).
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

## 2. Configure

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

## 3. Prepare the volume and the cache

```
sudo nasdisk cache-create -c /etc/nasdisk/data.conf
sudo nasdisk image-format -c /etc/nasdisk/data.conf --yes-destroy-data --label data
```

`image-format` wipes the NAS volume. `cache-create` reserves the cache
file's space up front; for a partition it needs `--replace` to confirm
that everything on it goes.

## 4. Serve, format and mount

```
sudo nasdisk serve -c /etc/nasdisk/data.conf
```

It prints `serving the disk as /dev/nbd0` once the drive is there. In
another terminal, the first time only:

```
sudo mkfs.ext4 /dev/nbd0
```

Then mount it as any disk: `sudo mount /dev/nbd0 /mnt/data`.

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
  the device back where it was.
- If the NAS goes away, writes keep going into the SSD's write log while
  it has room, and reads the cache cannot answer wait for the NAS. After
  `nas_fail_fast` seconds (default 120) they fail with an I/O error.
- Do not put swap on the drive.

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
