//! End-to-end protocol tests: a tiny initiator talks to the target over a
//! real TCP connection on 127.0.0.1.

use iscsi_target::chap::{self, ChapCredentials};
use iscsi_target::{text, BlockDevice, Target, TargetConfig};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const IQN: &str = "iqn.2026-12.test.nasdisk:protocol";
const BS: usize = 512;

struct MemDisk(Mutex<Vec<u8>>);

impl BlockDevice for MemDisk {
    fn block_size(&self) -> u32 {
        BS as u32
    }
    fn num_blocks(&self) -> u64 {
        (self.0.lock().unwrap().len() / BS) as u64
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        let d = self.0.lock().unwrap();
        let off = lba as usize * BS;
        buf.copy_from_slice(&d[off..off + buf.len()]);
        Ok(())
    }
    fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> io::Result<()> {
        let mut d = self.0.lock().unwrap();
        let off = lba as usize * BS;
        d[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        let mut d = self.0.lock().unwrap();
        let off = lba as usize * BS;
        d[off..off + blocks as usize * BS].fill(0);
        Ok(())
    }
}

/// Starts a target whose media commands run on `workers` threads (0: on
/// the connection's own thread).
fn start_target(workers: usize) -> SocketAddr {
    start_target_with(|cfg| cfg.workers = workers)
}

fn start_target_with(setup: impl FnOnce(&mut TargetConfig)) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = TargetConfig::new(IQN, "TESTSERIAL0001");
    setup(&mut cfg);
    let target = Target::new(cfg, Arc::new(MemDisk(Mutex::new(vec![0; 8 << 20]))));
    std::thread::spawn(move || iscsi_target::serve(listener, target));
    addr
}

/// A disk whose reads wait while they are held, as reads wait for a NAS
/// that does not answer, and whose writes wait while those are held, as
/// writes wait for room in a full write log.
struct HeldDisk {
    mem: MemDisk,
    /// (reads held, writes held)
    held: Mutex<(bool, bool)>,
    released: Condvar,
    waiting: AtomicUsize,
    writes_waiting: AtomicUsize,
}

impl HeldDisk {
    fn new() -> Arc<HeldDisk> {
        Arc::new(HeldDisk {
            mem: MemDisk(Mutex::new(vec![0; 1 << 20])),
            held: Mutex::new((false, false)),
            released: Condvar::new(),
            waiting: AtomicUsize::new(0),
            writes_waiting: AtomicUsize::new(0),
        })
    }

    fn hold(&self, on: bool) {
        self.held.lock().unwrap().0 = on;
        self.released.notify_all();
    }

    fn hold_writes(&self, on: bool) {
        self.held.lock().unwrap().1 = on;
        self.released.notify_all();
    }

    /// Waits until `n` reads are held.
    fn wait_held(&self, n: usize) {
        Self::wait_for(&self.waiting, n, "the reads never reached the disk");
    }

    /// Waits until `n` writes are held.
    fn wait_writes_held(&self, n: usize) {
        Self::wait_for(&self.writes_waiting, n, "the writes never reached the disk");
    }

