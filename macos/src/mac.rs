//! macOS integration: Liquid Glass behind Settings, files sent by Finder, Show in Finder.

use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use objc2::{
    class, ffi, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Imp, Sel},
    sel,
};
use objc2_foundation::{NSArray, NSRect, NSString, NSURL};
use winit::{
    event_loop::EventLoopProxy,
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};

use crate::app::UserEvent;

static PROXY: OnceLock<Mutex<EventLoopProxy<UserEvent>>> = OnceLock::new();

/// Finder sends files to a running app as `application:openURLs:` (double-click, Open With,
/// a drop on the Dock icon), not on the command line. winit 0.30 does not forward it, so add
/// the method to winit's application delegate. Call after the event loop is built.
pub fn hook_open_files(proxy: EventLoopProxy<UserEvent>) {
    let _ = PROXY.set(Mutex::new(proxy));
    unsafe extern "C-unwind" fn open_urls(_this: *mut AnyObject, _cmd: Sel, _app: *mut AnyObject, urls: *mut NSArray<NSURL>) {
        let Some(urls) = (unsafe { urls.as_ref() }) else { return };
        let Some(proxy) = PROXY.get() else { return };
        let Ok(proxy) = proxy.lock() else { return };
        for u in urls.iter() {
            if let Some(p) = u.path() {
                crate::trace(&format!("finder open {p}"));
                let _ = proxy.send_event(UserEvent::Open(Some(PathBuf::from(p.to_string()))));
            }
        }
    }
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let del: *mut AnyObject = msg_send![app, delegate];
        let Some(del) = del.as_ref() else { return };
        let cls = del.class() as *const AnyClass as *mut AnyClass;
        let imp: Imp = std::mem::transmute(open_urls as unsafe extern "C-unwind" fn(_, _, _, _));
        ffi::class_addMethod(cls, sel!(application:openURLs:), imp, c"v@:@@".as_ptr());
    }
}

/// Text the system typed into a view: the view, the text, and how many characters before
/// the caret it replaces.
static TYPED: Mutex<Vec<(usize, String, usize)>> = Mutex::new(Vec::new());
/// Views whose Rename field is open.
static TYPING: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// An open Rename field as the Korean input method reads it: the view, the text (UTF-16),
/// and the selection's start and length.
struct Mirror {
    view: usize,
    text: Vec<u16>,
    at: usize,
    len: usize,
}
static FIELDS: Mutex<Vec<Mirror>> = Mutex::new(Vec::new());

/// Tell the Korean input method what the field holds now.
pub fn set_field(w: &Window, text: Vec<u16>, at: usize, len: usize) {
    let (Some(view), Ok(mut t)) = (ns_view(w), FIELDS.lock()) else { return };
    let view = view as usize;
    t.retain(|s| s.view != view);
    t.push(Mirror { view, text, at, len });
}

/// The view's Rename field is open and Korean is on.
unsafe fn korean_field(view: *mut AnyObject) -> bool {
    let id = view as usize;
    if !TYPING.lock().is_ok_and(|t| t.contains(&id)) {
        return false;
    }
    let source: Option<String> = unsafe {
        let ic: *mut AnyObject = msg_send![view, inputContext];
        let s: *mut NSString = if ic.is_null() { std::ptr::null_mut() } else { msg_send![ic, selectedKeyboardInputSource] };
        s.as_ref().map(|s| s.to_string())
    };
    source.is_some_and(|s| s.starts_with("com.apple.inputmethod.Korean"))
}

/// While a window's Rename field is open, keep the text the system types into its view.
/// winit 0.30 passes it on only when an input method was composing: the emoji panel's pick
/// was lost, and a full-width comma came out as a plain one.
pub fn take_text(w: &Window, on: bool) {
    #[repr(C)]
    struct Range {
        at: usize,
        len: usize,
    }
    type Selected = unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> Range;
    static WINIT_SELECTED: OnceLock<Selected> = OnceLock::new();
    // Korean puts each letter in at once and then replaces it, so it asks for the caret.
    // winit has no answer, and the first word came apart ("ㅎㅏㄴ글" for "한글"). The
    // other input methods compose apart from the text: they keep winit's answer
    unsafe extern "C-unwind" fn selected(this: *mut AnyObject, cmd: Sel) -> Range {
        if unsafe { korean_field(this) } {
            if let Some((at, len)) = FIELDS.lock().ok().and_then(|t| t.iter().find(|s| s.view == this as usize).map(|s| (s.at, s.len))) {
                return Range { at, len };
            }
        }
        match WINIT_SELECTED.get() {
            Some(f) => unsafe { f(this, cmd) },
            None => Range { at: isize::MAX as usize, len: 0 },
        }
    }
    type Substring = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, Range, *mut Range) -> *mut AnyObject;
    static WINIT_SUBSTRING: OnceLock<Substring> = OnceLock::new();
    unsafe extern "C-unwind" fn substring(this: *mut AnyObject, cmd: Sel, r: Range, actual: *mut Range) -> *mut AnyObject {
        if unsafe { korean_field(this) } {
            let got = FIELDS.lock().ok().and_then(|t| {
                let f = t.iter().find(|s| s.view == this as usize)?;
                let a = r.at.min(f.text.len());
                let b = r.at.saturating_add(r.len).min(f.text.len());
                (a < b).then(|| (a, b - a, String::from_utf16_lossy(&f.text[a..b])))
            });
            let Some((at, len, text)) = got else { return std::ptr::null_mut() };
            return unsafe {
                if !actual.is_null() {
                    actual.write(Range { at, len });
                }
                let o: *mut AnyObject = msg_send![class!(NSAttributedString), alloc];
                let o: *mut AnyObject = msg_send![o, initWithString: &*NSString::from_str(&text)];
                msg_send![o, autorelease]
            };
        }
        match WINIT_SUBSTRING.get() {
            Some(f) => unsafe { f(this, cmd, r, actual) },
            None => std::ptr::null_mut(),
        }
    }
    type Insert = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Range);
    static WINIT: OnceLock<Insert> = OnceLock::new();
    unsafe extern "C-unwind" fn insert(this: *mut AnyObject, cmd: Sel, s: *mut AnyObject, r: Range) {
        let Some(winit) = WINIT.get() else { return };
        let id = this as usize;
        let marked: bool = unsafe { msg_send![this, hasMarkedText] };
        if !marked && !s.is_null() && TYPING.lock().is_ok_and(|t| t.contains(&id)) {
            // a plain string, or one with attributes around it
            let rich: bool = unsafe { msg_send![s, isKindOfClass: class!(NSAttributedString)] };
            let p: *mut NSString = if rich { unsafe { msg_send![s, string] } } else { s.cast() };
            if let Some(text) = unsafe { p.as_ref() }.map(|p| p.to_string()) {
                // NSNotFound (the largest isize): nothing to replace
                let over = if r.at < isize::MAX as usize { r.len } else { 0 };
                // the next question comes before the app has taken this text
                if let Ok(mut t) = FIELDS.lock() {
                    if let Some(f) = t.iter_mut().find(|s| s.view == id) {
                        let (a, n) = if r.at < isize::MAX as usize { (r.at, r.len) } else { (f.at, f.len) };
                        let a = a.min(f.text.len());
                        let b = a.saturating_add(n).min(f.text.len());
                        let new: Vec<u16> = text.encode_utf16().collect();
                        (f.at, f.len) = (a + new.len(), 0);
                        f.text.splice(a..b, new);
                    }
                }
                if let Ok(mut t) = TYPED.lock() {
                    t.push((id, text, over));
                }
                // no key event follows a pick from the emoji panel: wake the app
                if let Some(Ok(p)) = PROXY.get().map(|p| p.lock()) {
                    let _ = p.send_event(UserEvent::Typed);
                }
            }
        }
        unsafe { winit(this, cmd, s, r) }
    }
    let Some(view) = ns_view(w) else { return };
    if on && WINIT.get().is_none() {
        unsafe {
            let m = ffi::class_getInstanceMethod((*view).class(), sel!(insertText:replacementRange:));
            if m.is_null() {
                return;
            }
            // the original first: the new one calls it
            let Some(old) = ffi::method_getImplementation(m) else { return };
            let _ = WINIT.set(std::mem::transmute::<Imp, Insert>(old));
            ffi::method_setImplementation(m, std::mem::transmute::<Insert, Imp>(insert));
            let m = ffi::class_getInstanceMethod((*view).class(), sel!(selectedRange));
            if let Some(old) = (!m.is_null()).then(|| ffi::method_getImplementation(m)).flatten() {
                let _ = WINIT_SELECTED.set(std::mem::transmute::<Imp, Selected>(old));
                ffi::method_setImplementation(m, std::mem::transmute::<Selected, Imp>(selected));
            }
            let m = ffi::class_getInstanceMethod((*view).class(), sel!(attributedSubstringForProposedRange:actualRange:));
            if let Some(old) = (!m.is_null()).then(|| ffi::method_getImplementation(m)).flatten() {
                let _ = WINIT_SUBSTRING.set(std::mem::transmute::<Imp, Substring>(old));
                ffi::method_setImplementation(m, std::mem::transmute::<Substring, Imp>(substring));
            }
        }
    }
    if let Ok(mut t) = TYPING.lock() {
        t.retain(|v| *v != view as usize);
        if on {
            t.push(view as usize);
        }
    }
    if let Ok(mut t) = TYPED.lock() {
        t.retain(|(v, ..)| *v != view as usize);
    }
    // the input method asked about this window before it had a field: let it ask again
    if on {
        unsafe { restart_input(msg_send![view, inputContext]) };
    }
}

