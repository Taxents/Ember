//! The browser on a Mac: WebKit, in a window that's only seen while signing in.

use crate::{Do, IDLE, Inner, curve, meter, timed, with_op};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use webkit::{Event, Options, View};

/// The sign-in page should have opened by now: show the button instead.
const POPUP: Duration = Duration::from_secs(4);

/// Its thread waits on what it's told, so there's no waking it.
pub fn wake(_: isize) {}

/// Deletes what a browser kept.
pub fn delete(folder: &std::path::Path) -> bool {
    webkit::forget(folder)
}

/// Runs a browser until it's told to quit.
pub fn run(
    inner: &Arc<Inner>,
    n: u64,
    login: Value,
    rx: mpsc::Receiver<Do>,
    _: &OnceLock<isize>,
) -> Result<(), String> {
    let popup = Arc::new(AtomicBool::new(false));
    let crashed = Arc::new(AtomicBool::new(false));
    // For its own end to be told by.
    let told = {
        let st = inner.st.lock().unwrap();
        match st.host.as_ref().filter(|h| h.n == n) {
            Some(h) => h.tx.clone(),
            // Ended before it began.
            None => return Ok(()),
        }
    };
    let told = Mutex::new(told);
    let (me, opened, died) = (inner.clone(), popup.clone(), crashed.clone());
    let login = Mutex::new(Some(login));
    let view = View::new(
        Options {
            profile: inner.folder.clone(),
            title: inner.kind.name.into(),
            size: (480.0, 320.0),
            ours: true,
        },
        move |view, e| match e {
            Event::Said(s) => {
                let Ok(v) = serde_json::from_str::<Value>(&s) else {
                    return;
                };
                if v["e"] != "loaded" {
                    return me.hear(n, &v);
                }
                if let Some(l) = login.lock().unwrap().take() {
                    let st = me.st.lock().unwrap();
                    let mut init = with_op(l, "init");
                    init["volume"] = st.volume.into();
                    init["eq"] = curve(&st.eq);
                    drop(st);
                    view.post(&init.to_string());
                }
            }
            Event::Popup => opened.store(true, Ordering::Relaxed),
            // Only ever seen while signing in.
            Event::Closed => {
                if let Some(tx) = me.st.lock().unwrap().signing.take() {
                    let _ = tx.send(Err(String::new()));
                }
            }
            Event::Crashed | Event::Failed(_) => {
                died.store(true, Ordering::Relaxed);
                let _ = told.lock().unwrap().send(Do::Quit);
            }
            Event::Loaded(_) => {}
        },
    );
    // What every player needs for Listen Along comes before the page's own.
    let html = inner.kind.page.replacen(
        "<script>",
        &format!("<script>{}</script>\n<script>", timed::PAGE),
        1,
    );
    view.show_page(inner.kind.address, webkit::page(&html));

    let mut idle: Option<Instant> = None;
    let mut expect: Option<Instant> = None;
    // Held for as long as it measures.
    let mut _measured = None;
    loop {
        let next = idle.into_iter().chain(expect).min();
        let what = match next {
            Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match what {
            Ok(Do::Post(s)) => view.post(&s),
            Ok(Do::Show(on)) => {
                expect = None;
                view.show(on);
            }
            Ok(Do::Expect) => expect = Some(Instant::now() + POPUP),
            Ok(Do::Meter(on)) => {
                _measured = None;
                if on {
                    let me = inner.clone();
                    // Its sound comes from a process of WebKit's that counts as Ember's.
                    let of = std::process::id();
                    _measured = Some(meter::run(of, move |l| me.heard(n, l)));
                }
            }
            Ok(Do::Idle(on)) => idle = on.then(|| Instant::now() + IDLE),
            Ok(Do::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                if expect.is_some_and(|t| t <= now) {
                    expect = None;
                    if !popup.load(Ordering::Relaxed) {
                        view.show(true);
                    }
                }
                if idle.is_some_and(|t| t <= now) {
                    log::info!("player: idle, ending it");
                    break;
                }
            }
        }
    }
    match crashed.load(Ordering::Relaxed) {
        true => Err("its browser stopped".into()),
        false => Ok(()),
    }
}
