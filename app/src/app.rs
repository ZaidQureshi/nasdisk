//! The window: the Drives screen, Add a drive (five steps), Manage, and
//! Uninstall (which Installed apps opens).
//!
//! Everything slow (running nasdisk, waiting for the system's permission
//! prompt) happens on threads of its own; the window keeps drawing, and
//! picks the answers up as they come.

use crate::backend::{Backend, CacheChange, Contents, Install, NasAddress, NasVolume, Plan};
use crate::model::{DriveInfo, LocalDisk, Status};
use crate::theme;
use crate::view::{self, drive_view, Bar, DriveView, Health};
use eframe::egui::{
    self, Align, Button, Color32, ComboBox, Frame, Layout, Margin, RadioButton, Rect, RichText, Sense, Slider, Stroke,
    TextEdit, Theme, Ui, UiBuilder,
};
use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

const GIB: u64 = 1 << 30;
/// The widest the content gets; wider windows centre it.
const COLUMN: f32 = 780.0;

/// Work done off the drawing thread.
enum Job {
    Drives,
    Statuses(Vec<(String, String)>),
    LocalDisks,
    Mount(DriveInfo),
    Unmount(DriveInfo),
    /// Stop asking for administrator permission to mount and unmount it.
    AllowMount(DriveInfo),
    FindVolumes(NasAddress),
    SetUp(Box<Plan>),
    /// Remove the drive; and its cache?
    Remove(Box<DriveInfo>, bool),
    ResizeCache(Box<DriveInfo>, CacheChange),
    Grow(Box<DriveInfo>),
    InstallState,
    Install,
    Uninstall,
}

/// What comes back.
enum Reply {
    Drives(Result<Vec<DriveInfo>, String>),
    Statuses(Vec<(String, Result<Status, String>)>),
    LocalDisks(Result<Vec<LocalDisk>, String>),
    Changed {
        drive: String,
        result: Result<String, String>,
    },
    Volumes(Result<Vec<NasVolume>, String>),
    SetUp(Result<String, String>),
    Removed {
        drive: String,
        result: Result<String, String>,
    },
    Resized {
        drive: String,
        result: Result<String, String>,
    },
    Grown {
        drive: String,
        result: Result<String, String>,
    },
    InstallState(Option<Install>),
    Installed(Result<String, String>),
    Uninstalled(Result<String, String>),
    /// A step of a set up, remove, resize, grow, install or uninstall has
    /// started.
    Progress(String),
}

fn run_job(b: &dyn Backend, job: Job, progress: &dyn Fn(&str)) -> Reply {
    match job {
        Job::Drives => Reply::Drives(b.drives()),
        Job::Statuses(list) => Reply::Statuses(list.into_iter().map(|(name, path)| (name, b.status(&path))).collect()),
        Job::LocalDisks => Reply::LocalDisks(b.local_disks()),
        Job::Mount(d) => Reply::Changed { result: b.mount(&d), drive: d.name },
        Job::Unmount(d) => Reply::Changed { result: b.unmount(&d), drive: d.name },
        Job::AllowMount(d) => Reply::Changed { result: b.allow_mount(&d), drive: d.name },
        Job::FindVolumes(nas) => Reply::Volumes(b.find_volumes(&nas)),
        Job::SetUp(plan) => Reply::SetUp(b.set_up(&plan, progress)),
        Job::Remove(d, delete_cache) => Reply::Removed { result: b.remove(&d, delete_cache, progress), drive: d.name },
        Job::ResizeCache(d, change) => Reply::Resized { result: b.resize_cache(&d, &change, progress), drive: d.name },
        Job::Grow(d) => Reply::Grown { result: b.grow(&d, progress), drive: d.name },
        Job::InstallState => Reply::InstallState(b.install_state()),
        Job::Install => Reply::Installed(b.install(progress)),
        Job::Uninstall => Reply::Uninstalled(b.uninstall(progress)),
    }
}

/// Runs jobs on threads of their own, or (for tests) at once.
struct Worker {
    backend: Arc<dyn Backend>,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    threads: bool,
    ctx: Option<egui::Context>,
}

impl Worker {
    fn send(&self, job: Job) {
        let (backend, tx, ctx) = (self.backend.clone(), self.tx.clone(), self.ctx.clone());
        let work = move || {
            let say = |step: &str| {
                let _ = tx.send(Reply::Progress(step.to_string()));
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            };
            let reply = run_job(&*backend, job, &say);
            let _ = tx.send(reply);
            if let Some(c) = &ctx {
                c.request_repaint();
            }
        };
        if self.threads {
            std::thread::spawn(work);
        } else {
            work();
        }
    }
}

/// Which screen is showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Screen {
    Drives,
    Add,
    /// Manage the drive of this name.
    Manage(String),
    /// Take nasdisk off this computer (Installed apps opens the app here).
    Uninstall,
}

/// What a button on a card asks for.
enum Action {
    Mount(String),
    Unmount(String),
    Manage(String),
}

/// The Add a drive steps' answers.
struct Wizard {
    step: usize,
    host: String,
    port: String,
    chap_user: String,
    chap_secret: String,
    finding: bool,
    volumes: Option<Result<Vec<NasVolume>, String>>,
    volume: Option<usize>,
    erase_ok: bool,
    cache_disk: Option<usize>,
    cache_gib: u64,
    /// The volume `cache_gib` was first chosen for.
    cache_sized_for: Option<usize>,
    fast_writes: bool,
    log: LogSize,
    name: String,
    mount_at: String,
    label: String,
    at_startup: bool,
    setting_up: bool,
    error: Option<String>,
}

impl Default for Wizard {
    fn default() -> Wizard {
        Wizard {
            step: 0,
            host: String::new(),
            port: "3260".into(),
            chap_user: String::new(),
            chap_secret: String::new(),
            finding: false,
            volumes: None,
            volume: None,
            erase_ok: false,
            cache_disk: None,
            cache_gib: 0,
            cache_sized_for: None,
            fast_writes: true,
            log: LogSize::Suggested,
            name: String::new(),
            mount_at: String::new(),
            label: String::new(),
            at_startup: true,
            setting_up: false,
            error: None,
        }
    }
}

const STEPS: [&str; 5] = ["NAS", "Volume", "Cache", "Drive", "Review"];

/// Remove, asked for on the Manage screen.
struct Removal {
    name: String,
    delete_cache: bool,
    running: bool,
    error: Option<String>,
    /// Scrolled into view already.
    shown: bool,
}

/// Resize the cache, asked for on the Manage screen.
struct Resizing {
    name: String,
    /// Where the new cache goes: an index into the local disks, once they
    /// are listed.
    disk: Option<usize>,
    cache_gib: u64,
    fast_writes: bool,
    log: LogSize,
    running: bool,
    error: Option<String>,
    /// Scrolled into view already.
    shown: bool,
}

/// Grow the drive, asked for on the Manage screen.
struct Growing {
    name: String,
    running: bool,
    error: Option<String>,
    /// Scrolled into view already.
    shown: bool,
}

/// Installing or uninstalling nasdisk: under way, failed, or done.
#[derive(Default)]
struct AppChange {
    running: bool,
    error: Option<String>,
    /// What it said, once it is done.
    done: Option<String>,
}

/// A line under the top bar: what the last change did.
struct Message {
    text: String,
    error: bool,
}

/// The app.
pub struct App {
    worker: Worker,
    demo: bool,
    /// Drives get letters (Windows) rather than folders.
    windows: bool,
    /// Refresh by itself (off in tests, where time stands still).
    live: bool,
    drives: Vec<DriveInfo>,
    loaded: bool,
    error: Option<String>,
    local_disks: Option<Result<Vec<LocalDisk>, String>>,
    pub screen: Screen,
    /// Drives with a change on its way.
    busy: HashSet<String>,
    message: Option<Message>,
    drives_pending: bool,
    statuses_pending: bool,
    next_drives: f64,
    next_statuses: f64,
    wizard: Wizard,
    /// The steps of the set up or remove under way, or of the last one.
    progress: Vec<String>,
    removal: Option<Removal>,
    resizing: Option<Resizing>,
    growing: Option<Growing>,
    /// Where nasdisk is installed, once asked.
    install: Option<Install>,
    install_asked: bool,
    /// Not now: no Install card until the app opens again.
    install_hidden: bool,
    installing: AppChange,
    uninstalling: AppChange,
    /// The Uninstall screen was shown: the Drives screen leads back to it.
    uninstall_seen: bool,
}

impl App {
    /// The app as it runs: work on threads, refreshing by itself.
    pub fn new(backend: Arc<dyn Backend>) -> App {
        App::build(backend, true)
    }

    /// The app for tests: every job runs at once, and nothing refreshes by
    /// itself.
    pub fn for_tests(backend: Arc<dyn Backend>) -> App {
        App::build(backend, false)
    }

    fn build(backend: Arc<dyn Backend>, live: bool) -> App {
        let (tx, rx) = channel();
        let (demo, windows) = (backend.is_demo(), backend.windows());
        App {
            worker: Worker { backend, tx, rx, threads: live, ctx: None },
            demo,
            windows,
            live,
            drives: Vec::new(),
            loaded: false,
            error: None,
            local_disks: None,
            screen: Screen::Drives,
            busy: HashSet::new(),
            message: None,
            drives_pending: false,
            statuses_pending: false,
            next_drives: 0.0,
            next_statuses: 0.0,
            wizard: Wizard::default(),
            progress: Vec::new(),
            removal: None,
            resizing: None,
            growing: None,
            install: None,
            install_asked: false,
            install_hidden: false,
            installing: AppChange::default(),
            uninstalling: AppChange::default(),
            uninstall_seen: false,
        }
    }

