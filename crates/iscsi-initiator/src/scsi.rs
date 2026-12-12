//! SCSI block commands (SPC-6, SBC-4) over a [`Session`], and a [`Disk`]
//! that splits large requests into what the target accepts.
//!
//! Every command goes through [`run`], which retries what a disk expects an
//! initiator to retry: unit attentions (the first command of a new session
//! gets one), BUSY and TASK SET FULL, a logical unit that is becoming
//! ready, and an aborted command. All the commands here are idempotent, so
//! a retry never changes what the disk ends up holding.

use crate::session::{CommandError, Completion, Dir, Session};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// How long [`run`] keeps retrying a command that the target answers with
/// BUSY, TASK SET FULL, "becoming ready" or ABORTED COMMAND.
pub const RETRY_FOR: Duration = Duration::from_secs(5);

/// The largest READ or WRITE sent as one command.
pub const MAX_IO: usize = 8 << 20;

/// The command size used when the target states no limit.
const DEFAULT_IO: usize = 1 << 20;

/// Sense key, additional sense code and qualifier (SPC-6, 4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

impl Sense {
    pub const NONE: Sense = Sense { key: 0, asc: 0, ascq: 0 };

    /// From fixed (70h, 71h) or descriptor (72h, 73h) format sense data.
    pub fn parse(s: &[u8]) -> Option<Sense> {
        match s.first().map(|b| b & 0x7f) {
            Some(0x70 | 0x71) if s.len() >= 14 => Some(Sense { key: s[2] & 0x0f, asc: s[12], ascq: s[13] }),
            Some(0x70 | 0x71) if s.len() >= 3 => Some(Sense { key: s[2] & 0x0f, asc: 0, ascq: 0 }),
            Some(0x72 | 0x73) if s.len() >= 4 => Some(Sense { key: s[1] & 0x0f, asc: s[2], ascq: s[3] }),
            _ => None,
        }
    }

    /// What the sense means, in a few words.
    pub fn describe(&self) -> &'static str {
        match (self.key, self.asc, self.ascq) {
            (0x2, 0x04, 0x01) => "the logical unit is becoming ready",
            (0x2, 0x04, 0x0a) | (0x2, 0x04, 0x0b) | (0x2, 0x04, 0x0c) => "the target port is changing state",
            (0x2, 0x04, _) => "the logical unit is not ready",
            (0x2, 0x3a, _) => "no medium",
            (0x2, _, _) => "not ready",
            (0x3, 0x11, _) => "unrecovered read error",
            (0x3, 0x0c, _) => "write error",
            (0x3, _, _) => "medium error",
            (0x4, _, _) => "hardware error",
            (0x5, 0x20, 0x00) => "the target does not know this command",
            (0x5, 0x21, 0x00) => "LBA out of range",
            (0x5, 0x24, 0x00) => "invalid field in the command",
            (0x5, 0x25, 0x00) => "no such logical unit",
            (0x5, 0x26, _) => "invalid field in the parameter list",
            (0x5, 0x1a, 0x00) => "parameter list length error",
            (0x5, _, _) => "illegal request",
            (0x6, 0x28, _) => "the medium may have changed",
            (0x6, 0x29, _) => "power on, reset or a new session",
            (0x6, 0x2a, 0x09) => "the capacity changed",
            (0x6, 0x2a, _) => "parameters changed",
            (0x6, 0x2f, _) => "commands were cleared by another initiator",
            (0x6, 0x3f, _) => "the target's operating conditions changed",
            (0x6, _, _) => "unit attention",
            (0x7, 0x27, 0x07) => "the NAS has no space left for this volume",
            (0x7, 0x27, _) => "the volume is write protected",
            (0x7, _, _) => "data protect",
            (0xb, _, _) => "the target aborted the command",
            (0xd, _, _) => "volume overflow",
            (0xe, _, _) => "miscompare",
            _ => "see SPC-6, 4.4",
        }
    }
}

impl fmt::Display for Sense {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:x}/{:02x}/{:02x} ({})", self.key, self.asc, self.ascq, self.describe())
    }
}

