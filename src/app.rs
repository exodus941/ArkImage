//! Window, input, navigation and drawing.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use image::RgbaImage;
use winit::{
    dpi::LogicalSize,
    event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoopProxy},
    keyboard::{Key, KeyCode, ModifiersState, PhysicalKey},
    window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowId, WindowLevel},
};

use crate::chrome;
use crate::settings;
use crate::picker;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    config::Config,
    decode::{self, Decoded},
    render::{self, Canvas},
    source::{self, Entry, Playlist},
    text::Text,
};

/// Copy `old` (a full-canvas frame) into the canvas shifted `dx` px sideways; rows only,
/// one memcpy each, so a full 3440x1440 frame moves without per-pixel work.
fn shift_rows(c: &mut Canvas, old: &[u32], dx: i64) {
    let w = c.w as i64;
    if old.len() != c.buf.len() || dx.abs() >= w {
        return;
    }
    let n = (w - dx.abs()) as usize;
    let (src, dst) = if dx >= 0 { (0usize, dx as usize) } else { ((-dx) as usize, 0usize) };
    for y in 0..c.h {
        let row = y * c.w;
        c.buf[row + dst..row + dst + n].copy_from_slice(&old[row + src..row + src + n]);
    }
}

/// A slide between images: the last settled frame moves out while the new image moves in,
/// purely sideways. `start` is set when the new image is first ready to draw.
struct Slide {
    old: Vec<u32>,
    w: usize,
    h: usize,
    /// +1: the new image enters from the right (forward); -1: from the left.
    dir: i32,
    start: Option<Instant>,
    /// The old image's rows: the motion blur changes only those and the new image's.
    oy0: usize,
    oy1: usize,
    /// When the newest page took the incoming place of this running slide: its motion blur
    /// counts from then (else a fast scroll blurred only the first page).
    entered: Option<Instant>,
}



pub enum MenuEntry {
    Item(String, String, &'static str, bool),
    Check(String, String, &'static str, bool),
    Sep,
    Sub(String, Vec<MenuEntry>),
}

/// Fade a window to `to` (0-1) over `secs`: a layered window, its alpha stepped every
/// 16 ms on a thread. A newer fade stops an older one. At 1 the layered style goes,
/// so the window draws as before.
#[cfg(windows)]
fn fade_window(w: &Window, to: f32, secs: f32) {
    use std::sync::atomic::{AtomicU32, Ordering};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    static GEN: AtomicU32 = AtomicU32::new(0);
    #[link(name = "user32")]
    extern "system" {
        fn GetWindowLongPtrW(h: isize, i: i32) -> isize;
        fn SetWindowLongPtrW(h: isize, i: i32, v: isize) -> isize;
        fn SetLayeredWindowAttributes(h: isize, key: u32, alpha: u8, flags: u32) -> i32;
        fn GetLayeredWindowAttributes(h: isize, key: *mut u32, alpha: *mut u8, flags: *mut u32) -> i32;
    }
    const WS_EX_LAYERED: isize = 0x0008_0000;
    const LWA_ALPHA: u32 = 2;
    let Ok(h) = w.window_handle() else { return };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return };
    let hwnd = h.hwnd.get();
    let g = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || unsafe {
        let ex = GetWindowLongPtrW(hwnd, -20);
        let mut from = 1.0f32;
        if ex & WS_EX_LAYERED != 0 {
            let (mut k, mut a, mut f) = (0u32, 255u8, 0u32);
            if GetLayeredWindowAttributes(hwnd, &mut k, &mut a, &mut f) != 0 && f & LWA_ALPHA != 0 {
                from = a as f32 / 255.0;
            }
        } else {
            SetWindowLongPtrW(hwnd, -20, ex | WS_EX_LAYERED);
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        }
        let t0 = std::time::Instant::now();
        loop {
            if GEN.load(Ordering::SeqCst) != g {
                return;
            }
            let k = (t0.elapsed().as_secs_f32() / secs.max(0.001)).min(1.0);
            let a = from + (to - from) * k;
            SetLayeredWindowAttributes(hwnd, 0, (a * 255.0).round() as u8, LWA_ALPHA);
            if k >= 1.0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        if to >= 1.0 && GEN.load(Ordering::SeqCst) == g {
            let ex = GetWindowLongPtrW(hwnd, -20);
            SetWindowLongPtrW(hwnd, -20, ex & !WS_EX_LAYERED);
        }
    });
}

/// True when the point (physical px) lies on another monitor than the window in front.
#[cfg(windows)]
fn other_monitor_than_foreground(x: i32, y: i32) -> bool {
    #[repr(C)]
    struct Pt {
        x: i32,
        y: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetForegroundWindow() -> isize;
        fn MonitorFromWindow(h: isize, f: u32) -> isize;
        fn MonitorFromPoint(p: Pt, f: u32) -> isize;
    }
    // MONITOR_DEFAULTTONEAREST
    unsafe {
        let fg = GetForegroundWindow();
        fg != 0 && MonitorFromWindow(fg, 2) != MonitorFromPoint(Pt { x, y }, 2)
    }
}

/// End what an input method is composing in the window and close its list, taking none of
/// it: turning the method off alone can hand the text over a second time.
#[cfg(windows)]
fn cancel_composing(w: &Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "imm32")]
    extern "system" {
        fn ImmGetContext(h: isize) -> isize;
        fn ImmNotifyIME(c: isize, action: u32, index: u32, value: u32) -> i32;
        fn ImmReleaseContext(h: isize, c: isize) -> i32;
    }
    let Ok(h) = w.window_handle() else { return };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return };
    let h = h.hwnd.get();
    unsafe {
        let c = ImmGetContext(h);
        if c != 0 {
            // NI_COMPOSITIONSTR, CPS_CANCEL; NI_CLOSECANDIDATE
            ImmNotifyIME(c, 0x15, 4, 0);
            ImmNotifyIME(c, 0x11, 0, 0);
            ImmReleaseContext(h, c);
        }
    }
}

/// Hide a shown window from the screen without hiding it from the system (DWM cloak),
/// so it can paint its first frame unseen.
#[cfg(windows)]
fn cloak(w: &Window, on: bool) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(h: isize, attr: u32, val: *const std::ffi::c_void, size: u32) -> i32;
    }
    let Ok(h) = w.window_handle() else { return };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return };
    let v: i32 = on as i32;
    // DWMWA_CLOAK = 13
    unsafe { DwmSetWindowAttribute(h.hwnd.get(), 13, &v as *const i32 as _, 4) };
}

/// Puts the window above every other normal window without activating it. Why: a quiet
/// window (opened on another monitor) opened behind the browser or Explorer there; Windows
/// raises only an activated window. Topmost and back lifts it without taking the focus.
#[cfg(windows)]
fn raise_quietly(w: &Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, f: u32) -> i32;
    }
    let Ok(h) = w.window_handle() else { return };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return };
    // HWND_TOPMOST, then HWND_NOTOPMOST; SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE
    unsafe {
        SetWindowPos(h.hwnd.get(), -1, 0, 0, 0, 0, 0x13);
        SetWindowPos(h.hwnd.get(), -2, 0, 0, 0, 0, 0x13);
    }
}

/// Puts the window right behind `front`, without activating either.
#[cfg(windows)]
fn put_behind(w: &Window, front: &Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, f: u32) -> i32;
    }
    let (Ok(h), Ok(f)) = (w.window_handle(), front.window_handle()) else { return };
    let (RawWindowHandle::Win32(h), RawWindowHandle::Win32(f)) = (h.as_raw(), f.as_raw()) else { return };
    // SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE
    unsafe { SetWindowPos(h.hwnd.get(), f.hwnd.get(), 0, 0, 0, 0, 0x13) };
}

#[cfg(not(windows))]
fn put_behind(_w: &Window, _front: &Window) {}

/// macOS: the window's alpha, 0 while it paints its first frame unseen, then 1.
#[cfg(target_os = "macos")]
fn cloak(w: &Window, on: bool) {
    crate::mac::set_alpha(w, if on { 0.0 } else { 1.0 });
}

#[cfg(not(any(windows, target_os = "macos")))]
fn cloak(_w: &Window, _on: bool) {}

/// Dark native title bar (Windows 10 2004+: DWMWA_USE_IMMERSIVE_DARK_MODE = 20).
#[cfg(windows)]
fn dark_title_bar(w: &Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(h: isize, attr: u32, val: *const std::ffi::c_void, size: u32) -> i32;
    }
    let Ok(h) = w.window_handle() else { return };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return };
    let on: i32 = 1;
    unsafe { DwmSetWindowAttribute(h.hwnd.get(), 20, &on as *const i32 as _, 4) };
}

#[cfg(not(windows))]
fn dark_title_bar(w: &Window) {
    w.set_theme(Some(winit::window::Theme::Dark));
}

/// Mica backdrop (Windows 11 22H2+): DWMWA_SYSTEMBACKDROP_TYPE = 38, DWMSBT_MAINWINDOW = 2,
/// with the frame extended over the whole client area so it shows through pixels drawn
/// with alpha below 255. Returns false where the system has no Mica (the window then
/// keeps its solid fill).
#[cfg(windows)]
fn mica(w: &Window) -> bool {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[repr(C)]
    struct Margins(i32, i32, i32, i32);
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(h: isize, attr: u32, val: *const std::ffi::c_void, size: u32) -> i32;
        fn DwmExtendFrameIntoClientArea(h: isize, m: *const Margins) -> i32;
    }
    let Ok(h) = w.window_handle() else { return false };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return false };
    let hwnd = h.hwnd.get();
    let kind: i32 = 2;
    if unsafe { DwmSetWindowAttribute(hwnd, 38, &kind as *const i32 as _, 4) } < 0 {
        return false;
    }
    unsafe { DwmExtendFrameIntoClientArea(hwnd, &Margins(-1, -1, -1, -1)) >= 0 }
}

#[cfg(target_os = "macos")]
fn mica(w: &Window) -> bool {
    crate::mac::glass(w)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn mica(_w: &Window) -> bool {
    false
}

/// Windows 11's acrylic backdrop (DWMWA_SYSTEMBACKDROP_TYPE = 38, DWMSBT_TRANSIENTWINDOW
/// = 3) over the frame extended into the whole client area. The accent below lets the
/// sharp desktop through where a maximized window meets the screen edge: 4 px stripes
/// behind kept a contrast of 21 grey levels at the edge, fading to 2 over 80 px; this
/// backdrop measured 0. The extended frame draws the system caption buttons unless the
/// window drops WS_SYSMENU, so it does while the backdrop is on. False where the system
/// has no backdrop (Windows 10): the accent is used then.
#[cfg(windows)]
fn backdrop(hwnd: isize, on: bool) -> bool {
    #[repr(C)]
    struct Margins(i32, i32, i32, i32);
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(h: isize, attr: u32, val: *const std::ffi::c_void, size: u32) -> i32;
        fn DwmExtendFrameIntoClientArea(h: isize, m: *const Margins) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetWindowLongPtrW(h: isize, i: i32) -> isize;
        fn SetWindowLongPtrW(h: isize, i: i32, v: isize) -> isize;
        fn SendMessageW(h: isize, m: u32, w: usize, l: isize) -> isize;
    }
    const WM_NCACTIVATE: u32 = 0x86;
    const WS_SYSMENU: isize = 0x0008_0000;
    let kind: i32 = if on { 3 } else { 1 };
    if unsafe { DwmSetWindowAttribute(hwnd, 38, &kind as *const i32 as _, 4) } < 0 {
        return false;
    }
    if on {
        keep_active(hwnd);
    }
    unsafe {
        let s = GetWindowLongPtrW(hwnd, -16);
        SetWindowLongPtrW(hwnd, -16, if on { s & !WS_SYSMENU } else { s | WS_SYSMENU });
        let m = if on { Margins(-1, -1, -1, -1) } else { Margins(0, 0, 0, 0) };
        DwmExtendFrameIntoClientArea(hwnd, &m);
        // a window that opened without the focus never got this message: its backdrop was a
        // flat grey (67 over white and over black alike) until the user clicked it
        if on {
            SendMessageW(hwnd, WM_NCACTIVATE, 1, 0);
        }
    }
    true
}

/// The backdrop turns into a flat lighter grey when the window loses focus. DWM keys
/// that on the frame's active state, so WM_NCACTIVATE always passes "active" on. Our own
/// title bar draws focus itself; winit takes focus from WM_SETFOCUS and WM_KILLFOCUS.
#[cfg(windows)]
fn keep_active(hwnd: isize) {
    #[link(name = "comctl32")]
    extern "system" {
        fn SetWindowSubclass(h: isize, f: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize, id: usize, data: usize) -> i32;
        fn DefSubclassProc(h: isize, m: u32, w: usize, l: isize) -> isize;
    }
    unsafe extern "system" fn proc(h: isize, m: u32, w: usize, l: isize, _id: usize, _d: usize) -> isize {
        const WM_NCACTIVATE: u32 = 0x0086;
        if m == WM_NCACTIVATE {
            return unsafe { DefSubclassProc(h, m, 1, l) };
        }
        unsafe { DefSubclassProc(h, m, w, l) }
    }
    // the same id again only updates the existing subclass
    unsafe { SetWindowSubclass(hwnd, proc, 0x41524B, 0) };
}

/// Frosted glass behind a lone window: the acrylic blur-behind accent
/// (SetWindowCompositionAttribute, WCA_ACCENT_POLICY = 19, ACCENT_ENABLE_ACRYLICBLURBEHIND
/// = 4). Live content behind the window shows blurred through pixels drawn with alpha
/// below 255. The frame is not extended: that drew the system caption buttons on the
/// borderless window. `on` false sets ACCENT_DISABLED. Returns false if the call fails.
#[cfg(windows)]
fn acrylic(w: &Window, on: bool, bg: u32) -> bool {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[repr(C)]
    struct Accent {
        state: u32,
        flags: u32,
        /// AABBGGRR tint over the blur
        color: u32,
        anim: u32,
    }
    #[repr(C)]
    struct Data {
        attr: u32,
        data: *const Accent,
        size: usize,
    }
    // not in the import library: look it up in user32 at run time
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(n: *const u16) -> isize;
        fn GetProcAddress(m: isize, n: *const u8) -> usize;
    }
    let name: Vec<u16> = "user32.dll\0".encode_utf16().collect();
    let f = unsafe { GetProcAddress(GetModuleHandleW(name.as_ptr()), b"SetWindowCompositionAttribute\0".as_ptr()) };
    if f == 0 {
        return false;
    }
    let set: unsafe extern "system" fn(isize, *const Data) -> i32 = unsafe { std::mem::transmute(f) };
    let Ok(h) = w.window_handle() else { return false };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return false };
    if backdrop(h.hwnd.get(), on) {
        return on;
    }
    // flags 0: no system tint. Its tint darkened far past its alpha (a 33% grey tint
    // gave #1A310C over lime); the 33% grey is drawn in our own pixels instead.
    let _ = bg;
    // Windows 10 (this path; Windows 11 takes `backdrop` above) draws no blur at all when
    // the tint's alpha is 0: a Windows 10 user saw the desktop sharp behind the grey. A
    // black tint at alpha 1/255 (flags 2 applies it) keeps the blur and adds no visible tint.
    let acc = Accent { state: if on { 4 } else { 0 }, flags: 2, color: 0x0100_0000, anim: 0 };
    let d = Data { attr: 19, data: &acc, size: std::mem::size_of::<Accent>() };
    unsafe { set(h.hwnd.get(), &d) != 0 }
}

#[cfg(target_os = "macos")]
fn acrylic(w: &Window, on: bool, _bg: u32) -> bool {
    // on: true when the glass is now behind the window; off: always reports false (unloaded)
    crate::mac::window_glass(w, on) && on
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn acrylic(_w: &Window, _on: bool, _bg: u32) -> bool {
    false
}

/// The window glass shows through a GPU frame. Windows 11 22H2 and later: its backdrop is
/// drawn behind the whole window. Windows 10's blur has not been tested so, and keeps the
/// processor. Test hook: ARKIMAGE_GLASS_GPU=0 keeps the processor here too.
fn glass_on_gpu() -> bool {
    #[cfg(windows)]
    {
        static OK: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            #[repr(C)]
            struct Ver {
                size: u32,
                major: u32,
                minor: u32,
                build: u32,
                platform: u32,
                sp: [u16; 128],
            }
            #[link(name = "ntdll")]
            extern "system" {
                fn RtlGetVersion(v: *mut Ver) -> i32;
            }
            let mut v = Ver { size: std::mem::size_of::<Ver>() as u32, major: 0, minor: 0, build: 0, platform: 0, sp: [0; 128] };
            unsafe { RtlGetVersion(&mut v) };
            v.build >= 22621 && std::env::var("ARKIMAGE_GLASS_GPU").as_deref() != Ok("0")
        });
        *OK
    }
    #[cfg(not(windows))]
    true
}

/// Make the window's own surface fully clear. It holds the processor's last frame, and the
/// GPU's layer over it is see-through while the window glass shows.
#[cfg(windows)]
fn clear_under(win: &Arc<Window>, w: u32, h: u32) -> bool {
    let Ok(ctx) = softbuffer::Context::new(win.clone()) else { return false };
    let Ok(mut s) = softbuffer::Surface::new(&ctx, win.clone()) else { return false };
    let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else { return false };
    if s.resize(nw, nh).is_err() {
        return false;
    }
    let Ok(mut b) = s.buffer_mut() else { return false };
    b.fill(0);
    b.present().is_ok()
}

/// The background grey over the blur at this alpha: 33%, the user's value (black at 38%
/// read as too dark and grey).
const GLASS_OPACITY: u32 = 84;
const GLASS_FADE: Duration = Duration::from_millis(250);



/// Whether the window is maximized (zoomed). On macOS this asks AppKit directly: winit's
/// is_maximized() adds a title bar for a moment to a window without one (in full screen,
/// for instance), which moved the window and sent Moved events in a loop, 64 px up and down.
fn is_maximized(w: &Window) -> bool {
    #[cfg(target_os = "macos")]
    return crate::mac::is_zoomed(w);
    #[cfg(not(target_os = "macos"))]
    w.is_maximized()
}

pub(crate) fn menu_label(text: &str, key: &str) -> String {
    // Windows right-aligns text after a tab; macOS would print it literally.
    if cfg!(windows) && !key.is_empty() {
        format!("{text}\t{key}")
    } else {
        text.to_string()
    }
}

/// Hotkey text as the keyboard labels it: Cmd and Option on macOS, where `primary` reads Cmd.
pub(crate) fn key_names(keys: &str) -> String {
    if cfg!(target_os = "macos") { keys.replace("Ctrl+", "Cmd+").replace("Alt+", "Option+") } else { keys.to_string() }
}

fn build_menu(items: Vec<MenuEntry>) -> Vec<Box<dyn muda::IsMenuItem>> {
    items
        .into_iter()
        .map(|e| -> Box<dyn muda::IsMenuItem> {
            match e {
                MenuEntry::Item(id, t, k, en) => Box::new(muda::MenuItem::with_id(id, menu_label(&t, k), en, None)),
                MenuEntry::Check(id, t, k, on) => Box::new(muda::CheckMenuItem::with_id(id, menu_label(&t, k), true, on, None)),
                MenuEntry::Sep => Box::new(muda::PredefinedMenuItem::separator()),
                MenuEntry::Sub(t, v) => {
                    let s = muda::Submenu::new(t, true);
                    for b in build_menu(v) {
                        let _ = s.append(b.as_ref());
                    }
                    Box::new(s)
                }
            }
        })
        .collect()
}

pub enum UserEvent {
    /// A file from Explorer's Open Selected with ArkImage; the master opens the batch.
    Selected(PathBuf),
    Loaded(Entry, Result<Arc<Decoded>, String>),
    Skipped(Entry),
    Font(Option<Text>),
    /// Folder listing for a file opened alone: (the file, the full list).
    Listed(Entry, Result<Playlist, String>),
    /// A finished thumbnail for the Select Image grid (None: could not decode).
    Thumb(Entry, Option<Arc<RgbaImage>>),
    /// Another launch asked the running master to open a window (with this file, if any).
    Open(Option<PathBuf>),
    /// macOS: "Make Default" finished; the message to show.
    MadeDefault(String),
    /// An update check finished; true when the user asked for it (Settings).
    Update(crate::update::Outcome, bool),
    /// The folder poll replaced the list of at least one open folder.
    Polled,
    /// A delete on another thread failed; the message to show.
    DeleteFailed(String),
}

/// Two-finger swipe: logical px of sideways travel for one image, the quiet time that ends
/// a gesture, px per line for wheels that report lines, and the sign that makes a drag to
/// the right mean "next" (flip it if a platform reports the other way).
const SWIPE_PX: f64 = 64.0;
const SWIPE_GAP: Duration = Duration::from_millis(300);
/// The full-quality redraw follows the last pinch event after this long.
const PINCH_SETTLE: Duration = Duration::from_millis(150);
/// A stored image with no paint after this long gets its repaint asked for again.
const REPAINT_RETRY: Duration = Duration::from_millis(250);
/// Steps closer together than this make a fast run (see App::nav_at).
const FAST_NAV: Duration = Duration::from_millis(400);
/// The longest a new window stays cloaked waiting for its image (a slow decode then shows
/// the window without it).
const REVEAL_WAIT: Duration = Duration::from_millis(1500);
const SWIPE_LINE_PX: f64 = 40.0;
const SWIPE_SIGN: f64 = 1.0;

/// Chrome fade in/out duration.
const FADE_SECS: f32 = 0.25;
/// How often a window checks that its file was not deleted outside the app.
/// A zoom box counts once the button was held this long. A click while the pointer still
/// moved, on the way from one window to another, drew a box of a few px: 180% to 2000%.
const ZOOM_HOLD: Duration = Duration::from_millis(200);

/// The left button is up, by the newest mouse message (Windows; elsewhere not known).
fn left_is_up() -> bool {
    #[cfg(windows)]
    {
        // MK_LBUTTON
        winit::platform::windows::MOUSE_KEYS.load(Ordering::Relaxed) & 1 == 0
    }
    #[cfg(not(windows))]
    false
}

/// This cursor position came with a button press: the pointer itself did not move.
fn moved_by_press() -> bool {
    #[cfg(windows)]
    {
        use winit::platform::windows::{MOUSE_FROM_BUTTON, MOUSE_KEYS};
        MOUSE_KEYS.load(Ordering::Relaxed) & MOUSE_FROM_BUTTON != 0
    }
    #[cfg(not(windows))]
    false
}

const GONE_EVERY: Duration = Duration::from_millis(2500);

/// The next tick of a clock shared by every window, `every` apart. Periodic checks wait for
/// it, so all windows wake together: each on its own timer, 100 windows woke the loop about
/// 200 times a second at idle, and each wake ran every window's timers.
/// Whether another window covers `w` now (macOS: mac::is_occluded; Windows: occl).
#[cfg(target_os = "macos")]
fn covered_now(w: &Arc<Window>) -> bool {
    crate::mac::is_occluded(w)
}

#[cfg(windows)]
fn covered_now(w: &Arc<Window>) -> bool {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(h) = w.window_handle() else { return false };
    let RawWindowHandle::Win32(h) = h.as_raw() else { return false };
    crate::occl::is_covered(h.hwnd.get())
}

fn shared_tick(now: Instant, every: Duration) -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let e = *EPOCH.get_or_init(Instant::now);
    let p = every.as_nanos().max(1);
    let n = now.saturating_duration_since(e).as_nanos() / p + 1;
    e + Duration::from_nanos((n * p) as u64)
}

/// Zoom In/Out stops, as Honeyview 5.53 measured (drawn width of a test square):
/// 5%, then 10-300% by 10, 320-500% by 20, 550-2000% by 50.
static ZOOM_STEPS: std::sync::LazyLock<Vec<f64>> = std::sync::LazyLock::new(|| {
    let mut v = vec![5];
    v.extend((10..=300).step_by(10));
    v.extend((320..=500).step_by(20));
    v.extend((550..=2000).step_by(50));
    v.into_iter().map(|p| p as f64 / 100.0).collect()
});

/// Hotkey help: (keys, action).
const HELP: &[(&str, &str)] = &[
    ("Right  Left  PgDn  PgUp  Space  Bksp", "Next / previous image"),
    ("Home  End", "First / last image"),
    ("Ctrl+PgDn  Ctrl+PgUp", "10 images forward / back"),
    ("Ctrl+Alt+PgDn  Ctrl+Alt+PgUp", "Random image"),
    ("]  [", "Next / previous folder or archive"),
    ("0  9  8", "Original size / fit window / fit width"),
    ("Z", "Stretch small images"),
    ("+  -  *", "Zoom in / out / 100%"),
    ("Ctrl++  Ctrl+-", "Zoom 1%"),
    ("Ctrl+K", "Fix zoom"),
    ("Alt+Arrows", "Rotate CW / CCW / 180 / reset"),
    ("Ctrl+Shift+F  Ctrl+Shift+M", "Flip vertical / mirror"),
    ("Ctrl+I  Ctrl+G", "Negative / gamma"),
    ("Tab  Shift+Tab", "Info / file name"),
    ("Ctrl+Shift+C", "Copy info"),
    ("Ctrl+O  F  F4", "Open file / open folder / close"),
    ("Ctrl+Enter", "Show in folder"),
    ("F2  R  Del", "Rename / delete"),
    ("\\  Shift+\\  Ctrl+\\", "Copy to photo folder 1 / 2, move to 1"),
    ("Ctrl+C  Ctrl+E", "Copy image / open in editor"),
    ("Alt+Enter  F11  Middle click", "Full screen"),
    ("Ctrl+Shift+A", "Always on top"),
    ("F5  Shift+F5", "Settings / reload settings file"),
    ("`  ~", "Lock title bar / lock control bar"),
    ("F1  X  Esc", "This help / exit"),
];

/// Filters apply up to this zoom, or past it while the whole image still fits the screen
/// the window is on (App::filter_zoom_ok); past both the view is sampled raw. Filtering
/// the on-screen part past 4x made panning sluggish (it is made again on every pan
/// step), so the user set the limit at 500%, and later let a screen-sized image past it.
const FILTER_MAX_Z: f64 = 5.0;

/// The on-screen part of an enlarged image, for filtering in screen space: source px
/// (shown orientation, whole px, 8 px of margin for the kernels) and where its resized
/// copy lands (target px). None when the whole result fits 40 MP.
#[derive(Clone, Copy)]
struct ViewCrop {
    sx0: f64,
    sy0: f64,
    sx1: f64,
    sy1: f64,
    x: i64,
    y: i64,
    w: u32,
    h: u32,
}

fn view_crop(l: &Layout, cw: f64, ch: f64) -> Option<ViewCrop> {
    if l.sw * l.sh <= 40e6 {
        return None;
    }
    let (bw, bh) = ((l.sw / l.z).round(), (l.sh / l.z).round());
    const M: f64 = 8.0;
    let sx0 = ((-l.ox).max(0.0) / l.z).floor() - M;
    let sy0 = ((-l.oy).max(0.0) / l.z).floor() - M;
    let sx1 = ((cw - l.ox) / l.z).ceil() + M;
    let sy1 = ((ch - l.oy) / l.z).ceil() + M;
    let (sx0, sy0, sx1, sy1) = (sx0.max(0.0), sy0.max(0.0), sx1.min(bw), sy1.min(bh));
    if sx1 <= sx0 || sy1 <= sy0 {
        return None;
    }
    let x = (l.ox + sx0 * l.z).round() as i64;
    let y = (l.oy + sy0 * l.z).round() as i64;
    let w = ((l.ox + sx1 * l.z).round() as i64 - x).max(1) as u32;
    let h = ((l.oy + sy1 * l.z).round() as i64 - y).max(1) as u32;
    Some(ViewCrop { sx0, sy0, sx1, sy1, x, y, w, h })
}

#[derive(Clone, Copy)]
struct Layout {
    z: f64,
    ox: f64,
    oy: f64,
    sw: f64,
    sh: f64,
    ww: f64,
    wh: f64,
}

#[derive(Default)]
struct View {
    rotation: u8,
    flip_h: bool,
    flip_v: bool,
    negative: bool,
    gamma: bool,
    user_zoom: Option<f64>,
    zoom_fixed: bool,
    pan_x: f64,
    pan_y: f64,
    pan_reset: bool,
    /// Another image was asked for: the view starts anew when it takes the screen.
    fresh: bool,
}

type ScaledKey = (u64, u32, u32, u64);

/// Where a new window goes.
pub enum Place {
    /// The geometry saved at the last close (first window of a launch).
    Saved,
    /// 32 px down and right of this position (another window is open).
    Cascade(i32, i32),
    /// Exactly as recorded before a crash.
    Exact(crate::backup::WinState),
}

/// State every window shares, owned by the master: one decoded-image cache, one set of
/// decode and thumbnail threads, one font. In-flight and wanted sets cover all windows,
/// so two windows on the same folder never decode or hold the same image twice.
#[derive(Clone)]
pub struct Shared {
    pub proxy: EventLoopProxy<UserEvent>,
    pub job_tx: Arc<Jobs>,
    /// Images each window wants, by window id; a queued decode no window wants is skipped.
    pub wanted: Arc<Mutex<HashMap<u64, HashSet<Entry>>>>,
    pub exif_flag: Arc<AtomicBool>,
    pub thumb_jobs: Arc<picker::Jobs>,
    pub cache: Rc<RefCell<HashMap<Entry, Arc<Decoded>>>>,
    pub failed: Rc<RefCell<HashMap<Entry, String>>>,
    pub inflight: Rc<RefCell<HashSet<Entry>>>,
    pub text: Rc<RefCell<Option<Text>>>,
}

impl Shared {
    pub fn new(proxy: EventLoopProxy<UserEvent>, cfg: &Config) -> Self {
        // the first image decodes before any window has a GPU surface: upload from the
        // start when the setting is on (a GPU that then fails turns this off again)
        // Windows: off until a window takes the GPU. Windows start on the processor; an image
        // that went to the GPU showed there as its 512 px thumbnail.
        let gpu_on = cfg.gpu && std::env::var("ARKIMAGE_GPU").as_deref() != Ok("0") && !cfg!(windows);
        if cfg.gpu && glass_on_gpu() && std::env::var("ARKIMAGE_GPU").as_deref() != Ok("0") && cfg!(windows) {
            crate::gpu::start();
        }
        crate::gpu::DECODE_TO_GPU.store(gpu_on, Ordering::Relaxed);
        let wanted = Arc::new(Mutex::new(HashMap::new()));
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 3);
        let exif_flag = Arc::new(AtomicBool::new(cfg.exif_rotate));
        let job_tx = spawn_workers(workers, proxy.clone(), wanted.clone(), exif_flag.clone());
        let thumb_jobs = picker::spawn_workers(2, proxy.clone(), exif_flag.clone(), cfg.thumb_cache_mb > 0);
        if cfg.thumb_cache_mb > 0 {
            let cap = cfg.thumb_cache_mb;
            std::thread::spawn(move || crate::thumbcache::trim(cap));
        }
        // Font parsing takes ~20 ms; keep it off the path to the first image.
        let fp = proxy.clone();
        std::thread::spawn(move || {
            let t = Text::load();
            crate::trace("font loaded");
            let _ = fp.send_event(UserEvent::Font(t));
        });
        Self {
            proxy,
            job_tx,
            wanted,
            exif_flag,
            thumb_jobs,
            cache: Rc::new(RefCell::new(HashMap::new())),
            failed: Rc::new(RefCell::new(HashMap::new())),
            inflight: Rc::new(RefCell::new(HashSet::new())),
            text: Rc::new(RefCell::new(None)),
        }
    }

    /// Queue a decode unless it is cached, failed or already queued.
    pub fn request(&self, e: Entry) {
        if self.cache.borrow().contains_key(&e) || self.inflight.borrow().contains(&e) || self.failed.borrow().contains_key(&e) {
            return;
        }
        self.inflight.borrow_mut().insert(e.clone());
        let _ = self.job_tx.send(e, false);
    }

    pub fn is_wanted(&self, e: &Entry) -> bool {
        self.wanted.lock().unwrap().values().any(|s| s.contains(e))
    }
}