    fn refresh(&mut self) {
        if !self.drives_pending {
            self.drives_pending = true;
            self.worker.send(Job::Drives);
        }
    }

    fn take_replies(&mut self) {
        while let Ok(reply) = self.worker.rx.try_recv() {
            match reply {
                Reply::Drives(r) => {
                    self.drives_pending = false;
                    self.loaded = true;
                    match r {
                        Ok(d) => {
                            self.drives = d;
                            self.error = None;
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Reply::Statuses(list) => {
                    self.statuses_pending = false;
                    for (name, st) in list {
                        if let (Ok(st), Some(d)) = (st, self.drives.iter_mut().find(|d| d.name == name)) {
                            d.status = Some(st);
                        }
                    }
                }
                Reply::LocalDisks(r) => self.local_disks = Some(r),
                Reply::Changed { drive, result } => {
                    self.busy.remove(&drive);
                    self.message = Some(match result {
                        Ok(t) => Message { text: format!("Done: {t}."), error: false },
                        Err(e) => Message { text: format!("{drive}: {e}"), error: true },
                    });
                    self.drives_pending = false;
                    self.refresh();
                }
                Reply::Volumes(r) => {
                    let w = &mut self.wizard;
                    w.finding = false;
                    match r {
                        Ok(mut v) => {
                            for x in v.iter_mut() {
                                x.in_use_by = used_by(&self.drives, x);
                            }
                            w.error = None;
                            w.volume = v.iter().position(|x| x.usable() && x.contents == Contents::Blank);
                            w.volumes = Some(Ok(v));
                            w.step = 1;
                        }
                        Err(e) => w.error = Some(e),
                    }
                }
                Reply::InstallState(i) => self.install = i,
                Reply::Installed(r) => {
                    self.installing.running = false;
                    match r {
                        Ok(t) => {
                            self.installing.done = Some(t);
                            self.progress.clear();
                        }
                        Err(e) => self.installing.error = Some(e),
                    }
                }
                Reply::Uninstalled(r) => {
                    self.uninstalling.running = false;
                    match r {
                        Ok(t) => {
                            self.uninstalling.done = Some(t);
                            self.progress.clear();
                        }
                        Err(e) => {
                            self.uninstalling.error = Some(e);
                            // Drives may have been set up meanwhile.
                            self.drives_pending = false;
                            self.refresh();
                        }
                    }
                }
                Reply::Progress(step) => self.progress.push(step),
                Reply::SetUp(r) => {
                    self.wizard.setting_up = false;
                    match r {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.wizard = Wizard::default();
                            self.progress.clear();
                            self.screen = Screen::Drives;
                            self.drives_pending = false;
                            self.refresh();
                        }
                        Err(e) => self.wizard.error = Some(e),
                    }
                }
                Reply::Removed { drive, result } => match result {
                    Ok(t) => {
                        self.message = Some(Message { text: format!("Done: {t}."), error: false });
                        self.removal = None;
                        self.progress.clear();
                        self.drives.retain(|d| d.name != drive);
                        self.screen = Screen::Drives;
                        self.drives_pending = false;
                        self.refresh();
                    }
                    Err(e) => {
                        if let Some(r) = self.removal.as_mut().filter(|r| r.name == drive) {
                            r.running = false;
                            r.error = Some(e);
                        }
                    }
                },
                Reply::Resized { drive, result } => {
                    self.busy.remove(&drive);
                    match result {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.resizing = None;
                            self.progress.clear();
                        }
                        Err(e) => {
                            if let Some(r) = self.resizing.as_mut().filter(|r| r.name == drive) {
                                r.running = false;
                                r.error = Some(e);
                            }
                        }
                    }
                    // Mounted or not, and its cache, as they are now.
                    self.drives_pending = false;
                    self.refresh();
                }
                Reply::Grown { drive, result } => {
                    self.busy.remove(&drive);
                    match result {
                        Ok(t) => {
                            self.message = Some(Message { text: format!("Done: {t}."), error: false });
                            self.growing = None;
                            self.progress.clear();
                        }
                        Err(e) => {
                            if let Some(g) = self.growing.as_mut().filter(|g| g.name == drive) {
                                g.running = false;
                                g.error = Some(e);
                            }
                        }
                    }
                    self.drives_pending = false;
                    self.refresh();
                }
            }
        }
    }

    /// Asks for what is due: the drive list every 5 s, the status files of
    /// the drives that are running every second.
    fn schedule(&mut self, now: f64) {
        if self.uninstalling.done.is_some() {
            // nasdisk is gone: nothing to ask.
            return;
        }
        if !self.install_asked {
            self.install_asked = true;
            self.worker.send(Job::InstallState);
        }
        if !self.loaded && !self.drives_pending {
            self.refresh();
        }
        if !self.live {
            return;
        }
        if now >= self.next_drives {
            self.next_drives = now + 5.0;
            self.refresh();
        }
        if now >= self.next_statuses && !self.statuses_pending {
            self.next_statuses = now + 1.0;
            let list: Vec<(String, String)> = self
                .drives
                .iter()
                .filter(|d| d.service_state != "stopped")
                .filter_map(|d| Some((d.name.clone(), d.status_path.clone()?)))
                .collect();
            if !list.is_empty() {
                self.statuses_pending = true;
                self.worker.send(Job::Statuses(list));
            }
        }
    }

    /// Draws the window.
    pub fn show(&mut self, ui: &mut Ui) {
        if self.worker.ctx.is_none() {
            self.worker.ctx = Some(ui.ctx().clone());
        }
        self.take_replies();
        self.schedule(ui.input(|i| i.time));
        self.take_replies();
        if self.live {
            ui.ctx().request_repaint_after(Duration::from_millis(1000));
        }
        let theme = ui.ctx().theme();

        egui::Panel::top("top")
            .frame(Frame::side_top_panel(ui.style()).inner_margin(Margin::symmetric(16, 10)))
            .show(ui, |ui| self.top_bar(ui, theme));
        egui::CentralPanel::default_margins().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                column(ui, |ui| {
                    ui.add_space(8.0);
                    self.banners(ui, theme);
                    match self.screen.clone() {
                        Screen::Drives => self.drives_screen(ui, theme),
                        Screen::Add => self.add_screen(ui, theme),
                        Screen::Manage(name) => self.manage_screen(ui, theme, &name),
                        Screen::Uninstall => self.uninstall_screen(ui, theme),
                    }
                    ui.add_space(16.0);
                });
            });
        });
    }

    fn top_bar(&mut self, ui: &mut Ui, theme: Theme) {
        ui.horizontal(|ui| {
            if self.screen != Screen::Drives {
                if ui.button("\u{2190} Drives").clicked() {
                    self.screen = Screen::Drives;
                    if !self.removal.as_ref().is_some_and(|r| r.running) {
                        self.removal = None;
                    }
                    if !self.resizing.as_ref().is_some_and(|r| r.running) {
                        self.resizing = None;
                    }
                    if !self.growing.as_ref().is_some_and(|g| g.running) {
                        self.growing = None;
                    }
                }
                ui.add_space(4.0);
            }
            let title = match &self.screen {
                Screen::Drives => "nasdisk".to_string(),
                Screen::Add => "Add a drive".to_string(),
                Screen::Manage(name) => format!("Manage {name}"),
                Screen::Uninstall => "Uninstall nasdisk".to_string(),
            };
            ui.label(RichText::new(title).family(theme::semibold()).size(18.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.screen == Screen::Drives && primary(ui, theme, "Add a drive").clicked() {
                    self.open_add();
                }
            });
        });
    }

    fn open_add(&mut self) {
        self.wizard = Wizard::default();
        self.screen = Screen::Add;
        self.local_disks = None;
        self.worker.send(Job::LocalDisks);
    }

    fn banners(&mut self, ui: &mut Ui, theme: Theme) {
        if self.demo {
            note_frame(ui, theme::accent(theme), |ui| {
                ui.label("Demo: these drives are made up, and nothing on this computer changes.");
            });
        }
        let mut dismiss = false;
        if let Some(m) = &self.message {
            let color = if m.error { theme::danger(theme) } else { theme::health(theme, Health::Good) };
            note_frame(ui, color, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&m.text);
                    dismiss = ui.button("Dismiss").clicked();
                });
            });
        }
        if dismiss {
            self.message = None;
        }
    }

    // ------------------------------------------------------------ drives --

    fn drives_screen(&mut self, ui: &mut Ui, theme: Theme) {
        if self.uninstall_seen && self.uninstalling.done.is_none() {
            let mut back = false;
            note_frame(ui, theme::accent(theme), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Once the drives are removed, nasdisk can be uninstalled.");
                    back = ui.button("Back to Uninstall").clicked();
                });
            });
            if back {
                self.screen = Screen::Uninstall;
                return;
            }
        } else {
            self.install_card(ui, theme);
        }
        if let Some(e) = self.error.clone() {
            card(ui, theme, |ui| {
                ui.label(RichText::new("Cannot list the drives").family(theme::semibold()).size(16.0));
                ui.label(e);
                if ui.button("Try again").clicked() {
                    self.refresh();
                }
            });
            return;
        }
        if !self.loaded {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Looking for drives\u{2026}");
            });
            return;
        }
        if self.drives.is_empty() {
            card(ui, theme, |ui| {
                ui.label(RichText::new("No drives yet").family(theme::semibold()).size(17.0));
                ui.label(
                    "A drive is a volume on your NAS that this computer uses like a disk of its own, with a \
                     cache on its SSD that makes it fast.",
                );
                ui.add_space(4.0);
                if primary(ui, theme, "Add a drive").clicked() {
                    self.open_add();
                }
            });
            return;
        }
        let now = self.worker.backend.now();
        let mut action = None;
        for d in &self.drives {
            let v = drive_view(d, now);
            if let Some(a) = drive_card(ui, theme, &v, &d.name, self.busy.contains(&d.name)) {
                action = Some(a);
            }
            ui.add_space(10.0);
        }
        ui.label(RichText::new(self.drives_note()).color(theme::weak(theme)).size(12.5));
        match action {
            Some(Action::Mount(name)) => self.change(&name, true),
            Some(Action::Unmount(name)) => self.change(&name, false),
            Some(Action::Manage(name)) => self.screen = Screen::Manage(name),
            None => {}
        }
    }

    /// The note under the drives: which ones ask for administrator
    /// permission to mount and unmount.
    fn drives_note(&self) -> String {
        let manage = "Manage shows a drive's settings, cache and write log.";
        if !self.windows {
            return format!("Mount and Unmount ask for administrator permission. {manage}");
        }
        let asking: Vec<&str> =
            self.drives.iter().filter(|d| !d.mount_without_admin).map(|d| d.name.as_str()).collect();
        if asking.is_empty() {
            return manage.to_string();
        }
        format!(
            "Mount and Unmount ask for administrator permission for {}; Manage can stop that. {manage}",
            list_names(&asking)
        )
    }

    fn change(&mut self, name: &str, mount: bool) {
        let Some(d) = self.drives.iter().find(|d| d.name == name).cloned() else { return };
        self.busy.insert(name.to_string());
        self.message = None;
        self.worker.send(if mount { Job::Mount(d) } else { Job::Unmount(d) });
    }

    fn allow_mount(&mut self, name: &str) {
        let Some(d) = self.drives.iter().find(|d| d.name == name).cloned() else { return };
        self.busy.insert(name.to_string());
        self.message = None;
        self.worker.send(Job::AllowMount(d));
    }

    // ------------------------------------------------------------ manage --

    fn manage_screen(&mut self, ui: &mut Ui, theme: Theme, name: &str) {
        let Some(d) = self.drives.iter().find(|d| d.name == name).cloned() else {
            ui.label(format!("There is no drive called {name} any more."));
            return;
        };
        let v = drive_view(&d, self.worker.backend.now());
        let busy = self.busy.contains(name);
        let mut action = None;
        card(ui, theme, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&v.title).family(theme::semibold()).size(18.0));
                pill(ui, theme, &v.pill, v.health);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if busy {
                        ui.spinner();
                    } else if v.can_unmount && ui.button("Unmount").clicked() {
                        action = Some(false);
                    } else if v.can_mount && primary(ui, theme, "Mount").clicked() {
                        action = Some(true);
                    }
                });
            });
            ui.add_space(6.0);
            let st = d.status.as_ref();
            let settings = d.settings.as_ref();
            egui::Grid::new("facts").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                let mut row = |k: &str, val: String| {
                    ui.label(RichText::new(k).color(theme::weak(theme)));
                    ui.label(val);
                    ui.end_row();
                };
                row(
                    "Service",
                    match d.pid {
                        Some(pid) => format!("{} ({}, process {pid})", d.service, d.service_state),
                        None => format!("{} ({})", d.service, d.service_state),
                    },
                );
                row(
                    "Mounts at startup",
                    match d.start_at_boot {
                        Some(true) => "Yes".into(),
                        Some(false) => "No".into(),
                        None => "Unknown".into(),
                    },
                );
                if let Some(s) = settings {
                    if let (Some(t), Some(p)) = (&s.nas_target, &s.nas_portal) {
                        row("NAS volume", format!("{t} at {p}"));
                    }
                }
                if let Some(n) = &v.nas {
                    row("NAS", n.clone());
                }
                if let Some(p) = st.and_then(|s| s.cache_path.clone()).or(settings.and_then(|s| s.cache_path.clone())) {
                    row("Cache file", p);
                }
                if let Some(c) = &v.cache {
                    row("Cache", c.text.trim_start_matches("Cache on ").to_string());
                }
                if let Some(s) = st {
                    if let Some(size) = s.log_size {
                        row(
                            "Write log",
                            if size == 0 {
                                "None: writes go straight to the NAS".into()
                            } else {
                                format!(
                                    "{}, {} not yet on the NAS",
                                    view::size(size),
                                    view::size(s.log_unsent.unwrap_or(0))
                                )
                            },
                        );
                    }
                }
                for vol in &d.volumes {
                    let mut t = vol.at.clone();
                    if let Some(f) = &vol.file_system {
                        t += &format!(", {f}");
                    }
                    if let (Some(size), Some(free)) = (vol.size_bytes, vol.free_bytes) {
                        t += &format!(", {} free of {}", view::size(free), view::size(size));
                    }
                    row("Mounted at", t);
                }
                if let Some(c) = &d.config {
                    row("Configuration", c.clone());
                }
                if let Some(p) = st.and_then(|s| s.last_problem.clone()) {
                    row("Last problem", p);
                }
            });
            for n in &v.notes {
                ui.label(RichText::new(n).color(theme::weak(theme)));
            }
        });
        ui.add_space(10.0);
        if self.removal.as_ref().is_some_and(|r| r.name == name) {
            self.removal_card(ui, theme, &d);
        } else if self.resizing.as_ref().is_some_and(|r| r.name == name) {
            self.resize_card(ui, theme, &d);
        } else if self.growing.as_ref().is_some_and(|g| g.name == name) {
            self.grow_card(ui, theme, &d);
        } else {
            let mut ask_remove = false;
            let mut ask_resize = false;
            let mut ask_grow = false;
            let mut allow = false;
            let cache = cache_now(&d);
            card(ui, theme, |ui| {
                ui.label(RichText::new("Changes").family(theme::semibold()).size(16.0));
                if self.windows && !d.mount_without_admin {
                    ui.label(format!(
                        "Mounting and unmounting {name} asks for administrator permission each time: it was set up \
                         by hand or by another account. Allowing this account to do it asks once more."
                    ));
                    allow = ui.add_enabled(!busy, Button::new("Mount and unmount without asking")).clicked();
                    ui.add_space(6.0);
                }
                if !self.windows {
                    ui.label(
                        RichText::new("Resizing the cache and growing the drive come to Linux and macOS later.")
                            .color(theme::weak(theme)),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    let resize = ui
                        .add_enabled(self.windows && cache.is_some() && !busy, Button::new("Resize the cache\u{2026}"));
                    ask_resize = resize
                        .on_disabled_hover_text(if !self.windows {
                            "Comes to Linux and macOS later"
                        } else if cache.is_none() {
                            "nasdisk cannot read where this drive's cache is"
                        } else {
                            "Wait for the change under way"
                        })
                        .clicked();
                    ask_grow = ui
                        .add_enabled(self.windows && !busy, Button::new("Grow the drive\u{2026}"))
                        .on_disabled_hover_text(if self.windows {
                            "Wait for the change under way"
                        } else {
                            "Comes to Linux and macOS later"
                        })
                        .clicked();
                    ask_remove = ui.add_enabled(!busy, Button::new("Remove\u{2026}")).clicked();
                });
            });
            if allow {
                self.allow_mount(name);
            }
            if ask_remove {
                self.removal = Some(Removal {
                    name: name.to_string(),
                    delete_cache: true,
                    running: false,
                    error: None,
                    shown: false,
                });
                self.progress.clear();
            }
            if ask_grow {
                self.growing = Some(Growing { name: name.to_string(), running: false, error: None, shown: false });
                self.progress.clear();
            }
            if let (true, Some(c)) = (ask_resize, &cache) {
                self.resizing = Some(Resizing {
                    name: name.to_string(),
                    disk: None,
                    cache_gib: (c.size + GIB / 2) / GIB,
                    fast_writes: c.log > 0,
                    log: LogSize::Current(c.log),
                    running: false,
                    error: None,
                    shown: false,
                });
                self.progress.clear();
                self.local_disks = None;
                self.worker.send(Job::LocalDisks);
            }
        }
        if let Some(mount) = action {
            self.change(name, mount);
        }
    }

    /// Asks before a drive is removed, then shows how it goes.
    fn removal_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let Some(r) = self.removal.as_mut() else { return };
        let mut go = false;
        let mut cancel = false;
        card(ui, theme, |ui| {
            ui.label(RichText::new(format!("Remove {}?", d.name)).family(theme::semibold()).size(16.0));
            ui.label(
                "nasdisk first writes everything the cache holds back to the NAS, then takes the drive off this \
                 computer. The volume on the NAS keeps everything it holds: it can be set up again, here or on \
                 another computer.",
            );
            ui.add_space(4.0);
            let cache = match cache_now(d) {
                Some(c) => format!(" ({} on {})", view::size(c.size), view::cache_place(&c.path)),
                None => String::new(),
            };
            ui.add_enabled(
                !r.running,
                egui::Checkbox::new(&mut r.delete_cache, format!("Delete the cache too{cache}")),
            );
            steps(ui, theme, &self.progress, r.running, r.error.is_some());
            if let Some(e) = &r.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!r.running, Button::new("Cancel")).clicked();
                go = ui.add_enabled(!r.running, danger_button(theme, "Remove the drive")).clicked();
            });
        });
        if !r.shown {
            r.shown = true;
            ui.scroll_to_cursor(Some(Align::Max));
        }
        if cancel {
            self.removal = None;
            self.progress.clear();
        } else if go {
            r.running = true;
            r.error = None;
            let delete_cache = r.delete_cache;
            self.progress.clear();
            self.worker.send(Job::Remove(Box::new(d.clone()), delete_cache));
        }
    }

    /// A new cache for the drive: where it goes, how big, and its writes;
    /// then how the change goes.
    fn resize_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let Some(now) = cache_now(d) else {
            self.resizing = None;
            return;
        };
        let Some(r) = self.resizing.as_mut() else { return };
        let mut change = None;
        let mut go = false;
        let mut cancel = false;
        card(ui, theme, |ui| {
            ui.label(RichText::new(format!("Resize the cache of {}", d.name)).family(theme::semibold()).size(16.0));
            let mut text = "nasdisk first writes everything the cache holds back to the NAS, then makes a new, empty \
                            cache, which fills again as the drive is used."
                .to_string();
            if d.service_state == "running" {
                text += " The drive is unmounted for a moment and mounted again: programs must close their files \
                         on it first.";
            }
            ui.label(text);
            ui.add_space(4.0);
            let disks = match &self.local_disks {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking at this computer's disks\u{2026}");
                    });
                    None
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::danger(theme), format!("Cannot list this computer's disks: {e}"));
                    None
                }
                Some(Ok(list)) => Some(list),
            };
            if let Some(disks) = disks {
                let here = disk_holding(disks, &now.path);
                if r.disk.is_none() {
                    r.disk = here;
                }
                ui.label(RichText::new("Where the cache lives").family(theme::semibold()));
                for (i, disk) in disks.iter().enumerate() {
                    let mut label = local_disk_label(disk);
                    if Some(i) == here {
                        label += ", where it is now";
                    }
                    let ok = disk.unsuitable.is_none() && !r.running;
                    if ui.add_enabled(ok, RadioButton::new(r.disk == Some(i), label)).clicked() {
                        r.disk = Some(i);
                    }
                }
                if let Some(disk) = r.disk.and_then(|i| disks.get(i)) {
                    // The old cache's room is free again on its own disk.
                    let freed = if r.disk == here { now.size } else { 0 };
                    let max = max_cache_gib(&LocalDisk { free_bytes: disk.free_bytes + freed, ..disk.clone() });
                    ui.add_space(8.0);
                    let heading = ui.label(RichText::new("Cache size").family(theme::semibold()));
                    if max >= MIN_CACHE_GIB {
                        r.cache_gib = r.cache_gib.clamp(MIN_CACHE_GIB, max);
                        ui.add_enabled(
                            !r.running,
                            Slider::new(&mut r.cache_gib, MIN_CACHE_GIB..=max).suffix(" GiB").logarithmic(true),
                        )
                        .labelled_by(heading.id);
                        let left = (disk.free_bytes + freed).saturating_sub(r.cache_gib * GIB);
                        ui.label(
                            RichText::new(format!(
                                "Leaves {} free on {}.",
                                view::size(left),
                                view::short_place(&disk.root)
                            ))
                            .color(theme::weak(theme)),
                        );
                        ui.add_space(8.0);
                        ui.label(RichText::new("Writes").family(theme::semibold()));
                        let fast = "Fast: a write is done once the SSD has it (recommended)";
                        if ui.add_enabled(!r.running, RadioButton::new(r.fast_writes, fast)).clicked() {
                            r.fast_writes = true;
                        }
                        let size = r.cache_gib * GIB;
                        if r.fast_writes {
                            write_log_control(ui, theme, !r.running, size, &mut r.log);
                        }
                        let safest = "Safest: every write waits for the NAS";
                        if ui.add_enabled(!r.running, RadioButton::new(!r.fast_writes, safest)).clicked() {
                            r.fast_writes = false;
                        }
                        let log = if r.fast_writes { r.log.bytes(size) } else { 0 };
                        let moved = r.disk != here;
                        ui.add_space(6.0);
                        egui::Grid::new("resize").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                            ui.label(RichText::new("Now").color(theme::weak(theme)));
                            ui.label(cache_text(now.size, &view::cache_place(&now.path), now.log));
                            ui.end_row();
                            ui.label(RichText::new("New").color(theme::weak(theme)));
                            ui.label(cache_text(size, &view::short_place(&disk.root), log));
                            ui.end_row();
                        });
                        if moved || size != now.size || log != now.log {
                            change = Some(CacheChange {
                                cache_root: moved.then(|| disk.root.clone()),
                                cache_size: size,
                                write_log: log,
                            });
                        }
                    } else {
                        ui.colored_label(theme::danger(theme), "Too little free space here for a cache.");
                    }
                }
            }
            steps(ui, theme, &self.progress, r.running, r.error.is_some());
            if let Some(e) = &r.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!r.running, Button::new("Cancel")).clicked();
                go = ui
                    .add_enabled(!r.running && change.is_some(), primary_button(theme, "Resize the cache"))
                    .on_disabled_hover_text("Pick another size, place or kind of writes")
                    .clicked();
                if r.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        if !r.shown {
            r.shown = true;
            ui.scroll_to_cursor(Some(Align::Max));
        }
        if cancel {
            self.resizing = None;
            self.progress.clear();
        } else if let (true, Some(change)) = (go, change) {
            r.running = true;
            r.error = None;
            self.progress.clear();
            self.message = None;
            self.busy.insert(d.name.clone());
            self.worker.send(Job::ResizeCache(Box::new(d.clone()), change));
        }
    }

    /// Says what growing the drive takes and does, then how it goes.
    fn grow_card(&mut self, ui: &mut Ui, theme: Theme, d: &DriveInfo) {
        let Some(g) = self.growing.as_mut() else { return };
        let mut go = false;
        let mut cancel = false;
        card(ui, theme, |ui| {
            ui.label(RichText::new(format!("Grow {}", d.name)).family(theme::semibold()).size(16.0));
            ui.label(
                "First make the drive's volume bigger on the NAS (on TrueNAS, edit the zvol under Datasets and give \
                 it a bigger size). Then Grow makes the drive and its file system fill the volume. What the drive \
                 holds stays, and so does its cache.",
            );
            if d.service_state == "running" {
                ui.label(
                    "The drive is unmounted for a moment and mounted again: programs must close their files on it \
                     first.",
                );
            }
            if let Some(size) = d.volumes.iter().find_map(|v| v.size_bytes) {
                ui.label(RichText::new(format!("The drive is {} now.", view::size(size))).color(theme::weak(theme)));
            }
            steps(ui, theme, &self.progress, g.running, g.error.is_some());
            if let Some(e) = &g.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!g.running, Button::new("Cancel")).clicked();
                go = ui.add_enabled(!g.running, primary_button(theme, "Grow the drive")).clicked();
                if g.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        if !g.shown {
            g.shown = true;
            ui.scroll_to_cursor(Some(Align::Max));
        }
        if cancel {
            self.growing = None;
            self.progress.clear();
        } else if go {
            g.running = true;
            g.error = None;
            self.progress.clear();
            self.message = None;
            self.busy.insert(d.name.clone());
            self.worker.send(Job::Grow(Box::new(d.clone())));
        }
    }

    // ----------------------------------------------------------- install --

    /// Install, for a copy that runs from where it was unzipped: nasdisk and
    /// the app go to Program Files, with a Start menu entry.
    fn install_card(&mut self, ui: &mut Ui, theme: Theme) {
        let Some(i) = self.install.clone() else { return };
        if i.is_installed || self.install_hidden {
            return;
        }
        let c = &self.installing;
        let same_installed = i.same_nasdisk && i.same_app;
        let (mut install, mut open, mut hide) = (false, false, false);
        card(ui, theme, |ui| {
            if let Some(done) = &c.done {
                ui.label(RichText::new("nasdisk is installed").family(theme::semibold()).size(16.0));
                ui.label(format!(
                    "{}. From now on, open nasdisk from the Start menu; this copy in {} is no longer needed.",
                    capitalized(done),
                    i.here
                ));
            } else if same_installed && c.error.is_none() && !c.running {
                ui.label(RichText::new("nasdisk is installed on this PC").family(theme::semibold()).size(16.0));
                ui.label(format!(
                    "This copy runs from {}. The installed one is the same, and opens from the Start menu.",
                    i.here
                ));
            } else {
                ui.label(RichText::new("Install nasdisk on this PC").family(theme::semibold()).size(16.0));
                ui.label(format!(
                    "This copy runs from {}. Install puts nasdisk and this app in {}, and adds nasdisk to the Start \
                     menu and to Installed apps. Windows asks for an administrator's permission once.",
                    i.here, i.folder
                ));
                if let Some(old) = &i.installed_version {
                    let mut text = match &i.version {
                        _ if i.same_nasdisk => {
                            format!("nasdisk {old} is there already: Install puts this app beside it.")
                        }
                        Some(new) if new != old => {
                            format!("nasdisk {old} is there now: Install replaces it with nasdisk {new}.")
                        }
                        // The same version built from other code (a test
                        // build), or one that does not say.
                        _ => format!(
                            "nasdisk {old} is there now, built differently: Install replaces it with this copy's."
                        ),
                    };
                    if !i.same_nasdisk && self.drives.iter().any(|d| d.service_state != "stopped") {
                        text += &format!(
                            " Drives that are mounted keep running nasdisk {old} until they are unmounted or Windows \
                             restarts."
                        );
                    }
                    ui.label(text);
                }
                steps(ui, theme, &self.progress, c.running, c.error.is_some());
                if let Some(e) = &c.error {
                    ui.colored_label(theme::danger(theme), capitalized(e));
                }
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if c.done.is_some() || (same_installed && c.error.is_none() && !c.running) {
                    open = primary(ui, theme, "Open the installed app").clicked();
                } else {
                    let label = if c.error.is_some() { "Try again" } else { "Install nasdisk" };
                    install = ui.add_enabled(!c.running, primary_button(theme, label)).clicked();
                }
                hide = ui.add_enabled(!c.running, Button::new("Not now")).clicked();
                if c.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        ui.add_space(10.0);
        if install {
            self.installing = AppChange { running: true, ..AppChange::default() };
            self.progress.clear();
            self.message = None;
            self.worker.send(Job::Install);
        } else if open {
            match self.worker.backend.open_installed() {
                Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => self.message = Some(Message { text: capitalized(&e), error: true }),
            }
        } else if hide {
            self.install_hidden = true;
        }
    }

    /// Takes nasdisk off this computer, once its drives are removed.
    fn uninstall_screen(&mut self, ui: &mut Ui, theme: Theme) {
        self.uninstall_seen = true;
        let folder = self.install.as_ref().map_or_else(crate::backend::install_folder_text, |i| i.folder.clone());
        let c = &self.uninstalling;
        let (mut go, mut cancel, mut close, mut to_drives) = (false, false, false, false);
        card(ui, theme, |ui| {
            if let Some(done) = &c.done {
                ui.label(RichText::new("nasdisk is uninstalled").family(theme::semibold()).size(17.0));
                ui.label(format!("{}. You can close this window.", capitalized(done)));
                ui.add_space(6.0);
                close = primary(ui, theme, "Close").clicked();
                return;
            }
            ui.label(RichText::new("Uninstall nasdisk").family(theme::semibold()).size(17.0));
            ui.label(format!(
                "This takes nasdisk and this app off this PC: the programs in {folder}, the entry in the Start menu \
                 and the one under Installed apps. Windows asks for an administrator's permission."
            ));
            if !self.loaded {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Looking for drives\u{2026}");
                });
                return;
            }
            if !self.drives.is_empty() && !c.running {
                let names: Vec<&str> = self.drives.iter().map(|d| d.name.as_str()).collect();
                ui.add_space(4.0);
                note_frame(ui, theme::danger(theme), |ui| {
                    ui.label(format!(
                        "Remove the drives first: {}. Removing a drive writes everything its cache holds back to the \
                         NAS, and its volume there keeps all it holds.",
                        list_names(&names)
                    ));
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    cancel = ui.button("Cancel").clicked();
                    to_drives = primary(ui, theme, "Go to the drives").clicked();
                });
                return;
            }
            steps(ui, theme, &self.progress, c.running, c.error.is_some());
            if let Some(e) = &c.error {
                ui.colored_label(theme::danger(theme), capitalized(e));
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                cancel = ui.add_enabled(!c.running, Button::new("Cancel")).clicked();
                go = ui.add_enabled(!c.running, danger_button(theme, "Uninstall nasdisk")).clicked();
                if c.running && self.progress.is_empty() {
                    ui.spinner();
                    ui.label("Waiting for permission\u{2026}");
                }
            });
        });
        if go {
            self.uninstalling = AppChange { running: true, ..AppChange::default() };
            self.progress.clear();
            self.message = None;
            self.worker.send(Job::Uninstall);
        } else if cancel {
            self.uninstall_seen = false;
            self.uninstalling = AppChange::default();
            self.progress.clear();
            self.screen = Screen::Drives;
        } else if to_drives {
            self.screen = Screen::Drives;
        } else if close {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // --------------------------------------------------------------- add --

    fn add_screen(&mut self, ui: &mut Ui, theme: Theme) {
        let mut go_to = None;
        ui.horizontal_top(|ui| {
            // The steps, down the left.
            ui.vertical(|ui| {
                ui.set_width(150.0);
                for (i, name) in STEPS.iter().enumerate() {
                    let current = i == self.wizard.step;
                    let done = i < self.wizard.step;
                    let text = RichText::new(format!("{}  {name}", i + 1));
                    let text = if current {
                        text.family(theme::semibold()).color(theme::accent(theme))
                    } else if done {
                        text
                    } else {
                        text.color(theme::weak(theme))
                    };
                    let r = ui.add(egui::Label::new(text).sense(if done { Sense::click() } else { Sense::hover() }));
                    if done && r.clicked() {
                        go_to = Some(i);
                    }
                    ui.add_space(4.0);
                }
            });
            ui.vertical(|ui| {
                card(ui, theme, |ui| match self.wizard.step {
                    0 => self.step_nas(ui, theme),
                    1 => self.step_volume(ui, theme),
                    2 => self.step_cache(ui, theme),
                    3 => self.step_drive(ui, theme),
                    _ => self.step_review(ui, theme),
                });
            });
        });
        if let Some(i) = go_to {
            self.wizard.step = i;
        }
    }

    fn step_heading(ui: &mut Ui, title: &str, text: &str, theme: Theme) {
        ui.label(RichText::new(title).family(theme::semibold()).size(18.0));
        ui.label(RichText::new(text).color(theme::weak(theme)));
        ui.add_space(6.0);
    }

    fn step_nas(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(ui, "Which NAS?", "nasdisk asks the NAS which volumes it offers over iSCSI.", theme);
        let w = &mut self.wizard;
        labelled_text(ui, theme, "NAS address (name or IP address)", &mut w.host, false);
        labelled_text(ui, theme, "Port", &mut w.port, false);
        ui.add_space(4.0);
        ui.label(RichText::new("Sign-in, if the NAS asks for one (CHAP)").family(theme::semibold()));
        labelled_text(ui, theme, "User name", &mut w.chap_user, false);
        labelled_text(ui, theme, "Secret", &mut w.chap_secret, true);
        if let Some(e) = &w.error {
            ui.colored_label(theme::danger(theme), capitalized(e));
        }
        // What Windows and TrueNAS take.
        let chap_ok = w.chap_user.trim().is_empty() || (12..=16).contains(&w.chap_secret.chars().count());
        if !chap_ok && !w.chap_secret.is_empty() {
            ui.colored_label(theme::danger(theme), "The secret must be 12 to 16 characters.");
        }
        let port = w.port.trim().parse::<u16>().ok().filter(|p| *p > 0);
        let ready = !w.host.trim().is_empty() && port.is_some() && chap_ok && !w.finding;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.add_enabled(ready, primary_button(theme, "Find volumes")).clicked() {
                w.finding = true;
                w.error = None;
                let nas = NasAddress {
                    host: w.host.trim().to_string(),
                    port: port.unwrap_or(3260),
                    chap_user: w.chap_user.trim().to_string(),
                    chap_secret: w.chap_secret.clone(),
                };
                self.worker.send(Job::FindVolumes(nas));
            }
            if w.finding {
                ui.spinner();
                ui.label("Asking the NAS\u{2026}");
            }
        });
    }

    fn step_volume(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(
            ui,
            "Which volume?",
            "The volume becomes the drive. A volume that is already a nasdisk drive keeps what it holds.",
            theme,
        );
        let w = &mut self.wizard;
        let volumes = match &w.volumes {
            Some(Ok(v)) => v.clone(),
            _ => Vec::new(),
        };
        if volumes.is_empty() {
            ui.label("The NAS offers no volumes to this computer. Make one on the NAS (a zvol shared over iSCSI).");
        }
        for (i, v) in volumes.iter().enumerate() {
            let what = match (&v.in_use_by, &v.contents) {
                (Some(d), _) => format!("used by the drive {d} on this computer"),
                (None, Contents::Blank) => "blank".to_string(),
                (None, Contents::Nasdisk(label)) if label.is_empty() => "already a nasdisk drive".to_string(),
                (None, Contents::Nasdisk(label)) => format!("already a nasdisk drive (\"{label}\")"),
                (None, Contents::Other(x)) => format!("holds other data ({x}), which would be erased"),
                (None, Contents::Unknown(why)) => format!("cannot be used: {why}"),
            };
            let size = if v.size > 0 { format!("{}, ", view::size(v.size)) } else { String::new() };
            let text = format!("{}: {size}{what}", v.short_name());
            if ui.add_enabled(v.usable(), egui::RadioButton::new(w.volume == Some(i), text)).clicked() {
                w.volume = Some(i);
                w.erase_ok = false;
            }
        }
        let chosen = w.volume.and_then(|i| volumes.get(i)).filter(|v| v.usable());
        let erases = chosen.is_some_and(|v| matches!(v.contents, Contents::Other(_)));
        if erases {
            ui.add_space(4.0);
            ui.checkbox(&mut w.erase_ok, RichText::new("Erase everything on this volume").color(theme::danger(theme)));
        }
        let ok = chosen.is_some() && (!erases || w.erase_ok);
        match next_back(ui, theme, ok, true) {
            Some(true) => {
                if let Some(v) = chosen {
                    w.name = suggested_name(v);
                    w.label = match &v.contents {
                        Contents::Nasdisk(l) => l.clone(),
                        _ => capitalized(&w.name),
                    };
                }
                w.step = 2;
            }
            Some(false) => w.step = 0,
            None => {}
        }
    }

    fn step_cache(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(
            ui,
            "Where does the cache go?",
            "The cache keeps what the drive reads and writes on this computer's SSD. Bigger holds more of the drive.",
            theme,
        );
        let w = &mut self.wizard;
        let disks = match &self.local_disks {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Looking at this computer's disks\u{2026}");
                });
                return;
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(theme), format!("Cannot list this computer's disks: {e}"));
                return;
            }
            Some(Ok(d)) => d.clone(),
        };
        // The volume's size, where the NAS told it: a cache need not be
        // bigger than what holds all of it.
        let volume_size = match &w.volumes {
            Some(Ok(v)) => w.volume.and_then(|i| v.get(i)).map(|v| v.size).filter(|&s| s > 0),
            _ => None,
        };
        let (fast, log) = (w.fast_writes, w.log);
        let whole = volume_size.map(|s| whole_volume_cache_gib(s, |cache| if fast { log.bytes(cache) } else { 0 }));
        if w.cache_disk.is_none() {
            w.cache_disk = disks.iter().position(|d| d.unsuitable.is_none() && d.kind == "ssd");
        }
        if w.cache_sized_for != w.volume {
            if let Some(d) = w.cache_disk.and_then(|i| disks.get(i)) {
                w.cache_gib = default_cache_gib(d, whole);
                w.cache_sized_for = w.volume;
            }
        }
        ui.label(RichText::new("Where the cache lives").family(theme::semibold()));
        for (i, d) in disks.iter().enumerate() {
            let ok = d.unsuitable.is_none();
            let label = local_disk_label(d);
            if ui.add_enabled(ok, egui::RadioButton::new(w.cache_disk == Some(i), label)).clicked() {
                w.cache_disk = Some(i);
                w.cache_gib = default_cache_gib(d, whole);
            }
        }
        let chosen = w.cache_disk.and_then(|i| disks.get(i)).cloned();
        if let Some(d) = &chosen {
            let max = max_cache_gib(d);
            ui.add_space(8.0);
            let heading = ui.label(RichText::new("Cache size").family(theme::semibold()));
            if max >= MIN_CACHE_GIB {
                let max = whole.map_or(max, |whole| max.min(whole.max(MIN_CACHE_GIB)));
                w.cache_gib = w.cache_gib.clamp(MIN_CACHE_GIB, max);
                ui.add(Slider::new(&mut w.cache_gib, MIN_CACHE_GIB..=max).suffix(" GiB").logarithmic(true))
                    .labelled_by(heading.id);
                let left = d.free_bytes.saturating_sub(w.cache_gib * GIB);
                let mut text = format!("Leaves {} free on {}.", view::size(left), view::short_place(&d.root));
                if whole.is_some_and(|whole| w.cache_gib >= whole) {
                    text += " Big enough to hold all of the volume.";
                }
                ui.label(RichText::new(text).color(theme::weak(theme)));
            } else {
                ui.colored_label(theme::danger(theme), "Too little free space here for a cache.");
            }
            ui.add_space(8.0);
            ui.label(RichText::new("Writes").family(theme::semibold()));
            if ui.radio(w.fast_writes, "Fast: a write is done once the SSD has it (recommended)").clicked() {
                w.fast_writes = true;
            }
            if w.fast_writes && max >= MIN_CACHE_GIB {
                write_log_control(ui, theme, true, w.cache_gib * GIB, &mut w.log);
            }
            if ui.radio(!w.fast_writes, "Safest: every write waits for the NAS").clicked() {
                w.fast_writes = false;
            }
        }
        let ok = chosen.is_some_and(|d| max_cache_gib(&d) >= MIN_CACHE_GIB);
        match next_back(ui, theme, ok, true) {
            Some(true) => {
                if w.mount_at.is_empty() {
                    w.mount_at = default_mount_at(self.windows, &w.name, &disks, &self.drives);
                }
                w.step = 3;
            }
            Some(false) => w.step = 1,
            None => {}
        }
    }

    fn step_drive(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(ui, "The drive", "How the drive appears on this computer.", theme);
        let w = &mut self.wizard;
        labelled_text(ui, theme, "Name (letters, digits and dashes)", &mut w.name, false);
        let taken = self.drives.iter().any(|d| d.name == w.name.trim());
        let name_ok = valid_name(w.name.trim()) && !taken;
        if taken {
            ui.colored_label(theme::danger(theme), "There is already a drive with this name.");
        } else if !w.name.is_empty() && !name_ok {
            ui.colored_label(theme::danger(theme), "Use letters, digits and dashes (not at either end).");
        }
        if self.windows {
            let used = used_letters(self.local_disks.as_ref(), &self.drives);
            let l = ui.label("Drive letter");
            ComboBox::from_id_salt("letter")
                .selected_text(w.mount_at.clone())
                .show_ui(ui, |ui| {
                    for c in 'D'..='Z' {
                        let letter = format!("{c}:");
                        if !used.contains(&c) {
                            ui.selectable_value(&mut w.mount_at, letter.clone(), letter);
                        }
                    }
                })
                .response
                .labelled_by(l.id);
        } else {
            labelled_text(ui, theme, "Mount at (a folder)", &mut w.mount_at, false);
        }
        let formats = w.volume.and_then(|i| match &w.volumes {
            Some(Ok(v)) => v.get(i).map(|v| !matches!(v.contents, Contents::Nasdisk(_))),
            _ => None,
        });
        let label_ok = formats != Some(true) || valid_label(w.label.trim());
        if formats == Some(true) {
            labelled_text(ui, theme, "Label", &mut w.label, false);
            if !label_ok {
                ui.colored_label(theme::danger(theme), "At most 32 characters, without \" \\ / * ? < > |");
            }
        }
        ui.checkbox(&mut w.at_startup, "Mount when the computer starts");
        let ok = name_ok && label_ok && !w.mount_at.trim().is_empty();
        match next_back(ui, theme, ok, true) {
            Some(true) => w.step = 4,
            Some(false) => w.step = 2,
            None => {}
        }
    }

    /// The plan the steps add up to, if they are complete.
    fn plan(&self) -> Option<Plan> {
        let w = &self.wizard;
        let volume = match &w.volumes {
            Some(Ok(v)) => v.get(w.volume?)?.clone(),
            _ => return None,
        };
        let disk = match &self.local_disks {
            Some(Ok(d)) => d.get(w.cache_disk?)?.clone(),
            _ => return None,
        };
        let cache_size = w.cache_gib * GIB;
        Some(Plan {
            name: w.name.trim().to_string(),
            nas: NasAddress {
                host: w.host.trim().to_string(),
                port: w.port.trim().parse().unwrap_or(3260),
                chap_user: w.chap_user.trim().to_string(),
                chap_secret: w.chap_secret.clone(),
            },
            format: !matches!(volume.contents, Contents::Nasdisk(_)),
            volume,
            cache_root: disk.root,
            cache_size,
            write_log: if w.fast_writes { w.log.bytes(cache_size) } else { 0 },
            mount_at: w.mount_at.trim().to_string(),
            label: w.label.trim().to_string(),
            at_startup: w.at_startup,
        })
    }

    fn step_review(&mut self, ui: &mut Ui, theme: Theme) {
        Self::step_heading(ui, "Review", "Nothing has changed yet. Set up makes the drive.", theme);
        let Some(plan) = self.plan() else {
            ui.label("A step is not finished yet.");
            return;
        };
        egui::Grid::new("review").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
            let mut row = |k: &str, v: String| {
                ui.label(RichText::new(k).color(theme::weak(theme)));
                ui.label(v);
                ui.end_row();
            };
            row("NAS", format!("{}:{}", plan.nas.host, plan.nas.port));
            row("Volume", format!("{}, {}", plan.volume.short_name(), view::size(plan.volume.size)));
            row("Cache", format!("{} on {}", view::size(plan.cache_size), view::short_place(&plan.cache_root)));
            row(
                "Writes",
                if plan.write_log > 0 {
                    format!("Fast, with a write log of {} in the cache", view::size(plan.write_log))
                } else {
                    "Safest: each write waits for the NAS".into()
                },
            );
            row("Drive", format!("{} at {}", plan.name, plan.mount_at));
            row("Mounts at startup", if plan.at_startup { "Yes".into() } else { "No".into() });
        });
        ui.add_space(6.0);
        if plan.format {
            ui.colored_label(
                theme::danger(theme),
                format!(
                    "Set up erases the volume {} and makes a new file system on it, labelled \"{}\".",
                    plan.volume.short_name(),
                    plan.label
                ),
            );
        } else {
            ui.label("The volume is already a nasdisk drive: what it holds stays.");
        }
        let w = &mut self.wizard;
        steps(ui, theme, &self.progress, w.setting_up, w.error.is_some());
        if let Some(e) = &w.error {
            ui.colored_label(theme::danger(theme), capitalized(e));
        }
        ui.add_space(8.0);
        let mut set_up = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(!w.setting_up, Button::new("Back")).clicked() {
                w.step = 3;
            }
            if ui.add_enabled(!w.setting_up, primary_button(theme, "Set up")).clicked() {
                set_up = true;
            }
            if w.setting_up && self.progress.is_empty() {
                ui.spinner();
                ui.label("Waiting for permission\u{2026}");
            }
        });
        if set_up {
            w.setting_up = true;
            w.error = None;
            self.progress.clear();
            self.worker.send(Job::SetUp(Box::new(plan)));
        }
    }
}

