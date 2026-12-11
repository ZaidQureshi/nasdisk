# Phase 0 proofs for Linux and macOS

Small throwaway programs that test the risky parts of the Linux and macOS
design before any real code depends on them. They are a separate Cargo
workspace, so the release build and the main CI never build them. They will
be deleted once the real frontends exist.

| Proof | What it answers | Where it runs |
|---|---|---|
| `nbd-proof` | Can a user-mode program serve a disk through the Linux kernel's own NBD driver, with no listening port, and take the device back after a crash without an unmount? How fast is it? | GitHub's x86-64 and ARM64 Linux runners, then a real ARM64 machine |

## nbd-proof

`nbd-proof attach` creates Unix socket pairs, hands one end of each to the
kernel over generic netlink (`NBD_CMD_CONNECT`) and serves the NBD
transmission protocol on the other end, from a file. `nbd-proof reattach`
hands new sockets to a device whose server died (`NBD_CMD_RECONFIGURE`).

`scripts/nbd-proof.sh` runs the whole proof as root and writes a summary:

```sh
cd proofs && cargo build --release
sudo modprobe nbd
sudo scripts/nbd-proof.sh target/release/nbd-proof /tmp/nbd-proof-results
```

It formats the served disk with ext4, kills the server during copies, holds
requests for 45 seconds, lets a dead-connection timeout expire and measures
speed with `fio`. The served disk lives in `/dev/shm`; nothing else on the
machine is touched.
