//! The write log's record format, and the ring that maps log positions to
//! the cache device.
//!
//! A record is a 4 KiB header followed by the data of its write entries,
//! back to back and padded to 4 KiB. Positions in the log (LSNs) count bytes
//! from the start of the log's life and never wrap; the record at LSN `x`
//! lives at `x % size` within the log region, and may continue at its start.
//!
//! Header layout (little-endian): magic 0..16, version 16, entry count 20,
//! sequence 24, LSN 32, epoch 40, boot 48, cache uuid 56..72, data length
//! 72, data CRC 76, entries from 80 (16 bytes each: byte offset on the
//! virtual disk with bit 0 set for a TRIM, then the length in 512-byte
//! sectors, then 4 reserved bytes), header CRC 4092.
//!
//! See `docs/write-back.md` for how records are written and replayed.

use crate::align::AlignedBuf;
use crate::crc32c::crc32c;
use crate::format::Uuid;
use crate::storage::Storage;
use std::io;

pub const LOG_MAGIC: [u8; 16] = *b"nasdisk log\0\0\0\0\0";
const LOG_VERSION: u32 = 1;
/// Size of a record header.
pub const RECORD_HEADER: u64 = 4096;
const ENTRY_AT: usize = 80;
const ENTRY_SIZE: usize = 16;
const CRC_AT: usize = 4092;
/// Most entries one record holds.
pub const MAX_ENTRIES: usize = (CRC_AT - ENTRY_AT) / ENTRY_SIZE;
/// Largest data area of one record.
pub const MAX_RECORD_DATA: u64 = 8 << 20;
/// Granularity of entries: the virtual disk's logical block.
pub const SECTOR: u64 = 512;
/// Records start on, and their data is padded to, this boundary.
pub const LOG_ALIGN: u64 = 4096;
/// Longest TRIM one entry describes.
pub const MAX_TRIM: u64 = u32::MAX as u64 * SECTOR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Write,
    Trim,
}

/// One write or TRIM of a record. Offsets and lengths are bytes of the
/// virtual disk, multiples of [`SECTOR`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub off: u64,
    pub len: u64,
    pub kind: Kind,
}

/// A record header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub cache_uuid: Uuid,
    /// One more than the previous record's.
    pub seq: u64,
    /// The record's own position in the log.
    pub lsn: u64,
    /// Records of one epoch may reach the NAS in any order; epochs reach it
    /// in order.
    pub epoch: u64,
    /// The open count of the cache when the record was written.
    pub boot: u64,
    /// Bytes of data after the header: the write entries' data, padded to
    /// [`LOG_ALIGN`].
    pub data_len: u64,
    /// CRC-32C of all `data_len` bytes.
    pub data_crc: u32,
    pub entries: Vec<Entry>,
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn get_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Bytes of data that write entries of these sizes take, padded.
pub fn data_len_for(bytes: u64) -> u64 {
    bytes.next_multiple_of(LOG_ALIGN)
}

impl Header {
    /// Size of the whole record.
    pub fn record_len(&self) -> u64 {
        RECORD_HEADER + self.data_len
    }

    /// Writes the header into the first 4 KiB of `b`.
    pub fn encode(&self, b: &mut [u8]) {
        assert!(self.entries.len() <= MAX_ENTRIES && self.data_len <= MAX_RECORD_DATA);
        let b = &mut b[..RECORD_HEADER as usize];
        b.fill(0);
        b[..16].copy_from_slice(&LOG_MAGIC);
        put_u32(b, 16, LOG_VERSION);
        put_u32(b, 20, self.entries.len() as u32);
        put_u64(b, 24, self.seq);
        put_u64(b, 32, self.lsn);
        put_u64(b, 40, self.epoch);
        put_u64(b, 48, self.boot);
        b[56..72].copy_from_slice(&self.cache_uuid.0);
        put_u32(b, 72, self.data_len as u32);
        put_u32(b, 76, self.data_crc);
        for (i, e) in self.entries.iter().enumerate() {
            let at = ENTRY_AT + i * ENTRY_SIZE;
            debug_assert!(e.off % SECTOR == 0 && e.len % SECTOR == 0 && e.len > 0);
            put_u64(b, at, e.off | (e.kind == Kind::Trim) as u64);
            put_u32(b, at + 8, (e.len / SECTOR) as u32);
        }
        let crc = crc32c(&b[..CRC_AT]);
        put_u32(b, CRC_AT, crc);
    }

