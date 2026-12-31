//! Windows integration: dark title bar, the media flyout (media keys), taskbar buttons,
//! minimize/restore notifications and trimming memory while minimized.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use windows::Media::{
    MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
    SystemMediaTransportControls, SystemMediaTransportControlsButton,
    SystemMediaTransportControlsTimelineProperties,
};
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, ValidateRect};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::Win32::UI::Shell::{
    DefSubclassProc, ITaskbarList3, SetWindowSubclass, THB_FLAGS, THB_ICON, THB_TOOLTIP,
    THBF_ENABLED, THBN_CLICKED, THUMBBUTTON, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, HICON, ICONINFO, IsIconic, RegisterWindowMessageW, SIZE_MAXIMIZED,
    SIZE_MINIMIZED, SIZE_RESTORED, SPI_SETWORKAREA, WM_COMMAND, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_PAINT, WM_SETTINGCHANGE, WM_SIZE, WM_WINDOWPOSCHANGED, WM_XBUTTONUP,
};
use windows::core::{HSTRING, w};

/// What the taskbar buttons and the media flyout ask for.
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
    /// The media flyout's seek bar was moved, to this many ms.
    Seek(u64),
    /// On the stage: the window moved, or the displays or their work areas changed.
    Displays,
}

/// The app's window.
pub type Window = HWND;

pub fn window_of(h: raw_window_handle::RawWindowHandle) -> Option<Window> {
    match h {
        raw_window_handle::RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as _)),
        _ => None,
    }
}

/// Draw at the display's real resolution instead of letting Windows stretch a 96-DPI bitmap.
/// Must run before any window exists.
pub fn dpi_aware() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    unsafe {
        if let Err(e) = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            log::warn!("DPI awareness: {e}");
        }
    }
}

/// The first Ember running listens on this; another one started signals it and leaves, so two
/// never write the same settings, queue and listening log. A development build is on its own.
const SHOW_EVENT: windows::core::PCWSTR = if cfg!(debug_assertions) {
    w!("Local\\EmberShowDev")
} else {
    w!("Local\\EmberShow")
};