/// The drive here that already uses a NAS volume: the one with its serial
/// number, or, where the NAS showed no serial (it asks for a sign-in), the
/// one with its target's name.
fn used_by(drives: &[DriveInfo], v: &NasVolume) -> Option<String> {
    let uses = |d: &&DriveInfo| match (v.serial.as_str(), d.nas_serial()) {
        ("", _) | (_, None) => d.nas_target() == Some(v.target.as_str()),
        (serial, Some(s)) => s.eq_ignore_ascii_case(serial),
    };
    drives.iter().find(uses).map(|d| d.name.clone())
}

/// The smallest cache the steps offer.
const MIN_CACHE_GIB: u64 = 8;

/// The most cache a file system can take: nine tenths of its free space,
/// leaving at least 8 GiB.
fn max_cache_gib(d: &LocalDisk) -> u64 {
    (d.free_bytes / 10 * 9).min(d.free_bytes.saturating_sub(8 * GIB)) / GIB
}

/// A first guess at the cache's size: a third of the free space, at most
/// 1 TiB, and no more than holds all of the volume (`whole` GiB, where
/// known).
fn default_cache_gib(d: &LocalDisk, whole: Option<u64>) -> u64 {
    let gib = (d.free_bytes / 3 / GIB).clamp(MIN_CACHE_GIB, 1024).min(max_cache_gib(d).max(MIN_CACHE_GIB));
    whole.map_or(gib, |whole| gib.min(whole.max(MIN_CACHE_GIB)))
}

