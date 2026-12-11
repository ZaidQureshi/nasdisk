# Hardening (Phase 3)

Phase 2 made write-back crash safe on a NAS that answers. Phase 3 makes
nasdisk safe to leave running every day: it rides out NAS outages and
reboots, refuses a volume that was rolled back under it, starts and stops
with Windows, and writes back about twice as fast. This note describes the
design; `docs/write-back.md` has the log and writeback it builds on.

## Goals

1. **A NAS outage never takes the drive down.** Cached reads and all
   writes keep working. A read that needs the NAS fails with "not ready"
   rather than hanging, and nasdisk picks the NAS up again when it returns,
   under whatever disk number Windows gives it.
2. **A NAS that loses acknowledged writes without an error is noticed.**
   A NAS reboot or iSCSI service restart inside the initiator's retry window
   makes writeback send again from the verified point.
3. **A volume that changed under the cache is never mixed with cached
   data.** A rollback to a snapshot, a restore, or another cache attaching
   makes nasdisk refuse to serve the volume, or start cold when that is
   safe, and say what to do.
4. **Commands never drop unwritten data by accident.** Replacing a cache,
   discarding one, and releasing a volume whose cache is lost all say what
   they throw away and need to be told to.
5. **The drive comes and goes with Windows.** It is served before anyone
   logs on, a crash of the service is repaired within seconds, and a
   shutdown dismounts the drive while it is still served.
6. **Writeback keeps up with the NAS**, yields to reads, and leaves what it
   wrote in the read cache.

## Windows facts this relies on

- Without MPIO, the Microsoft initiator holds the requests of a session
  whose connection dropped for `MaxRequestHoldTime` (60 s), retrying the
  login every second. Requests are then failed and the disk is removed; when
  the target is back, the initiator logs in again and the disk returns as a
  new device, possibly under a new number.
- Windows allows each command to an iSCSI disk `TimeOutValue` +
  `SrbTimeoutDelta` seconds, 10 + 15 = 25 s by default, then aborts it,
  resets the LUN and retries.
- How the disk class driver treats errors (classpnp,
  `ClassInterpretSenseInfo`): MEDIUM ERROR is not retried and is logged as a
  bad block; NOT READY / LOGICAL UNIT NOT READY / OPERATION IN PROGRESS
  (02/04/07) is retried after 10 s, up to 4 times; NOT READY / CAUSE NOT
  REPORTABLE (02/04/00) fails at once with `STATUS_DEVICE_NOT_READY`.
- A service gets a preshutdown notification before Windows shuts down. The
  default allowance is 10 s; a service can ask for more.

## 1. The NAS link

All NAS I/O goes through a `NasLink` in the engine. It is up, down or
fenced.

**Deadlines.** Requests run on a pool of NAS threads with buffers they
own; the caller waits for the result with a deadline: `nas_wait` (15 s by
default) for foreground requests (read misses, and writes and flushes in
write-through mode), 60 s for writeback. A request past its deadline is
abandoned: its thread finishes it whenever Windows completes it, at most
`MaxRequestHoldTime` later, and drops the result.

**Abandoned writes.** A write that times out may still land later. Nothing
is written to the NAS again until every abandoned write has finished, so a
late write can never land on top of a newer one at the same place.

**Down.** The link goes down when a request times out or fails. Foreground
requests that need the NAS wait for it to come back, up to their deadline;
writeback pauses. A recovery thread waits for abandoned writes, then probes
once a second: it reads the volume header, and if the handle is dead it
first finds the disk again by serial number and opens it. When the header
is the one this process wrote last (same volume, same cache, same
generation, and a sequence number at least that of the last header write
that was flushed), the link is up again and writeback starts again from the
verified point, since the NAS may have lost what was sent after it. An
error on a request that a probe then finds harmless (a bad block, say) only
fails that request.

**Probes.** A probe reads both header copies through the current handle
first. Only if that read fails with an error (a dead handle) does it find
the disk again by serial number and open it (taking it offline and clearing
a read-only mark, which Windows can put on a disk it finds anew); a probe
that times out keeps the handle, since a new one would reach the NAS the
same way. A new handle,
or a new connection identity (section 2), makes a new incarnation of the
link: a foreground request that failed is tried once more if the link
comes back as a new incarnation, and fails with its own error if it comes
back as it was.

**Writeback across an outage.** Every writeback request carries the
link's up epoch from when writeback last started from the verified point.
Once the link has been down and up again, those requests fail at once, so
nothing is sent on the far side of an outage until writeback has started
again from the verified point.

**Settings.** `nas_wait` (15 s, at most 20) and `nas_fail_fast` (120 s) in
the configuration; writeback's own deadline is 60 s.

**Fenced.** If the header is not the one this process wrote (the volume
was rolled back, reformatted or attached elsewhere), the link is fenced:
nothing is written to the NAS until restart, reads that need it fail, and an
alert says why. The log keeps everything.

