//! How far apart two computers hear the same song, from the sound itself.
//!
//! In a Listen Along between services each plays its own copy of a song, and no player can say
//! that its copy begins a little later or runs through a slower path to the speakers. So both
//! sides listen to what they play: [`Ear`] writes down how loud it is every [`HOP`] in two bands,
//! and when. The host sends that along (some 400 bytes a second), and [`late`] finds how far the
//! listener's has to be moved to lie on the host's.

use std::collections::VecDeque;

/// Between two values (µs).
pub const HOP: u64 = 5000;
/// Kept, and compared at most (hops): 15 s.
const KEPT: usize = 3000;
/// The least of a song both must have heard (hops): 5 s.
const LEAST: usize = 1000;
/// As far apart as is looked for (hops): 2 s either way.
const REACH: usize = 400;
/// Loudness is told against what is usual around it (hops either way), so neither the volume nor
/// an equalizer matters, and never counts for more than this.
const AROUND: usize = 20;
const MOST: f32 = 1.5;
/// How alike the two must be, and by how much more so than anywhere else.
const ALIKE: f32 = 0.4;
const CLEAR: f32 = 0.1;
/// What lies this close to the best place is still that place (hops).
const PLACE: usize = 12;
/// Steps of the values sent, per e-fold of loudness.
const STEPS: f32 = 16.0;
/// Quieter than this is silence.
const FLOOR: f32 = 1e-6;

/// Loudness below and above 200 Hz, as sent.
pub type Hop = [u8; 2];

/// Values one after the other, the first heard at `at` (µs on a clock of the caller's).
#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub at: u64,
    pub hops: Vec<Hop>,
}

impl Run {
    /// As bytes, for sending.
    pub fn pack(&self) -> Vec<u8> {
        let mut b = self.at.to_le_bytes().to_vec();
        b.extend(self.hops.as_flattened());
        b
    }

    pub fn unpack(b: &[u8]) -> Option<Run> {
        let (at, hops) = b.split_first_chunk::<8>()?;
        let (hops, rest) = hops.as_chunks::<2>();
        (rest.is_empty() && hops.len() <= KEPT).then(|| Run {
            at: u64::from_le_bytes(*at),
            hops: hops.to_vec(),
        })
    }
}

/// Writes down how loud what it's given is.
pub struct Ear {
    rate: u32,
    k: f32,
    low: f32,
    sum: [f32; 2],
    /// Frames in `sum`, and in a hop.
    n: u32,
    hop: u32,
    /// When the next frame is due (µs).
    next: f64,
    runs: Vec<Run>,
}

impl Ear {
    pub fn new(rate: u32) -> Self {
        let rate = rate.max(1000);
        Ear {
            rate,
            k: 1.0 - (-2.0 * std::f32::consts::PI * 200.0 / rate as f32).exp(),
            low: 0.0,
            sum: [0.0; 2],
            n: 0,
            hop: (rate as u64 * HOP / 1_000_000) as u32,
            next: f64::NAN,
            runs: Vec::new(),
        }
    }

    /// `buf` (stereo) was heard from `at` (µs).
    pub fn hear(&mut self, buf: &[f32], at: u64) {
        let off = at as f64 - self.next;
        // Times come with a jitter; a real gap starts a new run.
        if off.abs() < 20_000.0 {
            self.next += off * 0.05;
        } else {
            self.next = at as f64;
            (self.n, self.sum) = (0, [0.0; 2]);
            self.runs.push(Run {
                at: 0,
                hops: Vec::new(),
            });
        }
        let frame = 1_000_000.0 / self.rate as f64;
        for f in buf.as_chunks::<2>().0 {
            let x = (f[0] + f[1]) * 0.5;
            self.low += self.k * (x - self.low);
            let high = x - self.low;
            self.sum[0] += self.low * self.low;
            self.sum[1] += high * high;
            self.n += 1;
            self.next += frame;
            if self.n == self.hop {
                let hop = self.sum.map(|s| {
                    let rms = (s / self.n as f32).sqrt();
                    ((rms / FLOOR).max(1.0).ln() * STEPS).min(255.0) as u8
                });
                (self.n, self.sum) = (0, [0.0; 2]);
                if let Some(r) = self.runs.last_mut() {
                    if r.hops.is_empty() {
                        r.at = (self.next - HOP as f64).max(0.0) as u64;
                    }
                    r.hops.push(hop);
                }
            }
        }
        // Nobody took them for long: the oldest go.
        if self.runs.len() > 64 {
            self.runs.remove(0);
        }
        if let Some(r) = self.runs.last_mut()
            && r.hops.len() > KEPT
        {
            r.hops.drain(..KEPT / 2);
            r.at += (KEPT / 2) as u64 * HOP;
        }
    }

