//! Moving what is heard a little earlier or later while it plays (Listen Along keeping step).
//!
//! * A small move is a *slip*: the audio runs up to [`MAX_RATE`] fast or slow (under two cents,
//!   far below what anyone hears as a change of pitch), easing in and out, until it has moved by
//!   exactly the frames asked for. It moves by whole frames, so before and after a slip samples
//!   pass through untouched.
//! * A larger move forward is a *jump*: a short crossfade to the audio that far ahead.
//! * A larger move back is a pause: the output's own fade out, silence, fade in.
//!
//! Everything here runs in the render callback: no allocation, no locks, no waiting.

use rtrb::Consumer;

const CH: usize = 2;
/// Frames the interpolation reads on each side of a position.
const HALF: usize = 16;
const TAPS: usize = HALF * 2;
/// Positions between two frames the kernel is tabulated at (interpolated between).
const PHASES: usize = 512;
/// The most a slip changes the speed by, at its middle.
pub const MAX_RATE: f64 = 0.001;
/// How long a jump crossfades.
const CROSS_MS: u32 = 20;

/// A Kaiser-windowed sinc, normalised to unity gain at every phase; phase 0 is exactly one
/// sample, so a slip starts and ends on the untouched audio.
fn kernel() -> Vec<[f32; TAPS]> {
    let bessel = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..32 {
            term *= (x / (2.0 * k as f64)).powi(2);
            sum += term;
        }
        sum
    };
    const BETA: f64 = 8.0;
    (0..=PHASES)
        .map(|p| {
            let frac = p as f64 / PHASES as f64;
            let mut row = [0f64; TAPS];
            for (j, w) in row.iter_mut().enumerate() {
                let t = j as f64 - (HALF as f64 - 1.0) - frac;
                let r = t / HALF as f64;
                if r.abs() < 1.0 {
                    let x = std::f64::consts::PI * t;
                    let sinc = if t == 0.0 { 1.0 } else { x.sin() / x };
                    *w = sinc * bessel(BETA * (1.0 - r * r).sqrt()) / bessel(BETA);
                }
            }
            let sum: f64 = row.iter().sum();
            if p == 0 || p == PHASES {
                // sin(kπ) isn't quite zero in floating point.
                let at = HALF - 1 + p / PHASES;
                return std::array::from_fn(|j| if j == at { 1.0 } else { 0.0 });
            }
            row.map(|w| (w / sum) as f32)
        })
        .collect()
}

enum Move {
    /// `total` frames forward (or back) over `len` frames of output, `done` of them written.
    Slip { total: i64, len: u64, done: u64 },
    /// `by` frames forward, `done` frames into the crossfade.
    Jump { by: usize, done: usize },
}

/// What [`Mover::read`] did.
pub struct Read {
    /// Frames written.
    pub got: usize,
    /// Frames taken from the ring.
    pub used: usize,
}

pub struct Mover {
    kernel: Vec<[f32; TAPS]>,
    now: Option<Move>,
    /// The last frames taken from the ring.
    past: [[f32; CH]; TAPS],
    cross: usize,
}

/// How far a slip has moved after `done` of `len` output frames: eased in and out, exact at
/// both ends.
fn eased(total: i64, len: u64, done: u64) -> f64 {
    if done >= len {
        return total as f64;
    }
    let x = done as f64 / len as f64;
    total as f64 * x * x * (3.0 - 2.0 * x)
}

/// Frame `i` of a chunk's two halves.
fn at(a: &[f32], b: &[f32], i: usize) -> [f32; CH] {
    let k = i * CH;
    if k < a.len() {
        [a[k], a[k + 1]]
    } else {
        [b[k - a.len()], b[k - a.len() + 1]]
    }
}

impl Mover {
    pub fn new(rate: u32) -> Self {
        Mover {
            kernel: kernel(),
            now: None,
            past: [[0.0; CH]; TAPS],
            cross: (rate * CROSS_MS / 1000).max(1) as usize,
        }
    }

    pub fn busy(&self) -> bool {
        self.now.is_some()
    }

    /// Output frames a slip of `frames` takes.
    pub fn slip_len(frames: i64) -> u64 {
        // The easing's steepest point is half as fast again as its average.
        (frames.unsigned_abs() as f64 * 1.5 / MAX_RATE).ceil() as u64
    }

    pub fn slip(&mut self, frames: i64) {
        if frames != 0 {
            self.now = Some(Move::Slip {
                total: frames,
                len: Self::slip_len(frames),
                done: 0,
            });
        }
    }

    /// Whether a jump by `by` can run now, with `have` frames queued before the next gate.
    pub fn can_jump(&self, by: usize, have: usize) -> bool {
        have >= by + self.cross
    }

    pub fn jump(&mut self, by: usize) {
        self.now = Some(Move::Jump { by, done: 0 });
    }

