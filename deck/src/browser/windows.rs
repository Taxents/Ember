//! The browser on Windows: WebView2, in a window of its own on a thread of its own.

use crate::{Do, IDLE, Inner, curve, meter, timed, with_op};
use serde_json::Value;
use std::cell::RefCell;
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NewWindowRequestedEventHandler,
    ProcessFailedEventHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
    take_pwstr,
};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PWSTR, w};

/// Sound comes from the browser's main process, not a helper of its: Discord and OBS share what a
/// window's program plays, and Windows counts what it started itself but nothing further down.
const ARGS: &str = "--autoplay-policy=no-user-gesture-required --disable-gpu \
     --disable-gpu-compositing --disable-sync --no-first-run --disable-extensions \
     --disable-features=AudioServiceOutOfProcess,msSmartScreenProtection,Translate,msEdgeTranslate,MediaRouter,\
     msShoppingTrigger,msEdgeShoppingUI,AutofillServerCommunication";
/// The sign-in page should have opened by now: show the button instead.
const POPUP: u32 = 4000;

const WM_WAKE: u32 = WM_APP + 1;
const IDLE_TIMER: usize = 1;
const POPUP_TIMER: usize = 2;

/// This thread's browser.
struct Window {
    rx: mpsc::Receiver<Do>,
    view: Option<ICoreWebView2>,
    controller: Option<ICoreWebView2Controller>,
    /// The sign-in page opened by itself.
    popup: bool,
    /// Its processes died under it.
    crashed: bool,
    n: u64,
    meter: Option<meter::Running>,
    inner: Arc<Inner>,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
}

/// Deletes what a browser kept; `false` while it still holds on to it.
pub fn delete(folder: &std::path::Path) -> bool {
    std::fs::remove_dir_all(folder).is_ok() || !folder.exists()
}

/// Has the browser behind `hwnd` look at what it was told.
pub fn wake(hwnd: isize) {
    // SAFETY: a stale window handle only makes this fail.
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as _)), WM_WAKE, WPARAM(0), LPARAM(0));
    }
}

/// Runs a browser until it's told to quit.
pub fn run(
    inner: &Arc<Inner>,
    n: u64,
    login: Value,
    rx: mpsc::Receiver<Do>,
    hwnd_out: &OnceLock<isize>,
) -> std::result::Result<(), String> {
    let text = |e: windows::core::Error| e.to_string();
    // SAFETY: plain COM and window calls on this thread, which owns them all.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hwnd = window(inner.kind.name).map_err(text)?;
        WINDOW.set(Some(Window {
            rx,
            view: None,
            controller: None,
            popup: false,
            crashed: false,
            n,
            meter: None,
            inner: inner.clone(),
        }));
        let made = make(hwnd, inner, n, login);
        if made.is_ok() {
            let _ = hwnd_out.set(hwnd.0 as isize);
            // What was asked meanwhile.
            let _ = PostMessageW(Some(hwnd), WM_WAKE, WPARAM(0), LPARAM(0));
            let mut m = MSG::default();
            while GetMessageW(&mut m, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        } else {
            let _ = DestroyWindow(hwnd);
        }
        let w = WINDOW.take();
        let crashed = w.as_ref().is_some_and(|w| w.crashed);
        if let Some(c) = w.and_then(|w| w.controller) {
            let _ = c.Close();
        }
        made.map_err(text)?;
        if crashed {
            let _ = DestroyWindow(hwnd);
            return Err("its browser stopped".into());
        }
        Ok(())
    }
}

unsafe fn window(title: &str) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("EmberPlayer");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            &HSTRING::from(title),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            480,
            320,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

