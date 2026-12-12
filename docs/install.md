# Installing nasdisk on Windows

This guide sets up one nasdisk drive: a volume on a TrueNAS server that
Windows sees as a local disk, with a cache on a local SSD in front of it.
It takes about half an hour. For Linux see [linux.md](linux.md), for macOS
[macos.md](macos.md); both use step 1 below for the NAS.

> nasdisk is young software written for one home setup and tested there.
> Keep a backup of anything on the drive that you cannot download again.
> With a write-back cache, writes reach the NAS some time after Windows
> considers them done; the cache file holds them until then, so do not
> delete the cache file or reinstall Windows without `nasdisk detach`
> first.

## What you need

- Windows 10 or 11, x64, with an administrator account.
- A local NTFS volume on an SSD for the cache file (or a spare partition),
  with room for the cache you want: a few GiB up to the size of your
  working set. The cache needs about 150 MB of RAM per TB.
- A TrueNAS SCALE or CORE server reachable from the PC, ideally over a
  wired 2.5 GbE or faster link. Any iSCSI target that serves a thin
  (TRIM-capable) disk should work, but only TrueNAS has been tested.

## 1. On the NAS: a zvol shared over iSCSI

In the TrueNAS web interface:

1. **Datasets → Add Zvol** under your pool, for example `tank/nasdisk/games`:
   - Size: as large as you want the drive to be (it is thin, so it uses
     only what is written); tick **Sparse**.
   - Block size (Advanced): **64K**. Compression: lz4 (the default).
2. **Shares → Block (iSCSI) → Wizard**:
   - Extent: **Device**, the zvol above (not a file: a file extent does not
     pass TRIM through, so deleted files would never free pool space).
   - Portal: the NAS address that your PC reaches, with **CHAP**
     authentication. Pick a CHAP user and a secret of 12 to 16 characters.
   - Initiators: only your PC's initiator name (`iqn.1991-05.com.microsoft:<pc name>`;
     the iSCSI Initiator's Configuration tab shows it) and only its IP.
3. Make sure the iSCSI service is running and starts automatically.

Share each zvol with one PC only. Two PCs using the same volume will
destroy its contents.

## 2. On the PC: install nasdisk

