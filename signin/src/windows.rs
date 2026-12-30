//! The sign-in window on Windows: WebView2.

use crate::{Cookies, Error, Mode};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    GetCookiesCompletedHandler, NavigationCompletedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, Interface, PWSTR, w};

const SIGN_IN_URL: &str = "https://accounts.google.com/ServiceLogin?service=youtube&passive=true\
    &continue=https%3A%2F%2Fwww.youtube.com%2Fsignin%3Faction_handle_signin%3Dtrue%26app%3Ddesktop\
    %26next%3Dhttps%253A%252F%252Fmusic.youtube.com%252F";
const COOKIE_URL: &str = "https://music.youtube.com";
/// How long `renew` waits for YouTube before giving up.
const RENEW_TIMEOUT_MS: u32 = 30_000;

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        Error::WebView(e.to_string())
    }
}

impl From<webview2_com::Error> for Error {
    fn from(e: webview2_com::Error) -> Self {
        Error::WebView(format!("{e:?}"))
    }
}

thread_local! {
    /// The controller of this thread's sign-in window, for resizing.
    static CONTROLLER: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
}

pub(crate) fn run(profile_dir: &std::path::Path, mode: Mode) -> Result<Cookies, Error> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let hwnd = create_window(mode == Mode::SignIn)?;
    if mode == Mode::Renew {
        // WM_TIMER closes the window: given up.
        unsafe { SetTimer(Some(hwnd), 1, RENEW_TIMEOUT_MS, None) };
    }
    let result = Rc::new(RefCell::new(None::<Result<Cookies, Error>>));

    let environment = {
        let (tx, rx) = mpsc::channel();
        let folder = HSTRING::from(profile_dir.as_os_str());
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                CreateCoreWebView2EnvironmentWithOptions(None, &folder, None, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, env| {
                hr?;
                tx.send(env.ok_or_else(|| windows::core::Error::from(E_POINTER)))
                    .ok();
                Ok(())
            }),
        )?;
        rx.recv()
            .map_err(|_| Error::WebView("no environment".into()))??
    };

    let controller = {
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                environment
                    .CreateCoreWebView2Controller(hwnd, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, c| {
                hr?;
                tx.send(c.ok_or_else(|| windows::core::Error::from(E_POINTER)))
                    .ok();
                Ok(())
            }),
        )?;
        rx.recv()
            .map_err(|_| Error::WebView("no controller".into()))??
    };

    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(hwnd, &mut rect);
        controller.SetBounds(rect)?;
        controller.SetIsVisible(true)?;
        CONTROLLER.with(|c| *c.borrow_mut() = Some(controller.clone()));

        let webview = controller.CoreWebView2()?;
        let settings = webview.Settings()?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        let cookies: ICoreWebView2CookieManager =
            webview.cast::<ICoreWebView2_2>()?.CookieManager()?;

        // After each page load: once on YouTube with a session, take the cookies. A Google
        // interstitial (security checkup, recovery info) can drop the sign-in token on its way
        // back, leaving www.youtube.com showing "There was an issue signing you in"; Google is
        // signed in by then, so starting over passes straight through. Renewing, the page it
        // lands on decides: anywhere but YouTube is Google asking to sign in again.
        let found = result.clone();
        let retries = Rc::new(std::cell::Cell::new(0u32));
        let mut token = 0i64;
        webview.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                let Some(sender) = sender else { return Ok(()) };
                let mut uri = PWSTR::null();
                sender.Source(&mut uri)?;
                let uri = take_pwstr(uri);
                if mode == Mode::Renew {
                    let (mut ok, mut status) = (BOOL(1), COREWEBVIEW2_WEB_ERROR_STATUS::default());
                    if let Some(args) = &args {
                        args.IsSuccess(&mut ok)?;
                        args.WebErrorStatus(&mut status)?;
                    }
                    let failed = if ok.as_bool() {
                        (!is_youtube(&uri)).then_some(Error::SignedOut)
                    } else if status == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                        // Replaced by another navigation (a redirect): that one decides.
                        return Ok(());
                    } else {
                        Some(Error::Unreachable)
                    };
                    if let Some(e) = failed {
                        *found.borrow_mut() = Some(Err(e));
                        let _ = DestroyWindow(hwnd);
                        return Ok(());
                    }
                } else if !is_youtube(&uri) {
                    return Ok(());
                }
                let on_music = uri.starts_with(COOKIE_URL);
                let (found, retries) = (found.clone(), retries.clone());
                cookies.GetCookies(
                    &HSTRING::from(COOKIE_URL),
                    &GetCookiesCompletedHandler::create(Box::new(move |hr, list| {
                        hr?;
                        let Some(list) = list else { return Ok(()) };
                        let all = read_cookies(&list)?;
                        if all
                            .iter()
                            .any(|(k, _)| k == "SAPISID" || k == "__Secure-3PAPISID")
                        {
                            *found.borrow_mut() = Some(Ok(all));
                            let _ = DestroyWindow(hwnd);
                        } else if mode == Mode::Renew {
                            *found.borrow_mut() = Some(Err(Error::SignedOut));
                            let _ = DestroyWindow(hwnd);
                        } else if !on_music && retries.get() < 2 {
                            retries.set(retries.get() + 1);
                            sender.Navigate(&HSTRING::from(SIGN_IN_URL))?;
                        }
                        Ok(())
                    })),
                )
            })),
            &mut token,
        )?;
        webview.Navigate(&HSTRING::from(match mode {
            Mode::SignIn => SIGN_IN_URL,
            Mode::Renew => "https://music.youtube.com/",
        }))?;

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        CONTROLLER.with(|c| c.borrow_mut().take());
        let _ = controller.Close();
    }
    // Closed with no answer: by the user, or renewing timed out.
    result.borrow_mut().take().unwrap_or(Err(match mode {
        Mode::SignIn => Error::Cancelled,
        Mode::Renew => Error::Unreachable,
    }))
}