/// The cache that holds all of a volume of `size` bytes, in GiB: room for
/// all of it, the two maps of that room (a 8192nd each, see
/// nasdisk_engine::format; counted twice to be safe), a few MiB of headers,
/// and the write log `log_for` gives a cache of a size (in bytes).
fn whole_volume_cache_gib(size: u64, log_for: impl Fn(u64) -> u64) -> u64 {
    let mut gib = 0;
    loop {
        let log = log_for(gib * GIB);
        let need = (size + size / 2048 + log + (4 << 20)).div_ceil(GIB);
        if need <= gib {
            return gib;
        }
        gib = need;
    }
}

/// The name a drive on a volume gets at first: the volume's name in lower
/// case, without the "nasdisk-" its NAS target may start with (as
/// scripts/setup-drive.ps1 names them).
fn suggested_name(v: &NasVolume) -> String {
    let name = v.short_name().to_ascii_lowercase();
    match name.strip_prefix("nasdisk-") {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => name,
    }
}

/// The write log for fast writes: a sixteenth of the cache, 1 to 64 GiB.
pub fn write_log_size(cache: u64) -> u64 {
    (cache / 16 / GIB).clamp(1, 64) * GIB
}

/// The smallest write log nasdisk setup takes.
const MIN_LOG: u64 = 64 << 20;

