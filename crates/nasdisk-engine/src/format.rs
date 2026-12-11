//! On-disk formats: the header at the start of the NAS volume, the cache
//! superblock, and the saved cache map (checkpoint).
//!
//! All integers are little-endian. Each header is one 4 KiB block ending in a
//! CRC-32C of the bytes before it, and is kept in two copies (A and B) that
//! are written alternately, so a torn write never leaves no valid copy.

use crate::crc32c::crc32c;
use std::fmt;
use std::io;

/// Size of every header block.
pub const HEADER_SIZE: usize = 4096;
const CRC_AT: usize = HEADER_SIZE - 4;

/// Where the two copies of the volume header live on the NAS volume.
pub const IMAGE_HEADER_OFFSETS: [u64; 2] = [0, 64 << 10];
/// Where the virtual disk starts on the NAS volume.
pub const IMAGE_DATA_OFFSET: u64 = 1 << 20;
/// Where the two copies of the cache superblock live.
pub const SUPERBLOCK_OFFSETS: [u64; 2] = [0, 64 << 10];

pub const IMAGE_MAGIC: [u8; 16] = *b"nasdisk image\0\0\0";
pub const CACHE_MAGIC: [u8; 16] = *b"nasdisk cache\0\0\0";
pub const CHECKPOINT_MAGIC: [u8; 16] = *b"nasdisk map\0\0\0\0\0";
pub const FORMAT_VERSION: u32 = 1;

/// Image flag: write-back data for this volume is still on a cache device.
/// Set while a write log holds writes for it; a volume with it set must only be attached to that
/// cache.
pub const IMAGE_DIRTY: u32 = 1;

const MIB: u64 = 1 << 20;
/// Size of a cache line, the unit of cache allocation.
pub const LINE_SIZE: u64 = 256 << 10;
/// Size of a cache block, the unit of validity within a line.
pub const BLOCK_SIZE: u64 = 4096;
/// Bytes per entry of the saved cache map.
pub const ENTRY_SIZE: usize = 32;

/// A 128-bit identifier.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Uuid(pub [u8; 16]);

impl Uuid {
    pub const NIL: Uuid = Uuid([0; 16]);

    pub fn is_nil(&self) -> bool {
        *self == Self::NIL
    }

    /// Parses the usual 8-4-4-4-12 form (or 32 hex digits).
    pub fn parse(s: &str) -> Option<Uuid> {
        let hex: Vec<u8> = s.bytes().filter(|&b| b != b'-').collect();
        if hex.len() != 32 {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, pair) in hex.chunks(2).enumerate() {
            let s = std::str::from_utf8(pair).ok()?;
            out[i] = u8::from_str_radix(s, 16).ok()?;
        }
        Some(Uuid(out))
    }

