//! Where a connection's time goes between the initiator and the disk:
//! pauses while the target has nothing to do, waits for the writer
//! thread, sends, and what the TCP stack reports (Windows). Also the TCP
//! test switches: quick acknowledgements and the send buffer size.
//!
//! The counters are cheap enough to stay on: a few clock reads and one
//! uncontended lock per command.

use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Buckets of a [`Hist`]: under 8 µs, then one per power of two up to
/// 131 ms, then everything longer.
pub const BUCKETS: usize = 16;

/// The bucket for `ns` nanoseconds.
fn bucket(ns: u64) -> usize {
    let us = ns / 1000;
    if us < 8 {
        return 0;
    }
    ((63 - us.leading_zeros()) as usize - 2).min(BUCKETS - 1)
}

/// Lower edge of bucket `i`, in microseconds.
fn floor_us(i: usize) -> u64 {
    if i == 0 {
        0
    } else {
        1 << (i + 2)
    }
}

/// A histogram of durations that any thread can add to.
#[derive(Default)]
pub struct Hist {
    buckets: [AtomicU64; BUCKETS],
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl Hist {
    pub fn record(&self, d: Duration) {
        let ns = d.as_nanos().min(u64::MAX as u128) as u64;
        self.buckets[bucket(ns)].fetch_add(1, Ordering::Relaxed);
        self.sum_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
    }

    /// The counts so far, and the longest duration since the previous
    /// snapshot (taking a snapshot resets it, so only one reader should).
    pub fn snapshot(&self) -> HistSnap {
        HistSnap {
            buckets: std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed)),
            sum_ns: self.sum_ns.load(Ordering::Relaxed),
            max_ns: self.max_ns.swap(0, Ordering::Relaxed),
        }
    }
}

/// A copy of a [`Hist`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistSnap {
    pub buckets: [u64; BUCKETS],
    pub sum_ns: u64,
    /// The longest since the snapshot before this one.
    pub max_ns: u64,
}

impl HistSnap {
    pub fn count(&self) -> u64 {
        self.buckets.iter().sum()
    }

    /// The growth since `earlier`; the maximum is this snapshot's.
    pub fn since(&self, earlier: &HistSnap) -> HistSnap {
        HistSnap {
            buckets: std::array::from_fn(|i| self.buckets[i].wrapping_sub(earlier.buckets[i])),
            sum_ns: self.sum_ns.wrapping_sub(earlier.sum_ns),
            max_ns: self.max_ns,
        }
    }

    /// How many took at least `us` microseconds, counted by whole buckets:
    /// those whose lower edge (8, 16, 32 ... µs) is at least `us`, so
    /// 16_000 counts from 16.384 ms.
    pub fn at_least_us(&self, us: u64) -> u64 {
        (0..BUCKETS).filter(|&i| floor_us(i) >= us).map(|i| self.buckets[i]).sum()
    }

    /// "n 1200, avg 0.150 ms, max 15.871 ms (1-2 ms x3, 8-16 ms x37)": the
    /// buckets from 1 ms up that are not empty.
    pub fn describe(&self) -> String {
        let n = self.count();
        if n == 0 {
            return "n 0".into();
        }
        let mut s = format!("n {}, avg {}, max {}", n, ms(self.sum_ns / n), ms(self.max_ns));
        let slow: Vec<String> = (8..BUCKETS)
            .filter(|&i| self.buckets[i] > 0)
            .map(|i| {
                let lo = floor_us(i) / 1000;
                if i == BUCKETS - 1 {
                    format!("{}+ ms x{}", lo, self.buckets[i])
                } else {
                    format!("{}-{} ms x{}", lo, floor_us(i + 1) / 1000, self.buckets[i])
                }
            })
            .collect();
        if !slow.is_empty() {
            s += &format!(" ({})", slow.join(", "));
        }
        s
    }
}

fn ms(ns: u64) -> String {
    format!("{:.3} ms", ns as f64 / 1e6)
}

/// Counters every connection of a target adds to.
#[derive(Default)]
pub struct WireCounters {
    /// Pauses while a connection had nothing to work on: from its last
    /// response being sent to the next command arriving.
    pub idle: Hist,
    /// From a response being queued to the writer thread picking it up.
    pub writer_wait: Hist,
    /// Each batch of responses the writer sends: from writing the first
    /// into the socket's buffer to the last having been handed to the
    /// socket.
    pub send: Hist,
    /// From a command being ready to run (it has arrived, with all of its
    /// data) to its response having been handed to the socket.
    pub turnaround: Hist,
    /// Read calls on the sockets.
    pub socket_reads: AtomicU64,
    /// SCSI command PDUs received.
    pub scsi_pdus: AtomicU64,
    /// Pings sent during pauses (see `TargetConfig::idle_ping`).
    pub pings: AtomicU64,
    /// From a ping being sent to the initiator's answer arriving.
    pub ping_answer: Hist,
    /// Of the answers, those that arrived before the pause's next command.
    pub ping_answer_first: AtomicU64,
    /// From a ping being sent to the pause's next command arriving.
    pub ping_to_command: Hist,
}

