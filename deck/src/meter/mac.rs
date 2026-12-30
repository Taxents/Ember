//! What one program plays, on a Mac: not there yet (it takes a Core Audio tap).

use super::Sound;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

pub fn hear(
    _pid: u32,
    _stop: &AtomicBool,
    _heard: &mut impl FnMut(Sound, Instant),
) -> Result<(), String> {
    Err("not on the Mac yet".into())
}
