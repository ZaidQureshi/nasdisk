//! `nasdisk-app [--demo] [--uninstall]`: the window.

// No console window behind the app on Windows (debug builds keep one, for
// their messages).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui;
use nasdisk_app::app::Screen;
use nasdisk_app::backend::{Backend, Demo, System};
use nasdisk_app::{theme, App, Window};
use std::sync::Arc;

const USAGE: &str = "Usage: nasdisk-app [--demo] [--uninstall]

The nasdisk app: set up, mount and unmount nasdisk drives.

  --demo        Show made-up drives; nothing on this computer changes
  --uninstall   Open at Uninstall nasdisk (as Installed apps does)
  -V, --version Print the version
  -h, --help    Print this help

The app runs the nasdisk program beside it (or NASDISK_BIN, or the one
nasdisk installs) and asks for administrator permission for each change.
Run from where it was unzipped, it offers to install itself and nasdisk.
";

fn main() {
    let mut demo = false;
    let mut uninstall = false;
    // Not in the help: CI's check that the window opens and draws, on
    // machines with no graphics card. Exits 0 once it has drawn.
    let mut smoke_test = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--demo" => demo = true,
            "--uninstall" => uninstall = true,
            "--smoke-test" => smoke_test = true,
            "-V" | "--version" => {
                println!("nasdisk-app {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return;
            }
            other => {
                fail(&format!("unknown option {other:?}\n\n{USAGE}"));
                std::process::exit(2);
            }
        }
    }
    if smoke_test {
        // A window that never draws fails the check instead of hanging it.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(120));
            eprintln!("nasdisk-app: the window did not draw within 2 minutes");
            std::process::exit(3);
        });
    }
    let backend: Arc<dyn Backend> = if demo { Arc::new(Demo::new()) } else { Arc::new(System::new()) };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(if demo { "nasdisk (demo)" } else { "nasdisk" })
            .with_app_id("nasdisk")
            .with_inner_size([900.0, 720.0])
            .with_min_inner_size([640.0, 480.0]),
        wgpu_options: light_graphics(),
        ..Default::default()
    };
    let result = eframe::run_native(
        "nasdisk",
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            let mut app = App::new(backend);
            if uninstall {
                app.screen = Screen::Uninstall;
            }
            Ok(Box::new(Window { app, smoke_test: smoke_test.then_some(0) }))
        }),
    );
    if let Err(e) = result {
        let text = format!("The nasdisk window cannot open: {e}");
        if smoke_test {
            eprintln!("nasdisk-app: {text}");
        } else {
            fail(&text);
        }
        std::process::exit(1);
    }
}

/// The graphics settings of a window with little to draw: small blocks of
/// graphics memory (wgpu's default reserves blocks of 64 to 256 MiB, made
/// for games) and one frame queued at a time.
fn light_graphics() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{SurfaceConfig, WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu;
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    let usual = setup.device_descriptor.clone();
    setup.device_descriptor = Arc::new(move |adapter| wgpu::DeviceDescriptor {
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..usual(adapter)
    });
    WgpuConfiguration {
        surface: SurfaceConfig::LOW_LATENCY,
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    }
}

/// Says what went wrong where the person can see it: a message box on
/// Windows (where the app has no console), else on standard error.
fn fail(text: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(window: *mut std::ffi::c_void, text: *const u16, caption: *const u16, kind: u32) -> i32;
        }
        let wide = |s: &str| std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect::<Vec<u16>>();
        let (t, c) = (wide(text), wide("nasdisk"));
        const MB_ICONERROR: u32 = 0x10;
        // SAFETY: NUL-terminated strings; no owner window.
        unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_ICONERROR) };
    }
    eprintln!("nasdisk-app: {text}");
}