impl WireCounters {
    pub fn snapshot(&self) -> WireStats {
        WireStats {
            idle: self.idle.snapshot(),
            writer_wait: self.writer_wait.snapshot(),
            send: self.send.snapshot(),
            turnaround: self.turnaround.snapshot(),
            socket_reads: self.socket_reads.load(Ordering::Relaxed),
            scsi_pdus: self.scsi_pdus.load(Ordering::Relaxed),
            pings: self.pings.load(Ordering::Relaxed),
            ping_answer: self.ping_answer.snapshot(),
            ping_answer_first: self.ping_answer_first.load(Ordering::Relaxed),
            ping_to_command: self.ping_to_command.snapshot(),
        }
    }
}

/// A copy of [`WireCounters`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireStats {
    pub idle: HistSnap,
    pub writer_wait: HistSnap,
    pub send: HistSnap,
    pub turnaround: HistSnap,
    pub socket_reads: u64,
    pub scsi_pdus: u64,
    pub pings: u64,
    pub ping_answer: HistSnap,
    pub ping_answer_first: u64,
    pub ping_to_command: HistSnap,
}

impl WireStats {
    pub fn since(&self, earlier: &WireStats) -> WireStats {
        WireStats {
            idle: self.idle.since(&earlier.idle),
            writer_wait: self.writer_wait.since(&earlier.writer_wait),
            send: self.send.since(&earlier.send),
            turnaround: self.turnaround.since(&earlier.turnaround),
            socket_reads: self.socket_reads.wrapping_sub(earlier.socket_reads),
            scsi_pdus: self.scsi_pdus.wrapping_sub(earlier.scsi_pdus),
            pings: self.pings.wrapping_sub(earlier.pings),
            ping_answer: self.ping_answer.since(&earlier.ping_answer),
            ping_answer_first: self.ping_answer_first.wrapping_sub(earlier.ping_answer_first),
            ping_to_command: self.ping_to_command.since(&earlier.ping_to_command),
        }
    }

    /// One line part for a statistics line.
    pub fn describe(&self) -> String {
        let mut s = format!(
            "{} commands in {} socket reads; pauses with nothing to do: {}; command to response sent: {}; \
             responses waiting for the writer: {}; send batches: {}",
            self.scsi_pdus,
            self.socket_reads,
            self.idle.describe(),
            self.turnaround.describe(),
            self.writer_wait.describe(),
            self.send.describe()
        );
        if self.pings > 0 || self.ping_answer.count() > 0 || self.ping_to_command.count() > 0 {
            s += &format!(
                "; pings in pauses: {} sent; answers: {} ({} before the next command); ping to next command: {}",
                self.pings,
                self.ping_answer.describe(),
                self.ping_answer_first,
                self.ping_to_command.describe()
            );
        }
        s
    }
}

/// What the TCP stack reports about a connection (Windows' SIO_TCP_INFO).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpInfo {
    pub mss: u32,
    /// Smoothed and lowest round-trip time.
    pub rtt_us: u32,
    pub min_rtt_us: u32,
    pub bytes_in_flight: u32,
    pub cwnd: u32,
    pub snd_wnd: u32,
    pub rcv_wnd: u32,
    pub rcv_buf: u32,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub bytes_retrans: u32,
    pub fast_retrans: u32,
    pub dup_acks_in: u32,
    pub timeout_episodes: u32,
    /// Why sending paused (version 1 of the structure only): limited by
    /// the receiver's window, the congestion window, or the sender
    /// having nothing to send. Times in milliseconds.
    pub snd_lim: Option<SndLim>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SndLim {
    pub trans_rwin: u32,
    pub time_rwin_ms: u32,
    pub trans_cwnd: u32,
    pub time_cwnd_ms: u32,
    pub trans_snd: u32,
    pub time_snd_ms: u32,
}