    /// Drops a move under way (what was queued is gone, or the song is about to end).
    pub fn cancel(&mut self) {
        self.now = None;
    }

    /// Fills `out` (stereo frames) from the ring, taking at most `limit` frames from it. Short
    /// when the ring runs dry or the limit is reached.
    pub fn read(&mut self, c: &mut Consumer<f32>, out: &mut [f32], limit: usize) -> Read {
        let r = match self.now {
            None => self.plain(c, out, limit),
            Some(Move::Slip { total, len, done }) => {
                let r = self.slipping(c, out, limit, total, len, done);
                if r.got == 0 && !out.is_empty() {
                    // Not enough queued to go on: end here rather than stall.
                    self.now = None;
                    self.plain(c, out, limit)
                } else {
                    r
                }
            }
            Some(Move::Jump { by, done }) => self.jumping(c, out, limit, by, done),
        };
        debug_assert!(r.used <= limit);
        r
    }

    fn plain(&mut self, c: &mut Consumer<f32>, out: &mut [f32], limit: usize) -> Read {
        let n = (c.slots() / CH).min(out.len() / CH).min(limit);
        let (a, _) = c.pop_partial_slice(&mut out[..n * CH]);
        let got = a.len() / CH;
        for f in out[got.saturating_sub(TAPS) * CH..got * CH]
            .as_chunks::<CH>()
            .0
        {
            self.past.rotate_left(1);
            self.past[TAPS - 1] = *f;
        }
        Read { got, used: got }
    }

    fn slipping(
        &mut self,
        c: &mut Consumer<f32>,
        out: &mut [f32],
        limit: usize,
        total: i64,
        len: u64,
        done: u64,
    ) -> Read {
        let none = Read { got: 0, used: 0 };
        let pos = |i: u64| i as f64 + eased(total, len, i);
        let base = pos(done).floor() as i64;
        let left = (len - done) as usize;
        let have = (c.slots() / CH).min(limit);
        // As many frames as the queued audio (and what the kernel reads past it) allows.
        let room = have.saturating_sub(HALF + 1) as f64 / (1.0 + MAX_RATE);
        let n = (out.len() / CH).min(left).min(room as usize);
        if n == 0 {
            return none;
        }
        let used = (pos(done + n as u64).floor() as i64 - base) as usize;
        let Ok(chunk) = c.read_chunk((used + HALF + 1).min(have) * CH) else {
            return none;
        };
        let (a, b) = chunk.as_slices();
        let frames = (a.len() + b.len()) / CH;
        let past = self.past;
        let x = |i: i64| -> [f32; CH] {
            if i < 0 {
                past[(TAPS as i64 + i).max(0) as usize]
            } else {
                at(a, b, (i as usize).min(frames - 1))
            }
        };
        for (k, o) in out[..n * CH].as_chunks_mut::<CH>().0.iter_mut().enumerate() {
            let p = pos(done + k as u64);
            let whole = p.floor();
            let first = whole as i64 - base - (HALF as i64 - 1);
            let phase = (p - whole) * PHASES as f64;
            let row = phase as usize;
            let mix = (phase - row as f64) as f32;
            let (k0, k1) = (&self.kernel[row], &self.kernel[(row + 1).min(PHASES)]);
            let mut sum = [0f32; CH];
            for j in 0..TAPS {
                let w = k0[j] + (k1[j] - k0[j]) * mix;
                let f = x(first + j as i64);
                sum[0] += f[0] * w;
                sum[1] += f[1] * w;
            }
            *o = sum;
        }
        for i in used.saturating_sub(TAPS)..used {
            self.past.rotate_left(1);
            self.past[TAPS - 1] = at(a, b, i);
        }
        chunk.commit(used * CH);
        let done = done + n as u64;
        self.now = (done < len).then_some(Move::Slip { total, len, done });
        Read { got: n, used }
    }