    fn wait_for(count: &AtomicUsize, n: usize, what: &str) {
        let t0 = Instant::now();
        while count.load(Ordering::SeqCst) < n {
            assert!(t0.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Waits while `held` picks a set flag.
    fn wait_released(&self, held: impl Fn(&(bool, bool)) -> bool, count: &AtomicUsize) {
        let mut h = self.held.lock().unwrap();
        count.fetch_add(1, Ordering::SeqCst);
        while held(&h) {
            h = self.released.wait(h).unwrap();
        }
        count.fetch_sub(1, Ordering::SeqCst);
    }
}

impl BlockDevice for HeldDisk {
    fn block_size(&self) -> u32 {
        self.mem.block_size()
    }
    fn num_blocks(&self) -> u64 {
        self.mem.num_blocks()
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.wait_released(|h| h.0, &self.waiting);
        self.mem.read(lba, buf)
    }
    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()> {
        self.wait_released(|h| h.1, &self.writes_waiting);
        self.mem.write(lba, buf, fua)
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        self.mem.unmap(lba, blocks)
    }
}

/// A disk whose reads each wait until their first block is let go, so that
/// a test can finish them in any order.
struct GateDisk {
    mem: MemDisk,
    open: Mutex<std::collections::HashSet<u64>>,
    opened: Condvar,
    waiting: AtomicUsize,
}

impl GateDisk {
    fn new() -> Arc<GateDisk> {
        Arc::new(GateDisk {
            mem: MemDisk(Mutex::new(vec![0; 1 << 20])),
            open: Mutex::new(Default::default()),
            opened: Condvar::new(),
            waiting: AtomicUsize::new(0),
        })
    }

    /// Lets the reads that start at `lba` finish.
    fn open(&self, lba: u64) {
        self.open.lock().unwrap().insert(lba);
        self.opened.notify_all();
    }

    /// Waits until `n` reads wait.
    fn wait_waiting(&self, n: usize) {
        HeldDisk::wait_for(&self.waiting, n, "the reads never reached the disk");
    }
}

impl BlockDevice for GateDisk {
    fn block_size(&self) -> u32 {
        self.mem.block_size()
    }
    fn num_blocks(&self) -> u64 {
        self.mem.num_blocks()
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut open = self.open.lock().unwrap();
        self.waiting.fetch_add(1, Ordering::SeqCst);
        while !open.contains(&lba) {
            open = self.opened.wait(open).unwrap();
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        drop(open);
        self.mem.read(lba, buf)
    }
    fn write(&self, lba: u64, buf: &[u8], fua: bool) -> io::Result<()> {
        self.mem.write(lba, buf, fua)
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        self.mem.unmap(lba, blocks)
    }
}

/// A target on `dev` with 8 workers and `setup`'s changes; returns it
/// with a logged-in initiator.
fn gated_target(dev: Arc<GateDisk>, setup: impl FnOnce(&mut TargetConfig)) -> (Arc<Target>, Initiator) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = TargetConfig::new(IQN, "TESTSERIAL0001");
    cfg.workers = 8;
    setup(&mut cfg);
    let target = Target::new(cfg, dev);
    let served = target.clone();
    std::thread::spawn(move || iscsi_target::serve(listener, served));
    let ini = Initiator::login(addr, &[]);
    // A missing response fails the test instead of hanging it.
    ini.s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    (target, ini)
}

/// Sends a READ(10) of one block at `lba`; returns its ITT.
fn send_read1(ini: &mut Initiator, lba: u32) -> u32 {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x28;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[8] = 1;
    ini.command(&cdb, 0x80 | 0x40, BS as u32, &[])
}

/// Receives `n` PDUs; returns their (opcode, ITT).
fn recv_n(ini: &mut Initiator, n: usize) -> Vec<(u8, u32)> {
    (0..n)
        .map(|_| {
            let p = ini.recv().unwrap();
            (p.opcode(), p.itt())
        })
        .collect()
}

/// Polls the target's wire statistics since `before` until `done` holds.
fn wire_since(
    target: &Target,
    before: &iscsi_target::wire::WireStats,
    done: impl Fn(&iscsi_target::wire::WireStats) -> bool,
) -> iscsi_target::wire::WireStats {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = target.wire_stats().since(before);
        if done(&d) || Instant::now() > deadline {
            return d;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn start_target_on(dev: Arc<dyn BlockDevice>) -> SocketAddr {
    start_target_on_with(dev, |_| {})
}

fn start_target_on_with(dev: Arc<dyn BlockDevice>, setup: impl FnOnce(&mut TargetConfig)) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = TargetConfig::new(IQN, "TESTSERIAL0001");
    cfg.workers = 8;
    setup(&mut cfg);
    let target = Target::new(cfg, dev);
    std::thread::spawn(move || iscsi_target::serve(listener, target));
    addr
}

const CHAP_USER: &str = "iqn.2026-12.test.nasdisk:initiator";
const CHAP_SECRET: &[u8] = b"0123456789abcdef";

fn start_chap_target() -> SocketAddr {
    start_target_with(|cfg| {
        cfg.chap = Some(ChapCredentials { user: CHAP_USER.into(), secret: CHAP_SECRET.to_vec() });
    })
}

struct Pdu {
    bhs: [u8; 48],
    data: Vec<u8>,
}

impl Pdu {
    fn opcode(&self) -> u8 {
        self.bhs[0] & 0x3f
    }
    fn u32_at(&self, i: usize) -> u32 {
        u32::from_be_bytes(self.bhs[i..i + 4].try_into().unwrap())
    }
    fn itt(&self) -> u32 {
        self.u32_at(16)
    }
}

fn put32(b: &mut [u8; 48], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes());
}

struct Initiator {
    s: TcpStream,
    cmd_sn: u32,
    exp_stat_sn: u32,
    next_itt: u32,
}

/// A login request PDU's header: `flags` holds T, C, CSG and NSG.
fn login_bhs(flags: u8, cmd_sn: u32, exp_stat_sn: u32) -> [u8; 48] {
    let mut b = [0u8; 48];
    b[0] = 0x43; // login request, immediate
    b[1] = flags;
    b[8..14].copy_from_slice(&[0x80, 0, 0, 0, 0, 2]); // ISID
    put32(&mut b, 16, 0xdef);
    put32(&mut b, 24, cmd_sn);
    put32(&mut b, 28, exp_stat_sn);
    b
}

fn keys(pairs: &[(&str, &str)]) -> Vec<u8> {
    text::encode(pairs)
}

impl Initiator {
    fn connect(addr: SocketAddr) -> Initiator {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        Initiator { s, cmd_sn: 7, exp_stat_sn: 0, next_itt: 1 }
    }

    /// Sends one login request and returns the response with its keys.
    fn login_step(&mut self, flags: u8, pairs: &[(&str, &str)]) -> (Pdu, HashMap<String, String>) {
        let b = login_bhs(flags, self.cmd_sn, self.exp_stat_sn);
        self.send(&b, &keys(pairs));
        let r = self.recv().unwrap();
        assert_eq!(r.opcode(), 0x23, "login response");
        self.exp_stat_sn = r.u32_at(24).wrapping_add(1);
        let kv = text::parse(&r.data).into_iter().collect();
        (r, kv)
    }

    /// Logs in with one-way CHAP: security stage, then operational stage.
    /// Returns the login status (class, detail) of the step that ended it.
    fn chap_login(addr: SocketAddr, user: &str, secret: &[u8], extra_step3: &[(&str, &str)]) -> (Initiator, (u8, u8)) {
        let mut ini = Initiator::connect(addr);
        let base = [
            ("InitiatorName", "iqn.2026-12.test.nasdisk:initiator"),
            ("SessionType", "Normal"),
            ("TargetName", IQN),
            ("AuthMethod", "CHAP,None"),
        ];
        // Ask to move on at once; the target must hold us in the security
        // stage until CHAP is done.
        let (r, kv) = ini.login_step(0x80 | 1, &base);
        if r.bhs[36] != 0 {
            return (ini, (r.bhs[36], r.bhs[37]));
        }
        assert_eq!(kv.get("AuthMethod").map(String::as_str), Some("CHAP"));
        assert_eq!(r.bhs[1] & 0x80, 0, "no transit before authentication");
        let (r, kv) = ini.login_step(0, &[("CHAP_A", "5")]);
        assert_eq!(r.bhs[36], 0);
        assert_eq!(kv.get("CHAP_A").map(String::as_str), Some("5"));
        let id: u8 = kv["CHAP_I"].parse().unwrap();
        let challenge = chap::decode_binary(&kv["CHAP_C"]).unwrap();
        assert_eq!(challenge.len(), 16);
        let answer = chap::encode_hex(&chap::response(id, secret, &challenge));
        let mut step3 = vec![("CHAP_N", user), ("CHAP_R", answer.as_str())];
        step3.extend_from_slice(extra_step3);
        let (r, _) = ini.login_step(0x80 | 1, &step3);
        if r.bhs[36] != 0 {
            return (ini, (r.bhs[36], r.bhs[37]));
        }
        assert_eq!(r.bhs[1] & 0x83, 0x81, "transit to the operational stage");
        let (r, _) = ini.login_step(
            0x80 | (1 << 2) | 3,
            &[("HeaderDigest", "None"), ("DataDigest", "None"), ("MaxRecvDataSegmentLength", "65536")],
        );
        if r.bhs[36] == 0 {
            assert_eq!(r.bhs[1] & 0x83, 0x83, "transit to the full feature phase");
        }
        (ini, (r.bhs[36], r.bhs[37]))
    }

    /// Logs in straight to the full feature phase with the given extra keys.
    fn login(addr: SocketAddr, keys: &[(&str, &str)]) -> Initiator {
        let (ini, r, _) = Initiator::login_conn(addr, keys, 0, 0, 7);
        assert_eq!(r.bhs[36], 0, "login status class (detail {})", r.bhs[37]);
        assert_eq!(r.bhs[1] & 0x83, 0x83, "transit to the full feature phase");
        ini
    }

    /// Sends a one-step login to the full feature phase, with the given
    /// extra keys, for connection `cid` of session `tsih` (0: a new
    /// session), numbering commands from `cmd_sn`. Returns the connection
    /// and the response with its keys, whatever its status.
    fn login_conn(
        addr: SocketAddr,
        keys: &[(&str, &str)],
        tsih: u16,
        cid: u16,
        cmd_sn: u32,
    ) -> (Initiator, Pdu, HashMap<String, String>) {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ini = Initiator { s, cmd_sn, exp_stat_sn: 0, next_itt: 1 };
        let mut text = Vec::new();
        let base = [
            ("InitiatorName", "iqn.2026-12.test.nasdisk:initiator"),
            ("SessionType", "Normal"),
            ("TargetName", IQN),
            ("HeaderDigest", "None"),
            ("DataDigest", "None"),
            ("ErrorRecoveryLevel", "0"),
            ("MaxRecvDataSegmentLength", "65536"),
        ];
        // A key in `keys` replaces the same key in `base`.
        let base = base.iter().filter(|(k, _)| !keys.iter().any(|(o, _)| o == k));
        for (k, v) in base.chain(keys.iter()) {
            text.extend_from_slice(format!("{}={}\0", k, v).as_bytes());
        }
        let mut b = [0u8; 48];
        b[0] = 0x43; // login request, immediate
        b[1] = 0x80 | (1 << 2) | 3; // transit, operational stage -> full feature phase
        b[8..14].copy_from_slice(&[0x80, 0, 0, 0, 0, 1]); // ISID
        b[14..16].copy_from_slice(&tsih.to_be_bytes());
        put32(&mut b, 16, 0xabc);
        b[20..22].copy_from_slice(&cid.to_be_bytes());
        put32(&mut b, 24, ini.cmd_sn);
        ini.send(&b, &text);
        let r = ini.recv().unwrap();
        assert_eq!(r.opcode(), 0x23, "login response");
        ini.exp_stat_sn = r.u32_at(24).wrapping_add(1);
        let kv = text::parse(&r.data).into_iter().collect();
        (ini, r, kv)
    }

    fn send(&mut self, bhs: &[u8; 48], data: &[u8]) {
        let mut b = *bhs;
        let n = data.len() as u32;
        b[5..8].copy_from_slice(&n.to_be_bytes()[1..]);
        let pad = (4 - data.len() % 4) % 4;
        self.s.write_all(&b).unwrap();
        self.s.write_all(data).unwrap();
        self.s.write_all(&[0u8; 3][..pad]).unwrap();
    }

    fn recv(&mut self) -> io::Result<Pdu> {
        let mut bhs = [0u8; 48];
        self.s.read_exact(&mut bhs)?;
        let n = u32::from_be_bytes([0, bhs[5], bhs[6], bhs[7]]) as usize;
        let mut data = vec![0u8; n + (4 - n % 4) % 4];
        self.s.read_exact(&mut data)?;
        data.truncate(n);
        let p = Pdu { bhs, data };
        // Track StatSN from PDUs that carry status. A target's ping (a
        // NOP-In with the reserved ITT) carries the next StatSN without
        // using it up.
        let has_status = match p.opcode() {
            0x25 => p.bhs[1] & 0x01 != 0,
            0x31 => false,
            0x20 => p.itt() != 0xffff_ffff,
            _ => true,
        };
        if has_status {
            self.exp_stat_sn = p.u32_at(24).wrapping_add(1);
        }
        Ok(p)
    }

    fn itt(&mut self) -> u32 {
        self.next_itt += 1;
        self.next_itt
    }

    /// Sends a SCSI command and returns its ITT. Consumes a CmdSN.
    fn command(&mut self, cdb: &[u8], flags: u8, edtl: u32, imm: &[u8]) -> u32 {
        let itt = self.itt();
        let mut b = [0u8; 48];
        b[0] = 0x01;
        b[1] = flags | 0x01; // simple task attribute
        put32(&mut b, 16, itt);
        put32(&mut b, 20, edtl);
        put32(&mut b, 24, self.cmd_sn);
        put32(&mut b, 28, self.exp_stat_sn);
        b[32..32 + cdb.len()].copy_from_slice(cdb);
        self.cmd_sn = self.cmd_sn.wrapping_add(1);
        self.send(&b, imm);
        itt
    }

    fn data_out(&mut self, itt: u32, ttt: u32, data_sn: u32, offset: u32, data: &[u8], fin: bool) {
        let mut b = [0u8; 48];
        b[0] = 0x05;
        b[1] = if fin { 0x80 } else { 0 };
        put32(&mut b, 16, itt);
        put32(&mut b, 20, ttt);
        put32(&mut b, 28, self.exp_stat_sn);
        put32(&mut b, 36, data_sn);
        put32(&mut b, 40, offset);
        self.send(&b, data);
    }

    /// Sends task management function `function` (for `rtt`, if it names
    /// a task) as an immediate request; returns its ITT.
    fn send_tmf(&mut self, function: u8, rtt: u32, ref_cmd_sn: u32) -> u32 {
        let itt = self.itt();
        let mut b = [0u8; 48];
        b[0] = 0x42;
        b[1] = 0x80 | function;
        put32(&mut b, 16, itt);
        put32(&mut b, 20, rtt);
        put32(&mut b, 24, self.cmd_sn);
        put32(&mut b, 28, self.exp_stat_sn);
        put32(&mut b, 32, ref_cmd_sn);
        self.send(&b, &[]);
        itt
    }

    /// Waits for the task management response of `itt`; returns its
    /// response code.
    fn tmf_response(&mut self, itt: u32) -> u8 {
        let r = self.recv().unwrap();
        assert_eq!(r.opcode(), 0x22, "task management response");
        assert_eq!(r.itt(), itt);
        r.bhs[2]
    }

    /// Sends a logout request (immediate) with `reason` for connection
    /// `cid`; returns the logout response's code.
    fn logout(&mut self, reason: u8, cid: u16) -> u8 {
        let itt = self.itt();
        let mut b = [0u8; 48];
        b[0] = 0x40 | 0x06;
        b[1] = 0x80 | reason;
        put32(&mut b, 16, itt);
        b[20..22].copy_from_slice(&cid.to_be_bytes());
        put32(&mut b, 24, self.cmd_sn);
        put32(&mut b, 28, self.exp_stat_sn);
        self.send(&b, &[]);
        let r = self.recv().unwrap();
        assert_eq!(r.opcode(), 0x26, "logout response");
        assert_eq!(r.itt(), itt);
        r.bhs[2]
    }

    /// Waits for the target to close the connection, failing on any PDU.
    fn assert_closed(&mut self) {
        match self.recv() {
            Err(e) => assert!(
                matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ),
                "expected the target to close the connection: {e:?}"
            ),
            Ok(p) => panic!("expected the target to close the connection, got opcode {:#04x}", p.opcode()),
        }
    }

    /// Asserts that nothing arrives for a while.
    fn assert_quiet(&mut self) {
        self.s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let e = self.recv().err().expect("nothing should arrive");
        assert!(matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut), "{:?}", e);
        self.s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    }

    /// ABORT TASK for `rtt`, sent as an immediate request.
    fn abort_task(&mut self, rtt: u32, ref_cmd_sn: u32) -> u8 {
        let itt = self.send_tmf(1, rtt, ref_cmd_sn);
        self.tmf_response(itt)
    }

    /// Waits for the SCSI Response of `itt`; returns (status, sense data).
    fn response(&mut self, itt: u32) -> (u8, Vec<u8>) {
        let r = self.recv().unwrap();
        assert_eq!(r.opcode(), 0x21, "SCSI response");
        assert_eq!(r.itt(), itt);
        let sense = if r.data.len() > 2 { r.data[2..].to_vec() } else { Vec::new() };
        (r.bhs[3], sense)
    }

    fn test_unit_ready(&mut self) -> u8 {
        let itt = self.command(&[0x00, 0, 0, 0, 0, 0], 0x80, 0, &[]);
        self.response(itt).0
    }

    fn read10(&mut self, lba: u32, blocks: u16) -> Vec<u8> {
        let mut cdb = [0u8; 10];
        cdb[0] = 0x28;
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
        let len = blocks as usize * BS;
        let itt = self.command(&cdb, 0x80 | 0x40, len as u32, &[]);
        let mut out = vec![0u8; len];
        loop {
            let p = self.recv().unwrap();
            assert_eq!(p.opcode(), 0x25, "Data-In");
            assert_eq!(p.itt(), itt);
            let off = p.u32_at(40) as usize;
            out[off..off + p.data.len()].copy_from_slice(&p.data);
            if p.bhs[1] & 0x01 != 0 {
                assert_eq!(p.bhs[3], 0, "read status");
                return out;
            }
        }
    }
}

fn write10_cdb(lba: u32, blocks: u16) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = 0x2a;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
    cdb
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

#[test]
fn write_with_immediate_data_then_read_back() {
    for workers in [0usize, 8] {
        let addr = start_target(workers);
        let mut ini = Initiator::login(addr, &[("InitialR2T", "No"), ("ImmediateData", "Yes")]);
        let data = pattern(8 * BS, 3);
        let itt = ini.command(&write10_cdb(10, 8), 0x80 | 0x20, data.len() as u32, &data);
        assert_eq!(ini.response(itt).0, 0);
        assert_eq!(ini.read10(10, 8), data);
    }
}

fn tsih_of(r: &Pdu) -> u16 {
    u16::from_be_bytes([r.bhs[14], r.bhs[15]])
}

/// A session of `n` connections (CIDs 0, 1, ...) on a target that allows
/// `max` per session. The added connections number their tasks apart from
/// the first one's; the caller keeps their CmdSNs in step.
fn mcs_session(addr: SocketAddr, n: usize, keys: &[(&str, &str)]) -> (u16, Vec<Initiator>) {
    let mut first_keys = vec![("MaxConnections", "8")];
    first_keys.extend_from_slice(keys);
    let (first, r, _) = Initiator::login_conn(addr, &first_keys, 0, 0, 7);
    assert_eq!(r.bhs[36], 0, "the session's login (detail {})", r.bhs[37]);
    let tsih = tsih_of(&r);
    let mut conns = vec![first];
    for cid in 1..n {
        let cmd_sn = conns[0].cmd_sn;
        let (mut c, r, _) = Initiator::login_conn(addr, keys, tsih, cid as u16, cmd_sn);
        assert_eq!((r.bhs[36], r.bhs[37]), (0, 0), "connection {cid}'s login");
        assert_eq!(tsih_of(&r), tsih);
        c.next_itt = 1000 * cid as u32;
        conns.push(c);
    }
    (tsih, conns)
}

#[test]
fn added_connections_join_the_session_up_to_max_connections() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (mut first, r, kv) = Initiator::login_conn(addr, &[("MaxConnections", "4")], 0, 0, 7);
    assert_eq!(r.bhs[36], 0);
    assert_eq!(kv.get("MaxConnections").map(String::as_str), Some("2"));
    let tsih = tsih_of(&r);
    assert_ne!(tsih, 0);
    let data = pattern(4 * BS, 9);
    let itt = first.command(&write10_cdb(8, 4), 0x80 | 0x20, data.len() as u32, &data);
    assert_eq!(first.response(itt).0, 0);