impl TcpInfo {
    /// One line part: the current windows and round-trip time, and what
    /// grew since `before` (the connection's previous report, if any).
    pub fn describe(&self, before: Option<&TcpInfo>) -> String {
        let zero = TcpInfo::default();
        let b = before.unwrap_or(&zero);
        let mut s = format!(
            "TCP: RTT {:.3} ms (lowest {:.3}), MSS {}, send window {}, receive window {} (buffer {}), \
             congestion window {}, {} in flight; sent {}, received {}, retransmitted {} ({} fast), duplicate ACKs \
             {}, timeouts {}",
            self.rtt_us as f64 / 1000.0,
            self.min_rtt_us as f64 / 1000.0,
            self.mss,
            size(self.snd_wnd as u64),
            size(self.rcv_wnd as u64),
            size(self.rcv_buf as u64),
            size(self.cwnd as u64),
            size(self.bytes_in_flight as u64),
            size(self.bytes_out.wrapping_sub(b.bytes_out)),
            size(self.bytes_in.wrapping_sub(b.bytes_in)),
            size(self.bytes_retrans.wrapping_sub(b.bytes_retrans) as u64),
            self.fast_retrans.wrapping_sub(b.fast_retrans),
            self.dup_acks_in.wrapping_sub(b.dup_acks_in),
            self.timeout_episodes.wrapping_sub(b.timeout_episodes)
        );
        if let Some(l) = &self.snd_lim {
            let p = b.snd_lim.unwrap_or_default();
            s += &format!(
                "; sending held by the receiver's window {} ms ({} times), the congestion window {} ms ({} times), \
                 nothing to send {} ms",
                l.time_rwin_ms.wrapping_sub(p.time_rwin_ms),
                l.trans_rwin.wrapping_sub(p.trans_rwin),
                l.time_cwnd_ms.wrapping_sub(p.time_cwnd_ms),
                l.trans_cwnd.wrapping_sub(p.trans_cwnd),
                l.time_snd_ms.wrapping_sub(p.time_snd_ms)
            );
        }
        s
    }
}

/// "512 B", "64.0 KiB", "1.50 MiB".
fn size(b: u64) -> String {
    if b < 1024 {
        format!("{} B", b)
    } else if b < 1 << 20 {
        format!("{:.1} KiB", b as f64 / 1024.0)
    } else if b < 1 << 30 {
        format!("{:.2} MiB", b as f64 / (1u64 << 20) as f64)
    } else {
        format!("{:.2} GiB", b as f64 / (1u64 << 30) as f64)
    }
}

/// The TCP stack's statistics for a connection (Windows 10 1703 and
/// later; elsewhere `Unsupported`).
pub fn tcp_info(stream: &TcpStream) -> io::Result<TcpInfo> {
    sys::tcp_info(stream)
}

/// Turns on quick acknowledgements: every segment received is
/// acknowledged at once instead of after a second one or a timer. This is
/// SIO_TCP_SET_ACK_FREQUENCY, which Windows does not document; Cygwin
/// uses it for TCP_QUICKACK. Windows only.
pub fn set_quick_ack(stream: &TcpStream) -> io::Result<()> {
    sys::set_quick_ack(stream)
}

/// Sets the socket's send buffer (SO_SNDBUF), which also turns off
/// Windows' automatic sizing of it. Windows only.
pub fn set_send_buffer(stream: &TcpStream, bytes: usize) -> io::Result<()> {
    sys::set_send_buffer(stream, bytes)
}

/// The socket's send buffer size, as SO_SNDBUF reports it. Windows only.
pub fn send_buffer(stream: &TcpStream) -> io::Result<usize> {
    sys::send_buffer(stream)
}

#[cfg(not(windows))]
mod sys {
    use super::TcpInfo;
    use std::io;
    use std::net::TcpStream;

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "only on Windows")
    }

    pub fn tcp_info(_: &TcpStream) -> io::Result<TcpInfo> {
        Err(unsupported())
    }

    pub fn set_quick_ack(_: &TcpStream) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn set_send_buffer(_: &TcpStream, _: usize) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn send_buffer(_: &TcpStream) -> io::Result<usize> {
        Err(unsupported())
    }
}

#[cfg(windows)]
mod sys {
    use super::{SndLim, TcpInfo};
    use std::ffi::c_void;
    use std::io;
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;

    /// _WSAIORW(IOC_VENDOR, 39).
    const SIO_TCP_INFO: u32 = 0xD800_0027;
    /// _WSAIOW(IOC_VENDOR, 23).
    const SIO_TCP_SET_ACK_FREQUENCY: u32 = 0x9800_0017;
    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;

