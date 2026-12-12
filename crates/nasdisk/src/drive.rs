//! The drive as Windows sees it (Windows only): logging the initiator in to
//! our own target, with as many connections as `iscsi_connections` asks
//! for, and keeping its disk online, logging it out politely (refused,
//! with the program named, while something holds the drive), and at
//! shutdown flushing and dismounting its volumes before logging out. Also
//! the NAS login the service makes when Windows has none.

use crate::config::{read_chap_secret, Config, NasLogin};
use crate::serve::Cx;
use iscsi_target::{info, warn};
use nasdisk_engine::win::{self, iscsi_code, SessionId};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// The drive: our target as the initiator logs in to it.
pub(crate) struct Drive {
    target: String,
    address: String,
    port: u16,
    chap: Option<(String, Vec<u8>)>,
    session: Option<SessionId>,
    disk: Option<u32>,
    logged_in_at: Option<Instant>,
    next_try: Option<Instant>,
    last_error: String,
    disk_warned: bool,
    /// Connections the session should have (`iscsi_connections`).
    connections: u32,
    /// Connections it had at the last check.
    have: u32,
    /// When to check the connections next.
    next_check: Option<Instant>,
    /// The last failure to add a connection, logged once.
    add_error: String,
}

/// How often the connections of a session of several are counted, and the
/// missing ones added.
const CONNECTION_CHECK: Duration = Duration::from_secs(10);

impl Drive {
    pub(crate) fn new(cfg: &Config) -> Result<Drive, String> {
        let chap = match &cfg.chap_secret_file {
            Some(p) => Some((cfg.chap_user.clone(), read_chap_secret(p)?)),
            None => None,
        };
        Ok(Drive {
            target: cfg.iqn.clone(),
            address: cfg.listen.ip().to_string(),
            port: cfg.listen.port(),
            chap,
            session: None,
            disk: None,
            logged_in_at: None,
            next_try: None,
            last_error: String::new(),
            disk_warned: false,
            connections: cfg.iscsi_connections,
            have: 0,
            next_check: None,
            add_error: String::new(),
        })
    }

    pub(crate) fn describe(&self) -> String {
        describe(self.session.is_some(), self.disk, &self.last_error, self.have, self.connections)
    }

    /// Our target's sessions (any state; one that is reconnecting is
    /// there too).
    fn our_sessions(&self) -> Vec<SessionId> {
        match win::iscsi_sessions() {
            Ok(v) => v.into_iter().filter(|s| s.target.eq_ignore_ascii_case(&self.target)).map(|s| s.id).collect(),
            Err(e) => {
                warn!("cannot list the initiator's sessions: {e}");
                Vec::new()
            }
        }
    }

    /// Logs the drive in, or takes over the session that is already there
    /// (after a restart the initiator reconnects to the new serve).
    pub(crate) fn log_in(&mut self, _cx: &Cx) {
        let existing = self.our_sessions();
        if let Some(id) = existing.first() {
            if existing.len() > 1 {
                warn!("the initiator has {} sessions to {}; using the first", existing.len(), self.target);
            }
            info!("the drive is already logged in (session {id}); the initiator reconnects to this serve");
            self.adopt(*id);
            return;
        }
        let chap = self.chap.as_ref().map(|(u, s)| (u.as_str(), s.as_slice()));
        let result = win::add_static_target(&self.target, &self.address, self.port)
            .and_then(|_| win::login_target(&self.target, &self.address, self.port, chap));
        match result {
            Ok(id) => {
                info!("logged the drive in (session {id})");
                self.adopt(id);
            }
            Err(e) if iscsi_code(&e) == Some(win::ISDSC_TARGET_ALREADY_LOGGED_IN) => {
                if let Some(id) = self.our_sessions().first() {
                    self.adopt(*id);
                }
            }
            Err(e) => {
                let e = e.to_string();
                if e != self.last_error {
                    warn!("cannot log the drive in (trying again every 10 s): {e}");
                }
                self.last_error = e;
                self.next_try = Some(Instant::now() + Duration::from_secs(10));
            }
        }
    }

    fn adopt(&mut self, id: SessionId) {
        self.session = Some(id);
        self.disk = None;
        self.logged_in_at = Some(Instant::now());
        self.next_try = None;
        self.last_error.clear();
        self.disk_warned = false;
        self.have = 0;
        self.next_check = None;
    }