/// The text typed into this window since the last call.
pub fn typed(w: &Window) -> Vec<(String, usize)> {
    let (Some(view), Ok(mut t)) = (ns_view(w), TYPED.lock()) else { return Vec::new() };
    let (mine, rest) = std::mem::take(&mut *t).into_iter().partition(|(v, ..)| *v == view as usize);
    *t = rest;
    let mine: Vec<(usize, String, usize)> = mine;
    mine.into_iter().map(|(_, s, n)| (s, n)).collect()
}

/// winit still holds composed text for this window.
pub fn composing(w: &Window) -> bool {
    ns_view(w).is_some_and(|v| unsafe { msg_send![v, hasMarkedText] })
}

/// Tell the input method to drop what it is composing: the field took it, or closed.
pub fn drop_composing(w: &Window) {
    let Some(view) = ns_view(w) else { return };
    unsafe {
        let ic: *mut AnyObject = msg_send![view, inputContext];
        if !ic.is_null() {
            let _: () = msg_send![ic, discardMarkedText];
            // discarding alone left the Pinyin list on screen: end its session, and begin a new
            // one so that typing goes on
            restart_input(ic);
        }
    }
}

/// End the view's input session and begin a new one.
unsafe fn restart_input(ic: *mut AnyObject) {
    unsafe {
        let cur: *mut AnyObject = msg_send![class!(NSTextInputContext), currentInputContext];
        // another window has the keyboard: nothing of ours is going on
        if !ic.is_null() && cur == ic {
            let _: () = msg_send![ic, deactivate];
            let _: () = msg_send![ic, activate];
        }
    }
}

/// Select the files in a Finder window, as Explorer's /select does. No process is started.
pub fn reveal(files: &[PathBuf]) -> bool {
    let urls: Vec<Retained<NSURL>> = files.iter().map(|f| NSURL::fileURLWithPath(&NSString::from_str(&f.to_string_lossy()))).collect();
    if urls.is_empty() {
        return false;
    }
    let arr = NSArray::from_retained_slice(&urls);
    unsafe {
        let ws: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let _: () = msg_send![ws, activateFileViewerSelectingURLs: &*arr];
    }
    true
}

/// The window's alpha (0 hides it from the user while the compositor still has it).
pub fn set_alpha(w: &Window, a: f64) {
    let Some(view) = ns_view(w) else { return };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if !win.is_null() {
            let _: () = msg_send![win, setAlphaValue: a];
        }
    }
}

fn ns_view(w: &Window) -> Option<*mut AnyObject> {
    let h = w.window_handle().ok()?;
    let RawWindowHandle::AppKit(h) = h.as_raw() else { return None };
    Some(h.ns_view.as_ptr() as *mut AnyObject)
}

/// Liquid Glass behind the window's content (macOS 26: NSGlassEffectView), or behind-window
/// vibrancy on older systems (NSVisualEffectView). The glass sits in the window's frame view
/// below the content view, so winit keeps its own view and its events. The content layer is
/// marked so softbuffer keeps alpha; pixels drawn with alpha below 255 then show the glass.
pub fn glass(w: &Window) -> bool {
    let Some(view) = ns_view(w) else { return false };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        let frame_view: *mut AnyObject = msg_send![view, superview];
        if win.is_null() || frame_view.is_null() {
            return false;
        }
        let bounds: NSRect = msg_send![frame_view, bounds];
        let fx: *mut AnyObject = if let Some(c) = AnyClass::get(c"NSGlassEffectView") {
            let a: *mut AnyObject = msg_send![c, alloc];
            msg_send![a, initWithFrame: bounds]
        } else {
            let a: *mut AnyObject = msg_send![class!(NSVisualEffectView), alloc];
            let v: *mut AnyObject = msg_send![a, initWithFrame: bounds];
            let _: () = msg_send![v, setMaterial: 21isize]; // under-window background
            let _: () = msg_send![v, setBlendingMode: 0isize]; // behind window
            let _: () = msg_send![v, setState: 1isize]; // always active
            v
        };
        if fx.is_null() {
            return false;
        }
        let _: () = msg_send![fx, setAutoresizingMask: 18usize]; // width + height sizable
        let ident = NSString::from_str("arkimage.glass");
        let _: () = msg_send![fx, setIdentifier: &*ident];
        let _: () = msg_send![frame_view, addSubview: fx, positioned: -1isize, relativeTo: view]; // below
        let _: () = msg_send![fx, release];
        let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
        let _: () = msg_send![win, setOpaque: false];
        let _: () = msg_send![win, setBackgroundColor: clear];
        let _: () = msg_send![view, setWantsLayer: true];
        let layer: *mut AnyObject = msg_send![view, layer];
        if layer.is_null() {
            return false;
        }
        let name = NSString::from_str("arkimage.alpha");
        let _: () = msg_send![layer, setName: &*name];
        let _: () = msg_send![layer, setOpaque: false];
    }
    true
}