**What Windows sees.** A foreground request that cannot reach the NAS by
its deadline fails with 02/04/07, which Windows retries four times, 10 s
apart: a request fails only after about two minutes without the NAS. Once
the NAS has been down for `nas_fail_fast` (2 minutes by default), such
requests fail at once with 02/04/00, so programs get an error instead of
hanging. Writes in write-back mode never need the NAS; when the log is full
they wait for space up to `nas_wait`, then fail with 02/04/07 too. Every
command thus completes well inside Windows' 25 s.

Other read and write errors keep their meaning (medium error), but the
write log no longer reports its own failures as medium errors either: a
cache device that fails returns HARDWARE ERROR, which Windows does not
retry.

**The target.** An ABORT TASK or reset for a command that is still running
no longer blocks the connection until the command ends: the response is
sent when it ends, and the connection keeps reading meanwhile.

## 2. Hidden NAS reboots

If the NAS reboots, or its iSCSI service restarts, while the initiator holds
requests, Windows replays them on a new connection and nasdisk sees no
error. Writes the NAS had acknowledged but not flushed may be gone, and the
next flush succeeds on the restarted NAS. Without a check, verify would free
log space for data the NAS no longer has.

The Phase 2 notes planned to compare the NAS's boot ID through the TrueNAS
API. That needs an API key and HTTPS inside nasdisk, and misses an iSCSI
service restart. Instead, `NasDevice::connection` reports an identity for
the connection that carries the NAS disk: on Windows, the iSCSI API
(`GetIScsiSessionList`, `GetDevicesForIScsiSession`) gives the session that
holds the disk, and for each of its connections a unique connection ID and
the local TCP port. A reconnect changes both.

Writeback records the identity after every verify and whenever it starts
again from the verified point. Verify reads it again after the NAS flush;
if it changed, the verify fails and writeback starts again from the
verified point. A reconnect that lost nothing just costs a resend. The
recovery thread does the same check when the link comes back.

In write-through mode there is no log to send again from, so a hidden NAS
reboot can lose unflushed writes, as with any iSCSI disk; nasdisk logs a
warning when the identity changes.

**Limit.** Between the hidden restart and the next check, writeback may
send writes of later epochs to a NAS that lost unflushed writes of earlier
ones, so the NAS image alone is briefly not a crash state (the crash
simulator found this window). The resend from the verified point repairs
it; the log keeps everything meanwhile. It matters only if the cache
device is lost, or a NAS snapshot is taken and later restored, inside that
window, which lasts until the next verify (at most 5 s today). Step 2 can
shorten it to one batch by checking the identity before each batch, once
the check's cost is measured on beast (serve's totals print it).

## 3. The volume header and rollbacks

The header's generation changes when a cache attaches and, in write-back
mode, when a clean close releases the volume. A snapshot taken during a
session has the generation the volume still has at the next start, so a
rollback to it goes unnoticed:

- write-through: a warm start serves cached blocks written after the
  snapshot, mixed with the older volume;
- write-back after a crash: the log is replayed over a volume older than
  the cache's verified point, and the writes between the snapshot and that
  point are missing.

**New header fields** (format version 1 still; old headers read them as
zero):

- `sequence` (offset 104) counts every header write. Each write goes to
  the copy, A or B, that does not hold the newest header, so a torn header
  write always leaves the previous one. The newest copy is the one with the
  higher (generation, sequence). After a header write fails, the next one
  first reads both copies to learn which is newest.
- `marker` (offset 112): in write-back mode, the verified log position the
  cache has recorded. Every verify writes it, just before the NAS flush
  that covers the data, so the marker on the NAS is never behind the
  superblock's verified point unless the volume went back in time.

**Checks.**

- Open, write-back, volume attached to this cache: refuse if the marker is
  behind the superblock's verified point, or the generation is older than
  the one the cache recorded, while the log holds records. With an empty
  log, start cold and warn.
- Write-through: a clean close writes the header again with a new
  generation and records it, so the saved cache map matches the volume
  only as it was at that close. A rollback to anything earlier means a cold
  start. If that header write fails, the saved map is not trusted next time.
- While running: every verify first reads the header back (write-through:
  every 10 s); one that is not the one this process wrote fences the link.

**What to do after a refusal.** Keep the rolled-back volume and drop what
the cache holds for it (`nasdisk cache-discard`), or roll the zvol forward
to the newest snapshot and start again. The message names both.

## 4. Commands that protect unwritten data

- `cache-create --replace` scans the existing cache's log (as open does)
  and refuses when it holds records the NAS lacks, unless
  `--discard-unwritten` is given. It prints how much would be lost.
