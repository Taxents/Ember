//! Listen Along with a service's own player: starts at a moment given ahead, the next song at its
//! time, and coming back into step, as Ember's engine does them (see `music_core::audio::engine`).
//! The page does the timing (`timed.js`); it can't be to the frame, but it learns how long its
//! player takes.

use super::{Deck, Heard, Inner, State};
use music_core::audio::{Event, Timing};
use serde_json::json;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub(crate) const PAGE: &str = include_str!("timed.js");

/// A start being prepared, or ready and waiting for its time.
pub(crate) struct Cue {
    pub ms: u64,
    pub when: Option<Instant>,
    pub ready: bool,
    /// Of the song that was already playing.
    pub again: bool,
    pub duration_ms: Option<u64>,
}

/// The clock the page is told times on: ms since the first look at it.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    // Times shortly before the first look are times too.
    *EPOCH.get_or_init(|| {
        let now = Instant::now();
        now.checked_sub(Duration::from_secs(60)).unwrap_or(now)
    })
}

pub(crate) fn ms(t: Instant) -> f64 {
    t.saturating_duration_since(epoch()).as_secs_f64() * 1000.0
}

pub(crate) fn instant(ms: f64) -> Instant {
    let d = Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default();
    epoch() + d.min(Duration::from_secs(1 << 32))
}

impl Inner {
    /// Gets `id` ready from `ms`, to be heard from `when` (`None`: held until it's known).
    pub(crate) fn cue(self: &Arc<Self>, st: &mut State, id: &str, ms: u64, when: Option<Instant>) {
        let again = st.heard.as_ref().filter(|h| h.id == id);
        st.cue = Some(Cue {
            ms,
            when,
            ready: false,
            again: again.is_some() || st.cue.as_ref().is_some_and(|c| c.again && st.is(id)),
            duration_ms: again.and_then(|h| h.duration_ms),
        });
        st.id = Some(id.to_string());
        (st.next, st.heard) = (None, None);
        (st.paused, st.moving, st.from) = (false, false, ms);
        if when.is_none() {
            let _ = self.events.send(Event::Cueing { id: id.into(), ms });
        }
        self.tell(st, super::start);
    }

    /// The page has it ready.
    pub(crate) fn cued(&self, st: &mut State) {
        let (Some(c), Some(id)) = (&mut st.cue, &st.id) else {
            return;
        };
        c.ready = true;
        if st.paused {
            return;
        }
        match c.when {
            Some(_) => st.go(),
            None => {
                let _ = self.events.send(Event::Cued { id: id.clone() });
            }
        }
    }
}

impl State {
    fn is(&self, id: &str) -> bool {
        self.id.as_deref() == Some(id)
    }

    /// Lets a ready start go at its time.
    fn go(&mut self) {
        if let Some(Cue {
            ms: from,
            when: Some(at),
            ready: true,
            ..
        }) = self.cue
        {
            self.moving = true;
            self.post(json!({ "op": "go", "ms": from, "at": ms(at) }));
        }
    }

    fn align(&mut self, to: f64, at: Instant) {
        if self.up() && self.heard.is_some() {
            self.moving = true;
            self.post(json!({ "op": "align", "ms": to, "at": ms(at) }));
        }
    }
}

impl Deck {
    /// Every start waits for a time from now on, or none does any more.
    pub fn set_synced(&self, on: bool) {
        let mut st = self.inner.st.lock().unwrap();
        if st.synced == on {
            return;
        }
        (st.synced, st.moving) = (on, false);
        if st.up() {
            st.post(json!({ "op": "sync", "on": on }));
        }
        // One still waiting just plays.
        if !on
            && !st.paused
            && let Some(c) = st.cue.take()
        {
            st.from = c.ms;
            self.inner.tell(&mut st, super::start);
        }
    }