    /// Makes a random (version 4) UUID from `bytes`.
    pub fn from_random(mut bytes: [u8; 16]) -> Uuid {
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid(bytes)
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        for (i, x) in b.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                f.write_str("-")?;
            }
            write!(f, "{x:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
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

fn get_uuid(b: &[u8], at: usize) -> Uuid {
    Uuid(b[at..at + 16].try_into().unwrap())
}

fn seal(b: &mut [u8]) {
    let crc = crc32c(&b[..CRC_AT]);
    put_u32(b, CRC_AT, crc);
}

fn sealed(b: &[u8]) -> bool {
    b.len() == HEADER_SIZE && get_u32(b, CRC_AT) == crc32c(&b[..CRC_AT])
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

const LABEL_AT: usize = 128;
const LABEL_LEN: usize = 64;

fn put_label(b: &mut [u8], label: &str) {
    let mut n = label.len().min(LABEL_LEN);
    while !label.is_char_boundary(n) {
        n -= 1;
    }
    b[LABEL_AT..LABEL_AT + n].copy_from_slice(&label.as_bytes()[..n]);
}

fn get_label(b: &[u8]) -> String {
    let raw = &b[LABEL_AT..LABEL_AT + LABEL_LEN];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(LABEL_LEN);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

/// The header at the start of the NAS volume. The virtual disk that Windows
/// sees starts at `data_offset`.
///
/// Layout: magic 0..16, version 16, flags 20, generation 24, image uuid 32,
/// cache uuid 48, virtual size 64, data offset 72, logical block 80, physical
/// block 84, created 88, attached 96, sequence 104, marker 112, label
/// 128..192, CRC 4092. Headers written before sequence and marker existed
/// hold zeros there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    pub version: u32,
    pub flags: u32,
    /// Increases every time a cache attaches, so a cache can tell whether
    /// the volume was used elsewhere since it last saw it.
    pub generation: u64,
    pub image_uuid: Uuid,
    /// The cache that attached last (nil if none).
    pub cache_uuid: Uuid,
    /// Size of the virtual disk in bytes.
    pub virtual_size: u64,
    pub data_offset: u64,
    pub logical_block: u32,
    pub physical_block: u32,
    /// Seconds since the Unix epoch.
    pub created: u64,
    pub attached: u64,
    /// Counts header writes within a generation. Each write goes to the
    /// copy that does not hold the newest header, so a torn write leaves
    /// the previous one. Zero in headers that predate it.
    pub sequence: u64,
    /// Write-back: the cache's verified log position when this header was
    /// written. Writeback writes it just before the NAS flush that makes
    /// the data before it durable, so the marker on the NAS is never behind
    /// the cache's verified point unless the volume went back in time.
    pub marker: u64,
    pub label: String,
}

impl ImageHeader {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; HEADER_SIZE];
        b[..16].copy_from_slice(&IMAGE_MAGIC);
        put_u32(&mut b, 16, self.version);
        put_u32(&mut b, 20, self.flags);
        put_u64(&mut b, 24, self.generation);
        b[32..48].copy_from_slice(&self.image_uuid.0);
        b[48..64].copy_from_slice(&self.cache_uuid.0);
        put_u64(&mut b, 64, self.virtual_size);
        put_u64(&mut b, 72, self.data_offset);
        put_u32(&mut b, 80, self.logical_block);
        put_u32(&mut b, 84, self.physical_block);
        put_u64(&mut b, 88, self.created);
        put_u64(&mut b, 96, self.attached);
        put_u64(&mut b, 104, self.sequence);
        put_u64(&mut b, 112, self.marker);
        put_label(&mut b, &self.label);
        seal(&mut b);
        b
    }

    pub fn decode(b: &[u8]) -> io::Result<ImageHeader> {
        if b.len() != HEADER_SIZE || b[..16] != IMAGE_MAGIC {
            return Err(bad("not a nasdisk volume header"));
        }
        if !sealed(b) {
            return Err(bad("volume header checksum mismatch"));
        }
        let h = ImageHeader {
            version: get_u32(b, 16),
            flags: get_u32(b, 20),
            generation: get_u64(b, 24),
            image_uuid: get_uuid(b, 32),
            cache_uuid: get_uuid(b, 48),
            virtual_size: get_u64(b, 64),
            data_offset: get_u64(b, 72),
            logical_block: get_u32(b, 80),
            physical_block: get_u32(b, 84),
            created: get_u64(b, 88),
            attached: get_u64(b, 96),
            sequence: get_u64(b, 104),
            marker: get_u64(b, 112),
            label: get_label(b),
        };
        if h.version != FORMAT_VERSION {
            return Err(bad(format!("volume header version {} is not supported", h.version)));
        }
        Ok(h)
    }
}

/// Picks the newest valid copy of two header blocks.
fn newest<T>(copies: [io::Result<T>; 2], seq: impl Fn(&T) -> u64) -> io::Result<(T, usize)> {
    let [a, b] = copies;
    match (a, b) {
        (Ok(a), Ok(b)) => Ok(if seq(&b) > seq(&a) { (b, 1) } else { (a, 0) }),
        (Ok(a), Err(_)) => Ok((a, 0)),
        (Err(_), Ok(b)) => Ok((b, 1)),
        (Err(e), Err(_)) => Err(e),
    }
}

/// State of the header area of a NAS volume.
#[derive(Debug)]
pub enum ImageState {
    /// Both header copies are all zeros: a blank volume.
    Blank,
    /// At least one valid copy; `copy` says which one (0 = A, 1 = B).
    Formatted { header: ImageHeader, copy: usize },
}

/// Reads the volume header from a NAS volume.
pub fn read_image(nas: &dyn crate::Storage) -> io::Result<ImageState> {
    let mut blocks = [vec![0u8; HEADER_SIZE], vec![0u8; HEADER_SIZE]];
    for (i, b) in blocks.iter_mut().enumerate() {
        nas.read_at(IMAGE_HEADER_OFFSETS[i], b)?;
    }
    if blocks.iter().all(|b| b.iter().all(|&x| x == 0)) {
        return Ok(ImageState::Blank);
    }
    pick_image([ImageHeader::decode(&blocks[0]), ImageHeader::decode(&blocks[1])])
}

/// The newest of two decoded header copies: the higher generation, then the
/// higher sequence. Comparing the generation first also orders headers
/// written by versions that leave the sequence at zero.
pub fn pick_image(copies: [io::Result<ImageHeader>; 2]) -> io::Result<ImageState> {
    let [a, b] = copies;
    let (header, copy) = match (a, b) {
        (Ok(a), Ok(b)) => {
            if (b.generation, b.sequence) > (a.generation, a.sequence) {
                (b, 1)
            } else {
                (a, 0)
            }
        }
        (Ok(a), Err(_)) => (a, 0),
        (Err(_), Ok(b)) => (b, 1),
        (Err(e), Err(_)) => return Err(e),
    };
    Ok(ImageState::Formatted { header, copy })
}

/// Writes the header that follows `h`, the newest header, found in copy
/// `copy`: it applies `change`, counts the write in the sequence and puts
/// it in the other copy, so that a torn write leaves `h`. Returns the
/// header written and its copy. The caller flushes.
pub fn write_next_image(
    nas: &dyn crate::Storage,
    h: &ImageHeader,
    copy: usize,
    change: impl FnOnce(&mut ImageHeader),
) -> io::Result<(ImageHeader, usize)> {
    let next = next_image(h, change);
    let other = 1 - copy.min(1);
    nas.write_at(IMAGE_HEADER_OFFSETS[other], &next.encode())?;
    Ok((next, other))
}

/// The header that follows `h` after `change`, with its sequence counted.
pub fn next_image(h: &ImageHeader, change: impl FnOnce(&mut ImageHeader)) -> ImageHeader {
    let mut next = h.clone();
    change(&mut next);
    next.sequence = h.sequence + 1;
    next
}

/// Superblock state: the cache was closed cleanly and its map was saved.
pub const STATE_CLEAN: u32 = 1;
/// Superblock state: the cache is (or was, at a crash) in use.
pub const STATE_OPEN: u32 = 2;
/// `checkpoint_copy` when no cache map is saved.
pub const NO_CHECKPOINT: u32 = u32::MAX;

/// The cache device's superblock.
///
/// Layout: magic 0..16, version 16, state 20, sequence 24, cache uuid 32,
/// image uuid 48, image generation 64, total size 72, line size 80, block
/// size 84, slot count 88, data offset 96, checkpoint offsets 104 and 112,
/// checkpoint area size 120, checkpoint copy 128, checkpoint entries 136,
/// checkpoint CRC 144, log offset 152, log size 160, created 168, closed
/// 176, log tail 184, log tail sequence 192, log epoch 200, log head 208,
/// boot 216, log tail boot 224, CRC 4092.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Superblock {
    pub version: u32,
    pub state: u32,
    /// Increases with every superblock write; the higher copy wins.
    pub sequence: u64,
    pub cache_uuid: Uuid,
    /// The volume this cache holds data of (nil until first attached).
    pub image_uuid: Uuid,
    /// The volume's generation when this cache last attached it.
    pub image_generation: u64,
    pub layout: Layout,
    /// Which checkpoint area holds the saved map, or [`NO_CHECKPOINT`].
    pub checkpoint_copy: u32,
    pub checkpoint_entries: u64,
    pub checkpoint_crc: u32,
    pub created: u64,
    pub closed: u64,
    /// The write log's tail: every record before it is durable on the NAS.
    pub log_tail: u64,
    /// Sequence number of the record expected at the tail.
    pub log_tail_seq: u64,
    /// Epoch number for the next records, at the last update.
    pub log_epoch: u64,
    /// End of the last record, written at a clean close (0 otherwise).
    pub log_head: u64,
    /// Counts opens; stamped on log records (see [`crate::log`]).
    pub boot: u64,
    /// The lowest boot number the record at the log's tail can have: a
    /// record there from an earlier boot is stale.
    pub log_tail_boot: u64,
}

