//! Sign-ins kept on disk, encrypted for this Windows user (DPAPI): another account or another
//! PC can't read them.

use crate::yt::session::dpapi;
use crate::{Error, Result, paths};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Writes `v` to `file` in the settings folder, encrypted.
pub fn save<T: Serialize>(file: &str, v: &T) -> Result<()> {
    let plain = serde_json::to_vec(v).map_err(|e| Error::Unavailable(e.to_string()))?;
    paths::write_atomic(&paths::config_dir().join(file), &dpapi::protect(&plain)?)
        .map_err(|e| Error::Unavailable(format!("{file}: {e}")))
}

/// What `save` wrote; `None` when there's nothing, or nothing that can be read.
pub fn load<T: DeserializeOwned>(file: &str) -> Option<T> {
    let blob = std::fs::read(paths::config_dir().join(file)).ok()?;
    let plain = dpapi::unprotect(&blob)
        .inspect_err(|e| log::warn!("{file}: {e}"))
        .ok()?;
    serde_json::from_slice(&plain).ok()
}

pub fn delete(file: &str) {
    let _ = std::fs::remove_file(paths::config_dir().join(file));
}
