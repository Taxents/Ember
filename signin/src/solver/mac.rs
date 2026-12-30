//! The solver's browser on a Mac: not there yet.

use super::Job;
use std::path::PathBuf;
use std::sync::mpsc;

pub fn wake(_: isize) {}

pub fn quit(_: isize) {}

pub fn run(_: PathBuf, _: mpsc::Receiver<Job>, ready: mpsc::Sender<Result<isize, String>>) {
    let _ = ready.send(Err("the solver isn't on the Mac yet".into()));
}