/// Whether this is the only Ember running. If not, the other one is asked to show itself.
/// `waits`: the other one is on its way out (it restarts into an update).
/// `show` runs, on its own thread, whenever a later one asks.
pub fn only_one(waits: bool, show: impl Fn() + Send + 'static) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
    use windows::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let event = loop {
        let (event, other) = unsafe {
            let e = CreateEventW(None, false, false, SHOW_EVENT);
            (e, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        let Ok(event) = event else {
            return true; // Can't tell: better two than none.
        };
        if !other {
            break event;
        }
        let leaving = waits && std::time::Instant::now() < until;
        unsafe {
            if !leaving {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = SetEvent(event);
            }
            let _ = CloseHandle(event);
        }
        if !leaving {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    // Open for as long as this one runs.
    let event = event.0 as isize;
    let _ = std::thread::Builder::new()
        .name("show".into())
        .spawn(move || {
            while unsafe { WaitForSingleObject(HANDLE(event as _), INFINITE) }.0 == 0 {
                show();
            }
        });
    true
}

/// Brings the window up from the taskbar and to the front.
pub fn show_window(hwnd: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, SetForegroundWindow, ShowWindow};
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

pub fn below_normal_priority() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Gives the process's memory back to Windows (used while minimized).
pub fn trim_working_set() {
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

/// Dark title bar in the carbon colour (Windows 11; harmless elsewhere).
pub fn dark_title_bar(hwnd: HWND) {
    unsafe {
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(20), &on as *const _ as _, 4);
        let carbon = COLORREF(0x000F_1117); // #17110F as 0x00BBGGRR
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(35), &carbon as *const _ as _, 4);
    }
}

type RemoteHandler = Box<dyn Fn(Remote)>;

struct Taskbar {
    list: Option<ITaskbarList3>,
    icons: [HICON; 4], // previous, play, pause, next
    playing: bool,
}

/// The "TaskbarButtonCreated" message id. Separate from `TASKBAR`, because taskbar calls send
/// messages back to the window while that is borrowed.
static CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

thread_local! {
    static TASKBAR: RefCell<Option<Taskbar>> = const { RefCell::new(None) };
    static REMOTE: RefCell<Option<RemoteHandler>> = const { RefCell::new(None) };
}

const ID_PREV: u32 = 1;
const ID_PLAY: u32 = 2;
const ID_NEXT: u32 = 3;

/// Hooks the window: taskbar buttons, minimize/restore. `remote` runs on the UI thread, outside
/// the window procedure.
pub fn install(hwnd: HWND, remote: impl Fn(Remote) + 'static) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    REMOTE.with(|r| *r.borrow_mut() = Some(Box::new(remote)));
    let icons = [
        glyph(Glyph::Previous),
        glyph(Glyph::Play),
        glyph(Glyph::Pause),
        glyph(Glyph::Next),
    ];
    let created = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
    CREATED_MSG.store(created, std::sync::atomic::Ordering::Relaxed);
    TASKBAR.with(|t| {
        *t.borrow_mut() = Some(Taskbar {
            list: None,
            icons,
            playing: false,
        })
    });
    unsafe {
        let _ = SetWindowSubclass(hwnd, Some(subclass), 1, 0);
    }
    // The taskbar button may already exist (the window was shown before we hooked it).
    add_buttons(hwnd);
}

fn emit(r: Remote) {
    // Deferred, so the handler never runs inside the window procedure.
    let _ = slint::invoke_from_event_loop(move || {
        REMOTE.with(|f| {
            if let Some(f) = f.borrow().as_ref() {
                f(r)
            }
        })
    });
}

/// The least time between two of the stage's frames: just under a 120th of a second, so a frame
/// that is due isn't put off for being a hair early.
const STAGE_GAP: Duration = Duration::from_micros(7_100);

/// Whether a frame at `now` would follow the last one too closely; if not, it's the last one.
fn too_soon(now: Instant) -> bool {
    thread_local!(static LAST: Cell<Option<Instant>> = const { Cell::new(None) });
    LAST.with(|last| {
        let soon = last.get().is_some_and(|t| now - t < STAGE_GAP);
        if !soon {
            last.set(Some(now));
        }
        soon
    })
}

unsafe extern "system" fn subclass(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        // The stage draws no more often than it shows anything new. (Slint paints once more on
        // the tick after each change, with nothing new to show, which doubled its work; a change
        // that comes too soon asks again on its next tick.)
        WM_PAINT
            if STAGED.load(std::sync::atomic::Ordering::Relaxed) && too_soon(Instant::now()) =>
        {
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            return LRESULT(0);
        }
        // The size type alone isn't reliable (a restored-size message can arrive while still
        // minimized), so ask the window itself.
        WM_SIZE => match wp.0 as u32 {
            SIZE_MINIMIZED | SIZE_RESTORED | SIZE_MAXIMIZED => {
                emit(if unsafe { IsIconic(hwnd) }.as_bool() {
                    Remote::Minimized
                } else {
                    Remote::Restored
                })
            }
            _ => {}
        },
        // Side buttons: XBUTTON1 is back, XBUTTON2 forward.
        WM_XBUTTONUP => {
            match (wp.0 >> 16) & 0xFFFF {
                1 => emit(Remote::Back),
                2 => emit(Remote::Forward),
                _ => {}
            }
            return LRESULT(1);
        }
        WM_COMMAND if (wp.0 >> 16) as u32 == THBN_CLICKED => match (wp.0 & 0xFFFF) as u32 {
            ID_PREV => emit(Remote::Previous),
            ID_PLAY => emit(Remote::PlayPause),
            ID_NEXT => emit(Remote::Next),
            _ => {}
        },
        m if m != 0 && m == CREATED_MSG.load(std::sync::atomic::Ordering::Relaxed) => {
            add_buttons(hwnd)
        }
        // The stage keeps to its display's work area: told when that may have changed.
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_WINDOWPOSCHANGED
            if STAGED.load(std::sync::atomic::Ordering::Relaxed) =>
        {
            emit(Remote::Displays)
        }
        WM_SETTINGCHANGE
            if wp.0 as u32 == SPI_SETWORKAREA.0
                && STAGED.load(std::sync::atomic::Ordering::Relaxed) =>
        {
            emit(Remote::Displays)
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn button(id: u32, icon: HICON, tip: &str) -> THUMBBUTTON {
    let mut b = THUMBBUTTON {
        dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
        iId: id,
        hIcon: icon,
        dwFlags: THBF_ENABLED,
        ..Default::default()
    };
    for (d, s) in b.szTip.iter_mut().zip(tip.encode_utf16()) {
        *d = s;
    }
    b
}

fn buttons(t: &Taskbar) -> [THUMBBUTTON; 3] {
    [
        button(ID_PREV, t.icons[0], "Previous"),
        button(
            ID_PLAY,
            if t.playing { t.icons[2] } else { t.icons[1] },
            if t.playing { "Pause" } else { "Play" },
        ),
        button(ID_NEXT, t.icons[3], "Next"),
    ]
}

fn add_buttons(hwnd: HWND) {
    // Take what's needed and release the borrow before calling the taskbar.
    let Some((list, buttons)) = TASKBAR.with(|t| {
        let mut t = t.try_borrow_mut().ok()?;
        let t = t.as_mut()?;
        if t.list.is_none() {
            match unsafe {
                CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            } {
                Ok(l) => {
                    let _ = unsafe { l.HrInit() };
                    t.list = Some(l);
                }
                Err(e) => {
                    log::warn!("taskbar: {e}");
                    return None;
                }
            }
        }
        Some((t.list.clone()?, buttons(t)))
    }) else {
        return;
    };
    // Fails harmlessly if the buttons were already added.
    let _ = unsafe { list.ThumbBarAddButtons(hwnd, &buttons) };
}

/// Switches the taskbar's middle button between play and pause.
pub fn taskbar_playing(hwnd: HWND, playing: bool) {
    let Some((list, buttons)) = TASKBAR.with(|t| {
        let mut t = t.try_borrow_mut().ok()?;
        let t = t.as_mut()?;
        if t.playing == playing {
            return None;
        }
        t.playing = playing;
        Some((t.list.clone()?, buttons(t)))
    }) else {
        return;
    };
    let _ = unsafe { list.ThumbBarUpdateButtons(hwnd, &buttons) };
}

// ---- media flyout ------------------------------------------------------------------------------

pub struct Media {
    smtc: SystemMediaTransportControls,
}

impl Media {
    pub fn new(hwnd: HWND) -> windows::core::Result<Self> {
        let interop = windows::core::factory::<
            SystemMediaTransportControls,
            ISystemMediaTransportControlsInterop,
        >()?;
        let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd)? };
        smtc.SetIsEnabled(true)?;
        smtc.SetIsPlayEnabled(true)?;
        smtc.SetIsPauseEnabled(true)?;
        smtc.SetIsNextEnabled(true)?;
        smtc.SetIsPreviousEnabled(true)?;
        smtc.ButtonPressed(&windows::Foundation::TypedEventHandler::new(
            move |_,
                  args: windows::core::Ref<
                windows::Media::SystemMediaTransportControlsButtonPressedEventArgs,
            >| {
                if let Some(a) = args.as_ref() {
                    let r = match a.Button()? {
                        SystemMediaTransportControlsButton::Play => Remote::Play,
                        SystemMediaTransportControlsButton::Pause => Remote::Pause,
                        SystemMediaTransportControlsButton::Next => Remote::Next,
                        SystemMediaTransportControlsButton::Previous => Remote::Previous,
                        _ => return Ok(()),
                    };
                    emit(r);
                }
                Ok(())
            },
        ))?;
        smtc.PlaybackPositionChangeRequested(&windows::Foundation::TypedEventHandler::new(
            move |_, args: windows::core::Ref<PlaybackPositionChangeRequestedEventArgs>| {
                if let Some(a) = args.as_ref() {
                    // 100 ns units.
                    let ms = a.RequestedPlaybackPosition()?.Duration.max(0) / 10_000;
                    emit(Remote::Seek(ms as u64));
                }
                Ok(())
            },
        ))?;
        Ok(Media { smtc })
    }

    /// Where the song is, for the flyout's seek bar (both 0: none).
    pub fn timeline(&self, position_ms: u64, duration_ms: u64) {
        let span = |ms: u64| windows::Foundation::TimeSpan {
            Duration: ms as i64 * 10_000,
        };
        let r = (|| -> windows::core::Result<()> {
            let t = SystemMediaTransportControlsTimelineProperties::new()?;
            t.SetStartTime(span(0))?;
            t.SetMinSeekTime(span(0))?;
            t.SetEndTime(span(duration_ms))?;
            t.SetMaxSeekTime(span(duration_ms))?;
            t.SetPosition(span(position_ms.min(duration_ms)))?;
            self.smtc.UpdateTimelineProperties(&t)
        })();
        if let Err(e) = r {
            log::debug!("media timeline: {e}");
        }
    }

    pub fn track(&self, title: &str, artist: &str, album: &str, art_url: Option<&str>) {
        let r = (|| -> windows::core::Result<()> {
            let d = self.smtc.DisplayUpdater()?;
            d.SetType(MediaPlaybackType::Music)?;
            let m = d.MusicProperties()?;
            m.SetTitle(&HSTRING::from(title))?;
            m.SetArtist(&HSTRING::from(artist))?;
            m.SetAlbumTitle(&HSTRING::from(album))?;
            match art_url {
                Some(u) => d.SetThumbnail(&RandomAccessStreamReference::CreateFromUri(
                    &windows::Foundation::Uri::CreateUri(&HSTRING::from(u))?,
                )?)?,
                None => d.SetThumbnail(None)?,
            }
            d.Update()
        })();
        if let Err(e) = r {
            log::warn!("media controls: {e}");
        }
    }

    pub fn status(&self, playing: Option<bool>) {
        let s = match playing {
            Some(true) => MediaPlaybackStatus::Playing,
            Some(false) => MediaPlaybackStatus::Paused,
            None => MediaPlaybackStatus::Stopped,
        };
        let _ = self.smtc.SetPlaybackStatus(s);
    }
}

// ---- taskbar glyphs ----------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Glyph {
    Previous,
    Play,
    Pause,
    Next,
}

/// Draws a 20×20 white glyph (4× supersampled) as an icon.
fn glyph(g: Glyph) -> HICON {
    const N: usize = 20;
    type Poly = &'static [(f32, f32)];
    let polys: &[Poly] = match g {
        Glyph::Play => &[&[(6.0, 4.0), (16.0, 10.0), (6.0, 16.0)]],
        Glyph::Pause => &[
            &[(5.0, 4.0), (8.5, 4.0), (8.5, 16.0), (5.0, 16.0)],
            &[(11.5, 4.0), (15.0, 4.0), (15.0, 16.0), (11.5, 16.0)],
        ],
        Glyph::Next => &[
            &[(4.0, 4.5), (12.5, 10.0), (4.0, 15.5)],
            &[(13.5, 4.5), (16.0, 4.5), (16.0, 15.5), (13.5, 15.5)],
        ],
        Glyph::Previous => &[
            &[(16.0, 4.5), (7.5, 10.0), (16.0, 15.5)],
            &[(4.0, 4.5), (6.5, 4.5), (6.5, 15.5), (4.0, 15.5)],
        ],
    };
    let inside = |x: f32, y: f32| {
        polys.iter().any(|p| {
            let mut c = false;
            let mut j = p.len() - 1;
            for i in 0..p.len() {
                let (xi, yi) = p[i];
                let (xj, yj) = p[j];
                if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                    c = !c;
                }
                j = i;
            }
            c
        })
    };
    let mut bgra = vec![0u8; N * N * 4];
    for py in 0..N {
        for px in 0..N {
            let mut hits = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    if inside(
                        px as f32 + (sx as f32 + 0.5) / 4.0,
                        py as f32 + (sy as f32 + 0.5) / 4.0,
                    ) {
                        hits += 1;
                    }
                }
            }
            let a = (hits * 255 / 16) as u8;
            let o = (py * N + px) * 4;
            bgra[o..o + 4].copy_from_slice(&[a, a, a, a]); // premultiplied white
        }
    }
    unsafe {
        let color = CreateBitmap(N as i32, N as i32, 1, 32, Some(bgra.as_ptr() as _));
        let mask_bits = [0u8; N * N / 8 + N];
        let mask = CreateBitmap(N as i32, N as i32, 1, 1, Some(mask_bits.as_ptr() as _));
        let info = ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

/// Shows a folder in Explorer.
pub fn open_folder(dir: &std::path::Path) {
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}

/// Opens a web page in the default browser.
pub fn open_url(url: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{HSTRING, w};
    // Never a program or a file.
    if !url.starts_with("https://") {
        return;
    }
    // SAFETY: both strings outlive the call.
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(url),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

/// Puts text on the clipboard.
pub fn copy_text(hwnd: HWND, text: &str) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(mem);
                // The clipboard owns the memory from here.
                let _ = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// The clipboard's text, if it holds any.
pub fn paste_text(hwnd: HWND) -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let mut text = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
            let mem = HGLOBAL(h.0);
            let p = GlobalLock(mem) as *const u16;
            if !p.is_null() {
                let max = GlobalSize(mem) / 2;
                let len = (0..max).take_while(|&i| *p.add(i) != 0).count();
                text = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
                let _ = GlobalUnlock(mem);
            }
        }
        let _ = CloseClipboard();
        text
    }
}

