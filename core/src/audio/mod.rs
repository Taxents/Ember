//! Audio: HTTP stream → demux → decode → resample → ring → EQ → device.

pub mod clock;
pub mod ear;
pub mod engine;
pub mod eq;
pub mod follow;
pub mod output;
pub mod resample;
pub mod slip;
pub mod source;
pub mod stream;
#[cfg(test)]
mod testserver;
pub mod webm;

pub use engine::{Clock, Engine, Event, Position, Timing};
pub use eq::EqSettings;