/// Where everything lives on the cache device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Bytes of the device in use.
    pub total: u64,
    pub line_size: u32,
    pub block_size: u32,
    /// Number of cache line slots in the data area.
    pub slots: u64,
    /// Start of the data area.
    pub data_offset: u64,
    /// The two areas that hold saved cache maps.
    pub checkpoint_offsets: [u64; 2],
    pub checkpoint_size: u64,
    /// The write log; empty for a write-through cache.
    pub log_offset: u64,
    pub log_size: u64,
}

/// Smallest write log the format accepts. Records are split to at most a
/// quarter of the log, so any size works; tools should suggest far more
/// (see [`SUGGESTED_MIN_LOG_SIZE`]).
pub const MIN_LOG_SIZE: u64 = 1 << 20;

/// Smallest write log worth using on a real disk: room for several records
/// of the largest size.
pub const SUGGESTED_MIN_LOG_SIZE: u64 = 64 << 20;

impl Layout {
    /// Lays out a write-through cache device of `size` bytes.
    pub fn compute(size: u64) -> Option<Layout> {
        Self::compute_with_log(size, 0)
    }

    /// Lays out a cache device of `size` bytes: superblocks in the first MiB,
    /// two checkpoint areas, a write log of `log_size` bytes (0, or a
    /// multiple of 1 MiB of at least [`MIN_LOG_SIZE`]), then the line slots.
    pub fn compute_with_log(size: u64, log_size: u64) -> Option<Layout> {
        let total = size / MIB * MIB;
        if log_size != 0 && (log_size % MIB != 0 || log_size < MIN_LOG_SIZE) {
            return None;
        }
        if total < 4 * MIB + log_size {
            return None;
        }
        let avail = total - MIB - log_size;
        let est = avail / (LINE_SIZE + 2 * ENTRY_SIZE as u64);
        let checkpoint_size = (HEADER_SIZE as u64 + est * ENTRY_SIZE as u64).next_multiple_of(MIB);
        let log_offset = MIB + 2 * checkpoint_size;
        let data_offset = log_offset + log_size;
        if data_offset >= total {
            return None;
        }
        let mut slots = (total - data_offset) / LINE_SIZE;
        while slots > 0 && HEADER_SIZE as u64 + slots * ENTRY_SIZE as u64 > checkpoint_size {
            slots -= 1;
        }
        if slots < 2 || slots > u32::MAX as u64 {
            return None;
        }
        Some(Layout {
            total,
            line_size: LINE_SIZE as u32,
            block_size: BLOCK_SIZE as u32,
            slots,
            data_offset,
            checkpoint_offsets: [MIB, MIB + checkpoint_size],
            checkpoint_size,
            log_offset,
            log_size,
        })
    }

