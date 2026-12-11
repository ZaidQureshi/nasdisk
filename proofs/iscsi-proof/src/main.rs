//! Phase 0 proof for the Linux and macOS NAS backend: a minimal user-mode
//! iSCSI initiator, run against the NAS's test volume.
//!
//! ```text
//! iscsi-proof run --portal HOST[:PORT] --target IQN --results DIR
//!                 [--initiator IQN] [--chap-user USER --chap-file FILE] [--lun N]
//!                 [--expect-serial SERIAL --write yes] [--scratch-mib 256]
//!                 [--scratch-at BYTES] [--speed-secs 10] [--idle-secs 70]
//!                 [--fence-expect yes|no] [--fence-rounds 5]
//! iscsi-proof restore --portal ... --target ... [--chap-user ... --chap-file ...]
//!                 --backup DIR/scratch-backup.bin
//! iscsi-proof selftest --results DIR [--idle-secs 5] [--speed-secs 3]
//! ```
//!
//! Writes happen only with `--write yes`, and only when the volume's serial
//! number is the one `--expect-serial` names. They go to one scratch range
//! (256 MiB from the middle of the volume by default), which is saved to
//! the results folder first and written back at the end. If the run dies
//! before that, `restore` writes the saved copy back.
//!
//! `selftest` runs the same steps against this repository's own target,
//! in memory, so CI can check the initiator on Linux and macOS.

#![allow(clippy::too_many_arguments)]

mod scsi;
mod session;

use scsi::{Capacity, Seen};
use session::{LoginOptions, Session};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

struct Args {
    cmd: String,
    opts: HashMap<String, String>,
}

impl Args {
    fn parse() -> Result<Args, String> {
        let mut it = std::env::args().skip(1);
        let cmd = it.next().ok_or("missing command: run, restore or selftest")?;
        let mut opts = HashMap::new();
        while let Some(k) = it.next() {
            let key = k.strip_prefix("--").ok_or(format!("unexpected argument {k:?}"))?;
            let v = it.next().ok_or(format!("--{key} needs a value"))?;
            opts.insert(key.to_string(), v);
        }
        Ok(Args { cmd, opts })
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.opts.get(k).map(String::as_str)
    }

    fn need(&self, k: &str) -> Result<&str, String> {
        self.get(k).ok_or(format!("--{k} is required"))
    }

    fn num(&self, k: &str, default: u64) -> Result<u64, String> {
        match self.get(k) {
            Some(v) => v.parse().map_err(|_| format!("--{k} needs a number")),
            None => Ok(default),
        }
    }

    fn yes(&self, k: &str, default: bool) -> bool {
        self.get(k).map(|v| v == "yes").unwrap_or(default)
    }

    fn login_options(&self) -> Result<LoginOptions, String> {
        let chap = match (self.get("chap-user"), self.get("chap-file")) {
            (Some(u), Some(f)) => {
                let s = fs::read_to_string(f).map_err(|e| format!("cannot read the CHAP secret file {f}: {e}"))?;
                Some((u.to_string(), s.trim().as_bytes().to_vec()))
            }
            (None, None) => None,
            _ => return Err("give both --chap-user and --chap-file, or neither".into()),
        };
        Ok(LoginOptions {
            portal: self.need("portal")?.to_string(),
            target: self.need("target")?.to_string(),
            initiator: self.get("initiator").unwrap_or("iqn.2026-12.local.nasdisk:proof").to_string(),
            isid: LoginOptions::random_isid(),
            chap,
            lun: self.num("lun", 0)? as u16,
            max_recv: 262_144,
            max_burst: 1 << 20,
            first_burst: 262_144,
            timeout: Duration::from_secs(15),
        })
    }
}

fn main() {
    let r = Args::parse().and_then(|a| match a.cmd.as_str() {
        "run" => run_cmd(&a),
        "restore" => restore_cmd(&a),
        "selftest" => selftest_cmd(&a),
        c => Err(format!("unknown command {c:?}: use run, restore or selftest")),
    });
    match r {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("iscsi-proof: {e}");
            std::process::exit(2);
        }
    }
}

/// Step results, printed as they come and written to summary.md.
struct Report {
    started: Instant,
    rows: Mutex<Vec<(String, &'static str, String)>>,
    log: Mutex<File>,
    dir: PathBuf,
}

impl Report {
    fn new(dir: &Path) -> Result<Report, String> {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let log = File::create(dir.join("log.txt")).map_err(|e| e.to_string())?;
        Ok(Report { started: Instant::now(), rows: Mutex::new(Vec::new()), log: Mutex::new(log), dir: dir.to_path_buf() })
    }

    fn log(&self, msg: &str) {
        let line = format!("[{:7.1}] {msg}", self.started.elapsed().as_secs_f64());
        println!("{line}");
        let _ = writeln!(self.log.lock().unwrap(), "{line}");
    }

    fn step(&self, name: &str, result: &'static str, detail: &str) {
        self.log(&format!("{result}: {name}: {detail}"));
        self.rows.lock().unwrap().push((name.to_string(), result, detail.to_string()));
    }

    fn failed(&self) -> bool {
        self.rows.lock().unwrap().iter().any(|r| r.1 == "FAIL")
    }

    fn finish(&self, title: &str) -> bool {
        let mut s = format!("# {title}\n\n| Step | Result | Detail |\n|---|---|---|\n");
        for (n, r, d) in self.rows.lock().unwrap().iter() {
            s.push_str(&format!("| {n} | {r} | {} |\n", d.replace('|', "/")));
        }
        let _ = fs::write(self.dir.join("summary.md"), &s);
        println!("\n{s}");
        if let Ok(p) = std::env::var("GITHUB_STEP_SUMMARY") {
            if let Ok(mut f) = OpenOptions::new().append(true).open(p) {
                let _ = f.write_all(s.as_bytes());
            }
        }
        !self.failed()
    }
}

/// What the steps share.
struct Plan {
    opts: LoginOptions,
    expect_serial: Option<String>,
    write: bool,
    scratch_mib: u64,
    scratch_at: Option<u64>,
    speed_secs: u64,
    idle_secs: u64,
    fence_expect: bool,
    fence_rounds: u64,
}

struct Volume {
    cap: Capacity,
    serial: String,
    max_xfer_blocks: u32,
    unmap_granularity: u32,
    write_ok: bool,
    scratch_lba: u64,
    scratch_blocks: u64,
}

impl Volume {
    fn block(&self) -> u32 {
        self.cap.block
    }

