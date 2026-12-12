//! Operational parameter negotiation (RFC 7143, sections 6 and 13).

/// What this target would like, before negotiation.
#[derive(Clone, Debug)]
pub struct Prefs {
    pub initial_r2t: bool,
    pub immediate_data: bool,
    pub max_burst_length: u32,
    pub first_burst_length: u32,
    pub max_outstanding_r2t: u32,
    pub default_time2wait: u32,
    pub default_time2retain: u32,
    /// Largest data segment this target accepts (declared to the initiator).
    pub max_recv_data_segment_length: u32,
    /// The most connections a session may have (MaxConnections). Above 1,
    /// an initiator may add connections to a session: each one serves the
    /// session's disk with the session's parameters (an experiment: the
    /// connections do not share a command window).
    pub max_connections: u32,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            initial_r2t: false,
            immediate_data: true,
            max_burst_length: 16 * 1024 * 1024 - 1024,
            first_burst_length: 256 * 1024,
            max_outstanding_r2t: 16,
            default_time2wait: 2,
            default_time2retain: 0,
            max_recv_data_segment_length: 256 * 1024,
            max_connections: 1,
        }
    }
}

/// The values in force for a session and connection.
#[derive(Clone, Debug)]
pub struct Params {
    pub initial_r2t: bool,
    pub immediate_data: bool,
    pub max_burst_length: u32,
    pub first_burst_length: u32,
    pub max_outstanding_r2t: u32,
    pub data_pdu_in_order: bool,
    pub data_sequence_in_order: bool,
    pub default_time2wait: u32,
    pub default_time2retain: u32,
    pub error_recovery_level: u32,
    pub max_connections: u32,
    /// Largest data segment the initiator accepts: the size limit for our
    /// Data-In and other PDUs.
    pub initiator_mrdsl: u32,
    /// Largest data segment we accept.
    pub target_mrdsl: u32,
}

impl Params {
    /// The defaults that apply to keys nobody mentions.
    pub fn rfc_defaults(target_mrdsl: u32) -> Self {
        Params {
            initial_r2t: true,
            immediate_data: true,
            max_burst_length: 262_144,
            first_burst_length: 65_536,
            max_outstanding_r2t: 1,
            data_pdu_in_order: true,
            data_sequence_in_order: true,
            default_time2wait: 2,
            default_time2retain: 20,
            error_recovery_level: 0,
            max_connections: 1,
            initiator_mrdsl: 8_192,
            target_mrdsl,
        }
    }

    /// Restores invariants after negotiation.
    pub fn finalize(&mut self) {
        if self.first_burst_length > self.max_burst_length {
            self.first_burst_length = self.max_burst_length;
        }
        self.max_outstanding_r2t = self.max_outstanding_r2t.max(1);
    }
}

fn yes_no(b: bool) -> String {
    if b { "Yes" } else { "No" }.to_string()
}

fn parse_num(v: &str) -> Option<u64> {
    let v = v.trim();
    if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        v.parse().ok()
    }
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim() {
        "Yes" => Some(true),
        "No" => Some(false),
        _ => None,
    }
}