    /// Checks that a layout read from disk is one this version can use on a
    /// device of `device_size` bytes.
    pub fn validate(&self, device_size: u64) -> io::Result<()> {
        let ok = self.line_size as u64 == LINE_SIZE
            && self.block_size as u64 == BLOCK_SIZE
            && self.total <= device_size
            && self.slots >= 2
            && self.slots <= u32::MAX as u64
            && (self.log_size == 0 || (self.log_size % MIB == 0 && self.log_size >= MIN_LOG_SIZE))
            && self.log_offset % MIB == 0
            && self.data_offset % MIB == 0
            && self.checkpoint_offsets[0] >= MIB
            && self.checkpoint_offsets[1] >= self.checkpoint_offsets[0] + self.checkpoint_size
            && self.checkpoint_offsets[1] + self.checkpoint_size <= self.log_offset
            && self.log_offset.checked_add(self.log_size).is_some_and(|e| e <= self.data_offset)
            && HEADER_SIZE as u64 + self.slots * ENTRY_SIZE as u64 <= self.checkpoint_size
            && self
                .slots
                .checked_mul(LINE_SIZE)
                .and_then(|d| d.checked_add(self.data_offset))
                .is_some_and(|e| e <= self.total);
        if ok {
            Ok(())
        } else if self.total > device_size {
            Err(bad(format!("the cache was made for {} bytes but the device has only {device_size}", self.total)))
        } else {
            Err(bad(format!("unsupported cache layout {self:?}")))
        }
    }
}

