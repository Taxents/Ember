//! One browser and its window.

use crate::{on_main, store};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSError, NSHTTPCookie, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSSize, NSString, NSURL, NSURLRequest,
};
use objc2_web_kit::{
    WKAudiovisualMediaTypes, WKInactiveSchedulingPolicy, WKNavigation, WKNavigationAction,
    WKNavigationDelegate, WKScriptMessage, WKScriptMessageHandler, WKUIDelegate, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration, WKWindowFeatures,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

pub type Cookies = Vec<(String, String)>;

/// Safari's own words after WebKit's: without them pages take this for a browser they don't know.
const SAFARI: &str = "Version/26.0 Safari/605.1.15";

/// What a page of Ember's own talks by.
const HOST: &str = "(() => {
  const heard = [], out = webkit.messageHandlers.ember;
  Object.defineProperty(window, 'ember', { value: {
    postMessage: (s) => out.postMessage(String(s)),
    addEventListener: (what, f) => { if (what === 'message') heard.push(f); },
    say: (data) => { for (const f of heard) f({ data }); },
  } });
})();";

pub struct Options {
    /// The folder of its profile (see [`crate::forget`]).
    pub profile: PathBuf,
    pub title: String,
    /// Of the page, in points.
    pub size: (f64, f64),
    /// Its page is Ember's own and talks to it.
    pub ours: bool,
}

/// What happens in it, told on the main thread.
#[derive(Debug)]
pub enum Event {
    /// Its page said something.
    Said(String),
    /// A page finished loading: its address.
    Loaded(String),
    /// A page didn't load.
    Failed(String),
    /// The page opened a window of its own.
    Popup,
    /// Its window was closed (it's only hidden: [`View::close`] ends it).
    Closed,
    /// Its processes died.
    Crashed,
}

type Heard = Rc<dyn Fn(Handle, Event)>;

struct Browser {
    view: Retained<WKWebView>,
    window: Retained<NSWindow>,
    /// Windows its page opened: sign-ins, mostly.
    popups: Vec<(Retained<WKWebView>, Retained<NSWindow>)>,
    // Its delegates are held weakly by the rest.
    _watcher: Retained<Watcher>,
    heard: Heard,
}

thread_local! {
    static OPEN: RefCell<HashMap<u64, Browser>> = RefCell::default();
}

/// A browser, ended when dropped.
pub struct View(Handle);

impl std::ops::Deref for View {
    type Target = Handle;

    fn deref(&self) -> &Handle {
        &self.0
    }
}

/// What a browser is told by. One that's gone hears nothing.
#[derive(Clone, Copy, Debug)]
pub struct Handle(u64);

impl View {
    /// Opens one, unseen. `heard` is told what happens, on the main thread.
    pub fn new(o: Options, heard: impl Fn(Handle, Event) + Send + 'static) -> View {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let id = LAST.fetch_add(1, Ordering::Relaxed) + 1;
        on_main(move |mtm| {
            let b = make(id, o, Rc::new(heard), mtm);
            OPEN.with_borrow_mut(|all| all.insert(id, b));
        });
        View(Handle(id))
    }
}

impl Handle {
    fn act(&self, f: impl FnOnce(&Browser, MainThreadMarker) + Send + 'static) {
        let id = self.0;
        on_main(move |mtm| {
            // Not held while it acts: WebKit may answer at once.
            let b = OPEN.with_borrow(|all| {
                all.get(&id).map(|b| Browser {
                    view: b.view.clone(),
                    window: b.window.clone(),
                    popups: Vec::new(),
                    _watcher: b._watcher.clone(),
                    heard: b.heard.clone(),
                })
            });
            if let Some(b) = b {
                f(&b, mtm);
            }
        });
    }

    /// Shows `html` as the page at `address`; nothing is asked of that address.
    pub fn show_page(&self, address: &str, html: String) {
        let address = address.to_string();
        self.act(move |b, _| {
            let Some(r) = request(&address) else { return };
            // SAFETY: valid objects, on the main thread.
            unsafe {
                b.view
                    .loadSimulatedRequest_responseHTMLString(&r, &NSString::from_str(&html));
            }
        });
    }

