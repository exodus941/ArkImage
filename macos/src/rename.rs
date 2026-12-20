//! Rename: the text field in the Rename window, the rename on disk, and finding the file
//! on screen again after Explorer or Finder renamed it.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

/// The caret shows for this long, then hides for as long (Windows' own default).
const BLINK_MS: u128 = 530;

/// A one-line text field: characters, a caret, and a selection from `anchor` to `caret`.
pub struct Field {
    pub chars: Vec<char>,
    pub caret: usize,
    pub anchor: usize,
    /// Text an input method is still composing, shown at the caret.
    pub pre: String,
    /// Most UTF-16 units the text may hold.
    max: usize,
    /// First character shown, when the text is wider than the field.
    pub first: usize,
    /// The box as drawn (x0, y0, x1, y1), and the left edge of each shown character plus
    /// the right edge of the last one.
    pub rect: (f32, f32, f32, f32),
    pub edges: Vec<f32>,
    /// Where the caret was drawn: an input method opens its list there.
    pub caret_x: f32,
    /// The left button is down and selecting.
    pub selecting: bool,
    /// The last press and the clicks in a row (2 selects a word, 3 everything).
    click: Option<(Instant, f32, u8)>,
    blink: Instant,
}

/// A caret move.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Move {
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
}

/// Characters a file name can't hold.
pub fn allowed(c: char) -> bool {
    !c.is_control() && if cfg!(windows) { !"\\/:*?\"<>|".contains(c) } else { !"/:".contains(c) }
}

/// The places between whole letters (a base with its marks, an emoji with its parts), from
/// 0 to the end.
pub fn letters(chars: &[char]) -> Vec<usize> {
    use unicode_segmentation::UnicodeSegmentation;
    let s: String = chars.iter().collect();
    let mut at = 0;
    let mut out = vec![0];
    for g in s.graphemes(true) {
        at += g.chars().count();
        out.push(at);
    }
    out
}

/// A script that Backspace takes apart sign by sign, as the system's own fields do: India's
/// and Southeast Asia's. Elsewhere it takes the whole letter.
fn by_sign(c: char) -> bool {
    matches!(c as u32, 0x0900..=0x109F | 0x1780..=0x17FF | 0xA8E0..=0xA8FF)
}

