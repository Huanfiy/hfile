mod archive;
mod config;
mod dir_jump;
mod fs_ops;
mod model;
mod session;
mod tab_groups;
mod thumb;
mod ui;

use config::Config;
use gtk4::{gdk, gio, glib, prelude::*};
use std::{ffi::OsString, path::PathBuf, sync::OnceLock};

// Restore the caller's environment when launching other applications.
static ORIGINAL_ENV: OnceLock<Vec<(&'static str, Option<OsString>)>> = OnceLock::new();

fn setup_runtime() {
    let cache = Config::home_dir().join("cache");
    let mut overrides: Vec<(&'static str, OsString)> =
        vec![("GST_REGISTRY_1_0", cache.join("gstreamer.bin").into())];

    // Redirect driver caches before GTK initializes. Keep driver defaults if a path is unavailable.
    for (key, backend) in [
        ("MESA_SHADER_CACHE_DIR", "mesa"),
        ("__GL_SHADER_DISK_CACHE_PATH", "nvidia"),
        ("CUDA_CACHE_PATH", "cuda"),
    ] {
        let dir = cache.join("gpu").join(backend);
        if let Ok(path) = std::fs::create_dir_all(&dir).and_then(|_| std::path::absolute(dir)) {
            overrides.push((key, path.into()));
        }
    }
    // On GTK 4.14/X11, GL had lower grid scroll latency than the default NGL.
    // Don't select a GPU, override an explicit renderer, or change GStreamer ranks.
    if gtk4::minor_version() == 14
        && std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("x11")
        && std::env::var_os("GSK_RENDERER").is_none()
    {
        overrides.push(("GSK_RENDERER", "gl".into()));
    }
    ORIGINAL_ENV.get_or_init(|| {
        overrides
            .into_iter()
            .map(|(key, value)| {
                let old = std::env::var_os(key);
                std::env::set_var(key, value);
                (key, old)
            })
            .collect()
    });
    // Keep large temporary decode buffers out of glibc's per-worker arenas.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
}

fn main() -> glib::ExitCode {
    let mut args = std::env::args_os().skip(1);
    let arg = args.next();
    let untargeted = arg.is_none();
    let dir = match arg {
        Some(arg) if arg == "--help" || arg == "-h" => {
            println!("Usage: hfile [DIRECTORY | --new-window]\nWithout arguments, resume the last session. --new-window opens home separately.");
            return glib::ExitCode::SUCCESS;
        }
        Some(arg) if arg == "--new-window" => Config::default_start_dir(),
        Some(arg) => PathBuf::from(arg),
        None => Config::default_start_dir(),
    };
    if args.next().is_some() || !dir.is_dir() {
        eprintln!("Usage: hfile [DIRECTORY | --new-window] (expected one existing directory)");
        return glib::ExitCode::FAILURE;
    }
    let dir = dir.canonicalize().unwrap_or(dir);
    setup_runtime();
    let config = Config::load();
    thumb::spawn_lazy_cache_prune(config.cache_max_mb);
    glib::set_prgname(Some("hfile"));
    let app = gtk4::Application::builder()
        .application_id("com.huanfly.hfile")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| {
        let settings = gtk4::Settings::default().unwrap();
        // Use the base GTK theme so the app can switch both ways even under Yaru-dark.
        if let Some(theme) = settings.gtk_theme_name() {
            if let Some(light) = theme.strip_suffix("-dark") {
                settings.set_gtk_theme_name(Some(light));
            }
        }
    });
    app.connect_activate(move |app| {
        let state = ui::AppState::new(config.clone());
        gtk4::style_context_add_provider_for_display(
            &gdk::Display::default().unwrap(),
            &state.css_provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let owner = if untargeted {
            session::Owner::acquire(Config::home_dir()).unwrap_or_else(|e| {
                eprintln!("无法锁定会话，使用临时窗口：{e}");
                None
            })
        } else {
            None
        };
        ui::window::present(app, state, dir.clone(), owner);
    });
    app.run_with_args(&["hfile"])
}