    /// Decodes and checks a header (not its data).
    pub fn decode(b: &[u8]) -> Result<Header, &'static str> {
        if b.len() < RECORD_HEADER as usize || b[..16] != LOG_MAGIC {
            return Err("no record header");
        }
        if get_u32(b, CRC_AT) != crc32c(&b[..CRC_AT]) {
            return Err("record header checksum mismatch");
        }
        if get_u32(b, 16) != LOG_VERSION {
            return Err("unknown record version");
        }
        let n = get_u32(b, 20) as usize;
        let data_len = get_u32(b, 72) as u64;
        if n == 0 || n > MAX_ENTRIES || data_len > MAX_RECORD_DATA || data_len % LOG_ALIGN != 0 {
            return Err("record header out of range");
        }
        let mut entries = Vec::with_capacity(n);
        let mut write_bytes = 0u64;
        for i in 0..n {
            let at = ENTRY_AT + i * ENTRY_SIZE;
            let raw = get_u64(b, at);
            let len = get_u32(b, at + 8) as u64 * SECTOR;
            let kind = if raw & 1 != 0 { Kind::Trim } else { Kind::Write };
            let off = raw & !(SECTOR - 1);
            if raw & (SECTOR - 2) != 0 || len == 0 || off.checked_add(len).is_none() {
                return Err("bad record entry");
            }
            if kind == Kind::Write {
                write_bytes += len;
            }
            entries.push(Entry { off, len, kind });
        }
        if data_len_for(write_bytes) != data_len {
            return Err("record data length does not match its entries");
        }
        Ok(Header {
            cache_uuid: Uuid(b[56..72].try_into().unwrap()),
            seq: get_u64(b, 24),
            lsn: get_u64(b, 32),
            epoch: get_u64(b, 40),
            boot: get_u64(b, 48),
            data_len,
            data_crc: get_u32(b, 76),
            entries,
        })
    }

    /// The entries with the position of each write entry's data in the log.
    pub fn placed(&self) -> impl Iterator<Item = (Entry, u64)> + '_ {
        let mut at = self.lsn + RECORD_HEADER;
        self.entries.iter().map(move |e| {
            let pos = at;
            if e.kind == Kind::Write {
                at += e.len;
            }
            (*e, pos)
        })
    }
}

/// The log region of the cache device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    /// Start of the region on the device.
    pub offset: u64,
    /// Size of the region, a multiple of [`LOG_ALIGN`].
    pub size: u64,
}

impl Ring {
    /// The device ranges that hold `len` bytes of the log from `lsn`, as
    /// (device offset, offset into the bytes, length).
    pub fn pieces(&self, lsn: u64, len: u64) -> impl Iterator<Item = (u64, usize, usize)> {
        debug_assert!(len <= self.size);
        let at = lsn % self.size;
        let first = len.min(self.size - at);
        let a = (self.offset + at, 0usize, first as usize);
        let b = (len > first).then_some((self.offset, first as usize, (len - first) as usize));
        std::iter::once(a).chain(b)
    }

    /// Writes `buf` (aligned, a multiple of 4 KiB) at log position `lsn`.
    pub fn write(&self, dev: &dyn Storage, lsn: u64, buf: &[u8]) -> io::Result<()> {
        for (dev_off, at, n) in self.pieces(lsn, buf.len() as u64) {
            dev.write_at(dev_off, &buf[at..at + n])?;
        }
        Ok(())
    }

    /// Reads `buf.len()` bytes at log position `lsn` (both aligned).
    pub fn read(&self, dev: &dyn Storage, lsn: u64, buf: &mut [u8]) -> io::Result<()> {
        for (dev_off, at, n) in self.pieces(lsn, buf.len() as u64) {
            dev.read_at(dev_off, &mut buf[at..at + n])?;
        }
        Ok(())
    }
}