- `nasdisk cache-discard -c CONFIG --yes`: drops the cache's log and saved
  map, releases the volume if it is marked dirty for this cache, and prints
  what was dropped. For a rollback you want to keep, or a deliberate reset.
- `nasdisk image-release -c CONFIG --force`: clears the volume's dirty flag
  when its cache is lost for good. The volume is then a crash state (see
  `docs/write-back.md`, guarantee 3), so Windows treats it like a disk after
  a power cut.
- `nasdisk detach` (step 3): the running service logs the drive out (if
  Windows refuses, it names the program holding the drive), writes
  everything back, releases the volume and stops. `nasdisk status` shows
  the progress.

Open also says which command fits: a volume tied to another cache's log
points to `image-release --force` for a lost cache, and a rolled-back
volume to `cache-discard`.

## 5. Starting and stopping with Windows

- `nasdisk service install -c CONFIG` registers the service: LocalSystem,
  automatic start, depending on MSiSCSI, a 60 s preshutdown allowance, and
  a recovery action that restarts it 5 s after a crash, well inside the
  initiator's 60 s hold (the Phase 2 trial restarted in 1 s). It also makes
  the NAS login persistent, so the initiator logs in at boot.
- Start: wait for the NAS disk, open the cache (replaying the log), start
  the target, then log the drive in through the Windows iSCSI API with CHAP.
  Windows mounts the volume under the letter it remembers.
- Stop (`nasdisk stop`, or the Services console): log the drive out first,
  then close. If a program holds the drive, the stop fails and names it,
  using the Kernel-PnP event that Windows logs for the refused removal.
- Preshutdown: flush and dismount the volume while the disk is still
  served (forced, since programs may still hold files open), log the drive
  out, close the cache. If this is cut short, the log still holds every
  write that completed.
- Sleep, hibernation and Fast Startup need nothing extra: the process is
  frozen with the rest of Windows, and on resume the NAS connection's
  identity has changed, so writeback sends again from the verified point.
- `serve` stays for running in a console.

## 6. Status and alerts

- The service writes a status file every second
  (`C:\ProgramData\nasdisk\<name>.status`): NAS link state and since when,
  log use, writeback rate and progress, read hit rate, the last error.
  `nasdisk status` prints it.
