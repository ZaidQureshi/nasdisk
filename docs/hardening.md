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
- The Service Control Manager waits for a service's control handler to
  return before it sends controls to other services (30 s at most).
- Once the Service Control Manager has sent a service
  `SERVICE_CONTROL_STOP`, it sends that service no other control, whatever
  the service does next (so since Windows XP SP2). A service that refused a
  stop and kept running would get no preshutdown notification. Controls
  128-255 are the service's own and carry no such rule.
- When a program holds the disk or one of its volumes open, the initiator
  refuses a logout (`ISDSC_DEVICE_BUSY_ON_SESSION`, 0xEFFF0040) and
  Kernel-PnP logs event 225 in the System log, naming the program and its
  process id (the Phase 2 trials met it with Task Manager open).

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
the check's cost is measured on the test PC (serve's totals print it).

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

### Commands

- `nasdisk service install -c CONFIG` copies the program to
  `%ProgramFiles%\nasdisk\nasdisk.exe` (a LocalSystem service must not run
  a file its user can replace) and registers the service `nasdisk-<name>`:
  LocalSystem, automatic start, depending on MSiSCSI, a 60 s preshutdown
  allowance, and recovery actions that restart it 5 s after a crash (5 s,
  5 s, then 60 s, the count reset after a day), well inside the
  initiator's 60 s hold. Only crashes restart it: a start that fails for a
  reason that will not go away (a refused rollback, a missing cache) stops
  the service with an error instead of looping. It also registers the
  event log source. Installing again updates the registration.
- `nasdisk service start` starts it and waits until the drive is logged
  in; `nasdisk service uninstall` stops it (as `stop` below) and removes it.
- `nasdisk stop` stops the service (its own control, 130; see Stop), or a
  console `serve` through its stop event, and waits.
- `nasdisk detach` asks the service to log the drive out, write everything
  back, release the volume and stop (a service control, 128). `nasdisk
  status` shows the progress. The service stays installed and starts again
  at the next boot.
- `nasdisk service-run` is what the Service Control Manager starts; `serve`
  stays for running in a console, and `serve --login` makes it log the
  drive in and out as the service does.

### The NAS login

The NAS disk must be there before anything else. Optional configuration
(`nas_target`, `nas_portal`, `nas_chap_user`, `nas_chap_secret_file`) lets
the service log in to the NAS itself: if the initiator has no session to
that target at all, the service adds it as a static target (not
persistent) and logs in with CHAP, at once and then every 5 s until it
works or a stop is requested. If Windows has a persistent login to that
target (`ReportIScsiPersistentLoginsW`), which it makes by itself at boot,
that login gets 20 s first. A NAS session that exists but is reconnecting
is left to the initiator, so the NAS is never logged in twice (without
MPIO that would show the volume as two disks, which nasdisk refuses).
Without these settings the service waits for the disk.

The service reports itself running at once and waits inside, so a NAS that
is off for hours keeps it in "waiting for the NAS volume" rather than
failing the start. The first minute of waiting is normal at boot, while
the network comes up, and is logged as information; after it, one warning
(event 200) says the service is still waiting and why, with the login's
own problem if there is one, and each new reason is a warning too.

### Start

Wait for the NAS disk (and log in to it, above), open the cache (replaying
the log), start the target, then log the drive in through the Windows
iSCSI API: a static target `127.0.0.1:<port>` (not persistent) and
`LoginIScsiTargetW` with the loopback CHAP secret, not persistent either,
since the drive must only appear once nasdisk serves it. If a session to
our target already exists (the service was restarted after a crash and the
initiator is reconnecting, or a console serve was replaced), it is reused,
not logged in again. The disk is then made online and writable
persistently, if Windows remembered it otherwise, and Windows mounts the
volume under the letter it remembers. A failed login is retried every 10 s;
the target serves meanwhile, and writeback goes on.

### Stop

