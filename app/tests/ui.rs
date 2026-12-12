//! The window, clicked through: the Drives screen, Mount and Unmount,
//! Manage, and the five steps of Add a drive, against the demo (whose
//! clock stands still). Screenshots of each screen are compared with
//! tests/snapshots on Linux, where they were made (`UPDATE_SNAPSHOTS=1
//! cargo test` makes them again); other systems draw text slightly
//! differently.

use eframe::egui::{self, accesskit::Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::{Harness, SnapshotOptions};
use nasdisk_app::backend::{Backend, CacheChange, Demo, NasAddress, NasVolume, Plan};
use nasdisk_app::model::{DriveInfo, LocalDisk, Status};
use nasdisk_app::{theme, App};
use std::sync::Arc;

/// 2026-12-12 14:00 UTC.
const NOW: u64 = 1_797_084_000;

fn harness_with(backend: Arc<dyn Backend>, theme_: Theme) -> Harness<'static, App> {
    Harness::builder()
        .with_size(egui::vec2(900.0, 720.0))
        .with_theme(theme_)
        .with_render_cursor(false)
        .with_context_setup(theme::install)
        .build_ui_state(|ui, app: &mut App| app.show(ui), App::for_tests(backend))
}

/// The demo as it looks on Windows (drive letters), the system the
/// screenshots show.
fn harness() -> Harness<'static, App> {
    harness_with(Arc::new(Demo::at(NOW, true)), Theme::Light)
}

/// Compares with the snapshot on Linux; elsewhere only draws it.
fn snapshot(h: &mut Harness<'_, App>, name: &str) {
    if cfg!(target_os = "linux") {
        h.snapshot_options(name, &SnapshotOptions::new().threshold(1.0).max_failed_pixels(40));
    } else {
        let _ = h.render();
    }
}