/// Frosted glass behind a main window, on or off. On: the glass view from `glass` (made
/// once, then shown again), the content layer keeping alpha. Off: the glass hidden and the
/// window and layer opaque again, so pixels whose alpha byte is not set draw solid.
pub fn window_glass(w: &Window, on: bool) -> bool {
    let Some(view) = ns_view(w) else { return false };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        let frame_view: *mut AnyObject = msg_send![view, superview];
        if win.is_null() || frame_view.is_null() {
            return false;
        }
        let subs: *mut AnyObject = msg_send![frame_view, subviews];
        let n: usize = msg_send![subs, count];
        let mut fx: *mut AnyObject = std::ptr::null_mut();
        for i in 0..n {
            let v: *mut AnyObject = msg_send![subs, objectAtIndex: i];
            let id: *mut AnyObject = msg_send![v, identifier];
            if !id.is_null() {
                let id = &*(id as *const NSString);
                if id.to_string() == "arkimage.glass" {
                    fx = v;
                }
            }
        }
        if on {
            if fx.is_null() {
                return glass(w);
            }
            let _: () = msg_send![fx, setHidden: false];
            let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
            let _: () = msg_send![win, setOpaque: false];
            let _: () = msg_send![win, setBackgroundColor: clear];
            let layer: *mut AnyObject = msg_send![view, layer];
            if !layer.is_null() {
                let name = NSString::from_str("arkimage.alpha");
                let _: () = msg_send![layer, setName: &*name];
                let _: () = msg_send![layer, setOpaque: false];
            }
            true
        } else {
            if !fx.is_null() {
                let _: () = msg_send![fx, setHidden: true];
            }
            let _: () = msg_send![win, setOpaque: true];
            let layer: *mut AnyObject = msg_send![view, layer];
            if !layer.is_null() {
                let none: *mut AnyObject = std::ptr::null_mut();
                let _: () = msg_send![layer, setName: none];
                let _: () = msg_send![layer, setOpaque: true];
            }
            true
        }
    }
}

/// macOS reports no part of the window on screen (covered, minimized, other Space).
pub fn is_occluded(w: &Window) -> bool {
    let Some(view) = ns_view(w) else { return false };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return false;
        }
        // NSWindowOcclusionStateVisible = 1 << 1
        let state: usize = msg_send![win, occlusionState];
        if state & 2 == 0 {
            return true;
        }
        // macOS does not count the app's own windows stacked exactly on one another as
        // covering (their rounded corners are see-through): with 100 maximized windows all
        // were reported visible. Covered too: a visible window of ours above this one
        // whose frame holds this one's.
        let me: NSRect = msg_send![win, frame];
        // the window list, front to back, built once per 100 ms for all windows: each
        // window asking for it itself grew with the square of the count (100 windows:
        // 57% CPU at idle)
        thread_local! {
            static LIST: std::cell::RefCell<(Option<std::time::Instant>, Vec<(usize, bool, NSRect)>)> = const { std::cell::RefCell::new((None, Vec::new())) };
        }
        LIST.with(|l| {
            let mut l = l.borrow_mut();
            if l.0.is_none_or(|t| t.elapsed() > std::time::Duration::from_millis(100)) {
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                let list: *mut AnyObject = msg_send![app, orderedWindows];
                let n: usize = msg_send![list, count];
                let mut v = Vec::with_capacity(n);
                for i in 0..n {
                    let o: *mut AnyObject = msg_send![list, objectAtIndex: i];
                    let vis: bool = msg_send![o, isVisible];
                    let mini: bool = msg_send![o, isMiniaturized];
                    // a window with its glass on shows the ones below through the blur;
                    // counted as covering, they stopped drawing and their last frame (a
                    // slide or Lottie frame) stayed in the glass
                    let opaque: bool = msg_send![o, isOpaque];
                    let f: NSRect = msg_send![o, frame];
                    v.push((o as usize, vis && !mini && opaque, f));
                }
                *l = (Some(std::time::Instant::now()), v);
            }
            for &(o, covers, f) in &l.1 {
                if o == win as usize {
                    return false;
                }
                if covers
                    && f.origin.x <= me.origin.x
                    && f.origin.y <= me.origin.y
                    && f.origin.x + f.size.width >= me.origin.x + me.size.width
                    && f.origin.y + f.size.height >= me.origin.y + me.size.height
                {
                    return true;
                }
            }
            false
        })
    }
}

/// Keep only the newest drawing layer in the window's view. wgpu (through raw-window-metal)
/// and softbuffer each add a layer of their own when a surface is made, and neither takes
/// it away when the surface is dropped: every cover and uncover, full screen switch or
/// change between GPU and processor left the old layer under the new one, holding its last
/// frame, and it showed through wherever the new frame was not opaque (a stale Lottie or
/// slide frame under the image). Returns how many were removed.
pub fn drop_stale_layers(w: &Window) -> usize {
    let Some(view) = ns_view(w) else { return 0 };
    unsafe {
        let root: *mut AnyObject = msg_send![view, layer];
        if root.is_null() {
            return 0;
        }
        let subs: *mut AnyObject = msg_send![root, sublayers];
        if subs.is_null() {
            return 0;
        }
        // copy first: removing changes the array
        let n: usize = msg_send![subs, count];
        let list: Vec<*mut AnyObject> = (0..n).map(|i| msg_send![subs, objectAtIndex: i]).collect();
        let mut gone = 0;
        // the newest is the last added
        for &l in list.iter().take(n.saturating_sub(1)) {
            let _: () = msg_send![l, removeFromSuperlayer];
            gone += 1;
        }
        gone
    }
}

/// Show or hide the window's close, minimize and zoom buttons (the traffic lights).
pub fn traffic_lights(w: &Window, on: bool) {
    let Some(view) = ns_view(w) else { return };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return;
        }
        for kind in 0usize..3 {
            let b: *mut AnyObject = msg_send![win, standardWindowButton: kind];
            if !b.is_null() {
                let _: () = msg_send![b, setHidden: !on];
            }
        }
    }
}

