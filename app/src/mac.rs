//! The Mac's side of what `win.rs` does on Windows, under the same names: the window and its menus,
//! Now Playing and the media keys, the clipboard, the stage.
//!
//! Places are in points from the top left of the main display, as Windows counts them; AppKit
//! counts from the bottom left.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_foundation::*;
use objc2_media_player::*;
use raw_window_handle::RawWindowHandle;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Duration;

/// What the media keys, the menus and the system's own controls ask for.
#[derive(Debug, Clone, Copy)]
pub enum Remote {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
    /// Minimized or hidden: nothing of it is seen.
    Minimized,
    Restored,
    /// The mouse's back and forward side buttons.
    Back,
    Forward,
    /// The system's seek bar was moved, to this many ms.
    Seek(u64),
    /// On the stage: the window moved, or the displays or their work areas changed.
    Displays,
    /// From the menus.
    Settings,
    FullScreen,
}

/// The app's window: its `NSView`.
#[derive(Debug, Clone, Copy)]
pub struct Window(pub *mut std::ffi::c_void);

impl Window {
    fn ns(self) -> Option<(Retained<NSWindow>, MainThreadMarker)> {
        let mtm = MainThreadMarker::new()?;
        // SAFETY: Slint's view, which lives as long as the app does, on the main thread.
        let view = unsafe { &*self.0.cast::<NSView>() };
        Some((view.window()?, mtm))
    }
}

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

/// Where the main display ends, which is where AppKit's counting begins.
fn main_height(mtm: MainThreadMarker) -> f64 {
    let all = NSScreen::screens(mtm);
    all.firstObject().map_or(0.0, |s| s.frame().size.height)
}

fn rect(r: NSRect, mtm: MainThreadMarker) -> Rect {
    let top = main_height(mtm) - r.origin.y - r.size.height;
    Rect {
        left: r.origin.x.round() as i32,
        top: top.round() as i32,
        right: (r.origin.x + r.size.width).round() as i32,
        bottom: (top + r.size.height).round() as i32,
    }
}

fn frame(r: Rect, mtm: MainThreadMarker) -> NSRect {
    let (w, h) = (f64::from(r.right - r.left), f64::from(r.bottom - r.top));
    NSRect::new(
        NSPoint::new(r.left.into(), main_height(mtm) - f64::from(r.top) - h),
        NSSize::new(w, h),
    )
}

/// Before any window exists: Slint's window without the menus it would put up on its own, in the
/// place of [`menus`]. The display's real resolution, the system sees to.
pub fn dpi_aware() {
    let made = i_slint_backend_winit::Backend::builder()
        .with_default_menu_bar(false)
        .build();
    match made {
        Ok(b) => {
            if let Err(e) = slint::platform::set_platform(Box::new(b)) {
                log::warn!("window system: {e}");
            }
        }
        Err(e) => log::warn!("window system: {e}"),
    }
}