The service does not accept Windows' own stop (`SERVICE_CONTROL_STOP`):
after sending it the Service Control Manager sends the service nothing
else, so a stop refused because the drive is in use would leave a running
service that never hears of the shutdown. The Services console's Stop is
therefore greyed out and `sc stop` answers that the control is not valid;
stopping MSiSCSI, which the drive needs, fails too while the service runs,
since the service depends on it. `nasdisk stop` sends the service's own
control 130 instead.

The handler only records the request and returns (the Service Control
Manager waits for a handler before it sends controls to any other
service); the service's main loop then logs the drive out with
`LogoutIScsiTarget`, without forcing anything. Windows asks every program
with a handle on the disk or its volume; if one refuses, the logout fails
with `ISDSC_DEVICE_BUSY_ON_SESSION` and Windows logs Kernel-PnP event 225
in the System log, naming the program and its process id. The service then
stays running, still taking controls, reports "stop refused: <program>
(process N) has the drive open" in the status file (with the time in
milliseconds, so `nasdisk stop` matches it to its own request) and the
event log, and `nasdisk stop` prints it and fails. Only once the logout
succeeded does the service report stop pending, stop the target and close
the cache. While the service waits for the NAS volume a stop ends it at
once (nothing is served yet), and a detach is refused (the log can only be
written back to the NAS).

### Preshutdown

At shutdown the drive must be dismounted while nasdisk still serves it:
after the service has stopped, Windows' final flush of the volume would
fail and leave it dirty. On `SERVICE_CONTROL_PRESHUTDOWN` the service reports stop
pending from the handler itself, then, with stop-pending checkpoints every
second:

1. finds the drive's disk through the session's devices, and each volume
   on that disk (`FindFirstVolumeW`, `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`);
2. flushes each volume (`FlushFileBuffers` on the volume), tries to lock
   it, and dismounts it (`FSCTL_DISMOUNT_VOLUME`, which also works with
   files open: programs that still hold one, such as other services, get
   errors from then on);
3. logs the drive out, retrying for 3 s; if Windows still refuses, takes the
   disk offline (not persistently) and tries once more;
4. stops the target and closes the cache, which saves the map.

User programs have been closed by then. If this is cut short (the
allowance is 60 s), the log still holds every write that completed, and
the next start is cold.

Sleep, hibernation and Fast Startup need nothing extra: the process is
frozen with the rest of Windows (Fast Startup hibernates the services, so
no preshutdown comes), the loopback connection survives, and on resume the
NAS connection's identity has changed, so writeback sends again from the
verified point.

### Detach

The control is accepted only after the same polite logout as a stop. The
service then keeps running with the drive logged out, waits until the log
is empty (writeback goes on; a NAS that is down only delays it), and closes
the cache, which releases the volume (a new generation, not tied to this
cache). The status file then says `detached` with the time, which is how
`nasdisk detach` knows it finished rather than stopped early. A stop during
a detach stops at once and leaves the rest of the log for the next start.

A panic on any thread ends the service's process (after logging it and an
event 300), so the Service Control Manager restarts it and the log is
replayed, rather than serving on with a thread of the engine or the target
gone. So does serving that ends by itself with no stop asked for (the
listener failed): the process exits as a crash would. A start that fails
is not retried.

## 6. Status and alerts

- `serve` and the service write a status file every second (`status_path`,
  default `<name>.status` beside the configuration file), replacing it
  through a temporary file: state (starting, waiting for the NAS volume,
  serving, detaching, stopping, stopped) and since when, process id, NAS
  link state and since when, whether the drive is logged in and its disk
  number, log use, writeback rate over the last 10 s and in all, the read
  hit rate over the last minute, the bytes left while detaching, the last
  error, and the last refused stop. Numbers also appear raw (bytes, Unix
  seconds) for scripts. `nasdisk status` prints it, says when it is stale
  (more than 5 s old: serve is not running), and on Windows adds the
  service's state.