/// Windows' own window for choosing a file. Runs until it's closed: on a thread of its own.
pub fn pick_file(owner: isize, what: &str, patterns: &str) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
    use windows::core::{HSTRING, PCWSTR};
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()?;
        let pick = || -> windows::core::Result<std::path::PathBuf> {
            let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let (what, patterns) = (HSTRING::from(what), HSTRING::from(patterns));
            d.SetFileTypes(&[COMDLG_FILTERSPEC {
                pszName: PCWSTR(what.as_ptr()),
                pszSpec: PCWSTR(patterns.as_ptr()),
            }])?;
            // Cancelled is an error here too.
            d.Show(Some(HWND(owner as *mut _)))?;
            let name = d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = name.to_string();
            CoTaskMemFree(Some(name.0 as *const _));
            Ok(path?.into())
        };
        let r = pick();
        CoUninitialize();
        r.ok()
    }
}

// ---- window placement --------------------------------------------------------------------------

/// Where the window was, in screen pixels: its restored (not maximized) rectangle, and whether
/// it was maximized.
pub fn placement(hwnd: HWND) -> Option<(i32, i32, i32, i32, bool)> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
    };
    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut wp) }.ok()?;
    // The restored rectangle is in work-area coordinates of the window's monitor.
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
    let _ = unsafe { GetMonitorInfoW(mon, &mut mi) };
    let (dx, dy) = (
        mi.rcWork.left - mi.rcMonitor.left,
        mi.rcWork.top - mi.rcMonitor.top,
    );
    let r = wp.rcNormalPosition;
    Some((
        r.left + dx,
        r.top + dy,
        r.right - r.left,
        r.bottom - r.top,
        wp.showCmd == SW_SHOWMAXIMIZED.0 as u32,
    ))
}