/// Why a SCSI command failed.
#[derive(Clone, Debug)]
pub enum ScsiError {
    /// The command has no completion: the connection ended or timed out.
    Transport(CommandError),
    /// CHECK CONDITION, with the sense the target sent ([`Sense::NONE`] if
    /// it sent none).
    Check(Sense),
    /// Another SCSI status, such as BUSY after the retries.
    Status(u8),
    /// The iSCSI response was not "command completed at target".
    Response(u8),
    /// The target moved less data than asked for.
    Short { wanted: usize, residual: i64 },
    /// A request this disk cannot carry out: not whole blocks, or past the
    /// end.
    Invalid(String),
}

impl fmt::Display for ScsiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScsiError::Transport(e) => write!(f, "{e}"),
            ScsiError::Check(s) => write!(f, "CHECK CONDITION {s}"),
            ScsiError::Status(s) => write!(f, "SCSI status {s:#04x} ({})", status_name(*s)),
            ScsiError::Response(r) => write!(f, "iSCSI response {r:#04x}: the target could not run the command"),
            ScsiError::Short { wanted, residual } => {
                write!(f, "the target moved {residual} bytes fewer than the {wanted} asked for")
            }
            ScsiError::Invalid(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ScsiError {}

impl ScsiError {
    pub fn is_unit_attention(&self) -> bool {
        matches!(self, ScsiError::Check(Sense { key: 0x6, .. }))
    }

    /// The I/O error kind that says what a caller can do about it.
    /// `NotConnected`: the session is gone; log in again. `TimedOut`: the
    /// NAS did not answer, or is busy or not ready; wait and try again.
    /// `InvalidInput`: the request was wrong. `PermissionDenied`: the
    /// volume is write protected.
    pub fn kind(&self) -> io::ErrorKind {
        match self {
            ScsiError::Transport(CommandError::Closed(_)) => io::ErrorKind::NotConnected,
            ScsiError::Transport(CommandError::TimedOut(_)) => io::ErrorKind::TimedOut,
            ScsiError::Transport(CommandError::Rejected(_)) => io::ErrorKind::Other,
            ScsiError::Check(s) => match s.key {
                0x2 => io::ErrorKind::TimedOut,
                0x5 => io::ErrorKind::InvalidInput,
                0x7 if s.asc == 0x27 && s.ascq == 0x07 => io::ErrorKind::Other,
                0x7 => io::ErrorKind::PermissionDenied,
                _ => io::ErrorKind::Other,
            },
            ScsiError::Status(0x08 | 0x28) => io::ErrorKind::TimedOut,
            ScsiError::Status(_) | ScsiError::Response(_) | ScsiError::Short { .. } => io::ErrorKind::Other,
            ScsiError::Invalid(_) => io::ErrorKind::InvalidInput,
        }
    }
}

impl From<ScsiError> for io::Error {
    fn from(e: ScsiError) -> io::Error {
        io::Error::new(e.kind(), e)
    }
}

fn status_name(s: u8) -> &'static str {
    match s {
        0x02 => "CHECK CONDITION",
        0x04 => "CONDITION MET",
        0x08 => "BUSY",
        0x18 => "RESERVATION CONFLICT",
        0x28 => "TASK SET FULL",
        0x30 => "ACA ACTIVE",
        0x40 => "TASK ABORTED",
        _ => "unexpected",
    }
}

/// Turns a completion into a result by its iSCSI response and SCSI status.
pub fn check(r: Result<Completion, CommandError>) -> Result<Completion, ScsiError> {
    let c = r.map_err(ScsiError::Transport)?;
    if c.response != 0 {
        return Err(ScsiError::Response(c.response));
    }
    match c.status {
        0x00 | 0x04 => Ok(c),
        0x02 => Err(ScsiError::Check(Sense::parse(&c.sense).unwrap_or(Sense::NONE))),
        s => Err(ScsiError::Status(s)),
    }
}

/// Runs a command, retrying what is worth retrying (see the module notes).
/// `dir` makes the command's direction and data for each try.
pub fn run(s: &Session, cdb: &[u8], dir: impl Fn() -> Dir) -> Result<Completion, ScsiError> {
    let started = Instant::now();
    let mut attentions = 0;
    let mut aborts = 0;
    let mut backoff = Duration::from_millis(10);
    loop {
        let r = check(s.command(cdb, dir()));
        let wait = match &r {
            Err(ScsiError::Check(Sense { key: 0x6, .. })) if attentions < 8 => {
                attentions += 1;
                Duration::ZERO
            }
            Err(ScsiError::Check(Sense { key: 0xb, .. })) if aborts < 3 => {
                aborts += 1;
                backoff
            }
            Err(ScsiError::Check(Sense { key: 0x2, asc: 0x04, ascq: 0x01 | 0x0a | 0x0b | 0x0c })) => backoff,
            Err(ScsiError::Status(0x08 | 0x28)) => backoff,
            _ => return r,
        };
        if started.elapsed() + wait > RETRY_FOR {
            return r;
        }
        if !wait.is_zero() {
            thread::sleep(wait);
            backoff = (backoff * 2).min(Duration::from_secs(1));
        }
    }
}