    fn mib_blocks(&self) -> u32 {
        (MIB / self.cap.block as u64) as u32
    }
}

fn run_cmd(a: &Args) -> Result<bool, String> {
    let plan = Plan {
        opts: a.login_options()?,
        expect_serial: a.get("expect-serial").map(str::to_string),
        write: a.yes("write", false),
        scratch_mib: a.num("scratch-mib", 256)?,
        scratch_at: a.get("scratch-at").map(|v| v.parse().map_err(|_| "--scratch-at needs a byte offset".to_string())).transpose()?,
        speed_secs: a.num("speed-secs", 10)?,
        idle_secs: a.num("idle-secs", 70)?,
        fence_expect: a.yes("fence-expect", true),
        fence_rounds: a.num("fence-rounds", 5)?,
    };
    let rep = Report::new(Path::new(a.need("results")?))?;
    Ok(run(&plan, &rep, &format!("iSCSI initiator proof against {}", plan.opts.target)))
}


fn login(plan: &Plan, isid: [u8; 6]) -> Result<Session, String> {
    let mut o = plan.opts.clone();
    o.isid = isid;
    Session::login(&o).map_err(|e| e.to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

/// Runs every step; returns false if any failed.
fn run(plan: &Plan, rep: &Report, title: &str) -> bool {
    rep.log(&format!("iscsi-proof {} on {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS));
    rep.log(&format!("portal {}, target {}, initiator {}", plan.opts.portal, plan.opts.target, plan.opts.initiator));

    // 1. Login.
    let s = match login(plan, LoginOptions::random_isid()) {
        Ok(s) => s,
        Err(e) => {
            rep.step("1. Log in", "FAIL", &e);
            return rep.finish(title);
        }
    };
    let n = &s.neg;
    for (k, v) in &n.target_keys {
        if !k.starts_with("CHAP_") {
            rep.log(&format!("target key {k}={v}"));
        }
    }
    rep.step(
        "1. Log in",
        "PASS",
        &format!(
            "in {}, authentication {}, ISID {}, TSIH {}, command window {}, target takes data segments up to {} bytes, \
             bursts {} / {} bytes, ImmediateData {}, InitialR2T {}",
            ms(n.login_time),
            n.auth,
            hex(&s.isid),
            n.tsih,
            n.cmd_window,
            n.target_max_recv,
            n.first_burst,
            n.max_burst,
            yes_no(n.immediate_data),
            yes_no(n.initial_r2t)
        ),
    );

    // 2. Identify.
    let vol = match identify(plan, rep, &s) {
        Some(v) => v,
        None => return rep.finish(title),
    };

    // 3. Read.
    step_read(rep, &s, &vol);

    // 4 and 5. Write, flush, read back, unmap.
    let mut backup = None;
    if vol.write_ok {
        match save_scratch(rep, &s, &vol, &plan.opts.target) {
            Ok(p) => backup = Some(p),
            Err(e) => rep.step("4. Save the scratch range", "FAIL", &e),
        }
    }
    let writes = vol.write_ok && backup.is_some();
    if writes {
        step_write(rep, &s, &vol);
        step_unmap(rep, &s, &vol);
    } else {
        rep.step("4. Write, flush, read back", "SKIP", "writes not enabled (--write yes and a matching --expect-serial)");
    }

    // 6. Keep-alive.
    step_keepalive(plan, rep, &s);

    // 7. Drop and log in again.
    step_relogin(plan, rep, &vol);

    // 8. Fence.
    if writes {
        step_fence(plan, rep, &s, &vol);
    } else {
        rep.step("8. Fence with session reinstatement", "SKIP", "needs writes");
    }

    // 9. Speed.
    step_speed(plan, rep, &s, &vol, writes);

    // 10. Restore.
    if let Some(p) = backup {
        step_restore(rep, &s, &vol, &p);
    }
    match s.logout(Duration::from_secs(10)) {
        Ok(r) => rep.log(&format!("logout response {r}")),
        Err(e) => rep.log(&format!("logout: {e}")),
    }
    rep.finish(title)
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "Yes"
    } else {
        "No"
    }
}

fn identify(plan: &Plan, rep: &Report, s: &Session) -> Option<Volume> {
    if let Err(e) = scsi::test_unit_ready(s) {
        rep.log(&format!("TEST UNIT READY: {e}"));
    }
    let cap = match scsi::read_capacity(s) {
        Ok(c) => c,
        Err(e) => {
            rep.step("2. Identify the volume", "FAIL", &format!("READ CAPACITY(16): {e}"));
            return None;
        }
    };
    let std_inq = scsi::inquiry(s, None).unwrap_or_default();
    let (vendor, product, rev) = if std_inq.len() >= 36 {
        (scsi::ascii(&std_inq[8..16]), scsi::ascii(&std_inq[16..32]), scsi::ascii(&std_inq[32..36]))
    } else {
        Default::default()
    };
    let serial = match scsi::inquiry(s, Some(0x80)) {
        Ok(d) if d.len() >= 4 => scsi::ascii(&d[4..(4 + d[3] as usize).min(d.len())]),
        Ok(_) => String::new(),
        Err(e) => {
            rep.log(&format!("INQUIRY VPD 0x80: {e}"));
            String::new()
        }
    };
    let (mut max_xfer, mut unmap_gran, mut max_unmap) = (0u32, 0u32, 0u32);
    match scsi::inquiry(s, Some(0xb0)) {
        Ok(d) if d.len() >= 32 => {
            let be = |o: usize| u32::from_be_bytes(d[o..o + 4].try_into().unwrap());
            max_xfer = be(8);
            max_unmap = be(20);
            unmap_gran = be(28);
            rep.log(&format!(
                "block limits: max transfer {} blocks, optimal transfer {} blocks, max unmap {} blocks in {} descriptors, unmap granularity {} blocks",
                be(8), be(12), be(20), be(24), be(28)
            ));
        }
        Ok(_) => {}
        Err(e) => rep.log(&format!("INQUIRY VPD 0xB0: {e}")),
    }
    let mut provisioning = String::from("not reported");
    match scsi::inquiry(s, Some(0xb2)) {
        Ok(d) if d.len() >= 7 => {
            provisioning = format!(
                "type {} (0 full, 1 resource, 2 thin), UNMAP {}, LBPRZ {}",
                d[6] & 7,
                yes_no(d[5] & 0x80 != 0),
                (d[5] >> 2) & 7
            );
        }
        Ok(_) => {}
        Err(e) => rep.log(&format!("INQUIRY VPD 0xB2: {e}")),
    }
    let wce = match scsi::write_cache_enabled(s) {
        Ok(Some(w)) => yes_no(w).to_string(),
        Ok(None) => "not reported".into(),
        Err(e) => format!("MODE SENSE failed: {e}"),
    };
    let luns = scsi::report_luns(s).map(|l| format!("{l:x?}")).unwrap_or_else(|e| e.to_string());
    let detail = format!(
        "{vendor} {product} {rev}, serial {serial}, {:.1} GiB in {}-byte blocks (physical {}), thin {}, unmapped reads zero {}, \
         provisioning {provisioning}, write cache {wce}, LUNs {luns}",
        cap.bytes() as f64 / (1u64 << 30) as f64,
        cap.block,
        cap.block << cap.physical_exponent,
        yes_no(cap.lbpme),
        yes_no(cap.lbprz),
    );
    let mut write_ok = false;
    let mut result = "PASS";
    let mut note = String::new();
    if plan.write {
        match &plan.expect_serial {
            Some(want) if want.trim().eq_ignore_ascii_case(serial.trim()) => write_ok = true,
            Some(want) => {
                result = "FAIL";
                note = format!("; the serial is not the expected {want}, so nothing is written");
            }
            None => note = "; writes need --expect-serial, so nothing is written".into(),
        }
    }
    rep.step("2. Identify the volume", result, &format!("{detail}{note}"));

    let block = cap.block as u64;
    if cap.block == 0 || MIB % block != 0 {
        rep.step("2. Identify the volume", "FAIL", "block size does not divide 1 MiB");
        return None;
    }
    let scratch_bytes = (plan.scratch_mib * MIB).min(cap.bytes() / 4 / MIB * MIB).max(MIB);
    let at = plan.scratch_at.unwrap_or(cap.bytes() / 2) / MIB * MIB;
    let at = at.min(cap.bytes().saturating_sub(scratch_bytes) / MIB * MIB);
    let _ = max_unmap;
    Some(Volume {
        cap,
        serial,
        max_xfer_blocks: if max_xfer == 0 { u32::MAX } else { max_xfer },
        unmap_granularity: unmap_gran.max(1),
        write_ok,
        scratch_lba: at / block,
        scratch_blocks: scratch_bytes / block,
    })
}

fn step_read(rep: &Report, s: &Session, vol: &Volume) {
    let name = "3. Read";
    let mb = vol.mib_blocks();
    if let Err(e) = scsi::read(s, 0, mb, vol.block()) {
        rep.step(name, "FAIL", &format!("first MiB: {e}"));
        return;
    }
    let n = (64 * MIB / vol.block() as u64).min(vol.scratch_blocks) / mb as u64;
    let t = Instant::now();
    for i in 0..n {
        if let Err(e) = scsi::read(s, vol.scratch_lba + i * mb as u64, mb, vol.block()) {
            rep.step(name, "FAIL", &format!("read at MiB {i} of the scratch range: {e}"));
            return;
        }
    }
    let secs = t.elapsed().as_secs_f64();
    rep.step(name, "PASS", &format!("{n} MiB one command at a time in {secs:.2} s ({:.0} MiB/s)", n as f64 / secs));
}

fn backup_paths(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("scratch-backup.bin"), dir.join("scratch-backup.txt"))
}

fn save_scratch(rep: &Report, s: &Session, vol: &Volume, target: &str) -> Result<PathBuf, String> {
    let (bin, txt) = backup_paths(&rep.dir);
    let mut f = File::create(&bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    let mb = vol.mib_blocks() as u64;
    let t = Instant::now();
    let mut lba = vol.scratch_lba;
    let end = vol.scratch_lba + vol.scratch_blocks;
    while lba < end {
        let n = mb.min(end - lba) as u32;
        let d = scsi::read(s, lba, n, vol.block()).map_err(|e| format!("reading the scratch range: {e}"))?;
        f.write_all(&d).map_err(|e| e.to_string())?;
        lba += n as u64;
    }
    f.sync_all().map_err(|e| format!("{}: {e}", bin.display()))?;
    let meta = format!(
        "target={target}\nserial={}\nblock={}\nlba={}\nblocks={}\n",
        vol.serial,
        vol.block(),
        vol.scratch_lba,
        vol.scratch_blocks
    );
    // Flushing needs a handle that can write (FlushFileBuffers on Windows).
    let mut m = File::create(&txt).map_err(|e| format!("{}: {e}", txt.display()))?;
    m.write_all(meta.as_bytes()).and_then(|_| m.sync_all()).map_err(|e| format!("{}: {e}", txt.display()))?;
    rep.log(&format!(
        "saved the scratch range ({} MiB at byte {}) to {} in {:.1} s",
        vol.scratch_blocks * vol.block() as u64 / MIB,
        vol.scratch_lba * vol.block() as u64,
        bin.display(),
        t.elapsed().as_secs_f64()
    ));
    Ok(bin)
}

/// Writes `blocks` blocks from `lba` with a pattern, in `chunk`-block
/// commands from `threads` threads.
fn write_range(
    s: &Session,
    vol: &Volume,
    lba: u64,
    blocks: u64,
    chunk: u32,
    threads: usize,
    tag: u8,
    gen: u64,
    fua: bool,
) -> Result<(), String> {
    let next = AtomicU64::new(0);
    let err: Mutex<Option<String>> = Mutex::new(None);
    let bs = vol.block() as usize;
    thread::scope(|sc| {
        for _ in 0..threads {
            sc.spawn(|| loop {
                let i = next.fetch_add(chunk as u64, Ordering::Relaxed);
                if i >= blocks || err.lock().unwrap().is_some() {
                    return;
                }
                let n = (chunk as u64).min(blocks - i);
                let mut buf = vec![0u8; n as usize * bs];
                scsi::fill_pattern(&mut buf, bs, lba + i, tag, gen);
                if let Err(e) = scsi::write(s, lba + i, Arc::new(buf), vol.block(), fua) {
                    *err.lock().unwrap() = Some(format!("write at LBA {}: {e}", lba + i));
                    return;
                }
            });
        }
    });
    match err.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Reads a range back and counts what each block holds.
fn survey(s: &Session, vol: &Volume, lba: u64, blocks: u64) -> Result<HashMap<Seen, u64>, String> {
    let mut out = HashMap::new();
    let mb = vol.mib_blocks() as u64;
    let bs = vol.block() as usize;
    let mut at = 0;
    while at < blocks {
        let n = mb.min(blocks - at);
        let d = scsi::read(s, lba + at, n as u32, vol.block()).map_err(|e| format!("read back at LBA {}: {e}", lba + at))?;
        for (i, b) in d.chunks(bs).enumerate() {
            *out.entry(scsi::classify(b, lba + at + i as u64)).or_insert(0) += 1;
        }
        at += n;
    }
    Ok(out)
}

/// Counts blocks by who wrote them: "16384 blocks of B", with the number
/// of distinct writes when there was more than one.
fn describe(seen: &HashMap<Seen, u64>) -> String {
    let mut by: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for (k, n) in seen {
        let key = match k {
            Seen::Pattern { tag, .. } => format!("{}", *tag as char),
            Seen::Zeros => "zeros".into(),
            Seen::Other => "other data".into(),
        };
        let e = by.entry(key).or_insert((0, 0));
        e.0 += n;
        e.1 += 1;
    }
    by.iter()
        .map(|(k, (n, gens))| if *gens > 1 && k.len() == 1 { format!("{n} blocks of {k} ({gens} writes)") } else { format!("{n} blocks of {k}") })
        .collect::<Vec<_>>()
        .join(", ")
}

fn only(seen: &HashMap<Seen, u64>, want: Seen, blocks: u64) -> bool {
    seen.get(&want).copied().unwrap_or(0) == blocks
}

fn step_write(rep: &Report, s: &Session, vol: &Volume) {
    let name = "4. Write, flush, read back";
    let before = s.stats();
    let mb = vol.mib_blocks();
    let (lba, blocks) = (vol.scratch_lba, vol.scratch_blocks.min(64 * MIB / vol.block() as u64));
    let t = Instant::now();
    if let Err(e) = write_range(s, vol, lba, blocks, mb, 4, b'W', 1, false) {
        rep.step(name, "FAIL", &e);
        return;
    }
    let wsecs = t.elapsed().as_secs_f64();
    let t = Instant::now();
    if let Err(e) = scsi::sync_cache(s) {
        rep.step(name, "FAIL", &format!("SYNCHRONIZE CACHE: {e}"));
        return;
    }
    let sync = t.elapsed();
    match survey(s, vol, lba, blocks) {
        Ok(seen) if only(&seen, Seen::Pattern { tag: b'W', gen: 1 }, blocks) => {}
        Ok(seen) => {
            rep.step(name, "FAIL", &format!("read back after 1 MiB writes: {}", describe(&seen)));
            return;
        }
        Err(e) => {
            rep.step(name, "FAIL", &e);
            return;
        }
    }
    // FUA writes of 64 KiB.
    let fua_blocks = (64 * 1024 / vol.block()).max(1);
    if let Err(e) = write_range(s, vol, lba, 16 * fua_blocks as u64, fua_blocks, 1, b'F', 2, true) {
        rep.step(name, "FAIL", &format!("FUA: {e}"));
        return;
    }
    // One large command, as large as the target allows up to 8 MiB.
    let big = (8 * mb).min(vol.max_xfer_blocks);
    let big_lba = lba + 16 * mb as u64;
    if let Err(e) = write_range(s, vol, big_lba, big as u64, big, 1, b'L', 3, false) {
        rep.step(name, "FAIL", &format!("{} KiB write: {e}", big as u64 * vol.block() as u64 / 1024));
        return;
    }
    // Small writes at odd block addresses.
    let small = (4096 / vol.block()).max(1) as u64;
    for k in 0..8u64 {
        if let Err(e) = write_range(s, vol, lba + 32 * mb as u64 + 3 + k * 1000, small, small as u32, 1, b'S', 4, false) {
            rep.step(name, "FAIL", &format!("small write: {e}"));
            return;
        }
    }
    if let Err(e) = scsi::sync_cache(s) {
        rep.step(name, "FAIL", &format!("SYNCHRONIZE CACHE: {e}"));
        return;
    }
    let checks = [
        (lba, 16 * fua_blocks as u64, Seen::Pattern { tag: b'F', gen: 2 }),
        (big_lba, big as u64, Seen::Pattern { tag: b'L', gen: 3 }),
    ];
    for (l, n, want) in checks {
        match survey(s, vol, l, n) {
            Ok(seen) if only(&seen, want, n) => {}
            Ok(seen) => {
                rep.step(name, "FAIL", &format!("read back at LBA {l}: {}", describe(&seen)));
                return;
            }
            Err(e) => {
                rep.step(name, "FAIL", &e);
                return;
            }
        }
    }
    let small_area = lba + 32 * mb as u64;
    match survey(s, vol, small_area, 8000 + small) {
        Ok(seen) => {
            let s4 = seen.get(&Seen::Pattern { tag: b'S', gen: 4 }).copied().unwrap_or(0);
            let w1 = seen.get(&Seen::Pattern { tag: b'W', gen: 1 }).copied().unwrap_or(0);
            if s4 != 8 * small || s4 + w1 != 8000 + small {
                rep.step(name, "FAIL", &format!("small writes read back as {}", describe(&seen)));
                return;
            }
        }
        Err(e) => {
            rep.step(name, "FAIL", &e);
            return;
        }
    }
    let after = s.stats();
    rep.step(
        name,
        "PASS",
        &format!(
            "64 MiB in 1 MiB writes ({:.0} MiB/s), FUA writes, one {} KiB write and 4 KiB writes at odd blocks all read back right; \
             SYNCHRONIZE CACHE took {}; R2Ts {}, Data-Out PDUs {}",
            64.0 / wsecs,
            big as u64 * vol.block() as u64 / 1024,
            ms(sync),
            after.r2ts - before.r2ts,
            after.data_out_pdus - before.data_out_pdus
        ),
    );
}

fn step_unmap(rep: &Report, s: &Session, vol: &Volume) {
    let name = "5. UNMAP";
    if !vol.cap.lbpme {
        rep.step(name, "INFO", "the volume does not report thin provisioning (LBPME 0); not tried");
        return;
    }
    let mb = vol.mib_blocks() as u64;
    let gran = (vol.unmap_granularity as u64).max(mb);
    let start = (vol.scratch_lba + 40 * mb).div_ceil(gran) * gran;
    let blocks = (4 * mb).div_ceil(gran) * gran;
    if start + blocks > vol.scratch_lba + vol.scratch_blocks {
        rep.step(name, "SKIP", "the scratch range is too small");
        return;
    }
    let t = Instant::now();
    if let Err(e) = scsi::unmap(s, start, blocks as u32) {
        rep.step(name, "FAIL", &format!("UNMAP of {} MiB: {e}", blocks / mb));
        return;
    }
    let took = t.elapsed();
    match survey(s, vol, start, blocks) {
        Ok(seen) => {
            let zeros = only(&seen, Seen::Zeros, blocks);
            let (result, what) = match (vol.cap.lbprz, zeros) {
                (true, true) => ("PASS", "reads zeros afterwards, as LBPRZ promises"),
                (true, false) => ("FAIL", "LBPRZ is set but the range does not read as zeros"),
                (false, true) => ("PASS", "reads zeros afterwards"),
                (false, false) => ("INFO", "LBPRZ is not set and the old data still reads back"),
            };
            rep.step(name, result, &format!("{} MiB in {}; {what} ({})", blocks / mb, ms(took), describe(&seen)));
        }
        Err(e) => rep.step(name, "FAIL", &e),
    }
}

fn step_keepalive(plan: &Plan, rep: &Report, s: &Session) {
    let name = "6. Keep-alive";
    let mut times = Vec::new();
    for _ in 0..20 {
        match s.ping(Duration::from_secs(10)) {
            Ok(d) => times.push(d.as_secs_f64() * 1000.0),
            Err(e) => {
                rep.step(name, "FAIL", &format!("NOP-Out ping: {e}"));
                return;
            }
        }
    }
    let pings0 = s.stats().target_pings;
    rep.log(&format!("idle for {} s", plan.idle_secs));
    thread::sleep(Duration::from_secs(plan.idle_secs));
    let st = s.stats();
    if let Some(why) = s.closed() {
        rep.step(name, "FAIL", &format!("the connection ended while idle: {why}"));
        return;
    }
    let mb = (MIB / 512) as u32;
    let read = scsi::read(s, 0, mb.min(8), 512).map(|_| ()).or_else(|_| scsi::test_unit_ready(s));
    let min = times.iter().cloned().fold(f64::MAX, f64::min);
    let max = times.iter().cloned().fold(0.0, f64::max);
    let avg = times.iter().sum::<f64>() / times.len() as f64;
    let events: Vec<String> = st.async_events.iter().map(|e| e.describe()).collect();
    let detail = format!(
        "ping {min:.2} / {avg:.2} / {max:.2} ms (min / avg / max); the target pinged {} times in {} s idle and got answers; async messages: {}",
        st.target_pings - pings0,
        plan.idle_secs,
        if events.is_empty() { "none".to_string() } else { events.join("; ") }
    );
    match read {
        Ok(()) => rep.step(name, "PASS", &format!("{detail}; a command after the idle time worked")),
        Err(e) => rep.step(name, "FAIL", &format!("{detail}; the command after the idle time failed: {e}")),
    }
}

fn step_relogin(plan: &Plan, rep: &Report, vol: &Volume) {
    let name = "7. Drop the connection, log in again";
    let isid = LoginOptions::random_isid();
    let c = match login(plan, isid) {
        Ok(c) => c,
        Err(e) => {
            rep.step(name, "FAIL", &format!("login: {e}"));
            return;
        }
    };
    let _ = scsi::test_unit_ready(&c);
    let stop = AtomicBool::new(false);
    let failed = AtomicU64::new(0);
    let done = AtomicU64::new(0);
    let span = (vol.cap.blocks / 128).max(1);
    thread::scope(|sc| {
        for t in 0..4u64 {
            let (c, stop, failed, done) = (&c, &stop, &failed, &done);
            sc.spawn(move || {
                let mut x = 0x9e37_79b9u64 ^ (t + 1);
                while !stop.load(Ordering::Relaxed) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    match scsi::read(c, (x % span) * 128, 128, vol.block()) {
                        Ok(_) => done.fetch_add(1, Ordering::Relaxed),
                        Err(_) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                    };
                }
            });
        }
        thread::sleep(Duration::from_secs(1));
        c.drop_connection();
        thread::sleep(Duration::from_millis(200));
        stop.store(true, Ordering::Relaxed);
    });
    drop(c);
    let t = Instant::now();
    let same = login(plan, isid);
    let same_time = t.elapsed();
    let same_ok = match &same {
        Ok(d) => scsi::read(d, vol.scratch_lba, 8, vol.block()).map_err(|e| e.to_string()),
        Err(e) => Err(e.clone()),
    };
    if let Ok(d) = &same {
        let _ = d.logout(Duration::from_secs(10));
    }
    drop(same);
    let t = Instant::now();
    let fresh = login(plan, LoginOptions::random_isid());
    let fresh_time = t.elapsed();
    let fresh_ok = match &fresh {
        Ok(d) => scsi::read(d, vol.scratch_lba, 8, vol.block()).map_err(|e| e.to_string()),
        Err(e) => Err(e.clone()),
    };
    if let Ok(d) = &fresh {
        let _ = d.logout(Duration::from_secs(10));
    }
    let detail = format!(
        "{} reads done before the drop, {} in flight failed with it; same ISID again: {} in {}; new ISID: {} in {}",
        done.load(Ordering::Relaxed),
        failed.load(Ordering::Relaxed),
        same_ok.as_ref().map(|_| "logged in and read").unwrap_or_else(|e| e),
        ms(same_time),
        fresh_ok.as_ref().map(|_| "logged in and read").unwrap_or_else(|e| e),
        ms(fresh_time),
    );
    rep.step(name, if same_ok.is_ok() && fresh_ok.is_ok() { "PASS" } else { "FAIL" }, &detail);
}

/// Writes a range over and over from `threads` threads until stopped or a
/// write fails; returns when each successful write completed.
fn hammer(s: &Session, vol: &Volume, lba: u64, blocks: u64, tag: u8, stop: &AtomicBool) -> (Vec<Instant>, Option<(Instant, String)>) {
    let acks = Mutex::new(Vec::new());
    let first_err: Mutex<Option<(Instant, String)>> = Mutex::new(None);
    let mb = vol.mib_blocks() as u64;
    let next = AtomicU64::new(0);
    let bs = vol.block() as usize;
    thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let at = lba + (i * mb) % blocks;
                    let mut buf = vec![0u8; mb as usize * bs];
                    scsi::fill_pattern(&mut buf, bs, at, tag, 100 + i);
                    match scsi::write(s, at, Arc::new(buf), vol.block(), false) {
                        Ok(()) => acks.lock().unwrap().push(Instant::now()),
                        Err(e) => {
                            let mut f = first_err.lock().unwrap();
                            if f.is_none() {
                                *f = Some((Instant::now(), e.to_string()));
                            }
                            return;
                        }
                    }
                }
            });
        }
    });
    (acks.into_inner().unwrap(), first_err.into_inner().unwrap())
}