    /// With `iscsi_connections` above 1, adds the session's missing
    /// connections: after the login, and whenever a check finds fewer (the
    /// initiator makes only the first when it logs in again after the
    /// session was lost, as when the service restarts).
    fn keep_connections(&mut self) {
        let Some(id) = self.session else { return };
        if self.connections <= 1 || self.next_check.is_some_and(|t| Instant::now() < t) {
            return;
        }
        self.next_check = Some(Instant::now() + CONNECTION_CHECK);
        let have = match win::iscsi_sessions() {
            Ok(v) => match v.into_iter().find(|s| s.id == id) {
                Some(s) => s.connections,
                None => return,
            },
            Err(e) => {
                warn!("cannot list the initiator's sessions: {e}");
                return;
            }
        };
        self.have = have;
        // None while the initiator reconnects: it makes the first again.
        if have == 0 || have >= self.connections {
            return;
        }
        let chap = self.chap.as_ref().map(|(u, s)| (u.as_str(), s.as_slice()));
        let mut added = 0;
        for _ in have..self.connections {
            match win::add_connection(&id, &self.address, self.port, chap) {
                Ok(()) => added += 1,
                Err(e) => {
                    let e = e.to_string();
                    if e != self.add_error {
                        warn!(
                            "cannot add a connection to the drive's session (trying again every {} s): {e}",
                            CONNECTION_CHECK.as_secs()
                        );
                    }
                    self.add_error = e;
                    break;
                }
            }
        }
        if added > 0 {
            self.have += added;
            self.add_error.clear();
            info!("added {added} connection(s) to the drive's session: {} of {}", self.have, self.connections);
        }
    }