/// Puts the window back where [`placement`] found it, inside the work area of the nearest
/// monitor (smaller if it no longer fits, as on a smaller screen or at a larger scale).
pub fn place(hwnd: HWND, x: i32, y: i32, w: i32, h: i32, maximized: bool) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SW_MAXIMIZE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow,
    };
    let want = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mon = unsafe { MonitorFromRect(&want, MONITOR_DEFAULTTONEAREST) };
    if !unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        return;
    }
    let work = mi.rcWork;
    unsafe {
        // Onto its monitor first: when that has another scale, Windows resizes the window by the
        // difference as it arrives, so its size is given once it's there.
        let _ = SetWindowPos(
            hwnd,
            None,
            work.left,
            work.top,
            0,
            0,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
        );
        // Never smaller than the window's own least (900 x 600), as far as the screen has room.
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96) as i32;
        let (w, h, x, y) = fitted((x, y, w, h), (900 * dpi / 96, 600 * dpi / 96), work);
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        if maximized {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
}

/// A window's (x, y, w, h) made to fit `work`: (w, h, x, y), at least `least` where that fits.
fn fitted(
    (x, y, w, h): (i32, i32, i32, i32),
    least: (i32, i32),
    work: windows::Win32::Foundation::RECT,
) -> (i32, i32, i32, i32) {
    let w = w.max(least.0).min(work.right - work.left);
    let h = h.max(least.1).min(work.bottom - work.top);
    (
        w,
        h,
        x.clamp(work.left, work.right - w),
        y.clamp(work.top, work.bottom - h),
    )
}