fn step_fence(plan: &Plan, rep: &Report, s: &Session, vol: &Volume) {
    let name = "8. Fence with session reinstatement";
    let mb = vol.mib_blocks() as u64;
    let (lba, blocks) = (vol.scratch_lba + 48 * mb, 8 * mb);
    if lba + blocks > vol.scratch_lba + vol.scratch_blocks {
        rep.step(name, "SKIP", "the scratch range is too small");
        return;
    }
    let rounds = plan.fence_rounds.max(1);
    let mut first_detail = String::new();
    for round in 1..=rounds {
        let (ok, detail) = fence_once(plan, vol, lba, blocks);
        rep.log(&format!("fence round {round} of {rounds}: {}: {detail}", if ok { "fenced" } else { "NOT fenced" }));
        if round == 1 {
            first_detail = detail.clone();
        }
        if !ok {
            let result = if plan.fence_expect { "FAIL" } else { "INFO" };
            rep.step(name, result, &format!("round {round} of {rounds}: {detail}"));
            fence_compare(plan, rep, vol, lba, blocks);
            return;
        }
    }
    rep.step(name, "PASS", &format!("{rounds} of {rounds} rounds fenced; first round: {first_detail}"));
    fence_compare(plan, rep, vol, lba, blocks);
    let _ = s;
}