/// Whether `uri` is an https page on youtube.com or one of its subdomains.
fn is_youtube(uri: &str) -> bool {
    let Some(rest) = uri.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host == "youtube.com" || host.ends_with(".youtube.com")
}

unsafe fn read_cookies(list: &ICoreWebView2CookieList) -> windows::core::Result<Cookies> {
    let mut n = 0u32;
    unsafe {
        list.Count(&mut n)?;
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            let c = list.GetValueAtIndex(i)?;
            let (mut name, mut value) = (PWSTR::null(), PWSTR::null());
            c.Name(&mut name)?;
            c.Value(&mut value)?;
            out.push((take_pwstr(name), take_pwstr(value)));
        }
        Ok(out)
    }
}

/// The sign-in window, shown when `visible`; renewing it's never shown.
fn create_window(visible: bool) -> Result<HWND, Error> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("MusicAppSignIn");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc); // fails harmlessly when already registered
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Sign in to YouTube Music"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // 500×720 logical pixels, centred on the screen.
        let scale = GetDpiForWindow(hwnd).max(96) as i32;
        let (w, h) = (500 * scale / 96, 720 * scale / 96);
        if !visible {
            let _ = SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            return Ok(hwnd);
        }
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        // Briefly topmost, so it shows above other windows even when started from a console
        // that doesn't own the foreground.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            (sw - w) / 2,
            (sh - h) / 2,
            w,
            h,
            SWP_SHOWWINDOW,
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
        let _ = FlashWindow(hwnd, true);
        Ok(hwnd)
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SIZE => {
                CONTROLLER.with(|c| {
                    if let Some(c) = c.borrow().as_ref() {
                        let mut rect = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rect);
                        let _ = c.SetBounds(rect);
                    }
                });
                LRESULT(0)
            }
            WM_TIMER => {
                // Renewing took too long.
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
