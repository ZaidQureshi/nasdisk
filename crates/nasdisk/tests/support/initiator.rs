//! A minimal iSCSI initiator for end-to-end tests: one connection, one-way
//! CHAP, and READ(16), WRITE(16), SYNCHRONIZE CACHE, UNMAP and logout, one
//! command at a time.

use iscsi_target::{chap, text};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub const BLOCK: usize = 512;

fn put32(b: &mut [u8; 48], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes());
}

fn get32(b: &[u8; 48], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}

fn fail<T>(msg: impl Into<String>) -> io::Result<T> {
    Err(io::Error::other(msg.into()))
}

pub struct Pdu {
    pub bhs: [u8; 48],
    pub data: Vec<u8>,
}

impl Pdu {
    pub fn opcode(&self) -> u8 {
        self.bhs[0] & 0x3f
    }
}

pub struct Initiator {
    s: TcpStream,
    cmd_sn: u32,
    exp_stat_sn: u32,
    next_itt: u32,
    /// Largest data segment the target accepts.
    target_mrdsl: usize,
    /// Most data a command may carry as immediate data.
    immediate: usize,
}

impl Initiator {
    /// Connects and logs in to `iqn` with one-way CHAP.
    pub fn login(addr: SocketAddr, iqn: &str, user: &str, secret: &[u8]) -> io::Result<Initiator> {
        let s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        s.set_nodelay(true)?;
        let mut ini = Initiator { s, cmd_sn: 1, exp_stat_sn: 0, next_itt: 0, target_mrdsl: 8192, immediate: 0 };

        let first = [
            ("InitiatorName", "iqn.2026-12.test.nasdisk:e2e"),
            ("SessionType", "Normal"),
            ("TargetName", iqn),
            ("AuthMethod", "CHAP"),
        ];
        let (_, kv) = ini.login_step(0, &first)?;
        if kv.get("AuthMethod").map(String::as_str) != Some("CHAP") {
            return fail(format!("the target did not choose CHAP: {kv:?}"));
        }
        let (_, kv) = ini.login_step(0, &[("CHAP_A", "5")])?;
        let id: u8 = kv.get("CHAP_I").and_then(|v| v.parse().ok()).ok_or_else(|| io::Error::other("no CHAP_I"))?;
        let challenge =
            kv.get("CHAP_C").and_then(|c| chap::decode_binary(c)).ok_or_else(|| io::Error::other("no CHAP_C"))?;
        let answer = chap::encode_hex(&chap::response(id, secret, &challenge));
        // Transit from the security stage to the operational stage.
        let (r, _) = ini.login_step(0x80 | 1, &[("CHAP_N", user), ("CHAP_R", &answer)])?;
        if r.bhs[1] & 0x83 != 0x81 {
            return fail("the target did not move to the operational stage");
        }
        let ops = [
            ("HeaderDigest", "None"),
            ("DataDigest", "None"),
            ("ErrorRecoveryLevel", "0"),
            ("InitialR2T", "Yes"),
            ("ImmediateData", "Yes"),
            ("MaxRecvDataSegmentLength", "262144"),
            ("FirstBurstLength", "65536"),
            ("MaxBurstLength", "262144"),
            ("MaxOutstandingR2T", "1"),
        ];
        let (r, kv) = ini.login_step(0x80 | (1 << 2) | 3, &ops)?;
        if r.bhs[1] & 0x83 != 0x83 {
            return fail("the target did not move to the full feature phase");
        }
        let num = |k: &str| kv.get(k).and_then(|v| v.parse::<usize>().ok());
        ini.target_mrdsl = num("MaxRecvDataSegmentLength").unwrap_or(8192);
        let first_burst = num("FirstBurstLength").unwrap_or(65536);
        let immediate = kv.get("ImmediateData").map_or(true, |v| v == "Yes");
        ini.immediate = if immediate { first_burst.min(ini.target_mrdsl) } else { 0 };
        Ok(ini)
    }

