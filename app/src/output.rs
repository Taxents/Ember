//! What the queue plays through: Ember's own engine, or the services' own players for Spotify's
//! and Apple Music's songs (which only play in them). One at a time.

use deck::Deck;
use music_core::audio::follow::CLOSE_MS;
use music_core::audio::{Engine, EqSettings, Position, Timing};
use music_core::player::Playback;
use music_core::service::Service;
use std::cell::Cell;
use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Output {
    engine: Engine,
    /// Spotify's player and Apple's.
    decks: [Arc<Deck>; 2],
    /// Which of them has the song; `None`: the engine.
    on: Cell<Option<usize>>,
}

/// What only the engine does (a video's clock, its events).
impl Deref for Output {
    type Target = Engine;

    fn deref(&self) -> &Engine {
        &self.engine
    }
}

/// Which of the decks plays `id`, if not the engine.
fn deck_for(id: &str) -> Option<usize> {
    match Service::of(id) {
        Service::YouTube => None,
        Service::Spotify => Some(0),
        Service::Apple => Some(1),
    }
}

impl Output {
    pub fn new(engine: Engine, decks: [Arc<Deck>; 2]) -> Self {
        Output {
            engine,
            decks,
            on: Cell::new(None),
        }
    }

    pub fn decks(&self) -> &[Arc<Deck>; 2] {
        &self.decks
    }

    fn deck(&self) -> Option<&Deck> {
        self.on.get().map(|d| &*self.decks[d])
    }

    /// Whether an event about `id` comes from the one that has the song now: another may still
    /// have something to say about the song before.
    pub fn current(&self, id: &str) -> bool {
        self.on.get() == deck_for(id)
    }

    pub fn pause(&self) {
        match self.deck() {
            Some(d) => d.pause(),
            None => self.engine.pause(),
        }
    }

    pub fn resume(&self) {
        match self.deck() {
            Some(d) => d.resume(),
            None => self.engine.resume(),
        }
    }

    pub fn stop(&self) {
        if let Some(d) = self.deck() {
            d.stop();
        }
        self.engine.stop();
    }

    pub fn set_volume(&self, v: f32) {
        self.engine.set_volume(v);
        for d in &self.decks {
            d.set_volume(v);
        }
    }

    pub fn set_eq(&self, eq: &EqSettings) {
        self.engine.set_eq(eq);
        for d in &self.decks {
            d.set_eq(eq);
        }
    }

    pub fn levels(&self) -> [f32; 4] {
        match self.deck() {
            Some(d) => d.levels(),
            None => self.engine.levels(),
        }
    }

    pub fn timing(&self) -> Option<Timing> {
        match self.deck() {
            Some(d) => d.timing(),
            None => self.engine.timing(),
        }
    }

    // ---- Listen Along ---------------------------------------------------------------------------

    /// Every start waits for its time from now on.
    pub fn set_synced(&self, on: bool) {
        self.engine.set_synced(on);
        for d in &self.decks {
            d.set_synced(on);
        }
    }

    /// Plays `id` from `ms`, heard from `when` (`None`: held until [`Output::start_at`]).
    pub fn cue(&self, id: &str, ms: u64, when: Option<Instant>) {
        self.turn_to(id);
        match self.deck() {
            Some(d) => d.cue(id, ms, when),
            None => self.engine.cue(id, ms, when),
        }
    }

    pub fn start_at(&self, when: Instant) {
        match self.deck() {
            Some(d) => d.start_at(when),
            None => self.engine.start_at(when),
        }
    }

    /// The next song starts at `when`. Only for one that plays through the same as this one.
    pub fn set_next_at(&self, id: &str, when: Instant) {
        if !self.current(id) {
            return;
        }
        match self.deck() {
            Some(d) => d.set_next_at(id, when),
            None => self.engine.set_next_at(id, when),
        }
    }

    pub fn nudge(&self, ms: f64) {
        match self.deck() {
            Some(d) => d.nudge(ms),
            None => self.engine.nudge(ms),
        }
    }

    pub fn nudging(&self) -> bool {
        match self.deck() {
            Some(d) => d.nudging(),
            None => self.engine.nudging(),
        }
    }

    pub fn realign(&self, id: &str, ms: u64, when: Instant) {
        match self.deck() {
            Some(d) => d.realign(id, ms, when),
            None => self.engine.realign(id, ms, when),
        }
    }

    /// How late the last synced start was heard; the services' players don't say.
    pub fn start_late(&self) -> Duration {
        match self.deck() {
            Some(_) => Duration::ZERO,
            None => self.engine.start_late(),
        }
    }

    /// How exactly it can say where it is and go where it's told (ms). Apple's player can run a
    /// hair fast or slow; every move of Spotify's is a jump, so only a real gap is worth one.
    pub fn exact(&self) -> f64 {
        match self.on.get() {
            None => CLOSE_MS,
            Some(0) => 45.0,
            Some(_) => 15.0,
        }
    }

    /// Whether Ember's own engine has the song.
    pub fn own(&self) -> bool {
        self.on.get().is_none()
    }

    /// Whatever plays `id` gets the word; the one before goes quiet first.
    fn turn_to(&self, id: &str) {
        let on = deck_for(id);
        if self.on.get() != on {
            match self.deck() {
                Some(d) => d.stop(),
                None => self.engine.stop(),
            }
            self.on.set(on);
        }
    }

    // `Playback`'s own names, here as well: through `Deref` alone, a file without the trait at hand
    // would get the engine's, whichever has the song.
    pub fn play(&self, id: &str) {
        self.turn_to(id);
        match self.deck() {
            Some(d) => d.play(id),
            None => self.engine.play(id),
        }
    }

    pub fn set_next(&self, id: Option<&str>) {
        let id = id.filter(|id| self.current(id));
        match self.deck() {
            Some(d) => d.set_next(id),
            None => self.engine.set_next(id),
        }
    }

    pub fn seek(&self, ms: u64) {
        match self.deck() {
            Some(d) => d.seek(ms),
            None => self.engine.seek(ms),
        }
    }

    pub fn position(&self) -> Option<Position> {
        match self.deck() {
            Some(d) => d.position(),
            None => self.engine.position(),
        }
    }
}

impl Playback for Output {
    fn play(&self, id: &str) {
        Output::play(self, id);
    }

    fn set_next(&self, id: Option<&str>) {
        Output::set_next(self, id);
    }

    fn seek(&self, ms: u64) {
        Output::seek(self, ms);
    }

    fn position(&self) -> Option<Position> {
        Output::position(self)
    }
}