    /// Retries a failed login; keeps the session's connections; finds the
    /// drive's disk and makes sure it is online and writable.
    pub(crate) fn tick(&mut self, cx: &Cx) {
        if self.session.is_none() {
            if self.next_try.is_some_and(|t| Instant::now() >= t) {
                self.log_in(cx);
            }
            return;
        }
        self.keep_connections();
        if self.disk.is_some() {
            return;
        }
        let id = self.session.unwrap();
        let disks = win::session_disks(&id).unwrap_or_default();
        let ours = disks.into_iter().find(|&n| {
            win::query_disk(n).is_ok_and(|d| d.serial.eq_ignore_ascii_case(cx.serial) || d.serial.is_empty())
        });
        let Some(n) = ours else {
            if !self.disk_warned && self.logged_in_at.is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
                warn!("the drive's session has had no disk for a minute");
                self.disk_warned = true;
            }
            return;
        };
        self.disk = Some(n);
        match win::query_disk(n) {
            Ok(d) if d.offline || d.read_only => match win::set_disk_online_writable(n) {
                Ok(()) => info!(
                    "the drive is disk {n}; brought it online{}",
                    if d.read_only { " and cleared its read-only mark" } else { "" }
                ),
                Err(e) => warn!("the drive is disk {n}, which is offline or read-only, and could not be changed: {e}"),
            },
            Ok(_) => info!("the drive is disk {n}"),
            Err(e) => warn!("the drive is disk {n}, which cannot be queried: {e}"),
        }
    }

    /// Logs the drive out without forcing anything; the error names the
    /// program that holds the drive.
    pub(crate) fn log_out(&mut self, _cx: &Cx) -> Result<(), String> {
        self.next_try = None;
        let Some(id) = self.session else { return Ok(()) };
        let asked = SystemTime::now();
        match win::logout_session(&id) {
            Ok(()) => {
                info!("logged the drive out");
                self.session = None;
                self.disk = None;
                Ok(())
            }
            Err(e) if iscsi_code(&e) == Some(win::ISDSC_INVALID_SESSION_ID) => {
                info!("the drive's session is gone already");
                self.session = None;
                self.disk = None;
                Ok(())
            }
            Err(e) if iscsi_code(&e) == Some(win::ISDSC_DEVICE_BUSY_ON_SESSION) => Err(match removal_veto(asked) {
                Some(who) => format!("{who} has the drive open"),
                None => "a program has the drive open (Windows did not say which)".into(),
            }),
            Err(e) => Err(format!("the drive could not be logged out: {e}")),
        }
    }

    /// Windows is shutting down: flush and dismount the drive's volumes,
    /// then log it out, forcing it if need be.
    pub(crate) fn shut_down(&mut self, cx: &Cx) {
        let Some(id) = self.session else { return };
        let disks = match self.disk {
            Some(d) => vec![d],
            None => win::session_disks(&id).unwrap_or_default(),
        };
        for &d in &disks {
            match win::volumes_on_disk(d) {
                Ok(vols) => {
                    for v in vols {
                        match win::flush_and_dismount(&v) {
                            Ok(locked) => info!(
                                "flushed and dismounted {v}{}",
                                if locked { "" } else { " (files were still open on it)" }
                            ),
                            Err(e) => warn!("could not dismount {v}: {e}"),
                        }
                    }
                }
                Err(e) => warn!("cannot list the volumes of disk {d}: {e}"),
            }
        }
        for attempt in 0..4 {
            match self.log_out(cx) {
                Ok(()) => return,
                Err(why) if attempt < 3 => {
                    if attempt == 0 {
                        info!("logout at shutdown refused ({why}); trying again");
                    }
                    if attempt == 2 {
                        for &d in &disks {
                            match win::set_disk_offline_for_now(d) {
                                Ok(()) => info!("took disk {d} offline to log it out"),
                                Err(e) => warn!("could not take disk {d} offline: {e}"),
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                Err(why) => warn!("could not log the drive out at shutdown: {why}"),
            }
        }
    }
}

/// The program Windows named for refusing to let a device go since `since`
/// (Kernel-PnP event 225 in the System log), such as `"Taskmgr.exe
/// (process 5768)"`.
pub(crate) fn removal_veto(since: SystemTime) -> Option<String> {
    let ms = since.elapsed().unwrap_or_default().as_millis() as u64 + 5_000;
    let query = format!(
        "*[System[Provider[@Name='Microsoft-Windows-Kernel-PnP'] and (EventID=225) and \
         TimeCreated[timediff(@SystemTime) <= {ms}]]]"
    );
    // The event can take a moment to appear.
    for _ in 0..4 {
        let out = Command::new("wevtutil")
            .args(["qe", "System", &format!("/q:{query}"), "/c:5", "/rd:true", "/f:text"])
            .output()
            .ok()?;
        if let Some(who) = parse_veto(&String::from_utf8_lossy(&out.stdout)) {
            return Some(who);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    None
}

/// The newest vetoing program in `wevtutil qe /f:text` output, preferring
/// an event about one of our disks.
pub(crate) fn parse_veto(text: &str) -> Option<String> {
    let events: Vec<&str> = text.split("Event[").skip(1).collect();
    let pick = events.iter().find(|e| e.to_ascii_uppercase().contains("NASDISK")).or(events.first())?;
    let at = pick.find("The application ")? + "The application ".len();
    let rest = &pick[at..];
    let (path, rest) = rest.split_once(" with process id ")?;
    let pid: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let exe = path.rsplit(['\\', '/']).next().unwrap_or(path);
    Some(format!("{exe} (process {pid})"))
}

/// How long a persistent login to the NAS target, which Windows makes by
/// itself at boot, gets before the service logs in itself.
const PERSISTENT_LOGIN_WAIT: Duration = Duration::from_secs(20);

/// The service's own login to the NAS while it waits for the NAS volume:
/// made only if the initiator has no session to that target at all, so the
/// NAS is never logged in twice. If Windows has a persistent login to the
/// target, that login gets 20 s first; otherwise the service logs in at
/// once and tries again every 5 s.
pub(crate) struct NasLoginState {
    first: Option<Instant>,
    next: Option<Instant>,
    windows_logs_in: Option<bool>,
    announced: bool,
    problem: Option<String>,
}

impl NasLoginState {
    pub(crate) fn new() -> NasLoginState {
        NasLoginState { first: None, next: None, windows_logs_in: None, announced: false, problem: None }
    }

    /// Called about every second while waiting. Problems are logged when
    /// they change, as information while the wait is `normal` (at boot the
    /// network may still be coming up) and as warnings after it. Returns
    /// what stands in the way of the login now, if anything.
    pub(crate) fn tick(&mut self, login: &NasLogin, normal: bool) -> Option<String> {
        let now = Instant::now();
        let first = *self.first.get_or_insert(now);
        let due = self.next.map_or(true, |t| now >= t);
        if due && !(now - first < PERSISTENT_LOGIN_WAIT && self.windows_logs_in(login)) {
            self.next = Some(now + Duration::from_secs(5));
            match self.try_login(login) {
                Ok(()) => self.problem = None,
                Err(e) => {
                    if self.problem.as_ref() != Some(&e) {
                        if normal {
                            info!("{e}");
                        } else {
                            warn!("{e}");
                        }
                    }
                    self.problem = Some(e);
                }
            }
        }
        self.problem.clone()
    }

    fn try_login(&mut self, login: &NasLogin) -> Result<(), String> {
        let sessions = win::iscsi_sessions().map_err(|e| format!("cannot list the initiator's sessions: {e}"))?;
        if let Some(s) = sessions.iter().find(|s| s.target.eq_ignore_ascii_case(&login.target)) {
            // Reconnecting, or its disk is on its way: the initiator's job.
            return Err(format!(
                "the initiator has a session to {} ({} connection(s)) but its disk is not there yet",
                login.target, s.connections
            ));
        }
        let secret = match &login.chap {
            Some((user, file)) => Some((user.clone(), read_chap_secret(file)?)),
            None => None,
        };
        let chap = secret.as_ref().map(|(u, s)| (u.as_str(), s.as_slice()));
        if !self.announced {
            info!("logging in to the NAS: {} at {}:{}", login.target, login.address, login.port);
            self.announced = true;
        }
        let id = win::add_static_target(&login.target, &login.address, login.port)
            .and_then(|_| win::login_target(&login.target, &login.address, login.port, chap))
            .map_err(|e| format!("cannot log in to the NAS (trying again every 5 s): {e}"))?;
        info!("logged in to the NAS (session {id})");
        self.announced = false;
        Ok(())
    }

    /// Whether Windows logs in to the NAS target by itself at boot (asked
    /// once; if the initiator cannot say, it is given the time anyway).
    fn windows_logs_in(&mut self, login: &NasLogin) -> bool {
        *self.windows_logs_in.get_or_insert_with(|| match win::persistent_login_targets() {
            Ok(t) if t.iter().any(|t| t.eq_ignore_ascii_case(&login.target)) => {
                info!(
                    "Windows logs in to {} by itself at boot (a persistent login): giving it {} s before nasdisk \
                     does",
                    login.target,
                    PERSISTENT_LOGIN_WAIT.as_secs()
                );
                true
            }
            Ok(_) => false,
            Err(e) => {
                info!(
                    "cannot list the initiator's persistent logins ({e}): giving Windows {} s to log in to the NAS \
                     first",
                    PERSISTENT_LOGIN_WAIT.as_secs()
                );
                true
            }
        })
    }
}

/// The drive's state for the status file: "logged in, disk 5", followed
/// by ", 2 of 4 connections" when the session should have several;
/// "logged in, waiting for its disk"; "not logged in (why)". Scripts and
/// [`is_ready`] look for the "logged in, disk " at its start.
fn describe(logged_in: bool, disk: Option<u32>, last_error: &str, have: u32, connections: u32) -> String {
    let conns = match connections {
        1 => String::new(),
        n => format!(", {have} of {n} connections"),
    };
    match (logged_in, disk) {
        (true, Some(d)) => format!("logged in, disk {d}{conns}"),
        (true, None) => format!("logged in, waiting for its disk{conns}"),
        (false, _) if !last_error.is_empty() => format!("not logged in ({last_error})"),
        (false, _) => "not logged in".into(),
    }
}

/// Whether a drive state from [`Drive::describe`] says the drive is
/// logged in and has its disk.
pub(crate) fn is_ready(drive: &str) -> bool {
    drive.starts_with("logged in, disk ")
}

#[cfg(test)]
mod tests {
    use super::{describe, is_ready, parse_veto};

    #[test]
    fn drive_states_and_readiness() {
        let ready = describe(true, Some(4), "", 0, 1);
        assert_eq!(ready, "logged in, disk 4");
        assert!(is_ready(&ready));
        let several = describe(true, Some(4), "", 2, 2);
        assert_eq!(several, "logged in, disk 4, 2 of 2 connections");
        assert!(is_ready(&several), "more connections must not hide that the drive is ready");
        let waiting = describe(true, None, "", 1, 2);
        assert_eq!(waiting, "logged in, waiting for its disk, 1 of 2 connections");
        assert!(!is_ready(&waiting));
        assert_eq!(describe(false, None, "refused", 0, 2), "not logged in (refused)");
        assert!(!is_ready(&describe(false, None, "", 0, 1)));
    }

    #[test]
    fn veto_events() {
        let text = "Event[0]:\r\n  Log Name: System\r\n  Source: Microsoft-Windows-Kernel-PnP\r\n  Event ID: 225\r\n  \
                    Description: \r\nThe application \\Device\\HarddiskVolume3\\Windows\\System32\\WindowsPowerShell\\\
                    v1.0\\powershell.exe with process id 4321 stopped the removal or ejection for the device \
                    STORAGE\\Volume\\{abc}.\r\n\r\nEvent[1]:\r\n  Description: \r\nThe application \
                    \\Device\\HarddiskVolume3\\Windows\\System32\\Taskmgr.exe with process id 5768 stopped the \
                    removal or ejection for the device SCSI\\Disk&Ven_NASDISK&Prod_nasdisk\\1&2.\r\n";
        assert_eq!(parse_veto(text).as_deref(), Some("Taskmgr.exe (process 5768)"));
        let first_only = text.split("Event[1]").next().unwrap();
        assert_eq!(parse_veto(first_only).as_deref(), Some("powershell.exe (process 4321)"));
        assert_eq!(parse_veto("No events"), None);
    }
}