/// The data of a Data-In command, cut to what the target sent.
fn received(c: Completion) -> Vec<u8> {
    let mut d = c.data;
    if c.residual > 0 {
        let keep = d.len().saturating_sub(c.residual as usize);
        d.truncate(keep);
    }
    d
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn be64(b: &[u8]) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[..8]);
    u64::from_be_bytes(a)
}

/// Text of an INQUIRY field: printable ASCII, trimmed.
pub fn ascii(b: &[u8]) -> String {
    String::from_utf8_lossy(b).chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

pub fn test_unit_ready(s: &Session) -> Result<(), ScsiError> {
    run(s, &[0u8; 6], || Dir::None).map(|_| ())
}

/// Standard INQUIRY data, or a VPD page.
pub fn inquiry(s: &Session, vpd: Option<u8>) -> Result<Vec<u8>, ScsiError> {
    const ALLOC: u16 = 1024;
    let mut cdb = [0x12u8, 0, 0, 0, 0, 0];
    if let Some(p) = vpd {
        cdb[1] = 1;
        cdb[2] = p;
    }
    cdb[3..5].copy_from_slice(&ALLOC.to_be_bytes());
    run(s, &cdb, || Dir::Read(ALLOC as usize)).map(received)
}

/// The LUNs the target reports, as 8-byte LUN fields.
pub fn report_luns(s: &Session) -> Result<Vec<u64>, ScsiError> {
    const ALLOC: u32 = 4096;
    let mut cdb = [0u8; 12];
    cdb[0] = 0xa0;
    cdb[6..10].copy_from_slice(&ALLOC.to_be_bytes());
    let d = received(run(s, &cdb, || Dir::Read(ALLOC as usize))?);
    if d.len() < 8 {
        return Err(ScsiError::Short { wanted: 8, residual: 8 - d.len() as i64 });
    }
    let n = (be32(&d[0..4]) as usize / 8).min((d.len() - 8) / 8);
    Ok((0..n).map(|i| be64(&d[8 + 8 * i..])).collect())
}

/// Logical block size, count, and provisioning bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capacity {
    pub block_size: u32,
    pub blocks: u64,
    /// Logical blocks per physical block, as a power of two.
    pub physical_exponent: u8,
    /// Logical block provisioning management enabled: the volume is thin.
    pub lbpme: bool,
    /// Unmapped blocks read as zeros.
    pub lbprz: bool,
}

/// READ CAPACITY(16), or READ CAPACITY(10) where the target lacks it.
pub fn read_capacity(s: &Session) -> Result<Capacity, ScsiError> {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x9e;
    cdb[1] = 0x10;
    cdb[13] = 32;
    match run(s, &cdb, || Dir::Read(32)).map(received) {
        Ok(d) if d.len() >= 15 => {
            return Ok(Capacity {
                blocks: be64(&d[0..8]).wrapping_add(1),
                block_size: be32(&d[8..12]),
                physical_exponent: d[13] & 0x0f,
                lbpme: d[14] & 0x80 != 0,
                lbprz: d[14] & 0x40 != 0,
            })
        }
        Ok(d) => return Err(ScsiError::Short { wanted: 32, residual: 32 - d.len() as i64 }),
        Err(ScsiError::Check(Sense { key: 0x5, .. })) => {}
        Err(e) => return Err(e),
    }
    let mut cdb = [0u8; 10];
    cdb[0] = 0x25;
    let d = received(run(s, &cdb, || Dir::Read(8))?);
    if d.len() < 8 {
        return Err(ScsiError::Short { wanted: 8, residual: 8 - d.len() as i64 });
    }
    Ok(Capacity { blocks: be32(&d[0..4]) as u64 + 1, block_size: be32(&d[4..8]), ..Default::default() })
}

