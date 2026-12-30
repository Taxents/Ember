//! The Mac's side of what `win.rs` does on Windows, under the same names. So far it's what Ember
//! needs to run in a plain window; what says "not there yet" does nothing.

#![allow(dead_code)] // The parts Windows alone has to tell about so far.

use raw_window_handle::RawWindowHandle;
use std::path::{Path, PathBuf};

/// What the media keys and the system's own controls ask for.
#[derive(Debug, Clone, Copy)]
pub enum Remote {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
    Minimized,
    Restored,
    /// The mouse's back and forward side buttons.
    Back,
    Forward,
    /// The system's seek bar was moved, to this many ms.
    Seek(u64),
    /// On the stage: the window moved, or the displays or their work areas changed.
    Displays,
}

/// The app's window: its `NSView`.
#[derive(Debug, Clone, Copy)]
pub struct Window(pub *mut std::ffi::c_void);

pub fn window_of(h: RawWindowHandle) -> Option<Window> {
    match h {
        RawWindowHandle::AppKit(h) => Some(Window(h.ns_view.as_ptr())),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// The system sees to it.
pub fn dpi_aware() {}

/// The system opens an app once; one started by hand from a terminal isn't noticed yet.
pub fn only_one(_waits: bool, _show: impl Fn() + Send + 'static) -> bool {
    true
}

pub fn show_window(_: Window) {}

pub fn below_normal_priority() {}

pub fn trim_working_set() {}

pub fn dark_title_bar(_: Window) {}

/// Minimizing, the mouse's side buttons: not there yet.
pub fn install(_: Window, _remote: impl Fn(Remote) + 'static) {}

/// Windows' taskbar buttons; the Dock has none.
pub fn taskbar_playing(_: Window, _playing: bool) {}

/// Now Playing and the media keys: not there yet, so there is never one of these.
pub enum Media {}

impl Media {
    pub fn new(_: Window) -> Result<Self, &'static str> {
        Err("not on the Mac yet")
    }

    pub fn timeline(&self, _position_ms: u64, _duration_ms: u64) {
        match *self {}
    }

    pub fn track(&self, _title: &str, _artist: &str, _album: &str, _art_url: Option<&str>) {
        match *self {}
    }

    pub fn status(&self, _playing: Option<bool>) {
        match *self {}
    }
}

fn open(what: &std::ffi::OsStr) {
    match std::process::Command::new("/usr/bin/open")
        .arg(what)
        .spawn()
    {
        // Waited for, or it stays behind as a zombie.
        Ok(mut c) => {
            std::thread::spawn(move || c.wait());
        }
        Err(e) => log::warn!("open: {e}"),
    }
}

/// Opens a web page in the default browser.
pub fn open_url(url: &str) {
    // Never a program or a file.
    if url.starts_with("https://") {
        open(url.as_ref());
    }
}

/// Shows a folder in the Finder.
pub fn open_folder(dir: &Path) {
    open(dir.as_os_str());
}

/// Not there yet.
pub fn copy_text(_: Window, _text: &str) {
    log::warn!("copying isn't on the Mac yet");
}

/// Not there yet.
pub fn paste_text(_: Window) -> Option<String> {
    None
}

/// Not there yet.
pub fn pick_file(_owner: isize, _what: &str, _patterns: &str) -> Option<PathBuf> {
    log::warn!("choosing a file isn't on the Mac yet");
    None
}

/// Not there yet: the window opens where the system puts it.
pub fn placement(_: Window) -> Option<(i32, i32, i32, i32, bool)> {
    None
}

pub fn place(_: Window, _x: i32, _y: i32, _w: i32, _h: i32, _maximized: bool) {}

#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub name: String,
    pub work: Rect,
    /// How many times a second it refreshes.
    pub hz: u32,
}

/// The stage isn't there yet: with no display to go on, it doesn't open.
pub fn displays() -> Vec<Display> {
    Vec::new()
}

pub fn display_of_window(_: Window) -> Option<Display> {
    None
}

/// How the window was before it became the stage.
pub struct Windowed;

pub fn enter_stage(_: Window, _work: Rect) -> Option<Windowed> {
    None
}

pub fn fit_stage(_: Window, _work: Rect) {}

pub fn window_rect(_: Window) -> Option<Rect> {
    None
}

pub fn leave_stage(_: Window, _: &Windowed) {}

/// "Reduce motion" is on: not asked yet.
pub fn reduced_motion() -> bool {
    false
}