/// Where a [`scan`] stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanEnd {
    /// End of the last valid record: the log's head.
    pub head: u64,
    /// Sequence number the next record gets.
    pub next_seq: u64,
    /// Valid records found.
    pub records: u64,
    pub last_epoch: Option<u64>,
    /// Why the scan stopped at `head`.
    pub reason: &'static str,
}

/// Where a scan starts: the log's tail, the sequence number of the record
/// expected there, and the lowest boot number it may carry.
#[derive(Clone, Copy, Debug)]
pub struct Tail {
    pub lsn: u64,
    pub seq: u64,
    pub boot: u64,
}

/// Reads the records of a log from its tail, calling `f` for each valid
/// one, and stops at the first that is not: torn, stale, from another
/// cache, or written at an earlier boot than the record before it (or, for
/// the first, than `tail.boot`). Records must also have been written before
/// boot `boot_limit`.
pub fn scan(
    dev: &dyn Storage,
    ring: Ring,
    cache_uuid: Uuid,
    tail: Tail,
    boot_limit: u64,
    mut f: impl FnMut(&Header),
) -> io::Result<ScanEnd> {
    const CHUNK: u64 = 16 << 20;
    let limit = tail.lsn + ring.size; // records never reach a full lap
    let mut buf = AlignedBuf::with_capacity(CHUNK as usize);
    let mut buf_at = tail.lsn; // log position of buf[0]
    let (mut lsn, mut seq, mut records) = (tail.lsn, tail.seq, 0u64);
    let (mut prev_boot, mut prev_epoch, mut last_epoch) = (tail.boot, 0u64, None);
    let load = |buf: &mut AlignedBuf, buf_at: &mut u64, at: u64| -> io::Result<()> {
        let n = CHUNK.min(limit - at);
        buf.set_len(n as usize);
        ring.read(dev, at, buf)?;
        *buf_at = at;
        Ok(())
    };
    let reason = loop {
        if lsn + RECORD_HEADER > limit {
            break "the log is full";
        }
        if lsn + RECORD_HEADER > buf_at + buf.len() as u64 {
            load(&mut buf, &mut buf_at, lsn)?;
        }
        let at = (lsn - buf_at) as usize;
        let h = match Header::decode(&buf[at..]) {
            Ok(h) => h,
            Err(why) => break why,
        };
        if h.cache_uuid != cache_uuid {
            break "record of another cache";
        }
        if h.lsn != lsn || h.seq != seq {
            break "stale record";
        }
        if h.boot < prev_boot || h.boot >= boot_limit || h.epoch < prev_epoch {
            break "record out of order";
        }
        let end = lsn + h.record_len();
        if end > limit {
            break "record overruns the log";
        }
        if end > buf_at + buf.len() as u64 {
            load(&mut buf, &mut buf_at, lsn)?;
        }
        let at = (lsn - buf_at) as usize + RECORD_HEADER as usize;
        if crc32c(&buf[at..at + h.data_len as usize]) != h.data_crc {
            break "record data checksum mismatch";
        }
        f(&h);
        records += 1;
        prev_boot = h.boot;
        prev_epoch = h.epoch;
        last_epoch = Some(h.epoch);
        lsn = end;
        seq += 1;
    };
    Ok(ScanEnd { head: lsn, next_seq: seq, records, last_epoch, reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MemStorage;

    fn header() -> Header {
        Header {
            cache_uuid: Uuid::from_random([3; 16]),
            seq: 41,
            lsn: 7 << 20,
            epoch: 5,
            boot: 2,
            data_len: 12288,
            data_crc: 0xdead_beef,
            entries: vec![
                Entry { off: 512, len: 4096, kind: Kind::Write },
                Entry { off: 1 << 30, len: 1 << 29, kind: Kind::Trim },
                Entry { off: 8192, len: 4608, kind: Kind::Write },
            ],
        }
    }

    #[test]
    fn header_roundtrip_and_checks() {
        let h = header();
        let mut b = vec![0u8; 4096];
        h.encode(&mut b);
        assert_eq!(Header::decode(&b).unwrap(), h);
        assert_eq!(h.record_len(), 4096 + 12288);
        let placed: Vec<_> = h.placed().map(|(e, pos)| (e.off, pos)).collect();
        let base = h.lsn + 4096;
        assert_eq!(placed, vec![(512, base), (1 << 30, base + 4096), (8192, base + 4096)]);

        let mut bad = b.clone();
        bad[30] ^= 1;
        assert!(Header::decode(&bad).is_err(), "checksum");
        let mut wrong_len = h.clone();
        wrong_len.data_len = 4096;
        wrong_len.encode(&mut bad);
        assert!(Header::decode(&bad).is_err(), "data length must match the entries");
        let mut empty = h.clone();
        empty.entries.clear();
        empty.data_len = 0;
        empty.encode(&mut bad);
        assert!(Header::decode(&bad).is_err(), "no entries");
        assert!(Header::decode(&[0u8; 4096]).is_err());
    }

    #[test]
    fn as_many_entries_as_fit() {
        let mut h = header();
        h.entries = (0..MAX_ENTRIES as u64).map(|i| Entry { off: i * 512, len: 512, kind: Kind::Write }).collect();
        h.data_len = data_len_for(MAX_ENTRIES as u64 * 512);
        let mut b = vec![0u8; 4096];
        h.encode(&mut b);
        assert_eq!(Header::decode(&b).unwrap().entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn ring_wraps() {
        let dev = MemStorage::new(1 << 20, 4096);
        let ring = Ring { offset: 64 << 10, size: 256 << 10 };
        let pieces: Vec<_> = ring.pieces(ring.size * 3 + (240 << 10), 32 << 10).collect();
        assert_eq!(pieces, vec![((64 + 240) << 10, 0, 16 << 10), (64 << 10, 16 << 10, 16 << 10)]);
        let data: Vec<u8> = (0..32 << 10).map(|i| (i * 7 % 251) as u8).collect();
        let lsn = ring.size + (240 << 10);
        ring.write(&dev, lsn, &data).unwrap();
        let mut back = vec![0u8; data.len()];
        ring.read(&dev, lsn, &mut back).unwrap();
        assert_eq!(back, data);
        // Nothing outside the region was touched.
        let mut outside = vec![0u8; 64 << 10];
        dev.read_at(0, &mut outside).unwrap();
        assert!(outside.iter().all(|&b| b == 0));
    }

    /// Writes a record with one write entry of `len` bytes of `fill`.
    #[allow(clippy::too_many_arguments)]
    fn put(dev: &MemStorage, ring: Ring, lsn: u64, seq: u64, epoch: u64, boot: u64, len: u64, fill: u8) -> u64 {
        let data_len = data_len_for(len);
        let mut b = vec![0u8; (RECORD_HEADER + data_len) as usize];
        b[RECORD_HEADER as usize..(RECORD_HEADER + len) as usize].fill(fill);
        let h = Header {
            cache_uuid: Uuid::from_random([3; 16]),
            seq,
            lsn,
            epoch,
            boot,
            data_len,
            data_crc: crc32c(&b[RECORD_HEADER as usize..]),
            entries: vec![Entry { off: seq * 4096, len, kind: Kind::Write }],
        };
        h.encode(&mut b);
        ring.write(dev, lsn, &b).unwrap();
        lsn + b.len() as u64
    }

    fn run(dev: &MemStorage, ring: Ring, tail: u64, seq: u64, boot_limit: u64) -> (ScanEnd, Vec<u64>) {
        run_from(dev, ring, tail, seq, 0, boot_limit)
    }

    fn run_from(dev: &MemStorage, ring: Ring, tail: u64, seq: u64, tail_boot: u64, limit: u64) -> (ScanEnd, Vec<u64>) {
        let mut seqs = Vec::new();
        let uuid = Uuid::from_random([3; 16]);
        let end = scan(dev, ring, uuid, Tail { lsn: tail, seq, boot: tail_boot }, limit, |h| seqs.push(h.seq)).unwrap();
        (end, seqs)
    }

    #[test]
    fn scan_stops_at_the_first_bad_record_and_wraps() {
        let dev = MemStorage::new(4 << 20, 4096);
        let ring = Ring { offset: 1 << 20, size: 64 << 10 };
        // Start near the end of a later lap so records wrap.
        let tail = 3 * ring.size + (48 << 10);
        let mut at = tail;
        at = put(&dev, ring, at, 10, 1, 1, 8192, 1);
        at = put(&dev, ring, at, 11, 1, 1, 4096, 2); // wraps
        let third = at;
        at = put(&dev, ring, at, 12, 2, 2, 512, 3);
        let (end, seqs) = run(&dev, ring, tail, 10, 3);
        assert_eq!(seqs, vec![10, 11, 12]);
        assert_eq!((end.head, end.next_seq, end.records, end.last_epoch), (at, 13, 3, Some(2)));

        // A torn third record: the scan keeps the first two.
        let mut raw = vec![0u8; 4096];
        ring.read(&dev, third + RECORD_HEADER, &mut raw).unwrap();
        raw[0] ^= 0xff;
        ring.write(&dev, third + RECORD_HEADER, &raw).unwrap();
        let (end, seqs) = run(&dev, ring, tail, 10, 3);
        assert_eq!(seqs, vec![10, 11]);
        assert_eq!((end.head, end.reason), (third, "record data checksum mismatch"));

        // Records from boot 2 are not accepted while recovering boot 2.
        put(&dev, ring, third, 12, 2, 2, 512, 3);
        assert_eq!(run(&dev, ring, tail, 10, 2).1, vec![10, 11]);
        // The wrong expected sequence number finds nothing.
        assert_eq!(run(&dev, ring, tail, 9, 3).0.reason, "stale record");
    }

    #[test]
    fn a_stale_record_behind_a_rewritten_one_is_not_replayed() {
        let dev = MemStorage::new(4 << 20, 4096);
        let ring = Ring { offset: 0, size: 1 << 20 };
        // Boot 1 wrote three records; the second was torn by a crash.
        let a = put(&dev, ring, 0, 1, 1, 1, 4096, 1);
        let b = put(&dev, ring, a, 2, 1, 1, 4096, 2);
        put(&dev, ring, b, 3, 1, 1, 4096, 3);
        let junk = vec![0u8; 4096];
        ring.write(&dev, a + RECORD_HEADER, &junk).unwrap();
        assert_eq!(run(&dev, ring, 0, 1, 2).1, vec![1]);
        // Boot 2 rewrote the second record, the same size, then crashed.
        put(&dev, ring, a, 2, 1, 2, 4096, 9);
        // Boot 1's third record sits right after it with the expected
        // sequence number, but an older boot.
        let (end, seqs) = run(&dev, ring, 0, 1, 3);
        assert_eq!(seqs, vec![1, 2]);
        assert_eq!((end.head, end.reason), (b, "record out of order"));
    }

    #[test]
    fn a_stale_record_at_the_tail_is_not_replayed() {
        let dev = MemStorage::new(4 << 20, 4096);
        let ring = Ring { offset: 0, size: 1 << 20 };
        // Boot 1 wrote three records; the second was torn by a crash, so
        // boot 2 continued from it.
        let a = put(&dev, ring, 0, 1, 1, 1, 4096, 1);
        let b = put(&dev, ring, a, 2, 1, 1, 4096, 2);
        put(&dev, ring, b, 3, 1, 1, 4096, 3);
        ring.write(&dev, a + RECORD_HEADER, &vec![0u8; 4096]).unwrap();
        // Boot 2 wrote a record of the same size there, and writeback
        // verified it: the tail is now where boot 1's third record sits.
        put(&dev, ring, a, 2, 1, 2, 4096, 9);
        assert_eq!(run_from(&dev, ring, b, 3, 0, 3).1, vec![3], "without a lower bound it is taken");
        let (end, seqs) = run_from(&dev, ring, b, 3, 2, 3);
        assert!(seqs.is_empty());
        assert_eq!((end.head, end.reason), (b, "record out of order"));
    }
}