impl Superblock {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; HEADER_SIZE];
        let l = &self.layout;
        b[..16].copy_from_slice(&CACHE_MAGIC);
        put_u32(&mut b, 16, self.version);
        put_u32(&mut b, 20, self.state);
        put_u64(&mut b, 24, self.sequence);
        b[32..48].copy_from_slice(&self.cache_uuid.0);
        b[48..64].copy_from_slice(&self.image_uuid.0);
        put_u64(&mut b, 64, self.image_generation);
        put_u64(&mut b, 72, l.total);
        put_u32(&mut b, 80, l.line_size);
        put_u32(&mut b, 84, l.block_size);
        put_u64(&mut b, 88, l.slots);
        put_u64(&mut b, 96, l.data_offset);
        put_u64(&mut b, 104, l.checkpoint_offsets[0]);
        put_u64(&mut b, 112, l.checkpoint_offsets[1]);
        put_u64(&mut b, 120, l.checkpoint_size);
        put_u32(&mut b, 128, self.checkpoint_copy);
        put_u64(&mut b, 136, self.checkpoint_entries);
        put_u32(&mut b, 144, self.checkpoint_crc);
        put_u64(&mut b, 152, l.log_offset);
        put_u64(&mut b, 160, l.log_size);
        put_u64(&mut b, 168, self.created);
        put_u64(&mut b, 176, self.closed);
        put_u64(&mut b, 184, self.log_tail);
        put_u64(&mut b, 192, self.log_tail_seq);
        put_u64(&mut b, 200, self.log_epoch);
        put_u64(&mut b, 208, self.log_head);
        put_u64(&mut b, 216, self.boot);
        put_u64(&mut b, 224, self.log_tail_boot);
        seal(&mut b);
        b
    }

    pub fn decode(b: &[u8]) -> io::Result<Superblock> {
        if b.len() != HEADER_SIZE || b[..16] != CACHE_MAGIC {
            return Err(bad("not a nasdisk cache"));
        }
        if !sealed(b) {
            return Err(bad("cache superblock checksum mismatch"));
        }
        let s = Superblock {
            version: get_u32(b, 16),
            state: get_u32(b, 20),
            sequence: get_u64(b, 24),
            cache_uuid: get_uuid(b, 32),
            image_uuid: get_uuid(b, 48),
            image_generation: get_u64(b, 64),
            layout: Layout {
                total: get_u64(b, 72),
                line_size: get_u32(b, 80),
                block_size: get_u32(b, 84),
                slots: get_u64(b, 88),
                data_offset: get_u64(b, 96),
                checkpoint_offsets: [get_u64(b, 104), get_u64(b, 112)],
                checkpoint_size: get_u64(b, 120),
                log_offset: get_u64(b, 152),
                log_size: get_u64(b, 160),
            },
            checkpoint_copy: get_u32(b, 128),
            checkpoint_entries: get_u64(b, 136),
            checkpoint_crc: get_u32(b, 144),
            created: get_u64(b, 168),
            closed: get_u64(b, 176),
            log_tail: get_u64(b, 184),
            log_tail_seq: get_u64(b, 192),
            log_epoch: get_u64(b, 200),
            log_head: get_u64(b, 208),
            boot: get_u64(b, 216),
            log_tail_boot: get_u64(b, 224),
        };
        if s.version != FORMAT_VERSION {
            return Err(bad(format!("cache version {} is not supported; create the cache again", s.version)));
        }
        Ok(s)
    }
}

