//! iSCSI PDU framing (RFC 7143, section 11).
//!
//! Every PDU starts with a 48-byte Basic Header Segment (BHS), optionally
//! followed by Additional Header Segments and a data segment padded to a
//! multiple of 4 bytes. Digests are never negotiated by this target.

use std::io::{self, IoSlice, Read, Write};

/// Length of the Basic Header Segment.
pub const BHS_LEN: usize = 48;

/// The reserved tag value 0xffffffff.
pub const RESERVED_TAG: u32 = 0xffff_ffff;

/// PDU opcodes.
pub mod op {
    // Initiator to target.
    pub const NOP_OUT: u8 = 0x00;
    pub const SCSI_CMD: u8 = 0x01;
    pub const TMF_REQ: u8 = 0x02;
    pub const LOGIN_REQ: u8 = 0x03;
    pub const TEXT_REQ: u8 = 0x04;
    pub const DATA_OUT: u8 = 0x05;
    pub const LOGOUT_REQ: u8 = 0x06;
    pub const SNACK_REQ: u8 = 0x10;
    // Target to initiator.
    pub const NOP_IN: u8 = 0x20;
    pub const SCSI_RSP: u8 = 0x21;
    pub const TMF_RSP: u8 = 0x22;
    pub const LOGIN_RSP: u8 = 0x23;
    pub const TEXT_RSP: u8 = 0x24;
    pub const DATA_IN: u8 = 0x25;
    pub const LOGOUT_RSP: u8 = 0x26;
    pub const R2T: u8 = 0x31;
    pub const ASYNC_MSG: u8 = 0x32;
    pub const REJECT: u8 = 0x3f;
}

/// Reject reasons (RFC 7143, 11.17.1).
pub mod reject {
    pub const DATA_DIGEST_ERROR: u8 = 0x02;
    pub const SNACK_REJECT: u8 = 0x03;
    pub const PROTOCOL_ERROR: u8 = 0x04;
    pub const COMMAND_NOT_SUPPORTED: u8 = 0x05;
    pub const IMMEDIATE_COMMAND_REJECT: u8 = 0x06;
    pub const TASK_IN_PROGRESS: u8 = 0x07;
    pub const INVALID_DATA_ACK: u8 = 0x08;
    pub const INVALID_PDU_FIELD: u8 = 0x09;
    pub const OUT_OF_RESOURCES: u8 = 0x0a;
    pub const WAITING_FOR_LOGOUT: u8 = 0x0c;
}

/// A Basic Header Segment. Multi-byte fields are big-endian.
#[derive(Clone, Copy)]
pub struct Bhs(pub [u8; BHS_LEN]);

impl Default for Bhs {
    fn default() -> Self {
        Bhs([0; BHS_LEN])
    }
}

impl std::fmt::Debug for Bhs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Bhs {{ op: {:#04x}, flags: {:#04x}, itt: {:#x}, dlen: {} }}",
            self.opcode(),
            self.flags(),
            self.itt(),
            self.data_len()
        )
    }
}

impl Bhs {
    pub fn new(opcode: u8) -> Self {
        let mut b = Bhs::default();
        b.0[0] = opcode & 0x3f;
        b
    }

    pub fn opcode(&self) -> u8 {
        self.0[0] & 0x3f
    }

    /// The I bit: the command is delivered for immediate execution.
    pub fn is_immediate(&self) -> bool {
        self.0[0] & 0x40 != 0
    }

    pub fn flags(&self) -> u8 {
        self.0[1]
    }

    pub fn set_flags(&mut self, flags: u8) {
        self.0[1] = flags;
    }

    /// Length of the Additional Header Segments in bytes.
    pub fn ahs_len(&self) -> usize {
        self.0[4] as usize * 4
    }

    pub fn data_len(&self) -> usize {
        u32::from_be_bytes([0, self.0[5], self.0[6], self.0[7]]) as usize
    }

    pub fn set_data_len(&mut self, len: usize) {
        assert!(len < 1 << 24, "data segment too long");
        let b = (len as u32).to_be_bytes();
        self.0[5..8].copy_from_slice(&b[1..]);
    }

    pub fn u8_at(&self, off: usize) -> u8 {
        self.0[off]
    }

