# Write-back (Phase 2)

With a write log on the cache device, writes complete as soon as the SSD
has them and reach the NAS later, in the background. This note describes
the log, the order in which data reaches the NAS, and why every crash
leaves a usable disk.

## Guarantees

1. **Windows' contract.** A write that completed before a SYNCHRONIZE
   CACHE was issued, or a write with FUA, survives any crash once that
   command completes. Writes after the last completed flush may survive in
   any combination, as on a disk with a volatile write cache.
2. **A crash of nasdisk alone loses no completed write.** If the nasdisk
   process dies (killed, or a bug) while Windows keeps running, Windows
   still counts on every write it saw complete, flushed or not. Those
   writes are on the cache device already (only a power cut loses its
   unflushed writes), and writes complete in log order, so the next start
   replays every one of them.
3. **The NAS image is always a crash state.** At every moment the NAS
   image equals the virtual disk at the end of some epoch (see Terms),
   plus some of the writes of the next epoch. If the cache device dies,
   the image mounts like a disk after a power cut. TrueNAS snapshots taken
   at any time have the same property. This relies on the NAS keeping the
   order of acknowledged writes across its own crash, which ZFS does (it
   rolls back to a transaction group); a NAS crash alone loses nothing,
   since writeback sends everything after the verified point again. One
   exception: a NAS restart that Windows hides, until writeback notices it
   (see `docs/hardening.md`, section 2).
4. **The log is the durability point.** A flush costs one SSD flush, never
   a network round trip.

## Terms

- **Record**: what one write (or TRIM) appends to the log: a 4 KiB header,
  then the data, padded to 4 KiB.
- **LSN**: a byte position in the endless log; the record at LSN `x` lives
  at `log_offset + x % log_size` on the cache device and may wrap around
  the end of the region.
- **Epoch**: the records between two flushes. Every SYNCHRONIZE CACHE and
  every FUA write closes the current epoch: records reserved later get the
  next epoch number. Within an epoch, Windows allows writes to land in any
  order; across epochs it does not.
- **Durable LSN**: every record below it is written and covered by an SSD
  flush.
- **Sent LSN**: every record below it was written to the NAS.
- **Verified LSN** (the log tail): every record below it is durable on the
  NAS. Log space below it is free.

## Log format

Record header (4096 bytes, little-endian): magic `nasdisk log`, version,
entry count, sequence number, LSN, epoch, boot number, log ID, data length,
CRC-32C of the data area, flags, then up to 250 entries of 16 bytes: byte
offset on the virtual disk (bit 0 set for a TRIM), length in 512-byte
sectors. CRC-32C of the header in the last 4 bytes. The data of the write
entries follows the header back to back, padded to 4 KiB.

A record is valid only if its header and data checksums match, its LSN is
the position it was read from, its sequence number follows the previous
record's, its log ID is the cache's current one, and its boot number is not
lower than the previous record's (for the first record: not lower than the
superblock's tail boot). The boot number (counted up on every open, and
durable before any record carries it) keeps a stale record left behind a
crash from being accepted after new records were written in front of it,
or at the tail once everything before it was written back: when a verify
moves the tail past the records found at open, the tail boot becomes the
current boot.

A write is split into records of at most 8 MiB or a quarter of the log,
whichever is smaller, so a record always fits.

The superblock records the log's ID, the verified LSN with the sequence
number and lowest boot number expected there, the next epoch number, the
boot count and, after a clean close, the head. An open after a clean close
must find every record up to that head, or it refuses to start.

## Writes, flushes, FUA

1. A write builds its record (header and data in one aligned buffer, data
   CRC computed outside any lock), reserves space at the head under the
   engine lock (waiting while the log is full), and writes the record to
   the SSD. Records are written in parallel and may land out of order.
2. When the SSD write completes, the write's range enters the **dirty
   map**, which says where the newest data of every range not yet verified
   on the NAS lives in the log. Overlapping writes in flight at once are
   ordered by LSN, the same order writeback uses. The read cache drops its
   copies of the range when the write starts. The write itself completes
   only once every record before it has landed too: recovery replays a
   prefix of the log, so after a crash of the process a completed write
   behind a record that never landed would be lost (guarantee 2).
