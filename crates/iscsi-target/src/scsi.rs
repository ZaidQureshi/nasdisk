//! SCSI command emulation for one direct-access logical unit: the SPC-4 and
//! SBC-3 subset that Windows, Linux and libiscsi use.

use crate::device::{BlockDevice, DeviceFailure};
use aligned_buf::AlignedBuf;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// SCSI status codes.
pub mod status {
    pub const GOOD: u8 = 0x00;
    pub const CHECK_CONDITION: u8 = 0x02;
    pub const BUSY: u8 = 0x08;
    pub const TASK_SET_FULL: u8 = 0x28;
}

/// Sense key with additional sense code and qualifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sense {
    pub key: u8,
    pub asc: u8,
    pub ascq: u8,
}

impl Sense {
    pub const NO_SENSE: Sense = Sense { key: 0x0, asc: 0x00, ascq: 0x00 };
    pub const NOT_READY: Sense = Sense { key: 0x2, asc: 0x04, ascq: 0x00 };
    pub const NOT_READY_IN_PROGRESS: Sense = Sense { key: 0x2, asc: 0x04, ascq: 0x07 };
    pub const UNRECOVERED_READ_ERROR: Sense = Sense { key: 0x3, asc: 0x11, ascq: 0x00 };
    pub const WRITE_ERROR: Sense = Sense { key: 0x3, asc: 0x0c, ascq: 0x00 };
    pub const INTERNAL_TARGET_FAILURE: Sense = Sense { key: 0x4, asc: 0x44, ascq: 0x00 };
    pub const PARAMETER_LIST_LENGTH_ERROR: Sense = Sense { key: 0x5, asc: 0x1a, ascq: 0x00 };
    pub const INVALID_OPCODE: Sense = Sense { key: 0x5, asc: 0x20, ascq: 0x00 };
    pub const LBA_OUT_OF_RANGE: Sense = Sense { key: 0x5, asc: 0x21, ascq: 0x00 };
    pub const INVALID_FIELD_IN_CDB: Sense = Sense { key: 0x5, asc: 0x24, ascq: 0x00 };
    pub const LUN_NOT_SUPPORTED: Sense = Sense { key: 0x5, asc: 0x25, ascq: 0x00 };
    pub const INVALID_FIELD_IN_PARAMETER_LIST: Sense = Sense { key: 0x5, asc: 0x26, ascq: 0x00 };
    pub const SAVING_PARAMETERS_NOT_SUPPORTED: Sense = Sense { key: 0x5, asc: 0x39, ascq: 0x00 };
    pub const WRITE_PROTECTED: Sense = Sense { key: 0x7, asc: 0x27, ascq: 0x00 };
    pub const MISCOMPARE_DURING_VERIFY: Sense = Sense { key: 0xe, asc: 0x1d, ascq: 0x00 };
    // iSCSI conditions (RFC 7143, 11.4.7.2), sense key ABORTED COMMAND.
    pub const UNEXPECTED_UNSOLICITED_DATA: Sense = Sense { key: 0xb, asc: 0x0c, ascq: 0x0c };
    pub const PROTOCOL_SERVICE_CRC_ERROR: Sense = Sense { key: 0xb, asc: 0x47, ascq: 0x05 };

    /// Fixed-format sense data (SPC-4 4.5.3).
    pub fn fixed(&self) -> [u8; 18] {
        let mut b = [0u8; 18];
        b[0] = 0x70;
        b[2] = self.key & 0x0f;
        b[7] = 10;
        b[12] = self.asc;
        b[13] = self.ascq;
        b
    }
}

/// Result of a command. Data-In, if any, is written to the caller's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: u8,
    pub sense: Option<Sense>,
}

impl Outcome {
    pub const GOOD: Outcome = Outcome { status: status::GOOD, sense: None };

    pub fn check(sense: Sense) -> Outcome {
        Outcome { status: status::CHECK_CONDITION, sense: Some(sense) }
    }
}

/// INQUIRY identity of the logical unit.
#[derive(Clone, Debug)]
pub struct Identity {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub serial: String,
}

/// A direct-access logical unit backed by a [`BlockDevice`].
pub struct LogicalUnit {
    dev: Arc<dyn BlockDevice>,
    vendor: [u8; 8],
    product: [u8; 16],
    revision: [u8; 4],
    serial: String,
    naa: [u8; 8],
    /// Largest READ/WRITE accepted, in blocks.
    pub max_transfer_blocks: u32,
    pub optimal_transfer_blocks: u32,
    pub max_unmap_blocks: u32,
    pub max_unmap_descriptors: u32,
    /// What the initiator has sent, for diagnostics.
    pub stats: CommandStats,
}

/// Counts of the commands a logical unit has been sent, by operation code.
/// They show, for example, whether an initiator sends cache flushes or FUA
/// writes at all.
pub struct CommandStats {
    ops: [AtomicU64; 256],
    fua_writes: AtomicU64,
    /// Commands that failed because the device was not ready.
    not_ready: AtomicU64,
    /// Commands that failed with a medium or hardware error.
    errors: AtomicU64,
}

impl Default for CommandStats {
    fn default() -> Self {
        CommandStats {
            ops: std::array::from_fn(|_| AtomicU64::new(0)),
            fua_writes: AtomicU64::new(0),
            not_ready: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        }
    }
}