    /// Plays `id` from `ms`, heard from `when` (`None`: held until [`Deck::start_at`]).
    pub fn cue(&self, id: &str, ms: u64, when: Option<Instant>) {
        let mut st = self.inner.st.lock().unwrap();
        self.inner.cue(&mut st, id, ms, when);
    }

    /// A held start is heard from `when`.
    pub fn start_at(&self, when: Instant) {
        let mut st = self.inner.st.lock().unwrap();
        if st.paused {
            return;
        }
        if let Some(c) = &mut st.cue {
            c.when = Some(when);
            st.go();
        }
    }

    /// The next song `id` starts at `when`.
    pub fn set_next_at(&self, id: &str, when: Instant) {
        {
            let mut st = self.inner.st.lock().unwrap();
            if st.is(id)
                && let Some(c) = &mut st.cue
            {
                if c.when.is_none() {
                    c.when = Some(when);
                    st.go();
                }
                return;
            }
        }
        self.set_next(Some(id));
        let st = self.inner.st.lock().unwrap();
        if st.up() {
            st.post(json!({ "op": "due", "at": ms(when) }));
        }
    }

    /// What is heard when, as far as the player says.
    pub fn timing(&self) -> Option<Timing> {
        let st = self.inner.st.lock().unwrap();
        if let (Some(c), Some(id)) = (&st.cue, &st.id) {
            return Some(Timing {
                id: id.clone(),
                ms: c.ms as f64,
                at: Instant::now(),
                duration_ms: c.duration_ms,
                paused: st.paused,
                held: !st.paused,
            });
        }
        let h: &Heard = st.heard.as_ref()?;
        Some(Timing {
            id: h.id.clone(),
            ms: h.now(),
            at: Instant::now(),
            duration_ms: h.duration_ms,
            paused: st.paused,
            held: false,
        })
    }

    /// Moves what is heard `by` ms forward in the song (negative: back).
    pub fn nudge(&self, by: f64) {
        let mut st = self.inner.st.lock().unwrap();
        if let Some(ms) = st.heard.as_ref().map(Heard::now) {
            st.align(ms + by, Instant::now());
        }
    }

    /// It's being brought into step.
    pub fn nudging(&self) -> bool {
        self.inner.st.lock().unwrap().moving
    }