/// The biggest write log a cache of `cache` bytes takes: half of it, in
/// whole MiB (as nasdisk setup checks).
fn max_log(cache: u64) -> u64 {
    (cache / 2) >> 20 << 20
}

/// The write log's size in a cache's settings, for fast writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogSize {
    /// The suggested size: a sixteenth of the cache, 1 to 64 GiB.
    Suggested,
    /// The drive's write log as it is (bytes; 0 for none), kept while it
    /// takes at most an eighth of the cache, else the suggested size.
    Current(u64),
    /// A size chosen with the slider, in bytes.
    Chosen(u64),
}

impl LogSize {
    /// The write log a cache of `cache` bytes gets.
    pub fn bytes(self, cache: u64) -> u64 {
        match self {
            LogSize::Current(now) if now > 0 && now <= cache / 8 => now,
            LogSize::Suggested | LogSize::Current(_) => write_log_size(cache),
            LogSize::Chosen(b) => b.clamp(MIN_LOG, max_log(cache).max(MIN_LOG)),
        }
    }
}

/// The write log's slider, under Fast: whole GiB, from 1 GiB to half of the
/// cache, with what it leaves for cached reads.
fn write_log_control(ui: &mut Ui, theme: Theme, enabled: bool, cache: u64, log: &mut LogSize) {
    let now = log.bytes(cache);
    let suggested = write_log_size(cache);
    let max = (max_log(cache) / GIB).max(1);
    ui.indent("write-log", |ui| {
        ui.horizontal(|ui| {
            let label = ui.label("Write log");
            let mut gib = ((now + GIB / 2) / GIB).clamp(1, max);
            let slider = Slider::new(&mut gib, 1..=max).suffix(" GiB").logarithmic(true);
            let r = ui.add_enabled(enabled, slider).labelled_by(label.id).on_hover_text(
                "Writes wait here until the NAS has them. Once it is full, writes go at the NAS's speed.",
            );
            if r.changed() {
                *log = LogSize::Chosen(gib * GIB);
            }
            if now != suggested {
                let text = format!("Use {} (suggested)", view::size(suggested));
                if ui.add_enabled(enabled, Button::new(text)).clicked() {
                    *log = LogSize::Suggested;
                }
            }
        });
        let now = log.bytes(cache);
        ui.label(
            RichText::new(format!(
                "{} for writes waiting for the NAS, {} for cached reads.",
                view::size(now),
                view::size(cache.saturating_sub(now))
            ))
            .color(theme::weak(theme)),
        );
    });
}

