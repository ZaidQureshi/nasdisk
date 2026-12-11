# Security

nasdisk runs as a LocalSystem service and serves a disk, so security
problems matter. Please report one privately through GitHub's
[private vulnerability reporting](https://github.com/ZaidQureshi/nasdisk/security/advisories/new)
rather than in a public issue. Expect an answer within a week.

Things that are in scope include: anything that lets another local user or
another machine read or write the drive (by default the loopback target listens only on
127.0.0.1, asks for CHAP, and accepts only the Windows iSCSI initiator's
process), privilege escalation through the service or its files, and data
loss or corruption caused by nasdisk.

Only the latest release gets fixes.

Release binaries are signed with Azure Artifact Signing and carry a GitHub
build provenance attestation; see [docs/releasing.md](docs/releasing.md).
