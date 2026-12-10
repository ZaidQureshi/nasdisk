//! iSCSI text key=value lists (RFC 7143, section 6): UTF-8 pairs, each
//! terminated by a NUL byte.

/// Parses a text data segment. Pairs without `=` are ignored.
pub fn parse(data: &[u8]) -> Vec<(String, String)> {
    data.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|kv| {
            let s = String::from_utf8_lossy(kv);
            let (k, v) = s.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Encodes pairs as a text data segment.
pub fn encode<K: AsRef<str>, V: AsRef<str>>(pairs: &[(K, V)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in pairs {
        out.extend_from_slice(k.as_ref().as_bytes());
        out.push(b'=');
        out.extend_from_slice(v.as_ref().as_bytes());
        out.push(0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let pairs = vec![
            ("InitiatorName".to_string(), "iqn.1991-05.com.microsoft:beast".to_string()),
            ("SessionType".to_string(), "Normal".to_string()),
        ];
        let enc = encode(&pairs);
        assert_eq!(parse(&enc), pairs);
    }

    #[test]
    fn tolerates_garbage() {
        let parsed = parse(b"A=1\0junk\0\0B=x=y\0");
        assert_eq!(parsed, vec![("A".into(), "1".into()), ("B".into(), "x=y".into())]);
    }
}