/// A drive's cache as it is.
struct CacheNow {
    path: String,
    size: u64,
    /// Its write log; 0 for none.
    log: u64,
}

/// A drive's cache, from its settings (what nasdisk reads when it starts),
/// else from its status file.
fn cache_now(d: &DriveInfo) -> Option<CacheNow> {
    let (set, st) = (d.settings.as_ref(), d.status.as_ref());
    Some(CacheNow {
        path: set.and_then(|s| s.cache_path.clone()).or_else(|| st.and_then(|s| s.cache_path.clone()))?,
        size: set.and_then(|s| s.cache_size_bytes).or_else(|| st.and_then(|s| s.cache_size))?,
        log: set.and_then(|s| s.log_size_bytes).or_else(|| st.and_then(|s| s.log_size)).unwrap_or(0),
    })
}

/// `300 GiB on C:, with a write log of 8 GiB`.
fn cache_text(size: u64, place: &str, log: u64) -> String {
    if log > 0 {
        format!("{} on {place}, with a write log of {}", view::size(size), view::size(log))
    } else {
        format!("{} on {place}, without a write log", view::size(size))
    }
}

/// The local file system a path is on: the one whose root is the longest
/// start of it.
fn disk_holding(disks: &[LocalDisk], path: &str) -> Option<usize> {
    let path = path.to_ascii_lowercase();
    disks
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            let root = d.root.to_ascii_lowercase();
            let root = root.trim_end_matches(['\\', '/']);
            path.strip_prefix(root).is_some_and(|rest| rest.starts_with(['\\', '/']))
        })
        .max_by_key(|(_, d)| d.root.len())
        .map(|(i, _)| i)
}