    pub fn set_u8(&mut self, off: usize, v: u8) {
        self.0[off] = v;
    }

    pub fn u16_at(&self, off: usize) -> u16 {
        u16::from_be_bytes([self.0[off], self.0[off + 1]])
    }

    pub fn set_u16(&mut self, off: usize, v: u16) {
        self.0[off..off + 2].copy_from_slice(&v.to_be_bytes());
    }

    pub fn u32_at(&self, off: usize) -> u32 {
        u32::from_be_bytes(self.0[off..off + 4].try_into().unwrap())
    }

    pub fn set_u32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }

    /// The 8-byte LUN field, as an opaque big-endian value.
    pub fn lun(&self) -> u64 {
        u64::from_be_bytes(self.0[8..16].try_into().unwrap())
    }

    pub fn set_lun(&mut self, lun: u64) {
        self.0[8..16].copy_from_slice(&lun.to_be_bytes());
    }

    /// Initiator Task Tag.
    pub fn itt(&self) -> u32 {
        self.u32_at(16)
    }

    pub fn set_itt(&mut self, v: u32) {
        self.set_u32(16, v);
    }
}

/// Decodes the LUN number from an 8-byte SAM LUN in peripheral or flat
/// addressing. Returns `None` for formats this target never assigns.
pub fn decode_lun(raw: u64) -> Option<u16> {
    let b = raw.to_be_bytes();
    if b[2..].iter().any(|&x| x != 0) {
        return None;
    }
    match b[0] >> 6 {
        0b00 if b[0] == 0 => Some(b[1] as u16),
        0b01 => Some((((b[0] & 0x3f) as u16) << 8) | b[1] as u16),
        _ => None,
    }
}

/// Number of padding bytes after a data segment of `len` bytes.
pub fn padding(len: usize) -> usize {
    (4 - (len % 4)) % 4
}

/// Reads one Basic Header Segment.
pub fn read_bhs<R: Read>(r: &mut R) -> io::Result<Bhs> {
    let mut b = Bhs::default();
    r.read_exact(&mut b.0)?;
    Ok(b)
}