/// Reads the newest valid superblock.
pub fn read_superblock(ssd: &dyn crate::Storage) -> io::Result<Superblock> {
    let mut copies = Vec::with_capacity(2);
    for off in SUPERBLOCK_OFFSETS {
        let mut b = vec![0u8; HEADER_SIZE];
        copies.push(ssd.read_at(off, &mut b).and_then(|_| Superblock::decode(&b)));
    }
    let b = copies.pop().unwrap();
    let a = copies.pop().unwrap();
    newest([a, b], |s| s.sequence).map(|(s, _)| s)
}

/// Writes a superblock into the copy chosen by its sequence number, so the
/// other copy keeps the previous state. The caller flushes.
pub fn write_superblock(ssd: &dyn crate::Storage, s: &Superblock) -> io::Result<()> {
    ssd.write_at(SUPERBLOCK_OFFSETS[(s.sequence % 2) as usize], &s.encode())
}

/// Which queue of the replacement policy a saved line was in.
pub const QUEUE_SMALL: u8 = 1;
pub const QUEUE_MAIN: u8 = 2;

/// One line of the saved cache map: 32 bytes on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapEntry {
    /// Line number on the virtual disk (byte offset / 256 KiB).
    pub line: u64,
    /// 4 KiB blocks of the line that hold valid data.
    pub valid: u64,
    /// Valid blocks that have been read since they were cached.
    pub referenced: u64,
    pub slot: u32,
    pub freq: u8,
    pub queue: u8,
}

impl MapEntry {
    pub fn encode(&self, b: &mut [u8]) {
        put_u64(b, 0, self.line);
        put_u64(b, 8, self.valid);
        put_u64(b, 16, self.referenced);
        put_u32(b, 24, self.slot);
        b[28] = self.freq;
        b[29] = self.queue;
        b[30] = 0;
        b[31] = 0;
    }

    pub fn decode(b: &[u8]) -> MapEntry {
        MapEntry {
            line: get_u64(b, 0),
            valid: get_u64(b, 8),
            referenced: get_u64(b, 16),
            slot: get_u32(b, 24),
            freq: b[28],
            queue: b[29],
        }
    }
}

/// The first block of a checkpoint area: magic 0..16, sequence 16, entries
/// 24, CRC of the entries 32.
pub fn checkpoint_header(sequence: u64, entries: u64, crc: u32) -> Vec<u8> {
    let mut b = vec![0u8; HEADER_SIZE];
    b[..16].copy_from_slice(&CHECKPOINT_MAGIC);
    put_u64(&mut b, 16, sequence);
    put_u64(&mut b, 24, entries);
    put_u32(&mut b, 32, crc);
    seal(&mut b);
    b
}

