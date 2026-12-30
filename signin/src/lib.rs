//! The sign-in window: a small WebView2 window showing Google's own sign-in page. The user signs
//! in there themselves; once the browser lands on music.youtube.com with a signed-in session, the
//! window reads the YouTube cookies and closes.
//!
//! The browser's profile is kept while signed in: Google now hands out short-lived cookies that
//! only the browser that signed in can renew, so copies of them stop working within hours.
//! `renew` opens the same profile unseen and reads the cookies the browser renewed. A sign-in
//! that doesn't finish, and `forget` (signing out), delete it.

pub mod solver;
pub use solver::Solver;

#[cfg(windows)]
#[path = "windows.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod system;

const SIGN_IN_URL: &str = "https://accounts.google.com/ServiceLogin?service=youtube&passive=true\
    &continue=https%3A%2F%2Fwww.youtube.com%2Fsignin%3Faction_handle_signin%3Dtrue%26app%3Ddesktop\
    %26next%3Dhttps%253A%252F%252Fmusic.youtube.com%252F";
const COOKIE_URL: &str = "https://music.youtube.com";
/// The kept profile's folder in `profile_root`.
const PROFILE: &str = "session";
/// How long `renew` waits for YouTube before giving up.
const RENEW_TIMEOUT_MS: u32 = 30_000;

pub type Cookies = Vec<(String, String)>;

#[derive(Debug)]
pub enum Error {
    /// The WebView2 runtime is missing or failed to start.
    WebView(String),
    /// The user closed the window before signing in.
    Cancelled,
    /// The kept browser isn't signed in any more (or there is none): only signing in again helps.
    SignedOut,
    /// YouTube didn't load (offline, or too slow).
    Unreachable,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::WebView(e) => write!(f, "sign-in window: {e}"),
            Error::Cancelled => write!(f, "sign-in cancelled"),
            Error::SignedOut => write!(f, "the sign-in browser is signed out"),
            Error::Unreachable => write!(f, "YouTube didn't load"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// The user signs in, in a window of its own.
    SignIn,
    /// Unseen: the kept browser opens YouTube Music, renewing its cookies on the way.
    Renew,
}

/// Shows the sign-in window and blocks until the user has signed in (returns the cookies for
/// music.youtube.com) or closed it. Runs its own message loop, so call it from a thread with
/// no other windows, e.g. a dedicated one.
///
/// It uses the kept profile when there is one: still signed in to Google there, it passes
/// straight through. Kept afterwards for `renew`; a sign-in that doesn't finish deletes it.
pub fn sign_in(profile_root: &std::path::Path) -> Result<Cookies, Error> {
    let result = system::run(&profile_root.join(PROFILE), Mode::SignIn);
    if result.is_err() {
        forget(profile_root);
    }
    result
}

/// The cookies for music.youtube.com as the profile kept by `sign_in` holds them now: unseen,
/// it opens YouTube Music, and the browser renews what it must on the way, as it would for any
/// open tab. Blocks for up to 30 s; call it from a thread with no other windows.
pub fn renew(profile_root: &std::path::Path) -> Result<Cookies, Error> {
    let dir = profile_root.join(PROFILE);
    if !dir.exists() {
        return Err(Error::SignedOut);
    }
    system::run(&dir, Mode::Renew)
}

/// Signing out: deletes the kept profile (it holds the browser's Google cookies), and anything
/// else earlier sign-ins left in `profile_root`.
pub fn forget(profile_root: &std::path::Path) {
    let dir = profile_root.join(PROFILE);
    // The browser processes release the profile shortly after the window is gone.
    for _ in 0..25 {
        if system::delete(&dir) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    clean_up(profile_root);
}

/// Deletes the WebView profiles earlier versions and crashed sign-ins left in `profile_root`
/// (they hold that browser session's Google cookies), all but the kept one. Call this at start.
pub fn clean_up(profile_root: &std::path::Path) {
    if let Ok(old) = std::fs::read_dir(profile_root) {
        for e in old.flatten() {
            if e.file_name() != PROFILE {
                system::delete(&e.path());
            }
        }
    }
}

/// Whether `uri` is an https page on youtube.com or one of its subdomains.
fn is_youtube(uri: &str) -> bool {
    let Some(rest) = uri.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host == "youtube.com" || host.ends_with(".youtube.com")
}
