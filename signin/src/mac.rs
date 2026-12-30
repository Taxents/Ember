//! The sign-in window on a Mac: WebKit.

use crate::{COOKIE_URL, Cookies, Error, Mode, RENEW_TIMEOUT_MS, SIGN_IN_URL, is_youtube};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use webkit::{Event, Options, View};

/// Deletes a profile: its folder, and what WebKit keeps for it.
pub(crate) fn delete(profile: &Path) -> bool {
    webkit::forget(profile);
    true
}

enum News {
    Of(Event),
    Cookies(Cookies),
}

pub(crate) fn run(profile_dir: &Path, mode: Mode) -> Result<Cookies, Error> {
    let (tx, rx) = mpsc::channel();
    let events = tx.clone();
    let view = View::new(
        Options {
            profile: profile_dir.to_path_buf(),
            title: "Sign in to YouTube Music".into(),
            size: (500.0, 720.0),
            ours: false,
        },
        move |_, e| {
            let _ = events.send(News::Of(e));
        },
    );
    view.navigate(match mode {
        Mode::SignIn => SIGN_IN_URL,
        Mode::Renew => "https://music.youtube.com/",
    });
    if mode == Mode::SignIn {
        view.show(true);
    }
    // Signing in takes as long as the person does; renewing is given up.
    let until = Instant::now() + Duration::from_millis(RENEW_TIMEOUT_MS.into());
    let mut on_music = false;
    let mut retries = 0;
    loop {
        let news = match mode {
            Mode::SignIn => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Mode::Renew => rx.recv_timeout(until.saturating_duration_since(Instant::now())),
        };
        match news {
            Err(_) => return Err(Error::Unreachable),
            Ok(News::Of(Event::Loaded(at))) => {
                if !is_youtube(&at) {
                    if mode == Mode::Renew {
                        return Err(Error::SignedOut);
                    }
                    continue;
                }
                on_music = at.starts_with(COOKIE_URL);
                let tx = tx.clone();
                view.cookies("music.youtube.com", move |c| {
                    let _ = tx.send(News::Cookies(c));
                });
            }
            Ok(News::Cookies(all)) => {
                if all
                    .iter()
                    .any(|(k, _)| k == "SAPISID" || k == "__Secure-3PAPISID")
                {
                    return Ok(all);
                }
                if mode == Mode::Renew {
                    return Err(Error::SignedOut);
                }
                // A Google interstitial can drop the sign-in on its way back; Google is signed
                // in by then, so starting over passes straight through.
                if !on_music && retries < 2 {
                    retries += 1;
                    view.navigate(SIGN_IN_URL);
                }
            }
            Ok(News::Of(Event::Failed(_))) if mode == Mode::Renew => {
                return Err(Error::Unreachable);
            }
            Ok(News::Of(Event::Closed)) => return Err(Error::Cancelled),
            Ok(News::Of(Event::Crashed)) => {
                return Err(Error::WebView("its browser stopped".into()));
            }
            Ok(News::Of(_)) => {}
        }
    }
}
