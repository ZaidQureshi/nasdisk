//! `nasdisk probe-flush`: times plain writes, writes followed by a cache
//! flush, write-through (FUA) writes, and writes followed by a SYNCHRONIZE
//! CACHE command sent straight to the disk, on a raw disk.
//!
//! Write-back frees space in the SSD write log only after the NAS has made the
//! data durable, so it has to know that a flush really reaches the NAS's
//! disks. A flush that returns as fast as a plain write did not.
//!
//! Windows decides by itself whether a flush or a write-through request
//! becomes a SCSI command: it sends none to a disk that reports no volatile
//! write cache, or that the user marked as power protected. So the probe
//! first prints what Windows believes about the disk's cache and what the
//! disk's caching mode page says, and the `scsi-sync` mode bypasses Windows'
//! decision by sending SYNCHRONIZE CACHE(10) itself.
//!
//! Windows only. It writes 4 KiB blocks, 64 KiB apart, starting at
//! `--offset`, and so destroys whatever is there.

use crate::{parse_size, value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Write,
    Flush,
    WriteThrough,
    ScsiSync,
}

pub struct Opts {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub disk: u32,
    pub expect_size: u64,
    pub mode: Mode,
    pub count: usize,
    pub offset: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
const BLOCK: usize = 4096;
const STRIDE: u64 = 64 * 1024;

pub fn probe_flush(args: &[String]) -> Result<(), String> {
    let (mut disk, mut expect_size, mut mode) = (None, None, None);
    let mut count = 200usize;
    let mut offset = 1u64 << 30;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--disk" => disk = Some(value(&mut it, a)?.parse::<u32>().map_err(|_| "--disk needs a number")?),
            "--expect-size" => expect_size = Some(parse_size(value(&mut it, a)?)?),
            "--mode" => {
                mode = Some(match value(&mut it, a)? {
                    "write" => Mode::Write,
                    "flush" => Mode::Flush,
                    "write-through" => Mode::WriteThrough,
                    "scsi-sync" => Mode::ScsiSync,
                    m => return Err(format!("unknown --mode {m:?}")),
                })
            }
            "--count" => count = value(&mut it, a)?.parse().map_err(|_| "--count needs a number")?,
            "--offset" => offset = parse_size(value(&mut it, a)?)?,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let opts = Opts {
        disk: disk.ok_or("--disk is required")?,
        expect_size: expect_size.ok_or("--expect-size is required")?,
        mode: mode.ok_or("--mode is required")?,
        count: count.max(1),
        offset,
    };
    if opts.offset % STRIDE != 0 {
        return Err("--offset must be a multiple of 64K".into());
    }
    if opts.offset + opts.count as u64 * STRIDE > opts.expect_size {
        return Err("the writes would run past the end of the disk".into());
    }
    let mut lat = imp::run(&opts)?;
    lat.sort_by(f64::total_cmp);
    let pct = |p: f64| lat[((lat.len() - 1) as f64 * p).round() as usize];
    let avg = lat.iter().sum::<f64>() / lat.len() as f64;
    println!(
        "probe-flush mode={:?} count={} avg_us={:.0} p50_us={:.0} p99_us={:.0} max_us={:.0}",
        opts.mode,
        lat.len(),
        avg,
        pct(0.5),
        pct(0.99),
        lat[lat.len() - 1]
    );
    Ok(())
}

#[cfg(not(windows))]
mod imp {
    pub fn run(_: &super::Opts) -> Result<Vec<f64>, String> {
        Err("probe-flush runs on Windows only".into())
    }
}

#[cfg(windows)]
mod imp {
    use super::{Mode, Opts, BLOCK, STRIDE};
    use std::alloc::{alloc_zeroed, dealloc, Layout};
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::mem::{offset_of, size_of};
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    use std::time::Instant;

    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405c;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
    const IOCTL_SCSI_PASS_THROUGH_DIRECT: u32 = 0x0004_d014;
    const STORAGE_DEVICE_WRITE_CACHE_PROPERTY: u32 = 4;
    const PROPERTY_STANDARD_QUERY: u32 = 0;
    const SCSI_IOCTL_DATA_IN: u8 = 1;
    const SCSI_IOCTL_DATA_UNSPECIFIED: u8 = 2;

    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(
            device: *mut c_void,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    /// DeviceIoControl with buffered input and output.
    ///
    /// # Safety
    /// `inp` and `out` must point to `in_len` and `out_len` valid bytes (or
    /// be null with a zero length), as the control code expects.
    unsafe fn ioctl(
        f: &File,
        code: u32,
        inp: *const c_void,
        in_len: usize,
        out: *mut c_void,
        out_len: usize,
    ) -> std::io::Result<u32> {
        let mut returned: u32 = 0;
        let ok = DeviceIoControl(
            f.as_raw_handle(),
            code,
            inp,
            in_len as u32,
            out,
            out_len as u32,
            &mut returned,
            null_mut(),
        );
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(returned)
    }

    fn disk_length(f: &File) -> std::io::Result<u64> {
        let mut len: i64 = 0;
        // SAFETY: GET_LENGTH_INFORMATION is one LARGE_INTEGER; no input.
        unsafe { ioctl(f, IOCTL_DISK_GET_LENGTH_INFO, null(), 0, &mut len as *mut i64 as *mut c_void, 8)? };
        Ok(len as u64)
    }

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional: [u8; 4],
    }