/// Open `menu` fully above a control at (x, y, w) in logical px from the view's top-left:
/// its bottom edge 4 px over the control, at least as wide as the control, and aligned with
/// its right edge when wider (or its left edge, with `left`), so nothing hangs off the window or scrolls behind an overflow arrow.
/// Blocks until the menu closes.
pub unsafe fn popup_over(menu: *mut std::ffi::c_void, view: *mut std::ffi::c_void, x: f64, y: f64, w: f64, left: bool) {
    let (menu, view) = (menu as *mut AnyObject, view as *mut AnyObject);
    if menu.is_null() || view.is_null() {
        return;
    }
    unsafe {
        let _: () = msg_send![menu, setMinimumWidth: w];
        let size: objc2_foundation::NSSize = msg_send![menu, size];
        let flipped: bool = msg_send![view, isFlipped];
        let frame: NSRect = msg_send![view, frame];
        // the menu hangs down from the location, so lift it by its own height plus 4 px
        // AppKit draws the top MENU_TOP_INSET above the point asked for
        let top = y - 4.0 - size.height + MENU_TOP_INSET;
        let ly = if flipped { top } else { frame.size.height - top };
        if std::env::var_os("ARKIMAGE_MENU_LOG").is_some() {
            eprintln!("popup_over x={x} y={y} w={w} menu_h={} view_h={}", size.height, frame.size.height);
        }
        let at = objc2_foundation::NSPoint::new(if left { x } else { x + w - size.width.max(w) }, ly);
        let none: *mut AnyObject = std::ptr::null_mut();
        let _: bool = msg_send![menu, popUpMenuPositioningItem: none, atLocation: at, inView: view];
    }
}

/// A dropdown under its field: its own width, right edge on the field's right edge, its top 2 pt below the field's
/// bottom edge (x, y, w: logical px from the view's top-left). AppKit draws the menu's
/// frame a few points above the requested point; the measured offset is added back.
pub unsafe fn menu_below(menu: *mut std::ffi::c_void, view: *mut std::ffi::c_void, x: f64, y: f64, w: f64) {
    const GAP: f64 = 2.0;
    let (menu, view) = (menu as *mut AnyObject, view as *mut AnyObject);
    if menu.is_null() || view.is_null() {
        return;
    }
    unsafe {
        // the menu keeps its own width; its right edge lines up with the field's
        let size: objc2_foundation::NSSize = msg_send![menu, size];
        let left = if w > 0.0 { x + w - size.width } else { x };
        let flipped: bool = msg_send![view, isFlipped];
        let frame: NSRect = msg_send![view, frame];
        let top = y + GAP + MENU_TOP_INSET;
        let ly = if flipped { top } else { frame.size.height - top };
        if std::env::var_os("ARKIMAGE_MENU_LOG").is_some() {
            eprintln!("menu_below field_left={x} field_bottom={y} w={w} menu_w={} flipped={flipped} view_h={}", size.width, frame.size.height);
        }
        let none: *mut AnyObject = std::ptr::null_mut();
        let _: bool = msg_send![menu, popUpMenuPositioningItem: none, atLocation: objc2_foundation::NSPoint::new(left, ly), inView: view];
    }
}

/// How far above the requested point AppKit puts a menu's top edge, in points.
const MENU_TOP_INSET: f64 = 5.0; // measured 2026-11-16: 448 asked 453

/// A context menu at the pointer, placed by AppKit as Finder does: beside the pointer,
/// flipped up or left to stay on screen, with no scroll arrows unless it is taller than
/// the screen. Reads the pointer from the system, not from the app's cursor state.
pub unsafe fn context_menu_at_pointer(menu: *mut std::ffi::c_void, view: *mut std::ffi::c_void) {
    let (menu, view) = (menu as *mut AnyObject, view as *mut AnyObject);
    if menu.is_null() || view.is_null() {
        return;
    }
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return;
        }
        let screen_pt: objc2_foundation::NSPoint = msg_send![class!(NSEvent), mouseLocation];
        let pt: objc2_foundation::NSPoint = msg_send![win, convertPointFromScreen: screen_pt];
        let num: isize = msg_send![win, windowNumber];
        let none: *mut AnyObject = std::ptr::null_mut();
        // NSEventTypeRightMouseDown = 3
        let ev: *mut AnyObject = msg_send![class!(NSEvent),
            mouseEventWithType: 3usize, location: pt, modifierFlags: 0usize, timestamp: 0.0f64,
            windowNumber: num, context: none, eventNumber: 0isize, clickCount: 1isize, pressure: 1.0f32];
        if ev.is_null() {
            return;
        }
        let _: () = msg_send![class!(NSMenu), popUpContextMenu: menu, withEvent: ev, forView: view];
    }
}

/// macOS full screen: the system's title bar slides down at the top edge. Show it as a
/// standard bar there (title and material); outside full screen it stays transparent and
/// untitled under the app's own title strip.
pub fn fullscreen_titlebar(w: &Window, on: bool) {
    let Some(view) = ns_view(w) else { return };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return;
        }
        let _: () = msg_send![win, setTitlebarAppearsTransparent: !on];
        // NSWindowTitleVisible (0), NSWindowTitleHidden (1)
        let _: () = msg_send![win, setTitleVisibility: if on { 0isize } else { 1isize }];
    }
    traffic_lights(w, true);
}

/// Make this app the default for files with these extensions, as Finder's Get Info >
/// Open with > Change All does. Each type first goes through the silent
/// LSSetDefaultRoleHandlerForContentType; only a type still held by another app afterwards
/// (macOS ignores that call for types the user set in Finder) goes through NSWorkspace,
/// which asks the user to confirm, one dialog per type. There is no silent way for those.
/// Several extensions share one type (jpg, jpeg); each type is set once. Returns
/// (types set, types tried), or why nothing could be done. Blocks up to 10 s for the
/// answers, which arrive as callbacks: call it off the main thread (spawn_make_default).
pub fn make_default(exts: &[&str]) -> Result<(usize, usize), String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    #[link(name = "UniformTypeIdentifiers", kind = "framework")]
    extern "C" {}
    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        fn LSSetDefaultRoleHandlerForContentType(uti: *const std::ffi::c_void, role: u32, bundle: *const std::ffi::c_void) -> i32;
    }
    fn id_ns(s: &str) -> Retained<NSString> {
        NSString::from_str(s)
    }
    let app: Option<Retained<NSURL>> = unsafe {
        let b: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
        let id: Option<Retained<NSString>> = msg_send![b, bundleIdentifier];
        if id.is_none() { None } else { msg_send![b, bundleURL] }
    };
    let Some(app) = app else {
        return Err("Run ArkImage from ArkImage.app to make it the default app.".into());
    };
    let (ok, answered) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut seen = std::collections::HashSet::new();
    let mut tried = 0;
    unsafe {
        let ws: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let Some(utt) = AnyClass::get(c"UTType") else { return Err("This macOS has no UTType.".into()) };
        for e in exts {
            let ext = NSString::from_str(e);
            let t: *mut AnyObject = msg_send![utt, typeWithFilenameExtension: &*ext];
            if t.is_null() {
                continue;
            }
            let id: Retained<NSString> = msg_send![t, identifier];
            let id = id.to_string();
            if id.starts_with("dyn.") || !seen.insert(id.clone()) {
                continue;
            }
            tried += 1;
            // the silent route first; it holds for every type the user never set by hand
            let bid: Retained<NSString> = {
                let b: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
                msg_send![b, bundleIdentifier]
            };
            LSSetDefaultRoleHandlerForContentType(Retained::as_ptr(&id_ns(&id)) as _, 0xFFFF_FFFF, Retained::as_ptr(&bid) as _);
            let cur: *mut AnyObject = msg_send![ws, URLForApplicationToOpenContentType: t];
            let held = !cur.is_null() && {
                let cb: *mut AnyObject = msg_send![class!(NSBundle), bundleWithURL: cur];
                let cid: Option<Retained<NSString>> = if cb.is_null() { None } else { msg_send![cb, bundleIdentifier] };
                cid.is_some_and(|c| c.to_string() == bid.to_string())
            };
            if held {
                ok.fetch_add(1, Ordering::SeqCst);
                answered.fetch_add(1, Ordering::SeqCst);
                crate::trace(&format!("default app for {e} ({id}): ok, silently"));
                continue;
            }
            let (ok, answered, e) = (ok.clone(), answered.clone(), e.to_string());
            let done = block2::RcBlock::new(move |err: *mut AnyObject| {
                if err.is_null() {
                    ok.fetch_add(1, Ordering::SeqCst);
                }
                crate::trace(&format!("default app for {e} ({id}): {}", if err.is_null() { "ok" } else { "refused" }));
                answered.fetch_add(1, Ordering::SeqCst);
            });
            let _: () = msg_send![ws, setDefaultApplicationAtURL: &*app, toOpenContentType: t, completionHandler: &*done];
        }
        let t0 = std::time::Instant::now();
        while answered.load(Ordering::SeqCst) < tried && t0.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    Ok((ok.load(Ordering::SeqCst), tried))
}