    // An added connection numbers its commands on from the session's CmdSN
    // and serves the same disk.
    let (mut second, r, _) = Initiator::login_conn(addr, &[], tsih, 1, first.cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (0, 0), "the added connection's login");
    assert_eq!(r.bhs[1] & 0x83, 0x83);
    assert_eq!(tsih_of(&r), tsih);
    assert_eq!(r.u32_at(28), first.cmd_sn, "the session's ExpCmdSN");
    second.next_itt = 1000;
    assert_eq!(second.read10(8, 4), data);
    first.cmd_sn = second.cmd_sn;
    assert_eq!(first.read10(8, 4), data);

    // A third connection is one too many.
    let (_, r, _) = Initiator::login_conn(addr, &[], tsih, 2, first.cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 6), "too many connections");

    // A connection that logs out frees its place; the session goes on.
    second.cmd_sn = first.cmd_sn;
    assert_eq!(second.logout(1, 1), 0);
    second.assert_closed();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut third = loop {
        let (c, r, _) = Initiator::login_conn(addr, &[], tsih, 3, first.cmd_sn);
        if r.bhs[36] == 0 {
            break c;
        }
        assert_eq!((r.bhs[36], r.bhs[37]), (2, 6));
        assert!(Instant::now() < deadline, "the logged out connection still counts");
        std::thread::sleep(Duration::from_millis(20));
    };
    third.next_itt = 2000;
    assert_eq!(third.test_unit_ready(), 0);
    first.cmd_sn = third.cmd_sn;
    assert_eq!(first.test_unit_ready(), 0);
}

