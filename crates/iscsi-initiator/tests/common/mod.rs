//! Test helpers: this repository's target serving a RAM disk, and a TCP
//! proxy that can stall or cut the connection.

#![allow(dead_code)]

use iscsi_initiator::LoginOptions;
use iscsi_target::chap::ChapCredentials;
use iscsi_target::{Target, TargetConfig};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const IQN: &str = "iqn.2026-12.local.nasdisk:test-target";
pub const INITIATOR: &str = "iqn.2026-12.local.nasdisk:test-initiator";
pub const SERIAL: &str = "TESTSERIAL01";
pub const USER: &str = "tester";
pub const SECRET: &[u8] = b"test-secret-0001";

/// A sparse RAM disk whose I/O can be held: while `hold` is set, reads and
/// writes wait.
pub struct RamDev {
    pub block: u32,
    pub blocks: u64,
    chunks: Mutex<HashMap<u64, Box<[u8]>>>,
    held: Mutex<bool>,
    released: Condvar,
    /// Reads and writes that are waiting because of `hold`.
    pub waiting: AtomicUsize,
}

const CHUNK: u64 = 1 << 20;

impl RamDev {
    pub fn new(block: u32, size: u64) -> Arc<RamDev> {
        Arc::new(RamDev {
            block,
            blocks: size / block as u64,
            chunks: Mutex::new(HashMap::new()),
            held: Mutex::new(false),
            released: Condvar::new(),
            waiting: AtomicUsize::new(0),
        })
    }

    pub fn hold(&self, on: bool) {
        *self.held.lock().unwrap() = on;
        self.released.notify_all();
    }

    fn gate(&self) {
        let mut h = self.held.lock().unwrap();
        if *h {
            self.waiting.fetch_add(1, SeqCst);
            while *h {
                h = self.released.wait(h).unwrap();
            }
            self.waiting.fetch_sub(1, SeqCst);
        }
    }

    fn each(&self, lba: u64, len: usize, mut f: impl FnMut(u64, usize, usize, usize)) {
        let mut off = lba * self.block as u64;
        let mut done = 0usize;
        while done < len {
            let c = off / CHUNK;
            let co = (off % CHUNK) as usize;
            let n = (CHUNK as usize - co).min(len - done);
            f(c, co, done, n);
            done += n;
            off += n as u64;
        }
    }
}

impl iscsi_target::BlockDevice for RamDev {
    fn block_size(&self) -> u32 {
        self.block
    }
    fn physical_exponent(&self) -> u8 {
        (4096 / self.block).trailing_zeros() as u8
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.gate();
        let m = self.chunks.lock().unwrap();
        self.each(lba, buf.len(), |c, co, at, n| match m.get(&c) {
            Some(ch) => buf[at..at + n].copy_from_slice(&ch[co..co + n]),
            None => buf[at..at + n].fill(0),
        });
        Ok(())
    }
    fn write(&self, lba: u64, buf: &[u8], _fua: bool) -> io::Result<()> {
        self.gate();
        let mut m = self.chunks.lock().unwrap();
        self.each(lba, buf.len(), |c, co, at, n| {
            let ch = m.entry(c).or_insert_with(|| vec![0u8; CHUNK as usize].into_boxed_slice());
            ch[co..co + n].copy_from_slice(&buf[at..at + n]);
        });
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
    fn unmap(&self, lba: u64, blocks: u64) -> io::Result<()> {
        let mut m = self.chunks.lock().unwrap();
        self.each(lba, (blocks * self.block as u64) as usize, |c, co, _, n| {
            if co == 0 && n == CHUNK as usize {
                m.remove(&c);
            } else if let Some(ch) = m.get_mut(&c) {
                ch[co..co + n].fill(0);
            }
        });
        Ok(())
    }
    fn unmap_reads_zero(&self) -> bool {
        true
    }
}

/// Starts this repository's target with CHAP on a RAM disk; returns its
/// port, the target and the disk.
pub fn start_target(block: u32, size: u64) -> (u16, Arc<Target>, Arc<RamDev>) {
    iscsi_target::logging::set_level(iscsi_target::logging::ERROR);
    let dev = RamDev::new(block, size);
    let mut cfg = TargetConfig::new(IQN, SERIAL);
    cfg.chap = Some(ChapCredentials { user: USER.into(), secret: SECRET.to_vec() });
    let target = Target::new(cfg, dev.clone());
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let t = target.clone();
    thread::spawn(move || iscsi_target::serve(l, t));
    (port, target, dev)
}

pub fn options(port: u16) -> LoginOptions {
    let mut o = LoginOptions::new(format!("127.0.0.1:{port}"), IQN, INITIATOR);
    o.chap = Some((USER.into(), SECRET.to_vec()));
    o.login_timeout = Duration::from_secs(5);
    o.command_timeout = Duration::from_secs(20);
    o
}

/// A TCP proxy in front of a port. While `stall` is set it forwards
/// nothing (and closes nothing); `cut` shuts every connection down.
pub struct Proxy {
    pub port: u16,
    pub stall: Arc<AtomicBool>,
    conns: Arc<Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    pub fn start(upstream: u16) -> Proxy {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let stall = Arc::new(AtomicBool::new(false));
        let conns = Arc::new(Mutex::new(Vec::new()));
        let (st, cs) = (stall.clone(), conns.clone());
        thread::spawn(move || {
            for c in l.incoming() {
                let Ok(down) = c else { continue };
                let Ok(up) = TcpStream::connect(("127.0.0.1", upstream)) else { continue };
                cs.lock().unwrap().push(down.try_clone().unwrap());
                cs.lock().unwrap().push(up.try_clone().unwrap());
                pump(down.try_clone().unwrap(), up.try_clone().unwrap(), st.clone());
                pump(up, down, st.clone());
            }
        });
        Proxy { port, stall, conns }
    }

    pub fn cut(&self) {
        for c in self.conns.lock().unwrap().drain(..) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream, stall: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut buf = vec![0u8; 64 << 10];
        loop {
            while stall.load(SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            let n = match from.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            while stall.load(SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            if to.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Write);
    });
}

/// Blocks that say which LBA and generation wrote them.
pub fn pattern(len: usize, block: usize, first_lba: u64, gen: u64) -> Vec<u8> {
    let mut v = vec![0u8; len];
    for (i, b) in v.chunks_mut(block).enumerate() {
        let lba = first_lba + i as u64;
        let mut x = lba.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ gen.wrapping_mul(0xd1b5_4a32_d192_ed03) | 1;
        for c in b.chunks_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = c.len();
            c.copy_from_slice(&x.to_le_bytes()[..n]);
        }
    }
    v
}
