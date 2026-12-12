//! The initiator against this repository's target.

mod common;

use common::*;
use iscsi_initiator::{discover, CommandError, Disk, LoginError, ScsiError, Sense, Session};
use std::io;
use std::net::TcpListener;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn login_probe_io_and_logout() {
    let (port, _t, _dev) = start_target(512, 1 << 30);
    let s = Arc::new(Session::login(&options(port)).unwrap());
    let n = s.negotiated();
    assert_ne!(n.tsih, 0);
    assert_eq!(n.auth, "CHAP");
    assert!(n.cmd_window >= 1);

    let disk = Disk::open(s.clone()).unwrap();
    let i = disk.info();
    assert_eq!(i.vendor, "NASDISK");
    assert_eq!(i.serial.as_deref(), Some(SERIAL));
    assert_eq!(i.block_size, 512);
    assert_eq!(i.blocks, (1 << 30) / 512);
    assert_eq!(i.physical_exponent, 3);
    assert!(i.unmap && i.unmap_reads_zero);
    assert_eq!(i.write_cache, Some(true));
    assert_eq!(i.max_transfer_blocks, 16384);
    assert_eq!(disk.max_io(), 8 << 20);

    // Larger than the first burst, so the rest goes by R2T; and larger than
    // one command, so it is split.
    let data = pattern(9 << 20, 512, 2048, 1);
    let before = s.stats().r2ts;
    disk.write(2048 * 512, &data, false).unwrap();
    assert!(s.stats().r2ts > before);
    disk.flush().unwrap();
    let mut back = vec![0u8; data.len()];
    disk.read(2048 * 512, &mut back).unwrap();
    assert!(back == data, "read back differs");

    // FUA, and a write that fits in immediate data.
    let small = pattern(4096, 512, 7, 2);
    disk.write(7 * 512, &small, true).unwrap();
    let mut b = vec![0u8; 4096];
    disk.read(7 * 512, &mut b).unwrap();
    assert!(b == small);

    disk.unmap(2048 * 512, 1 << 20).unwrap();
    let mut z = vec![1u8; 1 << 20];
    disk.read(2048 * 512, &mut z).unwrap();
    assert!(z.iter().all(|&x| x == 0));

    // Requests the disk cannot carry out never reach the target.
    let e = disk.read(100, &mut [0u8; 512]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    let e = disk.read(i.size(), &mut [0u8; 512]).unwrap_err();
    assert!(matches!(e, ScsiError::Invalid(_)), "{e}");

    assert!(s.ping(Duration::from_secs(5)).is_ok());
    assert_eq!(s.logout(Duration::from_secs(5)).unwrap(), 0);
    assert!(s.closed().is_some());
    let e = disk.read(0, &mut [0u8; 512]).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
}

#[test]
fn four_k_blocks() {
    let (port, _t, _dev) = start_target(4096, 256 << 20);
    let disk = Disk::open(Arc::new(Session::login(&options(port)).unwrap())).unwrap();
    assert_eq!(disk.info().block_size, 4096);
    assert_eq!(disk.info().physical_exponent, 0);
    let data = pattern(1 << 20, 4096, 10, 3);
    disk.write(10 * 4096, &data, false).unwrap();
    let mut back = vec![0u8; data.len()];
    disk.read(10 * 4096, &mut back).unwrap();
    assert!(back == data);
    assert_eq!(disk.read(512, &mut [0u8; 4096]).unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn an_lba_past_the_end_is_the_targets_error() {
    let (port, _t, _dev) = start_target(512, 64 << 20);
    let s = Session::login(&options(port)).unwrap();
    let mut cdb = [0u8; 16];
    cdb[0] = 0x88;
    cdb[2..10].copy_from_slice(&((64u64 << 20) / 512).to_be_bytes());
    cdb[13] = 1;
    let e = iscsi_initiator::scsi::run(&s, &cdb, || iscsi_initiator::Dir::Read(512)).unwrap_err();
    assert!(matches!(e, ScsiError::Check(Sense { key: 5, asc: 0x21, .. })), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn wrong_secret_and_unknown_target_are_refused() {
    let (port, _t, _dev) = start_target(512, 64 << 20);
    let mut o = options(port);
    o.chap = Some((USER.into(), b"wrong-secret-000".to_vec()));
    match Session::login(&o) {
        Err(e @ LoginError::Refused { class: 2, detail: 1 }) => {
            assert!(!e.is_transient());
            assert!(e.to_string().contains("authentication failure"), "{e}");
        }
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("a wrong secret was accepted"),
    }
    let mut o = options(port);
    o.target = "iqn.2026-12.local.nasdisk:nobody".into();
    assert!(matches!(Session::login(&o), Err(LoginError::Refused { class: 2, .. })));
    let mut o = options(port);
    o.chap = None;
    assert!(Session::login(&o).is_err(), "a login without CHAP was accepted");
}

#[test]
fn nothing_listening_and_a_silent_listener_fail_the_login() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let e = Session::login(&options(port)).err().expect("login to a closed port");
    assert!(matches!(e, LoginError::Io(_)) && e.is_transient(), "{e}");

    // Accepts the connection, never answers.
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let mut o = options(port);
    o.login_timeout = Duration::from_millis(300);
    let t = Instant::now();
    let e = Session::login(&o).err().expect("login to a silent listener");
    assert!(matches!(e, LoginError::Io(_)), "{e}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    drop(l);
}

#[test]
fn many_threads_at_once() {
    let (port, _t, _dev) = start_target(512, 256 << 20);
    let disk = Arc::new(Disk::open(Arc::new(Session::login(&options(port)).unwrap())).unwrap());
    let threads: Vec<_> = (0..16u64)
        .map(|t| {
            let d = disk.clone();
            thread::spawn(move || {
                // Each thread owns 1 MiB and rewrites it in random-ish pieces.
                let base = t * (1 << 20);
                let mut x = t * 7919 + 1;
                for gen in 0..40u64 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let blocks = 1 + (x >> 33) % 128;
                    let first = (x >> 13) % (2048 - blocks);
                    let off = base + first * 512;
                    let data = pattern((blocks * 512) as usize, 512, off / 512, gen);
                    d.write(off, &data, false).unwrap();
                    let mut back = vec![0u8; data.len()];
                    d.read(off, &mut back).unwrap();
                    assert!(back == data, "thread {t} generation {gen}");
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert!(disk.session().stats().commands >= 16 * 80);
}

#[test]
fn a_dropped_connection_fails_waiting_commands_at_once() {
    let (port, target, dev) = start_target(512, 64 << 20);
    let s = Arc::new(Session::login(&options(port)).unwrap());
    let disk = Arc::new(Disk::open(s.clone()).unwrap());
    dev.hold(true);
    let d = disk.clone();
    let reader = thread::spawn(move || d.read(0, &mut [0u8; 4096]));
    while dev.waiting.load(SeqCst) == 0 {
        thread::sleep(Duration::from_millis(5));
    }
    let t = Instant::now();
    target.disconnect_all();
    let e = reader.join().unwrap().unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(matches!(e, ScsiError::Transport(CommandError::Closed(_))), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    assert!(s.closed().is_some());
    dev.hold(false);
    // A new session works.
    let disk = Disk::open(Arc::new(Session::login(&options(port)).unwrap())).unwrap();
    disk.read(0, &mut [0u8; 4096]).unwrap();
}

#[test]
fn a_command_without_an_answer_ends_the_connection() {
    let (port, _t, dev) = start_target(512, 64 << 20);
    let mut o = options(port);
    o.command_timeout = Duration::from_millis(600);
    let s = Arc::new(Session::login(&o).unwrap());
    let disk = Disk::open(s.clone()).unwrap();
    dev.hold(true);
    let t = Instant::now();
    let e = disk.write(0, &[1u8; 4096], false).unwrap_err();
    let took = t.elapsed();
    dev.hold(false);
    assert!(matches!(e, ScsiError::Transport(CommandError::TimedOut(_))), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    assert!(took >= Duration::from_millis(550) && took < Duration::from_secs(3), "{took:?}");
    assert!(s.closed().is_some());
    // The target answered the watchdog's pings all along: only the command
    // timed out.
    assert!(s.closed().unwrap().contains("no answer"), "{:?}", s.closed());
}

#[test]
fn the_watchdog_ends_a_connection_that_went_silent() {
    let (port, _t, _dev) = start_target(512, 64 << 20);
    let proxy = Proxy::start(port);
    let mut o = options(proxy.port);
    o.command_timeout = Duration::from_secs(30);
    o.ping_after = Duration::from_millis(300);
    o.ping_timeout = Duration::from_millis(500);
    let s = Arc::new(Session::login(&o).unwrap());
    let disk = Disk::open(s.clone()).unwrap();
    // An idle connection is never pinged.
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(s.stats().pings, 0);
    assert!(s.closed().is_none());

    proxy.stall.store(true, SeqCst);
    let t = Instant::now();
    let e = disk.read(0, &mut [0u8; 4096]).unwrap_err();
    let took = t.elapsed();
    assert!(matches!(e, ScsiError::Transport(CommandError::Closed(_))), "{e}");
    assert!(took >= Duration::from_millis(700) && took < Duration::from_secs(5), "{took:?}");
    assert!(s.closed().unwrap().contains("ping"), "{:?}", s.closed());
    assert!(s.stats().pings >= 1);
    proxy.stall.store(false, SeqCst);
    proxy.cut();
}

#[test]
fn a_busy_connection_is_not_pinged_to_death() {
    // Commands that keep completing keep the connection alive, even when
    // each waits longer than ping_after.
    let (port, _t, _dev) = start_target(512, 64 << 20);
    let mut o = options(port);
    o.ping_after = Duration::from_millis(50);
    o.ping_timeout = Duration::from_millis(200);
    let disk = Arc::new(Disk::open(Arc::new(Session::login(&o).unwrap())).unwrap());
    let end = Instant::now() + Duration::from_millis(800);
    while Instant::now() < end {
        disk.write(0, &pattern(1 << 20, 512, 0, 1), false).unwrap();
    }
    assert!(disk.session().closed().is_none());
}

#[test]
fn a_dropped_session_can_log_out() {
    let (port, target, _dev) = start_target(512, 64 << 20);
    let s = Session::login(&options(port)).unwrap();
    s.logout_on_drop(Duration::from_secs(2));
    assert_eq!(target.connections(), 1);
    drop(s);
    let t = Instant::now();
    while target.connections() > 0 && t.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(target.connections(), 0);
}

#[test]
fn discovery_names_the_target() {
    let (port, _t, _dev) = start_target(512, 64 << 20);
    // With CHAP, as a NAS that asks for it everywhere; and without, which
    // this target allows for discovery.
    for chap in [true, false] {
        let mut o = options(port);
        if !chap {
            o.chap = None;
        }
        let found = discover(&o).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, IQN);
        assert_eq!(found[0].addresses, [format!("127.0.0.1:{port}")]);
    }
    // The session ended with a logout: a normal login still works.
    let s = Session::login(&options(port)).unwrap();
    assert_eq!(s.negotiated().auth, "CHAP");
}

#[test]
fn discovery_with_a_wrong_secret_is_refused() {
    let (port, _t, _dev) = start_target(512, 64 << 20);
    let mut o = options(port);
    o.chap = Some((USER.into(), b"not-the-secret-01".to_vec()));
    // Offered CHAP, this target chooses it for discovery too.
    match discover(&o) {
        Err(LoginError::Refused { class: 2, detail: 1 }) => {}
        other => panic!("{other:?}"),
    }
}