/// Whether this is the only Ember running, so two never write the same settings, queue and
/// listening log. If not, the other one is asked to show itself. The system sees to that for an
/// app that's opened, not for one started by hand. `waits`: the other one is on its way out (it
/// restarts into an update). `show` runs, on its own thread, whenever a later one asks.
pub fn only_one(waits: bool, show: impl Fn() + Send + 'static) -> bool {
    use std::os::unix::net::{UnixListener, UnixStream};
    // A development build is on its own.
    let name = match cfg!(debug_assertions) {
        true => "running-dev",
        false => "running",
    };
    let dir = music_core::paths::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let Ok(lock) = std::fs::File::create(dir.join(name)) else {
        return true; // Can't tell: better two than none.
    };
    let door = dir.join(format!("{name}.sock"));
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock() {
        if !waits || std::time::Instant::now() > until {
            let _ = UnixStream::connect(&door);
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Held for as long as this one runs, however it ends.
    std::mem::forget(lock);
    let _ = std::fs::remove_file(&door);
    if let Ok(l) = UnixListener::bind(&door) {
        let _ = std::thread::Builder::new()
            .name("show".into())
            .spawn(move || {
                for _ in l.incoming().flatten() {
                    show();
                }
            });
    }
    true
}

pub fn show_window(w: Window) {
    let Some((w, mtm)) = w.ns() else { return };
    w.deminiaturize(None);
    w.makeKeyAndOrderFront(None);
    #[allow(deprecated)] // The newer one only asks, and may be refused.
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}

pub fn below_normal_priority() {
    const QOS_CLASS_UTILITY: u32 = 0x11;
    // SAFETY: only this thread's priority changes.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
}

/// Gives memory that's free again back to the system (used while minimized).
pub fn trim_working_set() {
    // SAFETY: null: every zone; 0: as much as there is.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

/// Dark title bar in the carbon colour.
pub fn dark_title_bar(w: Window) {
    let Some((w, _)) = w.ns() else { return };
    // SAFETY: AppKit's own constant.
    w.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
    w.setTitlebarAppearsTransparent(true);
    let c = |v: u8| f64::from(v) / 255.0;
    let carbon = NSColor::colorWithSRGBRed_green_blue_alpha(c(0x17), c(0x11), c(0x0F), 1.0);
    w.setBackgroundColor(Some(&carbon));
    // The green button makes it larger; Ember has a full screen of its own.
    w.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
}

// ---- what the system asks for ------------------------------------------------------------------

type RemoteHandler = Rc<dyn Fn(Remote)>;

thread_local! {
    static REMOTE: RefCell<Option<RemoteHandler>> = const { RefCell::new(None) };
    static MENUS: RefCell<Option<Retained<Menus>>> = const { RefCell::new(None) };
    static UNSEEN: Cell<bool> = const { Cell::new(false) };
}

/// Tells the app, in a turn of the event loop of its own: what asks may have been asked by it.
fn emit(r: Remote) {
    webkit::on_main(move |_| {
        if let Some(f) = REMOTE.with_borrow(Clone::clone) {
            f(r);
        }
    });
}

define_class!(
    // SAFETY: NSObject asks nothing of its subclasses, and there's no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "EmberMenus"]
    struct Menus;

    impl Menus {
        #[unsafe(method(quit:))]
        fn quit(&self, _: Option<&AnyObject>) {
            // Not `terminate:`, which ends the program before anything is saved.
            let _ = slint::quit_event_loop();
        }

        #[unsafe(method(settings:))]
        fn settings(&self, _: Option<&AnyObject>) {
            emit(Remote::Settings);
        }

        #[unsafe(method(playPause:))]
        fn play_pause(&self, _: Option<&AnyObject>) {
            emit(Remote::PlayPause);
        }

        #[unsafe(method(next:))]
        fn next(&self, _: Option<&AnyObject>) {
            emit(Remote::Next);
        }

        #[unsafe(method(previous:))]
        fn previous(&self, _: Option<&AnyObject>) {
            emit(Remote::Previous);
        }

        #[unsafe(method(back:))]
        fn back(&self, _: Option<&AnyObject>) {
            emit(Remote::Back);
        }

        #[unsafe(method(forward:))]
        fn forward(&self, _: Option<&AnyObject>) {
            emit(Remote::Forward);
        }

        #[unsafe(method(stage:))]
        fn stage(&self, _: Option<&AnyObject>) {
            emit(Remote::FullScreen);
        }
    }
);

fn menus(mtm: MainThreadMarker) {
    // SAFETY: a plain NSObject.
    let ours: Retained<Menus> = unsafe { msg_send![Menus::alloc(mtm), init] };
    // AppKit would add "Enter Full Screen" to the View menu, which Ember's window doesn't do.
    NSUserDefaults::standardUserDefaults()
        .setBool_forKey(false, ns_string!("NSFullScreenMenuItemEverywhere"));
    let bar = NSMenu::new(mtm);
    let cmd = NSEventModifierFlags::Command;
    let add = |m: &NSMenu, title: &str, action, key: &str, with| {
        // SAFETY: selectors of AppKit's own responders, or of `Menus`.
        let i = unsafe {
            m.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        };
        i.setKeyEquivalentModifierMask(with);
        i
    };
    let own = |m: &NSMenu, title: &str, action, key: &str, with| {
        // SAFETY: `ours` lives as long as the app does.
        unsafe { add(m, title, action, key, with).setTarget(Some(&ours)) };
    };
    let menu = |title: &str| {
        let m = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
        let i = NSMenuItem::new(mtm);
        i.setSubmenu(Some(&m));
        bar.addItem(&i);
        m
    };
    let line = |m: &NSMenu| m.addItem(&NSMenuItem::separatorItem(mtm));

    let m = menu("Ember");
    add(
        &m,
        "About Ember",
        sel!(orderFrontStandardAboutPanel:),
        "",
        cmd,
    );
    line(&m);
    own(&m, "Settings…", sel!(settings:), ",", cmd);
    line(&m);
    add(&m, "Hide Ember", sel!(hide:), "h", cmd);
    let option = cmd | NSEventModifierFlags::Option;
    add(&m, "Hide Others", sel!(hideOtherApplications:), "h", option);
    add(&m, "Show All", sel!(unhideAllApplications:), "", cmd);
    line(&m);
    own(&m, "Quit Ember", sel!(quit:), "q", cmd);

    // For the sign-in windows. In Ember's own nothing answers to these, so the keys go on to it.
    let m = menu("Edit");
    add(&m, "Undo", sel!(undo:), "z", cmd);
    add(&m, "Redo", sel!(redo:), "Z", cmd);
    line(&m);
    add(&m, "Cut", sel!(cut:), "x", cmd);
    add(&m, "Copy", sel!(copy:), "c", cmd);
    add(&m, "Paste", sel!(paste:), "v", cmd);
    add(&m, "Select All", sel!(selectAll:), "a", cmd);

    // No keys here: space and ⌘ with an arrow belong to whatever is being typed in.
    let m = menu("Playback");
    own(&m, "Play or Pause", sel!(playPause:), "", cmd);
    own(&m, "Next", sel!(next:), "", cmd);
    own(&m, "Previous", sel!(previous:), "", cmd);

    let m = menu("View");
    own(&m, "Back", sel!(back:), "[", cmd);
    own(&m, "Forward", sel!(forward:), "]", cmd);
    line(&m);
    let control = cmd | NSEventModifierFlags::Control;
    own(&m, "Full Screen", sel!(stage:), "f", control);

    let m = menu("Window");
    add(&m, "Minimize", sel!(performMiniaturize:), "m", cmd);
    add(&m, "Zoom", sel!(performZoom:), "", cmd);
    line(&m);
    add(&m, "Close", sel!(performClose:), "w", cmd);
    let app = NSApplication::sharedApplication(mtm);
    app.setWindowsMenu(Some(&m));
    app.setMainMenu(Some(&bar));
    MENUS.set(Some(ours));
}

/// The menus, minimizing and hiding, the displays, the mouse's side buttons. `remote` runs on the
/// UI thread, never while the app is asking for something itself.
pub fn install(w: Window, remote: impl Fn(Remote) + 'static) {
    let Some((window, mtm)) = w.ns() else { return };
    REMOTE.set(Some(Rc::new(remote)));
    menus(mtm);
    let center = NSNotificationCenter::defaultCenter();
    // For as long as the app runs, so what's handed back isn't kept.
    let on = |name: &NSNotificationName, of: Option<&AnyObject>, f: Box<dyn Fn()>| {
        let f = RcBlock::new(move |_: NonNull<NSNotification>| f());
        // SAFETY: told on the thread that posts it: the main one, for all of these.
        unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), of, None, &f) };
    };
    let seen = {
        let window = window.clone();
        move || {
            let unseen =
                window.isMiniaturized() || NSApplication::sharedApplication(mtm).isHidden();
            if UNSEEN.replace(unseen) != unseen {
                emit(match unseen {
                    true => Remote::Minimized,
                    false => Remote::Restored,
                });
            }
        }
    };
    let moved = || emit(Remote::Displays);
    // SAFETY: AppKit's own constants.
    unsafe {
        let this: Option<&AnyObject> = Some(&window);
        on(
            NSWindowDidMiniaturizeNotification,
            this,
            Box::new(seen.clone()),
        );
        on(
            NSWindowDidDeminiaturizeNotification,
            this,
            Box::new(seen.clone()),
        );
        on(
            NSApplicationDidHideNotification,
            None,
            Box::new(seen.clone()),
        );
        on(NSApplicationDidUnhideNotification, None, Box::new(seen));
        on(NSWindowDidChangeScreenNotification, this, Box::new(moved));
        on(
            NSApplicationDidChangeScreenParametersNotification,
            None,
            Box::new(moved),
        );
    }
    let side = RcBlock::new(|e: NonNull<NSEvent>| {
        // SAFETY: a valid event for as long as this runs.
        match unsafe { e.as_ref() }.buttonNumber() {
            3 => emit(Remote::Back),
            4 => emit(Remote::Forward),
            _ => {}
        }
        e.as_ptr()
    });
    // SAFETY: the block hands the event on as it came.
    let kept = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::OtherMouseUp, &side)
    };
    std::mem::forget(kept);
}

