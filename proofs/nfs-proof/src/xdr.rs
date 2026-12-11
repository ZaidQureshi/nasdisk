//! XDR (RFC 4506): big-endian, every item padded to four bytes.

pub struct Enc {
    pub buf: Vec<u8>,
}

impl Enc {
    pub fn new() -> Enc {
        Enc { buf: Vec::with_capacity(256) }
    }

    pub fn u32(&mut self, v: u32) -> &mut Enc {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u64(&mut self, v: u64) -> &mut Enc {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn bool(&mut self, v: bool) -> &mut Enc {
        self.u32(v as u32)
    }

    /// Fixed-length opaque data, padded.
    pub fn fixed(&mut self, b: &[u8]) -> &mut Enc {
        self.buf.extend_from_slice(b);
        self.pad(b.len());
        self
    }

    /// Variable-length opaque data or a string: length, bytes, padding.
    pub fn opaque(&mut self, b: &[u8]) -> &mut Enc {
        self.u32(b.len() as u32);
        self.fixed(b)
    }

    fn pad(&mut self, len: usize) {
        for _ in 0..(4 - len % 4) % 4 {
            self.buf.push(0);
        }
    }
}

#[derive(Debug)]
pub struct Short;

pub struct Dec<'a> {
    b: &'a [u8],
}

impl<'a> Dec<'a> {
    pub fn new(b: &'a [u8]) -> Dec<'a> {
        Dec { b }
    }

    pub fn u32(&mut self) -> Result<u32, Short> {
        let v = self.b.get(..4).ok_or(Short)?;
        let v = u32::from_be_bytes(v.try_into().unwrap());
        self.b = &self.b[4..];
        Ok(v)
    }

    pub fn u64(&mut self) -> Result<u64, Short> {
        Ok(((self.u32()? as u64) << 32) | self.u32()? as u64)
    }

    pub fn bool(&mut self) -> Result<bool, Short> {
        Ok(self.u32()? != 0)
    }

    pub fn fixed(&mut self, len: usize) -> Result<&'a [u8], Short> {
        let padded = len.checked_add((4 - len % 4) % 4).ok_or(Short)?;
        if self.b.len() < padded {
            return Err(Short);
        }
        let v = &self.b[..len];
        self.b = &self.b[padded..];
        Ok(v)
    }

    pub fn opaque(&mut self, max: usize) -> Result<&'a [u8], Short> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(Short);
        }
        self.fixed(len)
    }

    pub fn rest(&self) -> &'a [u8] {
        self.b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_padding() {
        let mut e = Enc::new();
        e.u32(7).u64(1 << 40).opaque(b"abcde").bool(true).fixed(&[1, 2, 3]);
        assert_eq!(e.buf.len(), 4 + 8 + 4 + 8 + 4 + 4);
        let mut d = Dec::new(&e.buf);
        assert_eq!(d.u32().unwrap(), 7);
        assert_eq!(d.u64().unwrap(), 1 << 40);
        assert_eq!(d.opaque(64).unwrap(), b"abcde");
        assert!(d.bool().unwrap());
        assert_eq!(d.fixed(3).unwrap(), &[1, 2, 3]);
        assert!(d.rest().is_empty());
        assert!(d.u32().is_err());
    }

    #[test]
    fn rejects_oversized_opaque() {
        let mut e = Enc::new();
        e.opaque(&[0u8; 100]);
        assert!(Dec::new(&e.buf).opaque(64).is_err());
    }
}