    pub fn navigate(&self, address: &str) {
        let address = address.to_string();
        self.act(move |b, _| {
            if let Some(r) = request(&address) {
                // SAFETY: as above.
                unsafe { b.view.loadRequest(&r) };
            }
        });
    }

    /// Tells the page something: `json` is what its listeners get as `data`.
    pub fn post(&self, json: &str) {
        self.run(format!("window.ember.say({json})"));
    }

    pub fn run(&self, js: String) {
        self.act(move |b, _| {
            let done = RcBlock::new(move |_: *mut AnyObject, e: *mut NSError| {
                // SAFETY: WebKit's own error, or null.
                if let Some(e) = unsafe { e.as_ref() } {
                    // 5: what it answered can't be handed over; nobody asked for it.
                    if e.code() != 5 {
                        log::warn!("browser: {}", e.localizedDescription());
                    }
                }
            });
            // SAFETY: as above.
            unsafe {
                b.view
                    .evaluateJavaScript_completionHandler(&NSString::from_str(&js), Some(&done));
            }
        });
    }

    /// Its window, in front of the rest or out of sight.
    pub fn show(&self, on: bool) {
        self.act(move |b, mtm| {
            if on {
                b.window.center();
                b.window.makeKeyAndOrderFront(None);
                #[allow(deprecated)] // The newer one only asks, and may be refused.
                NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
            } else {
                b.window.orderOut(None);
            }
        });
    }

    /// Nothing of its page runs while it rests.
    pub fn rest(&self, on: bool) {
        self.act(move |b, _| {
            // SAFETY: as above.
            unsafe {
                b.view
                    .configuration()
                    .preferences()
                    .setInactiveSchedulingPolicy(match on {
                        true => WKInactiveSchedulingPolicy::Suspend,
                        false => WKInactiveSchedulingPolicy::None,
                    });
            }
            // It goes by whether the view is in a window.
            b.window.setContentView(match on {
                true => None,
                false => Some(&b.view),
            });
        });
    }

    /// The cookies it would send to `host`.
    pub fn cookies(&self, host: &str, got: impl Fn(Cookies) + Send + 'static) {
        let host = host.to_string();
        self.act(move |b, _| {
            let done = RcBlock::new(move |all: std::ptr::NonNull<NSArray<NSHTTPCookie>>| {
                // SAFETY: WebKit's own list.
                let all = unsafe { all.as_ref() };
                got(all
                    .iter()
                    .filter(|c| {
                        belongs(&c.domain().to_string(), &host) && c.path().to_string() == "/"
                    })
                    .map(|c| (c.name().to_string(), c.value().to_string()))
                    .collect());
            });
            // SAFETY: as above.
            unsafe {
                b.view
                    .configuration()
                    .websiteDataStore()
                    .httpCookieStore()
                    .getAllCookies(&done);
            }
        });
    }