- Warnings and errors go to the Application event log (source `nasdisk`,
  messages through `EventCreate.exe`'s generic message table). Critical
  ones also open a message box in the signed-in session (`WTSSendMessage`),
  since a service cannot show notifications itself: NAS down for 30 s while
  the log is over 50% full, log over 90% full, the link fenced, a refused
  rollback, a cache device error. A tray icon remains a later extra.

## 7. Faster writeback

**What limits it.** The statistics `serve` printed every second in the
Phase 2 and Phase 3 trials:

| Situation | Written back | Batches per second | NAS flushes per second |
| --- | --- | --- | --- |
| Log under half full | 222 to 265 MiB/s | 8 to 10 | 0 |
| Log over half full | about 94 MiB/s | 3 | 3 |
| Random 4 KiB rewrites | about 32 MiB/s | 2 | 2, forced by overlaps |

Once the log is half full, Phase 2 verifies after every 32 MiB batch and
sends nothing while the NAS flushes. A NAS flush makes ZFS write all it
has not synced yet, so it takes longer the more was sent since the last
one: about 0.2 s after 32 MiB, 2 to 5 s after 1.3 GiB. Verifying less
often therefore saves little by itself; what helps is to keep sending
while the NAS flushes. The 7 GiB copies in both trials forced no overlap
verifies, so the overlap rule is not what slows copies down. Random 4 KiB
rewrites are bound by the NAS, which takes about 8,000 random 4 KiB writes
a second into 64 KiB zvol blocks.

**Changes.**

- **Verify in the background.** A verify thread runs the verify (header
  marker, NAS flush, connection check, superblock, SSD flush) while
  writeback keeps sending. Its target is the point up to which every
  write was acknowledged when it began; what is sent meanwhile waits for
  the next verify. One verify runs at a time.
- **When to verify**: once a quarter of the log or 1 GiB (whichever is
  less) was sent since the last verify; back to back while the log is
  more than half full; every 5 s while data flows; 1 s after writeback
  runs out of work.
- **The overlap rule while a verify runs.** A batch still may not touch a
  sector sent since the verified point on the SSD. If that earlier send
  is covered by the running verify, the batch waits for it; otherwise it
  waits until a verify that covers the earlier send has finished. So
  every sector is still sent at most once since the verified point, and
  sending again after a crash writes the same values in the same epoch
  order.
- **Pipelined sending.** Eight sender threads, started once, take a
  batch's NAS writes from a queue. Batches of one epoch may be in flight
  together (the overlap rule keeps their sectors apart). The first batch
  of a new epoch goes out only once every earlier write is acknowledged,
  so the NAS still sees epochs in order. The next batch is read from the
  SSD and planned while the current one is in flight. A batch counts as
  sent once all its writes and all earlier batches are acknowledged.
- **Counters**: time in NAS flushes and in verifies, waits at epoch
  boundaries and for a running verify, writes in flight on average, and
  the read-cache copies of section 9, printed with serve's statistics.

Goal: writeback at the speed of the link (about 265 MiB/s over today's
2.5 GbE) also while the log is more than half full, as far as the NAS's
flushes keep up (it flushed 1.3 GiB in 2 to 5 s in the trials).

**Considered and left out: NAS markers instead of overlap verifies.**
Writing the header marker after each batch, one small write instead of a
NAS flush, would let writeback send again from the marker and drop the
overlap verifies. But a marker written after a NAS crash that Windows hid
could claim writes the NAS had lost, and a beast crash before the next
check would then lose them for good. The copies forced no overlap
verifies anyway.

## 8. Writeback yields to reads

While foreground reads wait on the NAS, writeback keeps at most 2 writes
in flight instead of 8, unless the log is over 75% full. A read command
queues behind the writes already sent on the same connection: 8 writes of
1 MiB hold the link for about 30 ms, 2 for about 8 ms.

## 9. Written data in the read cache

Before a sender writes a unit to the NAS, it copies the unit's whole
4 KiB blocks into read-cache lines (allocated like a new fill, in the
S3-FIFO small queue) and marks them pending, tagged with the end of the
batch. Pending blocks are not valid: reads still take that data from the
log. The first verify that covers the batch makes them valid if

- the slot still holds the line and no write to those blocks started
  since (a write clears pending blocks as it clears valid ones),
- no write to the line is in flight,
- and no dirty extent covers them (a newer version is in the log).

Otherwise they are dropped, as are all pending blocks when writeback
starts again from the verified point. A slot holds the pending blocks of
one batch only; older ones are dropped. A batch counts as sent only after
its copies are pending, so no verify can cover it before. The read cache
still only holds data the NAS has durably, a freshly installed game is
already on the SSD, and random reads after heavy writes hit the cache. It
costs one SSD write per byte written back; `cache_writes = no` turns it
off.

## 10. TRIM

The target reports an optimal unmap granularity of 64 KiB, the zvol's block
size, so Windows aligns its trims with blocks ZFS can free. Windows'
retrim logs "slab size is too small" (Defrag event 264) for this disk but
still trims; that stays.

Writeback never skips a TRIM (found by the crash simulator once it sent
the writes of a batch one at a time). A trimmed range reads as zeros from
the log, and a TRIM that writeback merged over earlier writes of its batch
replaces them; a NAS that kept its old data there would hold data older
than those writes, next to later epochs. So a TRIM the NAS refuses is
written back as zeros (ZFS keeps compressed zero blocks as holes, so the
space is freed too), and one that fails because the NAS is unreachable
fails its batch like a write: writeback sends it again from the verified
point. Until Step 2 such TRIMs were only counted.

## Testing

- The crash simulator gains NAS hangs (requests block until released),
  NAS disk removal and return under a new handle, hidden NAS reboots (lose
  unflushed writes, keep the link up, change the connection identity), and
  rollbacks (while beast is down, the NAS volume is replaced by an earlier
  state of itself). It also interleaves, in random order, the NAS writes
  of the batches in flight, the steps of a running verify, and crashes.
  Its checks stay, plus: open refuses exactly when the log
  or the read cache would mix states; written-back blocks in the read cache
  equal the NAS.
- Engine tests for deadlines, abandoned writes, NOT READY errors, fencing,
  the header copies, and the new commands.
- Target tests for aborts that do not stall the connection and for the new
  sense codes.
- End-to-end tests of the commands against `serve`: a refused rollback,
  `cache-discard`, `cache-create --replace` with and without
  `--discard-unwritten`, and `image-release --force` after a lost cache.
- Beast trials, one per step below.

## Steps

1. **Safety**: the NAS link, the connection check, the header marker and
   rollback checks, the protective commands, the target's aborts and sense
   codes. Trial (`scripts/trial-phase3.ps1`): restart the NAS's iSCSI
   service during a copy; stop it for longer than Windows' 60 s hold while
   a read of uncached data waits and writes go on; snapshot the test zvol,
   write past the snapshot, kill serve and roll the zvol back. The script
   changes the NAS with `midclt` over SSH and refuses if another computer
   is logged in to the NAS's iSCSI service.
2. **Speed**: sections 7 to 10. Trial: the Phase 2 copy and benchmarks
   again, with writeback timing: a copy larger than the log must write
   back at 200 MiB/s or more, reads of uncached data are timed while
   writeback runs, and the copy must read back from the SSD after it was
   written back.
3. **Service**: sections 5 and 6 and `detach`. Trial: install the service,
   kill it during a copy, stop it with a file open, and restart beast once.