#[test]
fn commands_on_several_connections_share_one_command_window() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (_, mut c) = mcs_session(addr, 2, &[]);
    let n = c[0].cmd_sn;
    let tur = [0x00, 0, 0, 0, 0, 0];
    let itt = c[0].command(&tur, 0x80, 0, &[]);
    let r = c[0].recv().unwrap();
    assert_eq!((r.itt(), r.u32_at(28)), (itt, n + 1), "ExpCmdSN");
    // CmdSN n + 2 overtakes n + 1, which is still on its way on the other
    // connection: ExpCmdSN waits for it.
    c[1].cmd_sn = n + 2;
    let itt = c[1].command(&tur, 0x80, 0, &[]);
    let r = c[1].recv().unwrap();
    assert_eq!((r.itt(), r.bhs[3], r.u32_at(28)), (itt, 0, n + 1));
    c[0].cmd_sn = n + 1;
    let itt = c[0].command(&tur, 0x80, 0, &[]);
    let r = c[0].recv().unwrap();
    assert_eq!((r.itt(), r.u32_at(28)), (itt, n + 3), "past the gap and the command that filled it");
    // A CmdSN the session has seen, on either connection, is a duplicate.
    for conn in c.iter_mut() {
        conn.cmd_sn = n + 2;
        conn.command(&tur, 0x80, 0, &[]);
        conn.assert_quiet();
    }
    c[1].cmd_sn = n + 3;
    assert_eq!(c[1].test_unit_ready(), 0);
}

