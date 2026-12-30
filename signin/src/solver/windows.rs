//! The solver's browser on Windows: WebView2, unseen, on a thread of its own.

#[path = "js.rs"]
mod js;

use super::Job;
use js::{EJS_CORE_JS, EJS_LIB_JS, HARNESS_JS, WORKER_HARNESS_JS};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    ExecuteScriptCompletedHandler, NavigationCompletedEventHandler, TrySuspendCompletedHandler,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler, take_pwstr,
};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PWSTR, w};

const SOLVER_ORIGIN_URL: &str = "https://www.youtube.com/__ember_solver__";
const WM_SOLVER_WAKE: u32 = WM_APP + 1;
const WM_SOLVER_QUIT: u32 = WM_APP + 2;
/// With nothing asked of it this long, the browser is suspended: it keeps what it has loaded but
/// gives its memory back (it's needed for a moment per song, and holds 100 MB otherwise).
const REST_AFTER_MS: u32 = 15_000;
const REST_TIMER: usize = 1;

struct ThreadState {
    hwnd: HWND,
    webview: Option<ICoreWebView2>,
    controller: Option<ICoreWebView2Controller>,
    /// Suspended until the next job (see [`REST_AFTER_MS`]).
    resting: bool,
    rx: mpsc::Receiver<Job>,
    pending: HashMap<u64, mpsc::Sender<Result<Value, String>>>,
    queued: Vec<Job>,
    ready: bool,
}

thread_local! {
    static STATE: RefCell<Option<ThreadState>> = const { RefCell::new(None) };
}

/// Has it look at the jobs sent.
pub fn wake(hwnd: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            WM_SOLVER_WAKE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// Ends it.
pub fn quit(hwnd: isize) {
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            WM_SOLVER_QUIT,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

pub fn run(
    profile_dir: PathBuf,
    job_rx: mpsc::Receiver<Job>,
    ready_tx: mpsc::Sender<Result<isize, String>>,
) {
    if let Err(e) = run_thread_inner(profile_dir, job_rx, &ready_tx) {
        let _ = ready_tx.send(Err(e));
    }
}

fn run_thread_inner(
    profile_dir: PathBuf,
    job_rx: mpsc::Receiver<Job>,
    ready_tx: &mpsc::Sender<Result<isize, String>>,
) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let hwnd = create_hidden_window()?;
    STATE.with(|s| {
        *s.borrow_mut() = Some(ThreadState {
            hwnd,
            webview: None,
            controller: None,
            resting: false,
            rx: job_rx,
            pending: HashMap::new(),
            queued: Vec::new(),
            ready: false,
        });
    });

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
        )
        .map_err(|e| format!("webview2 env: {e:?}"))?;
        rx.recv()
            .map_err(|_| "webview2 env channel closed".to_string())?
            .map_err(|e| format!("webview2 env: {e}"))?
    };

    let controller = {
        let (tx, rx) = mpsc::channel();
        let env = environment.clone();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |handler| unsafe {
                env.CreateCoreWebView2Controller(hwnd, &handler)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, c| {
                hr?;
                tx.send(c.ok_or_else(|| windows::core::Error::from(E_POINTER)))
                    .ok();
                Ok(())
            }),
        )
        .map_err(|e| format!("webview2 controller: {e:?}"))?;
        rx.recv()
            .map_err(|_| "webview2 controller channel closed".to_string())?
            .map_err(|e| format!("webview2 controller: {e}"))?
    };

    unsafe {
        let _ = controller.SetBounds(RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        });
        // Keep the controller "visible" on the unshown window so Chromium doesn't suspend JS execution.
        let _ = controller.SetIsVisible(true);
        let webview = controller
            .CoreWebView2()
            .map_err(|e| format!("webview2 core: {e}"))?;
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetAreDevToolsEnabled(false);
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsWebMessageEnabled(true);
        }

        let mut msg_token = 0i64;
        webview
            .add_WebMessageReceived(
                &WebMessageReceivedEventHandler::create(Box::new(move |_sender, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut raw = PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut raw).is_err() {
                        return Ok(());
                    }
                    let text = take_pwstr(raw);
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        let id = v["id"].as_u64().unwrap_or(0);
                        if id == 0 {
                            let init_err = if v["ok"].as_bool() == Some(true) {
                                None
                            } else {
                                Some(
                                    v["error"]
                                        .as_str()
                                        .unwrap_or("solver bootstrap failed")
                                        .to_string(),
                                )
                            };
                            STATE.with(|s| {
                                if let Some(st) = s.borrow_mut().as_mut() {
                                    if let Some(err) = init_err {
                                        for job in st.queued.drain(..) {
                                            let _ = job.reply.send(Err(err.clone()));
                                        }
                                    } else {
                                        st.ready = true;
                                        flush_queued(st);
                                    }
                                }
                            });
                        } else {
                            let res = if v["ok"].as_bool() == Some(true) {
                                Ok(v["value"].clone())
                            } else {
                                Err(v["error"].as_str().unwrap_or("solver JS error").to_string())
                            };
                            STATE.with(|s| {
                                if let Some(st) = s.borrow_mut().as_mut()
                                    && let Some(tx) = st.pending.remove(&id)
                                {
                                    let _ = tx.send(res);
                                    st.rest_later();
                                }
                            });
                        }
                    }
                    Ok(())
                })),
                &mut msg_token,
            )
            .map_err(|e| format!("webview2 message handler: {e}"))?;

        // Serve an empty CSP-free HTML document at https://www.youtube.com/__ember_solver__
        // so we get the real YouTube origin with zero network latency, no consent redirect,
        // and no CSP blocking eval/new Function.
        webview
            .AddWebResourceRequestedFilter(
                &HSTRING::from(SOLVER_ORIGIN_URL),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            )
            .map_err(|e| format!("webview2 filter: {e}"))?;
        let env_for_res = environment.clone();
        let mut res_token = 0i64;
        webview
            .add_WebResourceRequested(
                &WebResourceRequestedEventHandler::create(Box::new(move |_sender, args| {
                    if let Some(args) = args
                        && let Ok(resp) = env_for_res.CreateWebResourceResponse(
                            None,
                            200,
                            w!("OK"),
                            w!("Content-Type: text/html; charset=utf-8"),
                        )
                    {
                        let _ = args.SetResponse(&resp);
                    }
                    Ok(())
                })),
                &mut res_token,
            )
            .map_err(|e| format!("webview2 resource handler: {e}"))?;

        let worker_src = format!(
            "{EJS_LIB_JS}\nvar require = function(n) {{ return (lib.lib || lib.default || lib)[n]; }};\n{EJS_CORE_JS}\n{WORKER_HARNESS_JS}"
        );
        let worker_src_json = serde_json::to_string(&worker_src).expect("json");
        let bootstrap = format!(
            "try {{\nwindow.__emberWorkerSrc = {worker_src_json};\n{HARNESS_JS}\n}} catch (e) {{ window.chrome.webview.postMessage(JSON.stringify({{ id: 0, ok: false, error: 'bootstrap: ' + (e && e.stack ? e.stack : String(e)) }})); }}"
        );
        let injected = Rc::new(std::cell::Cell::new(false));
        let mut nav_token = 0i64;
        webview
            .add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |sender, _args| {
                    if injected.get() {
                        return Ok(());
                    }
                    let Some(sender) = sender else { return Ok(()) };
                    injected.set(true);
                    let script = HSTRING::from(bootstrap.as_str());
                    let _ = sender.ExecuteScript(
                        &script,
                        &ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(()))),
                    );
                    Ok(())
                })),
                &mut nav_token,
            )
            .map_err(|e| format!("webview2 nav handler: {e}"))?;

        STATE.with(|s| {
            if let Some(st) = s.borrow_mut().as_mut() {
                st.webview = Some(webview.clone());
                st.controller = Some(controller.clone());
            }
        });
        webview
            .Navigate(&HSTRING::from(SOLVER_ORIGIN_URL))
            .map_err(|e| format!("webview2 navigate: {e}"))?;

        let _ = ready_tx.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        STATE.with(|s| {
            s.borrow_mut().take();
        });
        let _ = controller.Close();
    }
    Ok(())
}

