//! The SCSI commands the proof sends, and what it reads from the answers.

use crate::session::{Completion, Dir, Session};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub enum ScsiError {
    /// The command never completed: the connection failed or timed out.
    Transport(String),
    Check { key: u8, asc: u8, ascq: u8 },
    Status(u8),
    Response(u8),
}

impl fmt::Display for ScsiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScsiError::Transport(m) => write!(f, "{m}"),
            ScsiError::Check { key, asc, ascq } => {
                write!(f, "CHECK CONDITION {key:x}/{asc:02x}/{ascq:02x} ({})", sense_name(*key, *asc, *ascq))
            }
            ScsiError::Status(s) => write!(f, "SCSI status {s:#04x} ({})", status_name(*s)),
            ScsiError::Response(r) => write!(f, "iSCSI response {r:#04x} (the target could not run the command)"),
        }
    }
}

impl ScsiError {
    pub fn is_unit_attention(&self) -> bool {
        matches!(self, ScsiError::Check { key: 6, .. })
    }
}

fn status_name(s: u8) -> &'static str {
    match s {
        0x02 => "CHECK CONDITION",
        0x08 => "BUSY",
        0x18 => "RESERVATION CONFLICT",
        0x28 => "TASK SET FULL",
        0x30 => "ACA ACTIVE",
        0x40 => "TASK ABORTED",
        _ => "unexpected",
    }
}

fn sense_name(key: u8, asc: u8, ascq: u8) -> &'static str {
    match (key, asc, ascq) {
        (2, 0x04, _) => "not ready",
        (3, _, _) => "medium error",
        (4, _, _) => "hardware error",
        (5, 0x20, 0) => "invalid command",
        (5, 0x21, 0) => "LBA out of range",
        (5, 0x24, 0) => "invalid field in CDB",
        (5, 0x26, _) => "invalid field in parameter list",
        (6, 0x29, _) => "power on or reset",
        (6, 0x2a, _) => "parameters changed",
        (6, 0x3f, _) => "target operating conditions changed",
        (7, 0x27, _) => "write protected",
        (0xb, _, _) => "aborted command",
        _ => "see SPC-6",
    }
}

/// Sense key, ASC and ASCQ from fixed or descriptor format sense data.
pub fn parse_sense(s: &[u8]) -> (u8, u8, u8) {
    match s.first().map(|b| b & 0x7f) {
        Some(0x70) | Some(0x71) if s.len() >= 14 => (s[2] & 0x0f, s[12], s[13]),
        Some(0x72) | Some(0x73) if s.len() >= 4 => (s[1] & 0x0f, s[2], s[3]),
        _ => (0, 0, 0),
    }
}

fn check(c: Result<Completion, String>) -> Result<Completion, ScsiError> {
    let c = c.map_err(ScsiError::Transport)?;
    if c.response != 0 {
        return Err(ScsiError::Response(c.response));
    }
    match c.status {
        0 => Ok(c),
        2 => {
            let (key, asc, ascq) = parse_sense(&c.sense);
            Err(ScsiError::Check { key, asc, ascq })
        }
        s => Err(ScsiError::Status(s)),
    }
}

/// Runs a command, retrying while the target reports a unit attention
/// (the first command of a new session usually gets one).
pub fn run(s: &Session, cdb: &[u8], dir: impl Fn() -> Dir) -> Result<Completion, ScsiError> {
    let mut tries = 0;
    loop {
        match check(s.command(cdb, dir(), TIMEOUT)) {
            Err(e) if e.is_unit_attention() && tries < 5 => tries += 1,
            r => return r,
        }
    }
}

pub fn test_unit_ready(s: &Session) -> Result<(), ScsiError> {
    run(s, &[0u8; 6], || Dir::None).map(|_| ())
}