fn has(h: &Harness<'_, App>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

#[test]
fn the_drives_screen_shows_each_drive() {
    let mut h = harness();
    h.run();
    for text in [
        "Mounted",
        "Unmounted",
        "NAS connected",
        "Space on the drive",
        "1.1 TiB used of 8 TiB",
        "Cache on",
        "96% of reads came from the SSD in the last minute",
        "Not yet on the NAS: 1.2 GiB, being sent at 310 MiB/s",
        "Everything is on the NAS",
        "Mount at startup is off",
        "Demo: these drives are made up",
    ] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    snapshot(&mut h, "drives");
}

#[test]
fn the_drives_screen_in_dark() {
    let mut h = harness_with(Arc::new(Demo::at(NOW, true)), Theme::Dark);
    h.run();
    assert!(has(&h, "NAS connected"));
    snapshot(&mut h, "drives-dark");
}

#[test]
fn unmount_and_mount_change_the_cards() {
    let mut h = harness();
    h.run();
    h.get_by_label("Unmount").click();
    h.run();
    assert_eq!(h.query_all_by_label("Unmounted").count(), 2);
    assert!(has(&h, "Done: games is unmounted."));
    // The first card's Mount now: games.
    h.query_all_by_label("Mount").next().unwrap().click();
    h.run();
    assert!(has(&h, "Done: games is mounted."));
    assert_eq!(h.query_all_by_label("Unmounted").count(), 1);
    h.get_by_label("Dismiss").click();
    h.run();
    assert!(!has(&h, "Done:"));
}

#[test]
fn manage_shows_what_the_drive_is_made_of() {
    let mut h = harness();
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    for text in ["Manage games", "Cache file", "games-cache.bin", "Write log", "32 GiB, 1.2 GiB not yet on the NAS"] {
        assert!(has(&h, text), "{text:?} is missing");
    }
    snapshot(&mut h, "manage");
    h.get_by_label_contains("Drives").click();
    h.run();
    assert!(has(&h, "Add a drive"));
}

#[test]
fn add_a_drive_in_five_steps() {
    let mut h = harness();
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    assert!(has(&h, "Which NAS?"));
    // Find volumes waits for an address.
    assert!(h.get_by_label("Find volumes").accesskit_node().is_disabled());
    let address = "NAS address (name or IP address)";
    h.get_by_role_and_label(Role::TextInput, address).focus();
    h.run();
    h.get_by_role_and_label(Role::TextInput, address).type_text("nas.local");
    h.run();
    snapshot(&mut h, "add-nas");
    h.get_by_label("Find volumes").click();
    h.run();

    assert!(has(&h, "Which volume?"));
    // The volume the games drive uses cannot be picked again.
    assert!(has(&h, "games: 8 TiB, used by the drive games on this computer"));
    assert!(h.get_by_label_contains("games: 8 TiB").accesskit_node().is_disabled());
    // A volume that holds other data needs the erase box ticked.
    h.get_by_label_contains("backup: 2 TiB").click();
    h.run();
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
    h.get_by_label("Erase everything on this volume").click();
    h.run();
    assert!(!h.get_by_label("Next").accesskit_node().is_disabled());
    h.get_by_label_contains("media: 4 TiB, blank").click();
    h.run();
    h.get_by_label("Next").click();
    h.run();

    assert!(has(&h, "Where does the cache go?"));
    assert!(has(&h, "too slow for a cache"));
    snapshot(&mut h, "add-cache");
    h.get_by_label("Next").click();
    h.run();

    assert!(has(&h, "The drive"));
    // Windows: a drive letter, the name's own letter when it is free.
    let letter = h.get_by_role_and_label(Role::ComboBox, "Drive letter");
    assert_eq!(letter.accesskit_node().value().as_deref(), Some("M:"));
    snapshot(&mut h, "add-drive");
    h.get_by_label("Next").click();
    h.run();

    assert!(has(&h, "Review"));
    assert!(has(&h, "Set up erases the volume media"));
    assert!(has(&h, "media at M:"));
    snapshot(&mut h, "add-review");
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Done: the drive media is set up and mounted at M:."));
    assert_eq!(h.query_all_by_label("Mounted").count(), 2);
}

/// The demo, but setting up fails at the login to the NAS.
struct LoginFails(Demo);

impl Backend for LoginFails {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        self.0.drives()
    }
    fn status(&self, path: &str) -> Result<Status, String> {
        self.0.status(path)
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        self.0.local_disks()
    }
    fn mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.mount(d)
    }
    fn unmount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.unmount(d)
    }
    fn allow_mount(&self, d: &DriveInfo) -> Result<String, String> {
        self.0.allow_mount(d)
    }
    fn find_volumes(&self, nas: &NasAddress) -> Result<Vec<NasVolume>, String> {
        self.0.find_volumes(nas)
    }
    fn set_up(&self, _: &Plan, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Checking the request");
        progress("Writing the drive's settings");
        progress("Logging in to the volume on the NAS");
        Err("cannot log in to the NAS volume: authentication failed (CHAP name or secret)".into())
    }
    fn remove(&self, d: &DriveInfo, delete_cache: bool, progress: &dyn Fn(&str)) -> Result<String, String> {
        self.0.remove(d, delete_cache, progress)
    }
    fn resize_cache(&self, _: &DriveInfo, _: &CacheChange, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Writing everything back to the NAS and releasing the volume");
        Err("nasdisk-games refused to detach: game.exe has G:\\save.dat open. Close it and try again.".into())
    }
    fn grow(&self, _: &DriveInfo, progress: &dyn Fn(&str)) -> Result<String, String> {
        progress("Unmounting the drive");
        progress("Growing the drive to fill its volume on the NAS");
        Err("the NAS volume (8.0 TiB) has no room for a bigger drive than the 8.0 TiB it is: make the volume bigger \
             on the NAS first"
            .into())
    }
    fn windows(&self) -> bool {
        true
    }
}

#[test]
fn a_set_up_that_fails_shows_where() {
    let mut h = harness_with(Arc::new(LoginFails(Demo::at(NOW, true))), Theme::Light);
    to_the_drive_step(&mut h);
    h.get_by_label("Next").click();
    h.run();
    h.get_by_label("Set up").click();
    h.run();
    assert!(has(&h, "Checking the request: done"));
    assert!(has(&h, "Logging in to the volume on the NAS: failed"));
    assert!(has(&h, "authentication failed (CHAP name or secret)"));
    // Still on the review, to go back and fix the sign-in.
    assert!(!h.get_by_label("Set up").accesskit_node().is_disabled());
    snapshot(&mut h, "add-failed");
}