#[test]
fn task_management_reaches_the_other_connections() {
    let disk = HeldDisk::new();
    let addr = start_target_on_with(disk.clone(), |cfg| cfg.prefs.max_connections = 2);
    let (_, mut c) = mcs_session(addr, 2, &[("InitialR2T", "Yes"), ("ImmediateData", "No")]);
    let read_cdb = [0x28, 0, 0, 0, 0, 0, 0, 0, 8, 0];
    let len = (8 * BS) as u32;

    // LOGICAL UNIT RESET on one connection while a read of the other waits
    // for the disk: answered once the read has ended, which gets no
    // response.
    disk.hold(true);
    c[1].command(&read_cdb, 0x80 | 0x40, len, &[]);
    disk.wait_held(1);
    c[0].cmd_sn = c[1].cmd_sn;
    let tmf = c[0].send_tmf(5, 0, 0);
    assert_eq!(c[0].test_unit_ready(), 0, "the connection reads on meanwhile");
    disk.hold(false);
    assert_eq!(c[0].tmf_response(tmf), 0);
    c[1].cmd_sn = c[0].cmd_sn;
    assert_eq!(c[1].test_unit_ready(), 0, "no response for the aborted read");

    // ABORT TASK for a write of the other connection that waits for its
    // data: done at once; the data that comes later is dropped.
    let write_sn = c[1].cmd_sn;
    let write = c[1].command(&write10_cdb(30, 8), 0x80 | 0x20, len, &[]);
    let r2t = c[1].recv().unwrap();
    assert_eq!(r2t.opcode(), 0x31);
    c[0].cmd_sn = c[1].cmd_sn;
    assert_eq!(c[0].abort_task(write, write_sn), 0);
    c[1].data_out(write, r2t.u32_at(20), 0, 0, &pattern(8 * BS, 1), true);
    assert_eq!(c[1].test_unit_ready(), 0);
    c[0].cmd_sn = c[1].cmd_sn;
    assert_eq!(c[0].read10(30, 8), vec![0u8; 8 * BS], "nothing written");

    // ABORT TASK for a command still on its way on the other connection:
    // counted as received, and ignored when it comes.
    let late_sn = c[0].cmd_sn;
    c[0].cmd_sn = late_sn + 1;
    assert_eq!(c[0].abort_task(4242, late_sn), 0);
    c[1].cmd_sn = late_sn;
    c[1].command(&write10_cdb(40, 8), 0x80 | 0x20, len, &[]);
    assert_eq!(c[1].test_unit_ready(), 0, "the late write got no R2T and no response");
    assert_eq!(c[1].read10(40, 8), vec![0u8; 8 * BS]);

    // A command that finished does not exist any more.
    let tur_sn = c[1].cmd_sn;
    let tur = c[1].command(&[0x00, 0, 0, 0, 0, 0], 0x80, 0, &[]);
    assert_eq!(c[1].response(tur).0, 0);
    c[0].cmd_sn = c[1].cmd_sn;
    assert_eq!(c[0].abort_task(tur, tur_sn), 1);
}

#[test]
fn a_reset_waits_for_the_commands_sent_before_it_and_aborts_them() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (_, mut c) = mcs_session(addr, 2, &[("InitialR2T", "No"), ("ImmediateData", "Yes")]);
    // CmdSN n goes out on connection 1 before the reset on connection 0,
    // but arrives after it.
    let n = c[0].cmd_sn;
    c[0].cmd_sn = n + 1;
    let tmf = c[0].send_tmf(5, 0, 0);
    // A command sent after the reset is not affected.
    assert_eq!(c[0].test_unit_ready(), 0);
    c[0].assert_quiet();
    let data = pattern(8 * BS, 4);
    c[1].cmd_sn = n;
    c[1].command(&write10_cdb(50, 8), 0x80 | 0x20, data.len() as u32, &data);
    assert_eq!(c[0].tmf_response(tmf), 0, "answered once command n has arrived");
    c[1].cmd_sn = n + 2;
    assert_eq!(c[1].test_unit_ready(), 0, "no response for the aborted write");
    assert_eq!(c[1].read10(50, 8), vec![0u8; 8 * BS], "nothing written");
}

#[test]
fn target_cold_reset_ends_the_session() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (tsih, mut c) = mcs_session(addr, 2, &[]);
    // Answered without waiting for command n, sent before it on the other
    // connection but not arrived: the session ends, so it never will.
    let n = c[0].cmd_sn;
    c[0].cmd_sn = n + 1;
    let tmf = c[0].send_tmf(7, 0, 0);
    assert_eq!(c[0].tmf_response(tmf), 0);
    c[0].assert_closed();
    c[1].assert_closed();
    let (_, r, _) = Initiator::login_conn(addr, &[], tsih, 1, c[0].cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 0x0a));
}

#[test]
fn logout_closes_the_named_connection_or_the_whole_session() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 3);
    let (tsih, mut c) = mcs_session(addr, 3, &[]);
    // Connection 1 logged out from connection 0, which stays.
    assert_eq!(c[0].logout(1, 1), 0);
    c[1].assert_closed();
    assert_eq!(c[0].logout(1, 9), 1, "CID not found");
    assert_eq!(c[0].test_unit_ready(), 0);
    c[2].cmd_sn = c[0].cmd_sn;
    assert_eq!(c[2].test_unit_ready(), 0);
    // Closing the session closes every connection.
    c[0].cmd_sn = c[2].cmd_sn;
    assert_eq!(c[0].logout(0, 0), 0);
    c[0].assert_closed();
    c[2].assert_closed();
    let (_, r, _) = Initiator::login_conn(addr, &[], tsih, 1, c[0].cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 0x0a), "the session is gone");
}

#[test]
fn a_connection_that_fails_ends_its_session() {
    let disk = HeldDisk::new();
    let addr = start_target_on_with(disk.clone(), |cfg| cfg.prefs.max_connections = 2);
    let (tsih, mut c) = mcs_session(addr, 2, &[]);
    // The dropped connection had a read waiting for the disk.
    disk.hold(true);
    c[1].command(&[0x28, 0, 0, 0, 0, 0, 0, 0, 8, 0], 0x80 | 0x40, (8 * BS) as u32, &[]);
    disk.wait_held(1);
    let cmd_sn = c[1].cmd_sn;
    drop(c.pop());
    c[0].assert_closed();
    let (_, r, _) = Initiator::login_conn(addr, &[], tsih, 1, cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 0x0a), "the session has ended");
    // A new session waits a little for the old one's read before it starts.
    let t0 = Instant::now();
    let release = {
        let disk = disk.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            disk.hold(false);
        })
    };
    let mut fresh = Initiator::login(addr, &[]);
    assert!(t0.elapsed() >= Duration::from_millis(250), "the new session did not wait: {:?}", t0.elapsed());
    // But not for connection 0, whose initiator side stays open: on
    // Windows, the target's read on it does not end until it closes.
    assert!(t0.elapsed() < Duration::from_secs(2), "the new session waited {:?}", t0.elapsed());
    release.join().unwrap();
    assert_eq!(fresh.test_unit_ready(), 0);
}

#[test]
fn a_connection_cut_inside_a_request_ends_its_session() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (_, mut c) = mcs_session(addr, 2, &[]);
    // Half a header, then the end: a request was lost with it.
    c[1].s.write_all(&[0x01; 20]).unwrap();
    drop(c.pop());
    c[0].assert_closed();
}

#[test]
fn an_idle_connection_that_closes_leaves_the_session_going() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (tsih, mut c) = mcs_session(addr, 2, &[]);
    assert_eq!(c[1].test_unit_ready(), 0);
    c[0].cmd_sn = c[1].cmd_sn;
    drop(c.pop());
    // Its place frees up, and the session goes on.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut again = loop {
        let (a, r, _) = Initiator::login_conn(addr, &[], tsih, 1, c[0].cmd_sn);
        if r.bhs[36] == 0 {
            break a;
        }
        assert_eq!((r.bhs[36], r.bhs[37]), (2, 6));
        assert!(Instant::now() < deadline, "the closed connection still counts");
        std::thread::sleep(Duration::from_millis(20));
    };
    again.next_itt = 3000;
    assert_eq!(again.test_unit_ready(), 0);
    c[0].cmd_sn = again.cmd_sn;
    assert_eq!(c[0].test_unit_ready(), 0);
}

