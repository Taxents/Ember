//! WKWebView for Ember's pages on a Mac: the YouTube sign-in, the solver and the services' own
//! players. A [`View`] can be used from any thread; what it does happens on the main one, the only
//! one WebKit works on, so that one must be running its event loop.
//!
//! A page of Ember's own talks by `window.ember`: `postMessage(text)` and
//! `addEventListener('message', f)`, as `window.chrome.webview` does on Windows.

#![cfg(target_os = "macos")]

mod store;
mod view;

pub use store::forget;
pub use view::{Cookies, Event, Handle, Options, View};

/// Runs `f` on the main thread, soon.
pub fn on_main(f: impl FnOnce(objc2::MainThreadMarker) + Send + 'static) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        let mtm = objc2::MainThreadMarker::new().expect("the main queue runs on the main thread");
        // AppKit empties its own pool only as events come: until one did, a closed browser would
        // live on.
        objc2::rc::autoreleasepool(|_| f(mtm))
    });
}

/// A page written for Windows' browser, for this one.
pub fn page(html: &str) -> String {
    html.replace("window.chrome.webview", "window.ember")
        .replace("chrome.webview", "window.ember")
}

/// Runs `work` on a thread of its own beside a bare event loop, then ends the program: for trying
/// browsers out without the rest of Ember. Call it on the main thread.
pub fn try_out(work: impl FnOnce() + Send + 'static) -> ! {
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    let mtm = objc2::MainThreadMarker::new().expect("the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    std::thread::spawn(move || {
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_ok();
        std::process::exit(if ok { 0 } else { 1 });
    });
    app.run();
    std::process::exit(0)
}
