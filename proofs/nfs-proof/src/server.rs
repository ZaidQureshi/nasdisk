//! A tiny NFSv3 server (RFC 1813) with its MOUNT protocol, exporting one
//! directory that holds one file, the disk image. ONC RPC (RFC 5531) over a
//! stream: TCP or a Unix socket, with record marking.

use crate::xdr::{Dec, Enc, Short};
use std::fs::File;
use std::io::{self, BufReader, LineWriter, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NFS_PROG: u32 = 100_003;
pub const MOUNT_PROG: u32 = 100_005;
pub const PMAP_PROG: u32 = 100_000;

const NFS3_OK: u32 = 0;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_ACCES: u32 = 13;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_FBIG: u32 = 27;
const NFS3ERR_STALE: u32 = 70;
const NFS3ERR_JUKEBOX: u32 = 10_008;

const UNSTABLE: u32 = 0;
const FILE_SYNC: u32 = 2;

pub const PROC_NAMES: [&str; 22] = [
    "NULL",
    "GETATTR",
    "SETATTR",
    "LOOKUP",
    "ACCESS",
    "READLINK",
    "READ",
    "WRITE",
    "CREATE",
    "MKDIR",
    "SYMLINK",
    "MKNOD",
    "REMOVE",
    "RMDIR",
    "RENAME",
    "LINK",
    "READDIR",
    "READDIRPLUS",
    "FSSTAT",
    "FSINFO",
    "PATHCONF",
    "COMMIT",
];

const ROOT_ID: u64 = 1;
const FILE_ID: u64 = 2;
const FSID: u64 = 0x6e61_7364_6973_6b00;
/// 2026-01-01. Times never change, so a server restart never looks like a
/// change made by someone else, and the client keeps its cache.
const TIME: u32 = 1_767_225_600;
pub const MAX_IO: u32 = 1 << 20;
const MAX_RECORD: usize = (MAX_IO as usize) + 64 * 1024;
/// Volatile mode keeps at most this much uncommitted data in memory.
const MAX_PENDING: u64 = 512 << 20;

pub struct Config {
    pub store: File,
    pub size: u64,
    pub name: String,
    pub volatile_unstable: bool,
    pub handle_key: [u8; 8],
    pub log: Option<File>,
    pub tcp_port: u16,
    /// The write verifier; random per start when unset.
    pub verifier: Option<u64>,
}

#[derive(Default)]
pub struct Stats {
    pub procs: [AtomicU64; 22],
    pub mount_calls: AtomicU64,
    pub pmap_calls: AtomicU64,
    pub other_calls: AtomicU64,
    pub write_unstable_calls: AtomicU64,
    pub write_unstable_bytes: AtomicU64,
    pub write_stable_calls: AtomicU64,
    pub write_stable_bytes: AtomicU64,
    pub read_bytes: AtomicU64,
    pub commit_applied_bytes: AtomicU64,
    pub jukebox_replies: AtomicU64,
    pub errors: AtomicU64,
    pub setattr_size_requests: AtomicU64,
    pub max_pending_bytes: AtomicU64,
    pub connections: AtomicU64,
}

#[derive(Default)]
struct Pending {
    writes: Vec<(u64, Vec<u8>)>,
    bytes: u64,
}

pub struct Server {
    store: File,
    size: u64,
    name: String,
    volatile: bool,
    key: [u8; 8],
    uid: u32,
    gid: u32,
    pub verifier: [u8; 8],
    pending: Mutex<Pending>,
    pub stats: Stats,
    jukebox_until: Mutex<Option<Instant>>,
    delay_ms: AtomicU64,
    log: Option<Mutex<LineWriter<File>>>,
    started: Instant,
    tcp_port: u16,
}

/// What a procedure handler produced.
enum Outcome {
    Done(Enc),
    ProcUnavail,
}

impl Server {
    pub fn new(c: Config) -> io::Result<Server> {
        let meta = c.store.metadata()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        // By default a new verifier for every start: the client must then
        // send again every write it had not seen committed. A given one
        // models a server whose acknowledged writes survive its own crash,
        // as the real daemon's do (they are in its write log), so a restart
        // need not change it.
        let verifier = c
            .verifier
            .unwrap_or_else(|| now.as_nanos() as u64 ^ ((std::process::id() as u64) << 48))
            .to_be_bytes();
        Ok(Server {
            store: c.store,
            size: c.size,
            name: c.name,
            volatile: c.volatile_unstable,
            key: c.handle_key,
            uid: meta.uid(),
            gid: meta.gid(),
            verifier,
            pending: Mutex::new(Pending::default()),
            stats: Stats::default(),
            jukebox_until: Mutex::new(None),
            delay_ms: AtomicU64::new(0),
            log: c.log.map(|f| Mutex::new(LineWriter::new(f))),
            started: Instant::now(),
            tcp_port: c.tcp_port,
        })
    }

    pub fn handle(&self, id: u64) -> [u8; 16] {
        let mut h = [0u8; 16];
        h[..8].copy_from_slice(&self.key);
        h[8..].copy_from_slice(&id.to_be_bytes());
        h
    }

    fn id_of(&self, fh: &[u8]) -> Option<u64> {
        if fh.len() != 16 || fh[..8] != self.key {
            return None;
        }
        let id = u64::from_be_bytes(fh[8..].try_into().unwrap());
        (id == ROOT_ID || id == FILE_ID).then_some(id)
    }

    pub fn set_jukebox(&self, secs: u64) {
        *self.jukebox_until.lock().unwrap() =
            if secs == 0 { None } else { Some(Instant::now() + Duration::from_secs(secs)) };
    }

    pub fn set_delay_ms(&self, ms: u64) {
        self.delay_ms.store(ms, Ordering::Relaxed);
    }

    fn jukebox(&self) -> bool {
        let mut j = self.jukebox_until.lock().unwrap();
        match *j {
            Some(until) if Instant::now() < until => {
                self.stats.jukebox_replies.fetch_add(1, Ordering::Relaxed);
                true
            }
            Some(_) => {
                *j = None;
                false
            }
            None => false,
        }
    }

    fn event(&self, what: &str) {
        if let Some(log) = &self.log {
            let t = self.started.elapsed().as_secs_f64();
            let _ = writeln!(log.lock().unwrap(), "{t:.6} {what}");
        }
    }

    pub fn flush_log(&self) {
        if let Some(log) = &self.log {
            let _ = log.lock().unwrap().flush();
        }
    }

    pub fn render_stats(&self) -> String {
        let f = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let mut s = String::new();
        for (i, name) in PROC_NAMES.iter().enumerate() {
            s += &format!("nfs_{name}={}\n", f(&self.stats.procs[i]));
        }
        let st = &self.stats;
        for (k, v) in [
            ("mount_calls", &st.mount_calls),
            ("pmap_calls", &st.pmap_calls),
            ("other_calls", &st.other_calls),
            ("write_unstable_calls", &st.write_unstable_calls),
            ("write_unstable_bytes", &st.write_unstable_bytes),
            ("write_stable_calls", &st.write_stable_calls),
            ("write_stable_bytes", &st.write_stable_bytes),
            ("read_bytes", &st.read_bytes),
            ("commit_applied_bytes", &st.commit_applied_bytes),
            ("jukebox_replies", &st.jukebox_replies),
            ("errors", &st.errors),
            ("setattr_size_requests", &st.setattr_size_requests),
            ("max_pending_bytes", &st.max_pending_bytes),
            ("connections", &st.connections),
        ] {
            s += &format!("{k}={}\n", f(v));
        }
        s += &format!("pending_bytes={}\n", self.pending.lock().unwrap().bytes);
        s += &format!("verifier={}\n", u64::from_be_bytes(self.verifier));
        s
    }

    // ----- storage --------------------------------------------------------

    /// Applies uncommitted writes to the store, in arrival order.
    fn apply_pending(&self) -> io::Result<()> {
        let mut p = self.pending.lock().unwrap();
        for (off, data) in p.writes.drain(..) {
            self.store.write_all_at(&data, off)?;
            self.stats.commit_applied_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        p.bytes = 0;
        Ok(())
    }

    fn read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.store.read_exact_at(buf, off)?;
        if self.volatile {
            let p = self.pending.lock().unwrap();
            let end = off + buf.len() as u64;
            for (w_off, data) in &p.writes {
                let w_end = w_off + data.len() as u64;
                if *w_off < end && w_end > off {
                    let from = off.max(*w_off);
                    let to = end.min(w_end);
                    buf[(from - off) as usize..(to - off) as usize]
                        .copy_from_slice(&data[(from - w_off) as usize..(to - w_off) as usize]);
                }
            }
        }
        Ok(())
    }

    fn write_unstable(&self, off: u64, data: &[u8]) -> io::Result<()> {
        if !self.volatile {
            return self.store.write_all_at(data, off);
        }
        let over = {
            let mut p = self.pending.lock().unwrap();
            p.writes.push((off, data.to_vec()));
            p.bytes += data.len() as u64;
            self.stats.max_pending_bytes.fetch_max(p.bytes, Ordering::Relaxed);
            p.bytes > MAX_PENDING
        };
        if over {
            self.apply_pending()?;
        }
        Ok(())
    }

    fn write_stable(&self, off: u64, data: &[u8]) -> io::Result<()> {
        // Earlier unstable writes must not land on top of this one later.
        self.apply_pending()?;
        self.store.write_all_at(data, off)?;
        self.store.sync_data()
    }

    fn commit(&self) -> io::Result<()> {
        self.apply_pending()?;
        self.store.sync_data()
    }

    // ----- XDR pieces -----------------------------------------------------

    fn fattr(&self, e: &mut Enc, id: u64) {
        let dir = id == ROOT_ID;
        let size = if dir { 4096 } else { self.size };
        e.u32(if dir { 2 } else { 1 }) // NF3DIR or NF3REG
            .u32(if dir { 0o755 } else { 0o600 })
            .u32(if dir { 2 } else { 1 })
            .u32(self.uid)
            .u32(self.gid)
            .u64(size)
            .u64(size)
            .u32(0)
            .u32(0)
            .u64(FSID)
            .u64(id);
        for _ in 0..3 {
            e.u32(TIME).u32(0);
        }
    }

    fn post_attr(&self, e: &mut Enc, id: Option<u64>) {
        match id {
            Some(id) => {
                e.bool(true);
                self.fattr(e, id);
            }
            None => {
                e.bool(false);
            }
        }
    }

    /// wcc_data: attributes before and after. They never change.
    fn wcc(&self, e: &mut Enc, id: Option<u64>) {
        match id {
            Some(id) => {
                let size = if id == ROOT_ID { 4096 } else { self.size };
                e.bool(true).u64(size).u32(TIME).u32(0).u32(TIME).u32(0);
            }
            None => {
                e.bool(false);
            }
        }
        self.post_attr(e, id);
    }

    // ----- RPC ------------------------------------------------------------

    /// Handles one RPC record; returns the reply record, with its mark.
    pub fn dispatch(&self, rec: &[u8]) -> Option<Vec<u8>> {
        let mut d = Dec::new(rec);
        let xid = d.u32().ok()?;
        if d.u32().ok()? != 0 {
            return None; // not a call
        }
        let head = (|| -> Result<(u32, u32, u32, u32), Short> {
            let rpcvers = d.u32()?;
            let prog = d.u32()?;
            let vers = d.u32()?;
            let procedure = d.u32()?;
            let _cred_flavor = d.u32()?;
            d.opaque(400)?;
            let _verf_flavor = d.u32()?;
            d.opaque(400)?;
            Ok((rpcvers, prog, vers, procedure))
        })();
        let (rpcvers, prog, vers, procedure) = head.ok()?;
        let mut e = Enc::new();
        e.u32(0).u32(xid).u32(1); // record mark (set below), xid, REPLY
        if rpcvers != 2 {
            e.u32(1).u32(0).u32(2).u32(2); // MSG_DENIED, RPC_MISMATCH 2..2
            return Some(finish(e));
        }
        e.u32(0).u32(0).u32(0); // MSG_ACCEPTED, verifier AUTH_NONE
        let args = d.rest();
        let outcome = match (prog, vers) {
            (NFS_PROG, 3) => self.nfs(procedure, args),
            (MOUNT_PROG, 3) => {
                self.stats.mount_calls.fetch_add(1, Ordering::Relaxed);
                self.mount(procedure, args)
            }
            (PMAP_PROG, 2) => {
                self.stats.pmap_calls.fetch_add(1, Ordering::Relaxed);
                self.pmap(procedure, args)
            }
            (NFS_PROG, _) | (MOUNT_PROG, _) => {
                e.u32(2).u32(3).u32(3); // PROG_MISMATCH 3..3
                return Some(finish(e));
            }
            (PMAP_PROG, _) => {
                e.u32(2).u32(2).u32(2);
                return Some(finish(e));
            }
            _ => {
                self.stats.other_calls.fetch_add(1, Ordering::Relaxed);
                e.u32(1); // PROG_UNAVAIL
                return Some(finish(e));
            }
        };
        match outcome {
            Ok(Outcome::Done(body)) => {
                e.u32(0); // SUCCESS
                e.buf.extend_from_slice(&body.buf);
            }
            Ok(Outcome::ProcUnavail) => {
                e.u32(3);
            }
            Err(Short) => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                e.u32(4); // GARBAGE_ARGS
            }
        }
        Some(finish(e))
    }

    fn pmap(&self, p: u32, args: &[u8]) -> Result<Outcome, Short> {
        let mut r = Enc::new();
        match p {
            0 => {}
            3 => {
                // GETPORT(prog, vers, prot, port)
                let mut d = Dec::new(args);
                let prog = d.u32()?;
                let port = if prog == NFS_PROG || prog == MOUNT_PROG { self.tcp_port as u32 } else { 0 };
                r.u32(port);
            }
            _ => return Ok(Outcome::ProcUnavail),
        }
        Ok(Outcome::Done(r))
    }

    fn mount(&self, p: u32, args: &[u8]) -> Result<Outcome, Short> {
        let mut d = Dec::new(args);
        let mut r = Enc::new();
        match p {
            0 => {}
            1 => {
                // MNT(dirpath): any path mounts the one export.
                let path = d.opaque(1024)?;
                self.event(&format!("MNT {}", String::from_utf8_lossy(path)));
                r.u32(0).opaque(&self.handle(ROOT_ID)).u32(1).u32(1); // OK, fh, flavors [AUTH_SYS]
            }
            2 => {
                r.bool(false); // DUMP: nobody listed
            }
            3 => {
                d.opaque(1024)?; // UMNT
                self.event("UMNT");
            }
            4 => {} // UMNTALL
            5 => {
                // EXPORT: one directory, no group list.
                r.bool(true).opaque(b"/nasdisk").bool(false).bool(false);
            }
            _ => return Ok(Outcome::ProcUnavail),
        }
        Ok(Outcome::Done(r))
    }

    fn nfs(&self, p: u32, args: &[u8]) -> Result<Outcome, Short> {
        if let Some(c) = self.stats.procs.get(p as usize) {
            c.fetch_add(1, Ordering::Relaxed);
        }
        let delay = self.delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            thread::sleep(Duration::from_millis(delay));
        }
        let mut d = Dec::new(args);
        let mut r = Enc::new();
        match p {
            0 => {}
            1 => {
                // GETATTR
                match self.id_of(d.opaque(64)?) {
                    Some(id) => {
                        r.u32(NFS3_OK);
                        self.fattr(&mut r, id);
                    }
                    None => {
                        r.u32(NFS3ERR_STALE);
                    }
                }
            }
            2 => {
                // SETATTR(fh, sattr3, guard)
                let id = self.id_of(d.opaque(64)?);
                let new_size = sattr_size(&mut d)?;
                if d.bool()? {
                    d.u32()?;
                    d.u32()?;
                }
                if let Some(size) = new_size {
                    self.stats.setattr_size_requests.fetch_add(1, Ordering::Relaxed);
                    self.event(&format!("SETATTR size={size}"));
                }
                match id {
                    None => {
                        r.u32(NFS3ERR_STALE);
                        self.wcc(&mut r, None);
                    }
                    Some(id) if new_size.is_some_and(|s| id != FILE_ID || s != self.size) => {
                        r.u32(NFS3ERR_INVAL);
                        self.wcc(&mut r, Some(id));
                    }
                    Some(id) => {
                        // Mode, owner and times: accepted and ignored.
                        r.u32(NFS3_OK);
                        self.wcc(&mut r, Some(id));
                    }
                }
            }
            3 => {
                // LOOKUP(dir, name)
                let dir = self.id_of(d.opaque(64)?);
                let name = d.opaque(255)?;
                match dir {
                    Some(ROOT_ID) => {
                        let found = match name {
                            b"." | b".." => Some(ROOT_ID),
                            n if n == self.name.as_bytes() => Some(FILE_ID),
                            _ => None,
                        };
                        match found {
                            Some(id) => {
                                r.u32(NFS3_OK).opaque(&self.handle(id));
                                self.post_attr(&mut r, Some(id));
                                self.post_attr(&mut r, Some(ROOT_ID));
                            }
                            None => {
                                r.u32(NFS3ERR_NOENT);
                                self.post_attr(&mut r, Some(ROOT_ID));
                            }
                        }
                    }
                    Some(id) => {
                        r.u32(NFS3ERR_NOTDIR);
                        self.post_attr(&mut r, Some(id));
                    }
                    None => {
                        r.u32(NFS3ERR_STALE);
                        self.post_attr(&mut r, None);
                    }
                }
            }
            4 => {
                // ACCESS(fh, mask)
                let id = self.id_of(d.opaque(64)?);
                let want = d.u32()?;
                match id {
                    Some(id) => {
                        let allowed = if id == ROOT_ID { 0x01 | 0x02 | 0x20 } else { 0x01 | 0x04 | 0x08 };
                        r.u32(NFS3_OK);
                        self.post_attr(&mut r, Some(id));
                        r.u32(want & allowed);
                    }
                    None => {
                        r.u32(NFS3ERR_STALE);
                        self.post_attr(&mut r, None);
                    }
                }
            }
            5 => {
                // READLINK: nothing here is a link.
                let id = self.id_of(d.opaque(64)?);
                r.u32(NFS3ERR_INVAL);
                self.post_attr(&mut r, id);
            }
            6 => {
                // READ(fh, offset, count)
                let id = self.id_of(d.opaque(64)?);
                let off = d.u64()?;
                let count = d.u32()?.min(MAX_IO) as u64;
                if self.jukebox() {
                    r.u32(NFS3ERR_JUKEBOX);
                    self.post_attr(&mut r, None);
                } else {
                    match id {
                        Some(FILE_ID) => {
                            let n = if off >= self.size { 0 } else { count.min(self.size - off) };
                            let mut data = vec![0u8; n as usize];
                            match self.read(off, &mut data) {
                                Ok(()) => {
                                    self.stats.read_bytes.fetch_add(n, Ordering::Relaxed);
                                    r.u32(NFS3_OK);
                                    self.post_attr(&mut r, Some(FILE_ID));
                                    r.u32(n as u32).bool(off + n >= self.size).opaque(&data);
                                }
                                Err(e) => {
                                    eprintln!("read {off}+{n}: {e}");
                                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                                    r.u32(NFS3ERR_IO);
                                    self.post_attr(&mut r, Some(FILE_ID));
                                }
                            }
                        }
                        Some(id) => {
                            r.u32(NFS3ERR_ISDIR);
                            self.post_attr(&mut r, Some(id));
                        }
                        None => {
                            r.u32(NFS3ERR_STALE);
                            self.post_attr(&mut r, None);
                        }
                    }
                }
            }
            7 => {
                // WRITE(fh, offset, count, stable, data)
                let id = self.id_of(d.opaque(64)?);
                let off = d.u64()?;
                let _count = d.u32()?;
                let stable = d.u32()?;
                let data = d.opaque(MAX_IO as usize)?;
                let len = data.len() as u64;
                if self.jukebox() {
                    r.u32(NFS3ERR_JUKEBOX);
                    self.wcc(&mut r, None);
                } else if id != Some(FILE_ID) {
                    r.u32(if id.is_some() { NFS3ERR_ISDIR } else { NFS3ERR_STALE });
                    self.wcc(&mut r, id);
                } else if !off.checked_add(len).is_some_and(|end| end <= self.size) {
                    r.u32(NFS3ERR_FBIG);
                    self.wcc(&mut r, id);
                } else {
                    let (res, committed) = if stable == UNSTABLE {
                        self.stats.write_unstable_calls.fetch_add(1, Ordering::Relaxed);
                        self.stats.write_unstable_bytes.fetch_add(len, Ordering::Relaxed);
                        (self.write_unstable(off, data), UNSTABLE)
                    } else {
                        self.stats.write_stable_calls.fetch_add(1, Ordering::Relaxed);
                        self.stats.write_stable_bytes.fetch_add(len, Ordering::Relaxed);
                        (self.write_stable(off, data), FILE_SYNC)
                    };
                    self.event(&format!("WRITE off={off} len={len} stable={stable}"));
                    match res {
                        Ok(()) => {
                            r.u32(NFS3_OK);
                            self.wcc(&mut r, id);
                            r.u32(len as u32).u32(committed).fixed(&self.verifier);
                        }
                        Err(e) => {
                            eprintln!("write {off}+{len}: {e}");
                            self.stats.errors.fetch_add(1, Ordering::Relaxed);
                            r.u32(NFS3ERR_IO);
                            self.wcc(&mut r, id);
                        }
                    }
                }
            }
            8..=13 => {
                // CREATE, MKDIR, SYMLINK, MKNOD, REMOVE, RMDIR: wcc of the directory.
                r.u32(NFS3ERR_ACCES);
                self.wcc(&mut r, None);
            }
            14 => {
                // RENAME: wcc of both directories.
                r.u32(NFS3ERR_ACCES);
                self.wcc(&mut r, None);
                self.wcc(&mut r, None);
            }
            15 => {
                // LINK: file attributes, then wcc of the directory.
                r.u32(NFS3ERR_ACCES);
                self.post_attr(&mut r, None);
                self.wcc(&mut r, None);
            }
            16 | 17 => {
                // READDIR(dir, cookie, verf, count) / READDIRPLUS(..., dircount, maxcount)
                let dir = self.id_of(d.opaque(64)?);
                let cookie = d.u64()?;
                d.fixed(8)?;
                let plus = p == 17;
                if dir != Some(ROOT_ID) {
                    r.u32(if dir.is_some() { NFS3ERR_NOTDIR } else { NFS3ERR_STALE });
                    self.post_attr(&mut r, dir);
                } else {
                    r.u32(NFS3_OK);
                    self.post_attr(&mut r, Some(ROOT_ID));
                    r.fixed(&[0u8; 8]);
                    let entries: [(u64, &[u8], u64); 3] =
                        [(ROOT_ID, b".", 1), (ROOT_ID, b"..", 2), (FILE_ID, self.name.as_bytes(), 3)];
                    for (id, name, ck) in entries {
                        if ck <= cookie {
                            continue;
                        }
                        r.bool(true).u64(id).opaque(name).u64(ck);
                        if plus {
                            self.post_attr(&mut r, Some(id));
                            r.bool(true).opaque(&self.handle(id));
                        }
                    }
                    r.bool(false).bool(true); // no more entries, eof
                }
            }
            18 => {
                // FSSTAT
                let id = self.id_of(d.opaque(64)?);
                r.u32(NFS3_OK);
                self.post_attr(&mut r, id);
                r.u64(self.size * 2).u64(self.size).u64(self.size).u64(16).u64(0).u64(0).u32(0);
            }
            19 => {
                // FSINFO
                let id = self.id_of(d.opaque(64)?);
                r.u32(NFS3_OK);
                self.post_attr(&mut r, id);
                r.u32(MAX_IO).u32(MAX_IO).u32(4096); // rtmax, rtpref, rtmult
                r.u32(MAX_IO).u32(MAX_IO).u32(4096); // wtmax, wtpref, wtmult
                r.u32(8192).u64(self.size).u32(0).u32(1); // dtpref, maxfilesize, time_delta
                r.u32(0x08 | 0x10); // FSF3_HOMOGENEOUS | FSF3_CANSETTIME
            }
            20 => {
                // PATHCONF
                let id = self.id_of(d.opaque(64)?);
                r.u32(NFS3_OK);
                self.post_attr(&mut r, id);
                r.u32(1).u32(255).bool(true).bool(true).bool(false).bool(true);
            }
            21 => {
                // COMMIT(fh, offset, count)
                let id = self.id_of(d.opaque(64)?);
                let off = d.u64()?;
                let count = d.u32()?;
                if self.jukebox() {
                    r.u32(NFS3ERR_JUKEBOX);
                    self.wcc(&mut r, None);
                } else if id.is_none() {
                    r.u32(NFS3ERR_STALE);
                    self.wcc(&mut r, None);
                } else {
                    let res = self.commit();
                    self.event(&format!("COMMIT off={off} count={count}"));
                    match res {
                        Ok(()) => {
                            r.u32(NFS3_OK);
                            self.wcc(&mut r, id);
                            r.fixed(&self.verifier);
                        }
                        Err(e) => {
                            eprintln!("commit: {e}");
                            self.stats.errors.fetch_add(1, Ordering::Relaxed);
                            r.u32(NFS3ERR_IO);
                            self.wcc(&mut r, id);
                        }
                    }
                }
            }
            _ => return Ok(Outcome::ProcUnavail),
        }
        Ok(Outcome::Done(r))
    }

    /// Serves one client connection. Several workers execute requests, so a
    /// slow request does not hold up the others; replies go out in the
    /// order they finish, as RPC allows.
    pub fn connection(self: &Arc<Server>, rd: Box<dyn Read + Send>, wr: Box<dyn Write + Send>, workers: usize) {
        self.stats.connections.fetch_add(1, Ordering::Relaxed);
        let wr = Arc::new(Mutex::new(wr));
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let rx = Arc::new(Mutex::new(rx));
        let threads: Vec<_> = (0..workers.max(1))
            .map(|_| {
                let (rx, wr, srv) = (rx.clone(), wr.clone(), self.clone());
                thread::spawn(move || loop {
                    let rec = match rx.lock().unwrap().recv() {
                        Ok(r) => r,
                        Err(_) => return,
                    };
                    if let Some(reply) = srv.dispatch(&rec) {
                        if wr.lock().unwrap().write_all(&reply).is_err() {
                            return;
                        }
                    }
                })
            })
            .collect();
        let mut rd = BufReader::with_capacity(MAX_RECORD, rd);
        while let Ok(rec) = read_record(&mut rd) {
            if tx.send(rec).is_err() {
                break;
            }
        }
        drop(tx);
        for t in threads {
            let _ = t.join();
        }
    }
}