/// Reads the next header, or returns `None` if the stream ended cleanly
/// before it. A stream that ends inside the header is an error
/// ([`io::ErrorKind::UnexpectedEof`]).
pub fn next_bhs<R: Read>(r: &mut R) -> io::Result<Option<Bhs>> {
    let mut b = Bhs::default();
    let mut got = 0;
    while got < b.0.len() {
        match r.read(&mut b.0[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended inside a header")),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Some(b))
}

/// Reads and discards `len` bytes.
pub fn skip<R: Read>(r: &mut R, mut len: usize) -> io::Result<()> {
    let mut tmp = [0u8; 4096];
    while len > 0 {
        let n = len.min(tmp.len());
        r.read_exact(&mut tmp[..n])?;
        len -= n;
    }
    Ok(())
}

/// Reads at or above this size bypass `PduReader`'s buffer.
const DIRECT_READ_MIN: usize = 16 * 1024;

/// A buffered reader for an iSCSI byte stream. Headers and short data
/// segments come out of an internal buffer, so many small PDUs cost one
/// system call; large data segments are read straight from the socket into
/// their destination, so bulk data is copied only once.
pub struct PduReader<R> {
    inner: R,
    buf: Box<[u8]>,
    pos: usize,
    filled: usize,
}

impl<R: Read> PduReader<R> {
    pub fn new(inner: R, capacity: usize) -> Self {
        PduReader { inner, buf: vec![0u8; capacity.max(DIRECT_READ_MIN)].into_boxed_slice(), pos: 0, filled: 0 }
    }
}

impl<R: Read> Read for PduReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.filled {
            let n = (self.filled - self.pos).min(out.len());
            out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        if out.len() >= DIRECT_READ_MIN {
            return self.inner.read(out);
        }
        self.pos = 0;
        self.filled = self.inner.read(&mut self.buf)?;
        let n = self.filled.min(out.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.pos = n;
        Ok(n)
    }
}

/// Reads a data segment of `dst.len()` bytes followed by its padding.
pub fn read_data<R: Read>(r: &mut R, dst: &mut [u8]) -> io::Result<()> {
    r.read_exact(dst)?;
    let pad = padding(dst.len());
    if pad > 0 {
        let mut p = [0u8; 3];
        r.read_exact(&mut p[..pad])?;
    }
    Ok(())
}

/// Discards a data segment of `len` bytes and its padding.
pub fn skip_data<R: Read>(r: &mut R, len: usize) -> io::Result<()> {
    skip(r, len + padding(len))
}

/// Writes a PDU: header, data segment and padding. The header's data length
/// field must already match `data`.
pub fn write_pdu<W: Write>(w: &mut W, bhs: &Bhs, data: &[u8]) -> io::Result<()> {
    debug_assert_eq!(bhs.data_len(), data.len());
    const ZEROS: [u8; 3] = [0; 3];
    let pad = padding(data.len());
    let mut bufs = [IoSlice::new(&bhs.0), IoSlice::new(data), IoSlice::new(&ZEROS[..pad])];
    write_all_vectored(w, &mut bufs)
}

/// `Write::write_all_vectored` is not stable yet; this is the same loop.
pub fn write_all_vectored<W: Write>(w: &mut W, mut bufs: &mut [IoSlice<'_>]) -> io::Result<()> {
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        match w.write_vectored(bufs) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer")),
            Ok(n) => IoSlice::advance_slices(&mut bufs, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_len_roundtrip() {
        let mut b = Bhs::new(op::SCSI_RSP);
        b.set_data_len(0x12_3456);
        assert_eq!(b.data_len(), 0x12_3456);
        assert_eq!(b.opcode(), op::SCSI_RSP);
    }

    #[test]
    fn padding_values() {
        assert_eq!(padding(0), 0);
        assert_eq!(padding(1), 3);
        assert_eq!(padding(2), 2);
        assert_eq!(padding(3), 1);
        assert_eq!(padding(4), 0);
    }

    #[test]
    fn lun_decoding() {
        assert_eq!(decode_lun(0), Some(0));
        assert_eq!(decode_lun(0x0001_0000_0000_0000), Some(1));
        assert_eq!(decode_lun(0x4001_0000_0000_0000), Some(1));
        assert_eq!(decode_lun(0x0000_0000_0000_0001), None);
    }

    #[test]
    fn next_bhs_tells_a_clean_end_from_a_cut_header() {
        let mut empty = std::io::Cursor::new(Vec::new());
        assert!(next_bhs(&mut empty).unwrap().is_none());
        let mut cut = std::io::Cursor::new(vec![0u8; 20]);
        assert_eq!(next_bhs(&mut cut).unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        let mut whole = std::io::Cursor::new(Bhs::new(op::NOP_IN).0.to_vec());
        assert_eq!(next_bhs(&mut whole).unwrap().unwrap().opcode(), op::NOP_IN);
    }

    #[test]
    fn write_then_read() {
        let mut b = Bhs::new(op::NOP_IN);
        b.set_data_len(5);
        let mut out = Vec::new();
        write_pdu(&mut out, &b, b"hello").unwrap();
        assert_eq!(out.len(), 48 + 8);
        let mut cur = std::io::Cursor::new(out);
        let h = read_bhs(&mut cur).unwrap();
        let mut d = vec![0u8; h.data_len()];
        read_data(&mut cur, &mut d).unwrap();
        assert_eq!(&d, b"hello");
    }

    /// Returns at most `step` bytes per read, like a socket under load.
    struct Trickle<'a> {
        data: &'a [u8],
        step: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.step.min(out.len()).min(self.data.len());
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn pdu_reader_mixes_buffered_and_direct_reads() {
        let stream: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        for step in [1usize, 7, 4096, 100_000, usize::MAX] {
            let mut r = PduReader::new(Trickle { data: &stream, step }, 32 * 1024);
            let mut got = Vec::new();
            // Small header-sized reads, then a large data segment, repeated.
            for size in [48usize, 70_000, 48, 5, 120_000, 48, 1_000] {
                let mut b = vec![0u8; size];
                r.read_exact(&mut b).unwrap();
                got.extend_from_slice(&b);
            }
            assert_eq!(got[..], stream[..got.len()], "step {}", step);
        }
    }
}