    /// What was heard since the last time.
    pub fn take(&mut self) -> Vec<Run> {
        let mut runs = std::mem::take(&mut self.runs);
        if !runs.is_empty() {
            // Goes on in a new one, whose time is told afresh: counting alone would drift.
            self.runs.push(Run {
                at: 0,
                hops: Vec::new(),
            });
        }
        runs.retain(|r| !r.hops.is_empty());
        runs
    }
}

/// The last while of what one side heard, on one clock.
#[derive(Default)]
pub struct Heard(VecDeque<(f64, [f32; 2])>);

impl Heard {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn add(&mut self, r: &Run) {
        for (i, h) in r.hops.iter().enumerate() {
            let at = r.at.saturating_add(i as u64 * HOP) as f64;
            // A clock put right may set a run back a little.
            if self.0.back().is_none_or(|(t, _)| *t < at) {
                self.0.push_back((at, h.map(|v| v as f32 / STEPS)));
            }
        }
        while self.0.len() > KEPT {
            self.0.pop_front();
        }
    }

    /// Every [`HOP`] from `from`, less what is usual around it; 0 where nothing was heard.
    fn even(&self, from: f64, n: usize) -> Vec<[f32; 2]> {
        let mut v = vec![None; n];
        let mut it = self.0.iter().peekable();
        while let Some((t, a)) = it.next() {
            let Some((u, b)) = it.peek() else { break };
            if u - t > 3.0 * HOP as f64 {
                continue;
            }
            let first = ((t - from) / HOP as f64).ceil().max(0.0) as usize;
            for (i, v) in v.iter_mut().enumerate().skip(first) {
                let at = from + (i as u64 * HOP) as f64;
                if at >= *u {
                    break;
                }
                let k = ((at - t) / (u - t)) as f32;
                *v = Some([a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k]);
            }
        }
        // Sums up to each place, for the average around it.
        let mut upto = Vec::with_capacity(n + 1);
        let mut sum = ([0f32; 2], 0u32);
        upto.push(sum);
        for x in &v {
            if let Some(x) = x {
                sum = ([sum.0[0] + x[0], sum.0[1] + x[1]], sum.1 + 1);
            }
            upto.push(sum);
        }
        let near = |i: usize| {
            let (a, b) = (
                upto[i.saturating_sub(AROUND)],
                upto[(i + AROUND + 1).min(n)],
            );
            let n = (b.1 - a.1).max(1) as f32;
            [(b.0[0] - a.0[0]) / n, (b.0[1] - a.0[1]) / n]
        };
        v.iter()
            .enumerate()
            .map(|(i, x)| {
                let m = near(i);
                x.map_or([0.0; 2], |x| {
                    [0, 1].map(|b| (x[b] - m[b]).clamp(-MOST, MOST))
                })
            })
            .collect()
    }
}