unsafe fn make(hwnd: HWND, inner: &Arc<Inner>, n: u64, login: Value) -> windows::core::Result<()> {
    unsafe {
        let options = CoreWebView2EnvironmentOptions::default();
        options.set_additional_browser_arguments(ARGS.into());
        let options: ICoreWebView2EnvironmentOptions = options.into();
        let folder = HSTRING::from(inner.folder.as_os_str());
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |h| {
                CreateCoreWebView2EnvironmentWithOptions(None, &folder, &options, &h)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, env| {
                hr?;
                let _ = tx.send(env);
                Ok(())
            }),
        )
        .map_err(com)?;
        let env = rx.recv().ok().flatten().ok_or_else(none)?;

        let (tx, rx) = mpsc::channel();
        let e = env.clone();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |h| {
                e.CreateCoreWebView2Controller(hwnd, &h)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, c| {
                hr?;
                let _ = tx.send(c);
                Ok(())
            }),
        )
        .map_err(com)?;
        let controller = rx.recv().ok().flatten().ok_or_else(none)?;
        let mut size = RECT::default();
        GetClientRect(hwnd, &mut size)?;
        controller.SetBounds(size)?;
        // "Visible" to the browser though its window isn't shown: a hidden page gets no sound.
        // The page never changes, so nothing is drawn for it.
        controller.SetIsVisible(true)?;
        let view = controller.CoreWebView2()?;
        let settings = view.Settings()?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        if let Ok(v) = view.cast::<ICoreWebView2_19>() {
            let _ = v.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }

        let mut token = 0;
        let me = inner.clone();
        let mut login = Some(login);
        view.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |view, args| {
                let (Some(view), Some(args)) = (view, args) else {
                    return Ok(());
                };
                let mut raw = PWSTR::null();
                // Only the page itself talks, not something it opened.
                args.Source(&mut raw)?;
                if take_pwstr(raw) != me.kind.address {
                    return Ok(());
                }
                let mut raw = PWSTR::null();
                args.TryGetWebMessageAsString(&mut raw)?;
                let Ok(v) = serde_json::from_str::<Value>(&take_pwstr(raw)) else {
                    return Ok(());
                };
                if v["e"] == "loaded" {
                    if let Some(l) = login.take() {
                        let st = me.st.lock().unwrap();
                        let mut init = with_op(l, "init");
                        init["volume"] = st.volume.into();
                        init["eq"] = curve(&st.eq);
                        drop(st);
                        view.PostWebMessageAsJson(&HSTRING::from(init.to_string()))?;
                    }
                } else {
                    me.hear(n, &v);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NewWindowRequested(
            // Left to open: it's the service's sign-in, and it answers to the page that opened it.
            &NewWindowRequestedEventHandler::create(Box::new(|_, _| {
                WINDOW.with_borrow_mut(|w| {
                    if let Some(w) = w {
                        w.popup = true;
                    }
                });
                Ok(())
            })),
            &mut token,
        )?;
        view.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                if let Some(a) = args {
                    a.ProcessFailedKind(&mut kind)?;
                }
                // The browser starts its helpers again by itself.
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                    || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                {
                    WINDOW.with_borrow_mut(|w| {
                        if let Some(w) = w {
                            w.crashed = true;
                        }
                    });
                    PostQuitMessage(0);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.AddWebResourceRequestedFilter(
            &HSTRING::from(inner.kind.address),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        )?;
        let page = env.clone();
        // What every player needs for Listen Along comes before the page's own.
        let html = inner.kind.page.replacen(
            "<script>",
            &format!("<script>{}</script>\n<script>", timed::PAGE),
            1,
        );
        view.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let body = windows::Win32::UI::Shell::SHCreateMemStream(Some(html.as_bytes()));
                    let r = page.CreateWebResourceResponse(
                        body.as_ref(),
                        200,
                        w!("OK"),
                        w!("Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store"),
                    )?;
                    args.SetResponse(&r)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.Navigate(&HSTRING::from(inner.kind.address))?;
        WINDOW.with_borrow_mut(|w| {
            if let Some(w) = w {
                (w.view, w.controller) = (Some(view), Some(controller));
            }
        });
        Ok(())
    }
}

fn com(e: webview2_com::Error) -> windows::core::Error {
    match e {
        webview2_com::Error::WindowsError(e) => e,
        e => windows::core::Error::new(E_FAIL, format!("{e:?}")),
    }
}

fn none() -> windows::core::Error {
    E_POINTER.into()
}

extern "system" fn on_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: called by Windows for this thread's own window.
    unsafe {
        match msg {
            WM_WAKE => {
                // One at a time, without holding the window: a call may run messages.
                while let Some((what, view)) = WINDOW.with_borrow(|w| {
                    let w = w.as_ref()?;
                    Some((w.rx.try_recv().ok()?, w.view.clone()))
                }) {
                    act(hwnd, what, view);
                }
            }
            WM_TIMER if wp.0 == IDLE_TIMER => {
                log::info!("player: idle, ending it");
                let _ = DestroyWindow(hwnd);
            }
            WM_TIMER if wp.0 == POPUP_TIMER => {
                let _ = KillTimer(Some(hwnd), POPUP_TIMER);
                if !WINDOW.with_borrow(|w| w.as_ref().is_some_and(|w| w.popup)) {
                    act(hwnd, Do::Show(true), None);
                }
            }
            // Closed with the X: only ever seen while signing in.
            WM_CLOSE => {
                if let Some(i) = WINDOW.with_borrow(|w| w.as_ref().map(|w| w.inner.clone()))
                    && let Some(tx) = i.st.lock().unwrap().signing.take()
                {
                    let _ = tx.send(Err(String::new()));
                }
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

unsafe fn act(hwnd: HWND, what: Do, view: Option<ICoreWebView2>) {
    unsafe {
        match what {
            Do::Post(s) => {
                if let Some(v) = view
                    && let Err(e) = v.PostWebMessageAsJson(&HSTRING::from(s))
                {
                    log::warn!("player: {e}");
                }
            }
            Do::Show(true) => {
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(hwnd);
            }
            Do::Show(false) => {
                let _ = KillTimer(Some(hwnd), POPUP_TIMER);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            Do::Expect => {
                SetTimer(Some(hwnd), POPUP_TIMER, POPUP, None);
            }
            Do::Meter(on) => WINDOW.with_borrow_mut(|w| {
                let Some(w) = w else { return };
                w.meter = None;
                let mut pid = 0;
                if on && view.is_some_and(|v| v.BrowserProcessId(&mut pid).is_ok()) {
                    let (inner, n) = (w.inner.clone(), w.n);
                    w.meter = Some(meter::run(pid, move |l| inner.heard(n, l)));
                }
            }),
            Do::Idle(true) => {
                SetTimer(Some(hwnd), IDLE_TIMER, IDLE.as_millis() as u32, None);
            }
            Do::Idle(false) => {
                let _ = KillTimer(Some(hwnd), IDLE_TIMER);
            }
            Do::Quit => {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}