3. A flush closes the epoch, then waits until every record reserved before
   it is written, then flushes the SSD (concurrent flushes share one SSD
   flush). Recovery replays a prefix of the log, so a record is durable
   only when every record before it is: that is why the flush waits for
   records still in flight, not just those that completed.
4. A FUA write closes the epoch after its own record and completes like a
   write followed by a flush.

A failed SSD write breaks the log at that record: nothing after it can
become durable, so later writes and flushes fail.

## Reads

The dirty map is consulted first. Ranges it covers are read from the log
(or are zeros, for a TRIM); the rest come from the read cache or the NAS as
in Phase 1. A read pins the records it reads so their space is not reused
under it. Fills from the NAS never cache a block that is dirty, since the
NAS copy of it is stale; that includes the blocks of a fetch unit outside
the range the read asked for. A dirty block is dropped from the read cache
when its write starts and stays out until writeback has verified it (then
the copy writeback made of it becomes valid; see below).

## Writeback

Writeback walks the durable part of the log in LSN order, a batch at a
time. A batch never spans two epochs, and holds the records that start
before the next multiple of the batch size (32 MiB) in LSN space. Within a
batch, later entries override earlier ones, and adjacent ranges are
coalesced into NAS writes of up to 1 MiB (whole NAS sectors,
read-modify-write only for 512-byte pieces).

It runs on threads of its own (since Phase 3; `docs/hardening.md`,
sections 7 to 9): a driver reads and plans the next batch while earlier
ones are in flight, `writeback_parallel` (8) senders run the NAS writes,
and a verify thread flushes the NAS while sending goes on. Batches of one
epoch may be in flight together, up to two batches' worth of log; a batch
that begins a new epoch waits until every earlier write is acknowledged, so
the NAS sees epochs strictly in order. A batch counts as sent once all its
writes and all earlier batches are acknowledged.

**Verify** writes the volume header with the new marker, flushes the NAS,
checks that the NAS connection is still the one writeback started from,
records the new verified LSN in the superblock and flushes the SSD. Its
target is the sent LSN when it began; what is sent meanwhile waits for the
next verify. Only then are the ranges whose newest data is now on the NAS
removed from the dirty map, and log space freed. One verify runs at a
time. It begins once 1 GiB (at most a quarter of the log) was sent since
the last one, back to back while the log is more than half full, every
5 s while data flows, 1 s after sending stops, and under the overlap rule
below.

**Sending again.** After a crash or a NAS error, writeback starts again
from the verified LSN, and sends records the NAS may already hold. That
must never put an older value over a newer one, because the NAS image must
stay a crash state (and a NAS flush could make the older value durable).
Two rules see to it:

- **The overlap rule.** Between two verifies, writeback never sends a NAS
  sector twice: a batch that touches a sector sent since the verified LSN
  waits until a verify covering that send has finished (the running one if
  it covers it, else one begun for it). Without it: epoch 1 writes X=1, epoch 2 writes X=2 and
  epoch 3 writes Y; writeback sends all three, beast crashes before a
  verify, and sending again from the verified point puts X=1 back while Y
  from epoch 3 is already on the NAS. That is not a state any crash could
  leave. The rule also covers one epoch split over several batches.
- **Batches on a grid.** Batch ends depend only on the log's contents (the
  grid, epoch ends) and on how much of it is durable, which only grows. So
  a batch sent again is always a union of whole batches sent before, never
  a part of one: merging inside a batch cannot reveal a value that the
  first pass merged away. (Found by the crash simulator: with batches cut
  at a fixed size from wherever writeback stood, a second pass could split
  a batch differently and briefly write an intermediate value back.)

Together: every sector written since the last verify was written once,
with its final value as of the sending point, and sending again writes the
same values in the same epoch order.

Writeback only sends durable records, so the NAS never holds data that a
crash could take out of the log.

A NAS write or flush error makes writeback start again from the verified
LSN after a pause (100 ms, doubling up to 30 s): the NAS may have lost
writes it had acknowledged. A TRIM the NAS refuses is written back as zeros
instead; see `docs/hardening.md`, section 10.