/// Run make_default on a worker thread and send the message to show as a UserEvent.
pub fn spawn_make_default(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        let exts: Vec<&str> = crate::source::IMAGE_EXTS.iter().filter(|e| !crate::source::NOT_ASSOCIATED.contains(e)).copied().collect();
        let r = make_default(&exts);
        crate::trace(&format!("make default: {r:?}"));
        let msg = match r {
            Ok((done, all)) if done == all => format!("ArkImage now opens all {all} supported image types by default."),
            Ok((done, all)) => format!("ArkImage now opens {done} of {all} supported image types by default. macOS kept the others with their current apps."),
            Err(e) => e,
        };
        let _ = proxy.send_event(UserEvent::MadeDefault(msg));
    });
}

/// The window is in native full screen (NSWindowStyleMaskFullScreen, 1 << 14).
pub fn is_fullscreen(w: &Window) -> bool {
    let Some(view) = ns_view(w) else { return false };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return false;
        }
        let mask: usize = msg_send![win, styleMask];
        mask & (1 << 14) != 0
    }
}

/// NSWindow isZoomed, read without changing the style mask (see app::is_maximized).
/// A window without a title bar is never zoomed.
pub fn is_zoomed(w: &Window) -> bool {
    let Some(view) = ns_view(w) else { return false };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if win.is_null() {
            return false;
        }
        let mask: usize = msg_send![win, styleMask];
        mask & 1 != 0 && msg_send![win, isZoomed]
    }
}

/// Test hook: click the green title-bar button as a person would.
pub fn press_green(w: &Window) {
    let Some(view) = ns_view(w) else { return };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        let zoom: *mut AnyObject = if win.is_null() { std::ptr::null_mut() } else { msg_send![win, standardWindowButton: 2usize] };
        if !zoom.is_null() {
            let _: () = msg_send![zoom, performClick: std::ptr::null::<AnyObject>()];
        }
    }
}

/// Started from a mounted disk image or from App Translocation (a downloaded app not yet
/// moved), the bundle is read-only: the updater cannot replace it, and Make Default points
/// at a copy that goes away. Offer to copy it to /Applications (or ~/Applications), start
/// the copy and quit. Asked once per copy. Returns true when this process should exit.
pub fn offer_move_to_applications(arg: Option<&std::path::Path>) -> bool {
    use std::process::Command;
    let Some(app) = crate::update::bundle_path() else { return false };
    let s = app.to_string_lossy().to_string();
    if !(s.starts_with("/Volumes/") || s.contains("/AppTranslocation/")) {
        return false;
    }
    // a translocated path changes at every launch; the disk image's name does not
    let key = if s.contains("/AppTranslocation/") { format!("translocated {}", env!("CARGO_PKG_VERSION")) } else { s.clone() };
    let note = crate::config::Config::dir().join("move-declined.txt");
    let declined = std::fs::read_to_string(&note).unwrap_or_default();
    if declined.lines().any(|l| l == key) {
        return false;
    }
    // test hook: ARKIMAGE_TEST_MOVE=<folder> answers Yes and moves into that folder
    let test_dir = std::env::var_os("ARKIMAGE_TEST_MOVE").map(std::path::PathBuf::from);
    let ask = test_dir.is_some()
        || alert_choice(
            "Move ArkImage to the Applications folder?",
            "It is running from a disk image or a download folder, where it cannot update itself.",
            "Move to Applications",
            "Not Now",
        );
    if !ask {
        let _ = std::fs::create_dir_all(note.parent().unwrap_or(std::path::Path::new("/tmp")));
        let _ = std::fs::write(&note, format!("{declined}{key}\n"));
        return false;
    }
    let writable = |d: &std::path::Path| {
        let t = d.join(".arkimage-write-test");
        let ok = std::fs::write(&t, b"").is_ok();
        let _ = std::fs::remove_file(&t);
        ok
    };
    let home_apps = std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Applications"));
    let dir = if let Some(d) = test_dir {
        d
    } else if writable(std::path::Path::new("/Applications")) {
        std::path::PathBuf::from("/Applications")
    } else if let Some(h) = home_apps {
        let _ = std::fs::create_dir_all(&h);
        h
    } else {
        return false;
    };
    let dest = dir.join("ArkImage.app");
    let tmp = dir.join(".ArkImage-move.app");
    let _ = std::fs::remove_dir_all(&tmp);
    let copied = Command::new("/usr/bin/ditto").arg(&app).arg(&tmp).status().is_ok_and(|s| s.success());
    if !copied {
        let _ = std::fs::remove_dir_all(&tmp);
        crate::dialog::tell(None, "Move to Applications", &format!("Could not copy ArkImage to {}.", dir.display()), crate::dialog::Kind::Error);
        return false;
    }
    // an older copy there is replaced
    let old = dir.join(".ArkImage.app.old");
    let _ = std::fs::remove_dir_all(&old);
    if dest.exists() && std::fs::rename(&dest, &old).is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
        crate::dialog::tell(None, "Move to Applications", "Quit the ArkImage that runs from Applications, then try again.", crate::dialog::Kind::Error);
        return false;
    }
    if std::fs::rename(&tmp, &dest).is_err() {
        let _ = std::fs::rename(&old, &dest);
        return false;
    }
    let _ = std::fs::remove_dir_all(&old);
    crate::trace(&format!("moved to {}", dest.display()));
    let mut open = Command::new("/usr/bin/open");
    open.arg("-n").arg(&dest);
    if let Some(a) = arg {
        open.arg("--args").arg(a);
    }
    open.spawn().is_ok()
}