// ---- the stage ---------------------------------------------------------------------------------

/// The window is the stage (borderless over a display's work area).
static STAGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A display: its device name (stable while it's connected) and its work area, the screen
/// without the taskbar, in screen pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub name: String,
    pub work: windows::Win32::Foundation::RECT,
    /// How many times a second it refreshes.
    pub hz: u32,
}

fn display_of(m: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<Display> {
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITORINFO,
        MONITORINFOEXW,
    };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(m, &mut mi as *mut _ as *mut MONITORINFO) }.as_bool() {
        return None;
    }
    let n = mi
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(mi.szDevice.len());
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let read = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(mi.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
    };
    // 0 and 1 mean the hardware's default rate.
    let hz = if read.as_bool() && dm.dmDisplayFrequency > 1 {
        dm.dmDisplayFrequency
    } else {
        60
    };
    Some(Display {
        name: String::from_utf16_lossy(&mi.szDevice[..n]),
        work: mi.monitorInfo.rcWork,
        hz,
    })
}

/// Every display, left to right.
pub fn displays() -> Vec<Display> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
    use windows::core::BOOL;
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let v = unsafe { &mut *(data.0 as *mut Vec<Display>) };
        v.extend(display_of(m));
        true.into()
    }
    let mut v: Vec<Display> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v.sort_by_key(|d| (d.work.left, d.work.top));
    v
}