    /// Ends it, with every window its page opened.
    pub fn close(&self) {
        let id = self.0;
        on_main(move |_| {
            let Some(b) = OPEN.with_borrow_mut(|all| all.remove(&id)) else {
                return;
            };
            // SAFETY: as above.
            unsafe {
                b.view.stopLoading();
                b.view
                    .configuration()
                    .userContentController()
                    .removeAllScriptMessageHandlers();
            }
            for (_, w) in &b.popups {
                w.setDelegate(None);
                w.close();
            }
            b.window.setDelegate(None);
            b.window.close();
        });
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Whether a cookie of `domain` goes to `host`.
fn belongs(domain: &str, host: &str) -> bool {
    match domain.strip_prefix('.') {
        Some(d) => host == d || host.ends_with(domain),
        None => host == domain,
    }
}

fn request(address: &str) -> Option<Retained<NSURLRequest>> {
    let url = NSURL::URLWithString(&NSString::from_str(address))?;
    Some(NSURLRequest::requestWithURL(&url))
}

fn window(
    title: &str,
    (w, h): (f64, f64),
    view: &WKWebView,
    watcher: &Watcher,
    mtm: MainThreadMarker,
) -> Retained<NSWindow> {
    // SAFETY: made and kept on the main thread; released by us alone.
    unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window.setTitle(&NSString::from_str(title));
        window.setContentView(Some(view));
        window.setDelegate(Some(ProtocolObject::from_ref(watcher)));
        window
    }
}

fn make(id: u64, o: Options, heard: Heard, mtm: MainThreadMarker) -> Browser {
    let watcher = Watcher::new(id, mtm);
    // SAFETY: valid objects, on the main thread.
    unsafe {
        let cfg = WKWebViewConfiguration::new(mtm);
        cfg.setWebsiteDataStore(&store::open(&o.profile, mtm));
        cfg.setApplicationNameForUserAgent(Some(&NSString::from_str(SAFARI)));
        // Songs start by themselves.
        cfg.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::None);
        let p = cfg.preferences();
        p.setJavaScriptCanOpenWindowsAutomatically(true);
        // Unseen isn't idle.
        p.setInactiveSchedulingPolicy(WKInactiveSchedulingPolicy::None);
        // Nor may its timers slow down to one a second, as they do in a page out of sight: songs
        // start by them. There's no public word for it, so it's asked for only where it's known.
        for s in [
            sel!(_setHiddenPageDOMTimerThrottlingEnabled:),
            sel!(_setHiddenPageDOMTimerThrottlingAutoIncreases:),
        ] {
            if p.respondsToSelector(s) {
                let set: unsafe extern "C-unwind" fn(*const AnyObject, Sel, Bool) =
                    std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
                set(Retained::as_ptr(&p).cast(), s, Bool::NO);
            }
        }
        if o.ours {
            let c = cfg.userContentController();
            c.addScriptMessageHandler_name(
                ProtocolObject::from_ref(&*watcher),
                &NSString::from_str("ember"),
            );
            c.addUserScript(
                &WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                    WKUserScript::alloc(mtm),
                    &NSString::from_str(HOST),
                    WKUserScriptInjectionTime::AtDocumentStart,
                    true,
                ),
            );
        }
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(o.size.0, o.size.1));
        let view = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &cfg);
        view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*watcher)));
        view.setUIDelegate(Some(ProtocolObject::from_ref(&*watcher)));
        Browser {
            window: window(&o.title, o.size, &view, &watcher, mtm),
            view,
            popups: Vec::new(),
            _watcher: watcher,
            heard,
        }
    }
}

fn tell(id: u64, e: Event) {
    let heard = OPEN.with_borrow(|all| all.get(&id).map(|b| b.heard.clone()));
    if let Some(f) = heard {
        f(Handle(id), e);
    }
}

/// Whether `view` is the browser's own, not a window its page opened.
fn is_main(id: u64, view: &WKWebView) -> bool {
    OPEN.with_borrow(|all| all.get(&id).is_some_and(|b| std::ptr::eq(&*b.view, view)))
}

fn address(view: &WKWebView) -> String {
    // SAFETY: on the main thread.
    unsafe { view.URL() }
        .and_then(|u| u.absoluteString())
        .map(|s| s.to_string())
        .unwrap_or_default()
}

/// Which browser it watches.
struct Whose(u64);