pub fn inquiry(s: &Session, vpd: Option<u8>) -> Result<Vec<u8>, ScsiError> {
    let mut cdb = [0x12u8, 0, 0, 0x10, 0, 0];
    if let Some(p) = vpd {
        cdb[1] = 1;
        cdb[2] = p;
    }
    let c = run(s, &cdb, || Dir::Read(0x1000))?;
    let used = c.data.len() - (c.residual.max(0) as usize).min(c.data.len());
    let mut d = c.data;
    d.truncate(used);
    Ok(d)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Capacity {
    pub block: u32,
    pub blocks: u64,
    pub physical_exponent: u8,
    /// Logical block provisioning management enabled (thin, UNMAP works).
    pub lbpme: bool,
    /// Unmapped blocks read as zeros.
    pub lbprz: bool,
}

impl Capacity {
    pub fn bytes(&self) -> u64 {
        self.blocks * self.block as u64
    }
}

pub fn read_capacity(s: &Session) -> Result<Capacity, ScsiError> {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x9e;
    cdb[1] = 0x10;
    cdb[13] = 32;
    let d = run(s, &cdb, || Dir::Read(32))?.data;
    Ok(Capacity {
        blocks: u64::from_be_bytes(d[0..8].try_into().unwrap()) + 1,
        block: u32::from_be_bytes(d[8..12].try_into().unwrap()),
        physical_exponent: d[13] & 0x0f,
        lbpme: d[14] & 0x80 != 0,
        lbprz: d[14] & 0x40 != 0,
    })
}

pub fn report_luns(s: &Session) -> Result<Vec<u64>, ScsiError> {
    let mut cdb = [0u8; 12];
    cdb[0] = 0xa0;
    cdb[6..10].copy_from_slice(&4096u32.to_be_bytes());
    let d = run(s, &cdb, || Dir::Read(4096))?.data;
    let n = (u32::from_be_bytes(d[0..4].try_into().unwrap()) as usize / 8).min((d.len() - 8) / 8);
    Ok((0..n).map(|i| u64::from_be_bytes(d[8 + 8 * i..16 + 8 * i].try_into().unwrap())).collect())
}

/// The caching mode page's write cache enable bit, if the target has it.
pub fn write_cache_enabled(s: &Session) -> Result<Option<bool>, ScsiError> {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x5a;
    cdb[1] = 0x08; // no block descriptors
    cdb[2] = 0x08; // caching page, current values
    cdb[7..9].copy_from_slice(&256u16.to_be_bytes());
    let c = run(s, &cdb, || Dir::Read(256))?;
    let d = c.data;
    let bd_len = u16::from_be_bytes([d[6], d[7]]) as usize;
    let page = 8 + bd_len;
    if d.len() > page + 2 && d[page] & 0x3f == 0x08 {
        Ok(Some(d[page + 2] & 0x04 != 0))
    } else {
        Ok(None)
    }
}

pub fn read(s: &Session, lba: u64, blocks: u32, block: u32) -> Result<Vec<u8>, ScsiError> {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x88;
    cdb[2..10].copy_from_slice(&lba.to_be_bytes());
    cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
    let len = blocks as usize * block as usize;
    let c = run(s, &cdb, || Dir::Read(len))?;
    if c.residual != 0 {
        return Err(ScsiError::Transport(format!("read of {len} bytes came back with residual {}", c.residual)));
    }
    Ok(c.data)
}

pub fn write(s: &Session, lba: u64, data: Arc<Vec<u8>>, block: u32, fua: bool) -> Result<(), ScsiError> {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x8a;
    if fua {
        cdb[1] = 0x08;
    }
    cdb[2..10].copy_from_slice(&lba.to_be_bytes());
    cdb[10..14].copy_from_slice(&((data.len() / block as usize) as u32).to_be_bytes());
    run(s, &cdb, || Dir::Write(data.clone())).map(|_| ())
}

pub fn sync_cache(s: &Session) -> Result<(), ScsiError> {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x91;
    run(s, &cdb, || Dir::None).map(|_| ())
}

pub fn unmap(s: &Session, lba: u64, blocks: u32) -> Result<(), ScsiError> {
    let mut p = vec![0u8; 24];
    p[0..2].copy_from_slice(&22u16.to_be_bytes());
    p[2..4].copy_from_slice(&16u16.to_be_bytes());
    p[8..16].copy_from_slice(&lba.to_be_bytes());
    p[16..20].copy_from_slice(&blocks.to_be_bytes());
    let p = Arc::new(p);
    let mut cdb = [0u8; 10];
    cdb[0] = 0x42;
    cdb[7..9].copy_from_slice(&24u16.to_be_bytes());
    run(s, &cdb, || Dir::Write(p.clone())).map(|_| ())
}

/// Text of an INQUIRY field: printable ASCII, trimmed.
pub fn ascii(b: &[u8]) -> String {
    String::from_utf8_lossy(b).chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

/// Fills `buf` with blocks that say which LBA, tag and generation wrote
/// them, so a read can tell whose write it sees.
pub fn fill_pattern(buf: &mut [u8], block: usize, first_lba: u64, tag: u8, gen: u64) {
    for (i, b) in buf.chunks_mut(block).enumerate() {
        pattern_block(b, first_lba + i as u64, tag, gen);
    }
}

fn pattern_block(b: &mut [u8], lba: u64, tag: u8, gen: u64) {
    b[..7].copy_from_slice(b"NDPROOF");
    b[7] = tag;
    b[8..16].copy_from_slice(&lba.to_le_bytes());
    b[16..24].copy_from_slice(&gen.to_le_bytes());
    let mut x = lba.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ gen.wrapping_mul(0xd1b5_4a32_d192_ed03) ^ tag as u64 | 1;
    for c in b[24..].chunks_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let v = x.to_le_bytes();
        let n = c.len();
        c.copy_from_slice(&v[..n]);
    }
}

/// What a block read back holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Seen {
    /// A whole, correct pattern block for this LBA.
    Pattern { tag: u8, gen: u64 },
    Zeros,
    Other,
}

pub fn classify(b: &[u8], lba: u64) -> Seen {
    if b.iter().all(|&x| x == 0) {
        return Seen::Zeros;
    }
    if b.len() < 24 || &b[..7] != b"NDPROOF" || u64::from_le_bytes(b[8..16].try_into().unwrap()) != lba {
        return Seen::Other;
    }
    let tag = b[7];
    let gen = u64::from_le_bytes(b[16..24].try_into().unwrap());
    let mut want = vec![0u8; b.len()];
    pattern_block(&mut want, lba, tag, gen);
    if want == b {
        Seen::Pattern { tag, gen }
    } else {
        Seen::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_classify() {
        let mut buf = vec![0u8; 4096];
        fill_pattern(&mut buf, 512, 100, b'A', 7);
        assert_eq!(classify(&buf[512..1024], 101), Seen::Pattern { tag: b'A', gen: 7 });
        assert_eq!(classify(&buf[512..1024], 102), Seen::Other);
        buf[600] ^= 1;
        assert_eq!(classify(&buf[512..1024], 101), Seen::Other);
        assert_eq!(classify(&[0u8; 512], 5), Seen::Zeros);
    }

    #[test]
    fn sense_formats() {
        let mut fixed = [0u8; 18];
        fixed[0] = 0x70;
        fixed[2] = 0x05;
        fixed[12] = 0x24;
        assert_eq!(parse_sense(&fixed), (5, 0x24, 0));
        assert_eq!(parse_sense(&[0x72, 0x06, 0x29, 0x01]), (6, 0x29, 1));
    }
}
