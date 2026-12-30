//! The browser on a Mac: not there yet. Asked for a song (or a sign-in), the player says so.

use crate::{Do, Inner};
use serde_json::Value;
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};

pub fn wake(_: isize) {}

pub fn run(
    _: &Arc<Inner>,
    _: u64,
    _: Value,
    _: mpsc::Receiver<Do>,
    _: &OnceLock<isize>,
) -> Result<(), String> {
    Err("not on the Mac yet".into())
}