/// A place for a cache, as the Cache step lists it: `C: NVMe SSD, 612 GiB
/// free`.
fn local_disk_label(d: &LocalDisk) -> String {
    let place = view::short_place(&d.root);
    let kind = match d.kind.as_str() {
        "ssd" => "SSD",
        "hdd" => "hard disk",
        _ => "disk",
    };
    let on = [d.bus.as_str(), kind].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" ");
    let mut text = format!("{place} {on}, {} free", view::size(d.free_bytes));
    match d.unsuitable.as_deref() {
        Some(why) if d.kind == "hdd" => text += &format!(" ({})", why.trim_start_matches("a hard disk: ")),
        Some(why) => text += &format!(" ({why})"),
        None => {}
    }
    text
}

/// A drive name nasdisk setup takes: letters, digits and dashes, not at
/// either end.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

/// A file system label Windows takes: at most 32 characters, none of
/// `" \ / * ? < > |`.
pub fn valid_label(s: &str) -> bool {
    s.chars().count() <= 32 && !s.chars().any(|c| c.is_control() || "\"\\/*?<>|".contains(c))
}

/// The steps of a set up or remove so far: the ones done, then the one
/// under way, or the one that failed.
fn steps(ui: &mut Ui, theme: Theme, steps: &[String], running: bool, failed: bool) {
    if steps.is_empty() {
        return;
    }
    ui.add_space(6.0);
    for (i, step) in steps.iter().enumerate() {
        let last = i + 1 == steps.len();
        ui.horizontal(|ui| {
            if last && running {
                ui.spinner();
                ui.label(format!("{step}\u{2026}"));
            } else if last && failed {
                ui.colored_label(theme::danger(theme), format!("{step}: failed"));
            } else {
                ui.label(RichText::new(format!("{step}: done")).color(theme::weak(theme)));
            }
        });
    }
}

fn danger_button(theme: Theme, text: &str) -> Button<'static> {
    Button::new(RichText::new(text.to_string()).color(Color32::WHITE)).fill(theme::danger(theme))
}

/// Drive letters in use by local disks and by drives.
fn used_letters(disks: Option<&Result<Vec<LocalDisk>, String>>, drives: &[DriveInfo]) -> HashSet<char> {
    let mut used: HashSet<char> = ['A', 'B', 'C'].into();
    if let Some(Ok(d)) = disks {
        used.extend(d.iter().filter_map(|d| d.root.chars().next()).map(|c| c.to_ascii_uppercase()));
    }
    for d in drives {
        used.extend(d.volumes.iter().filter_map(|v| v.at.chars().next()).map(|c| c.to_ascii_uppercase()));
    }
    used
}

/// Where a new drive goes by default: the free letter the name starts
/// with, else the first free one from G; or /mnt/NAME.
fn default_mount_at(windows: bool, name: &str, disks: &[LocalDisk], drives: &[DriveInfo]) -> String {
    if windows {
        let used = used_letters(Some(&Ok(disks.to_vec())), drives);
        let first = name.chars().next().map(|c| c.to_ascii_uppercase()).filter(|c| ('D'..='Z').contains(c));
        first
            .into_iter()
            .chain('G'..='Z')
            .chain('D'..='F')
            .find(|c| !used.contains(c))
            .map(|c| format!("{c}:"))
            .unwrap_or_default()
    } else {
        format!("/mnt/{name}")
    }
}

/// Puts the content in a centred column of at most [`COLUMN`] points.
fn column(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let r = ui.available_rect_before_wrap();
    let w = r.width().min(COLUMN);
    let rect = Rect::from_min_size(egui::pos2(r.center().x - w / 2.0, r.top()), egui::vec2(w, r.height()));
    ui.scope_builder(UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)), add);
}