    /// Sends one login request; returns the response and its keys. Fails
    /// on a login status other than success.
    fn login_step(&mut self, flags: u8, pairs: &[(&str, &str)]) -> io::Result<(Pdu, HashMap<String, String>)> {
        let mut b = [0u8; 48];
        b[0] = 0x43; // login request, immediate
        b[1] = flags;
        b[8..14].copy_from_slice(&[0x80, 0, 0, 0, 0, 9]); // ISID
        put32(&mut b, 16, 0x1000);
        put32(&mut b, 24, self.cmd_sn);
        put32(&mut b, 28, self.exp_stat_sn);
        self.send(&b, &text::encode(pairs))?;
        let r = self.recv()?;
        if r.opcode() != 0x23 {
            return fail(format!("expected a login response, got opcode {:#x}", r.opcode()));
        }
        if r.bhs[36] != 0 {
            return fail(format!("login failed: status {:#04x}{:02x}", r.bhs[36], r.bhs[37]));
        }
        let keys = text::parse(&r.data).into_iter().collect();
        Ok((r, keys))
    }

    fn send(&mut self, bhs: &[u8; 48], data: &[u8]) -> io::Result<()> {
        let mut b = *bhs;
        b[5..8].copy_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
        let pad = (4 - data.len() % 4) % 4;
        let mut out = Vec::with_capacity(48 + data.len() + pad);
        out.extend_from_slice(&b);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0u8; 3][..pad]);
        self.s.write_all(&out)
    }

    fn recv(&mut self) -> io::Result<Pdu> {
        loop {
            let mut bhs = [0u8; 48];
            self.s.read_exact(&mut bhs)?;
            let ahs = bhs[4] as usize * 4;
            let n = u32::from_be_bytes([0, bhs[5], bhs[6], bhs[7]]) as usize;
            let mut rest = vec![0u8; ahs + n + (4 - n % 4) % 4];
            self.s.read_exact(&mut rest)?;
            let data = rest[ahs..ahs + n].to_vec();
            let p = Pdu { bhs, data };
            let has_status = match p.opcode() {
                0x25 => p.bhs[1] & 0x01 != 0, // Data-In with status
                0x31 => false,                // R2T
                _ => true,
            };
            if has_status {
                self.exp_stat_sn = get32(&p.bhs, 24).wrapping_add(1);
            }
            if p.opcode() == 0x20 {
                // NOP-In: answer pings, skip the rest.
                let ttt = get32(&p.bhs, 20);
                if ttt != 0xffff_ffff {
                    let mut b = [0u8; 48];
                    b[0] = 0x40; // NOP-Out, immediate
                    b[1] = 0x80;
                    put32(&mut b, 16, 0xffff_ffff);
                    put32(&mut b, 20, ttt);
                    put32(&mut b, 24, self.cmd_sn);
                    put32(&mut b, 28, self.exp_stat_sn);
                    self.send(&b, &[])?;
                }
                continue;
            }
            return Ok(p);
        }
    }

    /// Runs one SCSI command. `out` is the data to write, `in_len` the
    /// bytes to read. Returns the data read.
    fn command(&mut self, cdb: &[u8], out: &[u8], in_len: usize) -> io::Result<Vec<u8>> {
        self.next_itt = self.next_itt.wrapping_add(1);
        let itt = self.next_itt;
        let mut b = [0u8; 48];
        b[0] = 0x01;
        b[1] = 0x80 | 0x01; // final, simple task attribute
        if !out.is_empty() {
            b[1] |= 0x20;
        }
        if in_len > 0 {
            b[1] |= 0x40;
        }
        put32(&mut b, 16, itt);
        put32(&mut b, 20, (out.len() + in_len) as u32);
        put32(&mut b, 24, self.cmd_sn);
        put32(&mut b, 28, self.exp_stat_sn);
        b[32..32 + cdb.len()].copy_from_slice(cdb);
        self.cmd_sn = self.cmd_sn.wrapping_add(1);
        let imm = out.len().min(self.immediate);
        self.send(&b, &out[..imm])?;

        let mut data = vec![0u8; in_len];
        let mut data_sn = 0u32;
        loop {
            let p = self.recv()?;
            if get32(&p.bhs, 16) != itt {
                return fail(format!("a PDU for task {:#x} arrived while waiting for {itt:#x}", get32(&p.bhs, 16)));
            }
            match p.opcode() {
                0x31 => {
                    // R2T: send the requested range in pieces the target takes.
                    let ttt = get32(&p.bhs, 20);
                    let off = get32(&p.bhs, 40) as usize;
                    let len = get32(&p.bhs, 44) as usize;
                    if off + len > out.len() {
                        return fail("R2T beyond the end of the data");
                    }
                    let mut at = off;
                    while at < off + len {
                        let n = (off + len - at).min(self.target_mrdsl);
                        let mut d = [0u8; 48];
                        d[0] = 0x05;
                        d[1] = if at + n == off + len { 0x80 } else { 0 };
                        put32(&mut d, 16, itt);
                        put32(&mut d, 20, ttt);
                        put32(&mut d, 28, self.exp_stat_sn);
                        put32(&mut d, 36, data_sn);
                        put32(&mut d, 40, at as u32);
                        self.send(&d, &out[at..at + n])?;
                        data_sn += 1;
                        at += n;
                    }
                    data_sn = 0;
                }
                0x25 => {
                    let off = get32(&p.bhs, 40) as usize;
                    if off + p.data.len() > data.len() {
                        return fail("Data-In beyond the buffer");
                    }
                    data[off..off + p.data.len()].copy_from_slice(&p.data);
                    if p.bhs[1] & 0x01 != 0 {
                        if p.bhs[3] != 0 {
                            return fail(format!("SCSI status {:#x}", p.bhs[3]));
                        }
                        return Ok(data);
                    }
                }
                0x21 => {
                    if p.bhs[2] != 0 || p.bhs[3] != 0 {
                        let sense = if p.data.len() > 2 { &p.data[2..] } else { &[][..] };
                        return fail(format!(
                            "command {:#04x} failed: response {}, status {:#x}, sense {:02x?}",
                            cdb[0], p.bhs[2], p.bhs[3], sense
                        ));
                    }
                    return Ok(data);
                }
                op => return fail(format!("unexpected opcode {op:#x}")),
            }
        }
    }

    pub fn read(&mut self, lba: u64, blocks: u32) -> io::Result<Vec<u8>> {
        let mut cdb = [0u8; 16];
        cdb[0] = 0x88;
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&blocks.to_be_bytes());
        self.command(&cdb, &[], blocks as usize * BLOCK)
    }

    pub fn write(&mut self, lba: u64, data: &[u8]) -> io::Result<()> {
        assert!(data.len() % BLOCK == 0 && !data.is_empty());
        let mut cdb = [0u8; 16];
        cdb[0] = 0x8a;
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&((data.len() / BLOCK) as u32).to_be_bytes());
        self.command(&cdb, data, 0).map(|_| ())
    }

    pub fn sync_cache(&mut self) -> io::Result<()> {
        self.command(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], &[], 0).map(|_| ())
    }

    pub fn unmap(&mut self, lba: u64, blocks: u32) -> io::Result<()> {
        let mut p = vec![0u8; 24];
        p[0..2].copy_from_slice(&22u16.to_be_bytes());
        p[2..4].copy_from_slice(&16u16.to_be_bytes());
        p[8..16].copy_from_slice(&lba.to_be_bytes());
        p[16..20].copy_from_slice(&blocks.to_be_bytes());
        let mut cdb = [0u8; 10];
        cdb[0] = 0x42;
        cdb[7..9].copy_from_slice(&(p.len() as u16).to_be_bytes());
        self.command(&cdb, &p, 0).map(|_| ())
    }

    /// Closes the session.
    pub fn logout(mut self) -> io::Result<()> {
        let mut b = [0u8; 48];
        b[0] = 0x46; // logout request, immediate
        b[1] = 0x80; // close the session
        put32(&mut b, 16, 0x7777);
        put32(&mut b, 24, self.cmd_sn);
        put32(&mut b, 28, self.exp_stat_sn);
        self.send(&b, &[])?;
        let r = self.recv()?;
        if r.opcode() != 0x26 || r.bhs[2] != 0 {
            return fail(format!("logout failed: opcode {:#x}, response {}", r.opcode(), r.bhs[2]));
        }
        Ok(())
    }
}
