//! `startup.log` in the settings folder: how the window was set up (renderer, graphics driver, screen
//! and scale), rewritten at every start. It is there for "the window is black/empty" reports, when the
//! user can't see anything in the app to tell us.

use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

fn path() -> std::path::PathBuf {
    crate::config::data_dir().join("startup.log")
}

/// Starts a new log (the previous start's is replaced).
pub fn begin() {
    let _ = std::fs::create_dir_all(crate::config::data_dir());
    let _ = std::fs::write(path(), "");
    log(&format!("RadioMaster {} on {} {}", crate::updater::CURRENT, std::env::consts::OS, std::env::consts::ARCH));
    for k in [
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "LIBGL_ALWAYS_SOFTWARE",
        "WGPU_BACKEND",
        "RADIOMASTER_RENDERER",
    ] {
        if let Ok(v) = std::env::var(k) {
            log(&format!("{k}={v}"));
        }
    }
}

/// Adds a line (also printed to the terminal).
pub fn log(line: &str) {
    let line = format!("{} {line}", chrono::Local::now().format("%H:%M:%S%.3f"));
    eprintln!("{line}");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path()) {
        let _ = writeln!(f, "{line}");
    }
}

/// The graphics driver the window got.
pub fn graphics(cc: &eframe::CreationContext<'_>) {
    if let Some(gl) = &cc.gl {
        use eframe::glow::HasContext;
        // SAFETY: plain glGetString queries on the context eframe just made current
        let (vendor, renderer, version) = unsafe {
            (
                gl.get_parameter_string(eframe::glow::VENDOR),
                gl.get_parameter_string(eframe::glow::RENDERER),
                gl.get_parameter_string(eframe::glow::VERSION),
            )
        };
        log(&format!("renderer: OpenGL (glow) · {vendor} · {renderer} · {version}"));
    }
    #[cfg(target_os = "linux")]
    if let Some(rs) = &cc.wgpu_render_state {
        let i = rs.adapter.get_info();
        log(&format!("renderer: wgpu · {:?} · {} · driver {} {}", i.backend, i.name, i.driver, i.driver_info));
    }
}

static FRAMES: AtomicU32 = AtomicU32::new(0);

/// Called every frame: records the window and scale on the first few frames, then does nothing.
pub fn frame(ctx: &eframe::egui::Context) {
    let n = FRAMES.fetch_add(1, Ordering::Relaxed);
    if !(n < 3 || n == 30) {
        return;
    }
    // read before ctx.input: calling back into the context inside its closure would deadlock
    let zoom = ctx.zoom_factor();
    let line = ctx.input(|i| {
        let v = i.viewport();
        format!(
            "frame {}: area {:?} · points per pixel {:.2} (native {:?}) · zoom {:.2} · window {:?} · monitor {:?} · focused {}",
            n + 1,
            i.screen_rect.size(),
            i.pixels_per_point,
            v.native_pixels_per_point,
            zoom,
            v.inner_rect.map(|r| r.size()),
            v.monitor_size,
            i.focused
        )
    });
    log(&line);
}
