//! The initiator against a scripted target, for what this repository's
//! target never does: its own pings, asynchronous events, rejects, a
//! command window of one, unit attentions, BUSY and short transfers.

use iscsi_initiator::scsi::{self, run};
use iscsi_initiator::{CommandError, Dir, LoginOptions, ScsiError, Session};
use iscsi_target::pdu::{self, op, Bhs, RESERVED_TAG};
use iscsi_target::text;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const IQN: &str = "iqn.2026-12.local.nasdisk:fake";

struct Fake {
    s: TcpStream,
    stat_sn: u32,
    exp_cmd_sn: u32,
    /// Commands the initiator may have outstanding.
    window: u32,
}

impl Fake {
    fn read(&mut self) -> io::Result<(Bhs, Vec<u8>)> {
        let b = pdu::read_bhs(&mut self.s)?;
        pdu::skip(&mut self.s, b.ahs_len())?;
        let mut d = vec![0u8; b.data_len()];
        pdu::read_data(&mut self.s, &mut d)?;
        if b.opcode() == op::SCSI_CMD && !b.is_immediate() {
            self.exp_cmd_sn = b.u32_at(24).wrapping_add(1);
        }
        Ok((b, d))
    }

    /// Fills StatSN (using one up if `advance`), ExpCmdSN and MaxCmdSN.
    fn seq(&mut self, b: &mut Bhs, advance: bool) {
        b.set_u32(24, self.stat_sn);
        if advance {
            self.stat_sn = self.stat_sn.wrapping_add(1);
        }
        b.set_u32(28, self.exp_cmd_sn);
        b.set_u32(32, self.exp_cmd_sn.wrapping_add(self.window).wrapping_sub(1));
    }

    fn send(&mut self, b: &Bhs, d: &[u8]) {
        pdu::write_pdu(&mut self.s, b, d).unwrap();
    }

    fn login(s: TcpStream, window: u32) -> Fake {
        let mut f = Fake { s, stat_sn: 1, exp_cmd_sn: 1, window };
        loop {
            let (req, data) = f.read().unwrap();
            assert_eq!(req.opcode(), op::LOGIN_REQ);
            let keys = text::parse(&data);
            let csg = (req.flags() >> 2) & 3;
            let mut answer: Vec<(String, String)> = Vec::new();
            for (k, v) in &keys {
                match k.as_str() {
                    "AuthMethod" => answer.push((k.clone(), "None".into())),
                    "MaxRecvDataSegmentLength" => answer.push((k.clone(), "262144".into())),
                    "InitiatorName" | "SessionType" | "TargetName" => {}
                    _ if csg == 1 => answer.push((k.clone(), v.clone())),
                    _ => {}
                }
            }
            f.exp_cmd_sn = req.u32_at(24);
            let mut r = Bhs::new(op::LOGIN_RSP);
            r.set_flags(req.flags() & 0x8f);
            r.0[8..14].copy_from_slice(&req.0[8..14]);
            let done = req.flags() & 0x80 != 0 && req.flags() & 3 == 3;
            if done {
                r.set_u16(14, 1);
            }
            r.set_itt(req.itt());
            f.seq(&mut r, true);
            let d = text::encode(&answer);
            r.set_data_len(d.len());
            f.send(&r, &d);
            if done {
                return f;
            }
        }
    }

    fn scsi_response(&mut self, itt: u32, status: u8, sense: &[u8]) {
        let mut b = Bhs::new(op::SCSI_RSP);
        b.set_flags(0x80);
        b.set_itt(itt);
        self.seq(&mut b, true);
        b.set_u8(3, status);
        let mut d = Vec::new();
        if !sense.is_empty() {
            d.extend_from_slice(&(sense.len() as u16).to_be_bytes());
            d.extend_from_slice(sense);
        }
        b.set_data_len(d.len());
        self.send(&b, &d);
    }

    fn data_in_with_status(&mut self, itt: u32, data: &[u8], underflow: u32) {
        let mut b = Bhs::new(op::DATA_IN);
        b.set_flags(0x80 | 0x01 | if underflow > 0 { 0x02 } else { 0 });
        b.set_itt(itt);
        b.set_u32(20, RESERVED_TAG);
        self.seq(&mut b, true);
        b.set_u32(44, underflow);
        b.set_data_len(data.len());
        self.send(&b, data);
    }