/// Negotiates one operational key offered by the initiator. Returns the value
/// to send back, or `None` when the key needs no answer (a declaration).
pub fn negotiate(p: &mut Params, prefs: &Prefs, key: &str, val: &str) -> Option<String> {
    let num = |lo: u64, hi: u64| parse_num(val).filter(|n| (lo..=hi).contains(n));
    let reply = match key {
        "HeaderDigest" | "DataDigest" => {
            if val.split(',').any(|v| v.trim() == "None") {
                "None".into()
            } else {
                "Reject".into()
            }
        }
        "MaxConnections" => match num(1, 65535) {
            Some(n) => {
                p.max_connections = (n as u32).min(prefs.max_connections.max(1));
                p.max_connections.to_string()
            }
            None => "Reject".into(),
        },
        "InitialR2T" => match parse_bool(val) {
            Some(b) => {
                p.initial_r2t = b || prefs.initial_r2t;
                yes_no(p.initial_r2t)
            }
            None => "Reject".into(),
        },
        "ImmediateData" => match parse_bool(val) {
            Some(b) => {
                p.immediate_data = b && prefs.immediate_data;
                yes_no(p.immediate_data)
            }
            None => "Reject".into(),
        },
        "MaxBurstLength" => match num(512, 16_777_215) {
            Some(n) => {
                p.max_burst_length = (n as u32).min(prefs.max_burst_length);
                p.max_burst_length.to_string()
            }
            None => "Reject".into(),
        },
        "FirstBurstLength" => match num(512, 16_777_215) {
            Some(n) => {
                p.first_burst_length = (n as u32).min(prefs.first_burst_length);
                p.first_burst_length.to_string()
            }
            None => "Reject".into(),
        },
        "MaxOutstandingR2T" => match num(1, 65535) {
            Some(n) => {
                p.max_outstanding_r2t = (n as u32).min(prefs.max_outstanding_r2t);
                p.max_outstanding_r2t.to_string()
            }
            None => "Reject".into(),
        },
        "DataPDUInOrder" => match parse_bool(val) {
            Some(b) => {
                p.data_pdu_in_order = b;
                yes_no(b)
            }
            None => "Reject".into(),
        },
        "DataSequenceInOrder" => match parse_bool(val) {
            Some(b) => {
                p.data_sequence_in_order = b;
                yes_no(b)
            }
            None => "Reject".into(),
        },
        "DefaultTime2Wait" => match num(0, 3600) {
            Some(n) => {
                p.default_time2wait = (n as u32).max(prefs.default_time2wait);
                p.default_time2wait.to_string()
            }
            None => "Reject".into(),
        },
        "DefaultTime2Retain" => match num(0, 3600) {
            Some(n) => {
                p.default_time2retain = (n as u32).min(prefs.default_time2retain);
                p.default_time2retain.to_string()
            }
            None => "Reject".into(),
        },
        "ErrorRecoveryLevel" => match num(0, 2) {
            Some(_) => {
                p.error_recovery_level = 0;
                "0".into()
            }
            None => "Reject".into(),
        },
        // Markers were removed in RFC 7143; answer as RFC 3720 targets did.
        "IFMarker" | "OFMarker" => "No".into(),
        "IFMarkInt" | "OFMarkInt" => "Irrelevant".into(),
        "MaxRecvDataSegmentLength" => {
            if let Some(n) = parse_num(val) {
                p.initiator_mrdsl = n.clamp(512, 16_777_215) as u32;
            }
            return None;
        }
        _ => "NotUnderstood".into(),
    };
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_like_offer() {
        let prefs = Prefs::default();
        let mut p = Params::rfc_defaults(prefs.max_recv_data_segment_length);
        let offer = [
            ("HeaderDigest", "None"),
            ("DataDigest", "None"),
            ("ErrorRecoveryLevel", "2"),
            ("InitialR2T", "No"),
            ("ImmediateData", "Yes"),
            ("MaxBurstLength", "262144"),
            ("FirstBurstLength", "65536"),
            ("MaxOutstandingR2T", "1"),
            ("MaxConnections", "1"),
            ("DataPDUInOrder", "Yes"),
            ("DataSequenceInOrder", "Yes"),
            ("DefaultTime2Wait", "2"),
            ("DefaultTime2Retain", "20"),
            ("IFMarker", "No"),
            ("OFMarker", "No"),
            ("MaxRecvDataSegmentLength", "262144"),
            ("X-com.example:Foo", "1"),
        ];
        let replies: Vec<_> =
            offer.iter().filter_map(|(k, v)| negotiate(&mut p, &prefs, k, v).map(|r| (*k, r))).collect();
        p.finalize();
        assert!(replies.contains(&("ErrorRecoveryLevel", "0".to_string())));
        assert!(replies.contains(&("InitialR2T", "No".to_string())));
        assert!(replies.contains(&("X-com.example:Foo", "NotUnderstood".to_string())));
        assert!(!replies.iter().any(|(k, _)| *k == "MaxRecvDataSegmentLength"));
        assert_eq!(p.max_burst_length, 262_144);
        assert_eq!(p.first_burst_length, 65_536);
        assert_eq!(p.initiator_mrdsl, 262_144);
        assert_eq!(p.default_time2retain, 0);
        assert!(!p.initial_r2t);
    }

    #[test]
    fn max_connections_is_the_smaller_of_the_two() {
        let mut prefs = Prefs::default();
        let mut p = Params::rfc_defaults(8192);
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "4").unwrap(), "1");
        assert_eq!(p.max_connections, 1);
        prefs.max_connections = 4;
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "8").unwrap(), "4");
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "2").unwrap(), "2");
        assert_eq!(p.max_connections, 2);
        assert_eq!(negotiate(&mut p, &prefs, "MaxConnections", "0").unwrap(), "Reject");
    }

    #[test]
    fn digests_need_none() {
        let prefs = Prefs::default();
        let mut p = Params::rfc_defaults(8192);
        assert_eq!(negotiate(&mut p, &prefs, "HeaderDigest", "CRC32C,None").unwrap(), "None");
        assert_eq!(negotiate(&mut p, &prefs, "DataDigest", "CRC32C").unwrap(), "Reject");
    }
}