    /// TCP_INFO_v1 (mstcpip.h); TCP_INFO_v0 is its first 88 bytes.
    #[repr(C)]
    #[derive(Default)]
    struct TcpInfoV1 {
        state: i32,
        mss: u32,
        connection_time_ms: u64,
        timestamps_enabled: u8,
        rtt_us: u32,
        min_rtt_us: u32,
        bytes_in_flight: u32,
        cwnd: u32,
        snd_wnd: u32,
        rcv_wnd: u32,
        rcv_buf: u32,
        bytes_out: u64,
        bytes_in: u64,
        bytes_reordered: u32,
        bytes_retrans: u32,
        fast_retrans: u32,
        dup_acks_in: u32,
        timeout_episodes: u32,
        syn_retrans: u8,
        snd_lim_trans_rwin: u32,
        snd_lim_time_rwin: u32,
        snd_lim_bytes_rwin: u64,
        snd_lim_trans_cwnd: u32,
        snd_lim_time_cwnd: u32,
        snd_lim_bytes_cwnd: u64,
        snd_lim_trans_snd: u32,
        snd_lim_time_snd: u32,
        snd_lim_bytes_snd: u64,
    }

    /// TCP_INFO_v0 ends after `syn_retrans`, padded to 8 bytes; version
    /// 1's fields start there.
    const V0_SIZE: usize = 88;
    const _: () = assert!(std::mem::offset_of!(TcpInfoV1, syn_retrans) == 84);
    const _: () = assert!(std::mem::offset_of!(TcpInfoV1, snd_lim_trans_rwin) == V0_SIZE);
    const _: () = assert!(std::mem::size_of::<TcpInfoV1>() == 136);

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAIoctl(
            s: usize,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            routine: *const c_void,
        ) -> i32;
        fn setsockopt(s: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
        fn getsockopt(s: usize, level: i32, name: i32, value: *mut u8, len: *mut i32) -> i32;
        fn WSAGetLastError() -> i32;
    }

    fn socket(stream: &TcpStream) -> usize {
        stream.as_raw_socket() as usize
    }

    fn last_error() -> io::Error {
        // SAFETY: no arguments; reads the calling thread's last error.
        io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
    }