/// One round: returns whether the old session was stopped and the range
/// held only the new session's data, and what happened.
fn fence_once(plan: &Plan, vol: &Volume, lba: u64, blocks: u64) -> (bool, String) {
    let mb = vol.mib_blocks() as u64;
    let isid = LoginOptions::random_isid();
    let a = match login(plan, isid) {
        Ok(a) => a,
        Err(e) => return (false, format!("login of the old session: {e}")),
    };
    let _ = scsi::test_unit_ready(&a);
    // The old session keeps writing the range the whole time. The new one
    // logs in with the same ISID, writes the range itself and waits: if
    // the target did not stop the old session, its writes land on top.
    let stop = AtomicBool::new(false);
    let (acks, err, t0, t1, b, b_write) = thread::scope(|sc| {
        let h = sc.spawn(|| hammer(&a, vol, lba, blocks, b'A', &stop));
        thread::sleep(Duration::from_secs(2));
        let t0 = Instant::now();
        let b = login(plan, isid);
        let t1 = Instant::now();
        let b_write = match &b {
            Ok(b) => {
                let _ = scsi::test_unit_ready(b);
                write_range(b, vol, lba, blocks, mb as u32, 4, b'B', 1, false)
                    .and_then(|_| scsi::sync_cache(b).map_err(|e| e.to_string()))
            }
            Err(_) => Ok(()),
        };
        thread::sleep(Duration::from_secs(3));
        stop.store(true, Ordering::Relaxed);
        let (acks, err) = h.join().unwrap();
        (acks, err, t0, t1, b, b_write)
    });
    let b = match b {
        Ok(b) => b,
        Err(e) => return (false, format!("the second login with the same ISID failed: {e}")),
    };
    if let Err(e) = b_write {
        return (false, format!("the new session could not write: {e}"));
    }
    let seen = match survey(&b, vol, lba, blocks) {
        Ok(x) => x,
        Err(e) => return (false, e),
    };
    let late = acks.iter().filter(|t| **t > t1).count();
    let old_events: Vec<String> = a.stats().async_events.iter().map(|e| e.describe()).collect();
    let old_end = match (&err, a.closed()) {
        (Some((at, e)), _) => format!(
            "the old session's writes failed {} after the new login started ({e})",
            ms(at.saturating_duration_since(t0))
        ),
        (None, Some(why)) => format!("the old session ended ({why})"),
        (None, None) => "the old session was still writing".to_string(),
    };
    let fenced = err.is_some() || a.closed().is_some();
    let clean = only(&seen, Seen::Pattern { tag: b'B', gen: 1 }, blocks);
    let detail = format!(
        "new login with the same ISID took {}; {old_end}; answers the old session got after the new login finished: {late}; \
         async messages to the old session: {}; after the new session wrote the range, it held {}",
        ms(t1 - t0),
        if old_events.is_empty() { "none".into() } else { old_events.join("; ") },
        describe(&seen)
    );
    drop(a);
    let _ = b.logout(Duration::from_secs(10));
    drop(b);
    (fenced && clean, detail)
}