/// The display the window is (mostly) on.
pub fn display_of_window(hwnd: HWND) -> Option<Display> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    display_of(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
}

/// How the window was before it became the stage.
pub struct Windowed {
    style: isize,
    place: windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT,
}

/// Makes the window the stage: no frame or rounded corners, covering `work` (a display's work
/// area, so the taskbar stays). Not exclusive full screen: other windows and the taskbar work as
/// usual. Returns what [`leave_stage`] puts back.
pub fn enter_stage(hwnd: HWND, work: windows::Win32::Foundation::RECT) -> Option<Windowed> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongPtrW, GetWindowPlacement, SW_SHOWNORMAL, SetWindowLongPtrW,
        SetWindowPlacement, WINDOWPLACEMENT, WS_CAPTION, WS_MAXIMIZEBOX, WS_THICKFRAME,
    };
    let mut place = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut place) }.ok()?;
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
    unsafe {
        // Out of maximized (or minimized) first, in one step: no restore animation.
        if place.showCmd != SW_SHOWNORMAL.0 as u32 {
            let mut normal = place;
            normal.showCmd = SW_SHOWNORMAL.0 as u32;
            let _ = SetWindowPlacement(hwnd, &normal);
        }
        let frame = (WS_CAPTION | WS_THICKFRAME | WS_MAXIMIZEBOX).0 as isize;
        SetWindowLongPtrW(hwnd, GWL_STYLE, style & !frame);
    }
    corners(hwnd, false);
    STAGED.store(true, std::sync::atomic::Ordering::Relaxed);
    fit_stage(hwnd, work);
    Some(Windowed { style, place })
}

