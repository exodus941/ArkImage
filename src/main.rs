#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// macOS: decoded images are freed after upload to the GPU, but the system allocator keeps
/// large freed blocks cached (350 MB stayed after one 6016 px photo); mimalloc returns them.
#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod app;
mod gpu;
mod archive;
mod backup;
mod bindings;
mod chrome;
mod config;
mod decode;
mod delta;
mod dialog;
#[cfg(windows)]
mod dwrite;
mod events;
mod filters;
mod heic;
mod icon;
mod install;
mod icons;
mod ipc;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(lottie)]
mod lottie;
mod master;
mod picker;
#[cfg(windows)]
mod popup_win;
mod psd_fast;
mod rename;
mod render;
mod res2d;
mod reveal;
mod settings;
mod source;
#[cfg(windows)]
mod occl;
#[cfg(windows)]
mod stackdump;
mod text;
mod thumbcache;
mod ui;
mod update;
mod webp_fast;

use std::{
    io::Write,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};
use winit::event_loop::EventLoop;

pub static T0: OnceLock<Instant> = OnceLock::new();
static TRACE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();

/// Appends "<ms since start> <msg>" to the file named by ARKIMAGE_TRACE, if set.
pub fn trace(msg: &str) {
    let Some(Some(f)) = TRACE.get() else { return };
    let ms = T0.get().map(|t| t.elapsed().as_secs_f64() * 1000.0).unwrap_or(0.0);
    if let Ok(mut f) = f.lock() {
        let _ = writeln!(f, "{ms:8.1} {msg}");
    }
}