/// For comparison: a second session with a different ISID fences nothing.
fn fence_compare(plan: &Plan, rep: &Report, vol: &Volume, lba: u64, blocks: u64) {
    let c = login(plan, LoginOptions::random_isid());
    let Ok(c) = c else {
        rep.step("8b. Same test with a different ISID", "INFO", "login failed");
        return;
    };
    let _ = scsi::test_unit_ready(&c);
    let stop = AtomicBool::new(false);
    let mut t1 = Instant::now();
    let (acks, _) = thread::scope(|sc| {
        let h = sc.spawn(|| hammer(&c, vol, lba, blocks, b'C', &stop));
        thread::sleep(Duration::from_secs(1));
        let d = login(plan, LoginOptions::random_isid());
        t1 = Instant::now();
        thread::sleep(Duration::from_secs(2));
        stop.store(true, Ordering::Relaxed);
        if let Ok(d) = d {
            let _ = d.logout(Duration::from_secs(10));
        }
        h.join().unwrap()
    });
    let late = acks.iter().filter(|t| **t > t1).count();
    rep.step(
        "8b. Same test with a different ISID",
        "INFO",
        &format!("the first session went on writing: {late} writes acknowledged in the 2 s after the second login"),
    );
    let _ = c.logout(Duration::from_secs(10));
}