/// Windows' taskbar buttons; the Dock has none.
pub fn taskbar_playing(_: Window, _playing: bool) {}

// ---- Now Playing -------------------------------------------------------------------------------

/// Now Playing (the menu bar's and the lock screen's) and the media keys.
pub struct Media {
    info: Retained<NSMutableDictionary<NSString, AnyObject>>,
    /// Counts the songs, so a late cover isn't put on the next one.
    song: Rc<Cell<u64>>,
    /// While music plays the system mustn't put Ember to sleep behind other windows.
    awake: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
}

impl Media {
    pub fn new(_: Window) -> Result<Self, &'static str> {
        // SAFETY: on the main thread, as all of this.
        unsafe {
            let c = MPRemoteCommandCenter::sharedCommandCenter();
            let on = |command: &MPRemoteCommand, r: Remote| {
                let f = RcBlock::new(move |_: NonNull<MPRemoteCommandEvent>| {
                    emit(r);
                    MPRemoteCommandHandlerStatus::Success
                });
                command.addTargetWithHandler(&f);
            };
            on(&c.playCommand(), Remote::Play);
            on(&c.pauseCommand(), Remote::Pause);
            on(&c.togglePlayPauseCommand(), Remote::PlayPause);
            on(&c.nextTrackCommand(), Remote::Next);
            on(&c.previousTrackCommand(), Remote::Previous);
            let seek = RcBlock::new(|e: NonNull<MPRemoteCommandEvent>| {
                if let Some(e) = e
                    .as_ref()
                    .downcast_ref::<MPChangePlaybackPositionCommandEvent>()
                {
                    emit(Remote::Seek((e.positionTime().max(0.0) * 1000.0) as u64));
                }
                MPRemoteCommandHandlerStatus::Success
            });
            c.changePlaybackPositionCommand()
                .addTargetWithHandler(&seek);
        }
        Ok(Media {
            info: NSMutableDictionary::new(),
            song: Rc::default(),
            awake: RefCell::default(),
        })
    }

    fn set(&self, key: &NSString, v: &AnyObject) {
        // SAFETY: strings, numbers and artwork, as each key wants.
        unsafe {
            self.info.setObject_forKey(v, ProtocolObject::from_ref(key));
        }
    }

    fn tell(&self) {
        // SAFETY: as above.
        unsafe {
            MPNowPlayingInfoCenter::defaultCenter().setNowPlayingInfo(Some(&self.info.copy()));
        }
    }

    /// Where the song is (both 0: none).
    pub fn timeline(&self, position_ms: u64, duration_ms: u64) {
        let s = |ms: u64| NSNumber::new_f64(ms as f64 / 1000.0);
        // SAFETY: the framework's own constants.
        unsafe {
            self.set(MPMediaItemPropertyPlaybackDuration, &s(duration_ms));
            self.set(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                &s(position_ms.min(duration_ms)),
            );
        }
        self.tell();
    }

    pub fn track(&self, title: &str, artist: &str, album: &str, art_url: Option<&str>) {
        let mine = self.song.get() + 1;
        self.song.set(mine);
        // SAFETY: the framework's own constants.
        unsafe {
            self.set(MPMediaItemPropertyTitle, &NSString::from_str(title));
            self.set(MPMediaItemPropertyArtist, &NSString::from_str(artist));
            self.set(MPMediaItemPropertyAlbumTitle, &NSString::from_str(album));
            self.info.removeObjectForKey(MPMediaItemPropertyArtwork);
        }
        self.tell();
        let Some(url) = art_url.map(str::to_string) else {
            return;
        };
        let (info, song) = (self.info.clone(), self.song.clone());
        COVER.set(Some(Box::new(move |n, bytes| {
            if n != song.get() {
                return;
            }
            let Some(image) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(bytes))
            else {
                return;
            };
            let size = image.size();
            let give = RcBlock::new(move |_: NSSize| {
                NonNull::new(Retained::as_ptr(&image).cast_mut()).expect("an image")
            });
            // SAFETY: the block gives an image it keeps.
            unsafe {
                let art = MPMediaItemArtwork::initWithBoundsSize_requestHandler(
                    MPMediaItemArtwork::alloc(),
                    size,
                    &give,
                );
                info.setObject_forKey(&art, ProtocolObject::from_ref(MPMediaItemPropertyArtwork));
                MPNowPlayingInfoCenter::defaultCenter().setNowPlayingInfo(Some(&info.copy()));
            }
        })));
        std::thread::spawn(move || {
            let got = music_core::net::agent()
                .get(&url)
                .call()
                .ok()
                .filter(|r| r.status().is_success())
                .and_then(|mut r| r.body_mut().read_to_vec().ok());
            if let Some(bytes) = got {
                webkit::on_main(move |_| {
                    COVER.with_borrow(|f| {
                        if let Some(f) = f {
                            f(mine, &bytes);
                        }
                    });
                });
            }
        });
    }

    pub fn status(&self, playing: Option<bool>) {
        let on = playing == Some(true);
        // SAFETY: on the main thread, with the framework's own constants.
        unsafe {
            self.set(
                MPNowPlayingInfoPropertyPlaybackRate,
                &NSNumber::new_f64(f64::from(u8::from(on))),
            );
            self.tell();
            MPNowPlayingInfoCenter::defaultCenter().setPlaybackState(match playing {
                Some(true) => MPNowPlayingPlaybackState::Playing,
                Some(false) => MPNowPlayingPlaybackState::Paused,
                None => MPNowPlayingPlaybackState::Stopped,
            });
        }
        let mut awake = self.awake.borrow_mut();
        let p = NSProcessInfo::processInfo();
        if on && awake.is_none() {
            *awake = Some(p.beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
                ns_string!("Playing music"),
            ));
        } else if !on && let Some(a) = awake.take() {
            // SAFETY: what beginning it gave.
            unsafe { p.endActivity(&a) };
        }
    }
}