/// A modal alert before the event loop runs, with named buttons. True for the first one.
fn alert_choice(title: &str, text: &str, yes: &str, no: &str) -> bool {
    use objc2_foundation::NSString;
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        // NSApplicationActivationPolicyRegular (0)
        let _: bool = msg_send![app, setActivationPolicy: 0isize];
        let _: () = msg_send![app, activateIgnoringOtherApps: true];
        let a: *mut AnyObject = msg_send![class!(NSAlert), new];
        let _: () = msg_send![a, setMessageText: &*NSString::from_str(title)];
        let _: () = msg_send![a, setInformativeText: &*NSString::from_str(text)];
        let _: *mut AnyObject = msg_send![a, addButtonWithTitle: &*NSString::from_str(yes)];
        let _: *mut AnyObject = msg_send![a, addButtonWithTitle: &*NSString::from_str(no)];
        // NSAlertFirstButtonReturn (1000)
        let r: isize = msg_send![a, runModal];
        crate::trace(&format!("move alert returned {r}"));
        r == 1000
    }
}

/// While Settings is the active window, pinches over the image reach the image window but
/// not winit's view in it, so they did nothing: hand them to the content view, which
/// turns them into PinchGesture. With ARKIMAGE_TRACE set, every pinch is
/// traced with its window.
pub fn route_pinches() {
    // NSEventMaskMagnify = 1 << 30
    let block = block2::RcBlock::new(|ev: *mut AnyObject| -> *mut AnyObject {
        unsafe {
            let m: f64 = msg_send![ev, magnification];
            let win: *mut AnyObject = msg_send![ev, window];
            let key: bool = !win.is_null() && msg_send![win, isKeyWindow];
            // only while our Settings window is the active one; a local monitor sees only
            // this app's events, and nothing else is rerouted
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let kw: *mut AnyObject = msg_send![app, keyWindow];
            let settings = !kw.is_null() && {
                let t: *mut NSString = msg_send![kw, title];
                !t.is_null() && (*t).to_string() == "Settings"
            };
            crate::trace(&format!("appkit pinch {m:.3}, key window {key}, settings active {settings}"));
            if !win.is_null() && !key && settings {
                let view: *mut AnyObject = msg_send![win, contentView];
                if !view.is_null() {
                    let _: () = msg_send![view, magnifyWithEvent: ev];
                    return std::ptr::null_mut();
                }
            }
        }
        ev
    });
    unsafe {
        let _: *mut AnyObject = msg_send![class!(NSEvent), addLocalMonitorForEventsMatchingMask: 1u64 << 30, handler: &*block];
    }
    std::mem::forget(block);
}

/// The display (CGDirectDisplayID) holding the centre of the frontmost normal window on
/// screen, of any app; None when there is none.
pub fn front_window_display() -> Option<u32> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *mut AnyObject;
        fn CGGetDisplaysWithPoint(p: CgPoint, max: u32, displays: *mut u32, count: *mut u32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *mut AnyObject);
    }
    // kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, front to back
    let list = unsafe { CGWindowListCopyWindowInfo(1 | 16, 0) };
    if list.is_null() {
        return None;
    }
    let num = |d: *mut AnyObject, k: &str| -> f64 {
        let key = NSString::from_str(k);
        let v: *mut AnyObject = unsafe { msg_send![d, objectForKey: &*key] };
        if v.is_null() { f64::NAN } else { unsafe { msg_send![v, doubleValue] } }
    };
    let mut found = None;
    let n: usize = unsafe { msg_send![list, count] };
    for i in 0..n {
        let w: *mut AnyObject = unsafe { msg_send![list, objectAtIndex: i] };
        if num(w, "kCGWindowLayer") != 0.0 {
            continue;
        }
        let key = NSString::from_str("kCGWindowBounds");
        let b: *mut AnyObject = unsafe { msg_send![w, objectForKey: &*key] };
        if b.is_null() {
            continue;
        }
        let (x, y, bw, bh) = (num(b, "X"), num(b, "Y"), num(b, "Width"), num(b, "Height"));
        if !(bw > 1.0 && bh > 1.0) {
            continue;
        }
        let (mut d, mut c) = (0u32, 0u32);
        if unsafe { CGGetDisplaysWithPoint(CgPoint { x: x + bw / 2.0, y: y + bh / 2.0 }, 1, &mut d, &mut c) } == 0 && c == 1 {
            found = Some(d);
        }
        break;
    }
    unsafe { CFRelease(list) };
    found
}

/// Show a window above every app's windows without making it key or activating ArkImage.
/// Why: a window opened quietly (on another display than the window in front) went
/// behind the other apps' windows there; `set_visible` would make it key instead.
pub fn order_front_quietly(w: &Window) {
    let Some(view) = ns_view(w) else { return };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        if !win.is_null() {
            let _: () = msg_send![win, orderFrontRegardless];
        }
    }
}

/// Show a window right behind another of ours; neither becomes key.
pub fn order_behind(w: &Window, front: &Window) {
    let (Some(view), Some(front)) = (ns_view(w), ns_view(front)) else { return };
    unsafe {
        let win: *mut AnyObject = msg_send![view, window];
        let front: *mut AnyObject = msg_send![front, window];
        if !win.is_null() && !front.is_null() {
            let n: isize = msg_send![front, windowNumber];
            // NSWindowBelow
            let _: () = msg_send![win, orderWindow: -1isize, relativeTo: n];
        }
    }
}

/// `view` (UserEvent::Tapped) is this window's.
pub fn is_view(w: &Window, view: usize) -> bool {
    ns_view(w).is_some_and(|v| v as usize == view)
}

/// A three-finger tap: longest time from the first finger down to the last one up, and
/// farthest a finger may travel, in points on the trackpad (72 to the inch; 12 is 4 mm).
const TAP_MAX: Duration = Duration::from_millis(350);
const TAP_TRAVEL: f64 = 12.0;

/// Tells a three-finger tap from swipes, pinches and resting fingers.
struct Taps {
    began: Option<Instant>,
    /// Each finger of this touch, and where it came down.
    seen: Vec<(usize, f64, f64)>,
    spoiled: bool,
}

impl Taps {
    const fn new() -> Self {
        Self { began: None, seen: Vec::new(), spoiled: false }
    }