struct Speed {
    mib_s: f64,
    iops: f64,
    lat_ms: f64,
    err: Option<String>,
}

fn speed(s: &Session, vol: &Volume, secs: u64, threads: usize, blocks_per: u32, span: (u64, u64), write: bool, random: bool) -> Speed {
    let stop = AtomicBool::new(false);
    let ops = AtomicU64::new(0);
    let lat = AtomicU64::new(0);
    let next = AtomicU64::new(0);
    let err = Mutex::new(None);
    let bs = vol.block() as usize;
    let slots = (span.1 / blocks_per as u64).max(1);
    let mut data = vec![0u8; blocks_per as usize * bs];
    scsi::fill_pattern(&mut data, bs, 0, b'P', 9);
    let data = Arc::new(data);
    let t = Instant::now();
    thread::scope(|sc| {
        for k in 0..threads as u64 {
            let (stop, ops, lat, next, err, data) = (&stop, &ops, &lat, &next, &err, &data);
            sc.spawn(move || {
                let mut x = 0x2545_f491_4f6c_dd1du64 ^ (k + 1).wrapping_mul(0x9e37_79b9);
                while !stop.load(Ordering::Relaxed) {
                    let slot = if random {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x % slots
                    } else {
                        next.fetch_add(1, Ordering::Relaxed) % slots
                    };
                    let lba = span.0 + slot * blocks_per as u64;
                    let t0 = Instant::now();
                    let r = if write {
                        scsi::write(s, lba, data.clone(), vol.block(), false)
                    } else {
                        scsi::read(s, lba, blocks_per, vol.block()).map(|_| ())
                    };
                    if let Err(e) = r {
                        *err.lock().unwrap() = Some(e.to_string());
                        stop.store(true, Ordering::Relaxed);
                        return;
                    }
                    lat.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    ops.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
    });
    let el = t.elapsed().as_secs_f64();
    let n = ops.load(Ordering::Relaxed);
    Speed {
        mib_s: n as f64 * (blocks_per as usize * bs) as f64 / MIB as f64 / el,
        iops: n as f64 / el,
        lat_ms: if n > 0 { lat.load(Ordering::Relaxed) as f64 / n as f64 / 1e6 } else { 0.0 },
        err: err.into_inner().unwrap(),
    }
}

fn step_speed(plan: &Plan, rep: &Report, s: &Session, vol: &Volume, writes: bool) {
    let mb = vol.mib_blocks();
    let k4 = (4096 / vol.block()).max(1);
    let read_span = (0, vol.cap.blocks.min(16 * 1024 * MIB / vol.block() as u64));
    let write_span = (vol.scratch_lba, vol.scratch_blocks);
    let mut cases = vec![
        ("9a. Speed, sequential read 1 MiB, 8 in flight", 8, mb, read_span, false, false),
        ("9b. Speed, random read 4 KiB, 32 in flight", 32, k4, read_span, false, true),
    ];
    if writes {
        cases.push(("9c. Speed, sequential write 1 MiB, 8 in flight", 8, mb, write_span, true, false));
        cases.push(("9d. Speed, random write 4 KiB, 32 in flight", 32, k4, write_span, true, true));
    }
    for (name, qd, bpr, span, write, random) in cases {
        let r = speed(s, vol, plan.speed_secs, qd, bpr, span, write, random);
        let detail = format!("{:.0} MiB/s, {:.0} IOPS, {:.2} ms average latency over {} s", r.mib_s, r.iops, r.lat_ms, plan.speed_secs);
        match r.err {
            Some(e) => rep.step(name, "FAIL", &format!("{detail}; error: {e}")),
            None => rep.step(name, "INFO", &detail),
        }
    }
    if writes {
        let _ = scsi::sync_cache(s);
    }
}

fn write_back(s: &Session, block: u32, lba: u64, blocks: u64, bin: &Path) -> Result<(), String> {
    let mut f = File::open(bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    let per = (MIB / block as u64) as u32;
    let mut at = 0u64;
    while at < blocks {
        let n = (per as u64).min(blocks - at);
        let mut buf = vec![0u8; n as usize * block as usize];
        f.read_exact(&mut buf).map_err(|e| format!("reading the backup: {e}"))?;
        scsi::write(s, lba + at, Arc::new(buf), block, false).map_err(|e| format!("write back at LBA {}: {e}", lba + at))?;
        at += n;
    }
    scsi::sync_cache(s).map_err(|e| format!("SYNCHRONIZE CACHE: {e}"))?;
    let mut f = File::open(bin).map_err(|e| e.to_string())?;
    let mut at = 0u64;
    while at < blocks {
        let n = (per as u64).min(blocks - at);
        let mut want = vec![0u8; n as usize * block as usize];
        f.read_exact(&mut want).map_err(|e| e.to_string())?;
        let got = scsi::read(s, lba + at, n as u32, block).map_err(|e| format!("verify read at LBA {}: {e}", lba + at))?;
        if got != want {
            return Err(format!("the data read back at LBA {} differs from the backup", lba + at));
        }
        at += n;
    }
    Ok(())
}

fn step_restore(rep: &Report, s: &Session, vol: &Volume, bin: &Path) {
    let name = "10. Put the scratch range back";
    let t = Instant::now();
    match write_back(s, vol.block(), vol.scratch_lba, vol.scratch_blocks, bin) {
        Ok(()) => {
            let (b, txt) = backup_paths(&rep.dir);
            let _ = fs::remove_file(b);
            let _ = fs::remove_file(txt);
            rep.step(
                name,
                "PASS",
                &format!("{} MiB written back and read back identical in {:.1} s", vol.scratch_blocks * vol.block() as u64 / MIB, t.elapsed().as_secs_f64()),
            );
        }
        Err(e) => rep.step(
            name,
            "FAIL",
            &format!("{e}; the saved copy stays at {}; run iscsi-proof restore --backup with it", bin.display()),
        ),
    }
}

fn restore_cmd(a: &Args) -> Result<bool, String> {
    let bin = PathBuf::from(a.need("backup")?);
    let txt = bin.with_extension("txt");
    let meta = fs::read_to_string(&txt).map_err(|e| format!("{}: {e}", txt.display()))?;
    let kv: HashMap<&str, &str> = meta.lines().filter_map(|l| l.split_once('=')).collect();
    let field = |k: &str| kv.get(k).copied().ok_or(format!("{} has no {k}", txt.display()));
    let target = field("target")?;
    let serial = field("serial")?;
    let block: u32 = field("block")?.parse().map_err(|_| "bad block")?;
    let lba: u64 = field("lba")?.parse().map_err(|_| "bad lba")?;
    let blocks: u64 = field("blocks")?.parse().map_err(|_| "bad blocks")?;
    let o = a.login_options()?;
    if o.target != target {
        return Err(format!("the backup is of {target}, not {}", o.target));
    }
    let s = Session::login(&o).map_err(|e| e.to_string())?;
    let _ = scsi::test_unit_ready(&s);
    let got = scsi::inquiry(&s, Some(0x80)).map_err(|e| e.to_string())?;
    let got = scsi::ascii(&got[4..(4 + got[3] as usize).min(got.len())]);
    if !got.eq_ignore_ascii_case(serial) {
        return Err(format!("the volume's serial is {got}, the backup's {serial}: not writing"));
    }
    write_back(&s, block, lba, blocks, &bin)?;
    let _ = s.logout(Duration::from_secs(10));
    println!("restored {} MiB at LBA {lba} and read it back identical", blocks * block as u64 / MIB);
    Ok(true)
}

/// A sparse RAM disk for the self-test.
struct RamDev {
    blocks: u64,
    chunks: Mutex<HashMap<u64, Box<[u8]>>>,
}

const CHUNK: u64 = 1 << 20;

impl RamDev {
    fn each(&self, lba: u64, len: usize, mut f: impl FnMut(u64, usize, usize, usize)) {
        let mut off = lba * 512;
        let mut done = 0usize;
        while done < len {
            let c = off / CHUNK;
            let co = (off % CHUNK) as usize;
            let n = (CHUNK as usize - co).min(len - done);
            f(c, co, done, n);
            done += n;
            off += n as u64;
        }
    }
}

impl iscsi_target::BlockDevice for RamDev {
    fn block_size(&self) -> u32 {
        512
    }
    fn physical_exponent(&self) -> u8 {
        3
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let m = self.chunks.lock().unwrap();
        self.each(lba, buf.len(), |c, co, at, n| match m.get(&c) {
            Some(ch) => buf[at..at + n].copy_from_slice(&ch[co..co + n]),
            None => buf[at..at + n].fill(0),
        });
        Ok(())
    }
    fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> std::io::Result<()> {
        let mut m = self.chunks.lock().unwrap();
        self.each(lba, buf.len(), |c, co, at, n| {
            let ch = m.entry(c).or_insert_with(|| vec![0u8; CHUNK as usize].into_boxed_slice());
            ch[co..co + n].copy_from_slice(&buf[at..at + n]);
        });
        Ok(())
    }
    fn flush(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn unmap(&self, lba: u64, blocks: u64) -> std::io::Result<()> {
        let mut m = self.chunks.lock().unwrap();
        self.each(lba, (blocks * 512) as usize, |c, co, _, n| {
            if co == 0 && n == CHUNK as usize {
                m.remove(&c);
            } else if let Some(ch) = m.get_mut(&c) {
                ch[co..co + n].fill(0);
            }
        });
        Ok(())
    }
    fn unmap_reads_zero(&self) -> bool {
        true
    }
}

const SELFTEST_IQN: &str = "iqn.2026-12.local.nasdisk:selftest";
const SELFTEST_SERIAL: &str = "SELFTEST0001";

/// Starts this repository's target, in memory, with CHAP; returns its port.
fn start_selftest_target(size: u64, user: &str, secret: &[u8]) -> u16 {
    use iscsi_target::{chap::ChapCredentials, Target, TargetConfig};
    iscsi_target::logging::set_level(iscsi_target::logging::WARN);
    let dev = Arc::new(RamDev { blocks: size / 512, chunks: Mutex::new(HashMap::new()) });
    let mut cfg = TargetConfig::new(SELFTEST_IQN, SELFTEST_SERIAL);
    cfg.chap = Some(ChapCredentials { user: user.into(), secret: secret.to_vec() });
    let target = Target::new(cfg, dev);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || iscsi_target::serve(l, target));
    port
}

fn selftest_options(port: u16, user: &str, secret: &[u8]) -> LoginOptions {
    LoginOptions {
        portal: format!("127.0.0.1:{port}"),
        target: SELFTEST_IQN.into(),
        initiator: "iqn.2026-12.local.nasdisk:selftest-initiator".into(),
        isid: LoginOptions::random_isid(),
        chap: Some((user.into(), secret.to_vec())),
        lun: 0,
        max_recv: 262_144,
        max_burst: 1 << 20,
        first_burst: 262_144,
        timeout: Duration::from_secs(15),
    }
}

fn selftest_cmd(a: &Args) -> Result<bool, String> {
    let secret = b"selftest-secret1";
    let port = start_selftest_target(4 << 30, "proof", secret);
    let plan = Plan {
        opts: selftest_options(port, "proof", secret),
        expect_serial: Some(SELFTEST_SERIAL.into()),
        write: true,
        scratch_mib: 256,
        scratch_at: None,
        speed_secs: a.num("speed-secs", 3)?,
        idle_secs: a.num("idle-secs", 5)?,
        // This repository's target does not reinstate sessions.
        fence_expect: false,
        fence_rounds: 1,
    };
    let rep = Report::new(Path::new(a.need("results")?))?;
    // A wrong secret must be refused.
    let mut bad = plan.opts.clone();
    bad.chap = Some(("proof".into(), b"wrong-secret-000".to_vec()));
    match Session::login(&bad) {
        Err(session::LoginError::Refused { class: 2, detail: 1 }) => {
            rep.step("0. A wrong CHAP secret is refused", "PASS", "authentication failure (0x0201)")
        }
        Err(e) => rep.step("0. A wrong CHAP secret is refused", "FAIL", &e.to_string()),
        Ok(_) => rep.step("0. A wrong CHAP secret is refused", "FAIL", "the login succeeded"),
    }
    Ok(run(&plan, &rep, &format!("iSCSI initiator self-test on {}", std::env::consts::OS)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_io_and_r2t_against_the_repo_target() {
        let secret = b"unit-test-secret";
        let port = start_selftest_target(1 << 30, "u", secret);
        let o = selftest_options(port, "u", secret);
        let s = Session::login(&o).unwrap();
        assert!(s.neg.tsih != 0);
        let _ = scsi::test_unit_ready(&s);
        let cap = scsi::read_capacity(&s).unwrap();
        assert_eq!(cap.block, 512);
        assert_eq!(cap.blocks, (1 << 30) / 512);
        // A write larger than the first burst goes partly through R2T.
        let mut buf = vec![0u8; 3 << 20];
        scsi::fill_pattern(&mut buf, 512, 2048, b'T', 1);
        let before = s.stats().r2ts;
        scsi::write(&s, 2048, Arc::new(buf.clone()), 512, false).unwrap();
        assert!(s.stats().r2ts > before);
        scsi::sync_cache(&s).unwrap();
        assert_eq!(scsi::read(&s, 2048, 6144, 512).unwrap(), buf);
        scsi::unmap(&s, 2048, 2048).unwrap();
        assert!(scsi::read(&s, 2048, 2048, 512).unwrap().iter().all(|&b| b == 0));
        assert!(s.ping(Duration::from_secs(5)).is_ok());
        // Out of range.
        let e = scsi::read(&s, cap.blocks, 1, 512).unwrap_err();
        assert!(matches!(e, scsi::ScsiError::Check { key: 5, asc: 0x21, .. }), "{e}");
        assert_eq!(s.logout(Duration::from_secs(5)).unwrap(), 0);
    }

    #[test]
    fn wrong_secret_is_refused() {
        let port = start_selftest_target(1 << 30, "u", b"unit-test-secret");
        let o = selftest_options(port, "u", b"another-secret00");
        assert!(matches!(Session::login(&o), Err(session::LoginError::Refused { class: 2, detail: 1 })));
    }

    #[test]
    fn dropped_connection_fails_commands_in_flight() {
        let port = start_selftest_target(1 << 30, "u", b"unit-test-secret");
        let s = Session::login(&selftest_options(port, "u", b"unit-test-secret")).unwrap();
        let _ = scsi::test_unit_ready(&s);
        s.drop_connection();
        assert!(scsi::read(&s, 0, 8, 512).is_err());
        assert!(s.closed().is_some());
    }
}