fn main() {
    T0.get_or_init(Instant::now);
    #[cfg(windows)]
    popup_win::dark_menus();
    #[cfg(windows)]
    if std::env::var_os("ARKIMAGE_TRACE").is_some() {
        stackdump::start();
    }
    TRACE.get_or_init(|| {
        std::env::var_os("ARKIMAGE_TRACE").and_then(|p| {
            std::fs::OpenOptions::new().create(true).append(true).open(p).ok().map(Mutex::new)
        })
    });
    // Release builds have no console, so a panic would vanish: write it to crash.log
    // (next to the config, newest last) and to the trace.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("{info}\n{}", std::backtrace::Backtrace::force_capture());
        trace(&format!("PANIC {info}"));
        events::log(&format!("panic: {}", info.to_string().replace('\n', " ")));
        let p = config::Config::dir().join("crash.log");
        let _ = std::fs::create_dir_all(config::Config::dir());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = writeln!(f, "--- {secs} (unix) ---\n{msg}");
        }
        default_hook(info);
    }));
    // --make-patch <old exe> <new exe> <patch>: the publish script's delta step
    {
        let a: Vec<String> = std::env::args().skip(1).collect();
        if a.first().map(String::as_str) == Some("--make-patch") && a.len() >= 4 {
            let r = match (std::fs::read(&a[1]), std::fs::read(&a[2])) {
                (Ok(o), Ok(n)) => delta::make(&o, &n).and_then(|p| std::fs::write(&a[3], &p).map(|_| p.len()).map_err(|e| e.to_string())),
                _ => Err("cannot read the exes".into()),
            };
            match r {
                Ok(n) => {
                    println!("patch {n} bytes");
                    std::process::exit(0)
                }
                Err(e) => {
                    eprintln!("make-patch: {e}");
                    std::process::exit(1)
                }
            }
        }
    }
    let mut arg = std::env::args_os().nth(1).map(PathBuf::from);
    // Explorer's Open Selected with ArkImage starts one process per file
    if arg.as_deref() == Some(std::path::Path::new("--selected")) {
        arg = std::env::args_os().nth(2).map(PathBuf::from);
        ipc::SELECTED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // Command-line install and uninstall (Apps & features runs `--uninstall`).
    match arg.as_deref().and_then(|a| a.to_str()) {
        // the Explorer select, in its own short-lived process (see reveal::select_in_folder)
        #[cfg(windows)]
        Some(reveal::HELPER_FLAG) => reveal::helper_main(),
        Some("--install") => {
            let r = install::install();
            trace(&format!("install: {r:?}"));
            std::process::exit(if r.is_ok() { 0 } else { 1 });
        }
        Some("--uninstall") => {
            let quiet = std::env::args().any(|a| a == "--quiet");
            let go = quiet
                || dialog::ask(
                    None,
                    "Uninstall ArkImage",
                    "Remove ArkImage, its shortcuts and its file type entries?\n\nYour settings stay in %APPDATA%\\ArkImage.",
                    dialog::Kind::Warn,
                );
            if go {
                let r = install::uninstall();
                trace(&format!("uninstall: {r:?}"));
                if !quiet {
                    let msg = match &r {
                        Ok(()) => "ArkImage is uninstalled.".to_string(),
                        Err(e) => e.clone(),
                    };
                    dialog::tell(None, "ArkImage", &msg, if r.is_ok() { dialog::Kind::Info } else { dialog::Kind::Error });
                }
            }
            return;
        }
        _ => {}
    }
    // A finished update leaves the previous exe as <name>.exe.old: remove it.
    update::cleanup();
    install::ensure_open_selected();
    // macOS: started from a disk image or a download folder, offer to move to Applications
    #[cfg(target_os = "macos")]
    if arg.as_deref().is_none_or(|a| !a.to_string_lossy().starts_with("--")) && mac::offer_move_to_applications(arg.as_deref()) {
        return;
    }
    // Run as the backup master; on a crash of the master, become the master.
    let mut takeover = None;
    // `--resume <pid>`: restarted after an update; wait for the old process, then
    // reopen its windows from the session file.
    if arg.as_deref() == Some(std::path::Path::new("--resume")) {
        if let Some(pid) = std::env::args().nth(2).and_then(|s| s.parse().ok()) {
            update::wait_for_exit(pid);
        }
        update::cleanup();
        let session = backup::load_session();
        if !session.is_empty() {
            takeover = Some(backup::Takeover { crashes: 0, session });
        }
        arg = None;
        events::log("resumed after update");
    }
    if arg.as_deref() == Some(std::path::Path::new("--backup")) {
        let n = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(0);
        match backup::run_backup(n) {
            Some(t) => takeover = Some(t),
            None => return,
        }
        arg = None;
        events::log("backup takes over as master");
    }
    // A master is already running: hand it the file and leave.
    if takeover.is_none() && ipc::forward(&arg) {
        trace("forwarded to master");
        return;
    }
    // Unix: the lock holder is the master and listens; every other launch hands over, and
    // waits for a master that is still starting (up to 15 s, then runs on its own).
    #[cfg(unix)]
    let listener = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if let Some(lock) = ipc::claim_master() {
                // held until the process ends
                std::mem::forget(lock);
                break ipc::listen();
            }
            if ipc::forward(&arg) {
                trace("forwarded to master");
                return;
            }
            if std::time::Instant::now() > deadline {
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    // Become the master. If another launch claimed the socket first, hand over to it.
    #[cfg(not(unix))]
    let listener = loop {
        if let Some(l) = ipc::listen() {
            break Some(l);
        }
        if ipc::forward(&arg) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        if let Some(l) = ipc::listen() {
            break Some(l);
        }
        break None; // run on our own rather than not at all
    };
    let event_loop = EventLoop::<app::UserEvent>::with_user_event()
        .build()
        .expect("create event loop");
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    mac::hook_open_files(proxy.clone());
    if let Some(l) = listener {
        ipc::serve(l, proxy.clone());
    }
    events::log(&format!("master starts, version {}{}", env!("CARGO_PKG_VERSION"), if takeover.is_some() { ", reopening the session" } else { "" }));
    let mut master = master::Master::new(proxy, arg, takeover);
    event_loop.run_app(&mut master).expect("run event loop");
}