/// The caching mode page's WCE bit, if the target has the page.
pub fn write_cache_enabled(s: &Session) -> Result<Option<bool>, ScsiError> {
    const ALLOC: u16 = 256;
    let mut cdb = [0u8; 10];
    cdb[0] = 0x5a;
    cdb[1] = 0x08; // no block descriptors
    cdb[2] = 0x08; // caching page, current values
    cdb[7..9].copy_from_slice(&ALLOC.to_be_bytes());
    let d = match run(s, &cdb, || Dir::Read(ALLOC as usize)) {
        Ok(c) => received(c),
        Err(ScsiError::Check(Sense { key: 0x5, .. })) => return Ok(None),
        Err(e) => return Err(e),
    };
    if d.len() < 8 {
        return Ok(None);
    }
    let page = 8 + be16(&d[6..8]) as usize;
    if d.len() > page + 2 && d[page] & 0x3f == 0x08 {
        Ok(Some(d[page + 2] & 0x04 != 0))
    } else {
        Ok(None)
    }
}

/// What a disk is and the limits it states.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskInfo {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// The unit serial number (VPD page 80h), if the target gives one.
    pub serial: Option<String>,
    pub block_size: u32,
    pub blocks: u64,
    /// Logical blocks per physical block, as a power of two.
    pub physical_exponent: u8,
    /// Whether UNMAP frees space: the volume is thin and takes UNMAP.
    pub unmap: bool,
    /// Unmapped blocks read as zeros.
    pub unmap_reads_zero: bool,
    /// Blocks per READ or WRITE; 0 if the target states no limit.
    pub max_transfer_blocks: u32,
    pub optimal_transfer_blocks: u32,
    /// Blocks per UNMAP command and block descriptors per UNMAP command;
    /// 0 if the target states no limit.
    pub max_unmap_blocks: u32,
    pub max_unmap_descriptors: u32,
    /// The unit of space UNMAP frees, in blocks; 0 if not stated.
    pub unmap_granularity: u32,
    /// The caching mode page's WCE bit: writes are durable only after
    /// SYNCHRONIZE CACHE. `None` if the target has no caching page.
    pub write_cache: Option<bool>,
}

impl DiskInfo {
    /// Size in bytes.
    pub fn size(&self) -> u64 {
        self.blocks * self.block_size as u64
    }

    /// Finds out what the LUN of `s` is: INQUIRY (standard, and VPD pages
    /// 80h, B0h and B2h where the target has them), READ CAPACITY and the
    /// caching mode page. Fails if the LUN is not a block device.
    pub fn probe(s: &Session) -> Result<DiskInfo, ScsiError> {
        test_unit_ready(s)?;
        let std = inquiry(s, None)?;
        if std.len() < 36 {
            return Err(ScsiError::Short { wanted: 36, residual: 36 - std.len() as i64 });
        }
        let (qualifier, kind) = (std[0] >> 5, std[0] & 0x1f);
        if qualifier != 0 {
            return Err(ScsiError::Invalid(format!(
                "the target has no logical unit at this LUN (peripheral qualifier {qualifier})"
            )));
        }
        if kind != 0 {
            return Err(ScsiError::Invalid(format!("the logical unit is not a disk (device type {kind:#04x})")));
        }
        let mut info = DiskInfo {
            vendor: ascii(&std[8..16]),
            product: ascii(&std[16..32]),
            revision: ascii(&std[32..36]),
            ..Default::default()
        };
        let pages = match inquiry(s, Some(0x00)) {
            Ok(d) if d.len() >= 4 => {
                let n = (be16(&d[2..4]) as usize).min(d.len() - 4);
                d[4..4 + n].to_vec()
            }
            Ok(_) | Err(ScsiError::Check(Sense { key: 0x5, .. })) => Vec::new(),
            Err(e) => return Err(e),
        };
        if pages.contains(&0x80) {
            let d = inquiry(s, Some(0x80))?;
            if d.len() >= 4 {
                let n = (be16(&d[2..4]) as usize).min(d.len() - 4);
                let serial = ascii(&d[4..4 + n]);
                info.serial = (!serial.is_empty()).then_some(serial);
            }
        }
        let cap = read_capacity(s)?;
        if cap.block_size == 0 || cap.blocks == 0 {
            return Err(ScsiError::Invalid(format!(
                "the logical unit reports {} blocks of {} bytes",
                cap.blocks, cap.block_size
            )));
        }
        info.block_size = cap.block_size;
        info.blocks = cap.blocks;
        info.physical_exponent = cap.physical_exponent;
        info.unmap = cap.lbpme;
        info.unmap_reads_zero = cap.lbprz;
        if pages.contains(&0xb0) {
            let d = inquiry(s, Some(0xb0))?;
            if d.len() >= 16 {
                info.max_transfer_blocks = be32(&d[8..12]);
                info.optimal_transfer_blocks = be32(&d[12..16]);
            }
            if d.len() >= 32 {
                info.max_unmap_blocks = be32(&d[20..24]);
                info.max_unmap_descriptors = be32(&d[24..28]);
                info.unmap_granularity = be32(&d[28..32]);
            }
        }
        if pages.contains(&0xb2) {
            let d = inquiry(s, Some(0xb2))?;
            if d.len() >= 6 {
                // LBPU: UNMAP is supported. LBPRZ is bit 2 in SBC-3 and
                // the 3-bit field 4:2 in SBC-4.
                info.unmap = info.unmap && d[5] & 0x80 != 0;
                info.unmap_reads_zero |= (d[5] >> 2) & 0x07 != 0;
            }
        }
        if !info.unmap {
            info.unmap_reads_zero = false;
        }
        info.write_cache = write_cache_enabled(s)?;
        Ok(info)
    }
}