type Cover = Box<dyn Fn(u64, &[u8])>;

thread_local! {
    /// Puts the cover that was asked for last on its song.
    static COVER: RefCell<Option<Cover>> = const { RefCell::new(None) };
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

/// Puts text on the clipboard.
pub fn copy_text(_: Window, text: &str) {
    let p = NSPasteboard::generalPasteboard();
    p.clearContents();
    // SAFETY: AppKit's own constant.
    if !p.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString }) {
        log::warn!("clipboard: refused");
    }
}

/// The clipboard's text, if it holds any.
pub fn paste_text(_: Window) -> Option<String> {
    // SAFETY: as above.
    NSPasteboard::generalPasteboard()
        .stringForType(unsafe { NSPasteboardTypeString })
        .map(|s| s.to_string())
}

/// The system's own window for choosing a file. Waits until it's closed: on a thread of its own.
pub fn pick_file(_owner: isize, what: &str, patterns: &str) -> Option<PathBuf> {
    let (what, patterns) = (what.to_string(), patterns.to_string());
    let (tx, rx) = std::sync::mpsc::channel();
    webkit::on_main(move |mtm| {
        let p = NSOpenPanel::openPanel(mtm);
        p.setMessage(Some(&NSString::from_str(&what)));
        let kinds: Vec<_> = patterns
            .split(';')
            .map(|p| NSString::from_str(p.trim_start_matches("*.")))
            .collect();
        #[allow(deprecated)] // The newer one wants types, which not every kind of list has.
        p.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&kinds)));
        let panel = p.clone();
        let done = RcBlock::new(move |r: NSModalResponse| {
            let path = (r == NSModalResponseOK)
                .then(|| panel.URL().and_then(|u| u.path()))
                .flatten();
            let _ = tx.send(path.map(|p| PathBuf::from(p.to_string())));
        });
        p.beginWithCompletionHandler(&done);
    });
    rx.recv().ok().flatten()
}