#[test]
fn remove_a_drive() {
    let mut h = harness();
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Remove\u{2026}").click();
    h.run();
    assert!(has(&h, "Remove games?"));
    assert!(has(&h, "Delete the cache too (1 TiB on C:)"));
    snapshot(&mut h, "manage-remove");
    // Cancel changes nothing.
    h.get_by_label("Cancel").click();
    h.run();
    assert!(!has(&h, "Remove games?"));
    h.get_by_label("Remove\u{2026}").click();
    h.run();
    h.get_by_label("Remove the drive").click();
    h.run();
    assert!(has(&h, "Done: the drive games is removed; its volume on the NAS keeps everything it holds."));
    assert!(has(&h, "Add a drive"));
    assert_eq!(h.query_all_by_label("Manage").count(), 1);
}

#[test]
fn a_drive_set_up_by_hand_can_stop_asking_for_permission() {
    let mut h = harness();
    h.run();
    // The games drive was set up by hand; scratch from the app.
    assert!(has(
        &h,
        "Mount and Unmount ask for administrator permission for games; Manage can stop that. Manage \
                     shows a drive's settings, cache and write log."
    ));
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    assert!(has(&h, "Mounting and unmounting games asks for administrator permission each time"));
    h.get_by_label("Mount and unmount without asking").click();
    h.run();
    assert!(has(&h, "Done: this account can mount and unmount the drive games without administrator rights."));
    assert!(h.query_by_label("Mount and unmount without asking").is_none());
    h.get_by_label("\u{2190} Drives").click();
    h.run();
    assert!(has(&h, "Manage shows a drive's settings, cache and write log."));
}

#[test]
fn resize_a_cache() {
    let mut h = harness();
    h.run();
    // scratch: 200 GiB on D:, with a write log of 8 GiB.
    h.query_all_by_label("Manage").nth(1).unwrap().click();
    h.run();
    h.get_by_label("Resize the cache\u{2026}").click();
    h.run();
    assert!(has(&h, "Resize the cache of scratch"));
    assert!(has(&h, "D: SATA SSD, 201 GiB free, where it is now"));
    assert!(has(&h, "200 GiB on D:, with a write log of 8 GiB"));
    // Nothing changes yet.
    assert!(h.get_by_label("Resize the cache").accesskit_node().is_disabled());
    h.get_by_role_and_label(Role::Slider, "Cache size").set_value_accesskit(300.0);
    h.run();
    assert!(has(&h, "300 GiB on D:, with a write log of 8 GiB"));
    assert!(has(&h, "Leaves 101 GiB free on D:."));
    snapshot(&mut h, "manage-resize");
    // Onto C:, without a write log.
    h.get_by_label_contains("C: NVMe SSD").click();
    h.run();
    h.get_by_label("Safest: every write waits for the NAS").click();
    h.run();
    assert!(has(&h, "300 GiB on C:, without a write log"));
    h.get_by_label("Resize the cache").click();
    h.run();
    assert!(has(&h, "Done: the cache of scratch is now 300 GiB on C:, empty: it fills again as the drive is used."));
    assert!(has(&h, r"C:\ProgramData\nasdisk\scratch-cache.bin"));
    assert!(h.query_by_label("Resize the cache of scratch").is_none());
}

#[test]
fn a_resize_that_fails_says_why() {
    let mut h = harness_with(Arc::new(LoginFails(Demo::at(NOW, true))), Theme::Light);
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Resize the cache\u{2026}").click();
    h.run();
    // games is mounted: it is unmounted for a moment.
    assert!(has(&h, "programs must close their files on it first"));
    h.get_by_role_and_label(Role::Slider, "Cache size").set_value_accesskit(512.0);
    h.run();
    h.get_by_label("Resize the cache").click();
    h.run();
    assert!(has(&h, "Writing everything back to the NAS and releasing the volume: failed"));
    assert!(has(&h, "game.exe has G:\\save.dat open"));
    // Still there, to try again once the program is closed.
    assert!(!h.get_by_label("Resize the cache").accesskit_node().is_disabled());
}

#[test]
fn grow_a_drive() {
    let mut h = harness();
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Grow the drive\u{2026}").click();
    h.run();
    assert!(has(&h, "Grow games"));
    assert!(has(&h, "First make the drive's volume bigger on the NAS"));
    assert!(has(&h, "The drive is 8 TiB now."));
    snapshot(&mut h, "manage-grow");
    h.get_by_label("Grow the drive").click();
    h.run();
    assert!(has(&h, "Done: the drive games is now 12 TiB, and so is its file system."));
    assert!(has(&h, "12 TiB"));
    assert!(h.query_by_label("Grow games").is_none());
}