pub struct App {
    /// Window number inside the master; keys this window's wanted set.
    pub id: u64,
    /// Set when the window closes; the master then drops it.
    pub closed: bool,
    /// Set by the menu; the master selects every open image in this folder.
    pub reveal_all: bool,
    /// Set by the menu; the master closes every window that shows a file another
    /// window already shows.
    pub close_dups: bool,
    /// Set when the focused window set its look-ahead; the master evicts what nobody wants.
    pub focus_moved: bool,
    /// This window looks ahead: it took focus last (see neighbours_wanted).
    look_ahead: bool,
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    _context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    /// The GPU image layer; None draws everything on the processor (no GPU, the setting
    /// off, or the GPU lost).
    gpu: Option<crate::gpu::GpuWin>,
    /// The interface frame the GPU path draws into (kept between frames).
    gpu_buf: Vec<u32>,
    /// Something other than an animation frame asked for a redraw: the whole interface is
    /// drawn again. False: only the frame advanced, and the animation row is redrawn alone
    /// when `anim_band` allows it.
    ui_dirty: bool,
    /// The animation row's rows (y0..y1), checked after the last full draw to come out the
    /// same when drawn on its own (no card, toast or fade over it); (0, 0) when no row is
    /// on screen; None otherwise.
    anim_band: Option<(usize, usize)>,
    /// The GPU setting this window last acted on (a change switches the path).
    gpu_cfg: bool,
    /// macOS reports the window covered (or minimized): nothing of it is on screen.
    occluded: bool,
    /// Windows: covered, with its swap chain dropped and the window cloaked; it shows
    /// again after its first new frame, so no unpainted (white) frame shows.
    park_cloaked: bool,
    /// When a cloaked window was last uncovered: past 250 ms it is shown without its frame.
    uncovered_at: Option<Instant>,
    /// Opened on another monitor than the one in use: shown without taking the focus.
    opens_quietly: bool,
    /// Opened from Select Image: this window shows behind that one.
    pub behind: Option<Arc<Window>>,
    /// Select Image: images the master is to open in new windows behind this one.
    pub open_behind: Vec<Entry>,
    /// The windows opened so since Select Image opened, by id, newest last.
    pub opened_behind: Vec<u64>,
    /// Select Image closed: the master switches to the newest of them.
    pub picker_left: bool,
    /// GPU path: this window gave its full texture back (covered, or past the budget) and
    /// shows its screen-sized copy, or the thumbnail; it decodes again when used.
    stripped: bool,
    /// When the covered check last ran (macOS polls it).
    occ_checked: Instant,
    /// This frame's image placement for the GPU: (ox, oy, z, smooth), slide shift of the
    /// old layer, and whether the frame is a settled one.
    gpu_img: Option<(f64, f64, f64, bool)>,
    gpu_hq: Option<crate::gpu::Hq>,
    gpu_slide: Option<f64>,
    /// The decoded image the GPU base is (its address), so a transform does not re-upload.
    gpu_src: u64,
    /// The decoder's shared texture of the base (the base itself is then a thumbnail).
    base_tex: Option<Arc<crate::gpu::Tex>>,
    gpu_settle: bool,
    /// This frame's slide motion blur (half-length of the smear, px).
    gpu_motion: f32,
    pub cfg: Config,
    pending_open: Option<PathBuf>,
    playlist: Option<Playlist>,
    /// macOS: whether the traffic-light buttons are shown (None: not set yet).
    #[cfg(target_os = "macos")]
    lights_on: Option<bool>,
    pos_map: Arc<source::PosMap>,
    cache: Rc<RefCell<HashMap<Entry, Arc<Decoded>>>>,
    failed: Rc<RefCell<HashMap<Entry, String>>>,
    inflight: Rc<RefCell<HashSet<Entry>>>,
    wanted: Arc<Mutex<HashMap<u64, HashSet<Entry>>>>,
    job_tx: Arc<Jobs>,
    current: Option<(Entry, Arc<Decoded>)>,
    frame_idx: usize,
    /// Two-finger swipe state: sideways travel so far, whether this gesture already stepped,
    /// and the time of its last event.
    swipe_acc: f64,
    swipe_done: bool,
    swipe_at: Option<Instant>,
    /// Animation playback speed, 0.25 to 4 in 0.25 steps (the speed pill); per window.
    anim_speed: f32,
    next_frame_at: Option<Instant>,
    view: View,
    base: Option<Arc<RgbaImage>>,
    base_gen: u64,
    scaled: Option<(ScaledKey, RgbaImage)>,
    scaled_hq: bool,
    layout: Option<Layout>,
    text: Rc<RefCell<Option<Text>>>,
    toast: Option<(String, Instant)>,
    show_info: bool,
    show_name: bool,
    show_help: bool,
    /// When the hotkeys card was last shown or hidden, for its 250 ms fade.
    help_at: Instant,
    /// When the "Drop an image" card appeared, for its fade-in.
    empty_at: Option<Instant>,
    mods: ModifiersState,
    cursor: (f64, f64),
    drag: Option<((f64, f64), (f64, f64), bool)>,
    /// The left button went down while the cursor was outside the window as far as the app
    /// knew: `drag` starts at a stale point, and the first move puts it where the cursor is.
    drag_stale: bool,
    /// When the left drag began: a zoom box counts from ZOOM_HOLD on.
    drag_at: Instant,
    /// The left drag draws a zoom rectangle instead of panning (ACDSee style): always
    /// with the right button held, and without it when the image fits the window.
    drag_rect: bool,
    /// Zoom rectangle being drawn: start and current corner, window px.
    zoom_rect: Option<((f64, f64), (f64, f64))>,
    /// Right button down, and whether a zoom rectangle was drawn while it was down
    /// (then its release opens no menu).
    right_down: bool,
    right_used: bool,
    /// A modal card over the image (install question and its outcome), its button
    /// rectangles from the last frame, and the hovered button.
    modal: Option<crate::install::Card>,
    /// The Rename card's text field, and the file it renames.
    rename: Option<(crate::rename::Field, PathBuf)>,
    /// The file on screen, so it is known again under another name.
    seen: Option<crate::rename::Seen>,
    /// The file when the Rename card opened: it may be renamed elsewhere before the user is done.
    rename_seen: Option<crate::rename::Seen>,
    /// A card that came while the Rename card was open; it shows after it.
    held_card: Option<crate::install::Card>,
    /// The key that opened or closed the Rename card: its repeats do nothing until it is let go.
    card_key: Option<PhysicalKey>,
    /// Where the input method was last told the caret is (x, y, height).
    ime_at: (f32, f32, f32),
    /// The Rename field's caret showed at the last blink.
    caret_drawn: bool,
    modal_hits: Vec<(f32, f32, f32, f32)>,
    modal_hover: Option<usize>,
    /// When the modal card appeared, for its 250 ms fade-in.
    modal_at: Option<Instant>,
    last_click: Option<(Instant, (f64, f64))>,
    wheel_acc: f64,
    /// Last pinch event: while set, the image is drawn by sampling only the visible pixels,
    /// and the high-quality resize runs PINCH_SETTLE after the last event (or when a macOS
    /// pinch ends). (Added 2026-11-16 by Claude on the Mac, for both; see the handoff.)
    pinch_at: Option<Instant>,
    /// Set when a new image is stored for display, cleared by the next finished paint. If no
    /// paint follows within REPAINT_RETRY, the idle loop asks again: a repaint request can be
    /// lost (Windows drops one made while that window paints; seen after a 100-window
    /// crash takeover, where windows stayed grey until the cursor entered).
    unpainted: Option<Instant>,
    /// A new window stays cloaked (shown to the compositor, not to the user) until a frame
    /// with its image is presented, or until this deadline. A shown window is white until it
    /// paints, and a crash takeover opened every window white at once.
    reveal_by: Option<Instant>,
    /// The image layer of the last settled frame (before the chrome), and what it showed.
    last_frame: Vec<u32>,
    last_key: Option<(u64, u64, u64, u64, usize, usize)>,
    slide: Option<Slide>,
    /// Direction of the step that caused the next go_to (wrap-around keeps it right).
    nav_hint: Option<i32>,
    /// The last step through the list (wheel, key, button). Within FAST_NAV of it, a
    /// fast run of steps shows the nearest decoded image on the way, as a slider drag
    /// does: a wheel spun fast stepped past images faster than they decoded, and the
    /// window held its last image until the run stopped, as if frozen.
    nav_at: Option<Instant>,
    /// The step before the last one came within FAST_NAV of it.
    nav_run: bool,
    /// The archive whose pages are reversed (right-to-left reading), if any.
    rtl_for: Option<PathBuf>,
    /// When the last slide frame was drawn; the next one is due 8 ms later.
    slide_drawn: Instant,
    /// Frosted glass: wanted (the only window), loaded (backdrop set), and the fade
    /// from `glass_from` (0 glass, 1 solid) toward the wanted state, started at `glass_at`.
    glass_on: bool,
    /// Reopen in full screen at this time (closed in full screen, or a crash restore).
    fs_restore_at: Option<Instant>,
    /// What the master asked for (one window open), before the full-screen exception.
    glass_want: bool,
    /// set_glass has run once: until then the window does not know whether it is alone,
    /// and stays on the processor (taking the GPU for one frame sent the first image there).
    glass_known: bool,
    glass_loaded: bool,
    /// The size at which the window's own surface was cleared under the GPU's layer.
    under: Option<(u32, u32)>,
    glass_from: f32,
    glass_at: Instant,
    fullscreen: bool,
    /// macOS: the window's full-screen flag as last seen (see render)
    fs_native: Option<bool>,
    on_top: bool,
    rng: u64,
    rand_hist: Vec<usize>,
    /// Last navigation direction (1 forward, -1 back), for preloading.
    dir: i8,
    last_title: String,
    hits: Vec<chrome::Hit>,
    hover: Option<&'static str>,
    cursor_in: bool,
    slider_drag: bool,
    /// The animation scrub bar is held: playback pauses on the frame under the cursor.
    anim_drag: bool,
    /// Next check that the file on screen still exists.
    gone_at: Instant,
    chrome_shown: (bool, bool),
    /// Opacity of the top and bottom chrome, 0..1, stepped toward the target each frame.
    fade: (f32, f32),
    fade_last: Instant,
    fade_active: bool,
    /// Last restored (not maximized, not full screen) outer position and inner size.
    geom: Option<(i32, i32, u32, u32)>,
    /// Whether the window was maximized, as last seen outside full screen.
    was_max: bool,
    /// Maximized when full screen was entered; restored on leaving it.
    fs_was_max: bool,
    settings: Option<settings::Dialog>,
    /// The choice box whose popup menu is open in the settings dialog.
    pending_choice: Option<settings::ChoiceF>,
    /// When a popup last closed, which control opened it, and whether the cursor moved since.
    popup_closed: Option<(Instant, String, bool)>,
    /// Open the next popup above its control, this many physical px wide; true: the main
    /// menu, left-aligned with the button (Windows: popup_win; macOS: mac::popup_over).
    popup_select: Option<(f64, bool)>,
    /// The next popup is a dropdown of this width (physical px): macOS opens it under the
    /// field, exactly as wide.
    below_w: Option<f64>,
    /// The next popup is a right-click menu: macOS places it at the pointer.
    at_pointer: bool,
    /// A preset's name before renaming started (Esc puts it back).
    rename_orig: Option<String>,
    /// Hover fade per chrome control (0-1), and when it was last stepped.
    hover_fx: Vec<(&'static str, f32)>,
    /// The empty card's action rows and the hotkeys card's close button, as drawn last.
    empty_hits: Vec<chrome::Hit>,
    help_hit: Option<chrome::Hit>,
    /// Tooltip fades of the bottom-bar buttons (see chrome::State::tip_fx).
    tip_fx: Vec<(&'static str, f32)>,
    hover_at: Instant,
    /// A number field's value before typing started (Esc puts it back).
    num_edit_orig: Option<i64>,
    /// The colour field's text is selected: the first key typed replaces it.
    num_fresh: bool,
    /// Dragging an H, S or B field sideways (as ArkVid): field, start x, start value,
    /// whether it has moved past the 3 px dead zone, and the Shift factor in force.
    hsb_drag: Option<(settings::NumF, f32, f32, bool, f32)>,
    /// Dragging a preset field's slider: the field and its track (x0, width), physical px.
    slide_drag: Option<(settings::NumF, f32, f32)>,
    /// Settings is faded out while the image is dragged.
    settings_faded: bool,
    /// Hold to compare: the preset shown while a compare button is held.
    ab_hold: Option<crate::filters::Preset>,
    /// The selected preset (index, copy) before its last kernel change, and before its
    /// last value change; a drag counts once, from press to release.
    ab_kernel: Option<(u8, crate::filters::Preset)>,
    ab_value: Option<(u8, crate::filters::Preset)>,
    /// The preset when typing into a number field began.
    num_edit_from: Option<crate::filters::Preset>,
    /// The preset when the slider drag began.
    slide_from: Option<crate::filters::Preset>,
    /// The last click on a preset row and when: a second click on a user preset renames it.
    preset_click: Option<(usize, Instant)>,
    /// The binding whose action menu is open: (keyboard slot?, index).
    pending_bind: Option<(bool, usize)>,
    /// Shared with the decode threads so the EXIF setting applies without a restart.
    exif_flag: Arc<AtomicBool>,
    picker: picker::Picker,
    thumb_jobs: Arc<picker::Jobs>,
}

/// The decoders' queue. Two lanes: the page a focused window turned to goes first, the
/// newest such page first; preloads and every other window's images follow in order.
/// One first-in-first-out queue made a turned page wait behind 60 windows' start-up
/// decodes and preloads.
pub struct Jobs {
    q: Mutex<(std::collections::VecDeque<Entry>, std::collections::VecDeque<Entry>)>,
    cv: std::sync::Condvar,
}

impl Jobs {
    /// Queue `e`. An urgent page replaces the urgent pages still waiting: they were
    /// passed over (after a jump on the scrub bar the decoders worked through pages
    /// already left: 33 of 137 turned pages drew). Returns the entries dropped, which
    /// the caller takes out of its in-flight set.
    pub fn send(&self, e: Entry, urgent: bool) -> Vec<Entry> {
        let mut g = self.q.lock().unwrap();
        let dropped = if urgent {
            let old: Vec<Entry> = g.0.drain(..).collect();
            g.0.push_back(e);
            old
        } else {
            g.1.push_back(e);
            Vec::new()
        };
        drop(g);
        self.cv.notify_one();
        dropped
    }

    fn take(&self) -> Entry {
        let mut g = self.q.lock().unwrap();
        loop {
            if let Some(e) = g.0.pop_back() {
                return e;
            }
            if let Some(e) = g.1.pop_front() {
                return e;
            }
            g = self.cv.wait(g).unwrap();
        }
    }
}

fn spawn_workers(
    n: usize,
    proxy: EventLoopProxy<UserEvent>,
    wanted: Arc<Mutex<HashMap<u64, HashSet<Entry>>>>,
    exif_rotate: Arc<AtomicBool>,
) -> Arc<Jobs> {
    let jobs = Arc::new(Jobs { q: Mutex::new(Default::default()), cv: std::sync::Condvar::new() });
    for _ in 0..n {
        let rx = jobs.clone();
        let proxy = proxy.clone();
        let wanted = wanted.clone();
        let exif_rotate = exif_rotate.clone();
        std::thread::spawn(move || loop {
            let e = rx.take();
            if !wanted.lock().unwrap().values().any(|s| s.contains(&e)) {
                if proxy.send_event(UserEvent::Skipped(e)).is_err() {
                    break;
                }
                continue;
            }
            let to_gpu = crate::gpu::DECODE_TO_GPU.load(Ordering::Relaxed);
            let res = decode::decode(&e, exif_rotate.load(Ordering::Relaxed), to_gpu).map(Arc::new);
            if proxy.send_event(UserEvent::Loaded(e, res)).is_err() {
                break;
            }
        });
    }
    jobs
}

fn fmt_size(b: u64) -> String {
    let b = b as f64;
    if b >= 1048576.0 {
        format!("{:.2} MB", b / 1048576.0)
    } else if b >= 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn fmt_time(t: SystemTime) -> String {
    let s = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let days = s.div_euclid(86400);
    let rem = s.rem_euclid(86400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, rem % 3600 / 60)
}

fn open_text_file(p: &Path) {
    #[cfg(windows)]
    let _ = Command::new("notepad").arg(p).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg("-t").arg(p).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(p).spawn();
}

impl App {
    /// A new window viewer on the shared state. `cfg` is the master's current config.
    pub fn new(sh: &Shared, id: u64, cfg: Config, arg: Option<PathBuf>) -> Self {
        let mut app = Self::build(sh, id, cfg, arg);
        // Start decoding before the window exists; window creation takes 30-45 ms.
        if let Some(p) = app.pending_open.take() {
            app.open_path(&p);
        }
        app
    }

    fn build(sh: &Shared, id: u64, cfg: Config, arg: Option<PathBuf>) -> Self {
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
        Self {
            id,
            closed: false,
            reveal_all: false,
            close_dups: false,
            focus_moved: false,
            look_ahead: false,
            proxy: sh.proxy.clone(),
            window: None,
            _context: None,
            surface: None,
            gpu: None,
            gpu_buf: Vec::new(),
            ui_dirty: true,
            anim_band: None,
            gpu_cfg: true,
            occluded: false,
            park_cloaked: false,
            uncovered_at: None,
            opens_quietly: false,
            behind: None,
            open_behind: Vec::new(),
            opened_behind: Vec::new(),
            picker_left: false,
            stripped: false,
            occ_checked: Instant::now(),
            gpu_img: None,
            gpu_hq: None,
            gpu_slide: None,
            gpu_src: 0,
            base_tex: None,
            gpu_settle: false,
            gpu_motion: 0.0,
            cfg,
            pending_open: arg,
            playlist: None,
            #[cfg(target_os = "macos")]
            lights_on: None,
            pos_map: Default::default(),
            cache: sh.cache.clone(),
            failed: sh.failed.clone(),
            inflight: sh.inflight.clone(),
            wanted: sh.wanted.clone(),
            job_tx: sh.job_tx.clone(),
            current: None,
            frame_idx: 0,
            swipe_acc: 0.0,
            swipe_done: false,
            swipe_at: None,
            anim_speed: 1.0,
            next_frame_at: None,
            view: View::default(),
            base: None,
            base_gen: 0,
            scaled: None,
            scaled_hq: true,
            layout: None,
            text: sh.text.clone(),
            toast: None,
            show_info: false,
            show_name: false,
            show_help: false,
            help_at: Instant::now() - Duration::from_secs(1),
            empty_at: None,
            mods: ModifiersState::empty(),
            cursor: (0.0, 0.0),
            drag: None,
            drag_rect: false,
            zoom_rect: None,
            right_down: false,
            right_used: false,
            modal: None,
            rename: None,
            seen: None,
            rename_seen: None,
            held_card: None,
            card_key: None,
            ime_at: (0.0, 0.0, 0.0),
            caret_drawn: true,
            modal_hits: Vec::new(),
            modal_hover: None,
            modal_at: None,
            last_click: None,
            wheel_acc: 0.0,
            pinch_at: None,
            unpainted: None,
            reveal_by: None,
            last_frame: Vec::new(),
            last_key: None,
            slide: None,
            nav_hint: None,
            nav_at: None,
            nav_run: false,
            rtl_for: None,
            slide_drawn: Instant::now(),
            glass_on: false,
            fs_restore_at: None,
            glass_known: false,
            glass_want: false,
            glass_loaded: false,
            under: None,
            glass_from: 1.0,
            glass_at: Instant::now(),
            fullscreen: false,
            fs_native: None,
            on_top: false,
            rng: seed,
            rand_hist: Vec::new(),
            dir: 1,
            last_title: String::new(),
            hits: Vec::new(),
            hover: None,
            cursor_in: false,
            drag_stale: false,
            drag_at: Instant::now(),
            slider_drag: false,
            anim_drag: false,
            gone_at: Instant::now() + GONE_EVERY,
            chrome_shown: (false, false),
            fade: (0.0, 0.0),
            fade_last: Instant::now(),
            fade_active: false,
            geom: None,
            was_max: false,
            fs_was_max: false,
            settings: None,
            pending_choice: None,
            popup_closed: None,
            popup_select: None,
            below_w: None,
            at_pointer: false,
            rename_orig: None,
            hover_fx: Vec::new(),
            empty_hits: Vec::new(),
            help_hit: None,
            tip_fx: Vec::new(),
            hover_at: Instant::now(),
            num_edit_orig: None,
            num_fresh: false,
            hsb_drag: None,
            slide_drag: None,
            settings_faded: false,
            ab_hold: None,
            ab_kernel: None,
            ab_value: None,
            num_edit_from: None,
            slide_from: None,
            preset_click: None,
            pending_bind: None,
            exif_flag: sh.exif_flag.clone(),
            picker: picker::Picker::default(),
            thumb_jobs: sh.thumb_jobs.clone(),
        }
    }

    // ---------- small helpers ----------

    fn primary(&self) -> bool {
        if cfg!(target_os = "macos") {
            self.mods.super_key()
        } else {
            self.mods.control_key()
        }
    }

    pub fn request_redraw(&mut self) {
        self.ui_dirty = true;
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn msg(&mut self, s: impl Into<String>) {
        self.toast = Some((s.into(), Instant::now() + Duration::from_millis(1600)));
        self.request_redraw();
    }

    fn invalidate(&mut self) {
        self.base = None;
        self.scaled = None;
        self.request_redraw();
    }

    pub fn cur_entry(&self) -> Option<Entry> {
        self.playlist.as_ref().and_then(|p| p.get(p.index).cloned())
    }

    fn displaying_current(&self) -> bool {
        match (&self.current, self.cur_entry()) {
            (Some((e, _)), Some(c)) => *e == c,
            _ => false,
        }
    }

    fn rand(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    // ---------- loading ----------

    /// True for a window showing no file (the one a Finder launch opens before its files arrive).
    pub fn is_blank(&self) -> bool {
        self.playlist.is_none() && self.current.is_none()
    }

    pub fn open_external(&mut self, p: &Path) {
        self.open_path(p);
        self.request_redraw();
    }

    fn open_path(&mut self, p: &Path) {
        // A single image: show it at once and list its folder on a thread.
        // Listing 46,000 files takes ~110 ms; the image should not wait for it.
        if p.is_file() && !source::is_archive(p) {
            if let Ok(abs) = std::path::absolute(p) {
                let dir = abs.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
                let first = Playlist { container: dir, entries: Arc::new(vec![Entry::File(abs.clone())]), rev: false, index: 0 };
                self.set_playlist(first);
                let (proxy, sort, desc) = (self.proxy.clone(), self.cfg.sort, self.cfg.sort_desc);
                std::thread::spawn(move || {
                    crate::trace("list start");
                    let r = source::open_fresh(&abs, sort, desc).map_err(|e| e.to_string());
                    crate::trace("listed");
                    let _ = proxy.send_event(UserEvent::Listed(Entry::File(abs), r));
                });
                return;
            }
        }
        crate::trace("list start");
        let r = source::open(p, self.cfg.sort, self.cfg.sort_desc);
        crate::trace(&format!("listed {}", r.as_ref().map(|pl| pl.entries.len()).unwrap_or(0)));
        match r {
            Ok(pl) if pl.entries.is_empty() => self.msg("There is no image in this folder or file."),
            Ok(pl) => self.set_playlist(pl),
            Err(e) => self.msg(format!("Failed to open the file: {e}")),
        }
    }

    /// How solid the background is now: 0 frosted glass, 1 the solid colour.
    /// The background's opacity over the window glass, as `glass_finish` draws it.
    fn glass_bg_alpha(&self) -> f32 {
        let o = GLASS_OPACITY as f32 / 255.0;
        o + (1.0 - o) * self.glass_solid()
    }

    fn glass_solid(&self) -> f32 {
        let to = if self.glass_on { 0.0 } else { 1.0 };
        let k = (self.glass_at.elapsed().as_secs_f32() / GLASS_FADE.as_secs_f32()).min(1.0);
        self.glass_from + (to - self.glass_from) * k
    }

    fn glass_fading(&self) -> bool {
        self.glass_at.elapsed() < GLASS_FADE + Duration::from_millis(20)
    }

    /// True until the window exists on screen.
    pub fn is_new(&self) -> bool {
        self.window.is_none()
    }

    /// The master calls this when the window count changes: glass while this is the only
    /// window. `instant` skips the fade (a window just opened).
    pub fn set_glass(&mut self, on: bool, instant: bool) {
        if !self.glass_known {
            self.glass_known = true;
            self.request_redraw();
        }
        self.glass_want = on;
        // macOS full screen has nothing behind the window to blur
        let on = on && !(cfg!(target_os = "macos") && self.fullscreen);
        if on == self.glass_on {
            return;
        }
        self.glass_from = if instant { if on { 0.0 } else { 1.0 } } else { self.glass_solid() };
        self.glass_on = on;
        self.glass_at = Instant::now();
        self.request_redraw();
    }

    /// Before a draw: load the backdrop when glass is wanted, unload it once the fade to
    /// solid has ended. Returns true while background pixels must be marked.
    fn glass_prepare(&mut self) -> bool {
        let Some(w) = self.window.clone() else { return false };
        if self.glass_on && !self.glass_loaded {
            self.glass_loaded = acrylic(&w, true, self.cfg.bg_color);
            crate::trace(&format!("glass loaded: {}", self.glass_loaded));
        }
        if !self.glass_on && self.glass_loaded && !self.glass_fading() {
            acrylic(&w, false, self.cfg.bg_color);
            self.glass_loaded = false;
            crate::trace("glass unloaded");
            // Windows: the window can take the GPU now; draw again so it does
            self.request_redraw();
        }
        self.glass_loaded
    }

    /// After a draw: background pixels become the glass, faded toward the solid colour by
    /// `glass_solid`; every other pixel is opaque. Alpha is premultiplied.
    fn glass_finish(&self, buf: &mut [u32]) {
        let t = self.glass_solid();
        // the background grey at GLASS_OPACITY over the blur, faded to solid by t
        let o = GLASS_OPACITY as f32 / 255.0;
        let t = o + (1.0 - o) * t;
        let a = 255.0 * t;
        let a = a.round() as u32;
        let bg = self.cfg.bg_color;
        let m = |v: u32| ((v as f32) * t).round() as u32;
        let glass = a << 24 | m(bg >> 16 & 0xFF) << 16 | m(bg >> 8 & 0xFF) << 8 | m(bg & 0xFF);
        for p in buf.iter_mut() {
            *p = if !crate::render::is_glass(*p) {
                0xFF00_0000 | (*p & 0xFF_FFFF)
            } else if *p == crate::render::GLASS {
                glass
            } else {
                // something over the glass: a shadow (black) or a partly clear image, with
                // the glass left k and the colour over it already premultiplied (see
                // render::GLASS_BG); the result is premultiplied
                let k = crate::render::glass_left(*p) as f32 / 255.0;
                let ga = 255.0 - (255.0 - a as f32) * k;
                let c = |v: u32| ((((glass >> v) & 0xFF) as f32 * k).round() as u32 + ((*p >> v) & 0xFF)).min(ga.round() as u32);
                (ga.round() as u32) << 24 | c(16) << 16 | c(8) << 8 | c(0)
            };
        }
    }

    /// Take the master's new list for folder `dir` (re-read or a file deleted elsewhere),
    /// staying on the image shown.
    /// False: the folder's slot was busy; ask again later.
    pub fn adopt(&mut self, dir: &Path) -> bool {
        let Some(pl) = &self.playlist else { return true };
        if pl.container != dir || pl.rev {
            return true;
        }
        let Ok(h) = source::held(dir) else { return false };
        let Some((l, pos)) = h else { return true };
        if Arc::ptr_eq(&l, &pl.entries) || l.is_empty() {
            return true;
        }
        let cur = self.cur_entry();
        let at = cur.as_ref().and_then(|c| pos.get(c)).copied();
        // renamed outside the app, or by another window: stay on it
        if let (None, Some(c)) = (at, &cur) {
            if self.follow_rename(c) {
                return true;
            }
            // on disk but not in this list yet (read before a rename, or still growing): stay
            if matches!(c, Entry::File(p) if p.is_file()) {
                return true;
            }
        }
        let Some(pl) = &mut self.playlist else { return true };
        let next = source::next_left(&pl.entries, pl.index, &pos);
        pl.entries = l;
        self.pos_map = pos;
        if let Some(i) = at {
            pl.index = i;
        }
        self.forget_gone(dir);
        match at {
            Some(_) => {
                self.update_wanted();
                self.update_title();
                // a covered window keeps the new list and loads nothing until it is shown.
                // Why: each delete rebuilt the folder list, and all 70 windows decoded their
                // image again; meanwhile the next Delete question never appeared, and every
                // window froze behind it
                if self.occluded {
                    return true;
                }
                self.preload();
                self.update_title();
                self.request_redraw();
            }
            None => self.go_to(next),
        }
        true
    }

    /// True while this window shows `e` as a one-entry list, waiting for its folder list.
    pub fn wants_listed(&self, e: &Entry) -> bool {
        self.playlist.as_ref().is_some_and(|pl| pl.entries.len() == 1 && pl.entries[0] == *e)
    }

    /// Swap the one-entry list for the full folder list, keeping the view as it is.
    pub fn on_listed(&mut self, e: Entry, r: Result<Playlist, String>) {
        if !self.wants_listed(&e) {
            return;
        }
        let Ok(np) = r else { return };
        if np.entries.is_empty() {
            return;
        }
        self.pos_map = source::pos_map(&np.entries);
        self.playlist = Some(np);
        self.update_wanted();
        self.preload();
        self.update_title();
        self.request_redraw();
    }

    fn set_playlist(&mut self, pl: Playlist) {
        self.cfg.last_folder = if pl.container.is_dir() {
            pl.container.display().to_string()
        } else {
            pl.container.parent().map(|d| d.display().to_string()).unwrap_or_default()
        };
        self.pos_map = source::pos_map(&pl.entries);
        self.failed.borrow_mut().clear();
        self.rand_hist.clear();
        let mut pl = pl;
        if self.rtl_for.as_deref() == Some(pl.container.as_path()) && source::is_archive(&pl.container) {
            pl.rev = true;
            pl.index = pl.flip(pl.index);
        }
        let idx = pl.index;
        self.playlist = Some(pl);
        self.go_to(idx);
    }

    fn update_wanted(&mut self) {
        let mut w = HashSet::new();
        if let Some(pl) = &self.playlist {
            let i = pl.index as isize;
            let d = self.dir as isize;
            let offsets: &[isize] = if self.neighbours_wanted() { &[-2, -1, 0, 1, 2, 3, 4, 5, 6, 7] } else { &[0] };
            for o in offsets.iter().map(|o| o * d) {
                let j = i + o;
                if let Some(e) = (j >= 0).then(|| pl.get(j as usize)).flatten() {
                    w.insert(e.clone());
                }
            }
        }
        self.wanted.lock().unwrap().insert(self.id, w);
    }

    fn request(&mut self, e: Entry) {
        if self.cache.borrow().contains_key(&e) || self.inflight.borrow().contains(&e) || self.failed.borrow().contains_key(&e) {
            return;
        }
        self.inflight.borrow_mut().insert(e.clone());
        // the page a focused window shows now jumps the queue
        let urgent = self.cur_entry().as_ref() == Some(&e) && self.window.as_ref().is_some_and(|w| w.has_focus());
        for d in self.job_tx.send(e, urgent) {
            self.inflight.borrow_mut().remove(&d);
        }
    }

    /// True if `e` is nearer the current index than the image now on screen.
    /// How far `e` sits from the list position, in images (i64::MAX when not in the list).
    fn distance_any(&self, e: &Entry) -> i64 {
        let Some(pl) = &self.playlist else { return i64::MAX };
        self.pos_map.get(e).map(|&p| (pl.flip(p) as i64 - pl.index as i64).abs()).unwrap_or(i64::MAX)
    }

    fn closer_than_shown(&self, e: &Entry) -> bool {
        let idx = self.index() as i64;
        let Some(pl) = &self.playlist else { return true };
        let dist = |x: &Entry| self.pos_map.get(x).map(|&p| (pl.flip(p) as i64 - idx).abs()).unwrap_or(i64::MAX);
        match &self.current {
            Some((shown, _)) => dist(e) < dist(shown),
            None => true,
        }
    }

    fn preload(&mut self) {
        // No neighbour preloading while the slider is dragged: it competes with the image under it.
        if self.slider_drag {
            return;
        }
        let Some(pl) = &self.playlist else { return };
        // The focused window's look-ahead is known now: the master evicts what no window
        // wants. (At the focus event a new window had no list yet; its shared neighbours
        // went and were decoded again.)
        if self.neighbours_wanted() {
            self.focus_moved = true;
        }
        let i = pl.index as isize;
        // Look 6 ahead in the direction of travel and 1 behind: at 30 flips/s from a cold
        // 7200 rpm disk, 3 ahead missed 6 of 40 images.
        let d = self.dir as isize;
        // GPU mode: only the focused window preloads its neighbours (100 windows asked
        // for up to 800 images against a cache of about 32 and decoded each one 6 times)
        let offsets: &[isize] = if self.neighbours_wanted() { &[0, 1, 2, 3, -1, 4, 5, 6] } else { &[0] };
        let list: Vec<Entry> = offsets
            .iter()
            .map(|o| o * d)
            .filter_map(|o| {
                let j = i + o;
                if j >= 0 {
                    pl.get(j as usize).cloned()
                } else {
                    None
                }
            })
            .collect();
        for e in list {
            self.request(e);
        }
    }

    /// How far `e` is from this window's current image (i64::MAX if not in its list).
    /// The master evicts the shared cache by the smallest distance over all windows.
    pub fn distance(&self, e: &Entry) -> i64 {
        let Some(pl) = &self.playlist else { return i64::MAX };
        // GPU mode, a window without focus keeps only its own image in the cache
        if !self.neighbours_wanted() && self.cur_entry().as_ref() != Some(e) {
            return i64::MAX;
        }
        // a window that gave its full texture back does not keep its image in the cache
        if self.stripped {
            return i64::MAX;
        }
        let d = self.pos_map.get(e).map(|&p| (pl.flip(p) as i64 - pl.index as i64).abs()).unwrap_or(i64::MAX);
        // GPU mode: past the look-ahead (7 images) nothing is kept. Why: the focused window
        // counted every cached image of its folder as near, so visiting 70 windows filled
        // the cache with 426 image textures (3,083 MB of graphics memory).
        if self.gpu.is_some() && d > 7 {
            return i64::MAX;
        }
        d
    }

    fn set_current(&mut self, e: Entry, d: Arc<Decoded>) {
        crate::trace(&format!("current {}", e.name()));
        self.frame_idx = 0;
        self.next_frame_at = if d.frame_count() > 1 {
            Some(Instant::now() + Duration::from_millis(self.frame_ms(d.frame_delay(0))))
        } else {
            None
        };
        self.current = Some((e, d));
        self.fresh_view();
        self.unpainted = Some(Instant::now());
        self.invalidate();
        self.update_title();
    }

    fn show_current(&mut self) {
        let Some(e) = self.cur_entry() else {
            self.current = None;
            self.next_frame_at = None;
            self.invalidate();
            self.update_title();
            return;
        };
        self.update_wanted();
        let cached = self.cache.borrow().get(&e).cloned();
        if let Some(d) = cached {
            self.set_current(e, d);
            self.preload();
        } else if self.failed.borrow().contains_key(&e) {
            self.current = None;
            self.next_frame_at = None;
            self.preload();
        } else {
            // a fast run: show at once the decoded image nearest the target, so the run
            // keeps moving on screen instead of holding the image it started from
            if self.fast_nav() {
                let near = {
                    let cache = self.cache.borrow();
                    cache.iter().filter(|(k, _)| self.closer_than_shown(k)).min_by_key(|(k, _)| self.distance_any(k)).map(|(k, d)| (k.clone(), d.clone()))
                };
                if let Some((k, d)) = near {
                    self.set_current(k, d);
                }
            }
            // Decode the current image alone first; neighbours would compete for memory bandwidth.
            self.request(e);
            // the old image stays as it is drawn. Scaling it anew here held the new one back:
            // decoded in 43 ms, it showed after 170 ms, or 2.4 s with the sharpening pass
            if self.current.is_some() {
                self.request_redraw();
                self.update_title();
                return;
            }
        }
        self.invalidate();
        self.update_title();
    }

    /// A decode finished. The master has already put it in the shared cache (or the
    /// failed list); this window shows it if it wants it.
    pub fn on_loaded_view(&mut self, e: &Entry, res: &Result<Arc<Decoded>, String>) {
        let is_cur = self.cur_entry().as_ref() == Some(e);
        match res {
            Ok(d) => {
                if is_cur {
                    self.set_current(e.clone(), d.clone());
                    self.preload();
                } else if (self.slider_drag || self.fast_nav()) && self.closer_than_shown(e) {
                    // While dragging, the exact image is rarely ready before the slider moves
                    // on (1 of 39 decodes was shown in a 672 ms drag). Show the nearest one.
                    self.set_current(e.clone(), d.clone());
                }
            }
            Err(_) => {
                if is_cur {
                    self.preload();
                    self.current = None;
                    self.next_frame_at = None;
                    self.invalidate();
                    self.update_title();
                }
            }
        }
    }

    // ---------- navigation ----------

    fn go_to(&mut self, i: usize) {
        let Some(pl) = &mut self.playlist else { return };
        if pl.entries.is_empty() {
            return;
        }
        let before = pl.index;
        pl.index = i.min(pl.entries.len() - 1);
        crate::trace(&format!("go_to {} in window {}", pl.index, self.id));
        // slide from the last settled frame; a fast scrub keeps sliding from that one
        let hint = self.nav_hint.take();
        let after = self.index();
        if self.cfg.slide_ms > 0 && after != before && !self.last_frame.is_empty() {
            if let Some((_, _, _, _, w, h)) = self.last_key {
                let dir = hint.unwrap_or(if after > before { 1 } else { -1 });
                match &mut self.slide {
                    // a slide already running the same way: keep it going and let the
                    // newest image take the incoming place, so a fast scroll moves on
                    // smoothly instead of restarting from the old image every step
                    Some(s) if s.w == w && s.h == h && s.dir == dir => s.entered = Some(Instant::now()),
                    _ => {
                        // the old image's rows, from the layout it was drawn with
                        let (oy0, oy1) = self.layout.map(|l| (l.oy.floor().max(0.0) as usize, (l.oy + l.sh).ceil().max(0.0) as usize)).unwrap_or((0, h));
                        self.slide = Some(Slide { old: self.last_frame.clone(), w, h, dir, start: None, oy0, oy1, entered: None })
                    }
                }
            }
        }
        // the view starts anew with the new image, not here: until that is decoded the old one
        // stays on screen, and it jumped from its zoom to the default view first
        self.view.fresh = true;
        self.show_current();
    }

    /// The first image shown after `go_to`: no rotation, no flips, the default zoom.
    fn fresh_view(&mut self) {
        if !std::mem::take(&mut self.view.fresh) {
            return;
        }
        self.view.rotation = 0;
        self.view.flip_h = false;
        self.view.flip_v = false;
        if !self.view.zoom_fixed {
            self.view.user_zoom = None;
        }
        self.view.pan_reset = true;
    }

    fn len(&self) -> usize {
        self.playlist.as_ref().map(|p| p.entries.len()).unwrap_or(0)
    }

    fn index(&self) -> usize {
        self.playlist.as_ref().map(|p| p.index).unwrap_or(0)
    }

    /// A fast run of steps is under way (see nav_at).
    fn fast_nav(&self) -> bool {
        // Test hook: ARKIMAGE_NO_FAST_NAV turns this off, for a before/after measurement
        static OFF: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("ARKIMAGE_NO_FAST_NAV").is_some());
        !*OFF && self.nav_run && self.nav_at.is_some_and(|t| t.elapsed() < FAST_NAV)
    }

    fn step(&mut self, n: isize, single: bool) {
        // a step soon after the last one makes this a fast run
        let now = Instant::now();
        let run = self.nav_at.is_some_and(|t| now.duration_since(t) < FAST_NAV);
        self.nav_at = Some(now);
        self.nav_run = run;
        self.dir = if n < 0 { -1 } else { 1 };
        self.nav_hint = Some(self.dir as i32);
        let len = self.len() as isize;
        if len == 0 {
            return;
        }
        let idx = self.index() as isize;
        let _ = single;
        let t = idx + n;
        if t >= len {
            if idx + 1 >= len || n.abs() == 1 && idx == len - 1 {
                self.at_end(true);
            } else {
                self.go_to((len - 1) as usize);
            }
        } else if t < 0 {
            if idx == 0 {
                self.at_end(false);
            } else {
                self.go_to(0);
            }
        } else {
            self.go_to(t as usize);
        }
    }

    fn at_end(&mut self, forward: bool) {
        match self.cfg.end_action {
            1 => {
                let len = self.len();
                self.go_to(if forward { 0 } else { len.saturating_sub(1) });
            }
            // an archive is read on its own: it never moves on to another folder or archive
            // by itself (the user can, with [ and ])
            2 if !self.archive_open() => self.container_step(forward, false),
            _ => self.msg(if forward { "This is the last image." } else { "This is the first image." }),
        }
    }

    fn next(&mut self) {
        self.step(1, false);
    }

    fn prev(&mut self) {
        self.step(-1, false);
    }

    fn random(&mut self) {
        let len = self.len();
        if len < 2 {
            return;
        }
        self.rand_hist.push(self.index());
        let mut t = (self.rand() % len as u64) as usize;
        if t == self.index() {
            t = (t + 1) % len;
        }
        self.go_to(t);
    }

    fn random_back(&mut self) {
        if let Some(i) = self.rand_hist.pop() {
            self.go_to(i);
        } else {
            self.msg("This is the first image.");
        }
    }

    /// Next or previous folder; `manual` (the [ and ] keys) also steps into archives.
    fn container_step(&mut self, forward: bool, manual: bool) {
        let Some(pl) = &self.playlist else {
            self.msg("Move Folder: Unable to navigate (Please open a file)");
            return;
        };
        let c = pl.container.clone();
        match source::sibling(&c, forward, self.cfg.sort, self.cfg.sort_desc, manual) {
            Some(np) => {
                let name = np.container.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                self.set_playlist(np);
                self.msg(format!("{} {}", if forward { "Next Folder:" } else { "Previous Folder:" }, name));
            }
            None => self.msg(if forward {
                "Next Folder: Unable to navigate"
            } else {
                "Previous Folder: Unable to navigate"
            }),
        }
    }

    fn ensure_base(&mut self) {
        if self.base.is_some() {
            return;
        }
        let Some((ce, mut cur)) = self.current.clone() else { return };
        // on the GPU: a RAM decode becomes one shared texture, and the cache keeps that
        // instead, so other windows share it and the full RAM copy goes. (A new window
        // takes its GPU after its image arrived, so set_current is too early for this.)
        if self.gpu.is_some() {
            if let Some(s) = decode::to_shared(&cur) {
                let s = Arc::new(s);
                if let Some(c) = self.cache.borrow_mut().get_mut(&ce) {
                    *c = s.clone();
                }
                crate::trace("current: RAM copy moved to a shared texture");
                self.current = Some((ce, s.clone()));
                cur = s;
            }
        }
        let fi = self.frame_idx.min(cur.frame_count() - 1);
        // a Lottie: GPU mode replays its frame textures (each drawn once); the processor
        // draws the frame now
        let lottie_tex = match (&cur.lottie, self.gpu.is_some()) {
            (Some(p), true) => p.frame_tex(fi),
            _ => None,
        };
        let img = match (&cur.lottie, &lottie_tex) {
            // the texture is the image; the first frame stands for it in RAM
            (Some(_), Some(_)) => cur.frames[0].img.clone(),
            (Some(p), None) => p.frame(fi),
            (None, _) => cur.frames[fi].img.clone(),
        };
        self.base_tex = if cur.lottie.is_some() { lottie_tex } else { cur.frames[fi].gpu.clone() };
        // GPU: the image as decoded; rotation, flips, Negative and Gamma are shader steps,
        // so they make no new copy and no new upload (the key is the image itself)
        if self.gpu.is_some() {
            let key = self.base_tex.as_ref().map(|t| Arc::as_ptr(t) as u64).unwrap_or(Arc::as_ptr(&img) as u64);
            if self.gpu_src != key {
                self.gpu_src = key;
                self.base_gen += 1;
            }
            self.base = Some(img);
            self.scaled = None;
            return;
        }
        let v = &self.view;
        self.base = Some(decode::transform(&img, v.rotation, v.flip_h, v.flip_v, v.negative, v.gamma));
        self.base_gen += 1;
        self.scaled = None;
    }

    /// Neighbour images are preloaded and kept for this window: always on the processor
    /// path; in GPU mode only for the focused window.
    /// Only the focused window looks ahead, on the GPU and on the processor. Why: on the
    /// processor every window kept its neighbours (60 windows: 457 images, 3,049 MB).
    /// A neighbour decodes in 11-18 ms (2 MB PNG), 150 ms at 20 MB.
    /// The last focused window keeps it until another window takes focus, so the gap
    /// between one window's focus loss and the next one's gain drops nothing.
    fn neighbours_wanted(&self) -> bool {
        self.look_ahead
    }

    /// Another window took focus: stop looking ahead (the master then evicts what only
    /// this window wanted).
    pub fn lose_look_ahead(&mut self) {
        if self.look_ahead {
            self.look_ahead = false;
            self.update_wanted();
        }
        if self.gpu.as_mut().is_some_and(|g| g.idle()) {
            self.request_redraw();
        }
    }

    /// GPU path: keep only the screen-sized copy (and the thumbnail): give back the full
    /// texture and the window-sized frame buffers. Covered windows, and windows past the
    /// shared budget, do this; the focused and most recently used windows keep theirs.
    fn strip(&mut self) {
        // no image yet: nothing to give back. (Marked anyway, a new window covered before
        // it was first shown let its arriving image go from the cache and decoded it again
        // when uncovered: 267 decodes for 200 in the 100-window test.) The budget check
        // still strips it later if needed.
        if self.gpu.is_none() || self.stripped || self.current.is_none() {
            if let (Some(g), true) = (&mut self.gpu, self.current.is_none()) {
                g.release(true);
            }
            return;
        }
        self.stripped = true;
        self.gpu_buf = Vec::new();
        if let Some(g) = &mut self.gpu {
            g.release(true);
        }
        // the shown image without its texture: frames keep only their thumbnails
        if let Some((e, d)) = self.current.clone() {
            if d.frames.iter().any(|f| f.gpu.is_some()) {
                let frames = d.frames.iter().map(|f| decode::Frame { img: f.img.clone(), delay_ms: f.delay_ms, gpu: None }).collect();
                // the thumbnails are stored turned: nothing left to turn
                let thin = Arc::new(Decoded { frames, format: d.format.clone(), file_size: d.file_size, modified: d.modified, exif: d.exif.clone(), orig_w: d.orig_w, orig_h: d.orig_h, orient: 1, lottie: d.lottie.clone() });
                // the shared cache lets go of the texture too: it held every stripped
                // window's full image, so stripping freed no graphics memory (30 windows,
                // 4800x3584: 105 MB each before, 140 MB with a 1 GB budget). A window
                // that shows it still holds its own reference.
                let mut c = self.cache.borrow_mut();
                if c.get(&e).is_some_and(|x| Arc::ptr_eq(x, &d)) {
                    c.insert(e.clone(), thin.clone());
                }
                drop(c);
                self.current = Some((e, thin));
            }
        }
        self.base = None;
        self.base_tex = None;
        self.last_frame.clear();
        self.last_key = None;
        crate::trace("gpu: window keeps its screen-sized copy only");
    }

    /// Used again (focused, uncovered): the full image comes back from the cache, or is
    /// decoded again; the screen-sized copy shows meanwhile.
    fn unstrip(&mut self) {
        if !self.stripped {
            return;
        }
        self.stripped = false;
        if let Some(e) = self.cur_entry() {
            let cached = self.cache.borrow().get(&e).cloned();
            match cached {
                Some(d) if d.frames.iter().any(|f| f.gpu.is_some()) => self.set_current(e, d),
                _ => {
                    self.cache.borrow_mut().remove(&e);
                    self.request(e);
                }
            }
        }
        self.request_redraw();
    }

    /// Covered (nothing of the window on screen): stop drawing, keep only the screen-sized
    /// copy, drop the surface; uncovered: draw again.
    fn set_covered(&mut self, o: bool) {
        // the lone window with the glass stays awake under another window, as it did on the
        // processor: put to sleep, it was blank for up to half a second when uncovered
        #[cfg(windows)]
        let o = o && !(self.glass_on && self.window.as_ref().is_some_and(|w| w.is_minimized() != Some(true)));
        if o == self.occluded {
            return;
        }
        crate::trace(&format!("window {} covered: {o}", self.id));
        self.occluded = o;
        if o {
            // Windows: a covered window drops its swap chain (two window-sized buffers,
            // 39 MB at 1440x3404) and is cloaked. Raised, it stays cloaked until its first
            // new frame presents, so its unpainted (white) surface never shows.
            #[cfg(windows)]
            if self.gpu.is_some() {
                self.strip();
                if let Some(g) = &mut self.gpu {
                    g.park_now();
                }
                if let Some(w) = &self.window {
                    cloak(w, true);
                }
                self.park_cloaked = true;
            }
            #[cfg(not(windows))]
            {
                self.strip();
                if let Some(g) = &mut self.gpu {
                    g.park();
                }
            }
        } else {
            self.uncovered_at = Some(Instant::now());
            self.unstrip();
            self.request_redraw();
        }
    }

    /// Windows: show a cloaked window that is no longer covered, without waiting for its
    /// frame. Why: a cloaked window's frame can report "occluded" and never present, and
    /// the window then stayed invisible; every other window froze behind its dialog.
    #[cfg(windows)]
    fn uncloak(&mut self, why: &str) {
        if !self.park_cloaked {
            return;
        }
        self.park_cloaked = false;
        if let Some(w) = &self.window {
            cloak(w, false);
        }
        crate::trace(&format!("window {} shown: {why}", self.id));
    }

    /// The view transform for the GPU.
    fn gpu_xf(&self) -> crate::gpu::Xform {
        let v = &self.view;
        let view = crate::gpu::Xform { rot: v.rotation % 4, flip_h: v.flip_h, flip_v: v.flip_v, negative: v.negative, gamma: v.gamma };
        // the shared texture is the photo as stored: its EXIF turn first, then the view's
        // (a thumbnail standing in is stored turned already)
        match (&self.base_tex, &self.current) {
            (Some(_), Some((_, d))) if d.orient > 1 => view.after(&crate::gpu::Xform::exif(d.orient)),
            _ => view,
        }
    }

    /// The width of the texture's full image: the stored photo's for a shared texture,
    /// the turned one's for a thumbnail standing in.
    fn gpu_full_w(&self, b: &RgbaImage) -> u32 {
        match &self.current {
            Some((_, d)) if self.base_tex.is_some() && d.orient >= 5 => d.orig_h,
            Some((_, d)) => d.orig_w,
            None => b.width(),
        }
    }

    fn compute_layout(&mut self, ww: f64, wh: f64) -> Option<Layout> {
        let b = self.base.as_ref()?;
        let (mut bw, mut bh) = (b.width() as f64, b.height() as f64);
        // GPU: the base may be a thumbnail (of a texture, or standing in); lay out the
        // full image
        if self.base_tex.is_some() || self.gpu.is_some() {
            if let Some((_, d)) = &self.current {
                (bw, bh) = (d.orig_w as f64, d.orig_h as f64);
            }
        }
        // GPU: the base is unrotated; lay out the turned image
        if self.gpu.is_some() && self.view.rotation % 2 == 1 {
            std::mem::swap(&mut bw, &mut bh);
        }
        let z = match self.view.user_zoom {
            Some(z) => z,
            None => {
                let fit = match self.cfg.view_mode {
                    0 => 1.0,
                    1 => (ww / bw).min(wh / bh),
                    _ => ww / bw,
                };
                if self.cfg.view_mode != 0 && !self.cfg.stretch_small {
                    fit.min(1.0)
                } else {
                    fit
                }
            }
        };
        let sw = bw * z;
        let sh = bh * z;
        if self.view.pan_reset && self.displaying_current() {
            self.view.pan_reset = false;
            self.view.pan_x = (sw - ww) / 2.0;
            self.view.pan_y = if self.cfg.view_mode == 2 || self.cfg.align_top { 0.0 } else { (sh - wh) / 2.0 };
        }
        self.view.pan_x = if sw > ww { self.view.pan_x.clamp(0.0, sw - ww) } else { 0.0 };
        self.view.pan_y = if sh > wh { self.view.pan_y.clamp(0.0, sh - wh) } else { 0.0 };
        let ox = if sw > ww { -self.view.pan_x } else { ((ww - sw) / 2.0).floor() };
        let oy = if sh > wh { -self.view.pan_y } else { ((wh - sh) / 2.0).floor() };
        let l = Layout { z, ox, oy, sw, sh, ww, wh };
        self.layout = Some(l);
        Some(l)
    }

    fn zoom_to(&mut self, nz: f64, anchor: Option<(f64, f64)>) {
        let Some(l) = self.layout else { return };
        let nz = nz.clamp(0.01, 20.0); // Honeyview stops at 2000%
        let (ax, ay) = anchor.unwrap_or((l.ww / 2.0, l.wh / 2.0));
        let ix = (ax - l.ox) / l.z;
        let iy = (ay - l.oy) / l.z;
        self.view.user_zoom = Some(nz);
        self.view.pan_x = ix * nz - ax;
        self.view.pan_y = iy * nz - ay;
        self.view.pan_reset = false;
        self.msg(format!("{:.0}%", nz * 100.0));
    }

    /// The image's box on screen, within the window: (x0, y0, x1, y1).
    fn image_box(&self) -> Option<(f64, f64, f64, f64)> {
        let l = self.layout?;
        Some((l.ox.max(0.0), l.oy.max(0.0), (l.ox + l.sw).min(l.ww), (l.oy + l.sh).min(l.wh)))
    }

    fn on_image(&self, p: (f64, f64)) -> bool {
        self.image_box().is_some_and(|(x0, y0, x1, y1)| p.0 >= x0 && p.0 <= x1 && p.1 >= y0 && p.1 <= y1)
    }

    fn clamp_to_image(&self, p: (f64, f64)) -> (f64, f64) {
        match self.image_box() {
            Some((x0, y0, x1, y1)) => (p.0.clamp(x0, x1.max(x0)), p.1.clamp(y0, y1.max(y0))),
            None => p,
        }
    }

    /// Zoom so the window shows the rectangle between two window points, as large as
    /// fits (the tighter of its width and height decides), centred.
    fn zoom_to_rect(&mut self, a: (f64, f64), b: (f64, f64)) {
        let Some(l) = self.layout else { return };
        let (rw, rh) = ((a.0 - b.0).abs(), (a.1 - b.1).abs());
        if rw < 8.0 || rh < 8.0 {
            return;
        }
        let nz = (l.z * (l.ww / rw).min(l.wh / rh)).clamp(0.01, 20.0);
        // image point at the rectangle's centre, then pan it to the window's centre
        let ix = ((a.0 + b.0) / 2.0 - l.ox) / l.z;
        let iy = ((a.1 + b.1) / 2.0 - l.oy) / l.z;
        self.view.user_zoom = Some(nz);
        self.view.pan_x = ix * nz - l.ww / 2.0;
        self.view.pan_y = iy * nz - l.wh / 2.0;
        self.view.pan_reset = false;
        self.msg(format!("{:.0}%", nz * 100.0));
    }

    fn zoom_step(&mut self, zin: bool, anchor: Option<(f64, f64)>) {
        let Some(l) = self.layout else { return };
        let z = l.z;
        let nz = if zin {
            ZOOM_STEPS.iter().copied().find(|&s| s > z * 1.001).unwrap_or(z)
        } else {
            ZOOM_STEPS.iter().rev().copied().find(|&s| s < z * 0.999).unwrap_or(z)
        };
        self.zoom_to(nz, anchor);
    }

    fn zoom_pct(&mut self, d: f64) {
        if let Some(l) = self.layout {
            self.zoom_to(((l.z * 100.0).round() + d) / 100.0, None);
        }
    }

    fn set_mode(&mut self, m: u8) {
        self.cfg.view_mode = m;
        self.view.user_zoom = None;
        self.view.pan_reset = true;
        self.invalidate();
        self.msg(match m {
            0 => "View: Original Size (100%)",
            1 => "View: Fit in Window",
            _ => "View: Fit to Width",
        });
    }

    fn rotate(&mut self, q: u8) {
        self.view.rotation = (self.view.rotation + q) % 4;
        self.view.pan_reset = true;
        self.invalidate();
        self.msg(format!("Rotation: {}°", self.view.rotation as u32 * 90));
    }

    fn scroll(&mut self, dy: f64) {
        if let Some(l) = self.layout {
            self.view.pan_y += dy * l.wh * 0.15;
            self.request_redraw();
        }
    }

    fn toggle_on_top(&mut self) {
        self.on_top = !self.on_top;
        if let Some(w) = &self.window {
            w.set_window_level(if self.on_top { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal });
        }
        self.msg(if self.on_top { "Always On Top: On" } else { "Always On Top: Off" });
    }

    fn toggle_fullscreen(&mut self) {
        let Some(w) = self.window.clone() else { return };
        self.fullscreen = !self.fullscreen;
        if self.fullscreen {
            // A maximized window kept its maximized client area in full screen: the
            // bottom 36 px (taskbar height) showed the unpainted window frame.
            // (macOS full screen keeps and restores the window's own frame)
            self.fs_was_max = cfg!(not(target_os = "macos")) && is_maximized(&w);
            if self.fs_was_max {
                w.set_maximized(false);
            }
            // macOS: native full screen (its own Space; the system slides the title bar and
            // menu bar down at the top edge and lays the window out below the notch)
            w.set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            w.set_fullscreen(None);
            if self.fs_was_max {
                w.set_maximized(true);
            }
        }
    }

    /// Test hook: click the chrome control `id` as last drawn ("picker" opens Select Image).
    pub fn test_click(&mut self, el: &ActiveEventLoop, id: &str) {
        if id == "picker" {
            self.open_picker();
            return;
        }
        if let Some(h) = self.hits.iter().find(|h| h.id == id).cloned() {
            self.on_chrome_click(el, h, false);
        }
    }

    #[cfg(target_os = "macos")]
    pub fn test_press_green(&self) {
        if let Some(w) = &self.window {
            crate::mac::press_green(w);
        }
    }

    pub fn test_fullscreen(&mut self, maximize: bool) {
        if maximize {
            self.toggle_maximize();
        } else {
            self.toggle_fullscreen();
        }
    }

    fn toggle_maximize(&mut self) {
        if self.fullscreen {
            self.toggle_fullscreen();
            return;
        }
        if let Some(w) = &self.window {
            w.set_maximized(!is_maximized(&w));
        }
    }

    // ---------- file operations ----------

    fn open_dialog(&mut self) {
        let exts: Vec<&str> = source::IMAGE_EXTS.iter().chain(source::ARCHIVE_EXTS).copied().collect();
        let mut d = rfd::FileDialog::new()
            .add_filter("Image File", &exts)
            .add_filter("All Files", &["*"]);
        if !self.cfg.last_folder.is_empty() {
            d = d.set_directory(&self.cfg.last_folder);
        }
        if let Some(p) = d.pick_file() {
            self.open_path(&p);
        }
    }

    fn open_folder_dialog(&mut self) {
        let mut d = rfd::FileDialog::new().set_title("Select a folder.");
        if !self.cfg.last_folder.is_empty() {
            d = d.set_directory(&self.cfg.last_folder);
        }
        if let Some(p) = d.pick_folder() {
            self.open_path(&p);
        }
    }

    fn close(&mut self) {
        self.playlist = None;
        self.current = None;
        self.next_frame_at = None;
        self.pos_map = Default::default();
        self.update_wanted();
        self.invalidate();
        self.update_title();
    }

    /// The file on screen was renamed or deleted outside the app (checked every GONE_EVERY):
    /// show it under its new name, else the next image in its folder, or close the window
    /// when none is left.
    fn check_gone(&mut self) {
        let Some(e) = self.cur_entry() else { return };
        let p = e.fs_path().to_path_buf();
        if let Some(s) = crate::rename::Seen::of(&p) {
            // another file has the name now, and the one on screen lives on under another:
            // two files traded names between two checks
            if self.seen.as_ref().is_some_and(|o| o.path == p && !o.same_file(&s)) && self.follow_rename(&e) {
                return;
            }
            self.seen = Some(s);
            return;
        }
        if p.exists() {
            return;
        }
        crate::trace(&format!("gone: {}", p.display()));
        if self.follow_rename(&e) {
            return;
        }
        self.cache.borrow_mut().remove(&e);
        let dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
        let entries = if dir.is_dir() { source::open_fresh(&dir, self.cfg.sort, self.cfg.sort_desc).map(|pl| pl.entries).unwrap_or_default() } else { Default::default() };
        if entries.is_empty() {
            crate::trace("gone: folder has no image left, closing the window");
            self.store_geometry();
            self.cfg.save();
            self.closed = true;
            self.settings = None;
            if let Some(w) = &self.window {
                w.set_visible(false);
            }
            return;
        }
        // the next image of the folder; a lost archive starts at the folder's first
        let index = match (&self.playlist, &e) {
            (Some(pl), Entry::File(_)) => source::next_left(&pl.entries, pl.index, &source::pos_map(&entries)),
            _ => 0,
        };
        self.set_playlist(Playlist { container: dir, entries, rev: false, index });
    }

    /// `old`, the image on screen, is no longer in its folder under that name: find it under
    /// its new one and stay on it. False: it was not renamed.
    fn follow_rename(&mut self, old: &Entry) -> bool {
        let Some(seen) = self.seen.as_ref().filter(|s| s.path == old.fs_path()) else { return false };
        let pos = self.pos_map.clone();
        let Some(new) = seen.renamed(|p| pos.contains_key(&Entry::File(p.to_path_buf()))) else { return false };
        crate::trace(&format!("renamed: {} is now {}", seen.path.display(), new.display()));
        self.show_renamed(old, &new)
    }

    /// Drop the thumbnails of files no longer in `dir`'s list: after two files swapped names,
    /// Select Image showed each with the other's picture.
    fn forget_gone(&mut self, dir: &Path) {
        let pos = &self.pos_map;
        let keep = |e: &Entry| !matches!(e, Entry::File(p) if p.parent() == Some(dir)) || pos.contains_key(e);
        self.picker.thumbs.retain(|e, _| keep(e));
        self.picker.failed.retain(|e| keep(e));
    }

    /// The image on screen, `old`, is now in the file `new`: take the folder's new list and
    /// keep the picture, its zoom and its place on screen.
    fn show_renamed(&mut self, old: &Entry, new: &Path) -> bool {
        let Ok(mut pl) = source::open_fresh(new, self.cfg.sort, self.cfg.sort_desc) else { return false };
        // an archive: the same image inside it, read in the same direction
        if let Entry::Zip { archive, name } = old {
            let Some(i) = pl.entries.iter().position(|e| matches!(e, Entry::Zip { name: n, .. } if n == name)) else { return false };
            pl.index = i;
            if self.rtl_for.as_deref() == Some(archive.as_path()) {
                self.rtl_for = Some(pl.container.clone());
                pl.rev = true;
                pl.index = pl.flip(i);
            }
        }
        let Some(e) = pl.get(pl.index).cloned() else { return false };
        // saved under the old name just before: the picture on screen is the old one
        let now = crate::rename::Seen::of(new);
        let same = match (&self.seen, &now) {
            (Some(a), Some(b)) => a.unchanged(b),
            _ => true,
        };
        {
            let mut cache = self.cache.borrow_mut();
            let d = cache.remove(old);
            // whatever an earlier file of this name left behind
            cache.remove(&e);
            if let Some(d) = d.filter(|_| same) {
                cache.insert(e.clone(), d);
            }
            let mut failed = self.failed.borrow_mut();
            failed.remove(old);
            failed.remove(&e);
        }
        for k in [old, &e] {
            self.picker.thumbs.remove(k);
            self.picker.failed.remove(k);
        }
        // an open Rename card goes on with the file's new name
        if let (Some((_, p)), Entry::File(o)) = (&mut self.rename, old) {
            if p == o {
                *p = new.to_path_buf();
            }
        }
        let shown = match &mut self.current {
            Some((c, _)) if c == old && same => {
                *c = e;
                true
            }
            _ => false,
        };
        self.pos_map = source::pos_map(&pl.entries);
        let dir = pl.container.clone();
        self.playlist = Some(pl);
        self.forget_gone(&dir);
        self.seen = now;
        if shown {
            self.update_wanted();
            // covered: as adopt(), load nothing until shown
            if !self.occluded {
                self.preload();
            }
            self.update_title();
            self.request_redraw();
        } else {
            self.show_current();
        }
        true
    }

    // ---------- the Rename window ----------

    fn renaming(&self) -> bool {
        self.rename.is_some() && matches!(self.modal, Some(crate::install::Card::Rename))
    }

    fn rename_begin(&mut self) {
        let Some(e) = self.cur_entry() else { return };
        let Entry::File(p) = e else {
            self.msg("This image is inside a compressed file and can't be renamed.");
            return;
        };
        let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let (stem, ext) = crate::rename::split_ext(&name);
        // a name holds 255 units, its extension included
        let field = crate::rename::Field::new(stem, 255usize.saturating_sub(ext.encode_utf16().count()));
        self.rename_seen = crate::rename::Seen::of(&p);
        self.rename = Some((field, p));
        self.ime_at = (0.0, 0.0, 0.0);
        self.modal = Some(crate::install::Card::Rename);
        self.modal_hover = None;
        self.tell_selection();
        if let Some(w) = &self.window {
            w.set_ime_allowed(true);
            #[cfg(target_os = "macos")]
            crate::mac::take_text(w, true);
        }
        self.request_redraw();
    }

    /// Close the Rename window, renaming the file when `keep`. With no name typed, Rename
    /// does nothing.
    fn rename_end_file(&mut self, keep: bool) {
        if keep {
            self.ime_finish();
        }
        if keep && self.rename.as_ref().is_some_and(|(f, _)| f.name().is_empty()) {
            return;
        }
        let Some((f, mut old)) = self.rename.take() else { return };
        let seen = self.rename_seen.take();
        self.modal = self.held_card.take();
        self.modal_at = None;
        self.modal_hover = None;
        if let Some(w) = &self.window {
            // before set_ime_allowed: that empties winit's copy of the composed text, and macOS
            // then had nothing to drop, so the list stayed on screen after Cancel
            #[cfg(target_os = "macos")]
            {
                crate::mac::drop_composing(w);
                crate::mac::take_text(w, false);
            }
            #[cfg(windows)]
            cancel_composing(w);
            w.set_ime_allowed(false);
            w.set_cursor(CursorIcon::Default);
        }
        self.request_redraw();
        let stem = old.file_name().map(|n| crate::rename::split_ext(&n.to_string_lossy()).0.to_string()).unwrap_or_default();
        // as it was, the spaces at its ends included: those are dropped only from a new name
        if !keep || f.text() == stem || f.name() == stem {
            return;
        }
        let cur = Entry::File(old.clone());
        // renamed elsewhere meanwhile, and another file may have its old name: the number
        // finds the one this card was opened for
        if let Some(s) = seen {
            if !crate::rename::Seen::of(&old).is_some_and(|n| n.same_file(&s)) {
                let pos = self.pos_map.clone();
                if let Some(p) = s.renamed(|p| pos.contains_key(&Entry::File(p.to_path_buf()))) {
                    old = p;
                }
            }
        }
        match crate::rename::rename(&old, &f.name()) {
            Ok(new) => {
                crate::trace(&format!("rename {} to {}", old.display(), new.display()));
                if new != cur.fs_path() && self.cur_entry().as_ref() == Some(&cur) {
                    self.show_renamed(&cur, &new);
                }
            }
            Err(err) => self.msg(format!("Rename failed: {err}")),
        }
    }

    fn with_field(&mut self, f: impl FnOnce(&mut crate::rename::Field)) {
        if let Some((field, _)) = &mut self.rename {
            f(field);
        }
        self.tell_selection();
        self.request_redraw();
    }

    /// macOS: the text and the selection, for the Korean input method (mac::set_field).
    fn tell_selection(&self) {
        #[cfg(target_os = "macos")]
        if let (Some((f, _)), Some(w)) = (&self.rename, &self.window) {
            let n = |c: &[char]| c.iter().map(|c| c.len_utf16()).sum::<usize>();
            let (a, b) = f.sel();
            crate::mac::set_field(w, f.text().encode_utf16().collect(), n(&f.chars[..a]), n(&f.chars[a..b]));
        }
    }

    fn field_clip(&mut self, cut: bool) {
        let Some(s) = self.rename.as_ref().and_then(|(f, _)| f.selected()) else { return };
        let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(s)).is_ok();
        if cut && ok {
            self.with_field(|f| {
                f.remove_sel();
            });
        }
    }

    fn field_paste(&mut self) {
        if let Ok(s) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            self.with_field(|f| f.insert(&s));
        }
    }

    /// The text macOS typed into the field, in its order. True: there was some.
    pub fn take_typed(&mut self) -> bool {
        #[allow(unused_mut)]
        let mut any = false;
        #[cfg(target_os = "macos")]
        if let Some(w) = self.window.clone().filter(|_| self.renaming()) {
            let typed = crate::mac::typed(&w);
            // the key that opened the card is still down: its repeats are not a name
            if self.card_key.is_some() {
                return false;
            }
            for (s, over) in typed {
                any = true;
                self.with_field(|f| {
                    if over > 0 && f.sel().0 == f.sel().1 {
                        f.anchor = f.caret.saturating_sub(over);
                    }
                    f.insert(&s);
                });
            }
        }
        any
    }

    /// Take what an input method is still composing as typed, and end its composing: a
    /// click on Rename lost it, and a click in the field put it in the wrong place.
    fn ime_finish(&mut self) {
        self.take_typed();
        let Some((f, _)) = self.rename.as_mut().filter(|(f, _)| !f.pre.is_empty()) else { return };
        let s = std::mem::take(&mut f.pre);
        f.insert(&s);
        if let Some(w) = &self.window {
            #[cfg(target_os = "macos")]
            crate::mac::drop_composing(w);
            #[cfg(windows)]
            cancel_composing(w);
            w.set_ime_allowed(false);
            w.set_ime_allowed(true);
        }
    }

    fn field_key(&mut self, el: &ActiveEventLoop, event: &winit::event::KeyEvent) {
        use crate::rename::Move;
        let typed = self.take_typed();
        // an input method is composing: the keys are its own
        if self.rename.as_ref().is_some_and(|(f, _)| !f.pre.is_empty()) {
            return;
        }
        // the emoji panel and touch keyboards send text with no key of its own
        let PhysicalKey::Code(code) = event.physical_key else {
            if let Some(s) = event.text.as_ref().filter(|_| cfg!(not(target_os = "macos"))) {
                self.with_field(|f| f.insert(s));
            }
            return;
        };
        let (p, alt, sh) = (self.primary(), self.mods.alt_key(), self.mods.shift_key());
        // words move with Ctrl, on macOS with Option; there Cmd goes to the ends
        let mac = cfg!(target_os = "macos");
        let word = if mac { alt } else { p };
        let left = if mac && p { Move::Home } else if word { Move::WordLeft } else { Move::Left };
        let right = if mac && p { Move::End } else if word { Move::WordRight } else { Move::Right };
        // Korean: Backspace took one letter off the syllable (한 to 하); the key is spent
        if typed && matches!(code, KeyCode::Backspace | KeyCode::Delete) {
            return;
        }
        match code {
            KeyCode::Enter | KeyCode::NumpadEnter => return self.modal_button(0),
            KeyCode::Escape => return self.modal_button(1),
            KeyCode::ArrowLeft => return self.with_field(|f| f.go(left, sh)),
            KeyCode::ArrowRight => return self.with_field(|f| f.go(right, sh)),
            KeyCode::Home | KeyCode::ArrowUp => return self.with_field(|f| f.go(Move::Home, sh)),
            KeyCode::End | KeyCode::ArrowDown => return self.with_field(|f| f.go(Move::End, sh)),
            KeyCode::Backspace => return self.with_field(|f| f.delete(left)),
            KeyCode::Delete => return self.with_field(|f| f.delete(right)),
            KeyCode::ContextMenu => {
                let r = self.rename.as_ref().map(|(f, _)| f.rect).unwrap_or_default();
                return self.show_menu(el, "field", r.0, r.3);
            }
            _ => {}
        }
        // Ctrl+Alt is AltGr: it types
        if p && (mac || !alt) {
            // the letter on the key; on a non-Latin layout the key's place
            let ch = match &event.logical_key {
                Key::Character(s) if s.is_ascii() => s.chars().next().map(|c| c.to_ascii_lowercase()),
                _ => match code {
                    KeyCode::KeyA => Some('a'),
                    KeyCode::KeyC => Some('c'),
                    KeyCode::KeyV => Some('v'),
                    KeyCode::KeyX => Some('x'),
                    _ => None,
                },
            };
            match ch {
                Some('a') => self.with_field(|f| f.select_all()),
                Some('c') => self.field_clip(false),
                Some('v') => self.field_paste(),
                Some('x') => self.field_clip(true),
                _ => {}
            }
            return;
        }
        // macOS: the text comes from the system (mac::take_text), not from the key: the key
        // gave a plain letter for Option+E, Ctrl+A and Cmd+Option+V, over the selected name
        if mac {
            if self.mods.control_key() && !p {
                match code {
                    KeyCode::KeyA => self.with_field(|f| f.go(Move::Home, sh)),
                    KeyCode::KeyE => self.with_field(|f| f.go(Move::End, sh)),
                    KeyCode::KeyB => self.with_field(|f| f.go(Move::Left, sh)),
                    KeyCode::KeyF => self.with_field(|f| f.go(Move::Right, sh)),
                    KeyCode::KeyH => self.with_field(|f| f.delete(Move::Left)),
                    KeyCode::KeyD => self.with_field(|f| f.delete(Move::Right)),
                    KeyCode::KeyK => self.with_field(|f| f.delete(Move::End)),
                    _ => {}
                }
            }
            return;
        }
        if let Some(s) = &event.text {
            self.with_field(|f| f.insert(s));
        }
    }

    fn remove_current_from_list(&mut self) {
        let Some(pl) = &mut self.playlist else { return };
        if pl.index >= pl.entries.len() {
            return;
        }
        let Some(e) = pl.get(pl.index).cloned() else { return };
        match source::remove(&pl.container, &e) {
            Some(l) => pl.entries = l,
            None => {
                let at = pl.flip(pl.index);
                Arc::make_mut(&mut pl.entries).remove(at);
            }
        }
        self.cache.borrow_mut().remove(&e);
        if pl.entries.is_empty() {
            self.close();
            return;
        }
        let idx = pl.index.min(pl.entries.len() - 1);
        self.pos_map = source::pos_map(&pl.entries);
        self.go_to(idx);
        crate::trace("delete moved on");
    }

    pub fn has_focus(&self) -> bool {
        self.window.as_ref().is_some_and(|w| w.has_focus())
    }

    pub fn show_msg(&mut self, s: String) {
        self.msg(s);
    }

    fn delete_current(&mut self) {
        let Some(e) = self.cur_entry() else { return };
        let Entry::File(p) = &e else {
            self.msg("This image is inside a compressed file and can't be deleted alone.");
            return;
        };
        if self.cfg.confirm_delete {
            let bin = if cfg!(target_os = "macos") { "Trash" } else { "Recycle Bin" };
            let text = format!("Are you sure you want to move this file to the {bin}?\n\n{}", p.display());
            if !crate::dialog::ask(self.window.as_deref(), "ArkImage", &text, crate::dialog::Kind::Warn) {
                return;
            }
        }
        // A folder list shared through the master: show the next image now, and move the
        // file and rebuild the list on another thread. In a 300,000-file folder the Recycle
        // Bin took 82 ms and the list 167 ms, all before the next image showed.
        let shared = self.playlist.as_ref().is_some_and(|pl| {
            !pl.rev && pl.entries.len() > 1 && matches!(source::held(&pl.container), Ok(Some((l, _))) if Arc::ptr_eq(&l, &pl.entries))
        });
        if shared {
            let Some(pl) = &self.playlist else { return };
            let (dir, at, n) = (pl.container.clone(), pl.index, pl.entries.len());
            crate::trace(&format!("delete {} at {at} of {n}; next {:?}", e.name(), pl.get(at + 1).map(|x| x.name())));
            self.cache.borrow_mut().remove(&e);
            // the next image takes the deleted one's place, without a slide
            self.go_to(if at + 1 < n { at + 1 } else { at - 1 });
            self.slide = None;
            self.msg(format!("Deleted: {}", e.name()));
            crate::trace("delete moved on");
            let proxy = self.proxy.clone();
            let path = p.clone();
            std::thread::spawn(move || {
                let r = trash::delete(&path);
                crate::trace("delete done");
                let _ = proxy.send_event(match r {
                    Ok(()) => {
                        source::remove_polled(&dir, &e);
                        UserEvent::Polled
                    }
                    Err(err) => UserEvent::DeleteFailed(format!("Delete failed: {err}")),
                });
            });
            return;
        }
        crate::trace("delete start");
        let r = trash::delete(p);
        crate::trace("delete done");
        match r {
            Ok(()) => {
                self.remove_current_from_list();
                self.msg(format!("Deleted: {}", e.name()));
            }
            Err(err) => self.msg(format!("Delete failed: {err}")),
        }
    }

    fn to_photo_folder(&mut self, which: u8, mv: bool) {
        let Some(e) = self.cur_entry() else { return };
        let mut dir = if which == 1 { self.cfg.photo_folder1.clone() } else { self.cfg.photo_folder2.clone() };
        if dir.is_empty() {
            let Some(d) = rfd::FileDialog::new()
                .set_title(format!("Select Photo Folder {which}"))
                .pick_folder()
            else {
                return;
            };
            dir = d.display().to_string();
            if which == 1 {
                self.cfg.photo_folder1 = dir.clone();
            } else {
                self.cfg.photo_folder2 = dir.clone();
            }
            self.cfg.save();
        }
        let dst = Path::new(&dir).join(e.name());
        if dst.exists() {
            self.msg(format!("The file already exists: {}", dst.display()));
            return;
        }
        let r = match (&e, mv) {
            (Entry::File(p), true) => std::fs::rename(p, &dst)
                .or_else(|_| std::fs::copy(p, &dst).and_then(|_| std::fs::remove_file(p))),
            (Entry::File(p), false) => std::fs::copy(p, &dst).map(|_| ()),
            (Entry::Zip { .. }, true) => Err(std::io::Error::other("can't move an image out of a compressed file")),
            (Entry::Zip { .. }, false) => e.read_bytes().and_then(|b| std::fs::write(&dst, b)),
        };
        match r {
            Ok(()) => {
                let verb = if mv { "Move to" } else { "Copy to" };
                if mv {
                    self.remove_current_from_list();
                }
                self.msg(format!("{verb} Photo Folder {which}: {}", e.name()));
            }
            Err(err) => self.msg(format!("Can't save the file: {err}")),
        }
    }

    fn reveal(&mut self) {
        let Some(e) = self.cur_entry() else { return };
        let p = e.fs_path().to_path_buf();
        // Reuses an Explorer window already open on the folder ("explorer /select" opened a new one each time).
        #[cfg(windows)]
        if let Some(d) = p.parent() {
            if !crate::reveal::select_in_folder(d, std::slice::from_ref(&p)) {
                use std::os::windows::process::CommandExt;
                let _ = Command::new("explorer").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
            }
        }
        #[cfg(target_os = "macos")]
        {
            crate::mac::reveal(std::slice::from_ref(&p));
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(d) = p.parent() {
            let _ = Command::new("xdg-open").arg(d).spawn();
        }
    }

    fn open_editor(&mut self) {
        let Some(e) = self.cur_entry() else { return };
        let Entry::File(p) = &e else {
            self.msg("Can't edit an image inside a compressed file.");
            return;
        };
        let r = if !self.cfg.editor.is_empty() {
            Command::new(&self.cfg.editor).arg(p).spawn()
        } else if cfg!(windows) {
            Command::new("mspaint").arg(p).spawn()
        } else {
            Command::new("open").arg("-a").arg("Preview").arg(p).spawn()
        };
        match r {
            Ok(_) => self.msg("Opening with Image Editor"),
            Err(_) => self.msg("Please set 'editor' in the configuration (F5)."),
        }
    }

    fn copy_image(&mut self) {
        self.ensure_base();
        let Some(b) = self.base.clone() else { return };
        // GPU: the full image is on the GPU; read it back
        let b = match self.base_tex.as_ref().and_then(|t| crate::gpu::read_tex(t)) {
            Some(full) => match &self.current {
                Some((_, d)) if d.orient > 1 => Arc::new(decode::orient(&full, d.orient as u32)),
                _ => Arc::new(full),
            },
            None => b,
        };
        // GPU: the base is untransformed; copy the image as shown
        let b = if self.gpu.is_some() {
            let v = &self.view;
            decode::transform(&b, v.rotation, v.flip_h, v.flip_v, v.negative, v.gamma)
        } else {
            b
        };
        let r = arboard::Clipboard::new().and_then(|mut cb| {
            cb.set_image(arboard::ImageData {
                width: b.width() as usize,
                height: b.height() as usize,
                bytes: std::borrow::Cow::Borrowed(b.as_raw()),
            })
        });
        self.msg(if r.is_ok() { "Copied to clipboard." } else { "Failed to copy to clipboard." });
    }

    fn copy_info(&mut self) {
        let text = self.info_lines().join("\n");
        let r = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text));
        self.msg(if r.is_ok() { "Copied to clipboard." } else { "Failed to copy to clipboard." });
    }

    /// Open an entry label: a file path, or "<archive>|<name inside>" (the crash restore).
    pub fn open_label(&mut self, line: &str) {
        let line = line.to_string();
        match line.split_once('|') {
            Some((arch, name)) => {
                self.open_path(Path::new(arch));
                let pos = self.playlist.as_ref().and_then(|pl| {
                    pl.iter().position(|e| matches!(e, Entry::Zip { name: n, .. } if n == name))
                });
                if let Some(i) = pos {
                    self.go_to(i);
                }
            }
            None => self.open_path(Path::new(&line)),
        }
    }

    /// This window as the session file records it (None before it has a window and image).
    /// The file on disk behind the current image (the archive, for an image inside one).
    pub fn cur_fs_path(&self) -> Option<PathBuf> {
        self.cur_entry().map(|e| e.fs_path().to_path_buf())
    }

    pub fn win_state(&self) -> Option<crate::backup::WinState> {
        let w = self.window.as_ref()?;
        // a window still loading its first image has no label yet
        let label = self.cur_entry().map(|e| e.label()).unwrap_or_default();
        let (x, y, gw, gh) = self.geom.or_else(|| {
            let p = w.outer_position().ok()?;
            let s = w.inner_size();
            Some((p.x, p.y, s.width, s.height))
        })?;
        Some(crate::backup::WinState { x, y, w: gw, h: gh, max: self.was_max, fs: self.fullscreen, label })
    }

    fn reload_config(&mut self) {
        self.cfg = Config::load();
        self.view.user_zoom = None;
        self.view.pan_reset = true;
        self.invalidate();
        self.msg("Settings reloaded.");
    }

    // ---------- drawing ----------

    fn update_title(&mut self) {
        let Some(w) = self.window.clone() else { return };
        let t = match &self.playlist {
            Some(pl) if !pl.entries.is_empty() => {
                let Some(e) = pl.get(pl.index) else { return };
                let dims = self
                    .current
                    .as_ref()
                    .filter(|c| &c.0 == e)
                    .map(|c| format!(" - {}x{}", c.1.orig_w, c.1.orig_h))
                    .unwrap_or_default();
                let z = self.layout.map(|l| format!(" - {:.0}%", l.z * 100.0)).unwrap_or_default();
                format!("{} - [{}/{}]{}{} - {}", e.name(), pl.index + 1, pl.entries.len(), dims, z, crate::config::app_title())
            }
            _ => crate::config::app_title().to_string(),
        };
        if t != self.last_title {
            w.set_title(&t);
            self.last_title = t;
        }
    }

    /// The info card: title (file name) and sections of label/value rows.
    fn info_card(&self) -> Option<(String, Vec<Vec<crate::ui::Row>>)> {
        use crate::ui::Row;
        let row = |k: &str, v: String, mono: bool| Row { key: k.to_string(), value: v, mono };
        let pl = self.playlist.as_ref()?;
        let e = pl.get(pl.index)?;
        let mut secs = vec![vec![
            row("Folder", e.fs_path().parent().map(|p| p.display().to_string()).unwrap_or_default(), false),
            row("Index", format!("{} / {}", pl.index + 1, pl.entries.len()), true),
        ]];
        if let Some((ce, d)) = &self.current {
            if ce == e {
                let mut img = vec![
                    row("Dimensions", format!("{} × {}", d.orig_w, d.orig_h), true),
                    row("Format", if d.frame_count() > 1 { format!("{}, {} frames", d.format, d.frame_count()) } else { d.format.to_string() }, false),
                    row("File size", fmt_size(d.file_size), true),
                ];
                if let Some(t) = d.modified {
                    img.push(row("Modified", fmt_time(t), true));
                }
                if let Some(l) = self.layout {
                    img.push(row("Zoom", format!("{:.1}%", l.z * 100.0), true));
                }
                img.push(row("Rotation", format!("{}°", self.view.rotation as u32 * 90), true));
                secs.push(img);
                if !d.exif.is_empty() {
                    secs.push(d.exif.iter().map(|(k, v)| row(k, v.clone(), false)).collect());
                }
            }
        }
        Some((e.name(), secs))
    }

    fn info_lines(&self) -> Vec<String> {
        let mut v = Vec::new();
        let Some(pl) = &self.playlist else { return v };
        let Some(e) = pl.get(pl.index) else { return v };
        v.push(format!("File Name: {}", e.name()));
        v.push(format!("Path: {}", e.fs_path().display()));
        v.push(format!("Index: {} / {}", pl.index + 1, pl.entries.len()));
        if let Some((ce, d)) = &self.current {
            if ce == e {
                let frames = if d.frame_count() > 1 { format!("  {} frames", d.frame_count()) } else { String::new() };
                v.push(format!("Image Size: {} x {}  {}{}", d.orig_w, d.orig_h, d.format, frames));
                v.push(format!("File Size: {}", fmt_size(d.file_size)));
                if let Some(t) = d.modified {
                    v.push(format!("Date Modified: {}", fmt_time(t)));
                }
                if let Some(l) = self.layout {
                    v.push(format!("Zoom: {:.1}%   Rotation: {}°", l.z * 100.0, self.view.rotation as u32 * 90));
                }
                if !d.exif.is_empty() {
                    v.push(String::new());
                    for (k, val) in &d.exif {
                        v.push(format!("{k}: {val}"));
                    }
                }
            }
        }
        v
    }

    /// The GPU setting, with the ARKIMAGE_GPU=0 test override (never saved).
    /// Windows 10: never while the window glass shows (one window open). The window switches
    /// to the GPU once the glass has faded out, when a second window opens.
    /// Windows 11 shows the glass through the GPU's frame (see `clear_under`).
    fn gpu_wanted(&self) -> bool {
        let glass = !glass_on_gpu() && (self.glass_on || self.glass_loaded || !self.glass_known) && std::env::var_os("ARKIMAGE_GPU_SELFTEST").is_none();
        if !self.cfg.gpu || glass || std::env::var("ARKIMAGE_GPU").as_deref() == Ok("0") {
            return false;
        }
        if !crate::gpu::ready() {
            crate::gpu::start();
            return false;
        }
        !self.too_big_for_gpu()
    }

    /// The image shown has a side past the GPU's texture limit (16,384 px on Apple
    /// silicon): this window draws it with the processor at full size rather than shrink
    /// it to fit, and goes back to the GPU at the next image that fits.
    fn too_big_for_gpu(&self) -> bool {
        let Some((_, d)) = &self.current else { return false };
        let lim = crate::gpu::get().map(|g| g.max_tex()).unwrap_or(u32::MAX);
        d.lottie.is_none() && (d.orig_w > lim || d.orig_h > lim)
    }

    /// The processor's window surface (softbuffer): at start without a GPU, or after the
    /// GPU path failed or was turned off.
    fn cpu_surface(&mut self) {
        let Some(win) = self.window.clone() else { return };
        self.gpu = None;
        // a covered GPU window is cloaked until its next GPU frame, which never comes on
        // the processor path: show it now. Why: after the GPU went off, 18 of 20 covered
        // windows stayed cloaked, and a raised window showed nothing and took no input.
        #[cfg(windows)]
        self.uncloak("processor drawing");
        let ctx = softbuffer::Context::new(win.clone()).expect("softbuffer context");
        let surface = softbuffer::Surface::new(&ctx, win.clone()).expect("softbuffer surface");
        // the GPU's layer would stay under this one with its last frame (see mac.rs)
        #[cfg(target_os = "macos")]
        crate::trace(&format!("stale layers removed: {}", crate::mac::drop_stale_layers(&win)));
        self._context = Some(ctx);
        self.surface = Some(surface);
        self.last_frame.clear();
        self.last_key = None;
        self.base = None;
        self.scaled = None;
        // the GPU copies are gone or unusable here: decoders keep RAM copies from now on,
        // images that lived on the GPU are dropped from the cache, and the one shown is
        // decoded again (its thumbnail stays on screen meanwhile)
        crate::gpu::DECODE_TO_GPU.store(false, Ordering::Relaxed);
        // turned off on purpose, the card still works: the image shown comes back from
        // its texture instead of a decode from disk
        let back = self.read_back_current();
        self.cache.borrow_mut().retain(|_, d| d.frames.iter().all(|f| f.gpu.is_none()));
        self.base_tex = None;
        if let Some((e, d)) = back {
            self.cache.borrow_mut().insert(e.clone(), d.clone());
            self.set_current(e, d);
        } else if let Some(e) = self.cur_entry() {
            self.request(e);
        }
    }

    /// The shown image read back from its GPU textures, as a RAM decode: None when the
    /// card is gone, the texture was shrunk to fit, or it is a Lottie.
    fn read_back_current(&self) -> Option<(Entry, Arc<Decoded>)> {
        if std::env::var_os("ARKIMAGE_NO_READBACK").is_some() {
            return None;
        }
        let (e, d) = self.current.clone()?;
        if d.lottie.is_some() || d.frames.iter().any(|f| f.gpu.as_ref().is_none_or(|t| t.shrink > 1.0)) {
            return None;
        }
        let t0 = Instant::now();
        let mut frames = Vec::with_capacity(d.frames.len());
        for f in &d.frames {
            let img = crate::gpu::read_tex(f.gpu.as_ref()?)?;
            frames.push(decode::Frame { img: Arc::new(img), delay_ms: f.delay_ms, gpu: None });
        }
        crate::trace(&format!("gpu off: {} read back from the card in {} ms", e.name(), t0.elapsed().as_millis()));
        Some((e, Arc::new(Decoded { frames, format: d.format.clone(), file_size: d.file_size, modified: d.modified, exif: d.exif.clone(), orig_w: d.orig_w, orig_h: d.orig_h, orient: d.orient, lottie: None })))
    }

    /// Test hook ARKIMAGE_GPU_SELFTEST: the GPU's full-quality shrink against the
    /// processor's, per kernel and preset, on the current image; prints and exits.
    fn gpu_selftest(&mut self) {
        let Some(base) = self.base.clone() else { return };
        // the base is a thumbnail when the image lives on the GPU: test on the full image
        let base = match self.base_tex.as_ref().and_then(|t| crate::gpu::read_tex(t)) {
            Some(full) => Arc::new(full),
            None => base,
        };
        let (bw, bh) = base.dimensions();
        let mut user = self.cfg.filter_presets.clone();
        let mut presets = crate::filters::builtins();
        presets.append(&mut user);
        // every kernel, with and without sharpening
        for k in 2..=21u8 {
            presets.push(crate::filters::Preset { name: format!("kernel {k}"), kernel: k, amount: 0, radius: 100, threshold: 0, halo: 0, grain: 0 });
            presets.push(crate::filters::Preset { name: format!("kernel {k} sharp"), kernel: k, amount: 150, radius: 150, threshold: 3, halo: 0, grain: 12 });
            presets.push(crate::filters::Preset { name: format!("kernel {k} clamp"), kernel: k, amount: 0, radius: 100, threshold: 0, halo: 50, grain: 0 });
        }
        let interp = self.cfg.interp;
        for z in [0.29f64, 0.5, 0.11, 1.7] {
            let (sw, sh) = (((bw as f64 * z).round() as u32).max(1), ((bh as f64 * z).round() as u32).max(1));
            for (i, p) in presets.iter().enumerate() {
                let t0 = Instant::now();
                let cpu = self.scale_with_preset(&base, sw, sh);
                let tc = t0.elapsed();
                let q = crate::gpu::Hq {
                    key: 0xC0FFEE ^ i as u64 ^ (sw as u64) << 32,
                    w: sw,
                    h: sh,
                    kernel: p.resize_code(interp),
                    amount: p.amount as f32 / 100.0,
                    sigma: p.radius as f32 / 100.0,
                    threshold: p.threshold,
                    halo: p.halo_f(),
                    grain: p.grain,
                    x: 0,
                    y: 0,
                    xf: Default::default(),
                    crop: None,
                };
                // the processor uses the selected preset; set it for this case
                let _ = &cpu;
                // the processor's own path for this preset
                let cpu = {
                    let mut img = render::resize_h(&base, sw, sh, p.resize_code(interp), p.halo_f());
                    render::sharpen(&mut img, p.amount as f32 / 100.0, p.radius as f32 / 100.0, p.threshold);
                    render::smooth_grain(&mut img, p.grain);
                    img
                };
                let t1 = Instant::now();
                let gpu = self.gpu.as_mut().map(|g| g.hq_readback(self.base_gen as u64, &base, &q)).unwrap_or_default();
                let tg = t1.elapsed();
                let mut hist = [0u64; 256];
                for (k, (a, b)) in cpu.as_raw().iter().zip(gpu.iter()).enumerate() {
                    if k % 4 != 3 {
                        hist[(*a as i32 - *b as i32).unsigned_abs() as usize] += 1;
                    }
                }
                let n: u64 = hist.iter().sum();
                let max = hist.iter().rposition(|&c| c > 0).unwrap_or(0);
                if max > 2 {
                    let over: u64 = hist[3..].iter().sum();
                    // the first few: position, channel, both values
                    let mut ex = Vec::new();
                    for (k, (a, b)) in cpu.as_raw().iter().zip(gpu.iter()).enumerate() {
                        if k % 4 != 3 && a.abs_diff(*b) > 2 && ex.len() < 4 {
                            let px = k / 4;
                            ex.push(format!("({},{}) c{} cpu {} gpu {}", px % sw as usize, px / sw as usize, k % 4, a, b));
                        }
                    }
                    // where they lie: the box around them, and how many sit on the image border
                    let (mut x0, mut y0, mut x1, mut y1, mut edge) = (usize::MAX, usize::MAX, 0, 0, 0u64);
                    for (k, (a, b)) in cpu.as_raw().iter().zip(gpu.iter()).enumerate() {
                        if k % 4 != 3 && a.abs_diff(*b) > 2 {
                            let (x, y) = (k / 4 % sw as usize, k / 4 / sw as usize);
                            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
                            if x < 2 || y < 2 || x + 2 >= sw as usize || y + 2 >= sh as usize {
                                edge += 1;
                            }
                        }
                    }
                    eprintln!("selftest   over 2: {over} values in x {x0}-{x1} y {y0}-{y1}, {edge} on the 2 px border; {}", ex.join("; "));
                }
                let le = |l: usize| 100.0 * hist[..=l].iter().sum::<u64>() as f64 / n.max(1) as f64;
                eprintln!(
                    "selftest z={z} {sw}x{sh} preset {i} {:?} kernel {}: <=0 {:.2}% <=1 {:.3}% <=2 {:.3}% max {max}  cpu {:.0} ms gpu {:.0} ms",
                    p.name,
                    p.resize_code(interp),
                    le(0),
                    le(1),
                    le(2),
                    tc.as_secs_f64() * 1000.0,
                    tg.as_secs_f64() * 1000.0
                );
            }
        }
        // the GPU path's band decode against the processor path's decode of the same file
        // (the processor path, not the image crate: their JPEG decoders differ by up to 5)
        if let Some(e) = self.cur_entry() {
            if let Ok(d) = decode::decode(&e, self.cfg.exif_rotate, false) {
                {
                    let img = d.frames[0].img.clone();
                    let mut max = 0u8;
                    let mut over1 = 0u64;
                    for (k, (a, b)) in img.as_raw().iter().zip(base.as_raw().iter()).enumerate() {
                        if k % 4 != 3 {
                            let d = a.abs_diff(*b);
                            max = max.max(d);
                            over1 += (d > 1) as u64;
                        }
                    }
                    eprintln!("selftest decoder: GPU texture vs processor decode {}x{}: max {max}, over 1: {over1} of {}", img.width(), img.height(), img.as_raw().len() / 4 * 3);
                }
            }
        }
        // the view transform: rotations, flips, Negative, Gamma, with Soften+Sharpen
        let p = crate::filters::builtins()[2].clone();
        let xfs = [
            (1u8, false, false, false, false),
            (2, false, false, false, false),
            (3, false, false, false, false),
            (0, true, false, false, false),
            (0, false, true, false, false),
            (1, true, false, false, false),
            (0, false, false, true, false),
            (0, false, false, false, true),
            (3, false, true, true, true),
        ];
        for (n, &(rot, fh, fv, neg, gam)) in xfs.iter().enumerate() {
            let xf = crate::gpu::Xform { rot, flip_h: fh, flip_v: fv, negative: neg, gamma: gam };
            let shown = decode::transform(&base, rot, fh, fv, neg, gam);
            let z = 0.29;
            let (sw, sh) = (((shown.width() as f64 * z).round() as u32).max(1), ((shown.height() as f64 * z).round() as u32).max(1));
            let mut cpu = render::resize_h(&shown, sw, sh, p.resize_code(interp), p.halo_f());
            render::sharpen(&mut cpu, p.amount as f32 / 100.0, p.radius as f32 / 100.0, p.threshold);
            render::smooth_grain(&mut cpu, p.grain);
            let q = crate::gpu::Hq { key: 0xBEEF ^ n as u64, w: sw, h: sh, kernel: p.resize_code(interp), amount: p.amount as f32 / 100.0, sigma: p.radius as f32 / 100.0, threshold: p.threshold, halo: p.halo_f(), grain: p.grain, x: 0, y: 0, xf, crop: None };
            let raw = self.gpu.as_mut().map(|g| g.hq_readback(self.base_gen as u64, &base, &q)).unwrap_or_default();
            let (uw, uh) = if rot % 2 == 1 { (sh, sw) } else { (sw, sh) };
            let Some(un) = RgbaImage::from_raw(uw, uh, raw) else { eprintln!("selftest xf {xf:?}: readback failed"); continue };
            // the GPU copy is unrotated: turn it as the layer shader does, to compare
            let gpu = decode::transform(&Arc::new(un), rot, fh, fv, false, false);
            let mut max = 0u8;
            let mut over1 = 0u64;
            for (k, (a, b)) in cpu.as_raw().iter().zip(gpu.as_raw().iter()).enumerate() {
                if k % 4 != 3 {
                    let d = a.abs_diff(*b);
                    max = max.max(d);
                    if d > 1 {
                        over1 += 1;
                    }
                }
            }
            eprintln!("selftest xf {xf:?}: size {}x{} vs {}x{}, max {max}, over 1: {over1}", cpu.width(), cpu.height(), gpu.width(), gpu.height());
        }
        std::process::exit(0);
    }

    /// Draw the animation row alone into `rows` (the window's rows y0..y1, `w` wide, of a
    /// window `h` tall): holes, then the row. True if it landed on exactly those rows.
    fn draw_anim_band(&mut self, rows: &mut [u32], w: usize, y0: usize, y1: usize, h: usize) -> bool {
        let Some(mut t) = self.text.borrow_mut().take() else { return false };
        let hover_fx = self.hover_fx.clone();
        let anim_fmt = self.anim_format();
        let st = chrome::State {
            sf: self.sf(),
            title: "",
            show_top: false,
            show_bottom: true,
            maximized: false,
            lock_bottom: self.cfg.lock_bottom,
            hover_fx: &hover_fx,
            tip_fx: &[],
            info_on: false,
            index: self.index(),
            len: self.len(),
            anim: self.anim_frames().map(|n| (self.frame_idx.min(n - 1), n)),
            anim_fmt: &anim_fmt,
            anim_speed: self.anim_speed,
            anim_fps: self.anim_fps(),
            page_drag: None,
            cursor: (0.0, 0.0),
            archive: false,
            rtl: false,
            flip_h: false,
            flip_v: false,
        };
        rows.fill(render::HOLE);
        let mut c = Canvas { buf: rows, w, h: y1 - y0 };
        let mut hits = Vec::new();
        let band = chrome::draw_anim_row(&mut c, &mut t, &st, &mut hits, h as f32, y0 as f32);
        *self.text.borrow_mut() = Some(t);
        band == Some((y0, y1))
    }

    /// The GPU path: the interface on the processor with holes, the image on the GPU.
    fn render_gpu(&mut self, w: u32, h: u32) {
        if std::env::var_os("ARKIMAGE_GPU_SELFTEST").is_some() && self.displaying_current() {
            self.ensure_base();
            self.gpu_selftest();
        }
        let n = (w * h) as usize;
        let mut buf = std::mem::take(&mut self.gpu_buf);
        let (wu, hu) = (w as usize, h as usize);
        // an animation frame alone: redraw only the animation row (counter and track); the
        // rest of the interface and the image placement stay as last drawn. Measured on a
        // 3420x2148 window: the full interface took 6% CPU at 30 frames a second and the
        // change scan another 4%.
        let fast = !self.ui_dirty && buf.len() == n && self.gpu_img.is_some() && self.gpu_slide.is_none() && self.gpu_hq.is_none();
        self.ui_dirty = false;
        let mut rows = None;
        if let (true, Some((y0, y1))) = (fast, self.anim_band) {
            self.ensure_base();
            // (0, 0): no animation row on screen (bar hidden); nothing in the interface
            // follows the frame
            if y0 == y1 || self.draw_anim_band(&mut buf[y0 * wu..y1 * wu], wu, y0, y1, hu) {
                // the new frame is the layer a slide starts from, as draw() marks it
                self.gpu_settle = self.cfg.slide_ms > 0;
                rows = Some((y0, y1));
                crate::trace("anim row only");
            }
        }
        if rows.is_none() {
            buf.resize(n, 0);
            self.gpu_img = None;
            self.gpu_hq = None;
            self.gpu_slide = None;
            self.gpu_settle = false;
            self.gpu_motion = 0.0;
            {
                let mut c = Canvas { buf: &mut buf, w: wu, h: hu };
                crate::trace("draw start");
                crate::chrome::reset_anim_band();
                self.draw(&mut c);
            }
            crate::trace("draw end");
            // the animation row may be redrawn alone only if, drawn alone, it matches what
            // the full draw left in its rows
            let was = self.anim_band.is_some();
            self.anim_band = None;
            let band = crate::chrome::last_anim_band();
            if band.is_none() && self.gpu_img.is_some() && self.gpu_slide.is_none() {
                self.anim_band = Some((0, 0));
            }
            if let Some((y0, y1)) = band.filter(|&(a, b)| a < b && b <= hu) {
                if self.gpu_img.is_some() && self.gpu_slide.is_none() {
                    let mut tmp = vec![0u32; (y1 - y0) * wu];
                    if self.draw_anim_band(&mut tmp, wu, y0, y1, hu) && tmp[..] == buf[y0 * wu..y1 * wu] {
                        self.anim_band = Some((y0, y1));
                    }
                }
            }
            if was != self.anim_band.is_some() {
                crate::trace(&format!("anim row alone: {}", self.anim_band.is_some()));
            }
        }
        let sf = self.sf();
        let glass = self.glass_prepare();
        let bg_alpha = if glass { self.glass_bg_alpha() } else { 1.0 };
        if let Some(g) = &mut self.gpu {
            g.set_see_through(glass);
        }
        let base = self.base.clone();
        let image = match (&self.gpu_img, &base) {
            (Some((ox, oy, z, smooth)), Some(b)) => Some(crate::gpu::ImageDraw { full_w: self.gpu_full_w(b), tex: self.base_tex.clone(), xf: self.gpu_xf(), key: self.base_gen as u64, img: b, ox: *ox, oy: *oy, z: *z, smooth: *smooth }),
            _ => None,
        };
        let frame = crate::gpu::Frame {
            hq: self.gpu_hq,
            ui: &buf,
            w,
            h,
            image,
            bg: self.cfg.bg_color,
            bg_alpha,
            checker: self.cfg.transparent_grid,
            radii: [crate::chrome::GLASS_BLUR * sf, crate::ui::CARD_BLUR * sf / 3.0, 12.0 * sf],
            lens: crate::chrome::bar_lens(w as f32, h as f32, sf),
            slide_old: self.gpu_slide,
            motion: if self.gpu_slide.is_some() { self.gpu_motion } else { 0.0 },
            settle: self.gpu_settle,
            rows,
        };
        crate::trace("scan end");
        let used = self.base_tex.as_ref().map(|t| t.bytes).unwrap_or(0);
        let focused = self.window.as_ref().is_some_and(|w| w.has_focus());
        // full-size image textures of all windows together: at most 1 GB. A window past it
        // keeps its screen-sized sharp copy, so it still shows sharp when raised. Why: with
        // the cache size (4 GB on 64 GB) 70 windows used nearly 10 GB of graphics memory.
        let budget = crate::config::cache_mb().min(1024) << 20;
        if let Some(g) = &mut self.gpu {
            g.note_use(used, focused, budget);
        }
        // a panic here would abort the whole app (it runs inside AppKit's callbacks): catch
        // it, and let this window carry on with the processor
        let res = self.gpu.as_mut().map(|g| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| g.render(&frame))).unwrap_or_else(|_| {
                crate::trace("gpu: frame panicked; processor drawing for this window");
                Err(crate::gpu::Fail::Lost)
            })
        });
        drop(frame);
        // a background window redrew (a decode arrived, a sharp copy finished): give the
        // frame layers back again. Without this, 60 windows crept from 1,797 MB to 2,309 MB.
        if !self.look_ahead {
            if self.gpu.as_mut().is_some_and(|g| g.idle()) {
                self.request_redraw();
            }
        }
        // the interface buffer too, in RAM (one window-sized u32 buffer each)
        self.gpu_buf = if self.look_ahead { buf } else { Vec::new() };
        match res {
            Some(Ok(())) => {
                self.unpainted = None;
                crate::trace("present");
                #[cfg(windows)]
                self.uncloak("after its first frame");
                self.reveal_if_ready(false);
            }
            Some(Err(crate::gpu::Fail::Skip)) | None => {}
            // the same state the covered check reads: covered now, not at the next check
            // half a second later (meanwhile the repaint failsafe asked again 4 times a
            // second, and 100 covered windows drew 100 frames a second at idle)
            Some(Err(crate::gpu::Fail::Occluded)) => {
                // Windows: a cloaked window reports occluded itself. Only the window check
                // decides: re-covering on this report kept a raised window cloaked for good.
                #[cfg(windows)]
                {
                    let covered = self.window.as_ref().is_some_and(|w| w.is_minimized() == Some(true) || covered_now(w));
                    if covered {
                        self.set_covered(true);
                    } else {
                        self.uncloak("frame occluded, window not covered");
                    }
                }
                #[cfg(not(windows))]
                self.set_covered(true);
            }
            Some(Err(crate::gpu::Fail::Lost)) => {
                // the GPU is gone: this window carries on with the processor
                crate::trace("gpu lost: processor drawing");
                self.cpu_surface();
                self.request_redraw();
            }
        }
        self.update_title();
    }

    fn render(&mut self) {
        let Some(win) = self.window.clone() else { return };
        let sz = win.inner_size();
        let (w, h) = (sz.width.max(1), sz.height.max(1));
        // Settings > Image Processing > Use GPU acceleration: switch this window's path
        if self.gpu_wanted() != self.gpu_cfg {
            self.gpu_cfg = self.gpu_wanted();
            if self.gpu_cfg {
                if let Some(g) = crate::gpu::GpuWin::new(win.clone()) {
                    self.gpu = Some(g);
                    crate::gpu::DECODE_TO_GPU.store(true, Ordering::Relaxed);
                    self.surface = None;
                    self._context = None;
                    self.base = None;
                }
            } else if self.gpu.is_some() {
                self.cpu_surface();
            }
        }
        if self.gpu.is_some() {
            if self.occluded {
                // nothing to show; the uncovering redraws
                return;
            }
            self.render_gpu(w, h);
            // after the GPU's first frame, never before it: the window was empty in between
            #[cfg(windows)]
            if self.gpu.is_some() && self.unpainted.is_none() && (self.glass_on || self.glass_loaded) && self.under != Some((w, h)) {
                self.under = clear_under(&win, w, h).then_some((w, h));
                crate::trace(&format!("window surface cleared under the GPU: {:?}", self.under));
            }
            return;
        }
        self.under = None;
        let Some(mut surface) = self.surface.take() else { return };
        if surface.resize(NonZeroU32::new(w).unwrap(), NonZeroU32::new(h).unwrap()).is_ok() {
            if let Ok(mut buf) = surface.buffer_mut() {
                {
                    let glass = self.glass_prepare();
                    let mut c = Canvas { buf: &mut buf, w: w as usize, h: h as usize };
                    crate::trace("draw start");
                    self.draw(&mut c);
                    if glass {
                        self.glass_finish(c.buf);
                    }
                }
                let ok = buf.present().is_ok();
                crate::trace("present");
                if ok {
                    self.unpainted = None;
                    self.surface = Some(surface);
                    self.reveal_if_ready(false);
                    self.update_title();
                    return;
                }
            }
        }
        self.surface = Some(surface);
        self.update_title();
    }

    /// Uncloak a new window after a presented frame that holds its image (or shows that
    /// there is none: no file, a failed decode, the grid), or once REVEAL_WAIT has passed
    /// (`force`).
    fn reveal_if_ready(&mut self, force: bool) {
        if self.reveal_by.is_none() {
            return;
        }
        let ready = force
            || self.base.is_some()
            || self.picker.open
            || match self.cur_entry() {
                None => true,
                Some(e) => self.failed.borrow().contains_key(&e),
            };
        if !ready {
            return;
        }
        let waited = REVEAL_WAIT.saturating_sub(self.reveal_by.map(|t| t.saturating_duration_since(Instant::now())).unwrap_or_default());
        crate::trace(&format!("reveal after {} ms{}", waited.as_millis(), if force { " (timed out)" } else { "" }));
        self.reveal_by = None;
        if let Some(w) = self.window.clone() {
            cloak(&w, false);
        }
    }

    fn draw(&mut self, c: &mut Canvas) {
        // Grid open with its background cached: skip the viewer entirely.
        if self.picker.open && self.picker.bg_dims == (c.w, c.h) && self.picker.bg.len() == c.buf.len() {
            let sf = self.sf();
            let mut t = self.text.borrow_mut().take();
            if let Some(pl) = &self.playlist {
                let cache = &self.cache;
                let mc = |e: &Entry| cache.borrow().get(e).map(|d| d.frames[0].img.clone());
                self.picker.draw(c, t.as_mut(), pl, pl.index, sf, &self.thumb_jobs, &mc);
            }
            *self.text.borrow_mut() = t;
            if self.picker.bar_anim {
                self.request_redraw();
            }
            return;
        }
        let on_gpu = self.gpu.is_some();
        if on_gpu {
            // everything starts as a hole: the GPU draws background and image under it
            c.fill(crate::render::HOLE);
        } else if self.glass_loaded {
            crate::render::GLASS_BG.store(self.cfg.bg_color, std::sync::atomic::Ordering::Relaxed);
            c.fill(crate::render::GLASS);
        } else {
            c.fill(self.cfg.bg_color);
        }
        self.ensure_base();
        let bg = self.cfg.bg_color;
        let checker = self.cfg.transparent_grid;
        // a slide in progress: drop it if the window changed size, start it once the new
        // image is ready, end it after slide_ms
        if self.slide.as_ref().is_some_and(|s| s.w != c.w || s.h != c.h) || self.cfg.slide_ms == 0 {
            self.slide = None;
        }
        let ready = self.displaying_current();
        let mut slide_at: Option<(f64, i64)> = None;
        if let Some(s) = &mut self.slide {
            if s.start.is_none() && ready {
                s.start = Some(Instant::now());
            }
            if let Some(t0) = s.start {
                let t = (t0.elapsed().as_secs_f64() * 1000.0 / self.cfg.slide_ms as f64).min(1.0);
                if t >= 1.0 {
                    self.slide = None;
                } else {
                    // ease-out cubic: leaves fast, lands soft
                    let e = 1.0 - (1.0 - t).powi(3);
                    let w = c.w as f64;
                    let d = s.dir as f64;
                    slide_at = Some((d * w * (1.0 - e), (-d * w * e).round() as i64));
                    // GPU motion blur: the distance moved over one frame (the ease's speed,
                    // 3 (1 - t)^2, times the frame time), smeared over half of it each way
                    // of the frame's position, so a fast start blurs and the landing is sharp
                    // a first frame has no previous one: count one 60 Hz frame (measured: an
                    // old timestamp gave a 349 px smear on the first frame)
                    let since = self.slide_drawn.elapsed().as_secs_f64();
                    let frame_ms = if since > 0.05 { 16.7 } else { since.max(0.004) * 1000.0 };
                    // a page that entered a running slide blurs as at its own start
                    let te = s.entered.map_or(t, |at| (at.elapsed().as_secs_f64() * 1000.0 / self.cfg.slide_ms as f64).min(t));
                    let per_frame = w * 3.0 * (1.0 - te).powi(2) * frame_ms / self.cfg.slide_ms as f64;
                    self.gpu_motion = (per_frame * 0.5 * 0.5) as f32;
                    crate::trace(&format!("slide motion blur {:.1} px", self.gpu_motion));
                }
            }
        }
        if let (Some((_, dx_old)), Some(s)) = (slide_at, &self.slide) {
            if on_gpu {
                self.gpu_slide = Some(dx_old as f64);
            } else {
                shift_rows(c, &s.old, dx_old);
            }
        }
        if let Some(l) = self.compute_layout(c.w as f64, c.h as f64).filter(|_| on_gpu) {
            // the GPU draws the image; slides and pinch zoom move it there
            let dx_new = slide_at.map(|s| s.0).unwrap_or(0.0);
            let smooth = self.pinch_at.is_some() || self.preset().smooth();
            self.gpu_img = Some((l.ox + dx_new, l.oy, l.z, smooth));
            // settled: the full-quality shrink (and sharpening), as the processor does it
            let preset = self.preset();
            let filtered = (preset.amount > 0 || preset.grain > 0 || preset.enlarges(self.cfg.interp)) && preset.smooth();
            // up to 500%; past 40 MP only the part on screen is filtered (screen space)
            let zoom_ok = self.filter_zoom_ok(&l);
            let crop = (l.z > 1.001 && filtered && zoom_ok).then(|| view_crop(&l, c.w as f64, c.h as f64)).flatten();
            let up_sharp = filtered && zoom_ok && (crop.is_some() || l.sw * l.sh <= 40e6);
            // a playing animation draws its frames from their mipmaps: the full-quality
            // shrink for every frame cost 38% CPU on a 30 fps Lottie
            let playing = self.next_frame_at.is_some();
            if slide_at.is_none() && self.pinch_at.is_none() && !playing && (l.z < 0.999 || (l.z > 1.001 && up_sharp)) {
                let (mut sw, mut sh) = ((l.sw.round() as u32).max(1), (l.sh.round() as u32).max(1));
                let (mut hx, mut hy) = (l.ox.round() as i64, l.oy.round() as i64);
                let mut fp = preset.fingerprint(self.cfg.interp);
                let xf = self.gpu_xf();
                let xk = xf.rot as u64 | (xf.flip_h as u64) << 2 | (xf.flip_v as u64) << 3 | (xf.negative as u64) << 4 | (xf.gamma as u64) << 5;
                // screen space: the on-screen part, in unrotated image px
                let mut src_crop = None;
                if let Some(v) = crop {
                    let (bw, bh) = (l.sw / l.z, l.sh / l.z);
                    src_crop = Some(xf.unrotate_rect(v.sx0, v.sy0, v.sx1, v.sy1, bw, bh));
                    (sw, sh, hx, hy) = (v.w, v.h, v.x, v.y);
                    fp ^= (v.sx0 as u64).wrapping_mul(0x9E37_79B1) ^ (v.sy0 as u64).rotate_left(29) ^ 0xC809;
                }
                let key = (self.base_gen as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (sw as u64) << 40 ^ (sh as u64) << 20 ^ fp.rotate_left(7) ^ xk << 58;
                self.gpu_hq = Some(crate::gpu::Hq {
                    key,
                    w: sw,
                    h: sh,
                    kernel: preset.resize_code(self.cfg.interp),
                    amount: preset.amount as f32 / 100.0,
                    sigma: preset.radius as f32 / 100.0,
                    threshold: preset.threshold,
                    halo: preset.halo_f(),
                    grain: preset.grain,
                    x: hx,
                    y: hy,
                    xf,
                    crop: src_crop,
                });
            }
            if slide_at.is_some() {
                self.slide_drawn = Instant::now();
            }
            let key = (self.base_gen as u64, l.ox.to_bits(), l.oy.to_bits(), l.z.to_bits(), c.w, c.h);
            if self.cfg.slide_ms > 0 && ready && self.pinch_at.is_none() && slide_at.is_none() && self.last_key != Some(key) {
                // the GPU keeps the settled layer; this only marks that one exists
                self.gpu_settle = true;
                self.last_frame.clear();
                self.last_frame.push(0);
                self.last_key = Some(key);
            }
        } else if let Some(l) = self.compute_layout(c.w as f64, c.h as f64) {
            let base = self.base.clone().unwrap();
            let preset = self.preset();
            if let Some((dx_new, _)) = slide_at {
                // during the slide: sample only the visible pixels, no filters (as pinch zoom)
                render::blit_sample(c, &base, l.ox + dx_new, l.oy, l.z, true, bg, checker);
                // the GPU's slide motion blur, on the processor (a lone window draws here)
                if self.gpu_motion > 1.0 {
                    let t0 = Instant::now();
                    // the old image slides out at the same height, sized for this window
                    let (y0, y1) = (l.oy.floor().max(0.0) as usize, (l.oy + l.sh).ceil().max(0.0) as usize);
                    let (o0, o1) = self.slide.as_ref().map(|s| (s.oy0, s.oy1)).unwrap_or((y0, y1));
                    render::motion_blur(c, self.gpu_motion, y0.min(o0), y1.max(o1));
                    crate::trace(&format!("cpu motion blur {:.1} px in {:.1} ms", self.gpu_motion, t0.elapsed().as_secs_f64() * 1000.0));
                }
                self.slide_drawn = Instant::now();
            } else {
            // Enlarged images go through the resize path too when the preset sharpens,
            // up to 4x and 40 MP; past that, per-pixel sampling (no sharpening).
            let filtered = (preset.amount > 0 || preset.grain > 0 || preset.enlarges(self.cfg.interp)) && preset.smooth();
            // up to 500%; past 40 MP only the part on screen is filtered (screen space)
            let zoom_ok = self.filter_zoom_ok(&l);
            let crop = (l.z > 1.001 && filtered && zoom_ok).then(|| view_crop(&l, c.w as f64, c.h as f64)).flatten();
            let up_sharp = filtered && zoom_ok && (crop.is_some() || l.sw * l.sh <= 40e6);
            if let (Some(v), true) = (crop, self.pinch_at.is_none()) {
                let fp = preset.fingerprint(self.cfg.interp) ^ (v.sx0 as u64).wrapping_mul(0x9E37_79B1) ^ (v.sy0 as u64).rotate_left(29) ^ 0xC809;
                let key = (self.base_gen, v.w, v.h, fp);
                if self.scaled.as_ref().map(|s| s.0) != Some(key) {
                    let part = image::imageops::crop_imm(&*base, v.sx0 as u32, v.sy0 as u32, (v.sx1 - v.sx0) as u32, (v.sy1 - v.sy0) as u32).to_image();
                    let img = self.scale_with_preset(&part, v.w, v.h);
                    self.scaled = Some((key, img));
                    self.scaled_hq = true;
                }
                let img = &self.scaled.as_ref().unwrap().1;
                render::blit(c, img, v.x, v.y, bg, checker);
            } else if self.pinch_at.is_none() && (l.z < 0.999 || (l.z > 1.001 && up_sharp)) {
                let sw = (l.sw.round() as u32).max(1);
                let sh = (l.sh.round() as u32).max(1);
                let key = (self.base_gen, sw, sh, preset.fingerprint(self.cfg.interp));
                // Large images: show a quick downscale first, then refine on the next frame.
                let big = preset.smooth() && base.width() as u64 * base.height() as u64 > 4_000_000;
                if self.scaled.as_ref().map(|s| s.0) != Some(key) {
                    crate::trace("resize start");
                    let img = if big { render::resize(&base, sw, sh, 3) } else { self.scale_with_preset(&base, sw, sh) };
                    self.scaled = Some((key, img));
                    self.scaled_hq = !big;
                    if big {
                        self.request_redraw();
                    }
                    crate::trace("resize end");
                } else if !self.scaled_hq && ready {
                    let img = self.scale_with_preset(&base, sw, sh);
                    self.scaled = Some((key, img));
                    self.scaled_hq = true;
                    crate::trace("refined");
                }
                let img = &self.scaled.as_ref().unwrap().1;
                render::blit(c, img, l.ox.round() as i64, l.oy.round() as i64, bg, checker);
            } else {
                render::blit_sample(c, &base, l.ox, l.oy, l.z, self.pinch_at.is_some() || self.preset().smooth(), bg, checker);
            }
            // keep the settled image layer for the next slide (only when it changed)
            let key = (self.base_gen as u64, l.ox.to_bits(), l.oy.to_bits(), l.z.to_bits(), c.w, c.h);
            if self.cfg.slide_ms > 0 && ready && self.pinch_at.is_none() && self.last_key != Some(key) {
                self.last_frame.clear();
                self.last_frame.extend_from_slice(c.buf);
                self.last_key = Some(key);
            }
            }
        } else {
            self.layout = None;
        }

        let sf = self.window.as_ref().map(|w| w.scale_factor()).unwrap_or(1.0) as f32;
        let px = 15.0 * sf;
        let margin = 12.0 * sf;
        let info = if self.show_info { self.info_card() } else { None };
        let cur = self.cur_entry();
        let failed = cur.as_ref().and_then(|e| self.failed.borrow().get(e).cloned());
        let loading = cur.is_some() && failed.is_none() && !self.displaying_current();
        let name_line = cur.as_ref().map(|e| {
            let z = self.layout.map(|l| format!("  {:.0}%", l.z * 100.0)).unwrap_or_default();
            format!("{}  [{}/{}]{}", e.name(), self.index() + 1, self.len(), z)
        });

        let Some(mut t) = self.text.borrow_mut().take() else { return };
        let (cw, ch) = (c.w as f32, c.h as f32);

        // the "Drop an image" card fades in over 250 ms when it appears
        if self.playlist.is_none() {
            let at = *self.empty_at.get_or_insert_with(Instant::now);
            // the hotkeys card covers it: it fades out as that card fades in (seen through
            // the frost over the window glass, its text stayed readable)
            let own = crate::ui::fade_amount(at, true);
            let a = own * (1.0 - crate::ui::fade_amount(self.help_at, self.show_help));
            let hover = crate::ui::EMPTY_ACTIONS.map(|(id, ..)| self.hover_fx.iter().find(|(k, _)| *k == id).map_or(0.0, |(_, v)| *v));
            let mut rects = Vec::new();
            crate::ui::faded(c, a, |c| rects = crate::ui::empty_card(c, &mut t, cw, ch, sf, hover));
            self.empty_hits = rects.into_iter().zip(crate::ui::EMPTY_ACTIONS).map(|((x0, y0, x1, y1), (id, ..))| chrome::Hit { x0, y0, x1, y1, id }).collect();
            // its own fade-in only; the hotkeys card's fade asks for its own frames
            if own < 1.0 {
                self.request_redraw();
            }
        } else {
            self.empty_at = None;
            self.empty_hits.clear();
        }
        if self.picker.open {
            if let Some(pl) = &self.playlist {
                let cache = &self.cache;
                let mc = |e: &Entry| cache.borrow().get(e).map(|d| d.frames[0].img.clone());
                self.picker.draw(c, Some(&mut t), pl, pl.index, sf, &self.thumb_jobs, &mc);
            }
            *self.text.borrow_mut() = Some(t);
            if self.picker.bar_anim {
                self.request_redraw();
            }
            return;
        }
        if let (Some(m), Some(e)) = (&failed, &cur) {
            let lines = vec!["Can't open the image file".to_string(), e.name(), m.clone()];
            crate::ui::message_card(c, &mut t, sf, &lines, None, true);
        }
        if loading {
            let lines = vec!["Loading…".to_string()];
            crate::ui::message_card(c, &mut t, sf, &lines, Some((-margin, margin)), false);
        }
        // Chrome fades in and out over FADE_SECS: step each bar's opacity toward its target.
        let target = self.chrome_visibility(ch);
        let now = Instant::now();
        let dt = if self.fade_active { now.duration_since(self.fade_last).as_secs_f32() } else { 1.0 / 60.0 };
        self.fade_last = now;
        let step = |a: f32, on: bool| if on { (a + dt / FADE_SECS).min(1.0) } else { (a - dt / FADE_SECS).max(0.0) };
        self.fade = (step(self.fade.0, target.0), step(self.fade.1, target.1));
        let goal = |on: bool| if on { 1.0 } else { 0.0 };
        self.fade_active = self.fade.0 != goal(target.0) || self.fade.1 != goal(target.1);
        // Further fade frames come from about_to_wait, paced at 60 per second.
        let (show_top, show_bottom) = (self.fade.0 > 0.0, self.fade.1 > 0.0);
        // macOS: the green button, the Window menu and Esc enter and leave full screen
        // without the app; follow the window's own flag
        #[cfg(target_os = "macos")]
        if let Some(w) = self.window.clone() {
            let fs = crate::mac::is_fullscreen(&w);
            if self.fs_native != Some(fs) {
                self.fs_native = Some(fs);
                self.fullscreen = fs;
                self.fs_was_max = false;
                self.lights_on = None;
                crate::mac::fullscreen_titlebar(&w, fs);
                let want = self.glass_want;
                self.set_glass(want, false);
            }
        }
        // macOS: the real traffic lights come and go with the top chrome
        #[cfg(target_os = "macos")]
        if let Some(w) = &self.window {
            let on = self.fade.0 > 0.5 || self.fullscreen;
            if self.lights_on != Some(on) {
                self.lights_on = Some(on);
                crate::mac::traffic_lights(w, on);
            }
        }
        if let Some((title, secs)) = &info {
            // under the top chrome when that is visible
            let y = if target.0 { chrome::top_zone(sf) + margin } else { margin };
            crate::ui::info_card(c, &mut t, margin, y.round(), sf, title, secs);
        }
        if self.show_name {
            if let Some(n) = &name_line {
                let lines = vec![n.clone()];
                let h = (16.0 * 2.0 + 20.0) * sf;
                crate::ui::message_card(c, &mut t, sf, &lines, Some((margin, (ch - h - margin).round())), false);
            }
        }
        if let Some(m) = &self.modal {
            let rename = matches!(m, crate::install::Card::Rename);
            let (title, body, buttons) = m.content();
            let at = *self.modal_at.get_or_insert_with(Instant::now);
            let a = (at.elapsed().as_secs_f32() / 0.25).min(1.0);
            if a < 1.0 {
                self.request_redraw();
            }
            let field = if rename { self.rename.as_mut().map(|r| &mut r.0) } else { None };
            self.modal_hits = crate::ui::modal_card(c, &mut t, sf, &title, &body, field, &buttons, self.modal_hover, a);
            // an input method opens its list at the caret, not at the window's corner
            if let (true, Some((f, _)), Some(w)) = (rename, &self.rename, &self.window) {
                let at = (f.caret_x, f.rect.1, f.rect.3 - f.rect.1);
                if at != self.ime_at {
                    self.ime_at = at;
                    w.set_ime_cursor_area(winit::dpi::PhysicalPosition::new(at.0 as f64, at.1 as f64), winit::dpi::PhysicalSize::new(1.0, at.2 as f64));
                }
            }
        } else {
            self.modal_at = None;
        }
        if let Some((a, b)) = self.zoom_rect {
            // zoom rectangle: a light blue tint with a 1 px edge
            let (x0, y0) = (a.0.min(b.0) as f32, a.1.min(b.1) as f32);
            let (w, h) = ((a.0 - b.0).abs() as f32, (a.1 - b.1).abs() as f32);
            c.fill_rrect(x0, y0, w, h, 0.0, crate::ui::ACCENT, 0.15);
            c.stroke_rrect(x0, y0, w, h, 0.0, sf.max(1.0), crate::ui::ACCENT_LIGHT, 1.0);
        }
        // the hotkeys card fades in and out over 250 ms
        let ha = crate::ui::fade_amount(self.help_at, self.show_help);
        self.help_hit = None;
        if ha > 0.0 {
            let rows: Vec<(String, String)> = HELP.iter().map(|(k, a)| (key_names(k), a.to_string())).collect();
            let close_hover = self.hover_fx.iter().find(|(k, _)| *k == "help_close").map_or(0.0, |(_, v)| *v);
            // 16 px clear of the title strip and of the bottom bar
            let band = ((chrome::TITLE_H + 16.0) * sf, ch - (chrome::BAR_H + chrome::BAR_GAP + 16.0) * sf);
            let mut r = (0.0, 0.0, 0.0, 0.0);
            crate::ui::faded(c, ha, |c| r = crate::ui::help_card(c, &mut t, sf, "Hotkeys", &rows, close_hover, band));
            self.help_hit = self.show_help.then_some(chrome::Hit { x0: r.0, y0: r.1, x1: r.2, y1: r.3, id: "help_close" });
            if ha < 1.0 {
                self.request_redraw();
            }
        } else if !self.show_help && self.help_at.elapsed().as_secs_f32() < 0.3 {
            self.request_redraw();
        }
        self.hits.clear();
        // the empty card's actions, under the chrome; none while the hotkeys card covers it
        if !self.show_help {
            self.hits.extend(self.empty_hits.iter().copied());
        }
        let title = self.chrome_title();
        // Hover fades: each control's amount moves toward 1 while hovered and 0 after,
        // linearly over 250 ms, both ways.
        // capped: the first frame after an idle spell must not count the idle time
        let dt = self.hover_at.elapsed().as_secs_f32().min(0.05);
        self.hover_at = Instant::now();
        let step = (dt / 0.25).min(1.0);
        if let Some(h) = self.hover {
            if !self.hover_fx.iter().any(|(k, _)| *k == h) {
                self.hover_fx.push((h, 0.0));
            }
        }
        // Test hook: ARKIMAGE_TEST_HOVER=<control id> keeps that control hovered.
        if let Some(id) = std::env::var("ARKIMAGE_TEST_HOVER").ok().map(|v| &*Box::leak(v.into_boxed_str())) {
            if self.hover.is_none() {
                self.hover = Some(id);
            }
        }
        let hov = self.hover;
        for (k, a) in &mut self.hover_fx {
            let to = if Some(*k) == hov { 1.0 } else { 0.0 };
            *a = if (*a - to).abs() <= step { to } else { *a + step * (to - *a).signum() };
        }
        self.hover_fx.retain(|(k, a)| *a > 0.0 || Some(*k) == hov);
        if self.hover_fx.iter().any(|(k, a)| *a != if Some(*k) == hov { 1.0 } else { 0.0 }) {
            self.request_redraw();
        }
        // Tooltips: the same idea over 125 ms, for the bottom bar's buttons only.
        let tip_step = (dt / 0.125).min(1.0);
        let tip_hov = hov.filter(|h| h.starts_with("bar_") && *h != "bar_slider" || h.starts_with("tb_"));
        // moving from one button to the next hands the tooltip over at once, at the shown
        // opacity, so two never overlap; the 125 ms fade-out is for leaving the buttons
        if let Some(h) = tip_hov {
            if !self.tip_fx.iter().any(|(k, _)| *k == h) {
                let shown = self.tip_fx.iter().map(|(_, a)| *a).fold(0.0, f32::max);
                self.tip_fx.clear();
                self.tip_fx.push((h, shown));
            }
        }
        for (k, a) in &mut self.tip_fx {
            let to = if Some(*k) == tip_hov { 1.0 } else { 0.0 };
            *a = if (*a - to).abs() <= tip_step { to } else { *a + tip_step * (to - *a).signum() };
        }
        self.tip_fx.retain(|(k, a)| *a > 0.0 || Some(*k) == tip_hov);
        if self.tip_fx.iter().any(|(k, a)| *a != if Some(*k) == tip_hov { 1.0 } else { 0.0 }) {
            self.request_redraw();
        }
        let tip_fx = self.tip_fx.clone();
        let hover_fx = self.hover_fx.clone();
        let anim_fmt = self.anim_format();
        let st = chrome::State {
            sf,
            title: &title,
            show_top,
            show_bottom,
            maximized: self.window.as_ref().map(|w| is_maximized(&w)).unwrap_or(false),
            lock_bottom: self.cfg.lock_bottom,
            hover_fx: &hover_fx,
            tip_fx: &tip_fx,
            info_on: self.show_info,
            index: self.index(),
            len: self.len(),
            anim: self.anim_frames().map(|n| (self.frame_idx.min(n - 1), n)),
            anim_fmt: &anim_fmt,
            anim_speed: self.anim_speed,
            anim_fps: self.anim_fps(),
            page_drag: self.page_drag(),
            cursor: (self.cursor.0 as f32, self.cursor.1 as f32),
            archive: self.archive_open(),
            rtl: self.rtl_on(),
            flip_h: self.view.flip_h,
            flip_v: self.view.flip_v,
        };
        // Keep the rows under a partly faded bar, draw the bar, then blend the two.
        let top_rows = ((chrome::top_zone(sf) + 2.0).ceil() as usize).min(c.h);
        let anim_h = if st.anim.is_some() { chrome::ANIM_H + chrome::BAR_GAP } else { 0.0 };
        let bot_from = c.h.saturating_sub(((chrome::BAR_H + chrome::BAR_GAP + anim_h + 6.0) * sf).ceil() as usize);
        let saved_top = (show_top && self.fade.0 < 1.0).then(|| c.buf[..top_rows * c.w].to_vec());
        let saved_bot = (show_bottom && self.fade.1 < 1.0).then(|| c.buf[bot_from * c.w..].to_vec());
        let mut hits = std::mem::take(&mut self.hits);
        chrome::draw(c, Some(&mut t), &st, &mut hits);
        self.hits = hits;
        // the hotkeys card's close button, over everything
        if let Some(h) = self.help_hit {
            self.hits.push(h);
        }
        for (saved, off, a) in [(saved_top, 0, self.fade.0), (saved_bot, bot_from * c.w, self.fade.1)] {
            if let Some(saved) = saved {
                let a = (a * 255.0) as u32;
                for (i, s) in saved.iter().enumerate() {
                    let p = &mut c.buf[off + i];
                    *p = render::mix(*s, *p, a);
                }
            }
        }
        self.chrome_shown = target;
        if let Some((m, _)) = &self.toast {
            let lines = vec![m.clone()];
            let (pw, ph) = t.panel_size(&lines, px * 1.1);
            t.panel(c, ((cw - pw) / 2.0).round(), (ch * 0.78 - ph / 2.0).round(), &lines, px * 1.1);
        }
        *self.text.borrow_mut() = Some(t);
    }

    // ---------- input ----------

    /// Run mouse slot `i` (bindings::MOUSE_SLOTS order) if it is enabled.
    fn mouse_bind(&mut self, el: &ActiveEventLoop, i: usize) {
        let b = self.cfg.mouse[i].clone();
        if b.on {
            self.run_action(el, &b.action);
        }
    }

    /// Run a bindable action by id (bindings::ACTIONS).
    fn run_action(&mut self, el: &ActiveEventLoop, id: &str) {
        match id {
            "none" => {}
            "fullscreen" => self.toggle_fullscreen(),
            "maximize" => self.toggle_maximize(),
            "minimize" => {
                if let Some(w) = &self.window {
                    w.set_minimized(true);
                }
            }
            "scroll_up" => self.scroll(-1.0),
            "scroll_down" => self.scroll(1.0),
            "scroll_left" | "scroll_right" => {
                if let Some(l) = self.layout {
                    self.view.pan_x += if id == "scroll_left" { -1.0 } else { 1.0 } * l.ww * 0.15;
                    self.request_redraw();
                }
            }
            "context" => {
                let (x, y) = (self.cursor.0 as f32, self.cursor.1 as f32);
                // a menu at the cursor never takes a button's placement
                self.popup_select = None;
                self.at_pointer = true;
                self.show_menu(el, "context", x, y);
                self.at_pointer = false;
            }
            other => self.menu_action(el, other),
        }
    }

    /// Show an update result: in Settings when it is open, else over the image.
    /// A check the user did not ask for shows only a ready update.
    pub fn on_update(&mut self, o: &crate::update::Outcome, manual: bool) {
        use crate::{install::Card, update::Outcome};
        use crate::settings::Upd;
        // the Version row in Settings shows every step of a check
        if let Some(s) = &mut self.settings {
            s.set_upd(match o {
                Outcome::Found(v) | Outcome::Ready(v) => Upd::Found(v.clone()),
                Outcome::UpToDate => Upd::Latest,
                Outcome::Failed(e) => Upd::Failed(e.clone()),
            });
        }
        let card = match o {
            Outcome::Found(_) => return,
            // the new exe is in place: restart now; the session reopens in the new version
            Outcome::Ready(v) => {
                crate::trace(&format!("update {v} ready: restarting"));
                crate::update::request_restart();
                return;
            }
            // a check from Settings answers in its Version row
            _ if self.settings.is_some() => return,
            Outcome::UpToDate if manual => Card::UpToDate,
            Outcome::Failed(e) if manual => Card::UpdateFailed(e.clone()),
            _ => return,
        };
        if let Some(s) = &mut self.settings {
            s.card = Some(card);
            s.card_hover = None;
            s.window.request_redraw();
        } else {
            self.show_card(card);
        }
    }

    /// Show a card, or keep it until the Rename card closes: it replaced that card, the
    /// typed name was lost, and the input method stayed on.
    fn show_card(&mut self, card: crate::install::Card) {
        if self.renaming() {
            self.held_card = Some(card);
            return;
        }
        self.modal = Some(card);
        self.modal_hover = None;
        self.request_redraw();
    }

    pub fn settings_open(&self) -> bool {
        self.settings.is_some()
    }

    /// Show the install card (first run, or Settings > General).
    pub fn show_install(&mut self, reinstall: bool) {
        self.show_card(crate::install::Card::Install(reinstall));
    }

    /// Run a modal card's button: 0 is the primary (rightmost), 1 the other.
    fn modal_button(&mut self, i: usize) {
        if self.renaming() {
            self.rename_end_file(i == 0);
            return;
        }
        let Some(m) = self.modal.take() else { return };
        self.modal_hover = None;
        self.modal = m.press(i);
        self.request_redraw();
    }

    fn on_key(&mut self, el: &ActiveEventLoop, code: Option<KeyCode>, ch: Option<char>) {
        // a modal card takes the keyboard: Enter is its primary button, Esc its other
        if self.modal.is_some() {
            match code {
                Some(KeyCode::Enter | KeyCode::NumpadEnter) => self.modal_button(0),
                Some(KeyCode::Escape) => self.modal_button(1),
                _ => {}
            }
            let _ = (el, ch);
            return;
        }
        if self.picker.open {
            if let Some(code) = code {
                self.picker_key(code);
            }
            return;
        }
        // Custom hotkeys first; they override the built-in keys.
        if let Some(code) = code {
            let text = crate::bindings::key_text(self.mods, code);
            let hit = self.cfg.keys.iter().find(|b| b.on && b.key == text && b.action != "none").map(|b| b.action.clone());
            if let Some(a) = hit {
                self.run_action(el, &a);
                return;
            }
        }
        let p = self.primary();
        let alt = self.mods.alt_key();
        let sh = self.mods.shift_key();
        if !alt {
            match ch {
                Some('+') | Some('=') => return if p { self.zoom_pct(1.0) } else { self.zoom_step(true, None) },
                Some('-') | Some('_') => return if p { self.zoom_pct(-1.0) } else { self.zoom_step(false, None) },
                Some('*') => return self.zoom_to(1.0, None),
                Some('[') | Some('{') => return self.container_step(false, true),
                Some(']') | Some('}') => return self.container_step(true, true),
                _ => {}
            }
        }
        let Some(code) = code else { return };
        use KeyCode as K;
        match code {
            K::NumpadAdd => self.zoom_step(true, None),
            K::NumpadSubtract => self.zoom_step(false, None),
            K::NumpadMultiply => self.zoom_to(1.0, None),

            K::ArrowRight if alt => self.rotate(1),
            K::ArrowLeft if alt => self.rotate(3),
            K::ArrowDown if alt => self.rotate(2),
            K::ArrowUp if alt => {
                self.view.rotation = 0;
                self.rotate(0);
            }
            K::ArrowRight | K::Space => self.next(),
            K::ArrowLeft | K::Backspace => self.prev(),
            K::PageDown if p && alt => self.random(),
            K::PageUp if p && alt => self.random_back(),
            K::PageDown if p => self.step(10, true),
            K::PageUp if p => self.step(-10, true),
            K::PageDown => self.next(),
            K::PageUp => self.prev(),
            K::Home => self.go_to(0),
            K::End => {
                let l = self.len();
                self.go_to(l.saturating_sub(1));
            }
            K::ArrowUp => self.scroll(-1.0),
            K::ArrowDown => self.scroll(1.0),

            K::Enter | K::NumpadEnter if alt => self.toggle_fullscreen(),
            K::Enter | K::NumpadEnter if p => self.reveal(),
            K::Enter | K::NumpadEnter => self.open_picker(),
            K::F11 => self.toggle_fullscreen(),
            // Explorer's own key for it; Open keeps Ctrl+O
            K::F2 => self.rename_begin(),
            K::KeyR if !p && !alt => self.rename_begin(),
            K::KeyO if p => self.open_dialog(),
            // Ctrl/Cmd+Shift: Cmd+F (find), Cmd+M (minimize) and Cmd+A (select all) mean
            // other things on macOS, so these three take Shift on both platforms.
            K::KeyF if p && sh => {
                self.view.flip_v = !self.view.flip_v;
                self.invalidate();
            }
            K::KeyF if !p => self.open_folder_dialog(),
            K::F4 => self.close(),

            K::KeyI if p => {
                self.view.negative = !self.view.negative;
                self.invalidate();
            }
            K::KeyG if p => {
                self.view.gamma = !self.view.gamma;
                self.invalidate();
            }
            K::KeyM if p && sh => {
                self.view.flip_h = !self.view.flip_h;
                self.invalidate();
            }
            K::KeyZ if !alt => {
                self.cfg.stretch_small = !self.cfg.stretch_small;
                self.view.user_zoom = None;
                self.invalidate();
                self.msg(if self.cfg.stretch_small { "Stretch Small Images: On" } else { "Stretch Small Images: Off" });
            }
            K::KeyK if p => {
                self.view.zoom_fixed = !self.view.zoom_fixed;
                self.msg(if self.view.zoom_fixed { "Fix zoom in/out: On" } else { "Fix zoom in/out: Off" });
            }

            K::Digit0 | K::Numpad0 => self.set_mode(0),
            K::Digit9 | K::Numpad9 => self.set_mode(1),
            K::Digit8 | K::Numpad8 => self.set_mode(2),

            K::Tab if sh => {
                self.show_name = !self.show_name;
                self.request_redraw();
            }
            K::Tab => {
                self.show_info = !self.show_info;
                self.request_redraw();
            }
            K::KeyC if p && sh => self.copy_info(),
            K::KeyC if p => self.copy_image(),
            K::Delete => self.delete_current(),
            // \ rather than Insert: Mac keyboards have no Insert key
            K::Backslash if p => self.to_photo_folder(1, true),
            K::Backslash if sh => self.to_photo_folder(2, false),
            K::Backslash => self.to_photo_folder(1, false),
            K::KeyE if p => self.open_editor(),
            K::F5 if sh => self.reload_config(),
            K::F5 => self.open_settings(el, 0),
            K::F1 => {
                self.show_help = !self.show_help;
                self.help_at = Instant::now();
                self.request_redraw();
            }
            K::KeyA if p && sh => self.toggle_on_top(),
            // ` locks the title bar, ~ (Shift+`) locks the bottom control bar, as in Honeyview.
            K::Backquote if sh => {
                self.cfg.lock_bottom = !self.cfg.lock_bottom;
                self.request_redraw();
            }
            K::Backquote => {
                self.cfg.lock_top = !self.cfg.lock_top;
                self.request_redraw();
            }
            K::Escape => {
                if self.show_help {
                    self.show_help = false;
                    self.help_at = Instant::now();
                    self.request_redraw();
                } else if self.fullscreen {
                    self.toggle_fullscreen();
                } else if self.cfg.esc_exits {
                    self.exit(el);
                }
            }
            K::KeyX if !p => self.exit(el),
            K::KeyQ | K::KeyW if p => self.exit(el),
            _ => {}
        }
    }

    // ---------- chrome ----------

    fn sf(&self) -> f32 {
        self.window.as_ref().map(|w| w.scale_factor()).unwrap_or(1.0) as f32
    }

    /// The active filter preset.
    fn preset(&self) -> crate::filters::Preset {
        if let Some(p) = &self.ab_hold {
            return p.clone();
        }
        self.preset_cfg()
    }

    /// The selected preset as saved, never the one a compare button shows.
    fn preset_cfg(&self) -> crate::filters::Preset {
        crate::filters::get(&self.cfg.filter_presets, self.cfg.filter)
    }

    /// Which compare buttons may be held now: an image is open, and for the last two,
    /// the selected preset has a previous kernel or value.
    fn ab_state(&mut self) {
        let img = self.cur_entry().is_some();
        let f = self.cfg.filter;
        let k = self.ab_kernel.as_ref().filter(|(i, _)| *i == f).map(|(_, p)| p);
        let v = self.ab_value.as_ref().filter(|(i, _)| *i == f).map(|(_, p)| p);
        let none = crate::filters::builtins().swap_remove(0);
        let on = [img, img && k.is_some(), img && v.is_some()];
        let texts = [settings::ab_text(&self.cfg, 0, Some(&none), img), settings::ab_text(&self.cfg, 1, k, img), settings::ab_text(&self.cfg, 2, v, img)];
        if let Some(s) = &mut self.settings {
            s.ab_on = on;
            s.ab_tips = texts.clone().map(|t| t.0);
            s.ab_caption = s.ab_held.map(|h| texts[h as usize].1.clone()).unwrap_or_default();
        }
    }

    /// Record an edit of the selected preset: `from` is the preset before it.
    fn ab_note(&mut self, from: crate::filters::Preset) {
        let now = self.preset_cfg();
        if now == from || now.name != from.name {
            return;
        }
        let f = self.cfg.filter;
        if now.kernel != from.kernel {
            self.ab_kernel = Some((f, from));
        } else {
            self.ab_value = Some((f, from));
        }
        self.ab_state();
    }

    /// Press (Some) or release (None) of a compare button.
    fn ab_press(&mut self, which: Option<u8>) {
        let p = match which {
            Some(0) => Some(crate::filters::builtins().swap_remove(0)),
            Some(1) => self.ab_kernel.as_ref().map(|(_, p)| p.clone()),
            Some(2) => self.ab_value.as_ref().map(|(_, p)| p.clone()),
            _ => None,
        };
        if p.is_none() && self.ab_hold.is_none() {
            return;
        }
        let held = if p.is_some() { which } else { None };
        self.ab_hold = p;
        if let Some(s) = &mut self.settings {
            s.ab_held = held;
        }
        self.ab_state();
        self.invalidate();
        self.settings_redraw();
    }

    /// Resize with the active preset, then sharpen if it asks for it.
    fn scale_with_preset(&self, base: &RgbaImage, sw: u32, sh: u32) -> RgbaImage {
        let p = self.preset();
        let mut img = render::resize_h(base, sw, sh, p.resize_code(self.cfg.interp), p.halo_f());
        render::sharpen(&mut img, p.amount as f32 / 100.0, p.radius as f32 / 100.0, p.threshold);
        render::smooth_grain(&mut img, p.grain);
        img
    }

    /// (top, bottom) chrome visible. Honeyview shows each bar while the cursor is near its edge.
    fn chrome_visibility(&self, ch: f32) -> (bool, bool) {
        let sf = self.sf();
        let y = self.cursor.1 as f32;
        let empty = self.playlist.is_none();
        let menu_open = false;
        let top = self.cfg.lock_top || empty || menu_open || (self.cursor_in && y < chrome::top_zone(sf));
        // macOS full screen: the system's own title bar slides down at the top edge
        let top = top && !(cfg!(target_os = "macos") && self.fullscreen);
        let anim = self.anim_frames().is_some();
        let bottom = self.cfg.lock_bottom || empty || self.slider_drag || self.anim_drag || (self.cursor_in && y > ch - chrome::bottom_zone(sf, anim));
        (top, bottom)
    }

    fn chrome_title(&self) -> String {
        match &self.playlist {
            Some(pl) if !pl.entries.is_empty() => {
                let folder = pl.container.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                format!("{folder} > {} [{}/{}] - {}", pl.get(pl.index).map(|e| e.name()).unwrap_or_default(), pl.index + 1, pl.entries.len(), crate::config::app_title())
            }
            _ => crate::config::app_title().to_string(),
        }
    }

    fn hit_at(&self, p: (f64, f64)) -> Option<chrome::Hit> {
        let (x, y) = (p.0 as f32, p.1 as f32);
        self.hits.iter().rev().find(|h| h.contains(x, y)).copied()
    }

    fn resize_edge(&self) -> Option<ResizeDirection> {
        let w = self.window.as_ref()?;
        if self.fullscreen || is_maximized(&w) {
            return None;
        }
        let sz = w.inner_size();
        let e = 5.0 * self.sf() as f64;
        let (x, y) = self.cursor;
        let (l, r, t, b) = (x < e, x > sz.width as f64 - e, y < e, y > sz.height as f64 - e);
        use ResizeDirection as D;
        Some(match (l, r, t, b) {
            (true, _, true, _) => D::NorthWest,
            (_, true, true, _) => D::NorthEast,
            (true, _, _, true) => D::SouthWest,
            (_, true, _, true) => D::SouthEast,
            (true, _, _, _) => D::West,
            (_, true, _, _) => D::East,
            (_, _, true, _) => D::North,
            (_, _, _, true) => D::South,
            _ => return None,
        })
    }

    /// Forget a left drag and its zoom box, doing nothing with either.
    fn drop_drag(&mut self) {
        self.drag = None;
        self.drag_rect = false;
        self.drag_stale = false;
        if self.zoom_rect.take().is_some() {
            self.request_redraw();
        }
    }

    fn on_cursor_moved(&mut self) {
        let hover = self.hit_at(self.cursor).map(|h| h.id).filter(|id| !matches!(*id, "title" | "toolbar" | "bar"));
        let ch = self.window.as_ref().map(|w| w.inner_size().height as f32).unwrap_or(0.0);
        let vis = self.chrome_visibility(ch);
        if hover != self.hover || vis != self.chrome_shown {
            self.hover = hover;
            self.request_redraw();
        }
        if let Some(w) = &self.window {
            use ResizeDirection as D;
            let icon = match self.resize_edge() {
                Some(D::East | D::West) => CursorIcon::EwResize,
                Some(D::North | D::South) => CursorIcon::NsResize,
                Some(D::NorthEast | D::SouthWest) => CursorIcon::NeswResize,
                Some(D::NorthWest | D::SouthEast) => CursorIcon::NwseResize,
                None if self.hover.is_some() => CursorIcon::Pointer,
                None => CursorIcon::Default,
            };
            w.set_cursor(icon);
        }
    }

    /// While the page track is dragged: (cursor x, cursor y, 0-1 along the track).
    fn page_drag(&self) -> Option<(f32, f32, f32)> {
        if !self.slider_drag || self.len() < 2 {
            return None;
        }
        let sz = self.window.as_ref()?.inner_size();
        let (sx, _, sw, sh) = chrome::slider_rect(sz.width as f32, sz.height as f32, self.sf());
        let f = ((self.cursor.0 as f32 - sx - sh / 2.0) / (sw - sh)).clamp(0.0, 1.0);
        Some((self.cursor.0 as f32, self.cursor.1 as f32, f))
    }

    fn slider_seek(&mut self) {
        let Some(w) = &self.window else { return };
        let sz = w.inner_size();
        let (sx, _, sw, sh) = chrome::slider_rect(sz.width as f32, sz.height as f32, self.sf());
        let len = self.len();
        if len == 0 {
            return;
        }
        let f = ((self.cursor.0 as f32 - sx - sh / 2.0) / (sw - sh)).clamp(0.0, 1.0);
        let i = (f * (len - 1) as f32).round() as usize;
        if i != self.index() {
            self.go_to(i);
        }
    }

    fn on_chrome_click(&mut self, el: &ActiveEventLoop, h: chrome::Hit, right: bool) {
        let n = if right { 10 } else { 1 };
        match h.id {
            "empty_file" => self.open_dialog(),
            "empty_folder" => self.open_folder_dialog(),
            "empty_help" | "help_close" => {
                self.show_help = !self.show_help;
                self.help_at = Instant::now();
                self.request_redraw();
            }
            "title" => {
                let now = Instant::now();
                let dbl = self.last_click.map(|(t, _)| now - t < Duration::from_millis(400)).unwrap_or(false);
                self.last_click = Some((now, self.cursor));
                if dbl {
                    self.last_click = None;
                    self.toggle_maximize();
                } else if let Some(w) = &self.window {
                    let _ = w.drag_window();
                }
            }
            "win_close" => self.exit(el),
            "win_max" => self.toggle_maximize(),
            "win_min" => {
                if let Some(w) = &self.window {
                    w.set_minimized(true);
                }
            }
            "win_full" | "tb_full" => self.toggle_fullscreen(),
            "tb_exif" => {
                self.show_info = !self.show_info;
                self.request_redraw();
            }
            "tb_lock" => {
                self.cfg.lock_top = !self.cfg.lock_top;
                self.request_redraw();
            }
            "bar_lock" => {
                self.cfg.lock_bottom = !self.cfg.lock_bottom;
                self.request_redraw();
            }
            "tb_view" | "tb_edit" | "tb_copyto" | "bar_menu" => {
                // above the button: the main menu left-aligned with the button's left edge,
                // the others right-aligned with its right edge (mac::popup_over)
                let kind = if h.id == "bar_menu" { "context" } else { &h.id[3..] };
                self.popup_select = Some(((h.x1 - h.x0) as f64, h.id == "bar_menu"));
                self.show_menu(el, kind, h.x0, h.y0);
            }
            "bar_open" => self.open_dialog(),
            "bar_grid" => self.open_picker(),
            "bar_fliph" => self.menu_action(el, "fliph"),
            "bar_flipv" => self.menu_action(el, "flipv"),
            "bar_rtl" => self.toggle_rtl(),
            "bar_slider" => {
                self.slider_drag = true;
                self.slider_seek();
            }
            "anim_speed" => {
                // above the pill, at least as wide, right-aligned
                self.popup_select = Some(((h.x1 - h.x0) as f64, false));
                self.show_menu(el, "speed", h.x0, h.y0)
            }
            "anim_slider" => {
                self.anim_drag = true;
                self.anim_seek();
            }
            "bar_zin" => self.zoom_step(true, None),
            "bar_zout" => self.zoom_step(false, None),
            "bar_rotl" => self.rotate(3),
            "bar_rotr" => self.rotate(1),
            "bar_prev" => self.step(-n, n > 1),
            "bar_next" => self.step(n, n > 1),
            _ => {}
        }
    }

    fn menu_items(&mut self, kind: &str) -> Vec<MenuEntry> {
        use MenuEntry::{Check as C, Item as I, Sep as S, Sub};
        let cfg = &self.cfg;
        let v = &self.view;
        let has = self.playlist.is_some();
        let view_items = || {
            vec![
                C("stretch".into(), "Stretch Small Images".into(), "Z", cfg.stretch_small),
                S,
                C("mode0".into(), "Original Size (100%)".into(), "0", cfg.view_mode == 0),
                C("mode1".into(), "Fit in Window".into(), "9", cfg.view_mode == 1),
                C("mode2".into(), "Fit to Width".into(), "8", cfg.view_mode == 2),
            ]
        };
        match kind {
            // the Rename field's own menu
            "field" => {
                let sel = self.rename.as_ref().is_some_and(|(f, _)| f.selected().is_some());
                let any = self.rename.as_ref().is_some_and(|(f, _)| !f.chars.is_empty());
                let clip = arboard::Clipboard::new().and_then(|mut c| c.get_text()).is_ok_and(|s| !s.is_empty());
                vec![
                    I("ed_cut".into(), "Cut".into(), "Ctrl+X", sel),
                    I("ed_copy".into(), "Copy".into(), "Ctrl+C", sel),
                    I("ed_paste".into(), "Paste".into(), "Ctrl+V", clip),
                    S,
                    I("ed_all".into(), "Select All".into(), "Ctrl+A", any),
                ]
            }
            // playback speed: 0.25x to 4x in 0.25 steps
            "speed" => (1..=16)
                .map(|q| {
                    let v = q as f32 / 4.0;
                    C(format!("spd:{q}"), format!("{}\u{d7}", chrome::fmt_speed(v)), "", (self.anim_speed - v).abs() < 0.01)
                })
                .collect(),
            _ => vec![
                I("open".into(), "Open".into(), "Ctrl+O", true),
                I("open_folder".into(), "Open Folder".into(), "F", true),
                I("pageselect".into(), "Select Image".into(), "Enter", has),
                I("reveal".into(), if cfg!(target_os = "macos") { "Show in Finder" } else { "Show in Windows Explorer" }.into(), "Ctrl+Enter", has),
                I("reveal_all".into(), if cfg!(target_os = "macos") { "Show Open Images from Same Folder in Finder" } else { "Select Open Images from Same Folder in Explorer" }.into(), "", has),
                S,
                // every preset in one list
                Sub("Filters".into(), {
                    let mut v: Vec<MenuEntry> = crate::filters::all(&cfg.filter_presets)
                        .into_iter()
                        .enumerate()
                        .map(|(i, p)| C(format!("f{i}"), p.name, "", cfg.filter as usize == i))
                        .collect();
                    v.push(S);
                    v.push(I("fedit".into(), "Edit Filters...".into(), "", true));
                    v
                }),
                S,
                Sub("Navigation".into(), vec![
                    I("next".into(), "Next Image".into(), "->", has),
                    I("prev".into(), "Previous Image".into(), "<-", has),
                    I("first".into(), "First Image".into(), "Home", has),
                    I("last".into(), "Last Image".into(), "End", has),
                    I("next10".into(), "Next 10th Image".into(), "Ctrl+PageDown", has),
                    I("prev10".into(), "Previous 10th Image".into(), "Ctrl+PageUp", has),
                    I("rnext".into(), "Next Random Image".into(), "Ctrl+Alt+PageDown", has),
                    I("rprev".into(), "Previous Random Image".into(), "Ctrl+Alt+PageUp", has),
                    I("nextdir".into(), "Next Folder/Compressed File".into(), "]", has),
                    I("prevdir".into(), "Previous Folder/Compressed File".into(), "[", has),
                ]),
                Sub("Image Effect".into(), vec![
                    C("neg".into(), "Reverse Image".into(), "Ctrl+I", v.negative),
                    C("gamma".into(), "Gamma Compensation".into(), "Ctrl+G", v.gamma),
                    C("flipv".into(), "Flip Vertical".into(), "Ctrl+Shift+F", v.flip_v),
                    C("fliph".into(), "Flip Horizontal".into(), "Ctrl+Shift+M", v.flip_h),
                ]),
                Sub("Sort by".into(), vec![
                    C("sort0".into(), "Name".into(), "", cfg.sort == 0),
                    C("sort1".into(), "Date Modified".into(), "", cfg.sort == 1),
                    C("sort2".into(), "Size".into(), "", cfg.sort == 2),
                    C("sort3".into(), "Type".into(), "", cfg.sort == 3),
                    S,
                    C("sortdesc".into(), "Descending".into(), "", cfg.sort_desc),
                ]),
                S,
                Sub("View Image".into(), view_items()),
                Sub("Zoom".into(), vec![
                    I("zin".into(), "Zoom In".into(), "+", has),
                    I("zout".into(), "Zoom Out".into(), "-", has),
                    C("zfix".into(), "Fix".into(), "Ctrl+K", v.zoom_fixed),
                    I("z100".into(), "100%".into(), "*", has),
                    I("zin1".into(), "Zoom In (1%)".into(), "Ctrl++", has),
                    I("zout1".into(), "Zoom Out (1%)".into(), "Ctrl+-", has),
                ]),
                Sub("Rotate/Flip".into(), vec![
                    C("rot0".into(), "Do Not Rotate".into(), "Alt+Up", v.rotation == 0),
                    C("rotl".into(), "Rotate 90° Counter-Clockwise".into(), "Alt+Left", v.rotation == 3),
                    C("rotr".into(), "Rotate 90° Clockwise".into(), "Alt+Right", v.rotation == 1),
                    C("rot180".into(), "Rotate 180°".into(), "Alt+Down", v.rotation == 2),
                    S,
                    C("fliph".into(), "Flip Horizontal".into(), "Ctrl+Shift+M", v.flip_h),
                    C("flipv".into(), "Flip Vertical".into(), "Ctrl+Shift+F", v.flip_v),
                ]),
                S,
                C("info".into(), "File/EXIF Information".into(), "Tab", self.show_info),
                C("name".into(), "File Name".into(), "Shift+Tab", self.show_name),
                I("copyinfo".into(), "Copy File Information".into(), "Ctrl+Shift+C", has),
                I("rename".into(), "Rename".into(), "F2", has),
                I("delete".into(), "Delete".into(), "Del", has),
                Sub("Copy to".into(), {
                    let mut v = vec![
                        I("copy1".into(), "Copy to Photo Folder 1".into(), "\\", has),
                        I("move1".into(), "Move to Photo Folder 1".into(), "Ctrl+\\", has),
                        I("copy2".into(), "Copy to Photo Folder 2".into(), "Shift+\\", has),
                        S,
                        I("pfset".into(), "Photo Folder Settings".into(), "", true),
                    ];
                    // an open entry only for a folder that is set
                    if !cfg.photo_folder1.is_empty() {
                        v.push(I("pfopen".into(), "Open Photo Folder 1".into(), "", true));
                    }
                    if !cfg.photo_folder2.is_empty() {
                        v.push(I("pfopen2".into(), "Open Photo Folder 2".into(), "", true));
                    }
                    v
                }),
                I("editor".into(), "Open with Image Editor".into(), "Ctrl+E", has),
                I("clip".into(), "Copy to Clipboard".into(), "Ctrl+C", has),
                S,
                C("full".into(), "Full Screen".into(), "F11", self.fullscreen),
                C("ontop".into(), "Always on Top".into(), "Ctrl+Shift+A", self.on_top),
                C("locktop".into(), "Lock Title Bar".into(), "`", cfg.lock_top),
                C("lockbar".into(), "Lock Control Bar".into(), "~", cfg.lock_bottom),
                S,
                I("config".into(), "Settings".into(), "F5", true),
                I("reload".into(), "Reload Settings File".into(), "Shift+F5", true),
                I("help".into(), "Hotkeys".into(), "F1", true),
                // beside the other closing entries: near the top it was hit by accident
                I("close".into(), "Close".into(), "F4", has),
                I("closedup".into(), crate::install::close_dups_label(crate::install::DUPLICATES.load(std::sync::atomic::Ordering::Relaxed)), "", crate::install::DUPLICATES.load(std::sync::atomic::Ordering::Relaxed) > 0),
                I("closeall".into(), crate::install::close_all_label(crate::install::OPEN_WINDOWS.load(std::sync::atomic::Ordering::Relaxed)), "", true),
                I("exit".into(), "Exit".into(), "X", true),
            ],
        }
    }

    fn show_menu(&mut self, el: &ActiveEventLoop, kind: &str, x: f32, y: f32) {
        let items = self.menu_items(kind);
        let Some(w) = self.window.clone() else { return };
        self.popup(el, &w, items, x, y, kind);
    }

    /// True when a click must be dropped: it came right after a popup closed, with no
    /// cursor move since. It is the click that closed the popup, and the window holds a
    /// cursor position from before the popup opened (the popup takes all moves).
    fn stale_click(&self) -> bool {
        self.popup_closed.as_ref().is_some_and(|(t, _, moved)| !moved && t.elapsed() < Duration::from_millis(500))
    }

    /// Show a native popup menu over `w` at (x, y) physical px, then run what was chosen.
    /// `opener` names the control; a click on it within 300 ms of its popup closing
    /// closes rather than reopens.
    fn popup(&mut self, el: &ActiveEventLoop, w: &Arc<Window>, items: Vec<MenuEntry>, x: f32, y: f32, opener: &str) {
        if self.popup_closed.as_ref().is_some_and(|(t, o, _)| o == opener && t.elapsed() < Duration::from_millis(250)) {
            // a dropped opener must not leave its placement for the next menu, or a later
            // right-click opens above and beside the cursor as if over the button
            self.popup_select = None;
            self.below_w = None;
            return;
        }
        self.popup_show(el, w, items, x, y);
        self.popup_closed = Some((Instant::now(), opener.to_string(), false));
    }

    fn popup_show(&mut self, el: &ActiveEventLoop, w: &Arc<Window>, items: Vec<MenuEntry>, x: f32, y: f32) {
        use muda::ContextMenu;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        // Windows: native dark Win32 menus (popup_win). Bar menus open above the button,
        // 4 px over it; a settings dropdown opens 2 px under the field, right edges aligned.
        #[cfg(windows)]
        if let Ok(h) = w.window_handle() {
            if let RawWindowHandle::Win32(h) = h.as_raw() {
                use crate::popup_win::{show_above, show_below, Edge};
                let hwnd = h.hwnd.get();
                let sf = w.scale_factor() as f32;
                let chosen = if let Some((pw, left)) = self.popup_select.take() {
                    let pw = pw as f32;
                    let (ax, edge) = if left { (x, Edge::Left) } else { (x + pw, Edge::Right) };
                    // menu text is 9 pt Segoe UI: a figure space is about 7 px at 100%, and the
                    // check column and margins take about 64 px; the main menu needs no minimum
                    let min_chars = if left { 0 } else { ((pw / sf - 64.0) / 7.0).ceil().max(0.0) as usize };
                    show_above(hwnd, items, ax as i32, (y - 4.0 * sf).round() as i32, edge, min_chars)
                } else if let Some(bw) = self.below_w.take() {
                    show_below(hwnd, items, (x + bw as f32) as i32, (y + (2.0 * sf).round()) as i32, Edge::Right)
                } else {
                    show_below(hwnd, items, x as i32, y as i32, Edge::Left)
                };
                if let Some(id) = chosen {
                    self.menu_action(el, &id);
                }
                self.request_redraw();
                return;
            }
        }
        let menu = muda::Menu::new();
        for b in build_menu(items) {
            let _ = menu.append(b.as_ref());
        }
        let pos = muda::dpi::Position::Physical(muda::dpi::PhysicalPosition::new(x as i32, y as i32));
        if let Ok(h) = w.window_handle() {
            match h.as_raw() {
                #[cfg(windows)]
                RawWindowHandle::Win32(h) => unsafe {
                    menu.show_context_menu_for_hwnd(h.hwnd.get(), Some(pos));
                },
                #[cfg(target_os = "macos")]
                RawWindowHandle::AppKit(h) => unsafe {
                    match self.popup_select.take() {
                        // a pop-up button: the chosen item opens over the control
                        Some((pw, left)) => crate::mac::popup_over(menu.ns_menu(), h.ns_view.as_ptr() as _, x as f64 / w.scale_factor(), y as f64 / w.scale_factor(), pw / w.scale_factor(), left),
                        None if self.below_w.is_some() => {
                            let bw = self.below_w.take().unwrap_or(0.0);
                            let sf = w.scale_factor();
                            crate::mac::menu_below(menu.ns_menu(), h.ns_view.as_ptr() as _, x as f64 / sf, y as f64 / sf, bw / sf);
                        }
                        None if self.at_pointer => crate::mac::context_menu_at_pointer(menu.ns_menu(), h.ns_view.as_ptr() as _),
                        None => {
                            let _ = pos;
                            crate::mac::menu_below(menu.ns_menu(), h.ns_view.as_ptr() as _, x as f64 / w.scale_factor(), y as f64 / w.scale_factor(), 0.0);
                        }
                    }
                },
                _ => {}
            }
        }
        self.drain_menu_events(el);
        self.request_redraw();
    }

    // ---------- configuration dialog ----------

    /// For the ARKIMAGE_TEST_SETTINGS hook.
    pub fn test_open_settings(&mut self, el: &ActiveEventLoop) {
        // ARKIMAGE_TEST_SETTINGS=<n> opens tab n (a value that is not a number: General)
        let tab = std::env::var("ARKIMAGE_TEST_SETTINGS").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(settings::TABS.len() - 1);
        self.open_settings(el, tab);
        // ARKIMAGE_TEST_AB=<n>: the Radius slider moves once (a value change), then
        // compare button n is held
        if let Some(n) = std::env::var("ARKIMAGE_TEST_AB").ok().and_then(|v| v.parse::<u8>().ok()) {
            let from = self.preset_cfg();
            if let Some(p) = settings::user_preset(&mut self.cfg) {
                p.radius = p.radius.saturating_add(50);
            }
            self.ab_note(from);
            self.ab_state();
            self.ab_press(Some(n));
        }
    }

    /// For the ARKIMAGE_TEST_ACTION hook: run a right-click menu entry by its id, as the
    /// menu does.
    pub fn test_action(&mut self, el: &ActiveEventLoop, id: &str) {
        self.menu_action(el, id);
    }

    /// For the ARKIMAGE_TEST_CHOICE hook: open the first dropdown in Settings.
    pub fn test_choice(&mut self, el: &ActiveEventLoop) {
        if let Some(a) = self.settings.as_ref().and_then(|s| s.first_choice()) {
            self.settings_act(el, a);
        }
    }

    fn open_settings(&mut self, el: &ActiveEventLoop, tab: usize) {
        if let Some(s) = &mut self.settings {
            s.tab = tab;
            s.window.focus_window();
            s.window.request_redraw();
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title("Settings")
            .with_window_icon(crate::icon::window_icon())
            .with_inner_size(LogicalSize::new(settings::W, settings::H))
            .with_resizable(false)
            .with_enabled_buttons(winit::window::WindowButtons::CLOSE);
        if let Some(main) = &self.window {
            // centre over the main window
            let (mp, ms) = (main.outer_position().unwrap_or_default(), main.outer_size());
            let sf = main.scale_factor();
            let (dw, dh) = ((settings::W * sf) as i32, (settings::H * sf) as i32);
            attrs = attrs.with_position(winit::dpi::PhysicalPosition::new(
                mp.x + (ms.width as i32 - dw) / 2,
                mp.y + (ms.height as i32 - dh) / 2,
            ));
            #[cfg(windows)]
            {
                use winit::platform::windows::WindowAttributesExtWindows;
                use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                if let Ok(h) = main.window_handle() {
                    if let RawWindowHandle::Win32(h) = h.as_raw() {
                        attrs = attrs.with_owner_window(h.hwnd.get());
                    }
                }
            }
        }
        let Ok(w) = el.create_window(attrs) else { return };
        dark_title_bar(&w);
        let backdrop = mica(&w);
        crate::trace(&format!("configuration mica: {backdrop}"));
        self.settings = settings::Dialog::new(Arc::new(w), self.cfg.clone(), tab);
        if let Some(s) = &mut self.settings {
            s.mica = backdrop;
        }
    }

    /// Filters apply at this zoom: up to FILTER_MAX_Z, or past it while the whole image
    /// still fits the screen the window is on.
    fn filter_zoom_ok(&self, l: &Layout) -> bool {
        l.z <= FILTER_MAX_Z
            || self.window.as_ref().and_then(|w| w.current_monitor()).is_some_and(|m| {
                let s = m.size();
                l.sw <= s.width as f64 + 0.5 && l.sh <= s.height as f64 + 0.5
            })
    }

    /// True while a drag on this window's image has moved past 4 px: a pan, or the
    /// blue quick-zoom rectangle.
    pub fn panning(&self) -> bool {
        // test hook: ARKIMAGE_TEST_PAN=<a>-<b> pans from a to b ms after start
        static FAKE: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
        let fake = FAKE.get_or_init(|| {
            let v = std::env::var("ARKIMAGE_TEST_PAN").ok()?;
            let (a, b) = v.split_once('-')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        });
        if let Some((a, b)) = *fake {
            let ms = crate::T0.get().map_or(0, |t| t.elapsed().as_millis() as u64);
            if ms >= a && ms < b {
                return true;
            }
        }
        self.drag.is_some_and(|(_, _, moved)| moved)
    }

    /// While an image is panned by a drag, in any window, Settings fades out (250 ms); once
    /// no window pans it fades straight back in (125 ms). The master asks every window
    /// after each event: a pan set by one event and cleared by another, in another
    /// window, left Settings hidden.
    pub fn sync_settings_fade(&mut self, panning: bool) {
        let out = panning && self.settings.is_some();
        if out == self.settings_faded {
            return;
        }
        self.settings_faded = out;
        crate::trace(&format!("settings fade {}", if out { "out" } else { "in" }));
        // Windows steps the fade on its own thread (fade_window); the Mac on the master loop
        #[cfg(windows)]
        if let Some(s) = &self.settings {
            fade_window(&s.window, if out { 0.0 } else { 1.0 }, if out { 0.25 } else { 0.125 });
        }
        #[cfg(not(windows))]
        if let Some(s) = &mut self.settings {
            s.fade = Some((s.alpha, if out { 0.0 } else { 1.0 }, Instant::now(), if out { 0.25 } else { 0.125 }));
        }
        self.step_settings_fade();
    }

    /// One step of the Settings fade; true while it still runs. The master calls it on
    /// every loop pass: driven by the dialog's own redraws it stopped at 0, as macOS
    /// does not redraw a window it cannot see.
    pub fn step_settings_fade(&mut self) -> bool {
        let Some(s) = &mut self.settings else { return false };
        let Some((from, to, t0, secs)) = s.fade else { return false };
        let k = (t0.elapsed().as_secs_f32() / secs).min(1.0);
        s.alpha = from + (to - from) * k;
        #[cfg(target_os = "macos")]
        crate::mac::set_alpha(&s.window, s.alpha as f64);
        if k >= 1.0 {
            s.fade = None;
        }
        k < 1.0
    }

    fn settings_redraw(&self) {
        if let Some(s) = &self.settings {
            s.window.request_redraw();
        }
    }

    fn settings_event(&mut self, el: &ActiveEventLoop, ev: WindowEvent) {
        self.ab_state();
        // a key held when the dialog opened (synthetic press) must not cancel it
        if let WindowEvent::KeyboardInput { is_synthetic: true, .. } = ev {
            return;
        }
        // the install card takes the mouse and keyboard while it is up
        if let Some(s) = self.settings.as_mut().filter(|s| s.card.is_some()) {
            let press = |s: &mut settings::Dialog, i: usize| {
                if let Some(card) = s.card.take() {
                    s.card = card.press(i);
                    s.card_hover = None;
                }
                s.window.request_redraw();
            };
            match &ev {
                WindowEvent::CursorMoved { position, .. } => {
                    s.cursor = (position.x as f32, position.y as f32);
                    let (x, y) = s.cursor;
                    let h = s.card_hits.iter().position(|r| x >= r.0 && x < r.2 && y >= r.1 && y < r.3);
                    if h != s.card_hover {
                        s.card_hover = h;
                        s.window.request_redraw();
                    }
                    return;
                }
                WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                    let (x, y) = s.cursor;
                    if let Some(i) = s.card_hits.iter().position(|r| x >= r.0 && x < r.2 && y >= r.1 && y < r.3) {
                        press(s, i);
                    }
                    return;
                }
                WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                    match event.physical_key {
                        PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) => press(s, 0),
                        PhysicalKey::Code(KeyCode::Escape) => press(s, 1),
                        _ => {}
                    }
                    return;
                }
                WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. } | WindowEvent::KeyboardInput { .. } => return,
                _ => {}
            }
        }
        // an open dropdown takes the mouse and keyboard: a click on an option picks it, a
        // click anywhere else, Esc or a right click closes it
        if self.settings.as_ref().is_some_and(|s| s.drop.as_ref().is_some_and(|d| d.closing.is_none())) {
            let mut pick = None;
            let mut close = false;
            if let Some(s) = self.settings.as_mut() {
                let Some(d) = s.drop.as_mut() else { return };
                let n = d.f.options(&self.cfg).len();
                let row_at = |d: &settings::Drop, x: f32, y: f32| d.rows.iter().find(|r| x >= r.1 && x < r.3 && y >= r.2 && y < r.4).map(|r| r.0);
                match &ev {
                    WindowEvent::CursorMoved { position, .. } => {
                        s.cursor = (position.x as f32, position.y as f32);
                        // dragging the scroll bar: keep the grab point under the cursor
                        if let Some(g) = d.bar_drag {
                            d.drag_to(s.cursor.1 - g, n);
                            s.window.request_redraw();
                            return;
                        }
                        let hot = d.on_bar(s.cursor.0, s.cursor.1);
                        if hot != d.bar_hot {
                            d.bar_hot = hot;
                            s.window.request_redraw();
                        }
                        if hot {
                            return;
                        }
                        let h = row_at(d, s.cursor.0, s.cursor.1);
                        // the option's tooltip follows the cursor
                        if d.hover.is_some() {
                            s.window.request_redraw();
                        }
                        if h.is_some() && h != d.hover {
                            d.set_hover(h);
                            s.window.request_redraw();
                        }
                        return;
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        let rows = match delta {
                            MouseScrollDelta::LineDelta(_, y) => -y.round() as i64 * 3,
                            MouseScrollDelta::PixelDelta(p) => -(p.y / 32.0).round() as i64,
                        };
                        d.first = (d.first as i64 + rows).clamp(0, n.saturating_sub(d.fit) as i64) as usize;
                        s.window.request_redraw();
                        return;
                    }
                    // the scroll bar: grab the handle where pressed, or centre it on a track click
                    WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } if d.on_bar(s.cursor.0, s.cursor.1) => {
                        let (y, (_, _, _, _, by, bh)) = (s.cursor.1, d.bar.unwrap_or_default());
                        let g = if y >= by && y < by + bh { y - by } else { bh / 2.0 };
                        d.drag_to(y - g, n);
                        d.bar_drag = Some(g);
                        s.window.request_redraw();
                        return;
                    }
                    WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                        if d.bar_drag.take().is_some() {
                            s.window.request_redraw();
                        }
                        return;
                    }
                    WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => match row_at(d, s.cursor.0, s.cursor.1) {
                        Some(i) => pick = Some((d.f, i)),
                        None => close = true,
                    },
                    WindowEvent::MouseInput { state: ElementState::Pressed, .. } => close = true,
                    WindowEvent::MouseInput { .. } => return,
                    WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                        let h = d.hover.unwrap_or(0);
                        match event.physical_key {
                            PhysicalKey::Code(KeyCode::Escape) => close = true,
                            PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter | KeyCode::Space) => pick = Some((d.f, h)),
                            PhysicalKey::Code(KeyCode::ArrowDown) | PhysicalKey::Code(KeyCode::ArrowUp) => {
                                let down = event.physical_key == PhysicalKey::Code(KeyCode::ArrowDown);
                                let h = if down { (h + 1).min(n - 1) } else { h.saturating_sub(1) };
                                d.set_hover(Some(h));
                                // keep it in view
                                if h < d.first {
                                    d.first = h;
                                } else if d.fit > 0 && h >= d.first + d.fit {
                                    d.first = h + 1 - d.fit;
                                }
                                s.window.request_redraw();
                            }
                            _ => {}
                        }
                        if pick.is_none() && !close {
                            return;
                        }
                    }
                    WindowEvent::KeyboardInput { .. } => return,
                    _ => {}
                }
                if pick.is_some() || close {
                    // fades out over 125 ms, then render drops it
                    if let Some(d) = s.drop.as_mut() {
                        d.closing = Some(Instant::now());
                    }
                    s.hover = s.hit(s.cursor.0, s.cursor.1);
                    s.window.request_redraw();
                }
            }
            if let Some((f, i)) = pick {
                let before = self.cfg.clone();
                let from = self.preset_cfg();
                f.set(&mut self.cfg, i as u8);
                self.apply_settings(&before);
                self.ab_note(from);
                self.settings_redraw();
            }
            if pick.is_some() || close {
                return;
            }
        }
        match ev {
            WindowEvent::CloseRequested => self.settings_cancel(),
            WindowEvent::RedrawRequested => {
                let mut t = self.text.borrow_mut().take();
                if let Some(s) = &mut self.settings {
                    s.render(&self.cfg, t.as_mut());
                }
                *self.text.borrow_mut() = t;
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => self.settings_redraw(),
            WindowEvent::CursorMoved { position, .. } => {
                if self.hsb_drag.is_some() {
                    self.hsb_drag_move(position.x as f32);
                }
                if self.slide_drag.is_some() {
                    self.slide_move(position.x as f32);
                }
                if let Some(s) = &mut self.settings {
                    s.cursor = (position.x as f32, position.y as f32);
                    let h = s.hit(s.cursor.0, s.cursor.1);
                    // a shown tooltip follows the cursor
                    if matches!(h, Some(settings::Act::AbHold(_) | settings::Act::StatusTip)) {
                        s.window.request_redraw();
                    }
                    if h != s.hover {
                        // a field that drags shows the sideways cursor
                        let drag = |a: Option<settings::Act>| matches!(a, Some(settings::Act::NumEdit(f)) if f.drags());
                        if drag(h) != drag(s.hover) && self.hsb_drag.is_none() {
                            s.window.set_cursor(if drag(h) { winit::window::CursorIcon::EwResize } else { winit::window::CursorIcon::Default });
                        }
                        s.hover = h;
                        s.window.request_redraw();
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(s) = &mut self.settings {
                    s.hover = None;
                    s.window.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // pages scroll: 48 px (one card) a notch
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y * 48.0,
                    MouseScrollDelta::PixelDelta(p) => -(p.y as f32) / self.settings.as_ref().map(|s| s.window.scale_factor() as f32).unwrap_or(1.0),
                };
                if let Some(s) = &mut self.settings {
                    if s.in_preset_list(s.cursor.0, s.cursor.1) {
                        // the preset list scrolls a row a notch
                        let rows = match delta {
                            MouseScrollDelta::LineDelta(_, y) => -y.signum() as i32 * (y.abs().ceil() as i32).max(1),
                            MouseScrollDelta::PixelDelta(p) => (-(p.y as f32) / 32.0).round() as i32,
                        };
                        s.scroll_presets(rows, &self.cfg);
                    } else {
                        s.scroll_by(dy);
                    }
                    let h = s.hit(s.cursor.0, s.cursor.1);
                    s.hover = h;
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } if self.slide_drag.is_some() => {
                self.slide_drag = None;
                if let Some(from) = self.slide_from.take() {
                    self.ab_note(from);
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } if self.ab_hold.is_some() => {
                self.ab_press(None);
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } if self.hsb_drag.is_some() => {
                // a click without a drag types a value; a drag keeps what it set
                if let Some((f, _, _, false, _)) = self.hsb_drag.take() {
                    self.settings_act(el, settings::Act::NumEdit(f));
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                let act = self.settings.as_ref().and_then(|s| s.hit(s.cursor.0, s.cursor.1));
                // a click anywhere but the asking row's check or cross keeps the preset
                if !matches!(act, Some(settings::Act::PresetDelete(_) | settings::Act::PresetClone(_))) {
                    if let Some(s) = self.settings.as_mut().filter(|s| s.del_confirm.is_some()) {
                        s.del_confirm = None;
                        s.window.request_redraw();
                    }
                }
                if let Some(settings::Act::Slide(f)) = act {
                    // press on a slider: the handle jumps under the pointer and follows it
                    let track = self.settings.as_ref().and_then(|s| s.anchor(settings::Act::Slide(f)).map(|(x, _, w)| (x, w, s.cursor.0)));
                    if let Some((x0, w, cx)) = track {
                        self.rename_end(true);
                        self.num_edit_end(true);
                        self.slide_drag = Some((f, x0, w));
                        self.slide_from = Some(self.preset_cfg());
                        self.slide_move(cx);
                    }
                    return;
                }
                if let Some(settings::Act::NumEdit(f)) = act {
                    if f.drags() {
                        // the field being typed in applies its text first
                        let x = self.settings.as_ref().map_or(0.0, |s| s.cursor.0);
                        self.num_edit_end(true);
                        self.hsb_drag = Some((f, x, f.spec(&self.cfg).0 as f32, false, 1.0));
                        return;
                    }
                }
                if let Some(settings::Act::AbHold(i)) = act {
                    // a value being typed applies first, so the compare sees it
                    self.num_edit_end(true);
                    self.ab_state();
                    self.ab_press(Some(i));
                    return;
                }
                if let Some(a) = act {
                    self.settings_act(el, a);
                }
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed && self.settings.as_ref().and_then(|s| s.capturing).is_some() =>
            {
                // Hotkey capture: Esc cancels, Backspace/Delete clears, modifiers alone wait.
                let Some(i) = self.settings.as_ref().and_then(|s| s.capturing) else { return };
                let PhysicalKey::Code(code) = event.physical_key else { return };
                if crate::bindings::is_modifier(code) {
                    return;
                }
                match code {
                    KeyCode::Escape => {}
                    KeyCode::Backspace | KeyCode::Delete => self.cfg.keys[i].key.clear(),
                    _ => {
                        self.cfg.keys[i].key = crate::bindings::key_text(self.mods, code);
                        self.cfg.keys[i].on = true;
                    }
                }
                if let Some(s) = &mut self.settings {
                    s.capturing = None;
                }
                self.settings_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed && self.settings.as_ref().is_some_and(|s| s.num_edit.is_some()) => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.num_edit_key(code, event.text.as_deref().unwrap_or(""));
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed && self.settings.as_ref().is_some_and(|s| s.renaming) => {
                match event.physical_key {
                    PhysicalKey::Code(KeyCode::Escape) => self.rename_end(false),
                    PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) => self.rename_end(true),
                    PhysicalKey::Code(KeyCode::Backspace) => {
                        let fresh = self.settings.as_mut().is_some_and(|s| std::mem::take(&mut s.rename_fresh));
                        if let Some(p) = settings::user_preset(&mut self.cfg) {
                            if fresh {
                                p.name.clear();
                            } else {
                                crate::text::pop_letter(&mut p.name);
                            }
                        }
                    }
                    _ => {
                        let typed: String = event.text.as_deref().unwrap_or("").chars().filter(|c| !c.is_control() && *c != '|').collect();
                        // the first key typed over a selected name replaces it
                        let fresh = !typed.is_empty() && self.settings.as_mut().is_some_and(|s| std::mem::take(&mut s.rename_fresh));
                        if let Some(p) = settings::user_preset(&mut self.cfg) {
                            if fresh {
                                p.name.clear();
                            }
                            for ch in typed.chars() {
                                if p.name.chars().count() < 40 {
                                    p.name.push(ch);
                                }
                            }
                        }
                    }
                }
                self.settings_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => match event.physical_key {
                PhysicalKey::Code(KeyCode::Escape) => self.settings_cancel(),
                PhysicalKey::Code(KeyCode::Enter | KeyCode::NumpadEnter) => self.settings_act(el, settings::Act::Ok),
                _ => {}
            },
            _ => {}
        }
    }

    /// Stop renaming a preset: keep the typed name, or put the old one back.
    /// An empty name always puts the old one back.
    fn rename_end(&mut self, keep: bool) {
        let Some(s) = &mut self.settings else { return };
        if !s.renaming {
            return;
        }
        s.renaming = false;
        s.rename_fresh = false;
        let orig = self.rename_orig.take().unwrap_or_default();
        if let Some(p) = settings::user_preset(&mut self.cfg) {
            if !keep || p.name.trim().is_empty() {
                p.name = orig;
            } else {
                p.name = p.name.trim().to_string();
            }
        }
        self.settings_redraw();
    }

    /// Stop typing into a number field: keep the value (clamped to its range), or put
    /// the old one back. Text that is not a number puts the old one back.
    fn num_edit_end(&mut self, keep: bool) {
        let Some((f, text)) = self.settings.as_mut().and_then(|s| s.num_edit.take()) else { return };
        let before = self.cfg.clone();
        let from = self.num_edit_from.take();
        let orig = self.num_edit_orig.take();
        match (keep, f.parse(&text), orig) {
            (true, Some(v), _) => f.set(&mut self.cfg, v),
            (_, _, Some(o)) => f.set(&mut self.cfg, o),
            _ => {}
        }
        self.apply_settings(&before);
        if let Some(p) = from {
            self.ab_note(p);
        }
        self.settings_redraw();
    }

    /// Dragging an H, S or B field: 200 design px cross the range, Shift 5 times faster.
    fn hsb_drag_move(&mut self, x: f32) {
        let Some((f, mut x0, mut v0, moved, mut fast)) = self.hsb_drag else { return };
        let sf = self.settings.as_ref().map_or(1.0, |s| s.window.scale_factor() as f32);
        let now_fast = if self.mods.shift_key() { 5.0 } else { 1.0 };
        if !moved && ((x - x0) / sf).abs() <= 3.0 {
            return;
        }
        if !moved || now_fast != fast {
            // start (or change speed) from here, with no jump over the dead zone
            x0 = x;
            v0 = f.spec(&self.cfg).0 as f32;
            fast = now_fast;
        }
        self.hsb_drag = Some((f, x0, v0, true, fast));
        let v = v0 + (x - x0) / sf * f.drag_step() * fast;
        // hue goes round; saturation and brightness stop at their ends
        let v = if f == settings::NumF::Hue { v.rem_euclid(360.0) } else { v };
        let before = self.cfg.clone();
        f.set(&mut self.cfg, v.round() as i64);
        self.apply_settings(&before);
        self.settings_redraw();
    }

    /// Dragging a preset field's slider: the handle's centre follows the pointer; the
    /// track's ends are half a handle in from its edges.
    fn slide_move(&mut self, x: f32) {
        let Some((f, x0, w)) = self.slide_drag else { return };
        let sf = self.settings.as_ref().map_or(1.0, |s| s.window.scale_factor() as f32);
        let k = 16.0 * sf;
        let frac = ((x - x0 - k / 2.0) / (w - k).max(1.0)).clamp(0.0, 1.0);
        let (_, _, lo, hi, _) = f.spec(&self.cfg);
        let v = lo + (frac * (hi - lo) as f32).round() as i64;
        if v == f.spec(&self.cfg).0 {
            return;
        }
        let before = self.cfg.clone();
        f.set(&mut self.cfg, v);
        self.apply_settings(&before);
        self.settings_redraw();
    }

    /// Start renaming the selected user preset, with all of its name selected.
    fn rename_start(&mut self, fresh: bool) {
        if settings::preset_locked(&self.cfg) {
            return;
        }
        let name = self.preset().name;
        if let Some(s) = &mut self.settings {
            if !s.renaming {
                s.renaming = true;
                s.rename_fresh = fresh;
                self.rename_orig = Some(name);
            }
        }
    }

    /// Add a user preset (selected, its name ready to type over) and show it in the list.
    fn preset_add(&mut self, p: crate::filters::Preset) {
        if crate::filters::builtin_count() + self.cfg.filter_presets.len() >= 255 {
            return;
        }
        self.cfg.filter_presets.push(p);
        self.cfg.filter = (crate::filters::builtin_count() + self.cfg.filter_presets.len() - 1) as u8;
        let i = self.cfg.filter as usize;
        if let Some(s) = &mut self.settings {
            s.reveal_preset(i, &self.cfg);
        }
        self.rename_start(true);
        self.invalidate();
    }

    /// Typing into a number field: show each valid value live.
    /// Start typing into number field `f`; `fresh`: the first key replaces the value.
    fn num_edit_begin(&mut self, f: settings::NumF, fresh: bool) {
        if f.editable(&self.cfg) {
            let start = f.plain(&self.cfg);
            self.num_edit_orig = Some(f.spec(&self.cfg).0);
            self.num_edit_from = Some(self.preset_cfg());
            self.num_fresh = fresh;
            if let Some(s) = &mut self.settings {
                s.num_edit = Some((f, start));
            }
        }
        self.settings_redraw();
    }

    /// Tab (Shift+Tab back): keep this field's value and type into the next number field
    /// on the page, in reading order, wrapping at the ends.
    fn num_edit_tab(&mut self, f: settings::NumF, back: bool) {
        let Some(s) = &self.settings else { return };
        let mut fields: Vec<(f32, f32, settings::NumF)> = s.num_fields().into_iter().filter(|x| x.2.editable(&self.cfg)).collect();
        fields.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        fields.dedup_by(|a, b| a.2 == b.2);
        let Some(i) = fields.iter().position(|x| x.2 == f) else { return };
        let n = fields.len();
        let next = fields[if back { (i + n - 1) % n } else { (i + 1) % n }].2;
        self.num_edit_end(true);
        self.num_edit_begin(next, true);
    }

    fn num_edit_key(&mut self, code: KeyCode, text: &str) {
        let Some(s) = &mut self.settings else { return };
        let Some((f, buf)) = &mut s.num_edit else { return };
        let f = *f;
        match code {
            KeyCode::Tab => return self.num_edit_tab(f, self.mods.shift_key()),
            KeyCode::Escape => return self.num_edit_end(false),
            KeyCode::Enter | KeyCode::NumpadEnter => return self.num_edit_end(true),
            KeyCode::Backspace => {
                if std::mem::take(&mut self.num_fresh) { buf.clear(); }
                buf.pop();
            }
            _ => {
                if !text.is_empty() && std::mem::take(&mut self.num_fresh) { buf.clear(); }
                for ch in text.chars() {
                    let ok = if f == settings::NumF::Hex {
                        ch.is_ascii_hexdigit() || (ch == '#' && buf.is_empty())
                    } else {
                        ch.is_ascii_digit() || (ch == '.' && f.decimals() && !buf.contains('.'))
                    };
                    if ok && buf.len() < 8 {
                        buf.push(ch);
                    }
                }
            }
        }
        // live preview: apply when the text is a number, without ending the edit
        if let Some(v) = f.parse(buf) {
            let before = self.cfg.clone();
            f.set(&mut self.cfg, v);
            self.apply_settings(&before);
        }
        self.settings_redraw();
    }

    fn settings_act(&mut self, el: &ActiveEventLoop, a: settings::Act) {
        use settings::Act;
        if !matches!(a, Act::PresetRename | Act::PresetSelect(_)) {
            self.rename_end(true);
        }
        if !matches!(a, Act::NumEdit(_)) {
            self.num_edit_end(true);
        }
        // Delete asks inline: the row's clone button becomes a red check (delete) and its
        // trash a cross (keep); anything else keeps the preset
        let confirm = self.settings.as_mut().and_then(|s| s.del_confirm.take());
        let a = match (a, confirm) {
            (Act::PresetDelete(i), Some(c)) if c == i => {
                self.settings_redraw();
                return;
            }
            (Act::PresetDelete(i), _) => {
                if let Some(s) = &mut self.settings {
                    s.del_confirm = Some(i);
                }
                self.settings_redraw();
                return;
            }
            (Act::PresetClone(i), Some(c)) if c == i => Act::PresetDelete(i),
            (a, _) => a,
        };
        let before = self.cfg.clone();
        match a {
            Act::Tab(i) => {
                if let Some(s) = &mut self.settings {
                    s.tab = i;
                }
                self.settings_redraw();
                return;
            }
            Act::Toggle(f) => f.toggle(&mut self.cfg),
            Act::Step(f, d) => f.step(&mut self.cfg, d),
            Act::Clear(f) => f.set(&mut self.cfg, String::new()),
            Act::Choice(f) => {
                // ArkImage's own dropdown (settings::Drop), so an option can describe itself
                // on hover; the current option starts in view
                let cur = f.get(&self.cfg) as usize;
                if let Some(s) = self.settings.as_mut() {
                    let Some((x, y, w)) = s.anchor(a) else { return };
                    let top = y - (32.0 * s.window.scale_factor()) as f32;
                    s.drop = Some(settings::Drop { f, x, y, w, top, first: cur.saturating_sub(3), hover: Some(cur), old: None, hover_at: Instant::now(), rows: Vec::new(), rect: (0.0, 0.0, 0.0, 0.0), fit: 0, bar: None, bar_hot: false, bar_drag: None, opened_at: Instant::now(), closing: None });
                    s.hover = None;
                }
                self.settings_redraw();
                return;
            }
            Act::Browse(f) => {
                let Some(w) = self.settings.as_ref().map(|s| s.window.clone()) else { return };
                let d = rfd::FileDialog::new().set_parent(&*w);
                let picked = if f == settings::PathF::Editor {
                    d.set_title("Select Image Editor").pick_file()
                } else {
                    d.set_title("Select Photo Folder").pick_folder()
                };
                match picked {
                    Some(p) => f.set(&mut self.cfg, p.display().to_string()),
                    None => return,
                }
            }
            Act::KeyToggle(i) => self.cfg.keys[i].on = !self.cfg.keys[i].on,
            Act::MouseToggle(i) => self.cfg.mouse[i].on = !self.cfg.mouse[i].on,
            Act::KeyCapture(i) => {
                if let Some(s) = &mut self.settings {
                    s.capturing = if s.capturing == Some(i) { None } else { Some(i) };
                }
                self.settings_redraw();
                return;
            }
            Act::KeyAction(i) | Act::MouseAction(i) => {
                let key = matches!(a, Act::KeyAction(_));
                let Some((x, y, w)) = self.settings.as_ref().and_then(|s| s.anchor(a).map(|(x, y, bw)| (x, y, bw, s.window.clone()))).map(|(x, y, bw, w)| {
                    self.below_w = Some(bw as f64);
                    (x, y, w)
                }) else { return };
                let cur = if key { &self.cfg.keys[i].action } else { &self.cfg.mouse[i].action };
                let cur = crate::bindings::index(cur);
                let items = crate::bindings::ACTIONS
                    .iter()
                    .enumerate()
                    .map(|(k, (_, lbl))| MenuEntry::Check(format!("bindopt:{k}"), lbl.to_string(), "", k == cur))
                    .collect();
                self.pending_bind = Some((key, i));
                self.popup(el, &w, items, x, y, &format!("{a:?}"));
                self.settings_redraw();
                return;
            }
            Act::ClearThumbs => {
                let (bytes, n) = crate::thumbcache::usage();
                crate::thumbcache::clear();
                self.msg(format!("Thumbnail cache cleared: {n} files, {}", fmt_size(bytes)));
                return;
            }
            Act::OpenIni => {
                self.cfg.save();
                open_text_file(&Config::path());
                return;
            }
            Act::NumUndo(f) => {
                let snap = self.settings.as_ref().map(|s| s.snapshot.clone());
                if let Some(v) = snap.and_then(|s| settings::undo_value(f, &self.cfg, &s)) {
                    self.num_edit_end(true);
                    let from = self.preset_cfg();
                    let before = self.cfg.clone();
                    f.set(&mut self.cfg, v);
                    self.apply_settings(&before);
                    self.ab_note(from);
                }
                return;
            }
            Act::NumEdit(f) => {
                if self.settings.as_ref().and_then(|s| s.num_edit.as_ref()).is_some_and(|(g, _)| *g == f) {
                    return; // already typing here
                }
                self.num_edit_end(true);
                let fresh = matches!(f, settings::NumF::Hex | settings::NumF::Hue | settings::NumF::Sat | settings::NumF::Bri);
                self.num_edit_begin(f, fresh);
                return;
            }
            Act::PresetRename => {
                self.rename_start(false);
                self.settings_redraw();
                return;
            }
            Act::PresetList | Act::Slide(_) | Act::AbHold(_) => return,
            Act::PresetSelect(i) => {
                // a second click on the selected user preset within 500 ms renames it
                let again = self.preset_click.is_some_and(|(j, t)| j == i && t.elapsed() < Duration::from_millis(500));
                self.preset_click = Some((i, Instant::now()));
                if self.cfg.filter as usize == i && again {
                    self.preset_click = None;
                    self.rename_start(false);
                    self.settings_redraw();
                    return;
                }
                if self.cfg.filter as usize != i {
                    self.rename_end(true);
                    self.cfg.filter = i as u8;
                    self.invalidate();
                }
            }
            Act::PresetNew => {
                let mut p = crate::filters::builtins().swap_remove(0);
                p.name = crate::filters::new_name(&self.cfg.filter_presets);
                self.preset_add(p);
            }
            Act::PresetClone(i) => {
                let mut p = crate::filters::get(&self.cfg.filter_presets, i as u8);
                p.name = crate::filters::clone_name(&self.cfg.filter_presets, &p.name);
                self.preset_add(p);
            }
            Act::PresetDelete(i) => {
                // indices shift: the previous kernel and value no longer name the same preset
                self.ab_kernel = None;
                self.ab_value = None;
                if let Some(k) = i.checked_sub(crate::filters::builtin_count()) {
                    if k < self.cfg.filter_presets.len() {
                        self.rename_end(true);
                        self.cfg.filter_presets.remove(k);
                        // the selection keeps its preset; deleting the selected one selects
                        // the one before it
                        let f = self.cfg.filter as usize;
                        if f >= i && f > 0 {
                            self.cfg.filter = (f - 1) as u8;
                        }
                        if let Some(s) = &mut self.settings {
                            s.scroll_presets(0, &self.cfg);
                        }
                    }
                }
                self.invalidate();
            }
            Act::Reset => {
                let w = self.settings.as_ref().map(|s| s.window.clone());
                let text = "Reset every setting, hotkey and mouse button to its default?\n\nYour filter presets, window position and last folder stay.";
                if !crate::dialog::ask(w.as_deref(), "Reset all settings", text, crate::dialog::Kind::Warn) {
                    return;
                }
                // presets, window geometry, last folder and the install flag are not settings
                let old = std::mem::take(&mut self.cfg);
                self.cfg = Config {
                    filter_presets: old.filter_presets,
                    last_folder: old.last_folder,
                    install_offered: old.install_offered,
                    update_checked: old.update_checked,
                    win_x: old.win_x,
                    win_y: old.win_y,
                    win_w: old.win_w,
                    win_h: old.win_h,
                    win_max: old.win_max,
                    win_monitor: old.win_monitor,
                    ..Config::default()
                };
                self.msg("Settings reset. OK keeps them, Cancel undoes.");
            }
            Act::GitHub => {
                crate::update::open_repo_page();
                return;
            }
            Act::StatusTip => return,
            Act::CheckUpdate => {
                if let Some(s) = &mut self.settings {
                    s.set_upd(crate::settings::Upd::Checking);
                }
                crate::update::spawn_check(self.proxy.clone(), true);
                self.settings_redraw();
                return;
            }
            Act::MakeDefault => {
                #[cfg(target_os = "macos")]
                crate::mac::spawn_make_default(self.proxy.clone());
                self.settings_redraw();
                return;
            }
            Act::Install => {
                if let Some(s) = &mut self.settings {
                    s.card = Some(crate::install::Card::Install(crate::install::is_installed()));
                    s.card_hover = None;
                }
                self.settings_redraw();
                return;
            }
            Act::Cancel => {
                self.settings_cancel();
                return;
            }
            Act::Ok => {
                self.cfg.save();
                self.settings = None;
                self.ab_press(None);
                return;
            }
        }
        self.apply_settings(&before);
    }

    fn settings_cancel(&mut self) {
        let Some(s) = self.settings.take() else { return };
        self.ab_hold = None;
        let before = self.cfg.clone();
        self.cfg = s.snapshot;
        self.apply_settings(&before);
    }

    /// Bring the running app in line with `self.cfg` after it changed from `before`.
    fn apply_settings(&mut self, before: &Config) {
        let c = self.cfg.clone();
        if c.exif_rotate != before.exif_rotate {
            self.exif_flag.store(c.exif_rotate, Ordering::Relaxed);
            self.cache.borrow_mut().clear();
            self.failed.borrow_mut().clear();
            self.current = None;
            self.show_current();
        }
        if c.sort != before.sort || c.sort_desc != before.sort_desc {
            self.resort();
        }
        if c.view_mode != before.view_mode || c.stretch_small != before.stretch_small || c.align_top != before.align_top {
            self.view.user_zoom = None;
            self.view.pan_reset = true;
        }
        // live preview: redraw the viewer with the changed filter preset
        // (the scaled-image key holds the preset's fingerprint, so a redraw re-filters)
        if c.filter != before.filter || c.filter_presets != before.filter_presets || c.interp != before.interp {
            self.request_redraw();
        }
        if c.thumb_cache_mb != before.thumb_cache_mb {
            self.thumb_jobs.disk.store(c.thumb_cache_mb > 0, Ordering::Relaxed);
        }
        self.invalidate();
        self.settings_redraw();
    }

    pub fn drain_menu_events(&mut self, el: &ActiveEventLoop) {
        let mut ids = Vec::new();
        while let Ok(ev) = muda::MenuEvent::receiver().try_recv() {
            ids.push(ev.id.0.clone());
        }
        for id in ids {
            self.menu_action(el, &id);
        }
    }

    /// True when the open playlist is a comic-book archive.
    fn archive_open(&self) -> bool {
        self.playlist.as_ref().is_some_and(|p| source::is_archive(&p.container))
    }

    /// True when the open archive reads right to left (its pages reversed).
    fn rtl_on(&self) -> bool {
        self.playlist.as_ref().is_some_and(|p| self.rtl_for.as_deref() == Some(p.container.as_path()))
    }

    /// Reverse the open archive's pages, keeping the current page shown.
    fn toggle_rtl(&mut self) {
        if !self.archive_open() {
            return;
        }
        let on = self.rtl_on();
        let Some(pl) = &mut self.playlist else { return };
        // read the shared list backwards; the index stays on the same page
        let last = pl.len().saturating_sub(1);
        pl.index = last - pl.index.min(last);
        pl.rev = !pl.rev;
        self.rtl_for = if on { None } else { Some(pl.container.clone()) };
        self.request_redraw();
    }

    fn resort(&mut self) {
        let Some(pl) = &self.playlist else { return };
        let c = pl.container.clone();
        // an archive keeps its page order (and its reading direction) whatever the sort
        if source::is_archive(&c) {
            return;
        }
        let cur = self.cur_entry();
        if let Ok(mut np) = source::open(&c, self.cfg.sort, self.cfg.sort_desc) {
            if let Some(i) = cur.and_then(|e| np.iter().position(|x| *x == e)) {
                np.index = i;
            }
            self.set_playlist(np);
        }
    }

    fn open_in_shell(p: &Path) {
        #[cfg(windows)]
        let _ = Command::new("explorer").arg(p).spawn();
        #[cfg(target_os = "macos")]
        let _ = Command::new("open").arg(p).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let _ = Command::new("xdg-open").arg(p).spawn();
    }

    fn menu_action(&mut self, el: &ActiveEventLoop, id: &str) {
        if let Some(n) = id.strip_prefix("bindopt:") {
            if let (Some((key, i)), Some((aid, _))) = (self.pending_bind.take(), n.parse::<usize>().ok().and_then(|k| crate::bindings::ACTIONS.get(k))) {
                let b = if key { &mut self.cfg.keys[i] } else { &mut self.cfg.mouse[i] };
                b.action = aid.to_string();
                b.on = true;
                self.settings_redraw();
            }
            return;
        }
        if let Some(n) = id.strip_prefix("cfgopt:") {
            if let (Some(f), Ok(v)) = (self.pending_choice.take(), n.parse::<u8>()) {
                let before = self.cfg.clone();
                f.set(&mut self.cfg, v);
                self.apply_settings(&before);
            }
            return;
        }
        if let Some(q) = id.strip_prefix("spd:").and_then(|q| q.parse::<u32>().ok()) {
            self.set_anim_speed(q as f32 / 4.0);
            return;
        }
        match id {
            "open" => self.open_dialog(),
            "open_folder" => self.open_folder_dialog(),
            "close" => self.close(),
            "reveal" => self.reveal(),
            "reveal_all" => self.reveal_all = true,
            "closedup" => self.close_dups = true,
            "fedit" => self.open_settings(el, settings::FILTERS_TAB),
            _ if id.starts_with('f') && id[1..].parse::<u8>().is_ok() => {
                let i = id[1..].parse::<u8>().unwrap();
                if (i as usize) < crate::filters::builtin_count() + self.cfg.filter_presets.len() {
                    self.cfg.filter = i;
                    self.invalidate();
                    self.msg(&format!("Filter: {}", self.preset().name));
                }
            }
            "ip0" | "ip1" | "ip2" | "ip3" | "ip4" => {
                self.cfg.interp = id.as_bytes()[2] - b'0';
                if self.cfg.filter == 0 {
                    self.cfg.filter = 1;
                }
                self.invalidate();
            }
            "next" => self.next(),
            "prev" => self.prev(),
            "first" => self.go_to(0),
            "last" => {
                let l = self.len();
                self.go_to(l.saturating_sub(1));
            }
            "next10" => self.step(10, true),
            "prev10" => self.step(-10, true),
            "rnext" => self.random(),
            "rprev" => self.random_back(),
            "nextdir" => self.container_step(true, true),
            "prevdir" => self.container_step(false, true),
            "neg" => {
                self.view.negative = !self.view.negative;
                self.invalidate();
            }
            "gamma" => {
                self.view.gamma = !self.view.gamma;
                self.invalidate();
            }
            "flipv" => {
                self.view.flip_v = !self.view.flip_v;
                self.invalidate();
            }
            "fliph" => {
                self.view.flip_h = !self.view.flip_h;
                self.invalidate();
            }
            "sort0" | "sort1" | "sort2" | "sort3" => {
                self.cfg.sort = id.as_bytes()[4] - b'0';
                self.resort();
            }
            "sortdesc" => {
                self.cfg.sort_desc = !self.cfg.sort_desc;
                self.resort();
            }
            "stretch" => {
                self.cfg.stretch_small = !self.cfg.stretch_small;
                self.view.user_zoom = None;
                self.invalidate();
            }
            "mode0" => self.set_mode(0),
            "mode1" => self.set_mode(1),
            "mode2" => self.set_mode(2),
            "zin" => self.zoom_step(true, None),
            "zout" => self.zoom_step(false, None),
            "zfix" => self.view.zoom_fixed = !self.view.zoom_fixed,
            "z100" => self.zoom_to(1.0, None),
            "zin1" => self.zoom_pct(1.0),
            "zout1" => self.zoom_pct(-1.0),
            "rot0" => {
                self.view.rotation = 0;
                self.rotate(0);
            }
            "rotl" => self.rotate(3),
            "rotr" => self.rotate(1),
            "rot180" => self.rotate(2),
            "info" => {
                self.show_info = !self.show_info;
                self.request_redraw();
            }
            "name" => {
                self.show_name = !self.show_name;
                self.request_redraw();
            }
            "copyinfo" => self.copy_info(),
            "full" => self.toggle_fullscreen(),
            "ontop" => self.toggle_on_top(),
            "locktop" => {
                self.cfg.lock_top = !self.cfg.lock_top;
                self.request_redraw();
            }
            "lockbar" => {
                self.cfg.lock_bottom = !self.cfg.lock_bottom;
                self.request_redraw();
            }
            "reload" => self.reload_config(),
            "help" => {
                self.show_help = !self.show_help;
                self.help_at = Instant::now();
                self.request_redraw();
            }
            "rename" => self.rename_begin(),
            "ed_cut" => self.field_clip(true),
            "ed_copy" => self.field_clip(false),
            "ed_paste" => self.field_paste(),
            "ed_all" => self.with_field(|f| f.select_all()),
            "delete" => self.delete_current(),
            "copy1" => self.to_photo_folder(1, false),
            "move1" => self.to_photo_folder(1, true),
            "copy2" => self.to_photo_folder(2, false),
            "pfset" => self.open_settings(el, settings::TABS.len() - 1),
            "pfopen" => {
                let p = PathBuf::from(&self.cfg.photo_folder1);
                Self::open_in_shell(&p);
            }
            "pfopen2" => {
                let p = PathBuf::from(&self.cfg.photo_folder2);
                Self::open_in_shell(&p);
            }
            "editor" => self.open_editor(),
            "clip" => self.copy_image(),
            "config" => self.open_settings(el, 0),
            "exit" => self.exit(el),
            "closeall" => {
                self.modal = Some(crate::install::Card::CloseAll(crate::install::OPEN_WINDOWS.load(std::sync::atomic::Ordering::Relaxed)));
                self.modal_hover = None;
                self.request_redraw();
            }
            "pageselect" => self.open_picker(),
            _ => {}
        }
    }

    // ---------- Select Image (thumbnail grid) ----------

    fn picker_grid(&self) -> Option<picker::Grid> {
        let w = self.window.as_ref()?;
        let sz = w.inner_size();
        Some(self.picker.grid(sz.width as f32, sz.height as f32, self.sf()))
    }

    fn open_picker(&mut self) {
        if self.len() == 0 {
            return;
        }
        crate::trace("picker open");
        let now = self.playlist.as_ref().and_then(|pl| Some((pl.container.clone(), std::fs::metadata(&pl.container).ok()?.modified().ok()?)));
        if now != self.picker.dir_time {
            self.picker.thumbs.clear();
            self.picker.failed.clear();
            self.picker.dir_time = now;
        }
        self.picker.open = true;
        self.opened_behind.clear();
        self.picker_left = false;
        self.picker.sel = self.index();
        self.picker.hover = None;
        if let Some(g) = self.picker_grid() {
            let n = self.len();
            self.picker.center_on_sel(&g, n);
        }
        self.request_redraw();
    }

    fn close_picker(&mut self) {
        self.picker.open = false;
        self.picker_left = true;
        self.picker_multi_off();
        // drop queued thumbnail work and the cached background
        self.picker.bg.clear();
        self.thumb_jobs.clear();
        self.request_redraw();
    }

    /// Where the cursor is over the picker: on the close button, outside the panel, or neither.
    fn picker_close_at_cursor(&self) -> (bool, bool) {
        let Some(sz) = self.window.as_ref().map(|w| w.inner_size()) else { return (false, false) };
        let (w, h, sf) = (sz.width as f32, sz.height as f32, self.sf());
        let (x, y) = (self.cursor.0 as f32, self.cursor.1 as f32);
        let (x0, y0, x1, y1) = picker::close_rect(w, h, sf);
        let (px, py, pw, ph) = picker::panel_rect(w, h, sf);
        (x >= x0 && x < x1 && y >= y0 && y < y1, x < px || x >= px + pw || y < py || y >= py + ph)
    }

    fn picker_bar(&self) -> Option<picker::Bar> {
        let sz = self.window.as_ref()?.inner_size();
        self.picker.bar(sz.width as f32, sz.height as f32, self.sf(), self.len())
    }

    fn picker_index_at_cursor(&self) -> Option<usize> {
        let g = self.picker_grid()?;
        self.picker.index_at(&g, self.cursor.0 as f32, self.cursor.1 as f32, self.len())
    }

    /// Open cell `i` in a new window behind this one; the grid stays as it is.
    fn picker_open_behind(&mut self, i: usize) {
        if let Some(e) = self.playlist.as_ref().and_then(|pl| pl.get(i).cloned()) {
            self.open_behind.push(e);
        }
    }

    /// The handle a window opened behind this one needs.
    pub fn win(&self) -> Option<Arc<Window>> {
        self.window.clone()
    }

    fn picker_multi_off(&mut self) {
        self.picker.multi = false;
        self.picker.chosen.clear();
        self.picker.strip_hover = None;
        self.picker.strip_hits.clear();
        self.request_redraw();
    }

    /// Toggle cell `i` in the chosen set; the first toggle starts multi-select.
    fn picker_toggle(&mut self, i: usize) {
        let Some(e) = self.playlist.as_ref().and_then(|pl| pl.get(i).cloned()) else { return };
        self.picker.multi = true;
        self.picker.sel = i;
        if !self.picker.chosen.remove(&e) {
            self.picker.chosen.insert(e);
        }
        self.request_redraw();
    }

    /// The chosen images in list order.
    fn picker_chosen(&self) -> Vec<Entry> {
        let Some(pl) = &self.playlist else { return Vec::new() };
        pl.iter().filter(|e| self.picker.chosen.contains(*e)).cloned().collect()
    }

    fn picker_strip(&mut self, id: &str) {
        match id {
            "ms_all" => {
                if let Some(pl) = &self.playlist {
                    self.picker.chosen = pl.iter().cloned().collect();
                }
                self.request_redraw();
            }
            "ms_none" => self.picker_multi_off(),
            "ms_move" => self.picker_transfer(true),
            "ms_copy" => self.picker_transfer(false),
            "ms_delete" => self.picker_delete(),
            _ => {}
        }
    }

    /// Copy or move the chosen images into a folder the user picks.
    fn picker_transfer(&mut self, mv: bool) {
        let list = self.picker_chosen();
        if list.is_empty() {
            return;
        }
        let n = list.len();
        let mut d = rfd::FileDialog::new().set_title(format!("{} {} image{} to", if mv { "Move" } else { "Copy" }, n, if n == 1 { "" } else { "s" }));
        if let Some(w) = &self.window {
            d = d.set_parent(&**w);
        }
        // test hook: ARKIMAGE_TEST_FOLDER=<path> stands in for the folder dialog
        let Some(dir) = std::env::var_os("ARKIMAGE_TEST_FOLDER").map(PathBuf::from).or_else(|| d.pick_folder()) else { return };
        let (mut done, mut there, mut failed, mut inzip) = (0usize, 0usize, 0usize, 0usize);
        let mut gone = std::collections::HashSet::new();
        for e in &list {
            let dst = dir.join(e.name());
            if dst.exists() {
                there += 1;
                continue;
            }
            let r = match (e, mv) {
                (Entry::File(p), true) => std::fs::rename(p, &dst).or_else(|_| std::fs::copy(p, &dst).and_then(|_| std::fs::remove_file(p))),
                (Entry::File(p), false) => std::fs::copy(p, &dst).map(|_| ()),
                (Entry::Zip { .. }, true) => {
                    inzip += 1;
                    continue;
                }
                (Entry::Zip { .. }, false) => e.read_bytes().and_then(|b| std::fs::write(&dst, b)),
            };
            match r {
                Ok(()) => {
                    done += 1;
                    if mv {
                        gone.insert(e.clone());
                    }
                }
                Err(_) => failed += 1,
            }
        }
        let mut m = format!("{} {} image{} to {}", if mv { "Moved" } else { "Copied" }, done, if done == 1 { "" } else { "s" }, dir.display());
        if there > 0 {
            m += &format!("; {there} already there");
        }
        if inzip > 0 {
            m += &format!("; {inzip} inside a compressed file");
        }
        if failed > 0 {
            m += &format!("; {failed} failed");
        }
        self.msg(m);
        if !gone.is_empty() {
            self.remove_from_list(&gone);
        }
    }

    /// Send the chosen images to the Recycle Bin (Trash), after asking.
    fn picker_delete(&mut self) {
        let files: Vec<(Entry, PathBuf)> = self
            .picker_chosen()
            .into_iter()
            .filter_map(|e| if let Entry::File(p) = &e { Some((e.clone(), p.clone())) } else { None })
            .collect();
        if files.is_empty() {
            if !self.picker.chosen.is_empty() {
                self.msg("Images inside a compressed file can't be deleted alone.");
            }
            return;
        }
        let n = files.len();
        let bin = if cfg!(target_os = "macos") { "Trash" } else { "Recycle Bin" };
        let text = if n == 1 {
            format!("Are you sure you want to move this file to the {bin}?\n\n{}", files[0].1.display())
        } else {
            format!("Are you sure you want to move these {n} files to the {bin}?")
        };
        // test hook: ARKIMAGE_TEST_CONFIRM=1 answers Yes without the dialog
        let yes = std::env::var_os("ARKIMAGE_TEST_CONFIRM").is_some();
        if !yes && !crate::dialog::ask(self.window.as_deref(), "ArkImage", &text, crate::dialog::Kind::Warn) {
            return;
        }
        let r = trash::delete_all(files.iter().map(|(_, p)| p));
        // whatever the result, drop the files that are gone from disk
        let gone: std::collections::HashSet<Entry> = files.iter().filter(|(_, p)| !p.exists()).map(|(e, _)| e.clone()).collect();
        match r {
            Ok(()) => self.msg(format!("Deleted {} image{}", gone.len(), if gone.len() == 1 { "" } else { "s" })),
            Err(err) => self.msg(format!("Deleted {} of {n}; {err}", gone.len())),
        }
        if !gone.is_empty() {
            self.remove_from_list(&gone);
        }
    }

    /// Take `gone` out of the list; the shown image stays, or the next one left takes its place.
    fn remove_from_list(&mut self, gone: &std::collections::HashSet<Entry>) {
        let (keep, len) = {
            let Some(pl) = &mut self.playlist else { return };
            // the first entry at or after the shown one that stays, else the last that stays
            let n = pl.entries.len();
            let keep = (pl.index..n).chain((0..pl.index.min(n)).rev()).find_map(|i| pl.get(i).filter(|e| !gone.contains(*e)).cloned());
            let l = source::remove_many(&pl.container, gone).unwrap_or_else(|| Arc::new(pl.entries.iter().filter(|e| !gone.contains(*e)).cloned().collect()));
            pl.entries = l;
            (keep, pl.entries.len())
        };
        {
            let mut c = self.cache.borrow_mut();
            for e in gone {
                c.remove(e);
            }
        }
        for e in gone {
            self.picker.chosen.remove(e);
        }
        if len == 0 {
            self.close();
            return;
        }
        let Some(pl) = &self.playlist else { return };
        self.pos_map = source::pos_map(&pl.entries);
        let at = keep.and_then(|e| self.pos_map.get(&e).copied()).unwrap_or(0);
        let idx = pl.flip(at);
        self.picker.sel = self.picker.sel.min(len - 1);
        self.go_to(idx);
        self.slide = None;
    }

    fn picker_key(&mut self, code: KeyCode) {
        let Some(g) = self.picker_grid() else { return };
        let n = self.len() as isize;
        let cols = g.cols as isize;
        let page = cols * ((g.view_h / g.ch).floor() as isize).max(1);
        let s = self.picker.sel as isize;
        let t = match code {
            KeyCode::Escape | KeyCode::Backspace => return self.close_picker(),
            KeyCode::Space if self.picker.multi => return self.picker_toggle(self.picker.sel),
            KeyCode::Enter | KeyCode::NumpadEnter | KeyCode::Space => {
                let i = self.picker.sel;
                self.go_to(i);
                return self.close_picker();
            }
            KeyCode::ArrowLeft => s - 1,
            KeyCode::ArrowRight => s + 1,
            KeyCode::ArrowUp => s - cols,
            KeyCode::ArrowDown => s + cols,
            KeyCode::PageUp => s - page,
            KeyCode::PageDown => s + page,
            KeyCode::Home => 0,
            KeyCode::End => n - 1,
            _ => return,
        };
        self.picker.sel = t.clamp(0, n - 1) as usize;
        self.picker.reveal(&g, n as usize);
        self.request_redraw();
    }

    // ---------- window geometry ----------

    /// The saved window rect, if it still lands on a connected monitor (at least 64x64 px
    /// visible). The monitor it was closed on is preferred; a rect larger than that
    /// monitor is shrunk to fit. None means first run or a monitor that is gone.
    fn saved_rect(&self, el: &ActiveEventLoop) -> Option<(i32, i32, u32, u32)> {
        let c = &self.cfg;
        if c.win_w == 0 || c.win_h == 0 {
            return None;
        }
        let (x, y, w, h) = (c.win_x, c.win_y, c.win_w as i32, c.win_h as i32);
        let overlap = |m: &winit::monitor::MonitorHandle| {
            let (mp, ms) = (m.position(), m.size());
            let ox = (x + w).min(mp.x + ms.width as i32) - x.max(mp.x);
            let oy = (y + h).min(mp.y + ms.height as i32) - y.max(mp.y);
            ox.max(0) as i64 * oy.max(0) as i64
        };
        let monitors: Vec<_> = el.available_monitors().collect();
        let named = monitors.iter().find(|m| m.name().as_deref() == Some(c.win_monitor.as_str()) && overlap(m) >= 64 * 64);
        let best = named.or_else(|| monitors.iter().filter(|m| overlap(m) >= 64 * 64).max_by_key(|m| overlap(m)))?;
        let ms = best.size();
        Some((x, y, (w as u32).min(ms.width), (h as u32).min(ms.height)))
    }

    /// Remember the restored rect and maximized state; called on every move and resize.
    fn track_geometry(&mut self) {
        let Some(w) = &self.window else { return };
        if self.fullscreen || w.is_minimized() == Some(true) {
            return;
        }
        let max = is_maximized(&w);
        self.was_max = max;
        if !max {
            if let Ok(p) = w.outer_position() {
                let s = w.inner_size();
                self.geom = Some((p.x, p.y, s.width, s.height));
            }
        }
    }

    fn store_geometry(&mut self) {
        let Some(w) = &self.window else { return };
        if let Some((x, y, gw, gh)) = self.geom {
            (self.cfg.win_x, self.cfg.win_y, self.cfg.win_w, self.cfg.win_h) = (x, y, gw, gh);
        }
        self.cfg.win_max = self.was_max;
        self.cfg.win_fs = self.fullscreen;
        if let Some(name) = w.current_monitor().and_then(|m| m.name()) {
            self.cfg.win_monitor = name;
        }
    }

    /// Close this window. The master drops closed viewers and quits after the last one.
    pub fn exit(&mut self, _el: &ActiveEventLoop) {
        self.store_geometry();
        self.cfg.save();
        self.closed = true;
        self.settings = None;
        if let Some(w) = &self.window {
            w.set_visible(false);
        }
    }

    /// Frame count of the current image when it animates and plays; None otherwise.
    fn anim_frames(&self) -> Option<usize> {
        let n = self.current.as_ref()?.1.frame_count();
        (n > 1).then_some(n)
    }

    /// Scrub: show the frame under the cursor and hold it while the button is down.
    fn anim_seek(&mut self) {
        let Some(n) = self.anim_frames() else { return };
        // the track as last drawn: its grab area is the track plus 8 px on each side
        let Some(h) = self.hits.iter().find(|h| h.id == "anim_slider") else { return };
        let pad = 8.0 * self.sf();
        let (tx, tw) = (h.x0 + pad, (h.x1 - h.x0 - 2.0 * pad).max(1.0));
        let frac = ((self.cursor.0 as f32 - tx) / tw).clamp(0.0, 1.0);
        let f = ((frac * n as f32) as usize).min(n - 1);
        self.next_frame_at = None;
        if f != self.frame_idx {
            self.frame_idx = f;
            self.base = None;
        }
        self.request_redraw();
    }

    // Speed pill helpers: added 2026-11-16 by Claude on the Mac (see docs/windows-handoff.md).
    /// A frame's display time at the chosen speed: its delay (10 ms floor) over the speed,
    /// and never under 4 ms, the shortest wait the event loop keeps reliably.
    fn frame_ms(&self, delay_ms: u32) -> u64 {
        ((delay_ms.max(10) as f32 / self.anim_speed).round() as u64).max(4)
    }

    /// Format pill text: the file's extension in capitals ("GIF", "WEBP", "JSON", "LOTTIE"),
    /// except an animated PNG, which reads "APNG".
    fn anim_format(&self) -> String {
        let Some((e, d)) = &self.current else { return String::new() };
        if d.format.starts_with("APNG") {
            return "APNG".into();
        }
        e.ext().to_ascii_uppercase()
    }

    /// Frames per second shown in the speed pill: the current frame's rate at this speed.
    fn anim_fps(&self) -> u32 {
        let Some((_, d)) = &self.current else { return 0 };
        let ms = self.frame_ms(d.frame_delay(self.frame_idx));
        (1000.0 / ms as f32).round() as u32
    }

    fn set_anim_speed(&mut self, v: f32) {
        self.anim_speed = v.clamp(0.25, 4.0);
        // re-time the frame on screen from now, so a slower speed takes effect at once
        if self.next_frame_at.is_some() {
            if let Some(d) = self.current.as_ref().map(|c| c.1.clone()) {
                let ms = self.frame_ms(d.frame_delay(self.frame_idx));
                self.next_frame_at = Some(Instant::now() + Duration::from_millis(ms));
            }
        }
        self.request_redraw();
    }

    fn advance_frame(&mut self, now: Instant) {
        let Some(d) = self.current.as_ref().map(|c| c.1.clone()) else { return };
        let n = d.frame_count();
        if n < 2 {
            self.next_frame_at = None;
            return;
        }
        self.frame_idx = (self.frame_idx + 1) % n;
        let delay = self.frame_ms(d.frame_delay(self.frame_idx));
        // Keep cadence; do not fall behind after a slow frame.
        let mut next = self.next_frame_at.unwrap_or(now) + Duration::from_millis(delay);
        if next < now {
            next = now + Duration::from_millis(delay);
        }
        self.next_frame_at = Some(next);
        self.base = None;
        // only the frame changed: the animation row can be redrawn alone (ui_dirty stays)
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }
}

impl App {
    /// Create this viewer's window. `cascade` places it at that position (another window
    /// is already open) instead of the saved geometry.
    pub fn resumed(&mut self, el: &ActiveEventLoop, place: Place) {
        if self.window.is_some() {
            return;
        }
        let (cascade, exact) = match &place {
            Place::Saved => (None, None),
            Place::Cascade(x, y) => (Some((*x, *y)), None),
            Place::Exact(s) => (None, Some(s.clone())),
        };
        let mut attrs = Window::default_attributes()
            .with_title(crate::config::app_title())
            .with_inner_size(LogicalSize::new(1280.0, 860.0))
            .with_decorations(false)
            .with_window_icon(crate::icon::window_icon())
            .with_visible(false);
        #[cfg(windows)]
        {
            // large icon (taskbar, Alt+Tab); with_window_icon sets only the small one
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = attrs.with_taskbar_icon(crate::icon::window_icon());
        }
        // macOS: a titled, resizable window with its title bar hidden and the content drawn
        // beneath it, not a borderless one. It keeps native corners, shadow and resize edges,
        // and winit can read the zoomed state directly: for a borderless window it adds a title
        // bar for a moment, which moved the window 32 pt, sent Moved, and looped forever.
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attrs = attrs
                .with_decorations(true)
                .with_titlebar_transparent(true)
                .with_title_hidden(true)
                .with_fullsize_content_view(true)
                .with_titlebar_buttons_hidden(true);
        }
        // Reopen where the window was closed: same monitor, size, position, maximized state.
        // A second window opens 32 px down and right of the newest one, not maximized.
        let restored = match (cascade, &exact) {
            (_, Some(s)) => {
                // crash restore: the window's own last geometry and state
                self.cfg.win_max = s.max;
                Some((s.x, s.y, s.w, s.h))
            }
            (Some((x, y)), None) => {
                self.cfg.win_max = false;
                self.saved_rect(el).map(|(_, _, w, h)| (x + 32, y + 32, w, h)).or(Some((x + 32, y + 32, 1280, 860)))
            }
            (None, None) => self.saved_rect(el),
        };
        if let Some((x, y, w, h)) = restored {
            attrs = attrs
                .with_position(winit::dpi::PhysicalPosition::new(x, y))
                .with_inner_size(winit::dpi::PhysicalSize::new(w, h));
        }
        // a window that opens on another monitor than the one in use shows without taking
        // the focus from it (the user's request: work there goes on undisturbed)
        #[cfg(windows)]
        {
            self.opens_quietly = restored.is_some_and(|(x, y, w, h)| other_monitor_than_foreground(x + w as i32 / 2, y + h as i32 / 2));
            crate::trace(&format!("opens on {:?}; another monitor than the one in use: {}", restored, self.opens_quietly));
            if self.opens_quietly {
                attrs = attrs.with_active(false);
            }
        }
        if self.behind.is_some() {
            self.opens_quietly = true;
            attrs = attrs.with_active(false);
        }
        crate::trace("resumed");
        let win = Arc::new(el.create_window(attrs).expect("create window"));
        self.geom = restored.map(|r| (r.0, r.1, r.2, r.3));
        self.was_max = self.cfg.win_max && restored.is_some();
        if self.was_max {
            // maximizing shows and activates a window at once: one that opens behind
            // another stays unseen meanwhile, and gives the focus back below
            if self.behind.is_some() {
                cloak(&win, true);
            }
            win.set_maximized(true);
        }
        crate::trace("window created");
        self.gpu_cfg = self.gpu_wanted();
        if self.gpu_cfg {
            self.gpu = crate::gpu::GpuWin::new(win.clone());
            crate::gpu::DECODE_TO_GPU.store(self.gpu.is_some(), Ordering::Relaxed);
        }
        self.window = Some(win);
        if self.gpu.is_none() {
            self.cpu_surface();
        }
        if let Some(p) = self.pending_open.take() {
            self.open_path(&p);
        }
        if let Some(s) = exact.as_ref().filter(|s| !s.label.is_empty()) {
            self.open_label(&s.label);
        }
        self.update_title();
        // Show only now: placed, maximized if saved so, and with a first frame drawn.
        // (Created visible, a saved-maximized window showed for 19 ms on the primary
        // monitor at 312,312 before it moved to its own monitor.)
        // A hidden window drops the frame, and a shown one is white until its first
        // paint; so show it cloaked, draw, and uncloak once a frame with the image is
        // presented (render calls reveal_if_ready), at most REVEAL_WAIT later.
        if let Some(w) = self.window.clone() {
            cloak(&w, true);
            w.set_visible(true);
            let front = self.behind.take();
            #[cfg(windows)]
            if self.opens_quietly && front.is_none() {
                raise_quietly(&w);
            }
            if let Some(f) = front {
                if self.was_max {
                    f.focus_window();
                }
                put_behind(&w, &f);
            }
            self.reveal_by = Some(Instant::now() + REVEAL_WAIT);
            self.render();
        }
        // full screen: a crash restore uses the window's own state; a normal start (not a
        // cascaded second window) reopens in full screen if it was closed so
        if exact.as_ref().map(|s| s.fs).unwrap_or(cascade.is_none() && self.cfg.win_fs) {
            // asked while the window is still appearing, macOS enters full screen and
            // leaves it again within 2 s; so ask a moment after it is shown
            self.fs_restore_at = Some(Instant::now() + Duration::from_millis(400));
        }
        self.request_redraw();
    }

    /// A thumbnail finished (the master already marked it done); keep it if the grid is open.
    pub fn on_thumb(&mut self, e: &Entry, t: &Option<Arc<RgbaImage>>) {
        if self.picker.open {
            self.picker.insert(e.clone(), t.clone());
            self.request_redraw();
        }
    }

    pub fn outer_position(&self) -> Option<(i32, i32)> {
        self.window.as_ref()?.outer_position().ok().map(|p| (p.x, p.y))
    }

    pub fn focus(&self) {
        if self.opens_quietly {
            return;
        }
        if let Some(w) = &self.window {
            w.focus_window();
        }
    }

    /// Bring this window to the front with the focus, also one that opened quietly.
    pub fn switch_to(&mut self) {
        self.opens_quietly = false;
        if let Some(w) = &self.window {
            w.set_minimized(false);
        }
        self.focus();
    }

    pub fn is_focused(&self) -> bool {
        self.window.as_ref().map(|w| w.has_focus()).unwrap_or(false)
    }

    /// Take a config changed in another window and apply it here.
    pub fn set_config(&mut self, c: Config) {
        let before = std::mem::replace(&mut self.cfg, c);
        self.apply_settings(&before);
        // the newest sort order holds for every window
        if (before.sort, before.sort_desc) != (self.cfg.sort, self.cfg.sort_desc) {
            self.resort();
        }
    }

    /// True if this window's main window or settings dialog has id `id`.
    pub fn owns(&self, id: WindowId) -> bool {
        self.window.as_ref().map(|w| w.id()) == Some(id) || self.settings.as_ref().map(|s| s.window.id()) == Some(id)
    }

    pub fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, ev: WindowEvent) {
        // Drop the click that closed a popup (see stale_click), in every window.
        match &ev {
            WindowEvent::CursorMoved { .. } if !moved_by_press() => {
                if let Some(p) = &mut self.popup_closed {
                    p.2 = true;
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, .. } if self.stale_click() => {
                crate::trace("click after popup dropped");
                self.popup_closed = None;
                return;
            }
            _ => {}
        }
        if self.settings.as_ref().map(|s| s.window.id()) == Some(id) {
            self.settings_event(el, ev);
            return;
        }
        // zooming, panning, clicking or typing in a window that kept only its screen-sized
        // copy brings the full image back (a scroll or pinch reaches a window without
        // focusing it on the Mac)
        if self.stripped
            && matches!(
                ev,
                WindowEvent::MouseWheel { .. } | WindowEvent::PinchGesture { .. } | WindowEvent::MouseInput { .. } | WindowEvent::KeyboardInput { .. }
            )
        {
            self.unstrip();
        }
        match ev {
            WindowEvent::CloseRequested => self.exit(el),
            WindowEvent::Moved(_) => self.track_geometry(),
            // macOS: the notch band is a window of its own at menu-bar level; it must not
            // stay over other apps
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.track_geometry();
                self.scaled = None;
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.render(),
            // covered or minimized: stop drawing and give the GPU memory back; uncovered:
            // draw again (the image is uploaded anew)
            // macOS: the event says "visible" for a window under one of ours (see
            // is_occluded), and taking it as is flipped such windows between covered and
            // uncovered, each flip a redraw and a new decode; the event asks again instead
            #[cfg(target_os = "macos")]
            WindowEvent::Occluded(o) => {
                let c = o || self.window.as_ref().is_some_and(|w| crate::mac::is_occluded(w));
                self.set_covered(c);
            }
            #[cfg(windows)]
            WindowEvent::Occluded(o) => {
                let c = o || self.window.as_ref().is_some_and(covered_now);
                self.set_covered(c);
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            WindowEvent::Occluded(o) => self.set_covered(o),
            // another window took over mid-drag: the button comes up there
            WindowEvent::Focused(false) => self.drop_drag(),
            WindowEvent::Focused(true) => {
                // focused once by the user: later focus requests apply again
                self.opens_quietly = false;
                // a focused window is in front: draw it now, not at the next covered check
                self.set_covered(false);
                self.unstrip();
                // the focused window preloads its neighbours; preload then has the master
                // drop the last window's neighbours this one does not share
                self.look_ahead = true;
                if let Some(g) = &mut self.gpu {
                    g.focus();
                }
                self.update_wanted();
                self.preload();
            }
            WindowEvent::DroppedFile(p) => self.open_path(&p),
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            // A synthetic press is a key already held when the window gained focus; it was
            // pressed for another window. A held Esc closed every new window on launch.
            WindowEvent::KeyboardInput { is_synthetic: true, .. } => {}
            WindowEvent::KeyboardInput { event, .. } => {
                // the repeats of the key that opened or closed the Rename card: a held Esc
                // closed the window after the card, a held hotkey typed over the name
                if self.card_key == Some(event.physical_key) && event.repeat {
                    self.take_typed();
                    return;
                }
                self.card_key = None;
                let card = self.renaming();
                if event.state == ElementState::Pressed && self.renaming() {
                    self.field_key(el, &event);
                } else if event.state == ElementState::Pressed {
                    let code = match event.physical_key {
                        PhysicalKey::Code(c) => Some(c),
                        _ => None,
                    };
                    let ch = match &event.logical_key {
                        Key::Character(s) => s.chars().next(),
                        _ => None,
                    };
                    self.on_key(el, code, ch);
                }
                if card != self.renaming() {
                    self.card_key = Some(event.physical_key);
                }
            }
            WindowEvent::Ime(ime) if self.renaming() => { self.take_typed(); self.with_field(|f| match ime {
                winit::event::Ime::Commit(s) => {
                    f.pre.clear();
                    f.insert(&s);
                }
                winit::event::Ime::Preedit(s, _) => {
                    // composing replaces the selected text at once, as typing does
                    if f.pre.is_empty() && !s.is_empty() {
                        f.remove_sel();
                    }
                    f.pre = s;
                }
                _ => f.pre.clear(),
            }) }
            WindowEvent::CursorEntered { .. } => {
                self.cursor_in = true;
                self.request_redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_in = false;
                self.hover = None;
                self.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } if self.picker.open => {
                self.cursor = (position.x, position.y);
                // the handle lights up under the cursor (250 ms fade)
                let (cx, cy) = (position.x as f32, position.y as f32);
                let hot = self.picker_bar().is_some_and(|b| b.hit(cx, cy, self.sf()));
                if hot != self.picker.bar_hot && self.picker.bar_drag.is_none() {
                    self.picker.bar_hot = hot;
                    self.picker.bar_hot_at = Some(Instant::now());
                    self.request_redraw();
                }
                // dragging the scroll handle: keep the grab point under the cursor
                if let Some(grab) = self.picker.bar_drag {
                    if let Some(b) = self.picker_bar() {
                        self.picker.scroll = b.scroll_for(position.y as f32 - grab);
                        self.request_redraw();
                    }
                    return;
                }
                let sh = self.picker.strip_hits.iter().find(|r| cx >= r.1 && cx < r.3 && cy >= r.2 && cy < r.4).map(|r| r.0);
                let h = if sh.is_some() { None } else { self.picker_index_at_cursor() };
                let ch = self.picker_close_at_cursor().0;
                let kh = match (h, self.picker_grid()) {
                    (Some(i), Some(g)) => self.picker.on_check(&g, i, cx, cy, self.sf()),
                    _ => false,
                };
                let oh = match (h, self.picker_grid()) {
                    (Some(i), Some(g)) => self.picker.on_open(&g, i, cx, cy, self.sf()),
                    _ => false,
                };
                if h != self.picker.hover || ch != self.picker.close_hover || oh != self.picker.open_hover || kh != self.picker.check_hover || sh != self.picker.strip_hover {
                    self.picker.hover = h;
                    self.picker.close_hover = ch;
                    self.picker.check_hover = kh;
                    self.picker.open_hover = oh;
                    self.picker.strip_hover = sh;
                    self.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } if self.modal.is_some() => {
                self.cursor = (position.x, position.y);
                let (x, y) = (position.x as f32, position.y as f32);
                if self.renaming() {
                    let on = self.rename.as_ref().is_some_and(|(f, _)| f.hit(x, y) || f.selecting);
                    if let Some(w) = &self.window {
                        w.set_cursor(if on { CursorIcon::Text } else { CursorIcon::Default });
                    }
                    if self.rename.as_ref().is_some_and(|(f, _)| f.selecting) {
                        self.with_field(|f| f.drag(x));
                        return;
                    }
                }
                let h = self.modal_hits.iter().position(|r| x >= r.0 && x < r.2 && y >= r.1 && y < r.3);
                if h != self.modal_hover {
                    self.modal_hover = h;
                    self.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                self.cursor_in = true;
                // a shown tooltip follows the cursor
                if !self.tip_fx.is_empty() {
                    self.request_redraw();
                }
                self.on_cursor_moved();
                // the button came up over another window, which got the message: no drag now
                if self.drag.is_some() && left_is_up() {
                    self.drop_drag();
                }
                // the first move after a click from outside: the drag starts here
                if std::mem::take(&mut self.drag_stale) {
                    if let Some((_, sp, _)) = self.drag {
                        self.drag = Some(((position.x, position.y), sp, false));
                    }
                    if let Some((t, _)) = self.last_click {
                        self.last_click = Some((t, (position.x, position.y)));
                    }
                }
                if self.slider_drag {
                    self.slider_seek();
                    return;
                }
                if self.anim_drag {
                    self.anim_seek();
                    return;
                }
                if let (true, Some((sc, sp, moved))) = (self.drag_rect, self.drag) {
                    let moved = moved || (position.x - sc.0).abs() + (position.y - sc.1).abs() > 4.0;
                    self.drag = Some((sc, sp, moved));
                    // the rectangle lives on the image only: started on the background it
                    // draws nothing, and its far corner stops at the image's edge
                    if moved && self.on_image(sc) {
                        self.zoom_rect = Some((sc, self.clamp_to_image(self.cursor)));
                        if self.right_down {
                            self.right_used = true;
                        }
                        self.request_redraw();
                    }
                    return;
                }
                if let Some((sc, sp, moved)) = self.drag {
                    let dx = position.x - sc.0;
                    let dy = position.y - sc.1;
                    let moved = moved || dx.abs() + dy.abs() > 4.0;
                    self.drag = Some((sc, sp, moved));
                    self.view.pan_x = sp.0 - dx;
                    self.view.pan_y = sp.1 - dy;
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => match (button, state) {
                (MouseButton::Left, ElementState::Pressed) if self.picker.open => {
                    // the close button, or a click outside the panel, closes the grid
                    let (on_close, outside) = self.picker_close_at_cursor();
                    let (x, y) = (self.cursor.0 as f32, self.cursor.1 as f32);
                    if let Some(b) = self.picker_bar().filter(|b| b.hit(x, y, self.sf())) {
                        // on the handle: grab it where pressed; on the track: centre it there
                        let grab = if y >= b.y && y < b.y + b.h { y - b.y } else { b.h / 2.0 };
                        self.picker.scroll = b.scroll_for(y - grab);
                        self.picker.bar_drag = Some(grab);
                        self.request_redraw();
                    } else if let Some(id) = self.picker.strip_hits.iter().find(|r| x >= r.1 && x < r.3 && y >= r.2 && y < r.4).map(|r| r.0) {
                        self.picker_strip(id);
                    } else if on_close || outside {
                        self.close_picker();
                    } else if let Some(i) = self.picker_index_at_cursor() {
                        // the checkbox, or any cell in multi-select, toggles the cell
                        let on_box = self.picker_grid().is_some_and(|g| self.picker.on_check(&g, i, x, y, self.sf()));
                        if self.picker_grid().is_some_and(|g| self.picker.on_open(&g, i, x, y, self.sf())) {
                            self.picker_open_behind(i);
                        } else if on_box || self.picker.multi {
                            self.picker_toggle(i);
                        } else {
                            self.go_to(i);
                            self.close_picker();
                        }
                    }
                }
                (MouseButton::Left, ElementState::Released) if self.picker.open => {
                    if self.picker.bar_drag.take().is_some() {
                        self.request_redraw();
                    }
                }
                (MouseButton::Left, ElementState::Pressed) if self.modal.is_some() => {
                    let (x, y) = (self.cursor.0 as f32, self.cursor.1 as f32);
                    if self.renaming() && self.rename.as_ref().is_some_and(|(f, _)| f.hit(x, y)) {
                        // the click that closed the field's menu changes nothing
                        if !self.stale_click() {
                            let shift = self.mods.shift_key();
                            self.ime_finish();
                            self.with_field(|f| f.press(x, shift));
                        }
                        return;
                    }
                    if let Some(i) = self.modal_hits.iter().position(|r| x >= r.0 && x < r.2 && y >= r.1 && y < r.3) {
                        self.modal_button(i);
                    }
                }
                (MouseButton::Left, ElementState::Released) if self.renaming() => {
                    if let Some((f, _)) = &mut self.rename {
                        f.selecting = false;
                    }
                }
                (MouseButton::Right, ElementState::Released) if self.renaming() => {
                    let (x, y) = (self.cursor.0 as f32, self.cursor.1 as f32);
                    if self.rename.as_ref().is_some_and(|(f, _)| f.hit(x, y)) {
                        self.show_menu(el, "field", x, y);
                    }
                }
                (_, _) if self.modal.is_some() => {}
                (MouseButton::Left, ElementState::Pressed) => {
                    if let Some(dir) = self.resize_edge() {
                        if let Some(w) = &self.window {
                            let _ = w.drag_resize_window(dir);
                        }
                        return;
                    }
                    // the hotkeys card closes on a click anywhere but a toolbar button: on
                    // the card, its close button or the image
                    if self.show_help && self.hit_at(self.cursor).is_none_or(|h| h.id == "help_close") {
                        self.show_help = false;
                        self.help_at = Instant::now();
                        self.request_redraw();
                        return;
                    }
                    if let Some(h) = self.hit_at(self.cursor) {
                        self.on_chrome_click(el, h, false);
                        return;
                    }
                    let now = Instant::now();
                    if let Some((t, pos)) = self.last_click {
                        if now - t < Duration::from_millis(400)
                            && (pos.0 - self.cursor.0).abs() < 6.0
                            && (pos.1 - self.cursor.1).abs() < 6.0
                        {
                            self.last_click = None;
                            self.drag = None;
                            if self.view.user_zoom.is_some() {
                                // zoomed by hand: back to the default view (100%, fit
                                // window or fit width, as set in Settings > View)
                                self.view.user_zoom = None;
                                self.view.pan_reset = true;
                                self.scaled = None;
                                self.request_redraw();
                                self.msg(match self.cfg.view_mode {
                                    0 => "Original Size (100%)",
                                    1 => "Fit in Window",
                                    _ => "Fit to Width",
                                });
                            } else {
                                // default view: the same as the title bar's full-screen button
                                self.toggle_fullscreen();
                            }
                            return;
                        }
                    }
                    self.last_click = Some((now, self.cursor));
                    self.drag = Some((self.cursor, (self.view.pan_x, self.view.pan_y), false));
                    // covered by another window, this one heard no moves: `cursor` is where the
                    // pointer left. A click there drew a zoom box from that old point to the new
                    // one, and the image zoomed in on a click that never moved
                    self.drag_stale = !self.cursor_in;
                    self.drag_at = Instant::now();
                    // pan when the image is bigger than the window, unless the right button is held
                    let pannable = self.layout.is_some_and(|l| l.sw > l.ww + 0.5 || l.sh > l.wh + 0.5);
                    self.drag_rect = self.right_down || !pannable;
                }
                // right click: leaves multi-select inside the panel, else closes the grid
                (MouseButton::Right, ElementState::Pressed) if self.picker.open => {
                    if self.picker.multi && !self.picker_close_at_cursor().1 {
                        self.picker_multi_off();
                    } else {
                        self.close_picker();
                    }
                }
                (MouseButton::Right, ElementState::Pressed) => {
                    // the right button's action waits for its release: held, it turns a
                    // left drag into a zoom rectangle
                    self.right_down = true;
                    self.right_used = false;
                    if self.drag.is_some() {
                        // pressed during a left drag: switch that drag to a rectangle
                        self.drag_rect = true;
                    }
                }
                (MouseButton::Right, ElementState::Released) if self.picker.open => {
                    self.right_down = false;
                }
                (MouseButton::Right, ElementState::Released) => {
                    let used = self.right_used || self.zoom_rect.is_some();
                    self.right_down = false;
                    self.right_used = false;
                    if !used {
                        match self.hit_at(self.cursor) {
                            Some(h) if matches!(h.id, "bar_prev" | "bar_next") => self.on_chrome_click(el, h, true),
                            Some(h) if h.id.starts_with("tb_") || h.id.starts_with("win_") || h.id == "title" => {}
                            _ => self.mouse_bind(el, 2),
                        }
                    }
                }
                (MouseButton::Left, ElementState::Released) => {
                    if self.slider_drag {
                        self.slider_drag = false;
                        self.preload();
                        return;
                    }
                    if self.anim_drag {
                        // resume playback from the frame let go on
                        self.anim_drag = false;
                        if let Some(d) = self.current.as_ref().map(|c| c.1.clone()) {
                            let ms = self.frame_ms(d.frame_delay(self.frame_idx));
                            self.next_frame_at = Some(Instant::now() + Duration::from_millis(ms));
                        }
                        self.request_redraw();
                        return;
                    }
                    if let Some((_, _, moved)) = self.drag.take() {
                        let rect = self.drag_rect && moved;
                        self.drag_rect = false;
                        let zr = self.zoom_rect.take();
                        if rect {
                            // the rectangle as drawn, inside the image; none drawn, no zoom
                            if let Some((a, b)) = zr.filter(|_| self.drag_at.elapsed() >= ZOOM_HOLD) {
                                self.zoom_to_rect(a, b);
                            }
                            self.request_redraw();
                            return;
                        }
                        let left = self.cfg.mouse[0].clone();
                        if !moved && left.on && left.action != "none" {
                            self.run_action(el, &left.action);
                        } else if !moved && self.cfg.click_side_turn {
                            let w = self.layout.map(|l| l.ww).unwrap_or(1.0);
                            if self.cursor.0 < w * 0.3 {
                                self.prev();
                            } else if self.cursor.0 > w * 0.7 {
                                self.next();
                            }
                        }
                    }
                }
                // on an image of the grid: open it in the background; beside one, nothing
                (MouseButton::Middle, ElementState::Pressed) if self.picker.open => {
                    if let Some(i) = self.picker_index_at_cursor().filter(|_| self.picker.bar_drag.is_none()) {
                        self.picker_open_behind(i);
                    }
                }
                (MouseButton::Middle, ElementState::Pressed) => self.mouse_bind(el, 1),
                (MouseButton::Back, ElementState::Pressed) => self.mouse_bind(el, 3),
                (MouseButton::Forward, ElementState::Pressed) => self.mouse_bind(el, 4),
                _ => {}
            },
            // a card is open: the image behind it stays. The wheel turned the page, and Rename
            // then renamed a file no longer on screen
            WindowEvent::MouseWheel { .. } | WindowEvent::PinchGesture { .. } if self.modal.is_some() => {}
            WindowEvent::MouseWheel { delta, .. } if self.picker.open => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y * 90.0 * self.sf(),
                    MouseScrollDelta::PixelDelta(p) => p.y as f32,
                };
                self.picker.scroll -= dy;
                self.request_redraw();
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                // Two-finger sideways drag on a touchpad: previous / next image.
                // (Added 2026-11-16 by Claude on the Mac, for Windows and macOS; see docs/windows-handoff.md.)
                let (sx, sy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as f64 * SWIPE_LINE_PX, y as f64 * SWIPE_LINE_PX),
                    MouseScrollDelta::PixelDelta(p) => (p.x, p.y),
                };
                // Windows: a touchpad pinch arrives as wheel events with Ctrl held (as does
                // Ctrl+wheel on a mouse): zoom continuously, 1.25x per notch of 120
                if cfg!(windows) && self.mods.control_key() {
                    let notches = match delta {
                        MouseScrollDelta::LineDelta(_, y) => y as f64,
                        MouseScrollDelta::PixelDelta(p) => p.y / 120.0,
                    };
                    if let Some(l) = self.layout {
                        self.pinch_at = Some(Instant::now());
                        self.zoom_to(l.z * 1.25f64.powf(notches), Some(self.cursor));
                        self.request_redraw();
                    }
                    return;
                }
                if self.swipe(sx, sy, phase) {
                    return;
                }
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as f64,
                    MouseScrollDelta::PixelDelta(p) => {
                        self.wheel_acc += p.y;
                        if self.wheel_acc.abs() < 60.0 {
                            return;
                        }
                        let v = self.wheel_acc.signum();
                        self.wheel_acc = 0.0;
                        v
                    }
                };
                if dy == 0.0 {
                    return;
                }
                crate::trace(&format!("wheel {dy} in window {}", self.id));
                // one page per event, as 1.1.9: a fast spin packs 12 to 16 notches into one
                // event, and a page per notch jumped that far with no slide in between
                if self.primary() || self.cfg.wheel_zoom {
                    let a = Some(self.cursor);
                    self.zoom_step(dy > 0.0, a);
                } else {
                    self.mouse_bind(el, if dy > 0.0 { 5 } else { 6 });
                }
            }
            WindowEvent::PinchGesture { delta, phase, .. } => {
                crate::trace(&format!("pinch {delta:.3}"));
                self.pinch(delta, phase);
            }
            _ => {}
        }
    }

    /// A pinch: zoom about the cursor, smooth sampling while it lasts.
    fn pinch(&mut self, delta: f64, phase: TouchPhase) {
        self.pinch_at = (!matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled)).then(Instant::now);
        self.request_redraw();
        if let Some(l) = self.layout {
            let a = Some(self.cursor);
            self.zoom_to(l.z * (1.0 + delta), a);
        }
    }

    /// A sideways two-finger drag: one image per gesture, previous for a drag to the left,
    /// next for a drag to the right, once SWIPE_PX of mostly-sideways travel adds up. A new
    /// gesture starts with the touchpad's Started phase, or after SWIPE_GAP without events
    /// (Windows reports no phases). Returns true when the event was taken as a swipe.
    fn swipe(&mut self, dx: f64, dy: f64, phase: TouchPhase) -> bool {
        let now = Instant::now();
        if phase == TouchPhase::Started || self.swipe_at.is_none_or(|t| now - t > SWIPE_GAP) {
            self.swipe_acc = 0.0;
            self.swipe_done = false;
        }
        if dx.abs() <= dy.abs() {
            return false;
        }
        self.swipe_at = Some(now);
        if self.swipe_done {
            return true;
        }
        self.swipe_acc += dx * SWIPE_SIGN;
        if self.swipe_acc.abs() >= SWIPE_PX * self.sf() as f64 {
            self.swipe_done = true;
            self.step(if self.swipe_acc > 0.0 { 1 } else { -1 }, false);
        }
        true
    }

    /// Timers for this window (animation, toast, fade); returns the next deadline.
    pub fn about_to_wait(&mut self) -> Option<Instant> {
        let now = Instant::now();
        // ask whether the window is covered, twice a second (winit reports only "visible"
        // on macOS and only a minimize on Windows: stacked windows were never covered)
        #[cfg(any(windows, target_os = "macos"))]
        if self.gpu.is_some() && now >= self.occ_checked {
            self.occ_checked = shared_tick(now, Duration::from_millis(500));
            if let Some(w) = self.window.clone() {
                let minimized = w.is_minimized() == Some(true);
                self.set_covered(minimized || covered_now(&w));
            }
            // a window covered before its image arrived was not stripped then (see strip);
            // still covered half a second on, it gives the full image back now
            if self.occluded && !self.stripped && self.current.is_some() {
                self.strip();
            }
        }
        // uncovered 250 ms ago and still cloaked: show it, framed or not (the user's limit)
        #[cfg(windows)]
        let show_at = match self.uncovered_at {
            Some(t) if self.park_cloaked && !self.occluded => {
                let at = t + Duration::from_millis(250);
                if now >= at {
                    self.uncloak("no frame 250 ms after uncovered");
                    None
                } else {
                    Some(at)
                }
            }
            _ => None,
        };
        #[cfg(any(windows, target_os = "macos"))]
        let occ_at = self.gpu.is_some().then_some(self.occ_checked);
        #[cfg(windows)]
        let occ_at = [occ_at, show_at].into_iter().flatten().min();
        #[cfg(not(any(windows, target_os = "macos")))]
        let occ_at: Option<Instant> = None;
        // test hook: ARKIMAGE_TEST_PINCH_MS=<n> pinches from n ms after start: a zoom step
        // every 8 ms for 1.5 s (in, then out), as trackpad events arrive
        let mut pinch_hook_at = None;
        if let Some(ms) = std::env::var("ARKIMAGE_TEST_PINCH_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
            let t0 = *T0.get_or_init(Instant::now);
            let start = t0 + Duration::from_millis(ms);
            let end = start + Duration::from_millis(1500);
            if now >= start && now < end {
                let mut last = LAST.lock().unwrap();
                if last.is_none_or(|l| now.duration_since(l) >= Duration::from_millis(8)) {
                    *last = Some(now);
                    if let Some(l) = self.layout {
                        let k = if now < start + Duration::from_millis(750) { 1.01 } else { 1.0 / 1.01 };
                        self.pinch_at = Some(now);
                        crate::trace("test: pinch step");
                        let c = Some((l.ww / 2.0, l.wh / 2.0));
                        self.zoom_to(l.z * k, c);
                        self.request_redraw();
                    }
                }
                pinch_hook_at = Some(now + Duration::from_millis(8));
            } else if now < start {
                pinch_hook_at = Some(start);
            }
        }
        // test hook: ARKIMAGE_TEST_GPU_OFF_MS=<n> turns the GPU off n ms after start
        if let Some(ms) = std::env::var("ARKIMAGE_TEST_GPU_OFF_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            static DONE: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
            let first = crate::T0.get().is_some_and(|t| t.elapsed().as_millis() as u64 >= ms) && DONE.lock().is_ok_and(|mut d| !d.contains(&(self.id as usize)) && { d.push(self.id as usize); true });
            if first {
                crate::trace(&format!("test: gpu off in window {}", self.id));
                self.cfg.gpu = false;
                self.request_redraw();
            }
        }
        // test hook: ARKIMAGE_TEST_NEXT_MS=<n> steps to the next image n ms after start
        let mut hook_at = None;
        if let Some(ms) = std::env::var("ARKIMAGE_TEST_NEXT_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            if T0.get_or_init(Instant::now).elapsed().as_millis() as u64 >= ms && !DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
                // ARKIMAGE_TEST_XF="rot,fh,fv,neg,gamma" sets the view transform instead
                if let Ok(x) = std::env::var("ARKIMAGE_TEST_XF") {
                    let v: Vec<u8> = x.split(',').filter_map(|t| t.trim().parse().ok()).collect();
                    if v.len() == 5 {
                        self.view.rotation = v[0] % 4;
                        self.view.flip_h = v[1] != 0;
                        self.view.flip_v = v[2] != 0;
                        self.view.negative = v[3] != 0;
                        self.view.gamma = v[4] != 0;
                        self.view.user_zoom = None;
                        self.view.pan_reset = true;
                        crate::trace("test: transform set");
                        self.invalidate();
                    }
                    return hook_at;
                }
                crate::trace("test: next image");
                self.step(1, false);
            } else if !DONE.load(std::sync::atomic::Ordering::Relaxed) {
                hook_at = Some(*T0.get().unwrap() + Duration::from_millis(ms));
            }
        }
        // test hook: ARKIMAGE_TEST_FLIP_MS=<n> turns a page every 30 ms for 3 s from n ms
        // after start, as a spun mouse wheel does (the first window to ask takes it)
        if let Some(ms) = std::env::var("ARKIMAGE_TEST_FLIP_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
            static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            static OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
            static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
            let t0 = *T0.get_or_init(Instant::now);
            let (start, end) = (t0 + Duration::from_millis(ms), t0 + Duration::from_millis(ms + 3000));
            let me = self.id as u64;
            if now >= start && now < end && !self.occluded && OWNER.compare_exchange(u64::MAX, me, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed).map_or_else(|o| o == me, |_| true) {
                let mut last = LAST.lock().unwrap();
                if last.is_none_or(|l| now >= l + Duration::from_millis(30)) {
                    *last = Some(now);
                    drop(last);
                    crate::trace(&format!("test: flip in window {}", self.id));
                    self.step(1, false);
                }
                hook_at = Some(now + Duration::from_millis(30));
            } else if now < start {
                hook_at = Some(start);
            }
        }
        if self.gpu.as_mut().is_some_and(|g| g.poll_budget()) {
            self.strip();
        }
        if let Some(t) = self.next_frame_at {
            if now >= t {
                self.advance_frame(now);
            }
        }
        if let Some((_, t)) = &self.toast {
            if now >= *t {
                self.toast = None;
                self.request_redraw();
            }
        }
        // note the shown file once, to know it again if it is renamed before the next check
        let noted = match (&self.current, &self.seen) {
            (Some((e, _)), Some(s)) => e.fs_path() == s.path,
            (None, _) => true,
            _ => false,
        };
        if !noted {
            self.seen = self.current.as_ref().and_then(|(e, _)| crate::rename::Seen::of(e.fs_path()));
        }
        // another image took the window (a drop, or the file was deleted): its card goes
        if self.renaming() && self.rename.as_ref().is_some_and(|(_, p)| self.cur_entry().is_none_or(|e| e != Entry::File(p.clone()))) {
            self.rename_end_file(false);
        }
        // an input method finished outside a key press (its list was clicked, the keyboard was
        // switched): winit kept the old text as composing, ate the next Enter, and after a
        // switch lost every letter. Turning it off and on clears that
        #[cfg(target_os = "macos")]
        if let (true, Some((f, _)), Some(w)) = (self.renaming(), &self.rename, &self.window) {
            if f.pre.is_empty() && crate::mac::composing(w) {
                w.set_ime_allowed(false);
                w.set_ime_allowed(true);
            }
        }
        // the Rename field's caret
        let caret_at = match &self.rename {
            Some((f, _)) if !self.occluded && self.renaming() => {
                let on = f.caret_on();
                let at = f.blink_at();
                if on != self.caret_drawn {
                    self.caret_drawn = on;
                    self.request_redraw();
                }
                Some(at)
            }
            _ => None,
        };
        // a file deleted outside the app is noticed within GONE_EVERY
        let gone_at = self.playlist.is_some().then(|| self.gone_at);
        if gone_at.is_some_and(|t| now >= t) {
            self.gone_at = shared_tick(now, GONE_EVERY);
            self.check_gone();
        }
        let gone_at = self.playlist.is_some().then(|| self.gone_at);
        // pinch settled: draw once more at full quality
        let pinch_end = self.pinch_at.map(|t| t + PINCH_SETTLE);
        if pinch_end.is_some_and(|t| now >= t) {
            self.pinch_at = None;
            self.request_redraw();
        }
        let pinch_end = self.pinch_at.map(|t| t + PINCH_SETTLE);
        // Chrome fade: one frame every 16 ms until it settles (unpaced it drew ~380 fps).
        // A covered window draws nothing, so nothing it waits for here would settle: it
        // asked again on every loop pass (44,811 times in 3 s with 100 windows), and the
        // glass check below every 16 ms per window (the idle CPU of covered windows).
        // Uncovering redraws it.
        let live = !self.occluded;
        let fade_at = (live && self.fade_active).then(|| self.fade_last + Duration::from_millis(16));
        if let Some(t) = fade_at {
            if now >= t {
                self.request_redraw();
            }
        }
        // 250 ms card and handle fades: one frame every 16 ms while any runs (a redraw asked
        // for inside a draw is dropped on Windows, so the fades are paced from here)
        let fading = self.picker.bar_anim
            || self.help_at.elapsed() < Duration::from_millis(260)
            || self.empty_at.is_some_and(|t| t.elapsed() < Duration::from_millis(260))
            || self.modal_at.is_some_and(|t| t.elapsed() < Duration::from_millis(260))
            || self.glass_fading()
            || (!self.glass_on && self.glass_loaded);
        let ui_at = (live && fading).then(|| self.fade_last + Duration::from_millis(16));
        if ui_at.is_some_and(|t| now >= t) {
            self.fade_last = now;
            self.request_redraw();
        }
        // a running slide: one frame every 8 ms until it ends
        let slide_at = self.slide.as_ref().and_then(|s| s.start).map(|_| self.slide_drawn + Duration::from_millis(8));
        if slide_at.is_some_and(|t| now >= t) {
            self.request_redraw();
        }
        if self.fs_restore_at.is_some_and(|t| now >= t) {
            self.fs_restore_at = None;
            if !self.fullscreen {
                self.toggle_fullscreen();
            }
        }
        // failsafe: an image stored for display with no paint since; ask for the paint again
        // a hidden or minimized window paints when shown, so it needs no retry
        if self.occluded || self.window.as_ref().is_some_and(|w| w.is_visible() == Some(false) || w.is_minimized() == Some(true)) {
            self.unpainted = None;
        }
        if self.reveal_by.is_some_and(|t| now >= t) {
            self.reveal_if_ready(true);
            self.request_redraw();
        }
        let retry_at = self.unpainted.map(|t| t + REPAINT_RETRY);
        if retry_at.is_some_and(|t| now >= t) {
            if std::env::var_os("ARKIMAGE_REDRAW_LOG").is_some() {
                eprintln!("repaint retry: no paint {} ms after the image was stored", self.unpainted.map(|t| t.elapsed().as_millis()).unwrap_or(0));
            }
            self.unpainted = Some(now);
            self.request_redraw();
        }
        // the GPU became ready: this window moves over with its next frame
        let gpu_at = crate::gpu::starting().then(|| now + Duration::from_millis(30));
        if gpu_at.is_none() && self.window.is_some() && self.gpu_wanted() != self.gpu_cfg {
            self.request_redraw();
        }
        [gpu_at, caret_at, self.next_frame_at, self.toast.as_ref().map(|t| t.1), fade_at, gone_at, pinch_end, slide_at, ui_at, retry_at, self.fs_restore_at, hook_at, pinch_hook_at, occ_at, self.reveal_by]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn exiting(&mut self) {
        if !self.closed {
            self.store_geometry();
            self.cfg.save();
        }
    }
}

#[cfg(test)]
mod key_name_tests {
    #[test]
    fn mac_labels_cmd_and_option() {
        let k = super::key_names("Ctrl+Alt+PgDn  Ctrl+Shift+F  Alt+Arrows  \\");
        if cfg!(target_os = "macos") {
            assert_eq!(k, "Cmd+Option+PgDn  Cmd+Shift+F  Option+Arrows  \\");
        } else {
            assert_eq!(k, "Ctrl+Alt+PgDn  Ctrl+Shift+F  Alt+Arrows  \\");
        }
    }
}