// ---- where the window is -----------------------------------------------------------------------

/// Where the window is: (x, y, w, h), and whether it's maximized, which a Mac's never is.
pub fn placement(w: Window) -> Option<(i32, i32, i32, i32, bool)> {
    let (w, mtm) = w.ns()?;
    let r = rect(w.frame(), mtm);
    Some((r.left, r.top, r.right - r.left, r.bottom - r.top, false))
}

/// Puts the window back where [`placement`] found it, inside the nearest display (smaller if it
/// no longer fits).
pub fn place(w: Window, x: i32, y: i32, width: i32, height: i32, _maximized: bool) {
    let Some((w, mtm)) = w.ns() else { return };
    let want = Rect {
        left: x,
        top: y,
        right: x + width,
        bottom: y + height,
    };
    let works = NSScreen::screens(mtm)
        .iter()
        .map(|s| rect(s.visibleFrame(), mtm))
        .collect::<Vec<_>>();
    if let Some(work) = nearest(want, &works) {
        w.setFrame_display(frame(fitted(want, work), mtm), true);
    }
}

/// The display most of `r` is on, or the first.
fn nearest(r: Rect, all: &[Rect]) -> Option<Rect> {
    let shared = |d: &Rect| {
        let w = (r.right.min(d.right) - r.left.max(d.left)).max(0);
        let h = (r.bottom.min(d.bottom) - r.top.max(d.top)).max(0);
        i64::from(w) * i64::from(h)
    };
    let most = all.iter().map(shared).max()?;
    all.iter().find(|d| shared(d) == most).copied()
}