impl CommandStats {
    fn record(&self, cdb: &[u8; 16]) {
        self.ops[cdb[0] as usize].fetch_add(1, Ordering::Relaxed);
        // WRITE(10), WRITE(12) and WRITE(16) carry FUA in bit 3 of byte 1.
        if matches!(cdb[0], 0x2a | 0xaa | 0x8a) && cdb[1] & 0x08 != 0 {
            self.fua_writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The nonzero counters, such as `WRITE(10) 300, SYNCHRONIZE CACHE(10)
    /// 200, FUA writes 100`, or an empty string.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (op, n) in self.ops.iter().enumerate() {
            let n = n.load(Ordering::Relaxed);
            if n > 0 {
                match op_name(op as u8) {
                    Some(name) => parts.push(format!("{name} {n}")),
                    None => parts.push(format!("opcode {op:#04x} {n}")),
                }
            }
        }
        for (name, n) in [("FUA writes", &self.fua_writes), ("not ready", &self.not_ready), ("errors", &self.errors)] {
            let n = n.load(Ordering::Relaxed);
            if n > 0 {
                parts.push(format!("{name} {n}"));
            }
        }
        parts.join(", ")
    }
}

fn op_name(op: u8) -> Option<&'static str> {
    Some(match op {
        0x00 => "TEST UNIT READY",
        0x03 => "REQUEST SENSE",
        0x08 => "READ(6)",
        0x0a => "WRITE(6)",
        0x12 => "INQUIRY",
        0x15 => "MODE SELECT(6)",
        0x1a => "MODE SENSE(6)",
        0x1b => "START STOP UNIT",
        0x1e => "PREVENT ALLOW MEDIUM REMOVAL",
        0x25 => "READ CAPACITY(10)",
        0x28 => "READ(10)",
        0x2a => "WRITE(10)",
        0x2e => "WRITE AND VERIFY(10)",
        0x2f => "VERIFY(10)",
        0x35 => "SYNCHRONIZE CACHE(10)",
        0x42 => "UNMAP",
        0x55 => "MODE SELECT(10)",
        0x5a => "MODE SENSE(10)",
        0x88 => "READ(16)",
        0x8a => "WRITE(16)",
        0x8e => "WRITE AND VERIFY(16)",
        0x8f => "VERIFY(16)",
        0x91 => "SYNCHRONIZE CACHE(16)",
        0x9e => "SERVICE ACTION IN(16)",
        0xa0 => "REPORT LUNS",
        0xa3 => "MAINTENANCE IN",
        0xa8 => "READ(12)",
        0xaa => "WRITE(12)",
        0xae => "WRITE AND VERIFY(12)",
        0xaf => "VERIFY(12)",
        _ => return None,
    })
}

fn padded<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [b' '; N];
    for (o, c) in out.iter_mut().zip(s.bytes().filter(|c| (0x20..0x7f).contains(c))) {
        *o = c;
    }
    out
}

/// FNV-1a, used to derive a stable locally assigned NAA from the serial.
fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}

fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

/// Decoded READ/WRITE/VERIFY addressing.
struct Rw {
    lba: u64,
    blocks: u32,
    fua: bool,
}

/// RDPROTECT, WRPROTECT or VRPROTECT of a 10, 12 or 16-byte CDB. We report
/// no protection information support, so any non-zero value is invalid.
fn protect_field(cdb: &[u8]) -> u8 {
    match cdb[0] {
        0x08 | 0x0a => 0, // 6-byte CDBs have no such field
        _ => cdb[1] >> 5,
    }
}

/// BYTCHK of VERIFY and WRITE AND VERIFY (SBC-3: 0 no data, 1 compare the
/// whole range, 3 compare one block against every block in the range).
fn bytchk(cdb: &[u8]) -> u8 {
    (cdb[1] >> 1) & 0x3
}

fn rw_fields(cdb: &[u8]) -> Option<Rw> {
    let fua = cdb[1] & 0x08 != 0;
    Some(match cdb[0] {
        // 6-byte CDBs: 21-bit LBA, 0 blocks means 256.
        0x08 | 0x0a => Rw {
            lba: (((cdb[1] & 0x1f) as u64) << 16) | be16(&cdb[2..4]) as u64,
            blocks: if cdb[4] == 0 { 256 } else { cdb[4] as u32 },
            fua: false,
        },
        0x28 | 0x2a | 0x2e | 0x2f => Rw { lba: be32(&cdb[2..6]) as u64, blocks: be16(&cdb[7..9]) as u32, fua },
        0xa8 | 0xaa | 0xae | 0xaf => Rw { lba: be32(&cdb[2..6]) as u64, blocks: be32(&cdb[6..10]), fua },
        0x88 | 0x8a | 0x8e | 0x8f => Rw { lba: be64(&cdb[2..10]), blocks: be32(&cdb[10..14]), fua },
        _ => return None,
    })
}

impl LogicalUnit {
    pub fn new(dev: Arc<dyn BlockDevice>, id: &Identity) -> Self {
        let h = fnv1a64(id.serial.as_bytes());
        // NAA 3: locally assigned, 60 bits of our choosing.
        let naa = ((3u64 << 60) | (h & 0x0fff_ffff_ffff_ffff)).to_be_bytes();
        LogicalUnit {
            dev,
            vendor: padded(&id.vendor),
            product: padded(&id.product),
            revision: padded(&id.revision),
            serial: id.serial.clone(),
            naa,
            max_transfer_blocks: 16384,
            optimal_transfer_blocks: 2048,
            // 512 MiB per UNMAP at 512-byte blocks; initiators split larger
            // ranges themselves.
            max_unmap_blocks: 1024 * 1024,
            max_unmap_descriptors: 256,
            stats: CommandStats::default(),
        }
    }