/// The size field of a sattr3, if set; the other fields are skipped.
fn sattr_size(d: &mut Dec) -> Result<Option<u64>, Short> {
    for _ in 0..3 {
        // mode, uid, gid
        if d.bool()? {
            d.u32()?;
        }
    }
    let size = if d.bool()? { Some(d.u64()?) } else { None };
    for _ in 0..2 {
        // atime, mtime: DONT_CHANGE, SET_TO_SERVER_TIME or SET_TO_CLIENT_TIME + time
        if d.u32()? == 2 {
            d.u32()?;
            d.u32()?;
        }
    }
    Ok(size)
}

fn finish(mut e: Enc) -> Vec<u8> {
    let len = (e.buf.len() - 4) as u32;
    e.buf[..4].copy_from_slice(&(0x8000_0000 | len).to_be_bytes());
    e.buf
}

pub fn read_record(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut h = [0u8; 4];
        r.read_exact(&mut h)?;
        let h = u32::from_be_bytes(h);
        let len = (h & 0x7fff_ffff) as usize;
        if out.len() + len > MAX_RECORD {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "RPC record too large"));
        }
        let start = out.len();
        out.resize(start + len, 0);
        r.read_exact(&mut out[start..])?;
        if h & 0x8000_0000 != 0 {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    /// A minimal RPC client for the tests.
    struct Client {
        s: UnixStream,
        xid: u32,
    }

    impl Client {
        fn call(&mut self, prog: u32, vers: u32, procedure: u32, args: &[u8]) -> (u32, Vec<u8>) {
            self.xid += 1;
            let mut e = Enc::new();
            e.u32(0).u32(self.xid).u32(0).u32(2).u32(prog).u32(vers).u32(procedure);
            e.u32(1).opaque(&[0u8; 20]); // AUTH_SYS with a dummy body
            e.u32(0).opaque(&[]);
            e.buf.extend_from_slice(args);
            let rec = finish(e);
            self.s.write_all(&rec).unwrap();
            let reply = read_record(&mut self.s).unwrap();
            let mut d = Dec::new(&reply);
            assert_eq!(d.u32().unwrap(), self.xid);
            assert_eq!(d.u32().unwrap(), 1, "REPLY");
            assert_eq!(d.u32().unwrap(), 0, "MSG_ACCEPTED");
            d.u32().unwrap();
            d.opaque(400).unwrap();
            let accept = d.u32().unwrap();
            (accept, d.rest().to_vec())
        }
    }

    fn start(name: &str, volatile: bool, size: u64) -> (Arc<Server>, Client, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nfs-proof-test-{}-{name}", std::process::id()));
        let store =
            std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        store.set_len(size).unwrap();
        let srv = Arc::new(
            Server::new(Config {
                store,
                size,
                name: "disk.img".into(),
                volatile_unstable: volatile,
                handle_key: *b"NASDISK0",
                log: None,
                tcp_port: 0,
                verifier: None,
            })
            .unwrap(),
        );
        let client = connect(&srv);
        (srv, client, path)
    }

    fn connect(srv: &Arc<Server>) -> Client {
        let (a, b) = UnixStream::pair().unwrap();
        let s2 = srv.clone();
        let rd = b.try_clone().unwrap();
        thread::spawn(move || s2.connection(Box::new(rd), Box::new(b), 4));
        Client { s: a, xid: 0 }
    }

    fn fh_arg(h: &[u8]) -> Enc {
        let mut e = Enc::new();
        e.opaque(h);
        e
    }

    fn write(c: &mut Client, fh: &[u8], off: u64, data: &[u8], stable: u32) -> (u32, [u8; 8]) {
        let mut a = fh_arg(fh);
        a.u64(off).u32(data.len() as u32).u32(stable).opaque(data);
        let (acc, body) = c.call(NFS_PROG, 3, 7, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        // wcc_data: pre (bool + 24 bytes), post (bool + 84 bytes)
        assert!(d.bool().unwrap());
        d.fixed(24).unwrap();
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        assert_eq!(d.u32().unwrap() as usize, data.len());
        let committed = d.u32().unwrap();
        (committed, d.fixed(8).unwrap().try_into().unwrap())
    }

    fn read(c: &mut Client, fh: &[u8], off: u64, count: u32) -> Vec<u8> {
        let mut a = fh_arg(fh);
        a.u64(off).u32(count);
        let (acc, body) = c.call(NFS_PROG, 3, 6, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        let n = d.u32().unwrap();
        let _eof = d.bool().unwrap();
        let data = d.opaque(MAX_IO as usize).unwrap().to_vec();
        assert_eq!(n as usize, data.len());
        data
    }

    fn commit(c: &mut Client, fh: &[u8]) -> [u8; 8] {
        let mut a = fh_arg(fh);
        a.u64(0).u32(0);
        let (acc, body) = c.call(NFS_PROG, 3, 21, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(24).unwrap();
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        d.fixed(8).unwrap().try_into().unwrap()
    }

    fn lookup(c: &mut Client, dir: &[u8], name: &[u8]) -> (u32, Vec<u8>) {
        let mut a = fh_arg(dir);
        a.opaque(name);
        let (acc, body) = c.call(NFS_PROG, 3, 3, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        let status = d.u32().unwrap();
        let fh = if status == NFS3_OK { d.opaque(64).unwrap().to_vec() } else { vec![] };
        (status, fh)
    }

    #[test]
    fn mount_lookup_and_attributes() {
        let (srv, mut c, path) = start("mount", false, 1 << 20);
        assert_eq!(c.call(NFS_PROG, 3, 0, &[]).0, 0, "NULL");
        let mut a = Enc::new();
        a.opaque(b"/nasdisk");
        let (acc, body) = c.call(MOUNT_PROG, 3, 1, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), 0);
        let root = d.opaque(64).unwrap().to_vec();
        assert_eq!(root, srv.handle(ROOT_ID));

        let (status, file) = lookup(&mut c, &root, b"disk.img");
        assert_eq!(status, NFS3_OK);
        assert_eq!(file, srv.handle(FILE_ID));
        assert_eq!(lookup(&mut c, &root, b"other").0, NFS3ERR_NOENT);

        let (acc, body) = c.call(NFS_PROG, 3, 1, &fh_arg(&file).buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert_eq!(d.u32().unwrap(), 1, "regular file");
        d.u32().unwrap();
        d.u32().unwrap();
        d.u32().unwrap();
        d.u32().unwrap();
        assert_eq!(d.u64().unwrap(), 1 << 20, "size");

        // READDIRPLUS lists ., .. and the image.
        let mut a = fh_arg(&root);
        a.u64(0).fixed(&[0u8; 8]).u32(4096).u32(65536);
        let (acc, body) = c.call(NFS_PROG, 3, 17, &a.buf);
        assert_eq!(acc, 0);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        d.fixed(8).unwrap();
        let mut names = vec![];
        while d.bool().unwrap() {
            d.u64().unwrap();
            names.push(String::from_utf8(d.opaque(255).unwrap().to_vec()).unwrap());
            d.u64().unwrap();
            assert!(d.bool().unwrap());
            d.fixed(84).unwrap();
            assert!(d.bool().unwrap());
            d.opaque(64).unwrap();
        }
        assert!(d.bool().unwrap(), "eof");
        assert_eq!(names, [".", "..", "disk.img"]);

        // FSINFO advertises 1 MiB transfers.
        let (_, body) = c.call(NFS_PROG, 3, 19, &fh_arg(&root).buf);
        let mut d = Dec::new(&body);
        assert_eq!(d.u32().unwrap(), NFS3_OK);
        assert!(d.bool().unwrap());
        d.fixed(84).unwrap();
        assert_eq!(d.u32().unwrap(), MAX_IO);

        // Unknown procedure and program.
        assert_eq!(c.call(NFS_PROG, 3, 99, &[]).0, 3);
        assert_eq!(c.call(100_021, 4, 0, &[]).0, 1);
        assert_eq!(c.call(NFS_PROG, 4, 0, &[]).0, 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unstable_writes_are_lost_on_restart_unless_committed() {
        let (srv, mut c, path) = start("volatile", true, 1 << 20);
        let file = srv.handle(FILE_ID);
        let a = vec![0xaau8; 8192];
        let b = vec![0xbbu8; 4096];
        let (committed, verf1) = write(&mut c, &file, 0, &a, UNSTABLE);
        assert_eq!(committed, UNSTABLE);
        assert_eq!(read(&mut c, &file, 0, 8192), a, "reads see uncommitted data");
        assert_eq!(commit(&mut c, &file), verf1);
        let (_, verf) = write(&mut c, &file, 4096, &b, UNSTABLE);
        assert_eq!(verf, verf1);
        assert_eq!(&read(&mut c, &file, 4096, 4096), &b);

        // "Restart": a new server on the same store. The commit survived,
        // the later unstable write did not, and the verifier changed.
        let store = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let srv2 = Arc::new(
            Server::new(Config {
                store,
                size: 1 << 20,
                name: "disk.img".into(),
                volatile_unstable: true,
                handle_key: *b"NASDISK0",
                log: None,
                tcp_port: 0,
                verifier: None,
            })
            .unwrap(),
        );
        let mut c2 = connect(&srv2);
        assert_eq!(read(&mut c2, &file, 0, 8192), a);
        assert_ne!(commit(&mut c2, &file), verf1);

        // A stable write is on the store at once.
        let (committed, _) = write(&mut c2, &file, 0, &b, FILE_SYNC);
        assert_eq!(committed, FILE_SYNC);
        let mut on_disk = vec![0u8; 4096];
        std::fs::File::open(&path).unwrap().read_exact_at(&mut on_disk, 0).unwrap();
        assert_eq!(on_disk, b);
        drop(srv);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn jukebox_then_recovery() {
        let (srv, mut c, path) = start("jukebox", false, 1 << 20);
        let file = srv.handle(FILE_ID);
        srv.set_jukebox(1);
        let mut a = fh_arg(&file);
        a.u64(0).u32(512);
        let (_, body) = c.call(NFS_PROG, 3, 6, &a.buf);
        assert_eq!(Dec::new(&body).u32().unwrap(), NFS3ERR_JUKEBOX);
        thread::sleep(Duration::from_millis(1100));
        assert_eq!(read(&mut c, &file, 0, 512), vec![0u8; 512]);
        assert_eq!(srv.stats.jukebox_replies.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn writes_past_the_end_are_refused() {
        let (srv, mut c, path) = start("fbig", false, 1 << 16);
        let file = srv.handle(FILE_ID);
        let mut a = fh_arg(&file);
        a.u64((1 << 16) - 512).u32(1024).u32(UNSTABLE).opaque(&[1u8; 1024]);
        let (_, body) = c.call(NFS_PROG, 3, 7, &a.buf);
        assert_eq!(Dec::new(&body).u32().unwrap(), NFS3ERR_FBIG);
        let _ = std::fs::remove_file(path);
    }
}