/// How much later than the host's `ours` was heard (ms), where the sound leaves no doubt.
pub fn late(host: &Heard, ours: &Heard) -> Option<f64> {
    let (h0, h1) = (host.0.front()?.0, host.0.back()?.0);
    let (o0, o1) = (ours.0.front()?.0, ours.0.back()?.0);
    let to = h1.min(o1);
    let from = h0.max(o0).max(to - (KEPT as u64 * HOP) as f64);
    if to < from {
        return None;
    }
    let n = ((to - from) / HOP as f64) as usize;
    if n < LEAST {
        return None;
    }
    let (h, o) = (host.even(from, n), ours.even(from, n));
    let alike = |lag: isize| {
        // `o` moved back by `lag` lies on `h`.
        let (a, b) = match lag {
            0.. => (&h[..n - lag as usize], &o[lag as usize..]),
            _ => (&h[lag.unsigned_abs()..], &o[..n - lag.unsigned_abs()]),
        };
        let (mut both, mut aa, mut bb) = (0f32, 0f32, 0f32);
        for (a, b) in a.iter().zip(b) {
            both += a[0] * b[0] + a[1] * b[1];
            aa += a[0] * a[0] + a[1] * a[1];
            bb += b[0] * b[0] + b[1] * b[1];
        }
        let all = (aa * bb).sqrt();
        // Next to nothing happened: it says nothing.
        if all < n as f32 * 1e-3 {
            0.0
        } else {
            both / all
        }
    };
    let reach = REACH.min(n / 2) as isize;
    let v: Vec<f32> = (-reach..=reach).map(alike).collect();
    let best = (0..v.len()).max_by(|a, b| v[*a].total_cmp(&v[*b]))?;
    let elsewhere = v
        .iter()
        .enumerate()
        .filter(|(i, _)| i.abs_diff(best) > PLACE)
        .fold(0f32, |m, (_, x)| m.max(*x));
    if v[best] < ALIKE || v[best] - elsewhere < CLEAR || best == 0 || best + 1 == v.len() {
        return None;
    }
    // Between two hops: the top of the curve through the best and its neighbours.
    let (a, b, c) = (v[best - 1], v[best], v[best + 1]);
    let bend = a - 2.0 * b + c;
    let more = if bend < 0.0 {
        (a - c) / (2.0 * bend)
    } else {
        0.0
    };
    Some((best as f64 - reach as f64 + more as f64) * HOP as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// Made-up music, `secs` long: notes and drums at odd times, or a loop.
    fn music(secs: usize, looped: bool) -> Vec<f32> {
        let mut seed = 7u32;
        let mut any = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1 << 24) as f32
        };
        let n = secs * RATE as usize;
        let mut out = vec![0f32; n];
        let mut at = 0;
        while at < n {
            let (hz, loud) = match looped {
                true => (55.0, 0.5),
                false => (50.0 + any() * 2000.0, 0.1 + any() * 0.4),
            };
            for (i, o) in out[at..].iter_mut().take(RATE as usize / 2).enumerate() {
                let t = i as f32 / RATE as f32;
                *o += loud * (-t * 14.0).exp() * (t * hz * std::f32::consts::TAU).sin();
            }
            at += match looped {
                true => RATE as usize / 2,
                false => (RATE as f32 * (0.08 + any() * 0.35)) as usize,
            };
        }
        out
    }

    /// What an ear makes of `song`, heard from `at` (µs) in packets with a jitter.
    fn heard(song: &[f32], at: u64, gain: f32) -> Heard {
        let (mut ear, mut h) = (Ear::new(RATE), Heard::default());
        for (i, p) in song.chunks(480).enumerate() {
            let s: Vec<f32> = p.iter().flat_map(|x| [x * gain, x * gain]).collect();
            let jitter = [0, 900, 300, 1400][i % 4];
            ear.hear(&s, at + i as u64 * 10_000 + jitter);
            if i % 50 == 49 {
                for r in ear.take() {
                    h.add(&Run::unpack(&r.pack()).unwrap());
                }
            }
        }
        h
    }

    #[test]
    fn the_same_song_is_found_wherever_it_lies() {
        let song = music(10, false);
        let host = heard(&song, 5_000_000, 1.0);
        for by in [0i64, 7_300, -48_000, 137_000, -730_000, 1_500_000] {
            let ours = heard(&song, (5_000_000 + by) as u64, 0.05);
            let ms = late(&host, &ours).expect("found");
            assert!((ms - by as f64 / 1000.0).abs() < 2.0, "{by}: {ms}");
        }
    }

    #[test]
    fn another_mix_of_it_still_is() {
        let song = music(10, false);
        // Less bass, something on top, and squeezed as a loud master is.
        let mut low = 0f32;
        let other: Vec<f32> = song
            .iter()
            .enumerate()
            .map(|(i, x)| {
                low += 0.02 * (x - low);
                ((x - low * 0.6) * 3.0).tanh() * 0.3 + (i as f32 * 0.31).sin() * 0.004
            })
            .collect();
        let ms = late(
            &heard(&song, 5_000_000, 1.0),
            &heard(&other, 5_061_000, 0.3),
        );
        assert!((ms.expect("found") - 61.0).abs() < 3.0, "{ms:?}");
    }

    #[test]
    fn it_says_nothing_when_it_cant_tell() {
        let song = music(10, false);
        let host = heard(&song, 5_000_000, 1.0);
        // Another song, the same beat over and over, silence, too little.
        let rest = music(25, false).split_off(15 * RATE as usize);
        assert_eq!(late(&host, &heard(&rest, 5_000_000, 1.0)), None);
        let beat = music(10, true);
        let same = heard(&beat, 5_000_000, 1.0);
        assert_eq!(late(&same, &heard(&beat, 5_200_000, 1.0)), None);
        assert_eq!(
            late(&host, &heard(&vec![0.0; 480_000], 5_000_000, 1.0)),
            None
        );
        assert_eq!(
            late(&host, &heard(&song[..RATE as usize * 4], 5_000_000, 1.0)),
            None
        );
    }

    #[test]
    fn a_gap_starts_a_new_run() {
        let mut ear = Ear::new(RATE);
        ear.hear(&[0.1; 960], 1_000_000);
        ear.hear(&[0.1; 960], 1_010_000);
        ear.hear(&[0.1; 960], 3_000_000);
        let runs = ear.take();
        assert_eq!(
            runs.iter().map(|r| r.at).collect::<Vec<_>>(),
            [1_000_000, 3_000_000]
        );
        assert_eq!(runs[0].hops.len(), 4);
        // The next goes on from there.
        ear.hear(&[0.1; 960], 3_010_000);
        assert_eq!(ear.take()[0].at, 3_010_000);
        assert!(ear.take().is_empty());
    }
}