#[test]
fn a_new_login_with_the_same_isid_replaces_the_session() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (_, mut c) = mcs_session(addr, 2, &[]);
    // At once, although the old connections' initiator sides stay open.
    let t0 = Instant::now();
    let mut fresh = Initiator::login(addr, &[]);
    assert!(t0.elapsed() < Duration::from_secs(2), "the new session waited {:?}", t0.elapsed());
    c[0].assert_closed();
    c[1].assert_closed();
    assert_eq!(fresh.test_unit_ready(), 0);
}

#[test]
fn a_connection_logging_in_again_with_its_cid_replaces_the_old_one() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (tsih, mut c) = mcs_session(addr, 2, &[]);
    let (mut again, r, _) = Initiator::login_conn(addr, &[], tsih, 1, c[0].cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (0, 0));
    c[1].assert_closed();
    again.next_itt = 3000;
    assert_eq!(again.test_unit_ready(), 0);
    c[0].cmd_sn = again.cmd_sn;
    assert_eq!(c[0].test_unit_ready(), 0, "the session goes on");
}

#[test]
fn connections_join_only_open_sessions_that_allow_more() {
    let addr = start_target_with(|cfg| cfg.prefs.max_connections = 2);
    let (_, r, _) = Initiator::login_conn(addr, &[], 77, 1, 7);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 0x0a), "no such session");

    // A session that asked for one connection.
    let (first, r, kv) = Initiator::login_conn(addr, &[("MaxConnections", "1")], 0, 0, 7);
    assert_eq!(r.bhs[36], 0);
    assert_eq!(kv.get("MaxConnections").map(String::as_str), Some("1"));
    let (_, r, _) = Initiator::login_conn(addr, &[], tsih_of(&r), 1, first.cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 0x0a));

    // A session whose leading connection has closed.
    let (first, r, _) = Initiator::login_conn(addr, &[("MaxConnections", "2")], 0, 0, 7);
    assert_eq!(r.bhs[36], 0);
    let tsih = tsih_of(&r);
    let cmd_sn = first.cmd_sn;
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Until the target sees the close, a connection may still join (or
        // find the session full of ones that just joined and closed).
        let (_, r, _) = Initiator::login_conn(addr, &[], tsih, 1, cmd_sn);
        if (r.bhs[36], r.bhs[37]) == (2, 0x0a) {
            break;
        }
        assert!(Instant::now() < deadline, "the session outlives its leading connection");
        std::thread::sleep(Duration::from_millis(20));
    }

    // A target that allows one connection per session (the default).
    let addr = start_target(2);
    let (first, r, kv) = Initiator::login_conn(addr, &[("MaxConnections", "4")], 0, 0, 7);
    assert_eq!(r.bhs[36], 0);
    assert_eq!(kv.get("MaxConnections").map(String::as_str), Some("1"));
    let (_, r, _) = Initiator::login_conn(addr, &[], tsih_of(&r), 1, first.cmd_sn);
    assert_eq!((r.bhs[36], r.bhs[37]), (2, 0x0a));
}

#[test]
fn large_reads_in_flight_together_arrive_whole_in_data_in_pdus() {
    // Reads this large go out from the buffers the disk filled (no copy);
    // the PDUs must still follow the initiator's limits and sequence rules,
    // also when each send call may carry only one PDU.
    for chunk in [None, Some(10_000)] {
        large_reads_arrive_whole(chunk);
    }
}

fn large_reads_arrive_whole(chunk: Option<usize>) {
    const MRDSL: usize = 8192;
    const BURST: usize = 32768;
    // 256 KiB per read.
    const BLOCKS: usize = 512;
    // No repeats: every piece of the disk differs from every other.
    let disk: Vec<u8> = (0..8u64 << 20).map(|i| (i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8).collect();
    let addr = start_target_on_with(Arc::new(MemDisk(Mutex::new(disk.clone()))), |c| {
        if let Some(n) = chunk {
            c.send_chunk = n;
        }
    });
    let mut ini = Initiator::login(
        addr,
        &[("MaxRecvDataSegmentLength", &MRDSL.to_string()), ("MaxBurstLength", &BURST.to_string())],
    );
    let lbas = [0u32, 4096, 1000, 77];
    let mut reads = HashMap::new(); // ITT -> (LBA, data, next DataSN, next offset)
    for &lba in &lbas {
        let mut cdb = [0u8; 10];
        cdb[0] = 0x28;
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&(BLOCKS as u16).to_be_bytes());
        let itt = ini.command(&cdb, 0x80 | 0x40, (BLOCKS * BS) as u32, &[]);
        reads.insert(itt, (lba, vec![0u8; BLOCKS * BS], 0u32, 0usize));
    }
    let mut done = 0;
    while done < lbas.len() {
        let p = ini.recv().unwrap();
        assert_eq!(p.opcode(), 0x25, "Data-In");
        let (_, data, next_sn, next_off) = reads.get_mut(&p.itt()).expect("a read in flight");
        assert_eq!(p.u32_at(36), *next_sn, "DataSN");
        assert_eq!(p.u32_at(40) as usize, *next_off, "buffer offset");
        let (off, len) = (*next_off, p.data.len());
        assert!(len > 0 && len <= MRDSL, "segment of {len} bytes");
        data[off..off + len].copy_from_slice(&p.data);
        *next_sn += 1;
        *next_off += len;
        let last = *next_off == BLOCKS * BS;
        let end_of_burst = last || *next_off % BURST == 0;
        assert_eq!(p.bhs[1] & 0x80 != 0, end_of_burst, "F bit at {}", *next_off);
        assert_eq!(p.bhs[1] & 0x01 != 0, last, "status only in the last PDU");
        if last {
            assert_eq!(p.bhs[3], 0, "read status");
            done += 1;
        }
    }
    for (lba, data, _, _) in reads.values() {
        let at = *lba as usize * BS;
        assert!(data[..] == disk[at..at + BLOCKS * BS], "read at LBA {lba}");
    }
    // The connection still works: a small read (copied) after them.
    assert_eq!(ini.read10(3, 1), disk[3 * BS..4 * BS]);
}

#[test]
fn write_through_r2ts_in_several_data_out_pdus() {
    for workers in [0usize, 8] {
        let addr = start_target(workers);
        let mut ini = Initiator::login(
            addr,
            &[("InitialR2T", "Yes"), ("ImmediateData", "No"), ("MaxBurstLength", "16384"), ("MaxOutstandingR2T", "2")],
        );
        let data = pattern(64 * BS, 9);
        let itt = ini.command(&write10_cdb(100, 64), 0x80 | 0x20, data.len() as u32, &[]);
        let mut r2ts = Vec::new();
        for _ in 0..2 {
            let p = ini.recv().unwrap();
            assert_eq!(p.opcode(), 0x31, "R2T");
            assert_eq!(p.itt(), itt);
            r2ts.push((p.u32_at(20), p.u32_at(40), p.u32_at(44)));
        }
        assert_eq!(r2ts.iter().map(|r| (r.1, r.2)).collect::<Vec<_>>(), vec![(0, 16384), (16384, 16384)]);
        for (ttt, off, len) in r2ts {
            let (off, len) = (off as usize, len as usize);
            let half = len / 2;
            ini.data_out(itt, ttt, 0, off as u32, &data[off..off + half], false);
            ini.data_out(itt, ttt, 1, (off + half) as u32, &data[off + half..off + len], true);
        }
        assert_eq!(ini.response(itt).0, 0);
        assert_eq!(ini.read10(100, 64), data);
    }
}

