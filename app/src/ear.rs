//! Listen Along between two services: what both sides hear, laid on each other (see
//! `music_core::audio::ear`). Two services' copies of a song needn't begin at the same moment, nor
//! say truly where they are; the sound itself settles it.

use deck::meter::{self, Sound};
use music_core::audio::ear::{Ear, Heard, Run, late};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often it's looked at until it's known how far apart the two copies are, and after that.
const LOOK: Duration = Duration::from_millis(600);
const LOOK_AGAIN: Duration = Duration::from_secs(3);
/// It's given this long to find out before the players' word is taken instead.
const PATIENCE: Duration = Duration::from_secs(12);
/// Two looks this close to each other are believed (ms), and a change of less isn't one.
const AGREE: f64 = 5.0;

/// What this computer's Ember plays, written down until dropped.
pub struct Own {
    ear: Arc<Mutex<Ear>>,
    _on: meter::Running,
}

impl Own {
    /// `us`: a moment on the session's clock.
    pub fn new(us: fn(Instant) -> u64) -> Self {
        let ear = Arc::new(Mutex::new(Ear::new(meter::RATE)));
        let hears = ear.clone();
        let nothing = vec![0.0; meter::RATE as usize / 10];
        let _on = meter::hear(std::process::id(), move |s, at| {
            let mut ear = hears.lock().unwrap();
            match s {
                Sound::Of(buf) => ear.hear(buf, us(at)),
                Sound::Silence(n) => ear.hear(&nothing[..(n * 2).min(nothing.len())], us(at)),
            }
        });
        Own { ear, _on }
    }

    pub fn take(&self) -> Vec<Run> {
        self.ear.lock().unwrap().take()
    }
}

thread_local! {
    /// How far into a song here the start of the host's lies (ms), by the host's id and ours.
    static SHIFTS: RefCell<HashMap<(String, String), f64>> = RefCell::default();
}

/// Where the host's `theirs` starts in `ours` (ms): as heard, or as it usually is.
pub fn shift(theirs: &str, ours: &str) -> f64 {
    if theirs == ours {
        return 0.0;
    }
    SHIFTS.with_borrow(|s| {
        let known = s.get(&(theirs.into(), ours.into())).copied();
        known.unwrap_or_else(|| usual(s.values().copied().collect()))
    })
}

/// What most of `all` are about, if they are.
fn usual(mut all: Vec<f64>) -> f64 {
    all.sort_by(f64::total_cmp);
    let mid = all.get(all.len() / 2).copied().unwrap_or_default();
    let near = all.iter().filter(|x| (*x - mid).abs() < 15.0).count();
    if near >= 2 && near * 3 >= all.len() * 2 {
        mid
    } else {
        0.0
    }
}

/// A listener's comparison with its host.
pub struct Both {
    own: Own,
    host: Heard,
    ours: Heard,
    /// The songs compared: the host's and ours.
    songs: (String, String),
    /// How far behind the players said it is, since it last started or moved.
    said: Vec<f64>,
    last: Option<f64>,
    looked: Instant,
    moved: Instant,
}

impl Both {
    pub fn new(us: fn(Instant) -> u64) -> Self {
        Both {
            own: Own::new(us),
            host: Heard::default(),
            ours: Heard::default(),
            songs: Default::default(),
            said: Vec::new(),
            last: None,
            looked: Instant::now(),
            moved: Instant::now(),
        }
    }

    /// It started somewhere, or is being moved: what was heard before says nothing now.
    pub fn moved(&mut self) {
        self.own.take();
        self.ours.clear();
        self.said.clear();
        self.last = None;
        self.moved = Instant::now();
    }

    /// Soon it will be known how far apart the copies are: one move then, rather than one now and
    /// another then.
    pub fn soon(&self) -> bool {
        self.moved.elapsed() < PATIENCE && !SHIFTS.with_borrow(|s| s.contains_key(&self.songs))
    }

    /// The host heard `run` (times on this computer's clock).
    pub fn host(&mut self, run: &Run) {
        self.host.add(run);
    }

    /// By what the players say, `ours` is `behind` ms behind the host's `theirs`.
    pub fn said(&mut self, theirs: &str, ours: &str, behind: f64) {
        if (self.songs.0.as_str(), self.songs.1.as_str()) != (theirs, ours) {
            self.moved();
            self.songs = (theirs.into(), ours.into());
        }
        if self.said.len() == 9 {
            self.said.remove(0);
        }
        self.said.push(behind);
    }

    /// Whether by now it can be heard how far apart the two copies are, and that is news: the new
    /// [`shift`].
    pub fn look(&mut self) -> Option<f64> {
        for r in self.own.take() {
            self.ours.add(&r);
        }
        let known = SHIFTS.with_borrow(|s| s.get(&self.songs).copied());
        let every = if known.is_some() { LOOK_AGAIN } else { LOOK };
        if self.looked.elapsed() < every || self.said.len() < 3 {
            return None;
        }
        self.looked = Instant::now();
        let heard = late(&self.host, &self.ours)?;
        let mut said = self.said.clone();
        said.sort_by(f64::total_cmp);
        let shift = heard - said[said.len() / 2];
        let before = self.last.replace(shift)?;
        if (before - shift).abs() > AGREE {
            return None;
        }
        let shift = (before + shift) / 2.0;
        if known.is_some_and(|k| (k - shift).abs() < AGREE) {
            return None;
        }
        log::info!(
            "together: heard {heard:.1} ms late, {:.1} by the players: this copy is {shift:.1} ms along",
            said[said.len() / 2]
        );
        SHIFTS.with_borrow_mut(|s| s.insert(self.songs.clone(), shift));
        Some(shift)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_shift_is_what_most_agree_on() {
        assert_eq!(usual(vec![]), 0.0);
        assert_eq!(usual(vec![48.0]), 0.0);
        assert_eq!(usual(vec![48.0, 45.0]), 48.0);
        assert_eq!(usual(vec![48.0, 45.0, 400.0]), 48.0);
        assert_eq!(usual(vec![48.0, -200.0, 400.0]), 0.0);
    }

    #[test]
    fn the_same_song_has_no_shift() {
        SHIFTS.with_borrow_mut(|s| s.insert(("a".into(), "b".into()), 48.0));
        assert_eq!(shift("a", "a"), 0.0);
        assert_eq!(shift("a", "b"), 48.0);
        assert_eq!(shift("a", "c"), 0.0);
    }
}
