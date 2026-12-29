//! Keeps a Listen Along listener in step with the host while a song plays.
//!
//! The host says where it is every second or so. Each time, the listener works out how far
//! behind (or ahead) it is and hands that to [`Follow`], which answers what to do about it:
//! nothing while it is close enough, a move nobody hears when it has drifted, and a fresh start
//! at the host's place only when it is far off (its download stalled, say).

use super::output::SLIP_MS;
use std::time::{Duration, Instant};

/// Closer than this is in step. Well under what two people could notice, and above the noise of
/// the measurement, so a song normally plays untouched.
pub const CLOSE_MS: f64 = 3.0;
/// The most a jump makes up: what is certain to be decoded ahead.
pub const JUMP_MS: f64 = 300.0;
/// Measurements a small move is based on, and a large one (which shouldn't wait).
const SMALL_NEEDS: usize = 5;
const LARGE_NEEDS: usize = 3;
/// Measurements this far apart don't agree on a large move yet.
const AGREE_MS: f64 = 20.0;
/// After a fresh start, how long it gets before it is judged.
const RESTART_REST: Duration = Duration::from_secs(3);
/// A player that isn't exact is moved less often: it may be heard.
const LOOSE_REST: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fix {
    /// Move this many ms forward in the song (negative: back).
    Move(f64),
    /// Start again where the host is.
    Restart,
}

pub struct Follow {
    recent: Vec<f64>,
    rest_until: Option<Instant>,
    /// What counts as in step.
    close: f64,
}

impl Default for Follow {
    fn default() -> Self {
        Follow {
            recent: Vec::new(),
            rest_until: None,
            close: CLOSE_MS,
        }
    }
}

impl Follow {
    /// How close is close enough: a service's own player can't say where it is, or go where
    /// it's told, as exactly as Ember's engine.
    pub fn within(&mut self, ms: f64) {
        self.close = ms.clamp(CLOSE_MS, JUMP_MS / 2.0);
    }

    /// What was measured no longer counts (another song, a new start, a pause).
    pub fn reset(&mut self) {
        self.recent.clear();
    }

    /// The listener is `behind_ms` behind the host (negative: ahead). `moving`: the last move is
    /// still under way.
    pub fn measured(&mut self, behind_ms: f64, moving: bool, now: Instant) -> Option<Fix> {
        if moving || self.rest_until.is_some_and(|t| now < t) || !behind_ms.is_finite() {
            self.recent.clear();
            return None;
        }
        if self.recent.len() == SMALL_NEEDS {
            self.recent.remove(0);
        }
        self.recent.push(behind_ms);
        // Far off is judged by the newest alone: what came before a dropout says nothing.
        let newest = self.recent.len().saturating_sub(LARGE_NEEDS);
        let (mid, spread) = middle(&self.recent[newest..]);
        let mid = if mid.abs() > (SLIP_MS as f64).max(self.close) {
            if self.recent.len() < LARGE_NEEDS || spread > AGREE_MS.max(self.close) {
                return None;
            }
            mid
        } else {
            let (mid, _) = middle(&self.recent);
            if self.recent.len() < SMALL_NEEDS || mid.abs() < self.close {
                return None;
            }
            mid
        };
        self.recent.clear();
        if mid.abs() > JUMP_MS {
            self.rest_until = Some(now + RESTART_REST);
            return Some(Fix::Restart);
        }
        if self.close > CLOSE_MS {
            self.rest_until = Some(now + LOOSE_REST);
        }
        Some(Fix::Move(mid))
    }
}