    fn jumping(
        &mut self,
        c: &mut Consumer<f32>,
        out: &mut [f32],
        limit: usize,
        by: usize,
        done: usize,
    ) -> Read {
        let n = (out.len() / CH).min(self.cross - done);
        let last = done + n == self.cross;
        let need = n + by;
        if need > (c.slots() / CH).min(limit) {
            self.now = None;
            return self.plain(c, out, limit);
        }
        let Ok(chunk) = c.read_chunk(need * CH) else {
            self.now = None;
            return Read { got: 0, used: 0 };
        };
        let (a, b) = chunk.as_slices();
        for (k, o) in out[..n * CH].as_chunks_mut::<CH>().0.iter_mut().enumerate() {
            // Equal power: the two places in the song are unrelated sounds.
            let t = (done + k + 1) as f32 / self.cross as f32 * std::f32::consts::FRAC_PI_2;
            let (to, from) = t.sin_cos();
            let (x, y) = (at(a, b, k), at(a, b, k + by));
            *o = [x[0] * from + y[0] * to, x[1] * from + y[1] * to];
        }
        let used = if last { need } else { n };
        for i in used.saturating_sub(TAPS)..used {
            self.past.rotate_left(1);
            self.past[TAPS - 1] = at(a, b, i);
        }
        chunk.commit(used * CH);
        self.now = (!last).then_some(Move::Jump { by, done: done + n });
        Read { got: n, used }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48000.0;

    /// A loud chord with plenty of treble, and the ring holding `n` frames of it.
    fn wave(t: f64) -> f32 {
        let s = |hz: f64, g: f64| (t * hz * std::f64::consts::TAU / RATE).sin() * g;
        (s(220.0, 0.4) + s(3300.0, 0.3) + s(15000.0, 0.2)) as f32
    }

    fn ring(n: usize) -> Consumer<f32> {
        let (mut p, c) = rtrb::RingBuffer::new(n * CH);
        let v: Vec<f32> = (0..n).flat_map(|i| [wave(i as f64); CH]).collect();
        let _ = p.push_partial_slice(&v);
        c
    }

    /// Plays `frames` in odd-sized callbacks; returns the left channel and frames used.
    fn play(m: &mut Mover, c: &mut Consumer<f32>, frames: usize) -> (Vec<f32>, usize) {
        let (mut out, mut used) = (Vec::new(), 0);
        while out.len() < frames {
            let mut buf = vec![0f32; 441.min(frames - out.len()) * CH];
            let r = m.read(c, &mut buf, usize::MAX);
            assert_eq!(r.got * CH, buf.len(), "ran short");
            used += r.used;
            out.extend(buf.iter().step_by(CH));
        }
        (out, used)
    }

    #[test]
    fn a_slip_moves_by_exactly_what_was_asked_and_sounds_the_same() {
        for by in [48i64, -48, 300] {
            let len = Mover::slip_len(by) as usize;
            let mut c = ring(len + 20_000);
            let mut m = Mover::new(48000);
            let (before, _) = play(&mut m, &mut c, 1000);
            assert!((0..1000).all(|i| before[i] == wave(i as f64)));
            m.slip(by);
            let (during, used) = play(&mut m, &mut c, len);
            assert!(!m.busy());
            assert_eq!(used as i64, len as i64 + by);
            // Every sample is the song's own wave at the eased position: no clicks, no grit.
            let worst = (0..len)
                .map(|i| {
                    let t = 1000.0 + i as f64 + eased(by, len as u64, i as u64);
                    (during[i] - wave(t)).abs()
                })
                .fold(0.0, f32::max);
            assert!(worst < 1e-3, "{worst} off at {by}");
            // Bit for bit the original again afterwards.
            let (after, _) = play(&mut m, &mut c, 1000);
            let from = 1000 + len as i64 + by;
            assert!((0..1000).all(|i| after[i] == wave((from + i as i64) as f64)));
        }
    }

    #[test]
    fn a_slip_never_runs_faster_than_allowed() {
        let len = Mover::slip_len(480);
        let worst = (0..len)
            .map(|i| eased(480, len, i + 1) - eased(480, len, i))
            .fold(0.0, f64::max);
        assert!(worst <= MAX_RATE * 1.0001, "{worst}");
        assert!(worst > MAX_RATE * 0.99, "{worst}");
    }

    #[test]
    fn a_jump_lands_exactly_and_crossfades() {
        let mut c = ring(30_000);
        let mut m = Mover::new(48000);
        play(&mut m, &mut c, 1000);
        assert!(m.can_jump(5000, c.slots() / CH));
        assert!(!m.can_jump(29_000, c.slots() / CH));
        m.jump(5000);
        let (out, used) = play(&mut m, &mut c, 960);
        assert!(!m.busy());
        assert_eq!(used, 960 + 5000);
        assert!(out.iter().all(|s| s.abs() < 1.5));
        let (after, _) = play(&mut m, &mut c, 1000);
        assert!((0..1000).all(|i| after[i] == wave((6960 + i) as f64)));
    }

    #[test]
    fn a_slip_ends_quietly_when_the_audio_runs_out() {
        let mut c = ring(2000);
        let mut m = Mover::new(48000);
        m.slip(48);
        let mut buf = vec![0f32; 480 * CH];
        let mut used = 0;
        for _ in 0..6 {
            used += m.read(&mut c, &mut buf, usize::MAX).used;
        }
        assert_eq!(used, 2000);
        assert!(!m.busy());
    }

    #[test]
    fn a_limit_is_never_passed() {
        let mut c = ring(4000);
        let mut m = Mover::new(48000);
        m.slip(48);
        let mut buf = vec![0f32; 480 * CH];
        let mut left = 1000;
        for _ in 0..10 {
            left -= m.read(&mut c, &mut buf, left).used;
        }
        assert_eq!(left, 0);
        assert_eq!(c.slots() / CH, 3000);
    }
}