    /// The song playing goes on so that `ms` is heard at `when`.
    pub fn realign(&self, id: &str, ms: u64, when: Instant) {
        let mut st = self.inner.st.lock().unwrap();
        if st.heard.as_ref().is_some_and(|h| h.id == id) {
            st.align(ms as f64, when);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Kind;
    use crate::tests::{deck, says, told};

    #[test]
    fn a_start_waits_for_its_time() {
        let (d, rx) = deck();
        d.set_synced(true);
        assert_eq!(told(&rx), [json!({"op": "sync", "on": true})]);
        d.play("apple:song:1");
        assert_eq!(told(&rx), [json!({"op": "cue", "id": "1", "ms": 0})]);
        assert!(matches!(
            d.events().try_recv(),
            Ok(Event::Cueing { ms: 0, .. })
        ));
        assert!(d.timing().unwrap().held);
        says(&d, json!({"e": "cued", "id": "1"}));
        assert!(matches!(d.events().try_recv(), Ok(Event::Cued { id }) if id == "apple:song:1"));
        assert!(told(&rx).is_empty(), "nothing is let go without a time");
        let when = Instant::now() + Duration::from_millis(300);
        d.start_at(when);
        let go = &told(&rx)[0];
        assert_eq!(
            (go["op"].as_str(), go["ms"].as_u64()),
            (Some("go"), Some(0))
        );
        assert!((go["at"].as_f64().unwrap() - ms(when)).abs() < 0.01);
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        assert!(matches!(d.events().try_recv(), Ok(Event::Started { .. })));
        // Where it is comes with when that was.
        let at = Instant::now() - Duration::from_millis(500);
        says(
            &d,
            json!({"e": "state", "id": "1", "ms": 1000.0, "at": ms(at), "playing": true,
                   "moving": false, "duration": 200_000}),
        );
        let t = d.timing().unwrap();
        assert!((t.ms_at(at) - 1000.0).abs() < 1.0, "{t:?}");
        assert!(!t.held && !d.nudging());
        d.nudge(40.0);
        let a = &told(&rx)[0];
        assert_eq!(a["op"], "align");
        assert!((a["ms"].as_f64().unwrap() - 1540.0).abs() < 20.0, "{a}");
        assert!(d.nudging());
    }

    #[test]
    fn a_jump_in_the_same_song_is_a_start_but_no_news() {
        let (d, rx) = deck();
        d.set_synced(true);
        d.cue("apple:song:1", 0, Some(Instant::now()));
        says(&d, json!({"e": "cued", "id": "1"}));
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        while d.events().try_recv().is_ok() {}
        told(&rx);
        d.seek(60_000);
        assert_eq!(told(&rx), [json!({"op": "cue", "id": "1", "ms": 60_000})]);
        assert!(matches!(
            d.events().try_recv(),
            Ok(Event::Cueing { ms: 60_000, .. })
        ));
        assert_eq!(d.position().unwrap().duration_ms, Some(200_000));
        d.start_at(Instant::now());
        says(&d, json!({"e": "cued", "id": "1"}));
        assert_eq!(told(&rx)[0]["op"], "go");
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        assert!(d.events().try_recv().is_err());
        assert!(d.position().unwrap().ms >= 60_000);
    }

    #[test]
    fn leaving_while_a_start_waits_plays_it() {
        let (d, rx) = deck();
        d.set_synced(true);
        d.cue("apple:song:1", 5000, None);
        told(&rx);
        d.set_synced(false);
        assert_eq!(
            told(&rx),
            [
                json!({"op": "sync", "on": false}),
                json!({"op": "play", "ids": ["1"], "ms": 5000})
            ]
        );
        // Paused while waiting: goes on from there when told to.
        d.set_synced(true);
        d.cue("apple:song:1", 7000, None);
        d.pause();
        assert!(d.timing().unwrap().paused);
        d.start_at(Instant::now());
        says(&d, json!({"e": "cued", "id": "1"}));
        assert!(told(&rx).iter().all(|v| v["op"] != "go"));
    }

    #[test]
    fn the_next_song_has_its_time() {
        let (d, rx) = deck();
        d.set_synced(true);
        d.cue("apple:song:1", 0, Some(Instant::now()));
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        told(&rx);
        let when = Instant::now() + Duration::from_secs(100);
        d.set_next_at("apple:song:2", when);
        let t = told(&rx);
        assert_eq!(t[0], json!({"op": "next", "id": "2"}));
        assert_eq!(t[1]["op"], "due");
        assert!((t[1]["at"].as_f64().unwrap() - ms(when)).abs() < 0.01);
    }

    /// Apple's and Spotify's pages with a stand-in for the service, in the real hidden browser:
    /// how far from its time a start is really heard, and how far off the place it tells is.
    fn live(name: &'static str, page: &str, begin: &str, prefix: &str) {
        let page = page
            .replacen(
                "<script>",
                &format!("<script>{}</script><script>", include_str!("standin.js")),
                1,
            )
            .replace("document.head.append(s);", begin);
        assert!(page.contains(begin));
        let kind: &'static Kind = Box::leak(Box::new(Kind {
            name,
            page: Box::leak(page.into_boxed_str()),
            address: "https://ember.invalid/",
            profile: Box::leak(format!("ember-live-{name}").into_boxed_str()),
            failure: |e| music_core::Error::Unavailable(e.into()),
            outside: false,
        }));
        let d = Deck::new(kind, std::env::temp_dir());
        d.set_login(Box::new(|_| Ok(json!({"token": "t", "user": "u"}))));
        let (a, b, short) = (
            format!("{prefix}a"),
            format!("{prefix}b"),
            format!("{prefix}short"),
        );
        let wait = |what: fn(&Event) -> bool| {
            let until = Instant::now() + Duration::from_secs(20);
            while let Ok(e) = d.events().recv_deadline(until) {
                assert!(!matches!(e, Event::Failed { .. }), "{e:?}");
                if what(&e) {
                    return;
                }
            }
            panic!("{name}: it never came");
        };
        let nap = |ms| std::thread::sleep(Duration::from_millis(ms));
        // When sound was first heard after `from`, as another program hears it.
        let first: Arc<std::sync::Mutex<Option<Instant>>> = Arc::default();
        let ear = first.clone();
        let _ear = crate::meter::run(std::process::id(), move |l| {
            if l[0] > 0.002 {
                ear.lock().unwrap().get_or_insert_with(Instant::now);
            }
        });
        // How far ahead of plan it says it is: `ms` was due at `at`.
        let off = |ms: f64, at: Instant| {
            let now = Instant::now();
            d.timing().unwrap().ms_at(now) - (ms + (now - at).as_secs_f64() * 1000.0)
        };
        d.set_synced(true);
        let mut starts = Vec::new();
        for n in 0..4u64 {
            let from = 3000 * n;
            d.cue(&a, from, None);
            wait(|e| matches!(e, Event::Cued { .. }));
            nap(150);
            *first.lock().unwrap() = None;
            nap(100);
            assert!(
                first.lock().unwrap().is_none(),
                "{name}: heard while waiting"
            );
            let at = Instant::now() + Duration::from_millis(400);
            d.start_at(at);
            nap(1900);
            let heard = first.lock().unwrap().expect("no sound");
            let heard = heard.saturating_duration_since(at).as_secs_f64() * 1000.0
                - at.saturating_duration_since(heard).as_secs_f64() * 1000.0;
            starts.push((heard.round(), off(from as f64, at).round()));
        }
        println!("{name}: starts heard late by, told ahead by (ms): {starts:?}");
        // Out of step, a little and a lot.
        let mut moved = Vec::new();
        for by in [40.0, -400.0, 700.0] {
            let at = Instant::now();
            let ms = d.timing().unwrap().ms_at(at) + by;
            d.nudge(by);
            let until = at + Duration::from_secs(9);
            nap(300);
            while d.nudging() && Instant::now() < until {
                nap(50);
            }
            nap(500);
            moved.push(off(ms, at).round());
        }
        println!("{name}: after moving by 40, -400 and 700 ms, off by {moved:?}");
        // The next song at its time: this one ends 1.5 s sooner, then long after.
        let mut nexts = Vec::new();
        for (this, from, lasts) in [(&short, 9000, 6500), (&a, 5000, 4000)] {
            let at = Instant::now() + Duration::from_millis(3000);
            d.cue(this, from, Some(at));
            let next = at + Duration::from_millis(lasts);
            wait(|e| matches!(e, Event::Started { .. }));
            d.set_next_at(&b, next);
            wait(|e| matches!(e, Event::Started { .. }));
            nap(1500);
            assert_eq!(d.timing().unwrap().id, b);
            nexts.push(off(0.0, next).round());
        }
        println!("{name}: next songs off by {nexts:?}");
        d.stop();
        d.forget();
        assert!(
            starts[1..]
                .iter()
                .all(|(h, o)| h.abs() < 90.0 && o.abs() < 60.0)
        );
        assert!(moved.iter().all(|m| m.abs() < 80.0));
        assert!(nexts.iter().all(|m| m.abs() < 250.0));
    }

    #[test]
    #[ignore = "needs WebView2 and a sound device"]
    fn apple_starts_on_time() {
        let page = include_str!("../../apple/src/page.html");
        live("apple", page, "standInApple();", "apple:song:");
    }

    #[test]
    #[ignore = "needs WebView2 and a sound device"]
    fn spotify_starts_on_time() {
        let page = include_str!("../../spotify/src/page.html");
        live("spotify", page, "standInSpotify();", "spotify:track:");
    }
}