/// One LUN, read and written in bytes. Requests are split into commands the
/// target accepts and may come from many threads at once.
pub struct Disk {
    session: Arc<Session>,
    info: DiskInfo,
    /// Bytes per READ or WRITE command, a multiple of the block size.
    max_io: usize,
    /// SYNCHRONIZE CACHE(16) works; cleared when the target refuses it.
    sync16: AtomicBool,
}

impl Disk {
    /// Probes the LUN of `session` ([`DiskInfo::probe`]).
    pub fn open(session: Arc<Session>) -> Result<Disk, ScsiError> {
        let info = DiskInfo::probe(&session)?;
        Ok(Disk::with_info(session, info))
    }

    /// A disk on `session` described by `info`, with no probing.
    pub fn with_info(session: Arc<Session>, info: DiskInfo) -> Disk {
        let bs = info.block_size.max(1) as usize;
        let limit = match info.max_transfer_blocks {
            0 => DEFAULT_IO,
            n => (n as usize).saturating_mul(bs).min(MAX_IO),
        };
        let max_io = (limit / bs * bs).max(bs);
        Disk { session, info, max_io, sync16: AtomicBool::new(true) }
    }

    pub fn info(&self) -> &DiskInfo {
        &self.info
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Bytes per READ or WRITE command.
    pub fn max_io(&self) -> usize {
        self.max_io
    }

    fn check_range(&self, off: u64, len: u64) -> Result<(), ScsiError> {
        let bs = self.info.block_size as u64;
        if off % bs != 0 || len % bs != 0 {
            return Err(ScsiError::Invalid(format!("I/O at {off} of {len} bytes is not in whole {bs}-byte blocks")));
        }
        if off.checked_add(len).map_or(true, |end| end > self.info.size()) {
            return Err(ScsiError::Invalid(format!(
                "I/O at {off} of {len} bytes goes past the end of the disk ({} bytes)",
                self.info.size()
            )));
        }
        Ok(())
    }

    fn rw_cdb(&self, opcode: u8, off: u64, len: usize, fua: bool) -> [u8; 16] {
        let bs = self.info.block_size as u64;
        let mut cdb = [0u8; 16];
        cdb[0] = opcode;
        if fua {
            cdb[1] = 0x08;
        }
        cdb[2..10].copy_from_slice(&(off / bs).to_be_bytes());
        cdb[10..14].copy_from_slice(&((len as u64 / bs) as u32).to_be_bytes());
        cdb
    }

    /// Fills `buf` from byte `off` with READ(16).
    pub fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), ScsiError> {
        self.check_range(off, buf.len() as u64)?;
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.max_io.min(buf.len() - done);
            let cdb = self.rw_cdb(0x88, off + done as u64, n, false);
            let c = run(&self.session, &cdb, || Dir::Read(n))?;
            if c.residual != 0 || c.data.len() != n {
                return Err(ScsiError::Short { wanted: n, residual: c.residual });
            }
            buf[done..done + n].copy_from_slice(&c.data);
            done += n;
        }
        Ok(())
    }

    /// Writes `data` at byte `off` with WRITE(16); with `fua` each command
    /// is durable when it completes.
    pub fn write(&self, off: u64, data: &[u8], fua: bool) -> Result<(), ScsiError> {
        self.check_range(off, data.len() as u64)?;
        let mut done = 0usize;
        while done < data.len() {
            let n = self.max_io.min(data.len() - done);
            let cdb = self.rw_cdb(0x8a, off + done as u64, n, fua);
            // The session's sender thread needs data it owns.
            let chunk = Arc::new(data[done..done + n].to_vec());
            run(&self.session, &cdb, || Dir::Write(chunk.clone()))?;
            done += n;
        }
        Ok(())
    }

    /// Makes every completed write durable: SYNCHRONIZE CACHE(16), or (10)
    /// where the target lacks it.
    pub fn flush(&self) -> Result<(), ScsiError> {
        if self.sync16.load(Relaxed) {
            let mut cdb = [0u8; 16];
            cdb[0] = 0x91;
            match run(&self.session, &cdb, || Dir::None) {
                Err(ScsiError::Check(Sense { key: 0x5, asc: 0x20, ascq: 0 })) => self.sync16.store(false, Relaxed),
                r => return r.map(|_| ()),
            }
        }
        let mut cdb = [0u8; 10];
        cdb[0] = 0x35;
        run(&self.session, &cdb, || Dir::None).map(|_| ())
    }

    /// Tells the target that `len` bytes from `off` are no longer used, with
    /// UNMAP. Does nothing on a disk that does not take UNMAP.
    pub fn unmap(&self, off: u64, len: u64) -> Result<(), ScsiError> {
        self.check_range(off, len)?;
        if !self.info.unmap || len == 0 {
            return Ok(());
        }
        let bs = self.info.block_size as u64;
        let per_cmd = match self.info.max_unmap_blocks {
            0 | u32::MAX => 1u64 << 22,
            n => n as u64,
        };
        let mut lba = off / bs;
        let end = (off + len) / bs;
        while lba < end {
            let n = per_cmd.min(end - lba);
            let mut p = vec![0u8; 24];
            p[0..2].copy_from_slice(&22u16.to_be_bytes());
            p[2..4].copy_from_slice(&16u16.to_be_bytes());
            p[8..16].copy_from_slice(&lba.to_be_bytes());
            p[16..20].copy_from_slice(&(n as u32).to_be_bytes());
            let p = Arc::new(p);
            let mut cdb = [0u8; 10];
            cdb[0] = 0x42;
            cdb[7..9].copy_from_slice(&24u16.to_be_bytes());
            run(&self.session, &cdb, || Dir::Write(p.clone()))?;
            lba += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sense_formats() {
        let mut fixed = [0u8; 18];
        fixed[0] = 0xf0; // valid bit set
        fixed[2] = 0x05;
        fixed[12] = 0x24;
        assert_eq!(Sense::parse(&fixed), Some(Sense { key: 5, asc: 0x24, ascq: 0 }));
        assert_eq!(Sense::parse(&[0x72, 0x06, 0x29, 0x01]), Some(Sense { key: 6, asc: 0x29, ascq: 1 }));
        assert_eq!(Sense::parse(&[0x70, 0, 0x02]), Some(Sense { key: 2, asc: 0, ascq: 0 }));
        assert_eq!(Sense::parse(&[]), None);
        assert_eq!(Sense::parse(&[0x12, 0, 0, 0]), None);
    }

    #[test]
    fn statuses_become_errors() {
        let ok = Completion::default();
        assert!(check(Ok(ok.clone())).is_ok());
        let busy = Completion { status: 0x08, ..Default::default() };
        let e = check(Ok(busy)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let mut sense = vec![0u8; 18];
        sense[0] = 0x70;
        sense[2] = 0x07;
        sense[12] = 0x27;
        let wp = Completion { status: 0x02, sense, ..Default::default() };
        let e = check(Ok(wp)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("write protected"), "{e}");
        let e = check(Err(CommandError::Closed("gone".into()))).unwrap_err();
        assert_eq!(io::Error::from(e).kind(), io::ErrorKind::NotConnected);
        let e = check(Ok(Completion { response: 1, ..Default::default() })).unwrap_err();
        assert!(matches!(e, ScsiError::Response(1)));
    }
}
