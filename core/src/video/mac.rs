//! Pictures on a Mac: not there yet. A video plays as a song does, without its picture.

use crate::yt::{Resolver, VideoInfo};
use crate::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn missing() -> Error {
    Error::Media("music video pictures aren't on the Mac yet".into())
}

/// A decoded picture, not read back yet.
pub(super) struct Sample;

pub(super) fn give_way() {}

pub(super) struct Mf;

impl Mf {
    /// Fails before anything is fetched.
    pub(super) fn start() -> Result<Self> {
        Err(missing())
    }
}

pub(super) struct Decoder {
    pub(super) offset_ms: i64,
    pub(super) hardware: bool,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Decoder {
    pub(super) fn open(_: &VideoInfo, _: &Arc<Resolver>, _: &Arc<AtomicBool>) -> Result<Self> {
        Err(missing())
    }

    pub(super) fn read(&mut self) -> Result<Option<(i64, Sample)>> {
        Err(missing())
    }

    pub(super) fn seek(&mut self, _: i64) -> Result<()> {
        Err(missing())
    }

    pub(super) fn copy(&mut self, _: &Sample) -> Result<&[u8]> {
        Err(missing())
    }
}
