//! `nas-find`: what a NAS offers over iSCSI, for setting a drive up. It asks
//! the portal which targets it has (a discovery session), logs in to each
//! and says what its LUN 0 is: its size and serial number, and whether it
//! is blank, already a nasdisk volume (with its label), or holds other
//! data.
//!
//! It only reads, and needs no administrator rights: on every system it
//! uses nasdisk's own initiator, under the iSCSI name this computer logs in
//! with (on Windows the Windows initiator's name, which a NAS target may be
//! set to admit; on Linux and macOS nasdisk's own), with a random ISID, so
//! that it never ends a session of a running drive. The CHAP secret comes
//! on standard input, never on the command line.

use crate::admin::fmt_size;
use crate::json::{obj, Json};
use iscsi_initiator::{discover, Disk, DiskInfo, LoginError, LoginOptions, Session};
use nasdisk_engine::format::{self, ImageHeader, ImageState, HEADER_SIZE, IMAGE_HEADER_OFFSETS};
use std::io::BufRead;
use std::sync::Arc;
use std::time::Duration;

/// What one target's LUN 0 holds.
#[derive(Debug, PartialEq)]
pub(crate) enum Contents {
    /// Zeros where a partition table, a file system or a nasdisk header
    /// would be.
    Blank,
    Nasdisk(ImageHeader),
    /// Something else, as far as can be told: "an NTFS file system".
    Other(String),
}

/// A target and its LUN 0.
pub(crate) struct Found {
    pub target: String,
    pub addresses: Vec<String>,
    pub volume: Result<(DiskInfo, Contents), String>,
}

/// The iSCSI name to log in with: on Windows the Windows initiator's (or
/// its usual form, if the initiator cannot say), else nasdisk's own.
pub(crate) fn initiator_name() -> String {
    #[cfg(windows)]
    {
        match nasdisk_engine::win::initiator_node_name() {
            Ok(n) if !n.is_empty() => n,
            _ => format!(
                "iqn.1991-05.com.microsoft:{}",
                std::env::var("COMPUTERNAME").unwrap_or_default().to_ascii_lowercase()
            ),
        }
    }
    #[cfg(not(windows))]
    {
        crate::nas_iscsi::default_initiator_name()
    }
}

/// Why a login failed, in the words of someone setting a drive up.
fn login_problem(o: &LoginOptions, e: &LoginError) -> String {
    match e {
        LoginError::Refused { class: 2, detail: 1 } if o.chap.is_none() => {
            "the NAS asks for a CHAP user name and secret: enter the ones set on the NAS target".into()
        }
        LoginError::Refused { class: 2, detail: 1 } => {
            "the NAS refused the CHAP user name and secret (check them against the NAS target's CHAP settings)".into()
        }
        LoginError::Refused { class: 2, detail: 2 | 3 } => format!(
            "the NAS does not let this computer in: allow the initiator {} on the NAS target (on TrueNAS: the \
             target's initiator group)",
            o.initiator
        ),
        LoginError::Refused { .. } => e.to_string(),
        LoginError::Io(x) if x.kind() == std::io::ErrorKind::WouldBlock || x.kind() == std::io::ErrorKind::TimedOut => {
            format!("no answer within {} s", o.login_timeout.as_secs())
        }
        _ => e.to_string(),
    }
}

/// Looks at every target `o.portal` offers.
pub(crate) fn find(o: &LoginOptions) -> Result<Vec<Found>, String> {
    let targets =
        discover(o).map_err(|e| format!("cannot ask {} for its volumes: {}", o.portal, login_problem(o, &e)))?;
    let probes: Vec<_> = targets
        .into_iter()
        .map(|t| {
            let mut to = o.clone();
            to.target = t.name.clone();
            to.isid = iscsi_initiator::random_isid();
            std::thread::spawn(move || Found { volume: probe(&to), target: t.name, addresses: t.addresses })
        })
        .collect();
    let mut found: Vec<Found> =
        probes.into_iter().map(|h| h.join().unwrap_or_else(|_| panic!("a probe panicked"))).collect();
    found.sort_by(|a, b| a.target.cmp(&b.target));
    Ok(found)
}