- The service logs to `log_path` (default `<name>.log` beside the
  configuration file) with the time of day on each line, starting a new
  file at 64 MiB and keeping one old one.
- Warnings and errors also go to the Application event log, source
  `nasdisk`, with `EventCreate.exe`'s message table (event ids 1-1000 show
  the text as it is): 100 started, 101 stopped, 102 detached, 200 warning,
  201 stop refused, 202 NAS down with the log filling, 203 log nearly full,
  300 error, 301 start refused, 302 link fenced, 303 cache device errors.
  At most 30 warnings an hour reach the event log; the rest only the file.
  A line that has an event of its own (an alert, a refused stop or start,
  a crash) is written once, with its own id, not also as 200 or 300.
- Alerts open a message box in the console session (`WTSSendMessageW`,
  not waiting for an answer), since a service cannot show notifications:
  the NAS down for 30 s while the log is over half full, the link fenced,
  a refused start, cache device errors. Each fires at most once an hour
  and again only after its condition has cleared. The log over 90% full
  is only an information event (203): a big copy fills the log whenever
  the NAS takes writes more slowly than the SSD, which needs no one to
  act, and the first service trial showed its box taking the foreground
  in the middle of a copy. A tray icon remains a later extra.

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

**Trial, December 11.** Writeback reaches the link: 270 to 284 MiB/s
with 8 writes in flight in every second the NAS keeps up, also while it
flushes. The averages while the log is busy are lower: 187 MiB/s for the
7 GiB copy (114 in Step 1), 219 for 1 MiB writes that fill the log, 200
for 40 s of 1 MiB writes. Two things pull them down:

- The NAS falls behind for 9 to 17 s at a time, after 15 to 30 s at link
  speed: 81 MiB/s on average then, with 8 writes in flight and its
  flushes taking 4 to 6.5 s. That is the NAS's disks and ZFS's write
  throttle, not the link or the pipeline.
- In the copy, once the log is full, batches wait for overlap verifies
  (NTFS rewrites its metadata) and at epoch ends, with 1.3 to 8 writes in
  flight.

Random 4 KiB writes went back at 18 MiB/s: a batch, then a NAS flush
forced by overlaps, in turn, each flush about twice as slow as in Phase 2
while the NAS was still writing out the 11 GiB sent just before.

Run 2 (`edced5f`) found the same picture with a slower NAS: the copy
wrote back at 170 MiB/s (its NAS flushes averaged 863 ms, against 518 ms
in run 1), the filling log at 186, 40 s of 1 MiB writes at 223, random
4 KiB writes at 18. Every second with 8 writes in flight and the NAS
keeping up still ran at 280 to 285 MiB/s. In the copy, the slow seconds
are partly the NAS (8 writes in flight, few acknowledged) and partly the
waits at epoch ends, which drain the writes in flight while those
acknowledgements are slow.

**Considered and left out: NAS markers instead of overlap verifies.**
Writing the header marker after each batch, one small write instead of a
NAS flush, would let writeback send again from the marker and drop the
overlap verifies. But a marker written after a NAS crash that Windows hid
could claim writes the NAS had lost, and a PC crash before the next
check would then lose them for good. The copies forced no overlap
verifies anyway.

## 8. Writeback yields to reads

While foreground reads wait on the NAS, writeback keeps at most 2 writes
in flight instead of 8, unless the log is over 75% full. A read command
queues behind the writes already sent on the same connection: 8 writes of
1 MiB hold the link for about 30 ms, 2 for about 8 ms.

**Reads have command threads of their own.** The target ran every media
command from one queue on 8 threads. A write that finds the log full
waits, holding its thread, until a verify frees room; 8 such writes left
reads queued behind them. In the Step 2 trial, uncached 64 KiB reads took
0.7 ms on average alone and 33 ms at most while writes went on at
150 MB/s, but up to 4.7 s while the log was full, as long as the longest
write waited. Reads (READ and VERIFY) now run on 8 threads of their own,
and serve's statistics show how long reads waited for a thread. Reads can
still wait when waiting writes fill the 128-command window or Windows'
queue for the disk; this does not change that.