    /// STORAGE_WRITE_CACHE_PROPERTY: what Windows believes about the cache.
    #[repr(C)]
    #[derive(Default)]
    struct WriteCacheProperty {
        version: u32,
        size: u32,
        cache_type: u32,
        enabled: u32,
        changeable: u32,
        write_through_supported: u32,
        flush_supported: u8,
        user_power_protection: u8,
        nv_cache_enabled: u8,
    }

    fn windows_cache_view(f: &File) -> Result<String, String> {
        let q = StoragePropertyQuery {
            property_id: STORAGE_DEVICE_WRITE_CACHE_PROPERTY,
            query_type: PROPERTY_STANDARD_QUERY,
            additional: [0; 4],
        };
        let mut p = WriteCacheProperty::default();
        // SAFETY: both buffers are the structures the control code expects.
        let n = unsafe {
            ioctl(
                f,
                IOCTL_STORAGE_QUERY_PROPERTY,
                &q as *const StoragePropertyQuery as *const c_void,
                size_of::<StoragePropertyQuery>(),
                &mut p as *mut WriteCacheProperty as *mut c_void,
                size_of::<WriteCacheProperty>(),
            )
        }
        .map_err(|e| e.to_string())?;
        if (n as usize) < size_of::<WriteCacheProperty>() - 1 {
            return Err(format!("short answer ({n} bytes)"));
        }
        let tri = |v: u32| match v {
            1 => "no",
            2 => "yes",
            _ => "unknown",
        };
        let kind = match p.cache_type {
            1 => "none",
            2 => "write-back",
            3 => "write-through",
            _ => "unknown",
        };
        let _ = (p.version, p.size);
        Ok(format!(
            "type {kind}, enabled {}, changeable {}, FUA supported {}, flush supported {}, \
             user says power protected {}, NV cache {}",
            tri(p.enabled),
            tri(p.changeable),
            tri(p.write_through_supported),
            p.flush_supported != 0,
            p.user_power_protection != 0,
            p.nv_cache_enabled != 0
        ))
    }

    /// SCSI_PASS_THROUGH_DIRECT, followed by room for sense data.
    #[repr(C)]
    struct PassThrough {
        length: u16,
        scsi_status: u8,
        path_id: u8,
        target_id: u8,
        lun: u8,
        cdb_length: u8,
        sense_info_length: u8,
        data_in: u8,
        data_transfer_length: u32,
        timeout_value: u32,
        data_buffer: *mut c_void,
        sense_info_offset: u32,
        cdb: [u8; 16],
    }

    #[repr(C)]
    struct PassThroughWithSense {
        spt: PassThrough,
        sense: [u8; 32],
    }

