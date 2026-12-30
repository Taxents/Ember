//! The sign-in window on a Mac: not there yet.

use crate::{Cookies, Error, Mode};

pub(crate) fn run(_: &std::path::Path, mode: Mode) -> Result<Cookies, Error> {
    match mode {
        Mode::SignIn => Err(Error::WebView("not on the Mac yet".into())),
        // Nothing kept is given up for it.
        Mode::Renew => Err(Error::Unreachable),
    }
}
