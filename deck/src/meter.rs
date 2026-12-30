//! How loud a browser is, for a player whose page can't reach its own sound: the system hands over
//! what that one program plays, which is measured and let go of.

use music_core::audio::output::Meter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[cfg(windows)]
#[path = "meter/windows.rs"]
mod system;
#[cfg(target_os = "macos")]
#[path = "meter/mac.rs"]
mod system;

pub const RATE: u32 = 48_000;

/// Measuring until dropped.
pub struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Tells `heard` how loud the program `pid` and its helpers are, about a hundred times a second
/// while they play: four bands, bass first.
pub fn run(pid: u32, heard: impl Fn([f32; 4]) + Send + 'static) -> Running {
    let mut meter = Meter::new(RATE);
    hear(pid, move |sound, _| {
        heard(match sound {
            Sound::Of(buf) => meter.measure(buf),
            Sound::Silence(_) => [0.0; 4],
        })
    })
}

/// What a program played: stereo at [`RATE`], or so many frames of nothing.
pub enum Sound<'a> {
    Of(&'a [f32]),
    Silence(usize),
}

/// Hands `heard` what the program `pid` and its helpers play, and when each piece was.
pub fn hear(pid: u32, mut heard: impl FnMut(Sound, Instant) + Send + 'static) -> Running {
    let stop = Arc::new(AtomicBool::new(false));
    let told = stop.clone();
    let _ = std::thread::Builder::new()
        .name("player-meter".into())
        .spawn(move || {
            if let Err(e) = system::hear(pid, &told, &mut heard) {
                log::warn!("player: its loudness can't be measured: {e}");
            }
        });
    Running(stop)
}