/// Logs in to one target and reads what its LUN 0 is (only reads).
fn probe(o: &LoginOptions) -> Result<(DiskInfo, Contents), String> {
    let s = Arc::new(Session::login(o).map_err(|e| format!("cannot log in: {}", login_problem(o, &e)))?);
    s.logout_on_drop(Duration::from_secs(2));
    let info = DiskInfo::probe(&s).map_err(|e| format!("cannot read what LUN 0 is: {e}"))?;
    if !info.block_size.is_power_of_two() || !(512..=4096).contains(&info.block_size) {
        let c = Contents::Other(format!("{}-byte blocks, which nasdisk cannot use", info.block_size));
        return Ok((info, c));
    }
    let disk = Disk::with_info(s, info.clone());
    let read = |off: u64, len: usize| -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; len];
        disk.read(off, &mut b).map_err(|e| format!("cannot read the volume at {off}: {e}"))?;
        Ok(b)
    };
    let size = info.size();
    if size < 2 << 20 {
        return Ok((info, Contents::Other(format!("too small ({})", fmt_size(size)))));
    }
    let first = read(0, 1 << 20)?;
    let copies = [IMAGE_HEADER_OFFSETS[0], IMAGE_HEADER_OFFSETS[1]]
        .map(|at| ImageHeader::decode(&first[at as usize..at as usize + HEADER_SIZE]));
    if copies.iter().any(|c| c.is_ok()) {
        if let Ok(ImageState::Formatted { header, .. }) = format::pick_image(copies) {
            return Ok((info, Contents::Nasdisk(header)));
        }
    }
    // A GPT keeps a copy of itself in the last sectors.
    let last = read((size - (1 << 20)) / info.block_size as u64 * info.block_size as u64, 1 << 20)?;
    let contents = if first.iter().chain(last.iter()).all(|&b| b == 0) {
        Contents::Blank
    } else {
        Contents::Other(what_is(&first, info.block_size as usize))
    };
    Ok((info, contents))
}

/// A guess at what a volume holds, from its first MiB.
pub(crate) fn what_is(first: &[u8], block: usize) -> String {
    let at = |off: usize, magic: &[u8]| first.get(off..off + magic.len()) == Some(magic);
    let what = if at(block, b"EFI PART") {
        "a GPT partition table"
    } else if at(3, b"NTFS    ") {
        "an NTFS file system"
    } else if at(3, b"EXFAT   ") {
        "an exFAT file system"
    } else if at(1024 + 56, &[0x53, 0xef]) {
        "an ext2, ext3 or ext4 file system"
    } else if at(0, b"XFSB") {
        "an XFS file system"
    } else if at(32, b"NXSB") {
        "an APFS container"
    } else if at(1024, b"H+") || at(1024, b"HX") {
        "an HFS+ file system"
    } else if at(510, &[0x55, 0xaa]) {
        "an MBR partition table or a FAT file system"
    } else {
        "data"
    };
    what.to_string()
}

fn contents_json(c: &Contents) -> Json {
    match c {
        Contents::Blank => obj().add("kind", "blank"),
        Contents::Nasdisk(h) => obj()
            .add("kind", "nasdisk")
            .add("label", h.label.as_str())
            .add("uuid", h.image_uuid.to_string())
            .add("virtual_size_bytes", h.virtual_size)
            .add("dirty", h.flags & format::IMAGE_DIRTY != 0)
            .add("last_attached_unix", h.attached),
        Contents::Other(what) => obj().add("kind", "other").add("what", what.as_str()),
    }
}

fn describe(c: &Contents) -> String {
    match c {
        Contents::Blank => "blank".into(),
        Contents::Nasdisk(h) if h.label.is_empty() => "a nasdisk volume".into(),
        Contents::Nasdisk(h) => format!("a nasdisk volume, labelled {:?}", h.label),
        Contents::Other(what) => format!("holds other data ({what})"),
    }
}