#[test]
fn growing_before_the_volume_is_bigger_says_so() {
    let mut h = harness_with(Arc::new(LoginFails(Demo::at(NOW, true))), Theme::Light);
    h.run();
    h.query_all_by_label("Manage").next().unwrap().click();
    h.run();
    h.get_by_label("Grow the drive\u{2026}").click();
    h.run();
    h.get_by_label("Grow the drive").click();
    h.run();
    assert!(has(&h, "Unmounting the drive: done"));
    assert!(has(&h, "Growing the drive to fill its volume on the NAS: failed"));
    assert!(has(&h, "make the volume bigger on the NAS first"));
    assert!(!h.get_by_label("Grow the drive").accesskit_node().is_disabled());
}

/// Goes to the drive step of Add a drive, with the blank volume.
fn to_the_drive_step(h: &mut Harness<'_, App>) {
    h.run();
    h.get_by_label("Add a drive").click();
    h.run();
    let address = "NAS address (name or IP address)";
    h.get_by_role_and_label(Role::TextInput, address).focus();
    h.run();
    h.get_by_role_and_label(Role::TextInput, address).type_text("nas.local");
    h.run();
    h.get_by_label("Find volumes").click();
    h.run();
    h.get_by_label_contains("media: 4 TiB, blank").click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    h.get_by_label("Next").click();
    h.run();
    assert!(has(h, "The drive"));
}

#[test]
fn linux_and_macos_mount_at_a_folder() {
    let mut h = harness_with(Arc::new(Demo::at(NOW, false)), Theme::Light);
    to_the_drive_step(&mut h);
    assert!(h.query_by_label("Drive letter").is_none());
    let folder = h.get_by_role_and_label(Role::TextInput, "Mount at (a folder)");
    assert_eq!(folder.accesskit_node().value().as_deref(), Some("/mnt/media"));
    h.get_by_label("Next").click();
    h.run();
    assert!(has(&h, "media at /mnt/media"));
}

#[test]
fn a_name_in_use_is_refused() {
    let mut h = harness();
    to_the_drive_step(&mut h);
    let name = "Name (letters, digits and dashes)";
    h.get_by_role_and_label(Role::TextInput, name).focus();
    h.run();
    // Select the suggested name and type over it.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_role_and_label(Role::TextInput, name).type_text("games");
    h.run();
    assert!(has(&h, "There is already a drive with this name."));
    assert!(h.get_by_label("Next").accesskit_node().is_disabled());
}

/// A backend that cannot list anything.
struct Broken;

impl Backend for Broken {
    fn drives(&self) -> Result<Vec<DriveInfo>, String> {
        Err("cannot run nasdisk: not found".into())
    }
    fn status(&self, _: &str) -> Result<Status, String> {
        Err("no".into())
    }
    fn local_disks(&self) -> Result<Vec<LocalDisk>, String> {
        Err("no".into())
    }
    fn mount(&self, _: &DriveInfo) -> Result<String, String> {
        Err("no".into())
    }
    fn unmount(&self, _: &DriveInfo) -> Result<String, String> {
        Err("no".into())
    }
    fn allow_mount(&self, _: &DriveInfo) -> Result<String, String> {
        Err("no".into())
    }
    fn find_volumes(&self, _: &NasAddress) -> Result<Vec<NasVolume>, String> {
        Err("no".into())
    }
    fn set_up(&self, _: &Plan, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
    fn remove(&self, _: &DriveInfo, _: bool, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
    fn resize_cache(&self, _: &DriveInfo, _: &CacheChange, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
    fn grow(&self, _: &DriveInfo, _: &dyn Fn(&str)) -> Result<String, String> {
        Err("no".into())
    }
}

#[test]
fn an_error_says_what_went_wrong() {
    let mut h = harness_with(Arc::new(Broken), Theme::Light);
    h.run();
    assert!(has(&h, "Cannot list the drives"));
    assert!(has(&h, "cannot run nasdisk: not found"));
    h.get_by_label("Try again").click();
    h.run();
    assert!(has(&h, "Cannot list the drives"));
}
