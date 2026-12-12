# Security

nasdisk runs as a privileged service (LocalSystem on Windows, root under
systemd on Linux and launchd on macOS) and serves a disk, so security
problems matter. Please report one privately through GitHub's
[private vulnerability reporting](https://github.com/ZaidQureshi/nasdisk/security/advisories/new)
rather than in a public issue. Expect an answer within a week.

Things that are in scope include: anything that lets another local user or
another machine read or write the drive (by default, on Windows the
loopback target listens only on 127.0.0.1, asks for CHAP, and accepts only
the Windows iSCSI initiator's process; on Linux the kernel reaches serve
through a private socket pair; on macOS serve's NFS server answers only on
a socket that root alone can open), privilege escalation through the
service or its files, and data loss or corruption caused by nasdisk.

Only the latest release gets fixes.

The Windows program is signed with Azure Artifact Signing, the macOS
program is signed ad hoc, and every release download carries a GitHub
build provenance attestation; see [docs/releasing.md](docs/releasing.md).
