//! One-way CHAP (RFC 1994, as used by iSCSI in RFC 7143 section 12.1.3):
//! the target sends a random challenge and the initiator proves it knows
//! the shared secret by returning MD5(identifier, secret, challenge).

use crate::md5::Md5;
use std::fmt;

/// The user name and secret an initiator must present.
#[derive(Clone)]
pub struct ChapCredentials {
    pub user: String,
    pub secret: Vec<u8>,
}

impl fmt::Debug for ChapCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChapCredentials").field("user", &self.user).field("secret", &"<hidden>").finish()
    }
}

/// The response a holder of `secret` gives to a challenge.
pub fn response(id: u8, secret: &[u8], challenge: &[u8]) -> [u8; 16] {
    let mut m = Md5::default();
    m.update(&[id]);
    m.update(secret);
    m.update(challenge);
    m.finish()
}

/// Encodes binary data as an iSCSI hex constant: `0x` and lowercase hex.
pub fn encode_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(2 + 2 * b.len());
    s.push_str("0x");
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// Decodes an iSCSI binary value: `0x` followed by hex digits, or `0b`
/// followed by base64 (RFC 7143, section 6.1).
pub fn decode_binary(v: &str) -> Option<Vec<u8>> {
    let v = v.trim();
    if let Some(h) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        let h = h.as_bytes();
        // An odd number of digits has an implied leading zero.
        let mut out = Vec::with_capacity(h.len().div_ceil(2));
        let (first, rest) = if h.len() % 2 == 1 { h.split_at(1) } else { h.split_at(0) };
        if !first.is_empty() {
            out.push(hex_val(first[0])?);
        }
        for pair in rest.chunks(2) {
            out.push(hex_val(pair[0])? << 4 | hex_val(pair[1])?);
        }
        return (!out.is_empty()).then_some(out);
    }
    if let Some(b) = v.strip_prefix("0b").or_else(|| v.strip_prefix("0B")) {
        return base64_decode(b);
    }
    None
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    if s.is_empty() || s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut acc = 0u32;
        for &c in chunk {
            acc = acc << 6 | val(c)?;
        }
        acc <<= 6 * (4 - chunk.len() as u32);
        let bytes = acc.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// Compares in time that does not depend on where the inputs differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_values() {
        assert_eq!(decode_binary("0x00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(decode_binary("0XABC"), Some(vec![0x0a, 0xbc]));
        assert_eq!(decode_binary("0bAAEC/w=="), Some(vec![0, 1, 2, 255]));
        assert_eq!(decode_binary("0bAAEC/w"), Some(vec![0, 1, 2, 255]));
        assert_eq!(decode_binary("0x"), None);
        assert_eq!(decode_binary("0xzz"), None);
        assert_eq!(decode_binary("1234"), None);
        assert_eq!(encode_hex(&[0, 1, 0xab]), "0x0001ab");
        assert_eq!(decode_binary(&encode_hex(&[9; 16])), Some(vec![9; 16]));
    }

    #[test]
    fn response_matches_a_known_exchange() {
        // MD5(0x01 || "secret" || 16 bytes 0..15).
        let challenge: Vec<u8> = (0..16).collect();
        let mut input = vec![1u8];
        input.extend_from_slice(b"secret");
        input.extend_from_slice(&challenge);
        assert_eq!(response(1, b"secret", &challenge), crate::md5::md5(&input));
        assert!(same(&[1, 2], &[1, 2]));
        assert!(!same(&[1, 2], &[1, 3]));
        assert!(!same(&[1], &[1, 2]));
    }

    #[test]
    fn debug_hides_the_secret() {
        let c = ChapCredentials { user: "u".into(), secret: b"hunter2hunter2".to_vec() };
        assert!(!format!("{c:?}").contains("hunter2"));
    }
}