impl Field {
    /// The whole text selected, the caret at its end.
    pub fn new(s: &str, max: usize) -> Self {
        let chars: Vec<char> = s.chars().collect();
        let n = chars.len();
        Self { chars, caret: n, anchor: 0, pre: String::new(), max, first: 0, rect: (0.0, 0.0, 0.0, 0.0), edges: Vec::new(), caret_x: 0.0, selecting: false, click: None, blink: Instant::now() }
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    /// The name to use: spaces at either end dropped.
    pub fn name(&self) -> String {
        self.text().trim().to_string()
    }

    /// The selection, start and end.
    pub fn sel(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }

    pub fn selected(&self) -> Option<String> {
        let (a, b) = self.sel();
        (a < b).then(|| self.chars[a..b].iter().collect())
    }

    fn touch(&mut self) {
        self.blink = Instant::now();
    }

    pub fn caret_on(&self) -> bool {
        self.blink.elapsed().as_millis() / BLINK_MS % 2 == 0
    }

    /// When the caret next shows or hides.
    pub fn blink_at(&self) -> Instant {
        let n = self.blink.elapsed().as_millis() / BLINK_MS + 1;
        self.blink + std::time::Duration::from_millis((n * BLINK_MS) as u64)
    }

    /// Type or paste over the selection. What a file name can't hold is left out.
    pub fn insert(&mut self, s: &str) {
        let add: Vec<char> = s.chars().filter(|c| allowed(*c)).collect();
        if add.is_empty() {
            return;
        }
        self.remove_sel();
        let mut room = self.max.saturating_sub(self.chars.iter().map(|c| c.len_utf16()).sum());
        for c in add {
            if c.len_utf16() > room {
                break;
            }
            room -= c.len_utf16();
            self.chars.insert(self.caret, c);
            self.caret += 1;
        }
        self.anchor = self.caret;
        self.touch();
    }

    /// Delete the selection; false when there is none.
    pub fn remove_sel(&mut self) -> bool {
        let (a, b) = self.sel();
        self.chars.drain(a..b);
        self.caret = a;
        self.anchor = a;
        self.touch();
        a < b
    }

    /// Backspace and Delete: the selection, else up to where `m` leads.
    pub fn delete(&mut self, m: Move) {
        if self.caret == self.anchor {
            self.caret = match m {
                Move::Left if self.caret > 0 && by_sign(self.chars[self.caret - 1]) => self.caret - 1,
                _ => self.target(m),
            };
        }
        self.remove_sel();
    }

    fn target(&self, m: Move) -> usize {
        let (c, n) = (self.caret, self.chars.len());
        let cuts = letters(&self.chars);
        // a sign belongs to its letter's word: the virama in "বন্ধু" is no letter itself
        let word = |i: usize| self.chars[cuts.iter().copied().rfind(|c| *c <= i).unwrap_or(0)].is_alphanumeric();
        match m {
            Move::Left => cuts.iter().copied().rfind(|x| *x < c).unwrap_or(0),
            Move::Right => cuts.iter().copied().find(|x| *x > c).unwrap_or(n),
            Move::Home => 0,
            Move::End => n,
            Move::WordLeft => {
                let mut i = c;
                while i > 0 && !word(i - 1) {
                    i -= 1;
                }
                while i > 0 && word(i - 1) {
                    i -= 1;
                }
                i
            }
            Move::WordRight => {
                let mut i = c;
                while i < n && word(i) {
                    i += 1;
                }
                while i < n && !word(i) {
                    i += 1;
                }
                i
            }
        }
    }

    /// Move the caret; `extend` (Shift) keeps the other end of the selection.
    pub fn go(&mut self, m: Move, extend: bool) {
        let (a, b) = self.sel();
        // an arrow without Shift first leaves a selection at that side
        self.caret = match m {
            Move::Left if !extend && a < b => a,
            Move::Right if !extend && a < b => b,
            _ => self.target(m),
        };
        if !extend {
            self.anchor = self.caret;
        }
        self.touch();
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.chars.len();
        self.touch();
    }

    pub fn hit(&self, x: f32, y: f32) -> bool {
        x >= self.rect.0 && x < self.rect.2 && y >= self.rect.1 && y < self.rect.3
    }

    /// The caret position nearest to `x`.
    fn at(&self, x: f32) -> usize {
        let mut best = (f32::MAX, self.first);
        for c in letters(&self.chars) {
            let Some(e) = c.checked_sub(self.first).and_then(|i| self.edges.get(i)) else { continue };
            // halfway goes to the right
            if (e - x).abs() <= best.0 {
                best = ((e - x).abs(), c);
            }
        }
        best.1.min(self.chars.len())
    }

    /// The left button went down at `x`.
    pub fn press(&mut self, x: f32, extend: bool) {
        let n = match self.click {
            Some((t, px, n)) if t.elapsed().as_millis() < 400 && (px - x).abs() < 6.0 => n % 3 + 1,
            _ => 1,
        };
        self.click = Some((Instant::now(), x, n));
        match n {
            1 => {
                self.caret = self.at(x);
                if !extend {
                    self.anchor = self.caret;
                }
                self.selecting = true;
            }
            2 => {
                let cuts = letters(&self.chars);
                let kind = |i: usize| self.chars[cuts.iter().copied().rfind(|c| *c <= i).unwrap_or(0)].is_alphanumeric();
                let len = self.chars.len();
                if len > 0 {
                    let i = self.at(x).min(len - 1);
                    let k = kind(i);
                    let a = (0..i).rev().take_while(|j| kind(*j) == k).last().unwrap_or(i);
                    let b = (i..len).take_while(|j| kind(*j) == k).last().unwrap_or(i) + 1;
                    (self.anchor, self.caret) = (a, b);
                }
            }
            _ => self.select_all(),
        }
        self.touch();
    }

    /// The pointer moved with the button down; past an edge the text scrolls by one.
    pub fn drag(&mut self, x: f32) {
        let n = self.chars.len();
        self.caret = if x < self.rect.0 {
            self.first.saturating_sub(1)
        } else if x >= self.rect.2 {
            (self.first + self.edges.len()).min(n)
        } else {
            self.at(x)
        };
        self.touch();
    }
}

/// A file name's stem and its extension with the dot ("a.b.png" is "a.b" and ".png").
pub fn split_ext(name: &str) -> (&str, &str) {
    name.rfind('.').map_or((name, ""), |i| name.split_at(i))
}

/// The name for copy `n` of a taken name, as the system numbers them: "a (2)" in
/// Explorer, "a 2" in Finder.
fn numbered(stem: &str, n: u32) -> String {
    match n {
        1 => stem.to_string(),
        _ if cfg!(target_os = "macos") => format!("{stem} {n}"),
        _ => format!("{stem} ({n})"),
    }
}

/// Both paths open one and the same folder entry, spelled differently (a drive that ignores
/// letter case and accent form). A hard link is a second entry, so it does not count.
#[cfg(target_os = "macos")]
fn same_entry(old: &Path, new: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &Path| fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let (Some(a), Some(b)) = (id(old), id(new)) else { return false };
    let listed = || fs::read_dir(new.parent()?).ok().map(|d| d.flatten().any(|e| Some(e.file_name().as_os_str()) == new.file_name()));
    // with other links about, only a change of case is surely this entry's own
    let lower = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    let own = fs::symlink_metadata(old).is_ok_and(|m| m.nlink() == 1) || lower(old) == lower(new);
    a == b && own && listed() == Some(false)
}

/// Rename without ever replacing a file: a taken name is an `AlreadyExists` error.
fn move_new(old: &Path, new: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(a: *const u16, b: *const u16, flags: u32) -> i32;
        }
        let w = |p: &Path| {
            let v: Vec<u16> = p.as_os_str().encode_wide().collect();
            // a path past the classic limit needs the long form
            let drive = v.len() > 2 && v[1] == b':' as u16;
            let head = if v.len() >= 248 && drive { "\\\\?\\" } else { "" };
            head.encode_utf16().chain(v).chain([0]).collect::<Vec<u16>>()
        };
        // no MOVEFILE_REPLACE_EXISTING: std::fs::rename replaces the other file
        if unsafe { MoveFileExW(w(old).as_ptr(), w(new).as_ptr(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        extern "C" {
            fn renamex_np(a: *const std::ffi::c_char, b: *const std::ffi::c_char, flags: u32) -> i32;
        }
        const RENAME_EXCL: u32 = 4;
        const ENOTSUP: i32 = 45;
        const EINVAL: i32 = 22;
        // letter case or accents only (both spellings open this file): not a taken name
        if same_entry(old, new) {
            return fs::rename(old, new);
        }
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(io::Error::from);
        let (a, b) = (c(old)?, c(new)?);
        // the check and the rename in one step: a file made in between is never replaced
        if unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // a drive without RENAME_EXCL (some network shares): check, then rename
        if !matches!(e.raw_os_error(), Some(ENOTSUP | EINVAL)) {
            return Err(e);
        }
        if fs::symlink_metadata(new).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(old, new)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if fs::symlink_metadata(new).is_ok() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(old, new)
    }
}

/// Give `old` the name `stem`, keeping its extension; a taken name gets the system's
/// number after it. Returns the new path.
pub fn rename(old: &Path, stem: &str) -> io::Result<PathBuf> {
    let name = old.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let (_, ext) = split_ext(&name);
    for n in 1..10_000 {
        let new = old.with_file_name(format!("{}{ext}", numbered(stem, n)));
        if new == old {
            return Ok(new);
        }
        match move_new(old, &new) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            r => return r.map(|_| as_listed(new)),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// The new path as its folder lists it. exFAT, FAT and Mac OS Extended drives store an
/// accent as its own character: the path as typed opened the file but was not in the
/// folder's list, so the image jumped to place 1 and showed twice.
fn as_listed(new: PathBuf) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |p: &Path| fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
        if let (Some(dir), Some(want)) = (new.parent(), id(&new)) {
            let all: Vec<PathBuf> = fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
            if !all.iter().any(|p| p.file_name() == new.file_name()) {
                let mut same = all.into_iter().filter(|p| id(p) == Some(want));
                if let (Some(p), None) = (same.next(), same.next()) {
                    return p;
                }
            }
        }
    }
    new
}

/// What tells a file apart when its name changes.
#[derive(Clone, Debug)]
pub struct Seen {
    pub path: PathBuf,
    size: u64,
    mtime: Option<SystemTime>,
    /// Volume and file number; a rename keeps both.
    id: Option<(u64, u64)>,
}

impl Seen {
    /// None: no such file.
    pub fn of(path: &Path) -> Option<Self> {
        #[cfg(windows)]
        let (md, id) = {
            use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
            #[repr(C)]
            #[derive(Default)]
            struct Info {
                attr: u32,
                times: [u32; 6],
                volume: u32,
                size: [u32; 2],
                links: u32,
                index: [u32; 2],
            }
            #[link(name = "kernel32")]
            extern "system" {
                fn GetFileInformationByHandle(h: *mut std::ffi::c_void, i: *mut Info) -> i32;
            }
            // access 0 reads only the attributes: it blocks nobody and nothing blocks it
            let f = fs::OpenOptions::new().access_mode(0).share_mode(7).open(path).ok()?;
            let mut i = Info::default();
            let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut i) } != 0;
            (f.metadata().ok()?, ok.then_some((i.volume as u64, (i.index[0] as u64) << 32 | i.index[1] as u64)))
        };
        #[cfg(unix)]
        let (md, id) = {
            use std::os::unix::fs::MetadataExt;
            let md = fs::metadata(path).ok()?;
            let id = Some((md.dev(), md.ino()));
            (md, id)
        };
        Some(Self { path: path.to_path_buf(), size: md.len(), mtime: md.modified().ok(), id })
    }