**Reads first.** While a foreground read waits for the NAS, writeback
keeps at most 2 writes in flight instead of 8, unless the log is more than
75% full, so that the read does not queue behind megabytes of writeback.

**Written data in the read cache.** Before a sender writes a unit to the
NAS, it copies the unit's whole 4 KiB blocks into the read cache as
pending blocks of its batch. Reads do not use them: that data still comes
from the log. The first verify that covers the batch makes them valid,
unless a write to them started since or newer data for them is in the log;
those are dropped, as are all pending blocks when writeback starts again.
So the read cache still holds only data the NAS has durably, and data just
written (a game being installed) reads from the SSD afterwards without a
NAS read. `cache_writes = no` in the configuration turns this off.

## Recovery

`open` reads the superblock and scans the log from the verified LSN,
accepting records while they are valid. The scan rebuilds the dirty map
and the epoch number (new records join a later epoch than any found).
Records after the first invalid one are ignored: they were never covered
by a completed flush. The recovered log is flushed to the SSD before new
records are written after it, and `open` writes the new boot number and
flushes again before it returns. Writeback then continues from the
verified LSN.

## Ownership

In write-back mode `open` sets the image's dirty flag and the cache's ID
in the NAS image header before any write is accepted. A dirty image can
only be attached by that cache. A close with nothing left in the log clears
the flag; otherwise the log is kept and the next open continues it. No
writeback is needed at shutdown. A log that still holds records for a
volume that is no longer marked dirty (something else released it) is not
replayed: `open` refuses.

## Phase 3

`docs/hardening.md` covers what Phase 3 adds: NAS restarts that Windows
hides (verify compares the NAS connection's identity), rolled-back
volumes, commands that protect or discard unwritten data, faster
writeback, written data in the read cache, and, still to come, start and
stop with Windows, status and alerts, and detaching a cache.

## Setting it up

`cache-create --log-size 8G` (or `log_size = 8G` in the configuration)
makes a write-back cache; without a log the cache is write-through as in
Phase 1. `cache-info` shows the mode and how far writeback got; `serve`
logs the log's use and writeback's progress in its statistics lines.

## Testing

The crash simulator (`src/sim.rs`) runs the engine on one thread with
writeback driven piece by piece (plan and queue a batch, send one of the
NAS writes in flight, chosen at random, run one part of a verify, flush
the log), so every run is reproducible from its seed. Both devices model volatile write
caches. A seeded generator mixes writes (some FUA), reads, flushes and
TRIMs of 512-byte-aligned ranges with writeback steps and:

- beast crashes: power is cut at a random I/O (also during recovery,
  close and open); any subset of the cache device's unflushed writes
  survives, torn at sector granularity;
- NAS crashes: a prefix of the NAS's unflushed writes survives, the last
  one possibly torn; the NAS is then unreachable for a moment;
- clean restarts.

Checks: every read returns the current state; after a beast crash the disk
equals the state at the last completed flush plus a prefix of the writes
after it, and that state sticks; at any time the NAS image alone equals
the disk at the end of some epoch plus some writes of the next epoch; no
block with data in the log is valid in the read cache, and every valid
block equals the NAS; at the end
everything reaches the NAS and the volume's dirty flag is cleared.

`cargo test --release` runs 24 seeds; `NASDISK_SIM_SEEDS=600 cargo test
--release sim::crash_simulator_long -- --ignored` runs more, and
`NASDISK_SIM_SEED=N NASDISK_SIM_TRACE=sector` traces one seed. Threaded
tests (`tests/writeback.rs`) run writeback in the background against
concurrent I/O, a full log, NAS and cache device errors, power loss of
the cache device's write cache, a process killed with writes in flight
(every acknowledged write must survive), a slow NAS flush (sending goes
on), a read waiting for the NAS (at most 2 writes in flight) and written
data read back from the SSD; `tests/serve.rs` and
`LOG_SIZE=64M scripts/e2e-libiscsi.sh` do the same over iSCSI.
`scripts/trial-phase2.ps1` runs the whole thing on Windows against the
TrueNAS test LUN, including a kill of `serve` in the middle of a copy.