impl ThreadState {
    /// Suspends the browser once it has been idle a while (starting the wait again).
    fn rest_later(&self) {
        unsafe {
            SetTimer(Some(self.hwnd), REST_TIMER, REST_AFTER_MS, None);
        }
    }

    fn rest(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), REST_TIMER);
        }
        if self.resting || !self.pending.is_empty() || !self.queued.is_empty() {
            return;
        }
        let (Some(c), Some(w)) = (&self.controller, &self.webview) else {
            return;
        };
        // Only a hidden browser can be suspended.
        let Ok(w) = w.cast::<ICoreWebView2_3>() else {
            return;
        };
        self.resting = true;
        unsafe {
            let _ = c.SetIsVisible(false);
            let _ = w.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(()))));
        }
    }

    fn wake(&mut self) {
        if !std::mem::take(&mut self.resting) {
            return;
        }
        unsafe {
            if let Some(w) = &self.webview
                && let Ok(w) = w.cast::<ICoreWebView2_3>()
            {
                let _ = w.Resume();
            }
            if let Some(c) = &self.controller {
                let _ = c.SetIsVisible(true);
            }
        }
    }
}

fn flush_queued(st: &mut ThreadState) {
    if !st.queued.is_empty() {
        st.wake();
    }
    let Some(wv) = st.webview.as_ref() else {
        return;
    };
    if !st.ready {
        return;
    }
    for job in st.queued.drain(..) {
        st.pending.insert(job.id, job.reply);
        let msg = HSTRING::from(job.payload.as_str());
        if let Err(e) = unsafe { wv.PostWebMessageAsJson(&msg) }
            && let Some(tx) = st.pending.remove(&job.id)
        {
            let _ = tx.send(Err(format!("PostWebMessageAsJson: {e}")));
        }
    }
}

fn create_hidden_window() -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = w!("EmberSolver");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(solver_wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Ember Solver"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            100,
            100,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("create solver window: {e}"))
    }
}

extern "system" fn solver_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SOLVER_WAKE => {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        while let Ok(job) = st.rx.try_recv() {
                            st.queued.push(job);
                        }
                        flush_queued(st);
                    }
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == REST_TIMER => {
                STATE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.rest();
                    }
                });
                LRESULT(0)
            }
            WM_SOLVER_QUIT => {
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