    /// The same file, whatever its name.
    pub fn same_file(&self, o: &Seen) -> bool {
        self.id.is_some() && self.id == o.id
    }

    /// Its content is as it was.
    pub fn unchanged(&self, o: &Seen) -> bool {
        self.size == o.size && self.mtime == o.mtime
    }

    /// Ask the drive for the file by its number: its path now, if it is still in its folder
    /// under another name. None too where a drive can't (exFAT, some network shares).
    #[cfg(windows)]
    fn by_number(&self) -> Option<PathBuf> {
        use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle, io::FromRawHandle};
        type Handle = *mut std::ffi::c_void;
        // FILE_ID_DESCRIPTOR, type 0: the 64-bit number, in a 16-byte union
        #[repr(C)]
        struct Id {
            size: u32,
            kind: u32,
            id: [u64; 2],
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenFileById(on: Handle, id: *const Id, access: u32, share: u32, sec: Handle, flags: u32) -> Handle;
            fn GetFinalPathNameByHandleW(h: Handle, p: *mut u16, n: u32, flags: u32) -> u32;
        }
        let dir = self.path.parent()?;
        // FILE_FLAG_BACKUP_SEMANTICS opens a folder: any handle names the drive
        let on = fs::OpenOptions::new().access_mode(0).share_mode(7).custom_flags(0x0200_0000).open(dir).ok()?;
        let id = Id { size: std::mem::size_of::<Id>() as u32, kind: 0, id: [self.id?.1, 0] };
        let h = unsafe { OpenFileById(on.as_raw_handle() as _, &id, 0, 7, std::ptr::null_mut(), 0) };
        if h.is_null() || h as isize == -1 {
            return None;
        }
        let f = unsafe { fs::File::from_raw_handle(h as _) };
        let mut buf = vec![0u16; 32768];
        let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle() as _, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        let now = PathBuf::from(std::ffi::OsString::from_wide(buf.get(..n).filter(|b| !b.is_empty())?));
        // by its name only: the folder may be open through a mapped drive or a junction
        let p = dir.join(now.file_name()?);
        (p != self.path && Seen::of(&p).is_some_and(|s| s.same_file(self))).then_some(p)
    }

    /// The same file under another name in its folder, or None. `known` says a path was
    /// in the folder before. A file with this one's number is it. Some drives (exFAT)
    /// renumber a renamed file: there, one new file with its exact size and time is it.
    pub fn renamed(&self, known: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        let kind = |p: &Path| crate::source::is_archive_name(&p.to_string_lossy());
        // the number first: a file saved and then renamed has another size and time
        #[cfg(windows)]
        if let Some(p) = self.by_number().filter(|p| kind(p) == kind(&self.path) && (kind(p) || crate::source::is_image_name(&p.to_string_lossy()))) {
            return Some(p);
        }
        let mut same: Vec<PathBuf> = Vec::new();
        #[cfg(unix)]
        let mut numbered: Vec<PathBuf> = Vec::new();
        for de in fs::read_dir(self.path.parent()?).ok()?.flatten() {
            let p = de.path();
            let name = de.file_name().to_string_lossy().into_owned();
            if p == self.path || kind(&p) != kind(&self.path) || !(kind(&p) || crate::source::is_image_name(&name)) {
                continue;
            }
            // size and time come with the listing; only a match is opened for its number
            // (Unix: through a symlink, as the folder's list does; the number comes along)
            #[cfg(unix)]
            let md = fs::metadata(&p);
            #[cfg(not(unix))]
            let md = de.metadata();
            let Ok(md) = md else { continue };
            // the number first: a file saved and then renamed has another size and time
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if md.is_file() && self.id == Some((md.dev(), md.ino())) {
                    numbered.push(p);
                    continue;
                }
            }
            if md.is_file() && md.len() == self.size && md.modified().ok() == self.mtime {
                same.push(p);
            }
        }
        #[cfg(unix)]
        if let Some(p) = numbered.iter().find(|p| !known(p)).or(numbered.first()) {
            return Some(p.clone());
        }
        let by_id = same.iter().find(|p| self.id.is_some() && Seen::of(p).is_some_and(|s| s.id == self.id)).cloned();
        by_id.or_else(|| {
            if kind(&self.path) || self.path.exists() {
                return None;
            }
            let mut new = same.into_iter().filter(|p| !known(p));
            new.next().filter(|_| new.next().is_none())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("arkimage-rename-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn opens_selected_with_the_caret_at_the_end() {
        let mut f = Field::new("holiday", 200);
        assert_eq!((f.sel(), f.caret), ((0, 7), 7));
        f.insert("b");
        assert_eq!(f.text(), "b", "typing replaces the selected name");
    }

    #[test]
    fn edits() {
        let mut f = Field::new("one two", 200);
        f.go(Move::Right, false);
        assert_eq!(f.sel(), (7, 7), "Right leaves the selection at its end");
        f.go(Move::WordLeft, true);
        assert_eq!(f.selected().as_deref(), Some("two"));
        f.insert("three");
        assert_eq!(f.text(), "one three");
        f.delete(Move::Left);
        f.delete(Move::WordLeft);
        assert_eq!(f.text(), "one ");
        f.go(Move::Home, false);
        f.delete(Move::Right);
        assert_eq!((f.text().as_str(), f.name().as_str()), ("ne ", "ne"));
        f.select_all();
        assert_eq!(f.selected().as_deref(), Some("ne "));
    }

    #[test]
    fn moves_by_whole_letters() {
        // আমি: the vowel sign belongs to ম
        let mut f = Field::new("আমি", 200);
        f.go(Move::End, false);
        f.go(Move::Left, false);
        assert_eq!(f.caret, 1);
        f.go(Move::End, false);
        f.delete(Move::Left);
        assert_eq!(f.text(), "আম", "Backspace takes the sign only");
        // "ok" + a thumb with a skin tone + a heart drawn as emoji
        let mut f = Field::new("ok👍🏽❤\u{FE0F}", 200);
        f.go(Move::End, false);
        f.delete(Move::Left);
        assert_eq!(f.text(), "ok👍🏽");
        f.delete(Move::Left);
        assert_eq!(f.text(), "ok");
        // বন্ধু is one word, though its virama is no letter
        let mut f = Field::new("a বন্ধু", 200);
        f.go(Move::End, false);
        f.go(Move::WordLeft, false);
        assert_eq!(f.caret, 2);
    }

    #[test]
    fn refuses_what_a_name_cannot_hold() {
        let mut f = Field::new("", 5);
        f.insert("a/b\r\nc:d");
        assert_eq!(f.text(), "abcd");
        f.insert("efgh");
        assert_eq!(f.text(), "abcde", "stops at the longest name");
        f.select_all();
        f.insert("//");
        assert_eq!(f.text(), "abcde", "a refused character keeps the selection");
    }

    #[test]
    fn clicks_select() {
        let mut f = Field::new("ab cd", 200);
        f.rect = (0.0, 0.0, 100.0, 32.0);
        f.edges = vec![8.0, 18.0, 28.0, 38.0, 48.0, 58.0];
        f.press(40.0, false);
        assert_eq!(f.sel(), (3, 3));
        f.drag(57.0);
        assert_eq!(f.selected().as_deref(), Some("cd"));
        f.press(40.0, false);
        assert_eq!(f.selected().as_deref(), Some("cd"), "a double click takes the word");
        f.press(40.0, false);
        assert_eq!(f.sel(), (0, 5), "a third click takes everything");
    }

    #[test]
    fn taken_names_get_a_number_and_nothing_is_replaced() {
        let d = dir("taken");
        for (n, s) in [("a.png", "A"), ("b.png", "B"), ("c.png", "C"), ("b.jpg", "J")] {
            fs::write(d.join(n), s).unwrap();
        }
        let two = if cfg!(target_os = "macos") { "b 2.png" } else { "b (2).png" };
        let three = if cfg!(target_os = "macos") { "b 3.png" } else { "b (3).png" };
        assert_eq!(rename(&d.join("a.png"), "b").unwrap(), d.join(two));
        assert_eq!(rename(&d.join("c.png"), "b").unwrap(), d.join(three));
        for (n, s) in [("b.png", "B"), (two, "A"), (three, "C"), ("b.jpg", "J")] {
            assert_eq!(fs::read_to_string(d.join(n)).unwrap(), s, "{n}");
        }
        // only the letter case changes: the same file, not a taken name
        assert_eq!(rename(&d.join("b.png"), "B").unwrap(), d.join("B.png"));
        assert!(fs::read_dir(&d).unwrap().flatten().any(|e| e.file_name() == "B.png"));
        // its own name again, and a name with a dot in it
        assert_eq!(rename(&d.join("B.png"), "B").unwrap(), d.join("B.png"));
        assert_eq!(rename(&d.join("B.png"), "v1.5").unwrap(), d.join("v1.5.png"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn spellings_of_one_name_and_hard_links() {
        let d = dir("spell");
        let names = || {
            let mut v: Vec<String> = fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            v.sort();
            v
        };
        // an accent as two characters, typed again as one: the same file, no number
        fs::write(d.join("e\u{301}.png"), "E").unwrap();
        assert_eq!(rename(&d.join("e\u{301}.png"), "\u{e9}").unwrap(), d.join("\u{e9}.png"));
        assert_eq!(names().len(), 1);
        // a hard link is another entry: a taken name, and both stay
        fs::write(d.join("x.png"), "X").unwrap();
        fs::hard_link(d.join("x.png"), d.join("y.png")).unwrap();
        assert_eq!(rename(&d.join("x.png"), "y").unwrap(), d.join("y 2.png"));
        assert_eq!(&names()[..2], ["y 2.png", "y.png"]);
        // a link whose name differs only in case is taken too
        fs::write(d.join("p.png"), "P").unwrap();
        fs::hard_link(d.join("p.png"), d.join("Q.png")).unwrap();
        assert_eq!(rename(&d.join("p.png"), "q").unwrap(), d.join("q 2.png"));
        // a link's own change of case needs no number
        assert_eq!(rename(&d.join("Q.png"), "q").unwrap(), d.join("q.png"));
        // a broken link still holds its name
        std::os::unix::fs::symlink(d.join("nowhere"), d.join("z.png")).unwrap();
        assert_eq!(rename(&d.join("y.png"), "z").unwrap(), d.join("z 2.png"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn finds_a_file_saved_then_renamed_and_a_symlink() {
        let d = dir("saved");
        fs::write(d.join("a.png"), "one").unwrap();
        let s = Seen::of(&d.join("a.png")).unwrap();
        fs::write(d.join("a.png"), "longer now").unwrap();
        fs::rename(d.join("a.png"), d.join("b.png")).unwrap();
        assert_eq!(s.renamed(|_| false), Some(d.join("b.png")));
        assert!(!s.unchanged(&Seen::of(&d.join("b.png")).unwrap()));
        let out = dir("saved-target");
        fs::write(out.join("real.png"), "pic").unwrap();
        std::os::unix::fs::symlink(out.join("real.png"), d.join("link.png")).unwrap();
        let s = Seen::of(&d.join("link.png")).unwrap();
        fs::rename(d.join("link.png"), d.join("moved.png")).unwrap();
        assert_eq!(s.renamed(|_| false), Some(d.join("moved.png")));
        fs::remove_dir_all(&d).unwrap();
        fs::remove_dir_all(&out).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn finds_a_file_saved_then_renamed() {
        // in the home folder: a packaged app's redirected AppData has no lookup by number
        let d = dirs::home_dir().unwrap().join(format!(".arkimage-test-saved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("a.png"), "one").unwrap();
        let s = Seen::of(&d.join("a.png")).unwrap();
        fs::write(d.join("a.png"), "longer now").unwrap();
        assert_eq!(s.renamed(|_| false), None, "saved, not renamed");
        fs::rename(d.join("a.png"), d.join("b.png")).unwrap();
        assert_eq!(s.renamed(|_| false), Some(d.join("b.png")));
        assert!(!s.unchanged(&Seen::of(&d.join("b.png")).unwrap()));
        // moved to another folder: not followed there
        fs::create_dir(d.join("sub")).unwrap();
        fs::rename(d.join("b.png"), d.join("sub").join("c.png")).unwrap();
        assert_eq!(s.renamed(|_| false), None);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn finds_a_renamed_file_and_not_its_twin() {
        let d = dir("find");
        let (a, twin) = (d.join("a.png"), d.join("twin.png"));
        fs::write(&a, "same").unwrap();
        // another size: with the same one, written in the same clock tick, it is a match too
        fs::write(d.join("other.png"), "something else").unwrap();
        // a copy with the same size and time, as Explorer makes
        fs::copy(&a, &twin).unwrap();
        let t = fs::metadata(&a).unwrap().modified().unwrap();
        fs::File::options().write(true).open(&twin).unwrap().set_modified(t).unwrap();
        let s = Seen::of(&a).unwrap();
        let known = |p: &Path| p == twin;
        assert_eq!(s.renamed(known), None, "not renamed");
        fs::rename(&a, d.join("z.jpg")).unwrap();
        assert_eq!(s.renamed(known), Some(d.join("z.jpg")));
        fs::rename(d.join("z.jpg"), d.join("A.png")).unwrap();
        assert_eq!(s.renamed(known), Some(d.join("A.png")), "letter case only");
        // deleted: the twin was there before, so nothing is found
        fs::remove_file(d.join("A.png")).unwrap();
        assert_eq!(s.renamed(known), None);
        // a drive that renumbers on rename: the one new file with its size and time
        assert_eq!(s.renamed(|_| false), Some(twin.clone()));
        fs::remove_dir_all(&d).unwrap();
    }
}