/// `r` made to fit `work`, at least 900 x 600 (the window's own least) where that fits.
fn fitted(r: Rect, work: Rect) -> Rect {
    let w = (r.right - r.left).max(900).min(work.right - work.left);
    let h = (r.bottom - r.top).max(600).min(work.bottom - work.top);
    let left = r.left.clamp(work.left, work.right - w);
    let top = r.top.clamp(work.top, work.bottom - h);
    Rect {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

// ---- the stage ---------------------------------------------------------------------------------

/// A display: a name of its own while it's connected, and all of it: the menu bar and the Dock
/// step aside for the stage.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub name: String,
    pub work: Rect,
    /// How many times a second it refreshes.
    pub hz: u32,
}

fn display_of(s: &NSScreen, mtm: MainThreadMarker) -> Display {
    let number = s
        .deviceDescription()
        .objectForKey(ns_string!("NSScreenNumber"))
        .and_then(|n| n.downcast::<NSNumber>().ok())
        .map_or(0, |n| n.as_u32());
    Display {
        name: format!("{} ({number})", s.localizedName()),
        work: rect(s.frame(), mtm),
        hz: match s.maximumFramesPerSecond() {
            n if n > 1 => n as u32,
            _ => 60,
        },
    }
}

/// Every display, left to right.
pub fn displays() -> Vec<Display> {
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let mut v: Vec<_> = NSScreen::screens(mtm)
        .iter()
        .map(|s| display_of(&s, mtm))
        .collect();
    v.sort_by_key(|d| (d.work.left, d.work.top));
    v
}

/// The display the window is (mostly) on.
pub fn display_of_window(w: Window) -> Option<Display> {
    let (w, mtm) = w.ns()?;
    let s = w.screen().or_else(|| NSScreen::mainScreen(mtm))?;
    Some(display_of(&s, mtm))
}

/// How the window was before it became the stage.
pub struct Windowed {
    style: NSWindowStyleMask,
    frame: NSRect,
}

/// Its keys go to the view again: changing a window's frame takes them away.
fn restyle(w: &NSWindow, style: NSWindowStyleMask) {
    let had = w.firstResponder();
    w.setStyleMask(style);
    w.makeFirstResponder(had.as_deref());
}

/// Makes the window the stage: without a frame, covering `work` (all of a display). Not a space of
/// its own: other windows work as usual. Returns what [`leave_stage`] puts back.
pub fn enter_stage(w: Window, work: Rect) -> Option<Windowed> {
    let (ns, mtm) = w.ns()?;
    ns.deminiaturize(None);
    let was = Windowed {
        style: ns.styleMask(),
        frame: ns.frame(),
    };
    // Back at the pointer's touch of the screen's edge.
    NSApplication::sharedApplication(mtm).setPresentationOptions(
        NSApplicationPresentationOptions::AutoHideMenuBar
            | NSApplicationPresentationOptions::AutoHideDock,
    );
    // Still one that can be minimized.
    restyle(
        &ns,
        NSWindowStyleMask::Borderless | NSWindowStyleMask::Miniaturizable,
    );
    ns.setHasShadow(false);
    fit_stage(w, work);
    Some(was)
}

/// Puts the stage over `work` (another display's, or the same one changed).
pub fn fit_stage(w: Window, work: Rect) {
    if let Some((w, mtm)) = w.ns() {
        w.setFrame_display(frame(work, mtm), true);
    }
}

/// The window's rectangle on screen.
pub fn window_rect(w: Window) -> Option<Rect> {
    let (w, mtm) = w.ns()?;
    Some(rect(w.frame(), mtm))
}

/// The window as it was before [`enter_stage`].
pub fn leave_stage(w: Window, was: &Windowed) {
    let Some((w, mtm)) = w.ns() else { return };
    NSApplication::sharedApplication(mtm)
        .setPresentationOptions(NSApplicationPresentationOptions::Default);
    restyle(&w, was.style);
    w.setHasShadow(true);
    w.setFrame_display(was.frame, true);
}

/// "Reduce motion" is on (System Settings › Accessibility › Motion).
pub fn reduced_motion() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_window_comes_back_where_it_can_be_seen() {
        let (main, side) = (r(0, 25, 1440, 900), r(1440, 0, 3360, 1080));
        let all = [main, side];
        let at = |w| fitted(w, nearest(w, &all).unwrap());
        assert_eq!(at(r(100, 100, 1100, 800)), r(100, 100, 1100, 800));
        assert_eq!(at(r(1500, 50, 2700, 900)), r(1500, 50, 2700, 900));
        // Its display is gone.
        assert_eq!(at(r(5000, 100, 6000, 800)), r(440, 100, 1440, 800));
        assert_eq!(at(r(0, 0, 4000, 3000)), side);
        assert_eq!(at(r(10, 30, 20, 40)), r(10, 30, 910, 630));
    }
}