    /// The fingers on the trackpad now (id, x, y). True when they just ended a tap.
    fn step(&mut self, now: Instant, down: &[(usize, f64, f64)]) -> bool {
        if down.is_empty() {
            let tap = !self.spoiled && self.seen.len() == 3 && self.began.is_some_and(|t| now - t <= TAP_MAX);
            *self = Self::new();
            return tap;
        }
        self.began.get_or_insert(now);
        for &(id, x, y) in down {
            match self.seen.iter().find(|s| s.0 == id) {
                Some(&(_, x0, y0)) => self.spoiled |= (x - x0).hypot(y - y0) > TAP_TRAVEL,
                None => self.seen.push((id, x, y)),
            }
        }
        false
    }
}

/// The fingers of a trackpad event: id, and place in points on the trackpad.
unsafe fn fingers(ev: *mut AnyObject) -> Vec<(usize, f64, f64)> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Pair(f64, f64);
    unsafe impl objc2::Encode for Pair {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Size(f64, f64);
    unsafe impl objc2::Encode for Size {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    let mut down = Vec::new();
    unsafe {
        // NSTouchPhaseTouching: began, moved or stationary
        let set: *mut AnyObject = msg_send![ev, touchesMatchingPhase: 7usize, inView: std::ptr::null_mut::<AnyObject>()];
        let all: *mut AnyObject = if set.is_null() { std::ptr::null_mut() } else { msg_send![set, allObjects] };
        let n: usize = if all.is_null() { 0 } else { msg_send![all, count] };
        for i in 0..n {
            let t: *mut AnyObject = msg_send![all, objectAtIndex: i];
            let id: *mut AnyObject = msg_send![t, identity];
            let id: usize = if id.is_null() { 0 } else { msg_send![id, hash] };
            let (p, s): (Pair, Size) = (msg_send![t, normalizedPosition], msg_send![t, deviceSize]);
            down.push((id, p.0 * s.0, p.1 * s.1));
        }
    }
    down
}

/// macOS sends no middle click for a three-finger tap, so the window's view reads the
/// trackpad's touches itself. With "Look up & data detectors" on a three-finger tap, macOS
/// takes the tap and asks the view for a look-up instead; that counts as the tap too.
pub fn watch_taps(w: &Window) {
    static TAPS: Mutex<Taps> = Mutex::new(Taps::new());
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    type Touch = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject);
    fn tapped(view: *mut AnyObject, how: &str) {
        // one tap can come both ways
        let Ok(mut last) = LAST.lock() else { return };
        if last.is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
            return;
        }
        *last = Some(Instant::now());
        crate::trace(&format!("three-finger tap ({how})"));
        if let Some(Ok(p)) = PROXY.get().map(|p| p.lock()) {
            let _ = p.send_event(UserEvent::Tapped(view as usize));
        }
    }
    unsafe extern "C-unwind" fn touches(this: *mut AnyObject, _cmd: Sel, ev: *mut AnyObject) {
        let down = unsafe { fingers(ev) };
        if TAPS.lock().is_ok_and(|mut t| t.step(Instant::now(), &down)) {
            tapped(this, "touches");
        }
    }
    unsafe extern "C-unwind" fn cancelled(_this: *mut AnyObject, _cmd: Sel, _ev: *mut AnyObject) {
        if let Ok(mut t) = TAPS.lock() {
            *t = Taps::new();
        }
    }
    unsafe extern "C-unwind" fn look_up(this: *mut AnyObject, _cmd: Sel, _ev: *mut AnyObject) {
        // a force click asks for a look-up as well, with the button down
        let buttons: usize = unsafe { msg_send![class!(NSEvent), pressedMouseButtons] };
        if buttons == 0 {
            tapped(this, "look-up");
        }
    }
    let Some(view) = ns_view(w) else { return };
    static ADDED: OnceLock<()> = OnceLock::new();
    ADDED.get_or_init(|| {
        for (sel, f) in [
            (sel!(touchesBeganWithEvent:), touches as Touch),
            (sel!(touchesMovedWithEvent:), touches as Touch),
            (sel!(touchesEndedWithEvent:), touches as Touch),
            (sel!(touchesCancelledWithEvent:), cancelled as Touch),
            (sel!(quickLookWithEvent:), look_up as Touch),
        ] {
            unsafe {
                let cls = (*view).class() as *const AnyClass as *mut AnyClass;
                let ok = ffi::class_addMethod(cls, sel, std::mem::transmute::<Touch, Imp>(f), c"v@:@".as_ptr());
                crate::trace(&format!("trackpad: {sel} {}", if ok.as_bool() { "added" } else { "not added" }));
            }
        }
    });
    // NSTouchTypeMaskIndirect: a trackpad's touches
    unsafe {
        let _: () = msg_send![view, setAllowedTouchTypes: 2usize];
    }
}

/// The event being handled is a move with no button held. macOS sends such a move only when
/// every button is up; a drag, and the position that comes with a press or a release, have
/// types of their own.
pub fn plain_move() -> bool {
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let ev: *mut AnyObject = msg_send![app, currentEvent];
        if ev.is_null() {
            return false;
        }
        let kind: usize = msg_send![ev, type];
        // NSEventTypeMouseMoved
        kind == 5
    }
}

/// The keys and look-ups of `test_mouse`.
fn test_key_or_look_up(win: isize, kind: usize, code: u16) {
    objc2::rc::autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return;
        }
        if kind == 33 {
            let w: *mut AnyObject = msg_send![app, windowWithWindowNumber: win];
            let v: *mut AnyObject = if w.is_null() { std::ptr::null_mut() } else { msg_send![w, contentView] };
            if !v.is_null() {
                let _: () = msg_send![v, performSelectorOnMainThread: sel!(quickLookWithEvent:), withObject: std::ptr::null_mut::<AnyObject>(), waitUntilDone: false];
            }
            return;
        }
        let text = NSString::from_str(match code { 36 => "\r", 53 => "\u{1b}", _ => "" });
        let zero = NSRect::default().origin;
        let e: *mut AnyObject = msg_send![class!(NSEvent), keyEventWithType: kind, location: zero, modifierFlags: 0usize, timestamp: 0.0f64, windowNumber: win, context: std::ptr::null_mut::<AnyObject>(), characters: &*text, charactersIgnoringModifiers: &*text, isARepeat: false, keyCode: code];
        if !e.is_null() {
            let _: () = msg_send![app, postEvent: e, atStart: false];
        }
    });
}

/// The same mouse event, as the middle button's.
unsafe fn middle(e: *mut AnyObject) -> *mut AnyObject {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSetIntegerValueField(e: *mut std::ffi::c_void, field: u32, v: i64);
    }
    type Get = unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> *mut std::ffi::c_void;
    type Make = unsafe extern "C-unwind" fn(*const AnyClass, Sel, *mut std::ffi::c_void) -> *mut AnyObject;
    extern "C" {
        fn objc_msgSend();
    }
    unsafe {
        let get: Get = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let make: Make = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let cg = get(e, sel!(CGEvent));
        // kCGMouseEventButtonNumber
        CGEventSetIntegerValueField(cg, 3, 2);
        make(class!(NSEvent), sel!(eventWithCGEvent:), cg)
    }
}