define_class!(
    // SAFETY: NSObject asks nothing of its subclasses, and there's no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "EmberBrowserWatcher"]
    #[ivars = Whose]
    struct Watcher;

    unsafe impl NSObjectProtocol for Watcher {}

    unsafe impl WKScriptMessageHandler for Watcher {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn said(&self, _: &AnyObject, m: &WKScriptMessage) {
            let id = self.ivars().0;
            // SAFETY: on the main thread.
            let (ours, text) = unsafe {
                // Only the page itself talks, not something in it or something it opened.
                let ours =
                    m.frameInfo().isMainFrame() && m.webView().is_some_and(|v| is_main(id, &v));
                (ours, m.body().downcast::<NSString>())
            };
            if let (true, Ok(s)) = (ours, text) {
                tell(id, Event::Said(s.to_string()));
            }
        }
    }

    unsafe impl WKNavigationDelegate for Watcher {
        #[unsafe(method(webView:didFinishNavigation:))]
        fn loaded(&self, view: &WKWebView, _: Option<&WKNavigation>) {
            let id = self.ivars().0;
            if is_main(id, view) {
                tell(id, Event::Loaded(address(view)));
            }
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn never_came(&self, view: &WKWebView, _: Option<&WKNavigation>, e: &NSError) {
            self.failed(view, e);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn broke(&self, view: &WKWebView, _: Option<&WKNavigation>, e: &NSError) {
            self.failed(view, e);
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn crashed(&self, view: &WKWebView) {
            let id = self.ivars().0;
            if is_main(id, view) {
                tell(id, Event::Crashed);
            }
        }
    }

    unsafe impl WKUIDelegate for Watcher {
        // Left to open: it's a service's sign-in, and it answers to the page that opened it.
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn popup(
            &self,
            _: &WKWebView,
            cfg: &WKWebViewConfiguration,
            _: &WKNavigationAction,
            f: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            let id = self.ivars().0;
            let mtm = self.mtm();
            // SAFETY: WebKit's own configuration, as it must be, on the main thread.
            let (view, w) = unsafe {
                let size = |n: Option<Retained<objc2_foundation::NSNumber>>, or: f64| {
                    n.map_or(or, |n| n.as_f64()).clamp(320.0, 1200.0)
                };
                let size = (size(f.width(), 520.0), size(f.height(), 720.0));
                let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.0, size.1));
                let view =
                    WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, cfg);
                view.setUIDelegate(Some(ProtocolObject::from_ref(self)));
                view.setNavigationDelegate(Some(ProtocolObject::from_ref(self)));
                let w = window("Sign in", size, &view, self, mtm);
                (view, w)
            };
            w.center();
            w.makeKeyAndOrderFront(None);
            OPEN.with_borrow_mut(|all| {
                if let Some(b) = all.get_mut(&id) {
                    b.popups.push((view.clone(), w));
                }
            });
            tell(id, Event::Popup);
            Some(view)
        }

        #[unsafe(method(webViewDidClose:))]
        fn closed_itself(&self, view: &WKWebView) {
            let w = OPEN.with_borrow_mut(|all| {
                let b = all.get_mut(&self.ivars().0)?;
                let i = b
                    .popups
                    .iter()
                    .position(|(v, _)| std::ptr::eq(&**v, view))?;
                Some(b.popups.remove(i))
            });
            if let Some((_, w)) = w {
                w.setDelegate(None);
                w.close();
            }
        }
    }

    unsafe impl NSWindowDelegate for Watcher {
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, w: &NSWindow) -> bool {
            let id = self.ivars().0;
            let main =
                OPEN.with_borrow(|all| all.get(&id).is_some_and(|b| std::ptr::eq(&*b.window, w)));
            if main {
                w.orderOut(None);
                tell(id, Event::Closed);
            }
            !main
        }

        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, n: &NSNotification) {
            // A popup closed by hand: its page hears that it's gone once the view is.
            let gone = OPEN.with_borrow_mut(|all| {
                let b = all.get_mut(&self.ivars().0)?;
                let w = n.object()?;
                let i = b.popups.iter().position(|(_, p)| {
                    std::ptr::eq(
                        Retained::as_ptr(p).cast::<AnyObject>(),
                        Retained::as_ptr(&w),
                    )
                })?;
                Some(b.popups.remove(i))
            });
            // Not while WebKit or the window is still in the middle of it.
            if let Some(gone) = gone {
                let gone = std::cell::Cell::new(Some(gone));
                let later = RcBlock::new(move || drop(gone.take()));
                // SAFETY: made, run and dropped on the main thread.
                unsafe {
                    objc2_foundation::NSOperationQueue::mainQueue().addOperationWithBlock(&later)
                };
            }
        }
    }
);

impl Watcher {
    fn new(id: u64, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Whose(id));
        // SAFETY: NSObject's own init.
        unsafe { msg_send![super(this), init] }
    }

    fn failed(&self, view: &WKWebView, e: &NSError) {
        let id = self.ivars().0;
        // -999: replaced by another navigation (a redirect), which decides. 102: became a
        // download, or was turned down here.
        if is_main(id, view) && !matches!(e.code(), -999 | 102) {
            tell(id, Event::Failed(e.localizedDescription().to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::belongs;

    #[test]
    fn cookies_go_where_they_belong() {
        assert!(belongs(".youtube.com", "music.youtube.com"));
        assert!(belongs(".youtube.com", "youtube.com"));
        assert!(belongs("music.youtube.com", "music.youtube.com"));
        assert!(!belongs("youtube.com", "music.youtube.com"));
        assert!(!belongs(".youtube.com", "notyoutube.com"));
        assert!(!belongs(".google.com", "music.youtube.com"));
    }
}
