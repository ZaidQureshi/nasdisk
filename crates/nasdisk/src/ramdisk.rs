//! A sparse in-memory block device, used by `nasdisk ram-target` and in tests.

use iscsi_target::BlockDevice;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

const CHUNK_SHIFT: u32 = 20;
const CHUNK: usize = 1 << CHUNK_SHIFT;

/// Memory is allocated in 1 MiB chunks on first write; unwritten and
/// unmapped ranges read as zeros. It can grow, as a zvol made bigger on the
/// NAS does, up to the room it was made with.
pub struct RamDisk {
    block_size: u32,
    physical_exponent: u8,
    num_blocks: AtomicU64,
    chunks: Vec<RwLock<Option<Box<[u8]>>>>,
}

impl RamDisk {
    /// A disk of `bytes` that does not grow (for tests).
    #[cfg(test)]
    pub fn new(bytes: u64, block_size: u32, physical_exponent: u8) -> Self {
        RamDisk::with_room(bytes, bytes, block_size, physical_exponent)
    }

    /// A disk of `bytes` that can grow to `room` bytes.
    pub fn with_room(bytes: u64, room: u64, block_size: u32, physical_exponent: u8) -> Self {
        let num_blocks = bytes / block_size as u64;
        let n = (room.max(bytes) / block_size as u64 * block_size as u64).div_ceil(CHUNK as u64) as usize;
        RamDisk {
            block_size,
            physical_exponent,
            num_blocks: AtomicU64::new(num_blocks),
            chunks: (0..n).map(|_| RwLock::new(None)).collect(),
        }
    }

    /// Makes the disk `bytes` big: never smaller, and at most its room.
    pub fn grow(&self, bytes: u64) -> Result<(), String> {
        let blocks = bytes / self.block_size as u64;
        let now = self.num_blocks.load(Ordering::Acquire);
        if blocks < now {
            return Err(format!("the disk is {} bytes; it does not shrink", now * self.block_size as u64));
        }
        if blocks * self.block_size as u64 > (self.chunks.len() * CHUNK) as u64 {
            return Err(format!("it has room for {} bytes at most", self.chunks.len() * CHUNK));
        }
        self.num_blocks.store(blocks, Ordering::Release);
        Ok(())
    }

    /// Calls `f(chunk, offset in chunk, range in buffer)` for each piece of a
    /// byte range.
    fn split(&self, lba: u64, len: usize, mut f: impl FnMut(usize, usize, std::ops::Range<usize>)) {
        let mut off = lba * self.block_size as u64;
        let mut pos = 0usize;
        while pos < len {
            let ci = (off >> CHUNK_SHIFT) as usize;
            let co = (off as usize) & (CHUNK - 1);
            let n = (CHUNK - co).min(len - pos);
            f(ci, co, pos..pos + n);
            pos += n;
            off += n as u64;
        }
    }

    /// Allocates every chunk now and touches each page, so that writes
    /// during a benchmark don't pay for first-touch page faults.
    pub fn prefault(&self) {
        let bytes = self.num_blocks() * self.block_size as u64;
        for c in &self.chunks[..bytes.div_ceil(CHUNK as u64) as usize] {
            let mut g = c.write().unwrap();
            let chunk = g.get_or_insert_with(|| vec![0u8; CHUNK].into_boxed_slice());
            for page in chunk.chunks_mut(4096) {
                page[0] = std::hint::black_box(0);
            }
        }
    }

    fn check(&self, lba: u64, bytes: usize) -> io::Result<()> {
        let blocks = (bytes / self.block_size as usize) as u64;
        if bytes % self.block_size as usize != 0 || lba.checked_add(blocks).map_or(true, |e| e > self.num_blocks()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "request outside the disk"));
        }
        Ok(())
    }
}

impl BlockDevice for RamDisk {
    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn physical_exponent(&self) -> u8 {
        self.physical_exponent
    }

    fn num_blocks(&self) -> u64 {
        self.num_blocks.load(Ordering::Acquire)
    }

    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(lba, buf.len())?;
        self.split(lba, buf.len(), |ci, co, r| {
            let g = self.chunks[ci].read().unwrap();
            match g.as_deref() {
                Some(c) => buf[r.clone()].copy_from_slice(&c[co..co + r.len()]),
                None => buf[r].fill(0),
            }
        });
        Ok(())
    }

    fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> io::Result<()> {
        self.check(lba, buf.len())?;
        self.split(lba, buf.len(), |ci, co, r| {
            let mut g = self.chunks[ci].write().unwrap();
            let c = g.get_or_insert_with(|| vec![0u8; CHUNK].into_boxed_slice());
            c[co..co + r.len()].copy_from_slice(&buf[r]);
        });
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        let bytes = blocks as usize * self.block_size as usize;
        self.check(lba, bytes)?;
        self.split(lba, bytes, |ci, co, r| {
            let mut g = self.chunks[ci].write().unwrap();
            if co == 0 && r.len() == CHUNK {
                *g = None;
            } else if let Some(c) = g.as_deref_mut() {
                c[co..co + r.len()].fill(0);
            }
        });
        Ok(())
    }

    fn unmap_reads_zero(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_roundtrip_across_chunks() {
        let d = RamDisk::new(4 << 20, 512, 3);
        let data: Vec<u8> = (0..3 * 512).map(|i| (i % 251) as u8).collect();
        let lba = (CHUNK as u64 / 512) - 1; // straddles the first chunk boundary
        d.write(lba, &data, false).unwrap();
        let mut back = vec![0u8; data.len()];
        d.read(lba, &mut back).unwrap();
        assert_eq!(back, data);
        d.unmap(lba, 3).unwrap();
        d.read(lba, &mut back).unwrap();
        assert!(back.iter().all(|&b| b == 0));
    }

    #[test]
    fn rejects_out_of_range() {
        let d = RamDisk::new(1 << 20, 512, 3);
        let mut buf = vec![0u8; 1024];
        assert!(d.read(2047, &mut buf).is_err());
    }

    #[test]
    fn grows_within_its_room() {
        let d = RamDisk::with_room(1 << 20, 4 << 20, 512, 3);
        let mut buf = vec![7u8; 512];
        assert!(d.write(2048, &buf, false).is_err());
        d.grow(3 << 20).unwrap();
        assert_eq!(d.num_blocks(), 6144);
        d.write(2048, &buf, false).unwrap();
        buf.fill(0);
        d.read(2048, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 7));
        assert!(d.grow(2 << 20).unwrap_err().contains("does not shrink"));
        assert!(d.grow(5 << 20).unwrap_err().contains("room"));
        assert_eq!(d.num_blocks(), 6144);
    }
}
