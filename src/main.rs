#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]
mod app;
mod audio;
mod auth;
mod azuracast;
mod browser;
mod cleanup;
mod config;
mod controls;
mod dsp;
mod engine;
mod fade;
mod generator;
mod i18n;
mod items;
mod library;
mod link;
mod live;
mod media;
mod mic;
mod midi;
mod pdf;
mod playout;
mod plugins;
mod recorder;
mod remote;
mod report;
mod scheduler;
mod startlog;
mod stream;
mod theme;
mod tls;
mod updater;
mod video;
mod workzones;

use parking_lot::Mutex;

/// The RadioMaster icon (window title bar / taskbar).
pub fn app_icon() -> Option<eframe::egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../assets/icon.png")).ok()?.to_rgba8();
    Some(eframe::egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() })
}
use std::{sync::Arc, thread, time::Duration};

/// How the window draws, from `--renderer glow|wgpu` or RADIOMASTER_RENDERER (wgpu is Linux only).
fn renderer_choice(args: &[String]) -> eframe::Renderer {
    let named = args
        .iter()
        .position(|a| a == "--renderer")
        .and_then(|i| args.get(i + 1).cloned())
        .or_else(|| args.iter().find_map(|a| a.strip_prefix("--renderer=").map(str::to_string)))
        .or_else(|| std::env::var("RADIOMASTER_RENDERER").ok())
        .unwrap_or_default()
        .to_lowercase();
    #[cfg(target_os = "linux")]
    if named == "wgpu" || named == "vulkan" {
        return eframe::Renderer::Wgpu;
    }
    if !named.is_empty() && named != "glow" && named != "opengl" {
        eprintln!("--renderer {named}: not available here, using OpenGL (glow)");
    }
    eframe::Renderer::Glow
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("RadioMaster {}\n", updater::CURRENT);
        println!("  --software-render   draw with the CPU (Mesa llvmpipe) instead of the graphics driver");
        #[cfg(target_os = "linux")]
        println!("  --renderer wgpu     draw with Vulkan (wgpu) instead of OpenGL, for a black window");
        println!("  --renderer glow     draw with OpenGL (the default)");
        println!("\nstartup.log in the settings folder records the graphics driver and screen it found.");
        return Ok(());
    }
    if args.iter().any(|a| a == "--software-render") {
        // read by Mesa when the OpenGL driver loads, so it has to be set before the window is made
        std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
    }
    let renderer = renderer_choice(&args);
    startlog::begin();
    startlog::log(&format!("renderer asked for: {renderer}"));
    // release builds have no console window: keep a record of any crash
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("{} RadioMaster crashed: {info}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        eprintln!("{msg}");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(config::data_dir().join("crash.log")) {
            use std::io::Write;
            let _ = f.write_all(msg.as_bytes());
        }
    }));
    let engine = engine::Engine::new_detached();
    let cfg = config::Config::load();
    if let Err(e) = i18n::load(&cfg.language) {
        eprintln!("language: {e}");
    }
    engine.set_volume(cfg.volume);
    let remote = cfg.remote.clone();
    // a server-only computer (enterprise setup) keeps its own station off the air
    let held = auth::Accounts::load().server_only();
    let core = Arc::new(Mutex::new(playout::Playout::new_held(engine, cfg, held)));
    if remote.enabled && !held {
        remote::spawn(core.clone(), remote.port, remote.password);
    }

    // Automation thread: keeps playing/advancing/scheduling even if the window is minimized.
    {
        let c = core.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(50));
            c.lock().tick();
        });
    }

    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 780.0])
        .with_min_inner_size([760.0, 480.0])
        .with_title("RadioMaster — Radio Automation")
        .with_app_id("RadioMaster");
    if let Some(icon) = app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    // vsync off: with Additional windows open, each window would otherwise wait for its own screen refresh
    // in turn and the whole UI would slow down. egui only redraws when something changes, so this costs nothing.
    let opts = eframe::NativeOptions { viewport, vsync: false, renderer, ..Default::default() };
    let result = eframe::run_native(
        "RadioMaster",
        opts,
        Box::new(move |cc| {
            startlog::graphics(cc);
            Ok(Box::new(app::App::new(cc, core)))
        }),
    );
    if let Err(e) = &result {
        startlog::log(&format!("the window could not start: {e}"));
    }
    result
}
