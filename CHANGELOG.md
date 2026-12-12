# Changelog

## 0.1.0 (unreleased)

First public release.

- User-mode iSCSI target on 127.0.0.1 for the Windows inbox initiator; no
  kernel driver.
- SSD read cache (file or partition), warm after a clean restart.
- Optional write-back with an ordered, crash-consistent write log.
- Windows service: starts at boot, logs in to the NAS, rides out NAS
  reboots and network drops, clean preshutdown, detach, status command,
  event log and alerts.
- TRIM passed through to the NAS.
- Linux client (experimental): an iSCSI initiator built into nasdisk, the
  drive as `/dev/nbdN` through the kernel's NBD driver, and a systemd
  service; builds for x86_64 and arm64.
- macOS client (experimental): the drive as a disk image that macOS
  attaches from serve's own NFS server on a private socket, and a
  LaunchDaemon; one build for Apple silicon and Intel.
- The nasdisk app (Windows; on Linux and macOS it lists, mounts and
  unmounts): sets a drive up from the NAS volume to the mounted drive,
  mounts and unmounts it (without an administrator prompt for the account
  that set it up), resizes or moves its cache, grows it once its volume is
  bigger on the NAS, and removes it. It installs itself and nasdisk in
  Program Files, with a Start menu entry and an entry under Installed
  apps. Built with egui; it never runs with administrator rights.
- Commands behind the app, for scripts too: `drives`, `local-disks` and
  `nas-find` (with `--json`), `setup`, `remove`, `resize-cache`, `grow`,
  `image-grow`, `mount`, `unmount`, `allow-mount`, `app-install` and
  `app-uninstall`.
- `service install` replaces a nasdisk.exe that another drive's service
  runs: the old file moves aside until Windows restarts.