1. Download `nasdisk-vX.Y.Z-windows-x64.zip` from the
   [releases page](https://github.com/ZaidQureshi/nasdisk/releases) and
   check it (optional, but recommended):

   ```
   Get-FileHash .\nasdisk-vX.Y.Z-windows-x64.zip   # compare with SHA256SUMS.txt
   gh attestation verify .\nasdisk-vX.Y.Z-windows-x64.zip --repo ZaidQureshi/nasdisk
   ```

   `nasdisk.exe` is signed (Properties → Digital Signatures shows the
   publisher). New releases can still get a SmartScreen warning until
   enough people have downloaded them.
2. Unzip it into a folder such as `C:\Tools\nasdisk`. Installing the
   service later copies the program to `C:\Program Files\nasdisk`.
3. Open **PowerShell as administrator** for all of the following.

## 3. Connect Windows to the NAS volume

Start the Microsoft iSCSI Initiator service and make it start at boot:

```
Set-Service MSiSCSI -StartupType Automatic
Start-Service MSiSCSI
```

Save the NAS CHAP secret in a file that only administrators can read:

```
New-Item -ItemType Directory C:\ProgramData\nasdisk -Force
Set-Content C:\ProgramData\nasdisk\nas-chap.txt '<the NAS CHAP secret>' -NoNewline
icacls C:\ProgramData\nasdisk /inheritance:r /grant:r 'SYSTEM:(OI)(CI)F' 'Administrators:(OI)(CI)F'
```

Log in to the NAS target once by hand (not persistently: the nasdisk
service logs in by itself at boot):

```
New-IscsiTargetPortal -TargetPortalAddress <NAS address>
Get-IscsiTarget                                         # note the target's name
Connect-IscsiTarget -NodeAddress <target name> -AuthenticationType ONEWAYCHAP `
    -ChapUsername <CHAP user> -ChapSecret '<the NAS CHAP secret>'
```

Then find the new disk's serial number:

```
.\nasdisk.exe list-disks
```

Leave this disk alone in Disk Management: do not initialize it. nasdisk
takes it offline in Windows and formats it its own way.

## 4. Configure

Create `C:\ProgramData\nasdisk\games.conf` (the file name is up to you;
`name` becomes part of the service's name):

```
name = games
# The NAS disk, by the serial number list-disks showed.
nas_serial = 0123456789abcdef
# The NAS login the service makes at boot.
nas_target = iqn.2005-10.org.freenas.ctl:games
nas_portal = 192.0.2.10
nas_chap_user = mypc
nas_chap_secret_file = nas-chap.txt
# The cache on the SSD, and its write log (0 = write-through, see below).
cache_path = games-cache.bin
cache_size = 64G
log_size = 8G
# The secret for the loopback login between Windows and nasdisk.
chap_secret_file = games-chap.txt
```

Relative paths are relative to the configuration file's folder.
`nasdisk --help` lists every setting.

**Write-back or write-through.** With `log_size` above 0, writes finish as
soon as the SSD has them and are copied to the NAS in the background, in
an order that keeps the NAS copy consistent at every moment. With
`log_size = 0` every write goes straight to the NAS and the SSD only
caches reads, so losing the SSD can never lose data. See
[write-back.md](write-back.md).

**Several connections (`iscsi_connections`).** By default Windows reaches
the drive over one loopback connection. With `iscsi_connections = 2` (up
to 8) the service adds connections to the drive's session (iSCSI MC/S),
and Windows spreads the reads over them. On a Windows 11 test PC, with
every read from the SSD (DiskSpd, one thread; averages of 3 rounds):

| | 1 connection | 2 | 4 |
|---|---|---|---|
| 4 KiB random, 4 in flight | 25,000 reads/s | 26,000 | 32,900 |
| 4 KiB random, 32 in flight | 79,200 reads/s | 57,000 | 49,100 |
| 1 MiB sequential, 8 in flight | 4,430 MiB/s | 2,940 | 3,390 |

With 32 small reads in flight, some reads also stalled for 10 to 12 ms.
So leave it at 1 unless your own measurements say otherwise. The
variants `conn2` and `conn4` of `scripts/speed-variants.ps1` measure
them against your installed build.

## 5. Prepare the volume and the cache

```
cd C:\ProgramData\nasdisk
C:\Tools\nasdisk\nasdisk.exe chap-create  -c games.conf
C:\Tools\nasdisk\nasdisk.exe image-format -c games.conf --yes-destroy-data
C:\Tools\nasdisk\nasdisk.exe cache-create -c games.conf
```

`image-format` shows what is on the NAS volume first and ERASES it.
nasdisk refuses any disk that is not on the iSCSI bus, unless you pass
`--any-bus`.

## 6. Install and start the service

```
C:\Tools\nasdisk\nasdisk.exe service install -c games.conf --start
```

This copies `nasdisk.exe` to `C:\Program Files\nasdisk`, registers the
service `nasdisk-games` (automatic start, LocalSystem), and starts it. It
logs in to the NAS, then logs Windows in to the cached disk over
127.0.0.1. From now on use the installed copy:

```
& 'C:\Program Files\nasdisk\nasdisk.exe' status -c C:\ProgramData\nasdisk\games.conf
```

## 7. Format the drive (first time only)

`status` shows the drive's disk number. A new drive is empty, so give it a
partition and an NTFS volume (16 KiB clusters suit large files such as
games):

```
$n = <disk number from status>
Get-Disk $n                              # check: vendor NASDISK, the size you expect
Initialize-Disk $n -PartitionStyle GPT
New-Partition -DiskNumber $n -UseMaximumSize -DriveLetter G |
    Format-Volume -FileSystem NTFS -AllocationUnitSize 16384 -NewFileSystemLabel Games
```

After this, Windows mounts it as G: at every boot once the service is up.

## Everyday use

- `nasdisk status -c <conf>` (no admin needed): state, NAS link, cache hit
  rate, how much of the write log is still to be written back.
- Problems are logged in the Application event log (source `nasdisk`), in
  `<name>.log` beside the configuration file, and serious ones (NAS down
  while the log fills, a refused start) also pop up a message.
- Shutdown, restart, sleep and hibernation need nothing from you.
- To stop the drive: `nasdisk stop -c <conf>` (admin). It refuses, naming
  the program, while something has the drive open. The Services console
  cannot stop it, by design.
- `nasdisk detach -c <conf>` writes everything back to the NAS and
  releases the volume. Do this before deleting or replacing the cache,
  moving the volume to another PC, or reinstalling Windows.

## Upgrading

```
& 'C:\Program Files\nasdisk\nasdisk.exe' stop -c C:\ProgramData\nasdisk\games.conf
C:\Tools\nasdisk-new\nasdisk.exe service install -c C:\ProgramData\nasdisk\games.conf --start
```

With several drives, stop all of their services before installing, since
they share the program file.

## Uninstalling

```
& 'C:\Program Files\nasdisk\nasdisk.exe' detach -c C:\ProgramData\nasdisk\games.conf
& 'C:\Program Files\nasdisk\nasdisk.exe' service uninstall -c C:\ProgramData\nasdisk\games.conf
```

Then delete the cache file and `C:\Program Files\nasdisk`. The data stays
on the NAS volume; to use it again, set nasdisk up with the same volume
and skip `image-format`.