#[test]
fn data_out_out_of_sequence_fails_only_that_task() {
    for workers in [0usize, 8] {
        let addr = start_target(workers);
        let mut ini = Initiator::login(addr, &[("InitialR2T", "Yes"), ("ImmediateData", "No")]);
        let data = pattern(8 * BS, 5);
        let itt = ini.command(&write10_cdb(20, 8), 0x80 | 0x20, data.len() as u32, &[]);
        let r2t = ini.recv().unwrap();
        assert_eq!(r2t.opcode(), 0x31);
        // DataSN must start at 0 for the sequence; send 1.
        ini.data_out(itt, r2t.u32_at(20), 1, 0, &data, true);
        let (status, sense) = ini.response(itt);
        assert_eq!(status, 0x02, "CHECK CONDITION");
        assert_eq!((sense[2] & 0x0f, sense[12], sense[13]), (0x0b, 0x47, 0x05), "PROTOCOL SERVICE CRC ERROR");
        // The session is still usable and nothing was written.
        assert_eq!(ini.test_unit_ready(), 0);
        assert_eq!(ini.read10(20, 8), vec![0u8; 8 * BS]);
    }
}

#[test]
fn command_outside_the_cmdsn_window_is_ignored() {
    for workers in [0usize, 8] {
        let addr = start_target(workers);
        let mut ini = Initiator::login(addr, &[]);
        let good_sn = ini.cmd_sn;
        ini.cmd_sn = good_sn.wrapping_add(1000); // far beyond MaxCmdSN
        ini.command(&[0x00, 0, 0, 0, 0, 0], 0x80, 0, &[]);
        ini.s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let e = ini.recv().err().expect("no response to a command outside the window");
        assert!(matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut), "{:?}", e);
        ini.s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        ini.cmd_sn = good_sn;
        assert_eq!(ini.test_unit_ready(), 0);
    }
}

#[test]
fn abort_task_for_finished_and_waiting_commands() {
    for workers in [0usize, 8] {
        let addr = start_target(workers);
        let mut ini = Initiator::login(addr, &[("InitialR2T", "Yes"), ("ImmediateData", "No")]);
        // A finished command: "task does not exist".
        let tur_sn = ini.cmd_sn;
        let tur = ini.command(&[0x00, 0, 0, 0, 0, 0], 0x80, 0, &[]);
        assert_eq!(ini.response(tur).0, 0);
        assert_eq!(ini.abort_task(tur, tur_sn), 1);
        // A write waiting for its data: "function complete", and no response.
        let write_sn = ini.cmd_sn;
        let write = ini.command(&write10_cdb(30, 8), 0x80 | 0x20, (8 * BS) as u32, &[]);
        let r2t = ini.recv().unwrap();
        assert_eq!(r2t.opcode(), 0x31);
        assert_eq!(ini.abort_task(write, write_sn), 0);
        // Late data for the aborted task is dropped quietly.
        ini.data_out(write, r2t.u32_at(20), 0, 0, &pattern(8 * BS, 1), true);
        assert_eq!(ini.test_unit_ready(), 0);
        assert_eq!(ini.read10(30, 8), vec![0u8; 8 * BS]);
    }
}

#[test]
fn aborting_running_commands_does_not_stall_the_connection() {
    let disk = HeldDisk::new();
    let addr = start_target_on(disk.clone());
    let mut ini = Initiator::login(addr, &[]);
    let read_cdb = [0x28, 0, 0, 0, 0, 0, 0, 0, 8, 0];
    let len = (8 * BS) as u32;
    // ABORT TASK for a read that waits for the disk.
    disk.hold(true);
    let read_sn = ini.cmd_sn;
    let read = ini.command(&read_cdb, 0x80 | 0x40, len, &[]);
    disk.wait_held(1);
    let tmf = ini.send_tmf(1, read, read_sn);
    // The connection reads on and answers meanwhile.
    assert_eq!(ini.test_unit_ready(), 0);
    disk.hold(false);
    assert_eq!(ini.tmf_response(tmf), 0);
    // The aborted read gets no response: the next one is the TUR's.
    assert_eq!(ini.test_unit_ready(), 0);
    // LOGICAL UNIT RESET with two reads waiting: answered once both end.
    disk.hold(true);
    ini.command(&read_cdb, 0x80 | 0x40, len, &[]);
    ini.command(&read_cdb, 0x80 | 0x40, len, &[]);
    disk.wait_held(2);
    let tmf = ini.send_tmf(5, 0, 0);
    assert_eq!(ini.test_unit_ready(), 0);
    disk.hold(false);
    assert_eq!(ini.tmf_response(tmf), 0);
    assert_eq!(ini.test_unit_ready(), 0);
    assert_eq!(ini.read10(0, 8), vec![0u8; 8 * BS]);
}

#[test]
fn reads_do_not_wait_behind_writes_that_wait_for_the_disk() {
    let disk = HeldDisk::new();
    let addr = start_target_on(disk.clone());
    let mut ini = Initiator::login(addr, &[("InitialR2T", "No"), ("ImmediateData", "Yes")]);
    let data = pattern(8 * BS, 7);
    // More writes than there are workers wait for the disk, as writes wait
    // when the write log is full.
    disk.hold_writes(true);
    let writes: Vec<u32> =
        (0..12u32).map(|i| ini.command(&write10_cdb(i * 8, 8), 0x80 | 0x20, data.len() as u32, &data)).collect();
    disk.wait_writes_held(8);
    // Reads, and a VERIFY, are answered meanwhile.
    for _ in 0..3 {
        assert_eq!(ini.read10(512, 8), vec![0u8; 8 * BS]);
    }
    let verify = ini.command(&[0x2f, 0, 0, 0, 2, 0, 0, 0, 8, 0], 0x80, 0, &[]);
    assert_eq!(ini.response(verify).0, 0, "VERIFY without data to compare");
    // Once the disk takes them, every write completes, in any order.
    disk.hold_writes(false);
    let mut done = Vec::new();
    for _ in 0..writes.len() {
        let r = ini.recv().unwrap();
        assert_eq!(r.opcode(), 0x21, "SCSI response");
        assert_eq!(r.bhs[3], 0, "write status");
        done.push(r.itt());
    }
    done.sort_unstable();
    assert_eq!(done, writes);
    for i in 0..12u32 {
        assert_eq!(ini.read10(i * 8, 8), data);
    }
}