    fn ping(&mut self, ttt: u32, data: &[u8]) {
        let mut b = Bhs::new(op::NOP_IN);
        b.set_flags(0x80);
        b.set_itt(RESERVED_TAG);
        b.set_u32(20, ttt);
        self.seq(&mut b, false);
        b.set_data_len(data.len());
        self.send(&b, data);
    }

    fn async_event(&mut self, event: u8) {
        let mut b = Bhs::new(op::ASYNC_MSG);
        b.set_flags(0x80);
        b.set_itt(RESERVED_TAG);
        self.seq(&mut b, true);
        b.set_u8(36, event);
        b.set_u16(40, 2); // Time2Wait
        self.send(&b, &[]);
    }

    fn reject(&mut self, reason: u8, rejected: &Bhs) {
        let mut b = Bhs::new(op::REJECT);
        b.set_flags(0x80);
        b.set_u8(2, reason);
        b.set_itt(RESERVED_TAG);
        self.seq(&mut b, true);
        b.set_data_len(48);
        self.send(&b, &rejected.0);
    }
}

fn sense(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
    let mut s = vec![0u8; 18];
    s[0] = 0x70;
    s[2] = key;
    s[7] = 10;
    s[12] = asc;
    s[13] = ascq;
    s
}

/// Starts a fake target that logs one initiator in and then runs `script`;
/// returns the options to log in with and the script's thread.
fn fake(window: u32, script: impl FnOnce(&mut Fake) + Send + 'static) -> (LoginOptions, thread::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let h = thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        let mut f = Fake::login(s, window);
        script(&mut f);
    });
    let mut o = LoginOptions::new(format!("127.0.0.1:{port}"), IQN, "iqn.2026-12.local.nasdisk:fake-initiator");
    o.login_timeout = Duration::from_secs(5);
    o.command_timeout = Duration::from_secs(10);
    (o, h)
}

const TUR: [u8; 6] = [0; 6];

#[test]
fn the_targets_pings_are_answered() {
    let (o, h) = fake(8, |f| {
        f.ping(0x77, b"hello");
        let mut answered = false;
        let mut ran = false;
        while !(answered && ran) {
            let (b, d) = f.read().unwrap();
            match b.opcode() {
                op::NOP_OUT => {
                    assert!(b.is_immediate());
                    assert_eq!(b.itt(), RESERVED_TAG);
                    assert_eq!(b.u32_at(20), 0x77);
                    assert_eq!(d, b"hello");
                    answered = true;
                }
                op::SCSI_CMD => {
                    f.scsi_response(b.itt(), 0, &[]);
                    ran = true;
                }
                x => panic!("opcode {x:#04x}"),
            }
        }
        // Until the initiator closes the connection.
        while f.read().is_ok() {}
    });
    let s = Session::login(&o).unwrap();
    assert_eq!(s.negotiated().auth, "None");
    scsi::test_unit_ready(&s).unwrap();
    assert_eq!(s.stats().target_pings, 1);
    assert!(s.closed().is_none());
    s.close("done");
    h.join().unwrap();
}

#[test]
fn a_logout_request_ends_the_session() {
    let (o, h) = fake(8, |f| {
        let (b, _) = f.read().unwrap();
        assert_eq!(b.opcode(), op::SCSI_CMD);
        f.async_event(1);
        // The initiator closes the connection.
        assert!(f.read().is_err());
    });
    let s = Session::login(&o).unwrap();
    let e = s.command(&TUR, Dir::None).unwrap_err();
    h.join().unwrap();
    match e {
        CommandError::Closed(why) => assert!(why.contains("logout"), "{why}"),
        e => panic!("{e}"),
    }
    assert_eq!(s.stats().async_events.len(), 1);
    assert_eq!(s.stats().async_events[0].event, 1);
}