/// Decodes a checkpoint header into (sequence, entries, CRC).
pub fn parse_checkpoint_header(b: &[u8]) -> io::Result<(u64, u64, u32)> {
    if b.len() != HEADER_SIZE || b[..16] != CHECKPOINT_MAGIC || !sealed(b) {
        return Err(bad("saved cache map header is damaged"));
    }
    Ok((get_u64(b, 16), get_u64(b, 24), get_u32(b, 32)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{MemStorage, Storage};

    fn image() -> ImageHeader {
        ImageHeader {
            version: FORMAT_VERSION,
            flags: 0,
            generation: 7,
            image_uuid: Uuid::from_random([1; 16]),
            cache_uuid: Uuid::NIL,
            virtual_size: 100 << 30,
            data_offset: IMAGE_DATA_OFFSET,
            logical_block: 512,
            physical_block: 4096,
            created: 1_765_000_000,
            attached: 0,
            sequence: 3,
            marker: 1 << 30,
            label: "steam".into(),
        }
    }

    #[test]
    fn uuid_text() {
        let u = Uuid::from_random([0xab; 16]);
        let s = u.to_string();
        assert_eq!(s, "abababab-abab-4bab-abab-abababababab");
        assert_eq!(Uuid::parse(&s), Some(u));
        assert_eq!(Uuid::parse("abababababab4bababababababababab"), Some(u));
        assert_eq!(Uuid::parse("xyz"), None);
    }

    #[test]
    fn image_header_roundtrip_and_no_partition_signature() {
        let h = image();
        let b = h.encode();
        assert_eq!(ImageHeader::decode(&b).unwrap(), h);
        // Windows must never mistake the volume for an MBR or GPT disk.
        assert_eq!(&b[510..512], &[0, 0]);
        assert_ne!(&b[512..520], b"EFI PART");
        let mut bad = b.clone();
        bad[70] ^= 1;
        assert!(ImageHeader::decode(&bad).is_err());
    }

    #[test]
    fn newest_valid_image_copy_wins() {
        let nas = MemStorage::new(4 << 20, 4096);
        assert!(matches!(read_image(&nas).unwrap(), ImageState::Blank));
        let h = image();
        nas.write_at(IMAGE_HEADER_OFFSETS[0], &h.encode()).unwrap();
        let (h2, copy) = write_next_image(&nas, &h, 0, |h| h.marker += 1).unwrap();
        assert_eq!((h2.sequence, h2.marker, copy), (4, (1 << 30) + 1, 1));
        let (h3, copy) = write_next_image(&nas, &h2, 1, |h| h.generation += 1).unwrap();
        assert_eq!((h3.sequence, h3.generation, copy), (5, 8, 0));
        match read_image(&nas).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header, copy), (h3.clone(), 0)),
            s => panic!("{s:?}"),
        }
        // Damage copy A: copy B takes over.
        nas.write_at(0, &[0xffu8; 4096]).unwrap();
        match read_image(&nas).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header, copy), (h2, 1)),
            s => panic!("{s:?}"),
        }
        nas.write_at(64 << 10, &[0xffu8; 4096]).unwrap();
        assert!(read_image(&nas).is_err());
    }

    #[test]
    fn a_higher_generation_wins_over_a_higher_sequence() {
        // A version that predates the sequence writes zeros there: its
        // header is newer when its generation is.
        let mut old = image();
        old.generation = 9;
        old.sequence = 0;
        let new = image();
        match pick_image([Ok(new.clone()), Ok(old.clone())]).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header.generation, copy), (9, 1)),
            s => panic!("{s:?}"),
        }
        let mut same_gen = new.clone();
        same_gen.sequence += 1;
        match pick_image([Ok(same_gen), Ok(new)]).unwrap() {
            ImageState::Formatted { header, copy } => assert_eq!((header.sequence, copy), (4, 0)),
            s => panic!("{s:?}"),
        }
    }

    #[test]
    fn layouts() {
        assert!(Layout::compute(3 << 20).is_none());
        let small = Layout::compute(8 << 20).unwrap();
        assert!(small.slots >= 2);
        small.validate(8 << 20).unwrap();
        for size in [48u64 << 30, (1 << 40) + 12345, 4 << 40] {
            let l = Layout::compute(size).unwrap();
            l.validate(size).unwrap();
            assert!(l.data_offset + l.slots * LINE_SIZE <= l.total);
            // Nearly all of the device holds data.
            assert!(l.slots * LINE_SIZE * 1000 / size >= 998, "{l:?}");
        }
        assert!(Layout::compute(48 << 30).unwrap().validate(1 << 30).is_err());
    }

    #[test]
    fn layouts_with_a_log() {
        assert!(Layout::compute_with_log(1 << 30, 1 << 19).is_none(), "too small a log");
        assert!(Layout::compute_with_log(1 << 30, MIN_LOG_SIZE + 4096).is_none(), "not whole MiB");
        assert!(Layout::compute_with_log(MIN_LOG_SIZE + 2 * MIB, MIN_LOG_SIZE).is_none(), "no room for slots");
        for (size, log) in
            [(16u64 << 20, MIN_LOG_SIZE), (256 << 20, 64 << 20), (48 << 30, 8 << 30), ((1 << 40) + 12345, 32 << 30)]
        {
            let l = Layout::compute_with_log(size, log).unwrap();
            l.validate(size).unwrap();
            assert_eq!(l.log_size, log);
            assert_eq!(l.log_offset, l.checkpoint_offsets[1] + l.checkpoint_size);
            assert_eq!(l.data_offset, l.log_offset + log);
            assert!(l.data_offset + l.slots * LINE_SIZE <= l.total);
        }
        // Without a log the layout is what earlier versions made.
        let a = Layout::compute(48 << 30).unwrap();
        assert_eq!(a.log_offset, a.data_offset);
        assert_eq!(a, Layout::compute_with_log(48 << 30, 0).unwrap());
    }

    #[test]
    fn superblock_roundtrip_and_alternation() {
        let ssd = MemStorage::new(64 << 20, 4096);
        let mut s = Superblock {
            version: FORMAT_VERSION,
            state: STATE_CLEAN,
            sequence: 1,
            cache_uuid: Uuid::from_random([2; 16]),
            image_uuid: Uuid::NIL,
            image_generation: 0,
            layout: Layout::compute(64 << 20).unwrap(),
            checkpoint_copy: NO_CHECKPOINT,
            checkpoint_entries: 0,
            checkpoint_crc: 0,
            created: 1,
            closed: 0,
            log_tail: 5 << 20,
            log_tail_seq: 9,
            log_epoch: 3,
            log_head: 0,
            boot: 2,
            log_tail_boot: 2,
        };
        assert_eq!(Superblock::decode(&s.encode()).unwrap(), s);
        write_superblock(&ssd, &s).unwrap();
        s.sequence = 2;
        s.state = STATE_OPEN;
        write_superblock(&ssd, &s).unwrap();
        assert_eq!(read_superblock(&ssd).unwrap(), s);
        ssd.write_at(0, &[0u8; 4096]).unwrap(); // lose the newer copy (A)
        assert_eq!(read_superblock(&ssd).unwrap().sequence, 1);
    }

    #[test]
    fn map_entry_roundtrip() {
        let e = MapEntry { line: 123_456, valid: u64::MAX - 5, referenced: 3, slot: 77, freq: 2, queue: QUEUE_MAIN };
        let mut b = [0u8; ENTRY_SIZE];
        e.encode(&mut b);
        assert_eq!(MapEntry::decode(&b), e);
        let h = checkpoint_header(9, 10, 11);
        assert_eq!(parse_checkpoint_header(&h).unwrap(), (9, 10, 11));
    }
}