    // The layouts Windows expects on 64-bit systems.
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<PassThrough>() == 56);
        assert!(offset_of!(PassThrough, data_transfer_length) == 12);
        assert!(offset_of!(PassThrough, data_buffer) == 24);
        assert!(offset_of!(PassThrough, cdb) == 36);
        assert!(size_of::<StoragePropertyQuery>() == 12);
        assert!(size_of::<WriteCacheProperty>() == 28);
        assert!(offset_of!(WriteCacheProperty, flush_supported) == 24);
    };

    /// Sends `cdb` to the disk, bypassing the disk driver's own handling.
    /// `data` must be sector aligned. Returns the bytes transferred.
    fn scsi(f: &File, cdb: &[u8], data: Option<&mut [u8]>, direction: u8) -> Result<usize, String> {
        let (buf, len) = match data {
            Some(d) => (d.as_mut_ptr() as *mut c_void, d.len() as u32),
            None => (null_mut(), 0),
        };
        let mut c = [0u8; 16];
        c[..cdb.len()].copy_from_slice(cdb);
        let mut s = PassThroughWithSense {
            spt: PassThrough {
                length: size_of::<PassThrough>() as u16,
                scsi_status: 0,
                path_id: 0,
                target_id: 0,
                lun: 0,
                cdb_length: cdb.len() as u8,
                sense_info_length: 32,
                data_in: direction,
                data_transfer_length: len,
                timeout_value: 60,
                data_buffer: buf,
                sense_info_offset: offset_of!(PassThroughWithSense, sense) as u32,
                cdb: c,
            },
            sense: [0; 32],
        };
        let size = size_of::<PassThroughWithSense>();
        let p = &mut s as *mut PassThroughWithSense as *mut c_void;
        // SAFETY: `s` is a SCSI_PASS_THROUGH_DIRECT with its sense buffer,
        // used as both input and output; `buf` (if any) stays valid and
        // unaliased for the call.
        unsafe { ioctl(f, IOCTL_SCSI_PASS_THROUGH_DIRECT, p, size, p, size) }
            .map_err(|e| format!("SCSI pass-through of opcode {:#04x} failed: {e}", cdb[0]))?;
        if s.spt.scsi_status != 0 {
            let k = &s.sense;
            let (key, asc, ascq) = if k[0] & 0x7f >= 0x72 { (k[1], k[2], k[3]) } else { (k[2], k[12], k[13]) };
            return Err(format!(
                "opcode {:#04x}: SCSI status {:#04x}, sense key {:#x}, ASC/ASCQ {asc:#04x}/{ascq:#04x}",
                cdb[0],
                s.spt.scsi_status,
                key & 0x0f
            ));
        }
        Ok(s.spt.data_transfer_length as usize)
    }

    /// The disk's own answer: the caching mode page and the DPOFUA bit.
    fn device_cache_view(f: &File) -> Result<String, String> {
        let mut buf = Aligned::new(4096);
        let alloc = 252usize;
        // MODE SENSE(10), DBD, current values of page 0x08 (caching).
        let cdb = [0x5a, 0x08, 0x08, 0, 0, 0, 0, 0, alloc as u8, 0];
        let n = scsi(f, &cdb, Some(&mut buf.as_mut_slice()[..alloc]), SCSI_IOCTL_DATA_IN)?;
        let d = &buf.as_mut_slice()[..n];
        if d.len() < 8 {
            return Err(format!("short MODE SENSE answer ({n} bytes)"));
        }
        let dpofua = d[3] & 0x10 != 0;
        let page = 8 + u16::from_be_bytes([d[6], d[7]]) as usize;
        if d.len() < page + 3 || d[page] & 0x3f != 0x08 {
            return Err(format!("no caching page in the MODE SENSE answer ({n} bytes)"));
        }
        let wce = d[page + 2] & 0x04 != 0;
        let rcd = d[page + 2] & 0x01 != 0;
        Ok(format!("WCE {}, RCD {}, DPOFUA {}", wce as u8, rcd as u8, dpofua as u8))
    }

    /// A sector-aligned buffer, as unbuffered I/O requires.
    struct Aligned {
        ptr: *mut u8,
        layout: Layout,
    }

    impl Aligned {
        fn new(size: usize) -> Aligned {
            let layout = Layout::from_size_align(size, 4096).unwrap();
            // SAFETY: the layout has a nonzero size.
            let ptr = unsafe { alloc_zeroed(layout) };
            assert!(!ptr.is_null(), "out of memory");
            Aligned { ptr, layout }
        }

        fn as_mut_slice(&mut self) -> &mut [u8] {
            // SAFETY: ptr points to layout.size() initialized bytes we own.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
        }
    }

    impl Drop for Aligned {
        fn drop(&mut self) {
            // SAFETY: allocated in `new` with the same layout.
            unsafe { dealloc(self.ptr, self.layout) }
        }
    }

    pub fn run(o: &Opts) -> Result<Vec<f64>, String> {
        let path = format!(r"\\.\PhysicalDrive{}", o.disk);
        let mut flags = FILE_FLAG_NO_BUFFERING;
        if o.mode == Mode::WriteThrough {
            flags |= FILE_FLAG_WRITE_THROUGH;
        }
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(flags)
            .open(&path)
            .map_err(|e| format!("cannot open {path}: {e}"))?;
        let len = disk_length(&f).map_err(|e| format!("cannot read the size of {path}: {e}"))?;
        if len != o.expect_size {
            return Err(format!("refusing: {path} has {len} bytes, expected {}", o.expect_size));
        }
        match windows_cache_view(&f) {
            Ok(v) => println!("windows-cache {v}"),
            Err(e) => println!("windows-cache unavailable: {e}"),
        }
        match device_cache_view(&f) {
            Ok(v) => println!("device-cache {v}"),
            Err(e) => println!("device-cache unavailable: {e}"),
        }
        let mut buf = Aligned::new(BLOCK);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(o.disk);
        let mut lat = Vec::with_capacity(o.count);
        for i in 0..o.count {
            // Fresh, incompressible content for every write.
            for word in buf.as_mut_slice().chunks_exact_mut(8) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                word.copy_from_slice(&seed.to_le_bytes());
            }
            let off = o.offset + i as u64 * STRIDE;
            let t = Instant::now();
            let n = f.seek_write(buf.as_mut_slice(), off).map_err(|e| format!("write at {off} failed: {e}"))?;
            if n != BLOCK {
                return Err(format!("short write at {off}: {n} bytes"));
            }
            match o.mode {
                Mode::Flush => f.sync_all().map_err(|e| format!("flush failed: {e}"))?,
                Mode::ScsiSync => {
                    // SYNCHRONIZE CACHE(10) for the whole disk, not immediate.
                    scsi(&f, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], None, SCSI_IOCTL_DATA_UNSPECIFIED)?;
                }
                Mode::Write | Mode::WriteThrough => {}
            }
            lat.push(t.elapsed().as_secs_f64() * 1e6);
        }
        Ok(lat)
    }
}