/// Test hook ARKIMAGE_TEST_MOUSE=<pipe>: each line "<window number> <event type> <x> <y>"
/// (points, from the window's lower left) becomes a mouse event in this app's own queue. It
/// takes the way of a real one from there, and needs neither the pointer nor the focus:
/// macOS hands an app in the background no posted mouse events.
pub fn test_mouse() {
    let Some(path) = std::env::var_os("ARKIMAGE_TEST_MOUSE") else { return };
    std::thread::spawn(move || {
        use std::io::BufRead;
        #[repr(C)]
        struct Point {
            x: f64,
            y: f64,
        }
        let Ok(f) = std::fs::File::open(path) else { return };
        for l in std::io::BufReader::new(f).lines().map_while(Result::ok) {
            let v: Vec<f64> = l.split_whitespace().filter_map(|t| t.parse().ok()).collect();
            let [win, kind, x, y] = v[..] else { continue };
            // 10, 11: a key (its code in place of x); 33: a look-up, as from a three-finger tap
            if kind == 10.0 || kind == 11.0 || kind == 33.0 {
                test_key_or_look_up(win as isize, kind as usize, x as u16);
                continue;
            }
            type Make = unsafe extern "C-unwind" fn(*const AnyClass, Sel, usize, Point, usize, f64, isize, *mut AnyObject, isize, isize, f32) -> *mut AnyObject;
            type Post = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, bool);
            extern "C" {
                fn objc_msgSend();
            }
            objc2::rc::autoreleasepool(|_| unsafe {
                let make: Make = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
                let post: Post = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
                let down = if kind == 1.0 || kind == 6.0 { 1.0 } else { 0.0 };
                let clicks = if kind == 5.0 { 0 } else { 1 };
                let sel = sel!(mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:);
                let e = make(class!(NSEvent), sel, kind as usize, Point { x, y }, 0, 0.0, win as isize, std::ptr::null_mut(), 0, clicks, down);
                // 25, 26: the middle button, which an event made this way cannot name
                let e = if (kind == 25.0 || kind == 26.0) && !e.is_null() { middle(e) } else { e };
                let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                if !e.is_null() && !app.is_null() {
                    post(app, sel!(postEvent:atStart:), e, false);
                }
            });
        }
    });
}

#[cfg(test)]
mod tap_tests {
    use super::*;

    /// Steps of (ms, fingers down); true if one of them ended a tap.
    fn run(steps: &[(u64, &[(usize, f64, f64)])]) -> bool {
        let (t0, mut t) = (Instant::now(), Taps::new());
        steps.iter().fold(false, |hit, (ms, down)| t.step(t0 + Duration::from_millis(*ms), down) | hit)
    }

    const A: (usize, f64, f64) = (1, 100.0, 100.0);
    const B: (usize, f64, f64) = (2, 150.0, 110.0);
    const C: (usize, f64, f64) = (3, 200.0, 100.0);

    #[test]
    fn three_fingers_tap() {
        assert!(run(&[(0, &[A, B, C]), (120, &[])]));
        // fingers land and leave one by one, and roll a little
        assert!(run(&[(0, &[A]), (20, &[A, B]), (40, &[A, B, C]), (90, &[(1, 104.0, 103.0), B, C]), (130, &[B, C]), (150, &[C]), (170, &[])]));
    }

    #[test]
    fn other_touches_are_no_tap() {
        assert!(!run(&[(0, &[A, B]), (100, &[])]), "two fingers");
        assert!(!run(&[(0, &[A, B, C, (4, 250.0, 100.0)]), (100, &[])]), "four fingers");
        assert!(!run(&[(0, &[A, B, C]), (600, &[])]), "three fingers resting");
        assert!(!run(&[(0, &[A, B, C]), (60, &[(1, 140.0, 100.0), (2, 190.0, 110.0), (3, 240.0, 100.0)]), (120, &[])]), "a swipe");
        assert!(!run(&[(0, &[A]), (900, &[A, B, C]), (1000, &[])]), "a resting finger joined by two");
    }

    #[test]
    fn a_tap_after_another_touch() {
        assert!(run(&[(0, &[A, B]), (400, &[]), (500, &[A, B, C]), (600, &[])]));
    }

    /// Objects that answer as NSEvent and NSTouch do: macOS gives no way to make real touches.
    #[test]
    fn reads_the_fingers_of_an_event() {
        use objc2::runtime::ClassBuilder;
        type P = objc2_foundation::NSPoint;
        type S = objc2_foundation::NSSize;
        unsafe extern "C-unwind" fn identity(this: *mut AnyObject, _: Sel) -> *mut AnyObject {
            this
        }
        unsafe extern "C-unwind" fn at(_: *mut AnyObject, _: Sel) -> P {
            P::new(0.25, 0.5)
        }
        unsafe extern "C-unwind" fn size(_: *mut AnyObject, _: Sel) -> S {
            S::new(400.0, 200.0)
        }
        unsafe extern "C-unwind" fn matching(_: *mut AnyObject, _: Sel, phase: usize, _: *mut AnyObject) -> *mut AnyObject {
            assert_eq!(phase, 7);
            unsafe {
                let set: *mut AnyObject = msg_send![class!(NSMutableSet), set];
                for _ in 0..3 {
                    let t: *mut AnyObject = msg_send![AnyClass::get(c"ArkTestTouch").unwrap(), new];
                    let _: () = msg_send![set, addObject: t];
                }
                set
            }
        }
        unsafe {
            let mut t = ClassBuilder::new(c"ArkTestTouch", class!(NSObject)).unwrap();
            t.add_method(sel!(identity), identity as unsafe extern "C-unwind" fn(_, _) -> _);
            t.add_method(sel!(normalizedPosition), at as unsafe extern "C-unwind" fn(_, _) -> _);
            t.add_method(sel!(deviceSize), size as unsafe extern "C-unwind" fn(_, _) -> _);
            let fake = t.register();
            let mut e = ClassBuilder::new(c"ArkTestTouches", class!(NSObject)).unwrap();
            e.add_method(sel!(touchesMatchingPhase:inView:), matching as unsafe extern "C-unwind" fn(_, _, _, _) -> _);
            let ev: *mut AnyObject = msg_send![e.register(), new];
            let got = fingers(ev);
            assert_eq!(got.len(), 3);
            assert!(got.iter().all(|f| (f.1, f.2) == (100.0, 100.0)) && got[0].0 != got[1].0);
            // the real NSTouch answers with the same types
            #[link(name = "AppKit", kind = "framework")]
            extern "C" {}
            let real = AnyClass::get(c"NSTouch").unwrap();
            for s in [sel!(identity), sel!(normalizedPosition), sel!(deviceSize)] {
                let (a, b) = (real.instance_method(s).unwrap(), fake.instance_method(s).unwrap());
                assert_eq!(a.return_type().to_str(), b.return_type().to_str(), "{s}");
            }
            assert!(AnyClass::get(c"NSEvent").unwrap().instance_method(sel!(touchesMatchingPhase:inView:)).is_some());
        }
    }
}