#[test]
fn a_rejected_command_fails_alone() {
    let (o, h) = fake(8, |f| {
        let (b, _) = f.read().unwrap();
        f.reject(0x09, &b);
        let (b, _) = f.read().unwrap();
        f.scsi_response(b.itt(), 0, &[]);
    });
    let s = Session::login(&o).unwrap();
    assert_eq!(s.command(&TUR, Dir::None).unwrap_err(), CommandError::Rejected(0x09));
    assert!(s.closed().is_none());
    s.command(&TUR, Dir::None).unwrap();
    h.join().unwrap();
    assert_eq!(s.stats().rejects, 1);
}

#[test]
fn the_command_window_is_kept() {
    let (tx, rx) = mpsc::channel();
    let (o, h) = fake(1, move |f| {
        f.s.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
        for _ in 0..4 {
            let (b, _) = f.read().unwrap();
            assert_eq!(b.opcode(), op::SCSI_CMD);
            // With a window of one, nothing else may come before we answer.
            let next = f.read();
            let early = matches!(next, Ok((ref nb, _)) if nb.opcode() == op::SCSI_CMD);
            tx.send(early).unwrap();
            f.scsi_response(b.itt(), 0, &[]);
        }
    });
    let s = std::sync::Arc::new(Session::login(&o).unwrap());
    assert_eq!(s.negotiated().cmd_window, 1);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let s = s.clone();
            thread::spawn(move || s.command(&TUR, Dir::None).map(|_| ()))
        })
        .collect();
    for t in threads {
        t.join().unwrap().unwrap();
    }
    h.join().unwrap();
    assert!(rx.iter().all(|early| !early), "a command came while the window was closed");
}

#[test]
fn attentions_and_busy_are_retried_and_errors_are_described() {
    let (o, h) = fake(8, |f| {
        // TEST UNIT READY: two unit attentions, then good.
        for answer in 0..3 {
            let (b, _) = f.read().unwrap();
            match answer {
                0 => f.scsi_response(b.itt(), 2, &sense(6, 0x29, 0x07)),
                1 => f.scsi_response(b.itt(), 2, &sense(6, 0x2a, 0x09)),
                _ => f.scsi_response(b.itt(), 0, &[]),
            }
        }
        // A read: BUSY twice, then a medium error.
        for answer in 0..3 {
            let (b, _) = f.read().unwrap();
            match answer {
                0 | 1 => f.scsi_response(b.itt(), 0x08, &[]),
                _ => f.scsi_response(b.itt(), 2, &sense(3, 0x11, 0)),
            }
        }
        // A read that moves less than it was asked for.
        let (b, _) = f.read().unwrap();
        f.data_in_with_status(b.itt(), &[7u8; 512], 512);
    });
    let s = Session::login(&o).unwrap();
    scsi::test_unit_ready(&s).unwrap();
    let mut cdb = [0u8; 16];
    cdb[0] = 0x88;
    cdb[13] = 1;
    let e = run(&s, &cdb, || Dir::Read(512)).unwrap_err();
    assert!(e.to_string().contains("unrecovered read error"), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::Other);
    cdb[13] = 2;
    let c = run(&s, &cdb, || Dir::Read(1024)).unwrap();
    assert_eq!(c.residual, 512);
    h.join().unwrap();
    assert_eq!(s.stats().commands, 7);
}

#[test]
fn a_short_read_is_an_error_for_a_disk() {
    let (o, h) = fake(8, |f| loop {
        let Ok((b, _)) = f.read() else { return };
        match b.u8_at(32) {
            // READ(16): half of what was asked.
            0x88 => {
                let want = b.u32_at(20) as usize;
                f.data_in_with_status(b.itt(), &vec![9u8; want / 2], (want / 2) as u32);
            }
            _ => f.scsi_response(b.itt(), 0, &[]),
        }
    });
    let s = std::sync::Arc::new(Session::login(&o).unwrap());
    let info = iscsi_initiator::DiskInfo { block_size: 512, blocks: 1000, ..Default::default() };
    let disk = iscsi_initiator::Disk::with_info(s.clone(), info);
    let e = disk.read(0, &mut [0u8; 4096]).unwrap_err();
    assert!(matches!(e, ScsiError::Short { wanted: 4096, residual: 2048 }), "{e}");
    s.close("done");
    h.join().unwrap();
}