/// Puts the stage over `work` (another display's, or the same one changed).
pub fn fit_stage(hwnd: HWND, work: windows::Win32::Foundation::RECT) {
    use windows::Win32::UI::WindowsAndMessaging::{SWP_FRAMECHANGED, SWP_NOZORDER, SetWindowPos};
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            work.left,
            work.top,
            work.right - work.left,
            work.bottom - work.top,
            SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
}

/// The window's rectangle on screen.
pub fn window_rect(hwnd: HWND) -> Option<windows::Win32::Foundation::RECT> {
    let mut r = Default::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut r) }.ok()?;
    Some(r)
}

/// The window as it was before [`enter_stage`]: frame, corners, place and size, maximized or not.
pub fn leave_stage(hwnd: HWND, w: &Windowed) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW,
        SetWindowPlacement, SetWindowPos, WS_MAXIMIZE, WS_MINIMIZE,
    };
    STAGED.store(false, std::sync::atomic::Ordering::Relaxed);
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            w.style & !((WS_MAXIMIZE | WS_MINIMIZE).0 as isize),
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
        let _ = SetWindowPlacement(hwnd, &w.place);
    }
    corners(hwnd, true);
}

/// Windows 11's rounded corners and hairline border: on (windowed) or off (the stage).
fn corners(hwnd: HWND, on: bool) {
    // DWMWA_WINDOW_CORNER_PREFERENCE (default / don't round), DWMWA_BORDER_COLOR (default / none).
    let corner: i32 = if on { 0 } else { 1 };
    let border: u32 = if on { 0xFFFF_FFFF } else { 0xFFFF_FFFE };
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(33), &corner as *const _ as _, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(34), &border as *const _ as _, 4);
    }
}

/// Windows' "Animation effects" is off (Settings › Accessibility › Visual effects).
pub fn reduced_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut on = windows::core::BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut on as *mut _ as _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && !on.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stage_draws_at_most_120_frames_a_second() {
        // Asked every 4 ms, as on a 240 Hz display, it draws every other time.
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let drawn = (0..250).filter(|&k| !too_soon(at(k * 4))).count();
        assert_eq!(drawn, 125);
        // On a slower display, every time.
        assert!((1..60).all(|k| !too_soon(at(1000 + k * 16))));
    }

    #[test]
    fn a_shrunken_or_lost_window_comes_back_whole() {
        let work = windows::Win32::Foundation::RECT {
            left: 2560,
            top: 0,
            right: 4480,
            bottom: 1032,
        };
        // As older versions saved it: smaller each time it moved between scales.
        assert_eq!(
            fitted((3446, 351, 162, 161), (900, 600), work),
            (900, 600, 3446, 351)
        );
        assert_eq!(
            fitted((9000, -50, 1280, 800), (900, 600), work),
            (1280, 800, 3200, 0)
        );
        // A screen with less room than that.
        let small = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 500,
        };
        assert_eq!(
            fitted((10, 10, 1280, 800), (900, 600), small),
            (800, 500, 0, 0)
        );
    }
}