    pub fn device(&self) -> &Arc<dyn BlockDevice> {
        &self.dev
    }

    fn block_size(&self) -> usize {
        self.dev.block_size() as usize
    }

    /// Bytes of Data-Out a write-type command expects according to its CDB,
    /// or `None` for commands that take no Data-Out.
    pub fn expected_data_out(&self, cdb: &[u8]) -> Option<usize> {
        match cdb[0] {
            0x0a | 0x2a | 0xaa | 0x8a | 0x2e | 0xae | 0x8e => {
                rw_fields(cdb).map(|rw| rw.blocks as usize * self.block_size())
            }
            0x2f | 0xaf | 0x8f => match bytchk(cdb) {
                1 => rw_fields(cdb).map(|rw| rw.blocks as usize * self.block_size()),
                3 => Some(self.block_size()),
                _ => None,
            },
            0x42 => Some(be16(&cdb[7..9]) as usize),
            0x15 => Some(cdb[4] as usize),
            0x55 => Some(be16(&cdb[7..9]) as usize),
            _ => None,
        }
    }

    /// Executes a command addressed to `lun`. `dout` holds the Data-Out
    /// buffer; any Data-In is written to `din` (which is cleared first).
    pub fn execute(&self, lun: Option<u16>, cdb: &[u8; 16], dout: &[u8], din: &mut AlignedBuf) -> Outcome {
        din.clear();
        let op = cdb[0];
        self.stats.record(cdb);
        if lun != Some(0) {
            return match op {
                0x12 => {
                    // Peripheral qualifier 3: no logical unit here.
                    let mut b = [0u8; 36];
                    b[0] = 0x7f;
                    b[2] = 0x06;
                    b[3] = 0x02;
                    b[4] = 31;
                    let alloc = be16(&cdb[3..5]) as usize;
                    din.extend_from_slice(&b[..alloc.min(b.len())]);
                    Outcome::GOOD
                }
                0xa0 => self.finish(self.report_luns(cdb, din), din),
                0x03 => self.finish(self.request_sense(cdb, din), din),
                _ => Outcome::check(Sense::LUN_NOT_SUPPORTED),
            };
        }
        let r = match op {
            0x00 => Ok(()), // TEST UNIT READY
            0x03 => self.request_sense(cdb, din),
            0x12 => self.inquiry(cdb, din),
            0x1a => self.mode_sense6(cdb, din),
            0x5a => self.mode_sense10(cdb, din),
            0x15 | 0x55 => Ok(()), // MODE SELECT: nothing is changeable; accept
            0x1b | 0x1e => Ok(()), // START STOP UNIT, PREVENT ALLOW MEDIUM REMOVAL
            0x25 => self.read_capacity10(din),
            0x9e if cdb[1] & 0x1f == 0x10 => self.read_capacity16(cdb, din),
            0x08 | 0x28 | 0xa8 | 0x88 => self.read(cdb, din),
            0x0a | 0x2a | 0xaa | 0x8a | 0x2e | 0xae | 0x8e => self.write(cdb, dout),
            0x2f | 0xaf | 0x8f => self.verify(cdb, dout),
            0x35 | 0x91 => self.sync_cache(cdb),
            0x42 => self.unmap(cdb, dout),
            0xa0 => self.report_luns(cdb, din),
            0x9e | 0xa3 => Err(Sense::INVALID_FIELD_IN_CDB), // unsupported service actions
            _ => Err(Sense::INVALID_OPCODE),
        };
        self.finish(r, din)
    }

    fn finish(&self, r: Result<(), Sense>, din: &mut AlignedBuf) -> Outcome {
        match r {
            Ok(()) => Outcome::GOOD,
            Err(s) => {
                din.clear();
                Outcome::check(s)
            }
        }
    }