pub fn nas_find(args: &[String]) -> Result<(), String> {
    let (mut portal, mut chap_user, mut initiator, mut as_json) = (None, None, None, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--portal" => portal = Some(crate::value(&mut it, a)?.to_string()),
            "--chap-user" => chap_user = Some(crate::value(&mut it, a)?.to_string()),
            "--initiator" => initiator = Some(crate::value(&mut it, a)?.to_string()),
            "--json" => as_json = true,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    let portal = portal.ok_or("--portal ADDRESS[:PORT] is required")?;
    let initiator = initiator.unwrap_or_else(initiator_name);
    let mut o = LoginOptions::new(portal.trim(), "", initiator);
    o.login_timeout = Duration::from_secs(10);
    o.command_timeout = Duration::from_secs(30);
    if let Some(user) = chap_user {
        o.chap = Some((user, read_secret()?));
    }
    let found = find(&o)?;
    if as_json {
        let volumes: Vec<Json> = found
            .iter()
            .map(|f| {
                let v = obj().add("target", f.target.as_str()).add("addresses", f.addresses.clone());
                match &f.volume {
                    Ok((info, c)) => v
                        .add("size_bytes", info.size())
                        .add("block_size", info.block_size)
                        .add("serial", info.serial.clone())
                        .add("vendor", info.vendor.as_str())
                        .add("product", info.product.as_str())
                        .add("thin", info.unmap)
                        .add("contents", contents_json(c)),
                    Err(e) => v.add("error", e.as_str()),
                }
            })
            .collect();
        let out = obj()
            .add("portal", iscsi_initiator_portal(&o.portal))
            .add("initiator", o.initiator.as_str())
            .add("volumes", volumes);
        print!("{}", out.pretty());
        return Ok(());
    }
    println!("{} offers {} target(s); this computer logs in as {}.", o.portal, found.len(), o.initiator);
    for f in &found {
        match &f.volume {
            Ok((info, c)) => println!(
                "  {}: {}, serial {}, {}{}",
                f.target,
                fmt_size(info.size()),
                info.serial.as_deref().unwrap_or("?"),
                describe(c),
                if info.unmap { "" } else { " (not thin: deleted files will not free space on the NAS)" }
            ),
            Err(e) => println!("  {}: {e}", f.target),
        }
    }
    Ok(())
}

/// `host:port`, as the login uses it.
fn iscsi_initiator_portal(p: &str) -> String {
    let p = p.trim();
    if p.starts_with('[') {
        if p.contains("]:") {
            p.into()
        } else {
            format!("{p}:3260")
        }
    } else if p.matches(':').count() == 1 {
        p.into()
    } else if p.contains(':') {
        format!("[{p}]:3260")
    } else {
        format!("{p}:3260")
    }
}

/// The CHAP secret: the first line of standard input.
fn read_secret() -> Result<Vec<u8>, String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| format!("cannot read the CHAP secret: {e}"))?;
    let secret = line.trim_end_matches(['\r', '\n']);
    if secret.is_empty() {
        return Err("with --chap-user, the CHAP secret comes on standard input (one line)".into());
    }
    Ok(secret.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ramdisk::RamDisk;
    use iscsi_target::chap::ChapCredentials;
    use iscsi_target::{BlockDevice, Target, TargetConfig};
    use nasdisk_engine::{ImageParams, MemStorage, Storage, Uuid};
    use std::net::TcpListener;

    const SIZE: u64 = 64 << 20;

    /// One of this repository's targets serving `dev`, with CHAP.
    fn serve(dev: Arc<RamDisk>, iqn: &str, serial: &str) -> u16 {
        iscsi_target::logging::set_level(iscsi_target::logging::ERROR);
        let mut cfg = TargetConfig::new(iqn, serial);
        cfg.chap = Some(ChapCredentials { user: "tester".into(), secret: b"test-secret-0001".to_vec() });
        let target = Target::new(cfg, dev);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || iscsi_target::serve(l, target));
        port
    }

    fn options(port: u16) -> LoginOptions {
        let mut o = LoginOptions::new(format!("127.0.0.1:{port}"), "", "iqn.2026-12.local.nasdisk.client:test");
        o.chap = Some(("tester".into(), b"test-secret-0001".to_vec()));
        o.login_timeout = Duration::from_secs(5);
        o
    }

    fn found(dev: Arc<RamDisk>) -> Found {
        let port = serve(dev, "iqn.2026-12.local.nasdisk:find", "FINDSERIAL01");
        let mut f = find(&options(port)).unwrap();
        assert_eq!(f.len(), 1);
        let f = f.remove(0);
        assert_eq!(f.target, "iqn.2026-12.local.nasdisk:find");
        assert_eq!(f.addresses.len(), 1);
        f
    }

    #[test]
    fn a_blank_volume() {
        let (info, c) = found(Arc::new(RamDisk::new(SIZE, 512, 3))).volume.unwrap();
        assert_eq!(info.size(), SIZE);
        assert_eq!(info.serial.as_deref(), Some("FINDSERIAL01"));
        assert_eq!(c, Contents::Blank);
    }

    #[test]
    fn a_nasdisk_volume() {
        // Format a volume in memory, then copy its first MiB over.
        let mem = MemStorage::new(SIZE, 512);
        let p = ImageParams {
            image_uuid: Uuid::from_random([7; 16]),
            virtual_size: None,
            label: "Games".into(),
            discard: false,
        };
        nasdisk_engine::format_image(&mem, &p).unwrap();
        let mut first = vec![0u8; 1 << 20];
        mem.read_at(0, &mut first).unwrap();
        let dev = Arc::new(RamDisk::new(SIZE, 512, 3));
        dev.write(0, &first, false).unwrap();
        match found(dev).volume.unwrap().1 {
            Contents::Nasdisk(h) => {
                assert_eq!(h.label, "Games");
                assert_eq!(h.image_uuid, p.image_uuid);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_volume_with_other_data() {
        let dev = Arc::new(RamDisk::new(SIZE, 512, 3));
        let mut boot = vec![0u8; 512];
        boot[3..11].copy_from_slice(b"NTFS    ");
        boot[510] = 0x55;
        boot[511] = 0xaa;
        dev.write(0, &boot, false).unwrap();
        assert_eq!(found(dev).volume.unwrap().1, Contents::Other("an NTFS file system".into()));
        // Data only at the end (where a GPT keeps its copy) is data too.
        let dev = Arc::new(RamDisk::new(SIZE, 512, 3));
        dev.write(SIZE / 512 - 1, &[1u8; 512], false).unwrap();
        assert_eq!(found(dev).volume.unwrap().1, Contents::Other("data".into()));
    }

    #[test]
    fn a_wrong_secret_is_explained() {
        let port = serve(Arc::new(RamDisk::new(8 << 20, 512, 3)), "iqn.2026-12.local.nasdisk:find", "X");
        let mut o = options(port);
        o.chap = Some(("tester".into(), b"wrong-secret-0001".to_vec()));
        let e = find(&o).err().unwrap();
        assert!(e.contains("refused the CHAP user name and secret"), "{e}");
    }

    #[test]
    fn a_missing_secret_is_explained() {
        let port = serve(Arc::new(RamDisk::new(8 << 20, 512, 3)), "iqn.2026-12.local.nasdisk:find", "X");
        let mut o = options(port);
        o.chap = None;
        let why = match find(&o) {
            Err(e) => e,
            Ok(f) => format!("{:?}", f[0].volume),
        };
        assert!(why.contains("the NAS asks for a CHAP user name and secret"), "{why}");
    }

    #[test]
    fn guesses() {
        let mut b = vec![0u8; 1 << 20];
        assert_eq!(what_is(&b, 512), "data");
        b[512..520].copy_from_slice(b"EFI PART");
        assert_eq!(what_is(&b, 512), "a GPT partition table");
        let mut b = vec![0u8; 1 << 20];
        b[1024 + 56] = 0x53;
        b[1024 + 57] = 0xef;
        assert_eq!(what_is(&b, 4096), "an ext2, ext3 or ext4 file system");
        assert_eq!(iscsi_initiator_portal("nas.lan"), "nas.lan:3260");
        assert_eq!(iscsi_initiator_portal("fd00::6"), "[fd00::6]:3260");
    }
}