Run 2 of the trial: reads timed while the log was full averaged 0.47 ms
(58 ms in run 1) and took 142 ms at most (4.7 s), and in every second of
that test reads waited about 0.01 ms for a thread. Most of those reads
came from the SSD, though, in both runs: DiskSpd draws the same random
offsets each time, and the three read tests shared one file, so each
reread what the one before had cached. The 1,400 reads that did go to
the NAS took 9 to 17 ms (per-second averages) while writeback kept the
link full with 8 writes in flight, and about 1.1 ms while writes went on
at 150 MB/s, with writeback holding back to 2. The script now gives each
read test a file of its own and notes how much of it came from the SSD.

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
  rollbacks (while the PC is down, the NAS volume is replaced by an earlier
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
- Trials on the test PC, one per step below.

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
   written back. Run 1 (December 11): 7 of 8 checks; the copy wrote back
   at 187 MiB/s (section 7), and reads waited behind writes while the log
   was full, which gave reads their own threads (section 8). Run 2
   (`edced5f`): reads no longer wait behind writes; the copy wrote back
   at 170 MiB/s, again under 200, with the NAS flushing more slowly than
   in run 1 (section 7).
3. **Service**: sections 5 and 6 and `detach`. Trial
   (`scripts/trial-phase3-service.ps1`): install the service and let it log
   in to the NAS and the drive; kill it during a copy (Windows restarts it
   and the copy completes); try Windows' own stop (refused) and
   `nasdisk stop` with a file open (refused, naming the program), then stop
   it after closing the file; start it again (warm) and read the files
   back; show a test alert; detach, empty the cache and read everything
   back from the NAS. Then, with `-Reboot` and your OK, restart the PC once:
   a one-time task that runs at the next sign-in checks that the drive was
   dismounted at shutdown and served again at boot, warm, with a clean
   volume and every file intact, then removes the service. Run 1
   (December 11, without `-Reboot`): killed 1.2 s into a copy, with 711
   MiB in the log, the service was started again by Windows 7 s later,
   took over the drive's session (same disk) and the copy completed; the
   script then stopped on its own bug (a single event has no `.Count`
   under strict mode), fixed for run 2. Run 2 (December 11, `edced5f`,
   without `-Reboot`): 28 of 28 checks. Killed 1.6 s into the copy (1,086
   MiB in the log), the service was serving again 7 s later on the same
   disk, and the copy completed; Windows' own stop was refused (1052), and
   `nasdisk stop` was refused while a file was open, naming the program,
   then stopped 1 s after it closed; it started again warm (3.8 GiB of
   cached lines) and every file read back intact; the detach wrote back
   2,080 MiB in 11.5 s and released the volume; after the cache was
   emptied every file read back intact from the NAS. One event per thing,
   and no box for the nearly full log. Run 3 (December 11, `edced5f`,
   with `-Reboot`): 39 of 39 checks. The PC restarted with 915 MiB in the
   log; at shutdown the service flushed, dismounted and logged the drive
   out in 5.3 s, and the volume came back clean (no unexpected-shutdown
   event, nothing for a repair to find). The service started 11 s after
   Windows was up, logged in to the NAS itself and had the drive back 22 s
   later, warm (10.3 GiB of cached lines), with every file intact. The log
   had drained before the shutdown, so replay after a restart is covered
   by the kill test only. The run showed a warning at every boot while the
   service waited for its own NAS login, a fixed 20 s wait for a
   persistent login the PC does not have (most of the 33 s from boot to the
   drive), and a status file that kept naming the disk after a stop; all
   three fixed in `f1398de` (the NAS login above, and the status file's
   drive line is updated at a stop).