    /// WSAIoctl without overlapped I/O, which completes at once.
    fn ioctl(stream: &TcpStream, code: u32, input: &u32, out: *mut c_void, out_len: usize) -> io::Result<()> {
        let mut returned = 0u32;
        // SAFETY: `input` is a valid u32; `out` is valid for `out_len`
        // bytes or null with a length of 0.
        let r = unsafe {
            WSAIoctl(
                socket(stream),
                code,
                (input as *const u32).cast(),
                4,
                out,
                out_len as u32,
                &mut returned,
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if r == 0 {
            Ok(())
        } else {
            Err(last_error())
        }
    }

    pub fn tcp_info(stream: &TcpStream) -> io::Result<TcpInfo> {
        let mut v = TcpInfoV1::default();
        let out: *mut c_void = (&mut v as *mut TcpInfoV1).cast();
        // Version 1 needs Windows 10 build 20348 or later; version 0 is
        // enough for everything but the reasons sending paused.
        let v1 = ioctl(stream, SIO_TCP_INFO, &1, out, std::mem::size_of::<TcpInfoV1>()).is_ok();
        if !v1 {
            ioctl(stream, SIO_TCP_INFO, &0, out, V0_SIZE)?;
        }
        Ok(TcpInfo {
            mss: v.mss,
            rtt_us: v.rtt_us,
            min_rtt_us: v.min_rtt_us,
            bytes_in_flight: v.bytes_in_flight,
            cwnd: v.cwnd,
            snd_wnd: v.snd_wnd,
            rcv_wnd: v.rcv_wnd,
            rcv_buf: v.rcv_buf,
            bytes_out: v.bytes_out,
            bytes_in: v.bytes_in,
            bytes_retrans: v.bytes_retrans,
            fast_retrans: v.fast_retrans,
            dup_acks_in: v.dup_acks_in,
            timeout_episodes: v.timeout_episodes,
            snd_lim: v1.then_some(SndLim {
                trans_rwin: v.snd_lim_trans_rwin,
                time_rwin_ms: v.snd_lim_time_rwin,
                trans_cwnd: v.snd_lim_trans_cwnd,
                time_cwnd_ms: v.snd_lim_time_cwnd,
                trans_snd: v.snd_lim_trans_snd,
                time_snd_ms: v.snd_lim_time_snd,
            }),
        })
    }

    pub fn set_quick_ack(stream: &TcpStream) -> io::Result<()> {
        // 1 acknowledges every segment; 0 is Windows' default.
        ioctl(stream, SIO_TCP_SET_ACK_FREQUENCY, &1, std::ptr::null_mut(), 0)
    }

    pub fn set_send_buffer(stream: &TcpStream, bytes: usize) -> io::Result<()> {
        let v = i32::try_from(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too large"))?;
        // SAFETY: `v` is a valid i32 of the length given.
        let r = unsafe { setsockopt(socket(stream), SOL_SOCKET, SO_SNDBUF, (&v as *const i32).cast(), 4) };
        if r == 0 {
            Ok(())
        } else {
            Err(last_error())
        }
    }

    pub fn send_buffer(stream: &TcpStream) -> io::Result<usize> {
        let mut v = 0i32;
        let mut len = 4i32;
        // SAFETY: `v` is valid for `len` bytes.
        let r = unsafe { getsockopt(socket(stream), SOL_SOCKET, SO_SNDBUF, (&mut v as *mut i32).cast(), &mut len) };
        if r == 0 {
            Ok(v.max(0) as usize)
        } else {
            Err(last_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_powers_of_two() {
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(7_999), 0);
        assert_eq!(bucket(8_000), 1);
        assert_eq!(bucket(15_999), 1);
        assert_eq!(bucket(16_000), 2);
        assert_eq!(bucket(1_024_000), 8);
        assert_eq!(bucket(15_625_000), 11, "one Windows timer tick");
        assert_eq!(bucket(131_072_000), 15);
        assert_eq!(bucket(u64::MAX), 15);
        for i in 1..BUCKETS {
            assert_eq!(bucket(floor_us(i) * 1000), i);
            assert_eq!(bucket(floor_us(i) * 1000 - 1), i - 1);
        }
    }

    #[test]
    fn histograms_count_and_describe() {
        let h = Hist::default();
        let first = h.snapshot();
        for _ in 0..9 {
            h.record(Duration::from_millis(1));
        }
        h.record(Duration::from_millis(11));
        let s = h.snapshot().since(&first);
        assert_eq!(s.count(), 10);
        assert_eq!(s.at_least_us(8_192), 1);
        assert_eq!(s.at_least_us(64), 10);
        assert_eq!(s.max_ns, 11_000_000);
        assert_eq!(s.describe(), "n 10, avg 2.000 ms, max 11.000 ms (8-16 ms x1)");
        h.record(Duration::from_micros(1_500));
        assert!(h.snapshot().since(&first).describe().ends_with("(1-2 ms x1, 8-16 ms x1)"));
        // The maximum is per snapshot.
        h.record(Duration::from_micros(10));
        let later = h.snapshot();
        assert_eq!(later.since(&h.snapshot()).count(), 0);
        assert_eq!(later.max_ns, 10_000);
        assert_eq!(HistSnap::default().describe(), "n 0");
        let mut long = HistSnap::default();
        long.buckets[15] = 2;
        long.sum_ns = 400_000_000;
        long.max_ns = 250_000_000;
        assert_eq!(long.describe(), "n 2, avg 200.000 ms, max 250.000 ms (131+ ms x2)");
    }

    #[test]
    fn tcp_info_describes_growth() {
        let a = TcpInfo { bytes_out: 1000, timeout_episodes: 1, ..Default::default() };
        let b = TcpInfo {
            rtt_us: 50,
            bytes_out: 1000 + (3 << 20),
            timeout_episodes: 3,
            snd_lim: Some(SndLim { time_cwnd_ms: 12, trans_cwnd: 4, ..Default::default() }),
            ..Default::default()
        };
        let s = b.describe(Some(&a));
        assert!(s.starts_with("TCP: RTT 0.050 ms"), "{s}");
        assert!(s.contains("sent 3.00 MiB") && s.contains("timeouts 2"), "{s}");
        assert!(s.contains("the congestion window 12 ms (4 times)"), "{s}");
        assert!(!a.describe(None).contains("sending held"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_a_loopback_connection() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        set_quick_ack(&server).unwrap();
        set_send_buffer(&server, 4 << 20).unwrap();
        assert_eq!(send_buffer(&server).unwrap(), 4 << 20);
        server.write_all(&[7u8; 100_000]).unwrap();
        let mut got = vec![0u8; 100_000];
        client.read_exact(&mut got).unwrap();
        let info = tcp_info(&server).unwrap();
        assert!(info.bytes_out >= 100_000, "{info:?}");
        assert!(info.mss > 0, "{info:?}");
        assert!(info.snd_lim.is_some(), "Windows 11 has version 1: {info:?}");
    }
}