    /// The sense data for a failed device request: the failure the device
    /// asked to report, or `default` (a medium error).
    fn failed(&self, e: &io::Error, default: Sense, what: impl FnOnce() -> String) -> Sense {
        match DeviceFailure::of(e) {
            Some(f @ (DeviceFailure::NotReadyRetry | DeviceFailure::NotReady)) => {
                // The device reports outages itself; one line per command
                // would flood the log while one lasts.
                self.stats.not_ready.fetch_add(1, Ordering::Relaxed);
                crate::debug!("{} failed (not ready): {}", what(), e);
                f.sense()
            }
            Some(f) => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                crate::warn!("{} failed: {}", what(), e);
                f.sense()
            }
            None => {
                self.stats.errors.fetch_add(1, Ordering::Relaxed);
                crate::warn!("{} failed: {}", what(), e);
                default
            }
        }
    }

    fn check_range(&self, lba: u64, blocks: u64) -> Result<(), Sense> {
        match lba.checked_add(blocks) {
            Some(end) if end <= self.dev.num_blocks() => Ok(()),
            _ => Err(Sense::LBA_OUT_OF_RANGE),
        }
    }

    fn read(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let rw = rw_fields(cdb).ok_or(Sense::INVALID_OPCODE)?;
        if protect_field(cdb) != 0 {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        self.check_range(rw.lba, rw.blocks as u64)?;
        if rw.blocks > self.max_transfer_blocks {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        if rw.blocks == 0 {
            return Ok(());
        }
        // No need to zero the buffer: the device fills all of it, and a
        // failed read sends none of it.
        din.set_len(rw.blocks as usize * self.block_size());
        self.dev.read(rw.lba, din).map_err(|e| {
            self.failed(&e, Sense::UNRECOVERED_READ_ERROR, || format!("read of {} blocks at {}", rw.blocks, rw.lba))
        })
    }

    /// WRITE and WRITE AND VERIFY. If the transport delivered less Data-Out
    /// than the CDB asks for (an iSCSI Expected Data Transfer Length below
    /// the CDB's length), only the whole blocks received are written and the
    /// transport reports the rest as an overflow residual, as SAM and RFC
    /// 7143 (11.4.5.1) describe.
    fn write(&self, cdb: &[u8], dout: &[u8]) -> Result<(), Sense> {
        let rw = rw_fields(cdb).ok_or(Sense::INVALID_OPCODE)?;
        if protect_field(cdb) != 0 {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        self.check_range(rw.lba, rw.blocks as u64)?;
        if self.dev.read_only() {
            return Err(Sense::WRITE_PROTECTED);
        }
        if rw.blocks > self.max_transfer_blocks {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        let bs = self.block_size();
        let blocks = (rw.blocks as usize).min(dout.len() / bs);
        if blocks == 0 {
            return Ok(());
        }
        self.dev
            .write(rw.lba, &dout[..blocks * bs], rw.fua)
            .map_err(|e| self.failed(&e, Sense::WRITE_ERROR, || format!("write of {blocks} blocks at {}", rw.lba)))
    }

    fn verify(&self, cdb: &[u8], dout: &[u8]) -> Result<(), Sense> {
        let rw = rw_fields(cdb).ok_or(Sense::INVALID_OPCODE)?;
        if protect_field(cdb) != 0 {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        self.check_range(rw.lba, rw.blocks as u64)?;
        if rw.blocks > self.max_transfer_blocks {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        let bs = self.block_size();
        let check = bytchk(cdb);
        // As for writes, compare only the whole blocks the transport delivered.
        let blocks = match check {
            0 => return Ok(()), // nothing to compare; the medium is fine
            1 => (rw.blocks as usize).min(dout.len() / bs),
            3 if dout.len() >= bs => rw.blocks as usize,
            3 => 0,
            _ => return Err(Sense::INVALID_FIELD_IN_CDB),
        };
        if blocks == 0 {
            return Ok(());
        }
        let mut cur = vec![0u8; blocks * bs];
        self.dev.read(rw.lba, &mut cur).map_err(|e| {
            self.failed(&e, Sense::UNRECOVERED_READ_ERROR, || format!("verify of {blocks} blocks at {}", rw.lba))
        })?;
        let same = match check {
            1 => cur[..] == dout[..blocks * bs],
            _ => cur.chunks_exact(bs).all(|b| b == &dout[..bs]),
        };
        if same {
            Ok(())
        } else {
            Err(Sense::MISCOMPARE_DURING_VERIFY)
        }
    }

    fn sync_cache(&self, cdb: &[u8]) -> Result<(), Sense> {
        let (lba, blocks) = if cdb[0] == 0x35 {
            (be32(&cdb[2..6]) as u64, be16(&cdb[7..9]) as u64)
        } else {
            (be64(&cdb[2..10]), be32(&cdb[10..14]) as u64)
        };
        self.check_range(lba, blocks)?;
        self.dev.flush().map_err(|e| self.failed(&e, Sense::WRITE_ERROR, || "flush".to_string()))
    }

    fn unmap(&self, cdb: &[u8], dout: &[u8]) -> Result<(), Sense> {
        if !self.dev.supports_unmap() {
            return Err(Sense::INVALID_OPCODE);
        }
        if self.dev.read_only() {
            return Err(Sense::WRITE_PROTECTED);
        }
        let plen = be16(&cdb[7..9]) as usize;
        if plen == 0 {
            return Ok(());
        }
        if plen < 8 || dout.len() < plen {
            return Err(Sense::PARAMETER_LIST_LENGTH_ERROR);
        }
        let p = &dout[..plen];
        let bd_len = (be16(&p[2..4]) as usize).min(plen - 8);
        let count = bd_len / 16;
        if count as u32 > self.max_unmap_descriptors {
            return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
        }
        let descs: Vec<(u64, u64)> = (0..count)
            .map(|i| {
                let d = &p[8 + 16 * i..8 + 16 * (i + 1)];
                (be64(&d[0..8]), be32(&d[8..12]) as u64)
            })
            .collect();
        for &(lba, n) in &descs {
            self.check_range(lba, n)?;
            if n > self.max_unmap_blocks as u64 {
                return Err(Sense::INVALID_FIELD_IN_PARAMETER_LIST);
            }
        }
        for &(lba, n) in &descs {
            if n > 0 {
                self.dev
                    .unmap(lba, n)
                    .map_err(|e| self.failed(&e, Sense::WRITE_ERROR, || format!("unmap of {n} blocks at {lba}")))?;
            }
        }
        Ok(())
    }

    fn report_luns(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let alloc = be32(&cdb[6..10]) as usize;
        if alloc < 16 {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        let mut b = [0u8; 16];
        b[3] = 8; // one LUN, number 0
        din.extend_from_slice(&b[..alloc.min(16)]);
        Ok(())
    }

    fn request_sense(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let alloc = cdb[4] as usize;
        if cdb[1] & 0x01 != 0 {
            // Descriptor format, no descriptors.
            let b = [0x72u8, 0, 0, 0, 0, 0, 0, 0];
            din.extend_from_slice(&b[..alloc.min(b.len())]);
        } else {
            let b = Sense::NO_SENSE.fixed();
            din.extend_from_slice(&b[..alloc.min(b.len())]);
        }
        Ok(())
    }

    fn read_capacity10(&self, din: &mut AlignedBuf) -> Result<(), Sense> {
        let last = self.dev.num_blocks().saturating_sub(1).min(0xffff_ffff) as u32;
        din.extend_from_slice(&last.to_be_bytes());
        din.extend_from_slice(&self.dev.block_size().to_be_bytes());
        Ok(())
    }

    fn read_capacity16(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let alloc = be32(&cdb[10..14]) as usize;
        let mut b = [0u8; 32];
        b[0..8].copy_from_slice(&self.dev.num_blocks().saturating_sub(1).to_be_bytes());
        b[8..12].copy_from_slice(&self.dev.block_size().to_be_bytes());
        b[13] = self.dev.physical_exponent() & 0x0f;
        if self.dev.supports_unmap() {
            b[14] |= 0x80; // LBPME
            if self.dev.unmap_reads_zero() {
                b[14] |= 0x40; // LBPRZ
            }
        }
        din.extend_from_slice(&b[..alloc.min(b.len())]);
        Ok(())
    }

    fn inquiry(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let evpd = cdb[1] & 0x01 != 0;
        let page = cdb[2];
        let alloc = be16(&cdb[3..5]) as usize;
        if cdb[1] & 0x02 != 0 {
            return Err(Sense::INVALID_FIELD_IN_CDB); // CMDDT is obsolete
        }
        let mut b = Vec::with_capacity(96);
        if !evpd {
            if page != 0 {
                return Err(Sense::INVALID_FIELD_IN_CDB);
            }
            self.standard_inquiry(&mut b);
        } else {
            match page {
                0x00 => b.extend_from_slice(&[0, 0x00, 0, 6, 0x00, 0x80, 0x83, 0xb0, 0xb1, 0xb2]),
                0x80 => {
                    b.extend_from_slice(&[0, 0x80, 0, self.serial.len() as u8]);
                    b.extend_from_slice(self.serial.as_bytes());
                }
                0x83 => self.device_identification(&mut b),
                0xb0 => self.block_limits(&mut b),
                0xb1 => {
                    b.resize(64, 0);
                    b[1] = 0xb1;
                    b[3] = 0x3c;
                    b[4..6].copy_from_slice(&1u16.to_be_bytes()); // non-rotating medium
                }
                0xb2 => {
                    b.resize(8, 0);
                    b[1] = 0xb2;
                    b[3] = 4;
                    if self.dev.supports_unmap() {
                        b[5] = 0x80; // LBPU
                        if self.dev.unmap_reads_zero() {
                            b[5] |= 0x04; // LBPRZ
                        }
                        b[6] = 0x02; // thin provisioned
                    }
                }
                _ => return Err(Sense::INVALID_FIELD_IN_CDB),
            }
        }
        b.truncate(alloc);
        din.extend_from_slice(&b);
        Ok(())
    }

    fn standard_inquiry(&self, b: &mut Vec<u8>) {
        b.resize(74, 0);
        b[0] = 0x00; // connected, direct-access block device
        b[1] = 0x00; // not removable
        b[2] = 0x06; // SPC-4
        b[3] = 0x12; // HiSup, response data format 2
        b[4] = (74 - 5) as u8;
        b[7] = 0x02; // CmdQue
        b[8..16].copy_from_slice(&self.vendor);
        b[16..32].copy_from_slice(&self.product);
        b[32..36].copy_from_slice(&self.revision);
        // Version descriptors: SAM-5, iSCSI, SPC-4, SBC-3.
        for (i, v) in [0x00a0u16, 0x0960, 0x0460, 0x04c0].iter().enumerate() {
            b[58 + 2 * i..60 + 2 * i].copy_from_slice(&v.to_be_bytes());
        }
    }

    fn device_identification(&self, b: &mut Vec<u8>) {
        b.extend_from_slice(&[0, 0x83, 0, 0]);
        // NAA, binary, associated with the logical unit.
        b.extend_from_slice(&[0x01, 0x03, 0x00, 0x08]);
        b.extend_from_slice(&self.naa);
        // T10 vendor ID, ASCII: vendor followed by the serial number.
        let t10_len = 8 + self.serial.len();
        b.extend_from_slice(&[0x02, 0x01, 0x00, t10_len as u8]);
        b.extend_from_slice(&self.vendor);
        b.extend_from_slice(self.serial.as_bytes());
        // Relative target port 1, iSCSI protocol.
        b.extend_from_slice(&[0x51, 0x94, 0x00, 0x04, 0, 0, 0, 1]);
        let len = (b.len() - 4) as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
    }

    fn block_limits(&self, b: &mut Vec<u8>) {
        let gran = 1u32 << self.dev.physical_exponent();
        b.resize(64, 0);
        b[1] = 0xb0;
        b[3] = 0x3c;
        b[6..8].copy_from_slice(&(gran as u16).to_be_bytes());
        b[8..12].copy_from_slice(&self.max_transfer_blocks.to_be_bytes());
        b[12..16].copy_from_slice(&self.optimal_transfer_blocks.to_be_bytes());
        if self.dev.supports_unmap() {
            b[20..24].copy_from_slice(&self.max_unmap_blocks.to_be_bytes());
            b[24..28].copy_from_slice(&self.max_unmap_descriptors.to_be_bytes());
            b[28..32].copy_from_slice(&self.dev.optimal_unmap_blocks().max(1).to_be_bytes());
            // UGAVALID, unmap granularity alignment 0: granules start at
            // LBA 0.
            b[32] = 0x80;
        }
    }

    /// Mode pages for MODE SENSE. `pc`: 0 current, 1 changeable, 2 default.
    fn mode_pages(&self, pc: u8, page: u8, subpage: u8, out: &mut Vec<u8>) -> Result<(), Sense> {
        if pc == 3 {
            return Err(Sense::SAVING_PARAMETERS_NOT_SUPPORTED);
        }
        if subpage != 0 && !(page == 0x3f && subpage == 0xff) {
            return Err(Sense::INVALID_FIELD_IN_CDB);
        }
        let changeable = pc == 1;
        let caching = |out: &mut Vec<u8>| {
            let mut p = [0u8; 20];
            p[0] = 0x08;
            p[1] = 0x12;
            if !changeable {
                p[2] = 0x04; // WCE: writes are cached until SYNCHRONIZE CACHE
            }
            out.extend_from_slice(&p);
        };
        let control = |out: &mut Vec<u8>| {
            let mut p = [0u8; 12];
            p[0] = 0x0a;
            p[1] = 0x0a;
            if !changeable {
                p[3] = 0x10; // unrestricted reordering allowed
                p[8] = 0xff; // busy timeout: unlimited
                p[9] = 0xff;
            }
            out.extend_from_slice(&p);
        };
        let informational = |out: &mut Vec<u8>| {
            let mut p = [0u8; 12];
            p[0] = 0x1c;
            p[1] = 0x0a;
            out.extend_from_slice(&p);
        };
        match page {
            0x08 => caching(out),
            0x0a => control(out),
            0x1c => informational(out),
            0x3f => {
                caching(out);
                control(out);
                informational(out);
            }
            _ => return Err(Sense::INVALID_FIELD_IN_CDB),
        }
        Ok(())
    }

    fn device_specific(&self) -> u8 {
        let mut d = 0x10; // DPOFUA
        if self.dev.read_only() {
            d |= 0x80;
        }
        d
    }

    fn mode_sense6(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let dbd = cdb[1] & 0x08 != 0;
        let (pc, page, sub, alloc) = (cdb[2] >> 6, cdb[2] & 0x3f, cdb[3], cdb[4] as usize);
        let mut pages = Vec::new();
        self.mode_pages(pc, page, sub, &mut pages)?;
        let mut out = vec![0u8; 4];
        out[2] = self.device_specific();
        if !dbd {
            out[3] = 8;
            let blocks = self.dev.num_blocks().min(0xff_ffff) as u32;
            out.push(0);
            out.extend_from_slice(&blocks.to_be_bytes()[1..]);
            out.push(0);
            out.extend_from_slice(&self.dev.block_size().to_be_bytes()[1..]);
        }
        out.extend_from_slice(&pages);
        out[0] = (out.len() - 1).min(255) as u8;
        out.truncate(alloc);
        din.extend_from_slice(&out);
        Ok(())
    }

    fn mode_sense10(&self, cdb: &[u8], din: &mut AlignedBuf) -> Result<(), Sense> {
        let llbaa = cdb[1] & 0x10 != 0;
        let dbd = cdb[1] & 0x08 != 0;
        let (pc, page, sub) = (cdb[2] >> 6, cdb[2] & 0x3f, cdb[3]);
        let alloc = be16(&cdb[7..9]) as usize;
        let mut pages = Vec::new();
        self.mode_pages(pc, page, sub, &mut pages)?;
        let mut out = vec![0u8; 8];
        out[3] = self.device_specific();
        if !dbd {
            if llbaa {
                out[4] = 0x01; // LONGLBA
                out[7] = 16;
                out.extend_from_slice(&self.dev.num_blocks().to_be_bytes());
                out.extend_from_slice(&[0, 0, 0, 0]);
                out.extend_from_slice(&self.dev.block_size().to_be_bytes());
            } else {
                out[7] = 8;
                let blocks = self.dev.num_blocks().min(0xffff_ffff) as u32;
                out.extend_from_slice(&blocks.to_be_bytes());
                out.push(0);
                out.extend_from_slice(&self.dev.block_size().to_be_bytes()[1..]);
            }
        }
        out.extend_from_slice(&pages);
        let len = (out.len() - 2) as u16;
        out[0..2].copy_from_slice(&len.to_be_bytes());
        out.truncate(alloc);
        din.extend_from_slice(&out);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::Mutex;

    struct Mem {
        data: Mutex<Vec<u8>>,
    }

    impl BlockDevice for Mem {
        fn block_size(&self) -> u32 {
            512
        }
        fn physical_exponent(&self) -> u8 {
            3
        }
        fn num_blocks(&self) -> u64 {
            (self.data.lock().unwrap().len() / 512) as u64
        }
        fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
            let d = self.data.lock().unwrap();
            let o = lba as usize * 512;
            buf.copy_from_slice(&d[o..o + buf.len()]);
            Ok(())
        }
        fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> io::Result<()> {
            let mut d = self.data.lock().unwrap();
            let o = lba as usize * 512;
            d[o..o + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
        fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
            let mut d = self.data.lock().unwrap();
            let o = lba as usize * 512;
            d[o..o + blocks as usize * 512].fill(0);
            Ok(())
        }
        fn unmap_reads_zero(&self) -> bool {
            true
        }
        fn optimal_unmap_blocks(&self) -> u32 {
            128
        }
    }

    fn lu(blocks: usize) -> LogicalUnit {
        let dev = Arc::new(Mem { data: Mutex::new(vec![0; blocks * 512]) });
        LogicalUnit::new(
            dev,
            &Identity {
                vendor: "NASDISK".into(),
                product: "test".into(),
                revision: "0001".into(),
                serial: "TEST0001".into(),
            },
        )
    }

    fn cdb(bytes: &[u8]) -> [u8; 16] {
        let mut c = [0u8; 16];
        c[..bytes.len()].copy_from_slice(bytes);
        c
    }

    #[test]
    fn inquiry_standard() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let o = lu.execute(Some(0), &cdb(&[0x12, 0, 0, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::GOOD);
        assert_eq!(din.len(), 74);
        assert_eq!(&din[8..15], b"NASDISK");
        assert_eq!(din[7] & 0x02, 0x02);
    }

    #[test]
    fn inquiry_vpd_pages() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        for page in [0x00u8, 0x80, 0x83, 0xb0, 0xb1, 0xb2] {
            let o = lu.execute(Some(0), &cdb(&[0x12, 1, page, 0, 255, 0]), &[], &mut din);
            assert_eq!(o, Outcome::GOOD, "page {page:#x}");
            assert_eq!(din[1], page);
            let len = u16::from_be_bytes([din[2], din[3]]) as usize;
            assert_eq!(din.len(), len + 4, "page {page:#x}");
        }
        let o = lu.execute(Some(0), &cdb(&[0x12, 1, 0x89, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::check(Sense::INVALID_FIELD_IN_CDB));
    }

    #[test]
    fn block_limits_report_the_unmap_granularity() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        assert_eq!(lu.execute(Some(0), &cdb(&[0x12, 1, 0xb0, 0, 255, 0]), &[], &mut din), Outcome::GOOD);
        let be32 = |at: usize| u32::from_be_bytes(din[at..at + 4].try_into().unwrap());
        // Optimal transfer length granularity: the physical block.
        assert_eq!(u16::from_be_bytes([din[6], din[7]]), 8);
        // The device's optimal unmap granularity, valid and aligned to LBA 0.
        assert_eq!(be32(28), 128);
        assert_eq!(be32(32), 0x8000_0000);
    }

    #[test]
    fn read_capacity() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        lu.execute(Some(0), &cdb(&[0x25]), &[], &mut din);
        assert_eq!(din[..], [0, 0, 0, 63, 0, 0, 2, 0]);
        lu.execute(Some(0), &cdb(&[0x9e, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32]), &[], &mut din);
        assert_eq!(din.len(), 32);
        assert_eq!(din[7], 63);
        assert_eq!(din[13], 3);
        assert_eq!(din[14], 0xc0);
    }

    #[test]
    fn write_read_unmap() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let data = vec![0xabu8; 1024];
        let w = cdb(&[0x2a, 0, 0, 0, 0, 4, 0, 0, 2, 0]);
        assert_eq!(lu.expected_data_out(&w), Some(1024));
        assert_eq!(lu.execute(Some(0), &w, &data, &mut din), Outcome::GOOD);
        let r = cdb(&[0x88, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 2, 0, 0]);
        assert_eq!(lu.execute(Some(0), &r, &[], &mut din), Outcome::GOOD);
        assert_eq!(din[..], data[..]);
        // UNMAP one block at LBA 4.
        let mut param = vec![0u8; 24];
        param[1] = 22;
        param[3] = 16;
        param[15] = 4;
        param[19] = 1;
        let u = cdb(&[0x42, 0, 0, 0, 0, 0, 0, 0, 24, 0]);
        assert_eq!(lu.execute(Some(0), &u, &param, &mut din), Outcome::GOOD);
        assert_eq!(lu.execute(Some(0), &r, &[], &mut din), Outcome::GOOD);
        assert!(din[..512].iter().all(|&b| b == 0));
        assert!(din[512..].iter().all(|&b| b == 0xab));
    }

    #[test]
    fn out_of_range() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let r = cdb(&[0x28, 0, 0, 0, 0, 63, 0, 0, 2, 0]);
        assert_eq!(lu.execute(Some(0), &r, &[], &mut din), Outcome::check(Sense::LBA_OUT_OF_RANGE));
    }

    #[test]
    fn mode_sense_caching() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        let o = lu.execute(Some(0), &cdb(&[0x5a, 0x08, 0x08, 0, 0, 0, 0, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::GOOD);
        assert_eq!(din[3], 0x10);
        assert_eq!(din[8], 0x08);
        assert_eq!(din[10] & 0x04, 0x04);
        let o = lu.execute(Some(0), &cdb(&[0x1a, 0, 0x3f, 0, 255, 0]), &[], &mut din);
        assert_eq!(o, Outcome::GOOD);
        assert_eq!(din[0] as usize, din.len() - 1);
    }

    /// A device whose every request fails with `fail`.
    struct Failing(Option<DeviceFailure>);

    impl BlockDevice for Failing {
        fn block_size(&self) -> u32 {
            512
        }
        fn num_blocks(&self) -> u64 {
            64
        }
        fn read(&self, _: u64, _: &mut [u8]) -> io::Result<()> {
            Err(self.err())
        }
        fn write(&self, _: u64, _: &[u8], _: bool) -> io::Result<()> {
            Err(self.err())
        }
        fn flush(&self) -> io::Result<()> {
            Err(self.err())
        }
        fn unmap(&self, _: u64, _: u64) -> io::Result<()> {
            Err(self.err())
        }
    }

    impl Failing {
        fn err(&self) -> io::Error {
            match self.0 {
                Some(f) => f.error("the NAS is not reachable"),
                None => io::Error::other("bad block"),
            }
        }
    }

    #[test]
    fn device_failures_report_their_own_sense_data() {
        let ident = Identity {
            vendor: "NASDISK".into(),
            product: "test".into(),
            revision: "0001".into(),
            serial: "TEST0001".into(),
        };
        let unmap_list = {
            let mut p = vec![0u8; 24];
            p[1] = 22;
            p[3] = 16;
            p[8..16].copy_from_slice(&0u64.to_be_bytes());
            p[16..20].copy_from_slice(&8u32.to_be_bytes());
            p
        };
        let cases = [
            (None, None),
            (Some(DeviceFailure::NotReadyRetry), Some(Sense::NOT_READY_IN_PROGRESS)),
            (Some(DeviceFailure::NotReady), Some(Sense::NOT_READY)),
            (Some(DeviceFailure::Hardware), Some(Sense::INTERNAL_TARGET_FAILURE)),
        ];
        for (failure, want) in cases {
            let lu = LogicalUnit::new(Arc::new(Failing(failure)), &ident);
            let block = [0u8; 512];
            let commands: [(&[u8], &[u8], Sense); 5] = [
                (&[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0], &[], Sense::UNRECOVERED_READ_ERROR),
                (&[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0], &block, Sense::WRITE_ERROR),
                (&[0x2f, 0x02, 0, 0, 0, 0, 0, 0, 1, 0], &block, Sense::UNRECOVERED_READ_ERROR),
                (&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[], Sense::WRITE_ERROR),
                (&[0x42, 0, 0, 0, 0, 0, 0, 0, 24, 0], &unmap_list, Sense::WRITE_ERROR),
            ];
            for (c, dout, medium) in commands {
                let mut din = AlignedBuf::new();
                let o = lu.execute(Some(0), &cdb(c), dout, &mut din);
                assert_eq!(o, Outcome::check(want.unwrap_or(medium)), "{failure:?}, opcode {:#04x}", c[0]);
            }
            let summary = lu.stats.summary();
            match failure {
                Some(DeviceFailure::NotReadyRetry | DeviceFailure::NotReady) => {
                    assert!(summary.contains("not ready 5") && !summary.contains("errors"), "{summary}")
                }
                _ => assert!(summary.contains("errors 5") && !summary.contains("not ready"), "{summary}"),
            }
        }
        let e = DeviceFailure::NotReady.error("away");
        assert_eq!(DeviceFailure::of(&e), Some(DeviceFailure::NotReady));
        assert_eq!(e.to_string(), "away");
        assert_eq!(DeviceFailure::of(&io::Error::other("x")), None);
    }

    #[test]
    fn command_stats_count_flushes_and_fua_writes() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        assert_eq!(lu.stats.summary(), "");
        let data = vec![0u8; 512];
        // WRITE(10) with FUA, a plain WRITE(10), and SYNCHRONIZE CACHE(10).
        lu.execute(Some(0), &cdb(&[0x2a, 0x08, 0, 0, 0, 1, 0, 0, 1, 0]), &data, &mut din);
        lu.execute(Some(0), &cdb(&[0x2a, 0, 0, 0, 0, 2, 0, 0, 1, 0]), &data, &mut din);
        lu.execute(Some(0), &cdb(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0]), &[], &mut din);
        lu.execute(Some(0), &cdb(&[0xc1]), &[], &mut din);
        assert_eq!(lu.stats.summary(), "WRITE(10) 2, SYNCHRONIZE CACHE(10) 1, opcode 0xc1 1, FUA writes 1");
    }

    #[test]
    fn other_lun() {
        let lu = lu(64);
        let mut din = AlignedBuf::new();
        assert_eq!(lu.execute(Some(1), &cdb(&[0x12, 0, 0, 0, 36, 0]), &[], &mut din), Outcome::GOOD);
        assert_eq!(din[0], 0x7f);
        assert_eq!(lu.execute(Some(1), &cdb(&[0x00]), &[], &mut din), Outcome::check(Sense::LUN_NOT_SUPPORTED));
    }
}