#[test]
fn wire_stats_time_each_command_and_the_pauses_between_them() {
    for workers in [0usize, 8] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = TargetConfig::new(IQN, "TESTSERIAL0001");
        cfg.workers = workers;
        let target = Target::new(cfg, Arc::new(MemDisk(Mutex::new(vec![0; 8 << 20]))));
        let served = target.clone();
        std::thread::spawn(move || iscsi_target::serve(listener, served));
        let mut ini = Initiator::login(addr, &[]);
        let before = target.wire_stats();
        for i in 0..5u32 {
            assert_eq!(ini.read10(i * 8, 8), vec![0u8; 8 * BS]);
        }
        // A pause with nothing outstanding is counted when the next
        // command arrives, and not as part of that command.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(ini.test_unit_ready(), 0);
        // The writer records a response's times just after sending it, so
        // the last ones can land a moment after the initiator has it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let d = loop {
            let d = target.wire_stats().since(&before);
            let done = [d.turnaround.count(), d.writer_wait.count(), d.send.count()].iter().all(|&n| n >= 6);
            if done || Instant::now() > deadline {
                break d;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(d.scsi_pdus, 6, "workers {workers}");
        assert_eq!(d.turnaround.count(), 6, "every response is timed once");
        assert_eq!(d.writer_wait.count(), 6);
        assert_eq!(d.send.count(), 6, "one send batch per response when commands wait for each other");
        assert!(d.socket_reads >= 1 && d.socket_reads <= 6 * 2, "{} socket reads", d.socket_reads);
        assert!(d.idle.count() <= 5, "at most one pause before each later command");
        assert!(d.idle.at_least_us(65_536) >= 1, "the 100 ms pause: {}", d.idle.describe());
        assert_eq!(
            d.turnaround.at_least_us(65_536),
            0,
            "the pause is not in the TUR's time: {}",
            d.turnaround.describe()
        );
        assert!(d.describe().starts_with("6 commands in "), "{}", d.describe());
    }
}

/// With coalesce, the responses of commands running together go out with
/// one send call, even when they finish at different times; a command
/// running alone is not held.
#[test]
fn coalesce_sends_the_responses_of_running_commands_together() {
    let disk = GateDisk::new();
    let (target, mut ini) = gated_target(disk.clone(), |c| c.coalesce = Some(Duration::from_millis(500)));
    let before = target.wire_stats();
    let itts: Vec<u32> = (0..4).map(|i| send_read1(&mut ini, i)).collect();
    disk.wait_waiting(4);
    for lba in 0..4 {
        disk.open(lba);
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut got = recv_n(&mut ini, 4);
    got.sort();
    assert_eq!(got, itts.iter().map(|&i| (0x25, i)).collect::<Vec<_>>());
    let d = wire_since(&target, &before, |d| d.turnaround.count() >= 4);
    assert_eq!((d.turnaround.count(), d.send.count()), (4, 1), "one send for the four: {}", d.describe());
    // Alone: answered at once, not after the 500 ms.
    disk.open(100);
    let t = Instant::now();
    let itt = send_read1(&mut ini, 100);
    assert_eq!(recv_n(&mut ini, 1), vec![(0x25, itt)]);
    assert!(t.elapsed() < Duration::from_millis(250), "{:?}", t.elapsed());
}

/// With coalesce, a batch that holds a large read goes at once instead of
/// waiting for a small read that is still running.
#[test]
fn coalesce_does_not_hold_back_a_large_read() {
    let disk = GateDisk::new();
    let (_target, mut ini) = gated_target(disk.clone(), |c| c.coalesce = Some(Duration::from_millis(500)));
    let small = send_read1(&mut ini, 7);
    disk.wait_waiting(1);
    disk.open(0);
    let t = Instant::now();
    let mut cdb = [0u8; 10];
    cdb[0] = 0x28;
    cdb[7..9].copy_from_slice(&512u16.to_be_bytes()); // 256 KiB at LBA 0
    let big = ini.command(&cdb, 0x80 | 0x40, 512 * BS as u32, &[]);
    loop {
        let p = ini.recv().unwrap();
        assert_eq!((p.opcode(), p.itt()), (0x25, big));
        if p.bhs[1] & 0x01 != 0 {
            break;
        }
    }
    assert!(t.elapsed() < Duration::from_millis(250), "the large read waited {:?}", t.elapsed());
    disk.open(7);
    assert_eq!(recv_n(&mut ini, 1), vec![(0x25, small)]);
}

#[test]
fn chap_login_with_the_right_secret() {
    let addr = start_chap_target();
    let (mut ini, status) = Initiator::chap_login(addr, CHAP_USER, CHAP_SECRET, &[]);
    assert_eq!(status, (0, 0));
    assert_eq!(ini.test_unit_ready(), 0);
    assert_eq!(ini.read10(0, 1), vec![0u8; BS]);
}

#[test]
fn chap_login_with_a_wrong_secret_or_name_fails() {
    let addr = start_chap_target();
    let (_, status) = Initiator::chap_login(addr, CHAP_USER, b"0123456789abcdeX", &[]);
    assert_eq!(status, (0x02, 0x01), "authentication failure");
    let (_, status) = Initiator::chap_login(addr, "someone-else", CHAP_SECRET, &[]);
    assert_eq!(status, (0x02, 0x01));
}

#[test]
fn chap_cannot_be_skipped_or_made_mutual() {
    let addr = start_chap_target();
    // Straight to the operational stage.
    let mut ini = Initiator::connect(addr);
    let (r, _) = ini.login_step(
        0x80 | (1 << 2) | 3,
        &[("InitiatorName", "iqn.2026-12.test.nasdisk:initiator"), ("SessionType", "Normal"), ("TargetName", IQN)],
    );
    assert_eq!((r.bhs[36], r.bhs[37]), (0x02, 0x01));
    // Offering only None.
    let mut ini = Initiator::connect(addr);
    let (r, _) = ini.login_step(
        0x80 | 1,
        &[
            ("InitiatorName", "iqn.2026-12.test.nasdisk:initiator"),
            ("SessionType", "Normal"),
            ("TargetName", IQN),
            ("AuthMethod", "None"),
        ],
    );
    assert_eq!((r.bhs[36], r.bhs[37]), (0x02, 0x01));
    // Asking the target to authenticate itself too.
    let (_, status) =
        Initiator::chap_login(addr, CHAP_USER, CHAP_SECRET, &[("CHAP_I", "7"), ("CHAP_C", "0x0102030405060708")]);
    assert_eq!(status, (0x02, 0x01));
}

#[test]
fn discovery_needs_no_chap() {
    let addr = start_chap_target();
    let mut ini = Initiator::connect(addr);
    let (r, _) = ini.login_step(
        0x80 | (1 << 2) | 3,
        &[("InitiatorName", "iqn.2026-12.test.nasdisk:initiator"), ("SessionType", "Discovery")],
    );
    assert_eq!(r.bhs[36], 0);
    assert_eq!(r.bhs[1] & 0x83, 0x83);
}

#[test]
fn no_chap_configured_still_allows_auth_none() {
    let addr = start_target(0);
    let mut ini = Initiator::connect(addr);
    let (r, kv) = ini.login_step(
        0x80 | 1,
        &[
            ("InitiatorName", "iqn.2026-12.test.nasdisk:initiator"),
            ("SessionType", "Normal"),
            ("TargetName", IQN),
            ("AuthMethod", "CHAP,None"),
        ],
    );
    assert_eq!(r.bhs[36], 0);
    assert_eq!(kv.get("AuthMethod").map(String::as_str), Some("None"));
    assert_eq!(r.bhs[1] & 0x83, 0x81);
}