/// The median, and how far apart the values are.
fn middle(v: &[f64]) -> (f64, f64) {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    match (v.first(), v.last()) {
        (Some(a), Some(b)) => (v[v.len() / 2], b - a),
        _ => (0.0, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::output::{Render, Shared, SharedConsumer};
    use std::sync::{Arc, Mutex};

    #[test]
    fn small_errors_are_left_alone_and_single_spikes_ignored() {
        let (mut f, t) = (Follow::default(), Instant::now());
        for e in [0.5, -1.0, 2.5, 80.0, 1.0, -2.0, 2.9, 0.1] {
            assert_eq!(f.measured(e, false, t), None);
        }
    }

    #[test]
    fn drift_is_moved_away_and_a_stall_restarts() {
        let (mut f, t) = (Follow::default(), Instant::now());
        let mut fix = None;
        for e in [5.0, 5.2, 4.9, 5.1, 5.0] {
            assert_eq!(fix, None);
            fix = f.measured(e, false, t);
        }
        assert_eq!(fix, Some(Fix::Move(5.0)));
        // Nothing is judged while that is under way.
        assert_eq!(f.measured(900.0, true, t), None);
        assert_eq!(f.measured(900.0, false, t), None);
        assert_eq!(f.measured(901.0, false, t), None);
        assert_eq!(f.measured(900.0, false, t), Some(Fix::Restart));
        for _ in 0..5 {
            assert_eq!(f.measured(900.0, false, t), None, "just restarted");
        }
    }

    #[test]
    fn a_player_that_isnt_exact_is_left_alone_longer() {
        let (mut f, t) = (Follow::default(), Instant::now());
        f.within(45.0);
        for e in [20.0, -30.0, 41.0, 10.0, -44.0, 25.0, 30.0] {
            assert_eq!(f.measured(e, false, t), None);
        }
        f.reset();
        assert_eq!(f.measured(90.0, false, t), None);
        assert_eq!(f.measured(120.0, false, t), None);
        assert_eq!(f.measured(100.0, false, t), Some(Fix::Move(100.0)));
        for _ in 0..5 {
            assert_eq!(f.measured(100.0, false, t), None, "just moved");
        }
    }

    /// A simulated device: its own crystal, 10 ms buffers, a ring kept filled.
    struct Device {
        shared: Arc<Shared>,
        ring: SharedConsumer,
        feed: rtrb::Producer<f32>,
        fed: u64,
        render: Render,
        /// Real ns per frame.
        frame_ns: f64,
        next_ns: f64,
        largest_step: f32,
        last: f32,
    }

    const RATE: f64 = 48000.0;

    impl Device {
        fn new(ppm: f64) -> Device {
            let (feed, c) = rtrb::RingBuffer::new(48000 * 2);
            let shared = Shared::new();
            shared
                .expecting
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Device {
                shared,
                ring: Arc::new(Mutex::new(c)),
                feed,
                fed: 0,
                render: Render::new(48000),
                frame_ns: 1e9 / (RATE * (1.0 + ppm / 1e6)),
                next_ns: 0.0,
                largest_step: 0.0,
                last: 0.0,
            }
        }

        /// One buffer; `dry`: nothing decoded in time.
        fn callback(&mut self, dry: bool) {
            if !dry {
                let mut v = Vec::new();
                for _ in 0..self.feed.slots() / 2 {
                    let s = (self.fed as f64 * 200.0 * std::f64::consts::TAU / RATE).sin() as f32;
                    v.extend([s * 0.5; 2]);
                    self.fed += 1;
                }
                let _ = self.feed.push_partial_slice(&v);
            }
            let empty = Arc::new(Mutex::new(rtrb::RingBuffer::new(2).1));
            let mut out = [0f32; 480 * 2];
            let ring = if dry { &empty } else { &self.ring };
            self.render
                .fill_at(&mut out, 2, &self.shared, ring, self.next_ns as u64);
            for s in out.iter().step_by(2) {
                self.largest_step = self.largest_step.max((s - self.last).abs());
                self.last = *s;
            }
            self.next_ns += 480.0 * self.frame_ns;
        }

        /// The song position heard at `ns`, ms.
        fn ms_at(&self, ns: f64) -> f64 {
            let (f, t) = self.shared.anchor().unwrap();
            f as f64 * 1e3 / RATE + (ns - t as f64) / 1e6
        }
    }

    #[test]
    fn two_drifting_devices_stay_in_step_through_a_late_start_and_a_dropout() {
        let (mut host, mut guest) = (Device::new(60.0), Device::new(-60.0));
        // The guest starts 120 ms late.
        guest.next_ns = 120e6;
        let (mut f, start) = (Follow::default(), Instant::now());
        let mut worst = [0f64; 3];
        for beat in 1..=100u64 {
            let ns = beat as f64 * 1e9;
            while host.next_ns < ns {
                host.callback(false);
            }
            while guest.next_ns < ns {
                // 200 ms of nothing, 50 s in.
                guest.callback((50.0e9..50.2e9).contains(&guest.next_ns));
            }
            let behind = host.ms_at(ns) - guest.ms_at(ns);
            // Up to 0.6 ms of measuring noise, as seen on a real device.
            let noise = ((beat * 7919) % 13) as f64 / 10.0 - 0.6;
            let now = start + Duration::from_secs(beat);
            match f.measured(behind + noise, guest.shared.moving(), now) {
                Some(Fix::Move(ms)) => guest.shared.ask_move((ms * RATE / 1e3).round() as i64),
                Some(Fix::Restart) => panic!("not that far off"),
                None => {}
            }
            let w = match beat {
                5..51 => 0,
                55.. => 1,
                _ => 2,
            };
            worst[w] = worst[w].max(behind.abs());
        }
        // Drifting 120 ppm apart they would be 12 ms off by the end, and stay 120 and 200 ms
        // off after the late start and the dropout.
        assert!(worst[2] > 100.0, "{worst:?}");
        assert!(worst[0] < 5.0 && worst[1] < 5.0, "{worst:?}");
        // The host is never touched, and nothing the guest plays clicks: a 200 Hz wave at half
        // level moves 0.013 a sample.
        assert!(host.largest_step < 0.014);
        assert!(guest.largest_step < 0.02, "{}", guest.largest_step);
    }
}