/// A card: a rounded, bordered box.
fn card<R>(ui: &mut Ui, theme: Theme, add: impl FnOnce(&mut Ui) -> R) -> R {
    let (fill, border) = theme::card(theme);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(10)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A coloured note across the column.
fn note_frame(ui: &mut Ui, color: Color32, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(color.gamma_multiply(0.12))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(8)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
    ui.add_space(8.0);
}

fn primary_button(theme: Theme, text: &str) -> Button<'static> {
    let fg = if theme == Theme::Dark { Color32::from_rgb(10, 20, 40) } else { Color32::WHITE };
    Button::new(RichText::new(text.to_string()).color(fg)).fill(theme::accent(theme))
}

fn primary(ui: &mut Ui, theme: Theme, text: &str) -> egui::Response {
    ui.add(primary_button(theme, text))
}

/// A small rounded label in the health's colour.
fn pill(ui: &mut Ui, theme: Theme, text: &str, h: Health) {
    let c = theme::health(theme, h);
    Frame::new().fill(c.gamma_multiply(0.15)).corner_radius(10).inner_margin(Margin::symmetric(8, 2)).show(ui, |ui| {
        ui.label(RichText::new(text).color(c).size(12.5));
    });
}

/// A thin bar filled to `fraction`; nothing when that is not known.
fn bar(ui: &mut Ui, theme: Theme, b: &Bar, color: Color32) {
    let Some(f) = b.fraction else { return };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 4.0, theme::track(theme));
    let f = f.clamp(0.0, 1.0);
    if f > 0.0 {
        let w = (rect.width() * f).max(8.0).min(rect.width());
        p.rect_filled(Rect::from_min_size(rect.min, egui::vec2(w, rect.height())), 4.0, color);
    }
}

/// A drive's card on the Drives screen.
fn drive_card(ui: &mut Ui, theme: Theme, v: &DriveView, name: &str, busy: bool) -> Option<Action> {
    let mut action = None;
    card(ui, theme, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&v.title).family(theme::semibold()).size(17.0));
            pill(ui, theme, &v.pill, v.health);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Manage").clicked() {
                    action = Some(Action::Manage(name.to_string()));
                }
                if busy {
                    ui.spinner();
                    ui.label(RichText::new("Waiting for permission\u{2026}").color(theme::weak(theme)));
                } else if v.can_unmount {
                    if ui.button("Unmount").clicked() {
                        action = Some(Action::Unmount(name.to_string()));
                    }
                } else if v.can_mount && primary(ui, theme, "Mount").clicked() {
                    action = Some(Action::Mount(name.to_string()));
                }
            });
        });
        if let Some(n) = &v.nas {
            ui.label(RichText::new(n).color(theme::weak(theme)));
        }
        if let Some(s) = &v.space {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Space on the drive");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(&s.text).color(theme::weak(theme)));
                });
            });
            bar(ui, theme, s, theme::accent(theme));
        }
        if let Some(c) = &v.cache {
            ui.add_space(4.0);
            ui.label(&c.text);
            bar(ui, theme, c, theme::health(theme, Health::Good));
        }
        let mut lines: Vec<&str> = Vec::new();
        lines.extend(v.reads.as_deref());
        lines.extend(v.writes.as_deref());
        lines.extend(v.notes.iter().map(String::as_str));
        if !lines.is_empty() {
            ui.add_space(2.0);
        }
        for l in lines {
            ui.label(RichText::new(l).color(theme::weak(theme)));
        }
    });
    action
}

/// A text field with a label that screen readers announce with it.
fn labelled_text(ui: &mut Ui, theme: Theme, label: &str, value: &mut String, password: bool) {
    let l = ui.label(label);
    // A box of its own: egui's plain field is white on the white card.
    let id = ui.make_persistent_id(("field", label));
    let (fill, border) = theme::field(theme);
    let border = if ui.memory(|m| m.has_focus(id)) { theme::accent(theme) } else { border };
    let frame =
        Frame::new().fill(fill).stroke(Stroke::new(1.0, border)).corner_radius(6).inner_margin(Margin::symmetric(8, 5));
    ui.add(TextEdit::singleline(value).id(id).password(password).frame(frame).desired_width(320.0)).labelled_by(l.id);
}

/// Back and Next; `Some(true)` for Next, `Some(false)` for Back.
fn next_back(ui: &mut Ui, theme: Theme, next_ok: bool, has_back: bool) -> Option<bool> {
    let mut out = None;
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if has_back && ui.button("Back").clicked() {
            out = Some(false);
        }
        if ui.add_enabled(next_ok, primary_button(theme, "Next")).clicked() {
            out = Some(true);
        }
    });
    out
}

/// `a`, `a and b`, `a, b and c`.
fn list_names(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The first letter in capitals, but for nasdisk's own name (and its
/// services' names), which stays as it is written.
fn capitalized(s: &str) -> String {
    if s.starts_with("nasdisk") {
        return s.to_string();
    }
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Settings;

    fn volume(target: &str, size: u64, serial: &str) -> NasVolume {
        NasVolume { target: target.into(), size, serial: serial.into(), contents: Contents::Blank, in_use_by: None }
    }

    fn drive(name: &str, target: &str, serial: Option<&str>) -> DriveInfo {
        let settings =
            Settings { nas_target: Some(target.into()), nas_serial: serial.map(Into::into), ..Settings::default() };
        DriveInfo { name: name.into(), settings: Some(settings), ..DriveInfo::default() }
    }

    #[test]
    fn a_volume_is_used_by_the_drive_with_its_serial_or_target() {
        let games = "iqn.2005-10.org.freenas.ctl:nasdisk-games";
        let drives = [drive("games", games, Some("093D9290AD13C59")), drive("other", "iqn.x:other", None)];
        assert_eq!(used_by(&drives, &volume(games, 1 << 40, "093d9290ad13c59")), Some("games".into()));
        // The NAS showed no serial (it asks for a sign-in): the name tells.
        assert_eq!(used_by(&drives, &volume(games, 0, "")), Some("games".into()));
        // A new volume behind the same name is not the drive's.
        assert_eq!(used_by(&drives, &volume(games, 1 << 40, "1234")), None);
        // A drive whose serial is not known: the name tells.
        assert_eq!(used_by(&drives, &volume("iqn.x:other", 1 << 30, "77")), Some("other".into()));
        assert_eq!(used_by(&drives, &volume("iqn.x:new", 1 << 30, "")), None);
    }

    #[test]
    fn a_drive_is_named_after_its_volume() {
        assert_eq!(suggested_name(&volume("iqn.2005-10.org.freenas.ctl:nasdisk-apptest", 0, "")), "apptest");
        assert_eq!(suggested_name(&volume("iqn.2005-10.org.freenas.ctl:Games", 0, "")), "games");
        assert_eq!(suggested_name(&volume("iqn.2005-10.org.freenas.ctl:nasdisk-", 0, "")), "nasdisk-");
        assert_eq!(capitalized(&suggested_name(&volume("iqn.x:nasdisk-apptest", 0, ""))), "Apptest");
    }

    #[test]
    fn the_cache_suggested_fits_the_volume() {
        let c = LocalDisk { free_bytes: 633 * GIB, kind: "ssd".into(), ..LocalDisk::default() };
        // A third of the free space, where the volume is bigger.
        assert_eq!(default_cache_gib(&c, None), 211);
        let fast = |cache| write_log_size(cache);
        assert_eq!(default_cache_gib(&c, Some(whole_volume_cache_gib(8 << 40, fast))), 211);
        // 16 GiB: room for it and a 1 GiB write log for fast writes.
        assert_eq!(whole_volume_cache_gib(16 * GIB, fast), 18);
        // 47 GiB: a 50 GiB cache gets a 3 GiB write log, so 51.
        assert_eq!(whole_volume_cache_gib(47 * GIB, fast), 51);
        assert_eq!(whole_volume_cache_gib(16 * GIB, |_| 0), 17);
        // A write log of 8 GiB chosen: 16 + 8, and a GiB for the maps.
        assert_eq!(whole_volume_cache_gib(16 * GIB, |cache| LogSize::Chosen(8 * GIB).bytes(cache)), 25);
        assert_eq!(default_cache_gib(&c, Some(18)), 18);
        // Never under the smallest cache the steps offer.
        assert_eq!(default_cache_gib(&c, Some(whole_volume_cache_gib(GIB, fast))), MIN_CACHE_GIB);
        // 8 TiB: its maps take 4 GiB.
        assert_eq!(whole_volume_cache_gib(8 << 40, |_| 0), 8192 + 4 + 1);
    }

    #[test]
    fn the_write_log_size() {
        // Suggested: a sixteenth of the cache, 1 to 64 GiB.
        assert_eq!(LogSize::Suggested.bytes(8 * GIB), GIB);
        assert_eq!(LogSize::Suggested.bytes(512 * GIB), 32 * GIB);
        assert_eq!(LogSize::Suggested.bytes(4096 * GIB), 64 * GIB);
        // The drive's own, while it takes at most an eighth of the cache.
        assert_eq!(LogSize::Current(8 * GIB).bytes(200 * GIB), 8 * GIB);
        assert_eq!(LogSize::Current(8 * GIB).bytes(32 * GIB), 2 * GIB);
        assert_eq!(LogSize::Current(0).bytes(200 * GIB), 12 * GIB);
        // Chosen: at most half of the cache, at least 64 MiB.
        assert_eq!(LogSize::Chosen(100 * GIB).bytes(1024 * GIB), 100 * GIB);
        assert_eq!(LogSize::Chosen(100 * GIB).bytes(150 * GIB), 75 * GIB);
        assert_eq!(LogSize::Chosen(1).bytes(150 * GIB), MIN_LOG);
        assert_eq!(max_log(GIB + 3), 512 << 20);
    }
}
