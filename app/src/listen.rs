//! Listen Along: friends hear what the host plays, in sync.
//!
//! * The host's app runs the queue. Everyone else's mirrors it ([`Player::follower`]) and sends
//!   what they click to the host, who does it for everyone and notes who added which song.
//! * Every start is synced (the engine's synced mode): the host's engine says it is preparing a
//!   start (`Cueing`), everyone prepares the same song from the same point and says `Ready`,
//!   then the host picks a moment a little ahead and everyone starts at it, to the device frame.
//! * Song changes are timed in advance: the host works out when its song ends, and everyone
//!   starts the next one at that moment plus [`GAP`] (the silence absorbs how far the devices
//!   are apart by then).
//! * While a song plays the host says where it is ([`Beat`]). A listener that drifted, started
//!   late or missed some audio moves back into step ([`Follow`]): by running a hair fast or
//!   slow, or with a short crossfade when it is far off. The host's audio is never touched.
//! * Someone joining mid-song prepares the song a few seconds ahead of the host and starts
//!   exactly when the host gets there; nobody else hears a thing. Live radio can't be joined
//!   midway (everyone must decode the same bytes from the same point), so a join restarts the
//!   station for everyone.
//! * Radio: the host relays the station's own bytes and everyone decodes the same audio.
//! * A listener whose link drops keeps playing and rejoins by itself ("Reconnecting to …");
//!   the host takes it back in from the next song start.
//! * Everyone hears a song from their own service. Everything said names the host's songs; a
//!   listener on another service finds each one there shortly before it's due ([`Mine`]), and
//!   sits a song out that isn't there. What such a listener asks for is told by name, and the
//!   host finds it on its own. Spotify's and Apple's players are timed too, less exactly.
//! * What a listener sends is trusted no further than it must be: songs are taken by id (the
//!   host looks up the rest itself), queue edits name the song meant and the queue version they
//!   were made on, the restarts and requests a listener can cause are rate-limited, what they
//!   can add to the queue is capped, and the host times the round trips it waits on itself
//!   (see `together`).
//!
//! [`Player::follower`]: music_core::player::Player::follower

use crate::ear;
use crate::output::Output;
use crate::{App, Ui, with};
use music_core::audio::Event;
use music_core::audio::ear::Run;
use music_core::audio::follow::{Fix, Follow, JUMP_MS};
use music_core::player::Repeat;
use music_core::radio::{self, relay};
use music_core::service::Service;
use music_core::yt::model::{Named, Track};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, TimerMode, VecModel};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use together::{Guest, GuestEvent, Host, HostEvent, PeerId};

/// Silence between songs: room for how far apart the devices may be by then.
const GAP: Duration = Duration::from_millis(15);
/// The host says where it is every this many ticks, and every tick for this many after a start
/// or a join, so a late start is put right at once.
const BEAT_EVERY: u32 = 3;
const BEAT_BURST: u32 = 10;
/// Marks a [`Beat`] among the raw frames, where a station's epoch would be. Versions from before
/// beats take it for a station they don't have and ignore it.
const BEAT: u64 = u64::MAX;
/// Marks what the host heard ([`Run`]) among the raw frames, the same way.
const EAR: u64 = u64::MAX - 1;
/// This close to a song's end nothing is put right: the next start does.
const NEAR_END_MS: f64 = 3000.0;
/// Songs a listener on another service finds ahead of time, from the current one.
const FIND_AHEAD: usize = 4;
/// Tries before a song counts as not there, and the wait after one that failed.
const FIND_TRIES: u8 = 3;
const FIND_AGAIN: Duration = Duration::from_secs(3);
/// A song that can't follow the one before by itself is got ready this long before it's due.
const CUE_AHEAD: Duration = Duration::from_secs(4);
/// Songs a listener can ask for by name at once, and how many are found per round trip.
const MAX_NAMED: usize = 100;
const NAMED_CHUNK: usize = 4;
/// How far ahead a listener that is far off starts again.
const REALIGN_LEAD_MS: f64 = 400.0;
/// Closer than this it isn't moved while the sound may soon tell better how far.
const WAITS_MS: f64 = 50.0;
/// Someone joining prepares the song this far ahead of the host.
const JOIN_LEAD_MS: f64 = 4000.0;
const MAX_JOIN_LEAD_MS: f64 = 16_000.0;
/// …and this far when that was too short: by then it has the song and only moves in it.
const AGAIN_LEAD_MS: f64 = 2500.0;
/// The least time between saying when to start and starting.
const START_MARGIN: Duration = Duration::from_millis(250);
/// The most a listener's round trip adds to that: a slower one is started late and catches up
/// rather than holding everyone back.
const MAX_RTT_MARGIN: Duration = Duration::from_secs(2);
/// How long a start waits for everyone to be ready; whoever isn't joins it afterwards.
const READY_WAIT: Duration = Duration::from_secs(8);
/// Songs of the queue sent to listeners, from the current one.
const QUEUE_WINDOW: usize = 200;
/// A listener can have itself started again at most this often.
const RESYNC_EVERY: Duration = Duration::from_secs(10);
/// A start heard later than this is reported to the host.
const LATE: Duration = Duration::from_millis(30);
/// Songs new to the host waiting to be looked up, at most; more are left as they are.
const LOOKUPS: usize = 2000;
/// Songs looked up per round trip to the UI thread.
const LOOKUP_CHUNK: usize = 8;
/// Songs taken from one listener request, at most.
const MAX_IDS: usize = 500;
/// The longest a listener can make the queue by adding to it.
const MAX_QUEUE: usize = 5000;
/// Requests a listener can make at once, and how many more a second after that.
const REQUEST_BURST: f64 = 20.0;
const REQUEST_RATE: f64 = 2.0;
/// Network events reach the UI thread in batches, at most this often…
const BATCH_EVERY: Duration = Duration::from_millis(16);
/// …of at most this many, one at a time (the next waits until the last was handled).
const BATCH_MAX: usize = 256;
/// What a station new to the host is called until it's looked up.
const SOME_STATION: &str = "Radio station";

/// Tells sessions apart, so events of one that ended are dropped.
static SESSIONS: AtomicU64 = AtomicU64::new(0);

/// Host to listener.
#[derive(Serialize, Deserialize)]
pub enum Down {
    /// The queue from the current song on, who added each (empty: the host), and its modes.
    /// `ver` changes with every change; queue edits name the one they were made on.
    Queue {
        tracks: Vec<Track>,
        by: Vec<String>,
        shuffle: bool,
        repeat: u8,
        ver: u64,
    },
    Members(Vec<String>),
    /// Get `id` ready from `ms`, held, and say `Ready`.
    Prepare {
        seq: u64,
        id: String,
        ms: u64,
    },
    /// Start what `seq` prepared at this time (host clock, µs).
    Start {
        seq: u64,
        at: u64,
    },
    /// The song after this one starts at this time (host clock, µs; `None`: not known yet).
    Next {
        id: String,
        at: Option<u64>,
    },
    Pause,
    Stop,
    /// A station said what it plays.
    Title {
        id: String,
        title: String,
    },
    /// A station's bytes follow (raw frames: the epoch, 8 bytes little-endian, then bytes).
    RadioStart {
        epoch: u64,
        id: String,
        content_type: String,
        kbps: Option<u32>,
    },
    RadioEnd {
        epoch: u64,
    },
    /// A song asked for by name isn't on the host's service.
    Missing {
        title: String,
    },
}

/// Listener to host.
#[derive(Serialize, Deserialize)]
pub enum Up {
    /// The clock is in step with the host's: starts can be timed.
    Synced,
    /// Back after a dropped link and still playing along: count me in from the next start.
    InStep,
    Ready {
        seq: u64,
    },
    /// Start me again in step.
    Resync,
    /// The last start was heard this much late (µs).
    Report {
        offset_us: u64,
    },
    Request(Ask),
    /// Playing another copy of the songs: send what you hear, to compare. Only to a host whose
    /// beats say it can ([`Beat::ear`]).
    Ear,
}

/// Where the host is: `ms` into `id` is heard at `at` (host clock, µs).
#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Beat {
    id: String,
    ms: f64,
    at: u64,
    /// How exactly the host knows that (ms).
    #[serde(default)]
    within: f64,
    /// The host can say what it hears, when asked.
    #[serde(default)]
    ear: bool,
}

impl Beat {
    /// As a raw frame.
    fn frame(&self) -> Vec<u8> {
        let mut f = BEAT.to_le_bytes().to_vec();
        f.extend(serde_json::to_vec(self).unwrap_or_default());
        f
    }

    /// The beat in a raw frame, if that's what it is.
    fn parse(frame: &[u8]) -> Option<Beat> {
        serde_json::from_slice(frame.strip_prefix(&BEAT.to_le_bytes())?).ok()
    }
}

/// What a listener clicked, for the host to do (positions in the queue as shown here). Sent as
/// an [`Ask`].
pub enum Req {
    Toggle,
    Next,
    Previous,
    Seek(u64),
    Jump(usize),
    Play {
        tracks: Vec<Track>,
        start: Option<usize>,
        shuffle: Option<bool>,
    },
    Add {
        tracks: Vec<Track>,
        next: bool,
    },
    Remove(usize),
    Move(usize, usize),
    Shuffle(bool),
    Repeat(u8),
}

/// A [`Req`] as sent: songs by id only, and queue positions (in the queue as sent) with the id
/// of the song meant and the queue version they were seen in.
#[derive(Serialize, Deserialize)]
pub enum Ask {
    Toggle,
    Next,
    Previous,
    Seek(u64),
    Jump {
        at: usize,
        id: String,
        ver: u64,
    },
    Play {
        ids: Vec<String>,
        start: Option<usize>,
        shuffle: Option<bool>,
    },
    Add {
        ids: Vec<String>,
        next: bool,
    },
    Remove {
        at: usize,
        id: String,
        ver: u64,
    },
    Move {
        from: usize,
        to: usize,
        id: String,
        ver: u64,
    },
    Shuffle(bool),
    Repeat(u8),
    /// Songs of another service, for the host to find on its own.
    Named {
        songs: Vec<Wanted>,
        how: How,
    },
}

/// What to do with songs asked for by name.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub enum How {
    Play {
        start: Option<usize>,
        shuffle: Option<bool>,
    },
    Next,
    Last,
}

/// A song by name. It is only ever searched for: what plays is what the host's service has.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Wanted {
    title: String,
    artists: Vec<String>,
    album: String,
    ms: Option<u64>,
    explicit: bool,
}

impl Wanted {
    fn of(t: &Track) -> Wanted {
        Wanted {
            title: t.title.clone(),
            artists: t.artists.iter().map(|a| a.name.clone()).collect(),
            album: t.album.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
            ms: t.duration_ms,
            explicit: t.explicit,
        }
    }

    /// As something to look for; nothing a listener sends is longer than a name should be.
    fn track(self) -> Track {
        let short = |s: String| s.chars().take(200).collect::<String>();
        let named = |s: String| Named {
            name: short(s),
            id: None,
        };
        Track {
            title: short(self.title),
            artists: self.artists.into_iter().take(8).map(named).collect(),
            album: Some(named(self.album)).filter(|a| !a.name.is_empty()),
            duration_ms: self.ms,
            explicit: self.explicit,
            ..Default::default()
        }
    }
}

/// Songs asked for by name, being found.
struct Finding {
    /// Tells it from one that replaced it.
    n: u64,
    peer: PeerId,
    by: String,
    left: VecDeque<Wanted>,
    how: How,
}

/// The host's song on a listener's own service.
#[derive(Clone, PartialEq, Debug)]
enum Mine {
    Asked,
    Here(String),
    Nowhere,
    /// Looking for it went wrong this often; again from then on.
    Failed(u8, Instant),
}

/// What a listener can do about one of the host's songs.
#[derive(PartialEq, Debug)]
enum Heard {
    Here(String),
    Wait,
    Nowhere,
}

/// Whether `id` is the same song for everyone on `service`: one in someone's own Apple Music
/// library isn't.
fn shared(service: Service, id: &str) -> bool {
    let library = |raw: &str| raw.starts_with("i.") || raw.starts_with("l.");
    plays_on(service, id) && !id.strip_prefix("apple:song:").is_some_and(library)
}

/// `id` of the host's, given what was found so far.
fn heard_as(mine: &HashMap<String, Mine>, service: Service, id: &str) -> Heard {
    match mine.get(id) {
        Some(Mine::Here(own)) => Heard::Here(own.clone()),
        Some(Mine::Nowhere) => Heard::Nowhere,
        None if shared(service, id) => Heard::Here(id.to_string()),
        _ => Heard::Wait,
    }
}

struct Member {
    peer: PeerId,
    name: String,
    /// Its clock is in step: it takes part in starts.
    synced: bool,
    /// The last start it was asked to prepare: the only `Ready` it may answer.
    issued: Option<u64>,
    /// How far ahead it gets a song ready when it joins; more after each time too short.
    lead: f64,
    /// It wants to know what the host hears.
    ear: bool,
    /// When it last had itself started again.
    resynced: Option<Instant>,
    /// What it may still ask for.
    asks: Allowance,
}

/// A request budget: [`REQUEST_BURST`] at once, refilled at [`REQUEST_RATE`] a second.
struct Allowance {
    left: f64,
    at: Instant,
}

impl Allowance {
    fn new(now: Instant) -> Self {
        Self {
            left: REQUEST_BURST,
            at: now,
        }
    }

    /// Spends one request, if there is one left.
    fn take(&mut self, now: Instant) -> bool {
        let refill = now.saturating_duration_since(self.at).as_secs_f64() * REQUEST_RATE;
        self.left = (self.left + refill).min(REQUEST_BURST);
        self.at = now;
        let ok = self.left >= 1.0;
        if ok {
            self.left -= 1.0;
        }
        ok
    }
}

/// A start everyone gets ready for.
struct Barrier {
    seq: u64,
    id: String,
    waiting: HashSet<PeerId>,
    /// The host's own engine is ready.
    ready: bool,
    until: Instant,
}

pub struct Hosting {
    session: u64,
    link: Host<Up, Down>,
    members: Vec<Member>,
    seq: u64,
    barrier: Option<Barrier>,
    /// Joins being prepared: seq → (who, the position they start from).
    joins: HashMap<u64, (PeerId, f64)>,
    /// The next song's start as last said.
    next_sent: Option<(String, Instant)>,
    /// Who added which song (by video id).
    by: HashMap<String, String>,
    /// Play-order position of the first song sent in the queue.
    window_from: usize,
    /// The queue's version, as last sent.
    ver: u64,
    /// Songs listeners added that are waiting to be looked up or being looked up.
    looking_up: HashSet<String>,
    /// Those waiting, in order.
    backlog: VecDeque<String>,
    /// A lookup is under way.
    lookup_busy: bool,
    /// Ticks since the last start or join (see [`BEAT_EVERY`]).
    beats: u32,
    /// Songs asked for by name, one request after the other.
    finding: VecDeque<Finding>,
    find_busy: bool,
    finds: u64,
    /// What this computer plays, while a listener wants it.
    ear: Option<ear::Own>,
}

pub struct Listening {
    session: u64,
    link: Guest<Up, Down>,
    connected: bool,
    /// The link dropped and is being dialed again.
    reconnecting: bool,
    host: String,
    members: Vec<String>,
    /// The start being prepared, and when it starts once said (host µs).
    prepared: Option<u64>,
    start: Option<(u64, u64)>,
    /// The next song and its start (host µs), waiting for the clock.
    next: Option<(String, u64)>,
    by: Vec<String>,
    relay: Option<(u64, relay::Relay)>,
    clock: bool,
    /// The queue's version, as last received.
    ver: u64,
    /// A start was timed for then: how late it was heard is checked a little after.
    started: Option<Instant>,
    follow: Follow,
    /// The host's songs as the queue shows them, by the host's ids.
    order: Vec<String>,
    /// The host's songs here, where they aren't simply the same.
    mine: HashMap<String, Mine>,
    /// A start to prepare as soon as its song is found.
    cue: Option<(String, u64)>,
    /// The song couldn't be played: when to ask the host to be brought in again.
    lost: Option<Instant>,
    /// When the next song starts, to end one that runs longer here.
    ends: Option<Instant>,
    /// The start being prepared is due this much after the host's: this copy begins later.
    after: Duration,
    /// Comparing what's heard here with what the host hears, once a song isn't the same.
    both: Option<ear::Both>,
}

pub enum Session {
    Hosting(Box<Hosting>),
    Listening(Box<Listening>),
}

/// Microseconds on this machine's session clock at `t`.
fn us_of(t: Instant) -> u64 {
    let (now, us) = (Instant::now(), together::now_us());
    if t >= now {
        us + (t - now).as_micros() as u64
    } else {
        us.saturating_sub((now - t).as_micros() as u64)
    }
}

/// `t`, `ms` sooner.
fn earlier(t: Instant, ms: f64) -> Instant {
    let by = Duration::from_secs_f64(ms.abs() / 1000.0);
    if ms > 0.0 {
        t.checked_sub(by).unwrap_or(t)
    } else {
        t + by
    }
}

/// `id`, playing `behind` ms behind the host's `b` (heard here at `at`), goes to where that is.
fn step(engine: &Output, id: &str, b: &Beat, at: Instant, behind: f64) {
    if behind.abs() <= JUMP_MS {
        log::info!("together: {behind:.1} ms behind, moving into step");
        return engine.nudge(behind);
    }
    let ms = t_at(at, b.ms)(Instant::now()) + REALIGN_LEAD_MS;
    let when = at + Duration::from_secs_f64((ms.floor() - b.ms).max(0.0) / 1000.0);
    log::info!("together: {behind:.0} ms behind, starting again in step");
    engine.realign(id, ms as u64, when);
}

/// Where a song is at any time, given that it is at `ms` at `at`.
fn t_at(at: Instant, ms: f64) -> impl Fn(Instant) -> f64 {
    move |now| {
        if now >= at {
            ms + (now - at).as_secs_f64() * 1000.0
        } else {
            ms - (at - now).as_secs_f64() * 1000.0
        }
    }
}

/// How far ahead a start is set when the slowest one to tell has this round trip.
fn start_margin(rtt_us: Option<u64>) -> Duration {
    START_MARGIN + Duration::from_micros(rtt_us.unwrap_or(0)).min(MAX_RTT_MARGIN)
}

fn repeat_code(r: Repeat) -> u8 {
    match r {
        Repeat::Off => 0,
        Repeat::All => 1,
        Repeat::One => 2,
    }
}

fn repeat_of(r: u8) -> Repeat {
    match r {
        1 => Repeat::All,
        2 => Repeat::One,
        _ => Repeat::Off,
    }
}

/// A song id a listener may name: a YouTube video id, a Spotify or Apple Music track or a station.
fn playable_id(id: &str) -> bool {
    let plain = |s: &str, len: usize| {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let number = |s: &str| (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    radio::is_station(id)
        || match (
            id.strip_prefix("spotify:track:"),
            id.strip_prefix("apple:song:"),
        ) {
            (Some(raw), _) => plain(raw, 22),
            (_, Some(raw)) => number(raw),
            _ => plain(id, 11),
        }
}

/// Whether a song plays on `service` (stations play on any).
fn plays_on(service: Service, id: &str) -> bool {
    radio::is_station(id) || Service::of(id) == service
}

/// The play-order position a listener meant: `at` in the queue window starting at `from`, if
/// it was seen in version `seen` (the current one, `ver`) and holds `id` there.
fn place(order: &[&str], from: usize, ver: u64, at: usize, id: &str, seen: u64) -> Option<usize> {
    let pos = from.checked_add(at)?;
    (seen == ver && order.get(pos) == Some(&id)).then_some(pos)
}

/// Delivers a session's network events to the UI thread until it ends: in batches of at most
/// [`BATCH_MAX`], at most one per [`BATCH_EVERY`] and one at a time, each dropped once
/// `session` is no longer the one running. Waiting for the UI leaves the rest in the bounded
/// channel, which slows the network side down rather than piling work onto the UI thread.
fn forward<E: Send + 'static>(
    rx: crossbeam_channel::Receiver<E>,
    session: u64,
    f: fn(&mut App, E),
) {
    std::thread::Builder::new()
        .name("together-events".into())
        .spawn(move || {
            let (done_tx, done) = crossbeam_channel::bounded::<()>(1);
            let mut last: Option<Instant> = None;
            while let Ok(first) = rx.recv() {
                if let Some(wait) =
                    last.map(|l| (l + BATCH_EVERY).saturating_duration_since(Instant::now()))
                {
                    std::thread::sleep(wait);
                }
                let mut batch = vec![first];
                batch.extend(rx.try_iter().take(BATCH_MAX - 1));
                last = Some(Instant::now());
                let done_tx = done_tx.clone();
                let sent = slint::invoke_from_event_loop(move || {
                    with(|a| {
                        for e in batch {
                            if a.together_session() != Some(session) {
                                return;
                            }
                            f(a, e);
                        }
                    });
                    let _ = done_tx.try_send(());
                });
                if sent.is_err() {
                    break; // the event loop is gone
                }
                // Bounded, in case the UI never gets to it (it is quitting).
                let _ = done.recv_timeout(Duration::from_secs(1));
            }
        })
        .expect("spawn");
}

/// A song or station new to the host, until it's looked up.
fn placeholder(id: String) -> Track {
    let title = if radio::is_station(&id) {
        SOME_STATION.to_string()
    } else {
        String::new()
    };
    Track {
        video_id: id,
        title,
        ..Default::default()
    }
}

fn open_session(name: &str) -> Result<Host<Up, Down>, together::Error> {
    #[cfg(debug_assertions)]
    if crate::rehearsal::on() {
        return Host::start_local(name);
    }
    Host::start(name)
}

fn join_session(code: &str, name: &str) -> Result<Guest<Up, Down>, together::Error> {
    #[cfg(debug_assertions)]
    if crate::rehearsal::on() {
        return Guest::join_local(code, name);
    }
    let code = together::parse_code(code).ok_or(together::Error::InvalidCode)?;
    Guest::join(&code, name)
}

impl App {
    /// The rehearsal's own invite code.
    #[cfg(debug_assertions)]
    pub(crate) fn rehearsal_code(&self) -> Option<String> {
        match &self.together {
            Some(Session::Hosting(h)) => h.link.local_code(),
            _ => None,
        }
    }

    /// Hosting: how many listeners are ready to play along.
    #[cfg(debug_assertions)]
    pub(crate) fn rehearsal_guests(&self) -> usize {
        match &self.together {
            Some(Session::Hosting(h)) => h.members.iter().filter(|m| m.synced).count(),
            _ => 0,
        }
    }

    pub(crate) fn hosting(&self) -> bool {
        matches!(self.together, Some(Session::Hosting(_)))
    }

    pub(crate) fn listening(&self) -> bool {
        matches!(self.together, Some(Session::Listening(_)))
    }

    fn together_session(&self) -> Option<u64> {
        match &self.together {
            Some(Session::Hosting(h)) => Some(h.session),
            Some(Session::Listening(l)) => Some(l.session),
            None => None,
        }
    }

    /// Listening along: sends what was clicked to the host (true) instead of doing it here.
    pub(crate) fn ask_host(&mut self, r: Req) -> bool {
        let Some(Session::Listening(l)) = &self.together else {
            return false;
        };
        if l.reconnecting {
            let msg = format!("Not connected to {} right now", l.host);
            self.notify(msg);
            return true;
        }
        let ver = l.ver;
        let id_at = |at: usize| l.order.get(at).cloned();
        // The host knows this service's songs by id only if it's on it as well.
        let service = self.client.service();
        let same = l
            .order
            .iter()
            .find(|id| !radio::is_station(id))
            .is_some_and(|id| Service::of(id) == service);
        let by_id = |v: &[Track]| {
            v.iter()
                .all(|t| radio::is_station(&t.video_id) || same && shared(service, &t.video_id))
        };
        let named = |v: &[Track]| v.iter().map(Wanted::of).take(MAX_NAMED).collect();
        let ask = match r {
            Req::Toggle => Ask::Toggle,
            Req::Next => Ask::Next,
            Req::Previous => Ask::Previous,
            Req::Seek(ms) => Ask::Seek(ms),
            Req::Shuffle(on) => Ask::Shuffle(on),
            Req::Repeat(r) => Ask::Repeat(r),
            Req::Play {
                tracks,
                start,
                shuffle,
            } if !by_id(&tracks) => {
                // From the one meant on, as only so many can be looked for.
                let from = start.unwrap_or(0).min(tracks.len());
                Ask::Named {
                    songs: named(&tracks[from..]),
                    how: How::Play {
                        start: start.map(|_| 0),
                        shuffle,
                    },
                }
            }
            Req::Add { tracks, next } if !by_id(&tracks) => Ask::Named {
                songs: named(&tracks),
                how: if next { How::Next } else { How::Last },
            },
            Req::Play {
                tracks,
                start,
                shuffle,
            } => Ask::Play {
                ids: tracks.into_iter().map(|t| t.video_id).collect(),
                start,
                shuffle,
            },
            Req::Add { tracks, next } => Ask::Add {
                ids: tracks.into_iter().map(|t| t.video_id).collect(),
                next,
            },
            Req::Jump(at) => match id_at(at) {
                Some(id) => Ask::Jump { at, id, ver },
                None => return true,
            },
            Req::Remove(at) => match id_at(at) {
                Some(id) => Ask::Remove { at, id, ver },
                None => return true,
            },
            Req::Move(from, to) => match id_at(from) {
                Some(id) => Ask::Move { from, to, id, ver },
                None => return true,
            },
        };
        l.link.send(&Up::Request(ask));
        true
    }

    // ---- starting and ending ----------------------------------------------------------------

    pub(crate) fn together_start(&mut self) {
        if self.together.is_some() {
            return;
        }
        let link = match open_session(&self.together_name()) {
            Ok(h) => h,
            Err(e) => {
                log::warn!("together: {e}");
                return self.together_status("Couldn't start a session");
            }
        };
        let code = link.code();
        let session = SESSIONS.fetch_add(1, Ordering::Relaxed) + 1;
        forward(link.events().clone(), session, App::host_event);
        // Stations opened from now on are relayed to everyone.
        let tap_link = link.clone();
        relay::set_tap(Some(Arc::new(move |e: relay::TapEvent| match e {
            relay::TapEvent::Start {
                epoch,
                id,
                content_type,
                kbps,
            } => tap_link.broadcast(&Down::RadioStart {
                epoch,
                id: id.to_string(),
                content_type: content_type.to_string(),
                kbps,
            }),
            relay::TapEvent::Data { epoch, bytes } => {
                let mut f = Vec::with_capacity(8 + bytes.len());
                f.extend_from_slice(&epoch.to_le_bytes());
                f.extend_from_slice(bytes);
                tap_link.broadcast_raw(&f);
            }
            relay::TapEvent::End { epoch } => tap_link.broadcast(&Down::RadioEnd { epoch }),
        })));
        self.player.engine.set_synced(true);
        self.together = Some(Session::Hosting(Box::new(Hosting {
            session,
            link,
            members: Vec::new(),
            seq: 0,
            barrier: None,
            joins: HashMap::new(),
            next_sent: None,
            by: HashMap::new(),
            window_from: 0,
            ver: 0,
            looking_up: HashSet::new(),
            backlog: VecDeque::new(),
            lookup_busy: false,
            beats: 0,
            finding: VecDeque::new(),
            find_busy: false,
            finds: 0,
            ear: None,
        })));
        self.together_copy_code(&code);
        self.together_copied();
        self.together_timer_on();
        self.show_together();
    }

    pub(crate) fn together_join(&mut self, code: &str) {
        if self.together.is_some() {
            return;
        }
        let link = match join_session(code, &self.together_name()) {
            Err(together::Error::InvalidCode) => {
                return self.together_status("That isn't an invite code");
            }
            Ok(g) => g,
            Err(e) => {
                log::warn!("together: {e}");
                return self.together_status("Couldn't reach the host");
            }
        };
        let session = SESSIONS.fetch_add(1, Ordering::Relaxed) + 1;
        forward(link.events().clone(), session, App::guest_event);
        self.together = Some(Session::Listening(Box::new(Listening {
            session,
            link,
            connected: false,
            reconnecting: false,
            host: String::new(),
            members: Vec::new(),
            prepared: None,
            start: None,
            next: None,
            by: Vec::new(),
            relay: None,
            clock: false,
            ver: 0,
            started: None,
            follow: Follow::default(),
            order: Vec::new(),
            mine: HashMap::new(),
            cue: None,
            lost: None,
            ends: None,
            after: Duration::ZERO,
            both: None,
        })));
        self.together_status("");
        self.show_together();
    }

    /// Ends hosting or listening (`why`: said in the panel).
    pub(crate) fn together_leave(&mut self, why: &str) {
        let Some(s) = self.together.take() else {
            return;
        };
        self.together_timer.stop();
        match &s {
            Session::Hosting(_) => {
                relay::set_tap(None);
                // Carry on playing as before.
                self.player.engine.set_synced(false);
            }
            // Never got in: what plays here has nothing to do with it.
            Session::Listening(l) if !l.connected => {}
            Session::Listening(_) => {
                relay::clear_relays();
                let at = self.player.engine.position().map_or(0, |p| p.ms);
                self.player.engine.stop();
                self.player.engine.set_synced(false);
                self.player.follower = false;
                self.keep_heard();
                // Stopped where it was: playing goes on from there.
                self.resume_at = Some(at);
                self.queue_changed();
                self.show_now_playing(false);
            }
        }
        // Closing tells the other side and waits for that (up to ~1.5 s): not on this thread.
        let _ = std::thread::Builder::new()
            .name("together-close".into())
            .spawn(move || drop(s));
        self.together_status(why);
        self.show_together();
    }

    /// The host's queue is this app's own now: what can't be played here goes.
    fn keep_heard(&mut self) {
        let service = self.client.service();
        let (ids, at) = self.player.up_next();
        let here = |id: &&&str| shared(service, id);
        let before = ids.iter().take(at).filter(here).count();
        let ids = ids.iter().filter(here).map(|id| id.to_string()).collect();
        self.player.restore(ids, before);
    }

    pub(crate) fn together_resync(&mut self) {
        if let Some(Session::Listening(l)) = &self.together {
            l.link.send(&Up::Resync);
        }
    }

    pub(crate) fn together_copy(&mut self) {
        if let Some(Session::Hosting(h)) = &self.together {
            let code = h.link.code();
            self.together_copy_code(&code);
            self.together_copied();
        }
    }

    fn together_copy_code(&self, code: &str) {
        if let Some(hwnd) = self.hwnd {
            crate::platform::copy_text(hwnd, code);
        }
    }

    /// The Copy button says "Copied" for a moment.
    fn together_copied(&self) {
        self.ui().global::<Ui>().set_together_copied(true);
        slint::Timer::single_shot(Duration::from_millis(1500), || {
            with(|a| a.ui().global::<Ui>().set_together_copied(false));
        });
    }

    /// The panel opened: an invite code on the clipboard is offered.
    pub(crate) fn together_opened(&mut self) {
        let found = self
            .hwnd
            .and_then(crate::platform::paste_text)
            .and_then(|t| together::parse_code(&t))
            .filter(|c| match &self.together {
                Some(Session::Hosting(h)) => *c != h.link.code(),
                _ => true,
            })
            .unwrap_or_default();
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_together_copied(false);
        g.set_together_found(found.into());
        g.set_together_name(self.together_name().into());
    }

    /// The name friends see: the one you gave, else your YouTube account's, else the made-up
    /// "Ember listener N" (which counts as not given once you're signed in).
    pub(crate) fn together_name(&self) -> String {
        let own = self.settings.together_name.trim();
        let made_up = own.is_empty() || crate::settings::is_default_name(own);
        match &self.account {
            Some(acc) if made_up && !acc.name.trim().is_empty() => acc.name.trim().to_string(),
            _ if own.is_empty() => crate::settings::default_name(),
            _ => own.to_string(),
        }
    }

    fn together_status(&self, s: &str) {
        self.ui().global::<Ui>().set_together_status(s.into());
    }

    fn together_timer_on(&mut self) {
        self.together_timer
            .start(TimerMode::Repeated, Duration::from_millis(200), || {
                with(|a| a.together_tick());
            });
    }

    /// The panel and the bar button.
    pub(crate) fn show_together(&self) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        let (state, host, members): (i32, String, Vec<String>) = match &self.together {
            None => (0, String::new(), Vec::new()),
            Some(Session::Hosting(h)) => (
                2,
                String::new(),
                std::iter::once(format!("{} (you)", self.together_name()))
                    .chain(h.members.iter().map(|m| m.name.clone()))
                    .collect(),
            ),
            Some(Session::Listening(l)) if !l.connected => (1, String::new(), Vec::new()),
            Some(Session::Listening(l)) if l.reconnecting => (4, l.host.clone(), l.members.clone()),
            Some(Session::Listening(l)) => (3, l.host.clone(), l.members.clone()),
        };
        g.set_together_state(state);
        g.set_together_host(host.into());
        g.set_together_code(match &self.together {
            Some(Session::Hosting(h)) => h.link.code().into(),
            _ => SharedString::new(),
        });
        let members: Vec<SharedString> = members.into_iter().map(Into::into).collect();
        g.set_together_members(ModelRc::new(VecModel::from(members)));
    }

    /// Who added the queue's songs, for its rows ("" the host or nobody), by play-order index
    /// from the current song.
    pub(crate) fn added_by(&self, id: &str, i: usize) -> Option<String> {
        match &self.together {
            Some(Session::Hosting(h)) => h.by.get(id).cloned(),
            Some(Session::Listening(l)) => l.by.get(i).filter(|s| !s.is_empty()).cloned(),
            None => None,
        }
    }

    // ---- hosting ----------------------------------------------------------------------------

    fn host_event(&mut self, e: HostEvent<Up>) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        match e {
            HostEvent::Joined { peer, name } => {
                log::info!("together: {name} joined");
                h.members.push(Member {
                    peer,
                    name,
                    synced: false,
                    issued: None,
                    lead: JOIN_LEAD_MS,
                    ear: false,
                    resynced: None,
                    asks: Allowance::new(Instant::now()),
                });
                self.send_members();
                self.send_queue(Some(peer));
                self.show_together();
            }
            HostEvent::Left { peer } => {
                h.members.retain(|m| m.peer != peer);
                if !h.members.iter().any(|m| m.ear) {
                    h.ear = None;
                }
                h.joins.retain(|_, (p, _)| *p != peer);
                if let Some(b) = &mut h.barrier {
                    b.waiting.remove(&peer);
                }
                self.send_members();
                self.show_together();
                self.try_start();
            }
            HostEvent::Failed(e) => {
                // The session itself still works: only who can reach it is in doubt.
                log::warn!("together: {e}");
                self.notify("Friends outside your network may not be able to join");
            }
            HostEvent::Msg { peer, msg } => {
                let Some(m) = h.members.iter_mut().find(|m| m.peer == peer) else {
                    return;
                };
                match msg {
                    Up::Synced if !m.synced => {
                        m.synced = true;
                        self.bring_in(peer);
                    }
                    // Once is enough; again is asking to be started again.
                    Up::Synced | Up::Resync => {
                        if m.resynced.is_some_and(|t| t.elapsed() < RESYNC_EVERY) {
                            log::info!("together: {} asked to resync too soon", m.name);
                            return;
                        }
                        log::info!("together: {} asked to resync", m.name);
                        m.resynced = Some(Instant::now());
                        self.bring_in(peer);
                    }
                    Up::InStep => {
                        // Back from a dropped link, still playing: in from the next start, and
                        // told when that is.
                        log::info!("together: {} is back", m.name);
                        m.synced = true;
                        h.next_sent = None;
                    }
                    Up::Ready { seq } => {
                        if m.issued != Some(seq) {
                            return; // not theirs to answer
                        }
                        m.issued = None;
                        if let Some(b) = h.barrier.as_mut().filter(|b| b.seq == seq) {
                            b.waiting.remove(&peer);
                            self.try_start();
                        } else if let Some((who, ms)) = h.joins.remove(&seq) {
                            self.start_join(seq, who, ms);
                        } else {
                            // Ready too late for its start: join what plays now.
                            self.bring_in(peer);
                        }
                    }
                    Up::Report { offset_us } => {
                        log::info!(
                            "together: {} heard the start {} ms late",
                            m.name,
                            offset_us / 1000
                        );
                    }
                    Up::Ear => {
                        m.ear = true;
                        h.ear.get_or_insert_with(|| ear::Own::new(us_of));
                    }
                    Up::Request(r) => {
                        if !m.asks.take(Instant::now()) {
                            log::info!("together: {} is asking too fast", m.name);
                            return;
                        }
                        let name = m.name.clone();
                        self.do_request(peer, r, &name);
                    }
                }
            }
        }
    }

    /// Gets a listener playing along with what plays now.
    fn bring_in(&mut self, peer: PeerId) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let Some(t) = self.player.engine.timing() else {
            return; // Nothing plays: the next start includes them.
        };
        if h.barrier.is_some() || t.held {
            return; // A start is being prepared: the next `Ready` round includes them.
        }
        if radio::is_station(&t.id) {
            // Nobody can join a station midway: start it again for everyone.
            self.player.play_current();
            return;
        }
        h.seq += 1;
        let seq = h.seq;
        let mut lead = JOIN_LEAD_MS;
        if let Some(m) = h.members.iter_mut().find(|m| m.peer == peer) {
            m.issued = Some(seq);
            lead = m.lead;
        }
        if t.paused {
            // Ready and held: the resume's start includes them.
            h.link.send(
                peer,
                &Down::Prepare {
                    seq,
                    id: t.id,
                    ms: t.ms as u64,
                },
            );
            return;
        }
        let ms = t.ms_at(Instant::now()) + lead;
        // It would be over by then: in from the next one, whose time they get.
        if t.duration_ms.is_some_and(|d| ms > d as f64) {
            h.next_sent = None;
            return;
        }
        h.joins.insert(seq, (peer, ms));
        h.link.send(
            peer,
            &Down::Prepare {
                seq,
                id: t.id,
                ms: ms as u64,
            },
        );
        h.next_sent = None;
    }

    /// A joining listener is ready from `ms`: they start when the host gets there.
    fn start_join(&mut self, seq: u64, peer: PeerId, ms: f64) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let Some(t) = self.player.engine.timing().filter(|t| !t.held && !t.paused) else {
            return;
        };
        let at = t.instant_of(ms.floor());
        if at < Instant::now() + start_margin(h.link.rtt_us(peer)) {
            // They took too long: again, further ahead.
            log::info!("together: join too slow, again");
            if let Some(m) = h.members.iter_mut().find(|m| m.peer == peer) {
                m.lead = if m.lead == JOIN_LEAD_MS {
                    AGAIN_LEAD_MS
                } else {
                    (m.lead * 1.6).min(MAX_JOIN_LEAD_MS)
                };
            }
            return self.bring_in(peer);
        }
        h.link.send(peer, &Down::Start { seq, at: us_of(at) });
        if let Some(m) = h.members.iter_mut().find(|m| m.peer == peer) {
            m.lead = JOIN_LEAD_MS;
        }
        // Their first beats come once they have started.
        h.beats = 0;
    }

    /// Everyone is ready (or the wait is over): start together a moment from now.
    fn try_start(&mut self) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let Some(b) = &h.barrier else { return };
        if !b.ready || !b.waiting.is_empty() && Instant::now() < b.until {
            return;
        }
        let rtt = h.members.iter().filter_map(|m| h.link.rtt_us(m.peer)).max();
        let at = Instant::now() + start_margin(rtt);
        let Some(b) = h.barrier.take() else { return };
        if !b.waiting.is_empty() {
            log::info!(
                "together: {} not ready, starting without them",
                b.waiting.len()
            );
        }
        self.player.engine.start_at(at);
        h.link.broadcast(&Down::Start {
            seq: b.seq,
            at: us_of(at),
        });
        h.next_sent = None;
        h.beats = 0;
        // Those not ready catch up once they are (their late `Ready` brings them in).
    }

    /// The host's engine is preparing a start: everyone prepares the same.
    fn host_cueing(&mut self, id: &str, ms: u64) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        h.seq += 1;
        h.joins.clear();
        h.next_sent = None;
        let waiting = h
            .members
            .iter()
            .filter(|m| m.synced)
            .map(|m| m.peer)
            .collect();
        for m in &mut h.members {
            m.issued = Some(h.seq);
        }
        h.barrier = Some(Barrier {
            seq: h.seq,
            id: id.to_string(),
            waiting,
            ready: false,
            until: Instant::now() + READY_WAIT,
        });
        h.link.broadcast(&Down::Prepare {
            seq: h.seq,
            id: id.to_string(),
            ms,
        });
    }

    /// Every 200 ms: a start that waited long enough, and the next song's time.
    fn together_tick(&mut self) {
        match &self.together {
            Some(Session::Hosting(_)) => {
                self.try_start();
                self.time_next();
                self.beat();
                self.send_heard();
            }
            Some(Session::Listening(_)) => self.listener_tick(),
            None => self.together_timer.stop(),
        }
    }

    /// Tells those with other copies of the songs what is heard here.
    fn send_heard(&mut self) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let Some(ear) = &h.ear else { return };
        for run in ear.take() {
            let mut f = EAR.to_le_bytes().to_vec();
            f.extend(run.pack());
            for m in h.members.iter().filter(|m| m.ear) {
                h.link.send_raw(m.peer, &f);
            }
        }
    }

    /// Tells everyone where this song is.
    fn beat(&mut self) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let Some(t) = self.player.engine.timing() else {
            return;
        };
        if t.held || t.paused || h.barrier.is_some() || h.members.is_empty() {
            return;
        }
        h.beats = h.beats.saturating_add(1);
        if h.beats > BEAT_BURST && !h.beats.is_multiple_of(BEAT_EVERY) {
            return;
        }
        let beat = Beat {
            id: t.id,
            ms: t.ms,
            at: us_of(t.at),
            within: self.player.engine.exact(),
            ear: true,
        };
        h.link.broadcast_raw(&beat.frame());
    }

    /// Listening: the host is at `b`; back into step with it if we aren't.
    fn follow_beat(&mut self, mut b: Beat) {
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        let engine = &self.player.engine;
        let (Some(at), Some(t)) = (l.link.host_to_local_us(b.at), engine.timing()) else {
            return l.follow.reset();
        };
        let near_end = t
            .duration_ms
            .is_some_and(|d| b.ms.max(t.ms) + NEAR_END_MS > d as f64);
        let ours = heard_as(&l.mine, self.client.service(), &b.id) == Heard::Here(t.id.clone());
        if !ours || t.held || t.paused || l.prepared.is_some() || near_end {
            return l.follow.reset();
        }
        let at = together::to_instant(at);
        if t.id != b.id {
            if l.both.is_none() && b.ear {
                l.both = Some(ear::Both::new(us_of));
                l.link.send(&Up::Ear);
            }
            if let Some(both) = &mut l.both {
                if engine.nudging() {
                    both.moved();
                } else {
                    both.said(&b.id, &t.id, b.ms - t.ms_at(at));
                    if both.look().is_some() {
                        // Put right at once, not once enough beats say so.
                        l.follow.reset();
                        b.ms += ear::shift(&b.id, &t.id);
                        let behind = b.ms - t.ms_at(at);
                        if behind.abs() > engine.exact() {
                            both.moved();
                            step(engine, &t.id, &b, at, behind);
                        }
                        return;
                    }
                }
            }
            b.ms += ear::shift(&b.id, &t.id);
            let near = (b.ms - t.ms_at(at)).abs() < WAITS_MS;
            if near && l.both.as_ref().is_some_and(ear::Both::soon) {
                return l.follow.reset();
            }
        }
        let behind = b.ms - t.ms_at(at);
        l.follow.within(engine.exact().max(b.within));
        match l.follow.measured(behind, engine.nudging(), Instant::now()) {
            None => {}
            // A station can't be started from anywhere: it catches up in jumps.
            Some(Fix::Restart) if radio::is_station(&b.id) => engine.nudge(behind),
            Some(Fix::Restart) => step(engine, &t.id, &b, at, behind),
            Some(Fix::Move(ms)) => step(engine, &t.id, &b, at, ms),
        }
    }

    /// Works out when the next song starts and tells everyone (again if it changed).
    fn time_next(&mut self) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let Some(t) = self.player.engine.timing() else {
            return;
        };
        if t.held || t.paused || h.barrier.is_some() || radio::is_station(&t.id) {
            return;
        }
        let Some(d) = t.duration_ms else { return };
        let Some(next) = self.player.upcoming() else {
            return;
        };
        let at = t.instant_of(d as f64) + GAP;
        // A service's player says it a little differently every time.
        let close = Duration::from_secs_f64(self.player.engine.exact().max(2.0) / 1000.0);
        let same = h.next_sent.as_ref().is_some_and(|(id, w)| {
            *id == next && (if *w > at { *w - at } else { at - *w }) < close
        });
        if same {
            return;
        }
        self.player.engine.set_next_at(&next, at);
        h.link.broadcast(&Down::Next {
            id: next.clone(),
            at: Some(us_of(at)),
        });
        h.next_sent = Some((next, at));
    }

    fn send_members(&self) {
        let Some(Session::Hosting(h)) = &self.together else {
            return;
        };
        let names = std::iter::once(format!("{} (host)", self.together_name()))
            .chain(h.members.iter().map(|m| m.name.clone()))
            .collect();
        h.link.broadcast(&Down::Members(names));
    }

    /// Sends the queue from the current song (to one listener, or everyone).
    fn send_queue(&mut self, to: Option<PeerId>) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let (order, at) = self.player.up_next();
        h.window_from = at;
        let ids: Vec<&str> = order.iter().skip(at).take(QUEUE_WINDOW).copied().collect();
        let tracks: Vec<Track> = ids
            .iter()
            .map(|id| {
                self.known.get(*id).cloned().unwrap_or_else(|| Track {
                    video_id: id.to_string(),
                    ..Default::default()
                })
            })
            .collect();
        let by = ids
            .iter()
            .map(|id| h.by.get(*id).cloned().unwrap_or_default())
            .collect();
        let msg = Down::Queue {
            tracks,
            by,
            shuffle: self.player.shuffle(),
            repeat: repeat_code(self.player.repeat),
            ver: h.ver,
        };
        match to {
            Some(p) => h.link.send(p, &msg),
            None => h.link.broadcast(&msg),
        }
    }

    /// The queue changed here.
    pub(crate) fn together_queue_changed(&mut self) {
        if let Some(Session::Hosting(h)) = &mut self.together {
            h.ver += 1;
            h.next_sent = None;
            self.send_queue(None);
        }
    }

    /// The host paused.
    pub(crate) fn together_paused(&mut self) {
        if let Some(Session::Hosting(h)) = &mut self.together {
            // A start being prepared is off: playing on makes a new one.
            h.barrier = None;
            h.joins.clear();
            h.link.broadcast(&Down::Pause);
        }
    }

    /// The host resumes: a synced start from where it paused.
    pub(crate) fn together_resume(&mut self) -> bool {
        if !self.hosting() {
            return false;
        }
        let Some(t) = self.player.engine.timing() else {
            return false;
        };
        let ms = if radio::is_station(&t.id) {
            0
        } else {
            t.ms as u64
        };
        self.player.engine.cue(&t.id, ms, None);
        true
    }

    /// A station's title, for listeners (who get its bytes, not its titles).
    pub(crate) fn together_title(&self, id: &str, title: &str) {
        if let Some(Session::Hosting(h)) = &self.together {
            h.link.broadcast(&Down::Title {
                id: id.to_string(),
                title: title.to_string(),
            });
        }
    }

    /// Does what a listener asked, noting them as who added songs.
    fn do_request(&mut self, peer: PeerId, r: Ask, name: &str) {
        let (from, ver) = match &self.together {
            Some(Session::Hosting(h)) => (h.window_from, h.ver),
            _ => return,
        };
        // A queue position as the listener saw it, if that's still the song they meant.
        let find = |a: &App, at: usize, id: &str, seen: u64| {
            place(&a.player.up_next().0, from, ver, at, id, seen)
        };
        match r {
            Ask::Toggle => self.play_pause(),
            Ask::Next => self.skip(1),
            Ask::Previous => self.skip(-1),
            Ask::Seek(ms) => self.player.engine.seek(ms),
            Ask::Jump { at, id, ver: seen } => match find(self, at, &id, seen) {
                Some(pos) => self.player.jump(pos),
                None => self.stale_request(peer),
            },
            Ask::Play {
                ids,
                start,
                shuffle,
            } => {
                let start_id = start.and_then(|s| ids.get(s)).cloned();
                let (tracks, new) = self.guest_tracks(ids, name);
                let start = start_id.and_then(|id| tracks.iter().position(|t| t.video_id == id));
                if !tracks.is_empty() {
                    self.play_list(tracks, start, shuffle);
                }
                // Song placeholders until they're looked up (the queue shows their ids
                // meanwhile); stations keep theirs, a better name than their ids.
                for id in new.iter().filter(|id| !radio::is_station(id)) {
                    self.known.remove(id);
                }
                self.look_up(new);
            }
            Ask::Add { ids, next } => {
                let room = MAX_QUEUE.saturating_sub(self.player.up_next().0.len());
                if ids.len() > room {
                    log::info!(
                        "together: {name} added {} songs, room for {room}",
                        ids.len()
                    );
                }
                let ids: Vec<String> = ids.into_iter().take(room).collect();
                let (tracks, new) = self.guest_tracks(ids, name);
                let ids: Vec<String> = tracks.into_iter().map(|t| t.video_id).collect();
                if ids.is_empty() {
                    return;
                }
                if next {
                    self.player.insert_next(ids);
                } else {
                    self.player.append(ids);
                }
                self.queue_changed();
                self.look_up(new);
            }
            Ask::Remove { at, id, ver: seen } => match find(self, at, &id, seen) {
                Some(pos) => {
                    self.player.remove(pos);
                    self.queue_changed();
                }
                None => self.stale_request(peer),
            },
            Ask::Move {
                from: a,
                to: b,
                id,
                ver: seen,
            } => match (find(self, a, &id, seen), from.checked_add(b)) {
                (Some(p), Some(q)) => {
                    self.player.move_item(p, q);
                    self.queue_changed();
                }
                _ => self.stale_request(peer),
            },
            Ask::Named { songs, how } => self.find_named(peer, name, songs, how),
            Ask::Shuffle(on) => {
                self.player.set_shuffle(on);
                self.queue_changed();
            }
            Ask::Repeat(r) => {
                self.player.set_repeat(repeat_of(r));
                self.queue_changed();
            }
        }
    }

    /// A listener edited a queue that has changed since: it gets the current one instead.
    fn stale_request(&mut self, peer: PeerId) {
        log::info!("together: a queue edit from {peer} was for an older queue");
        self.send_queue(Some(peer));
    }

    /// The songs a listener named (the first [`MAX_IDS`]), as the host knows them, noting who
    /// added them. Only their ids are taken; songs new here get placeholders (their ids, also
    /// returned) to look up, and stations new here are kept as [`SOME_STATION`] meanwhile.
    fn guest_tracks(&mut self, ids: Vec<String>, name: &str) -> (Vec<Track>, Vec<String>) {
        let mut new = Vec::new();
        let service = self.client.service();
        let tracks: Vec<Track> = ids
            .into_iter()
            .filter(|id| playable_id(id) && plays_on(service, id))
            .take(MAX_IDS)
            .map(|id| {
                if let Some(t) = self.known.get(&id) {
                    return t.clone();
                }
                if let Some(t) = crate::radio::known_station(&id) {
                    return t;
                }
                new.push(id.clone());
                let t = placeholder(id);
                if radio::is_station(&t.video_id) {
                    self.known
                        .insert(t.video_id.clone(), crate::edits::applied(t.clone()));
                }
                t
            })
            .collect();
        if let Some(Session::Hosting(h)) = &mut self.together {
            for t in &tracks {
                h.by.insert(t.video_id.clone(), name.to_string());
            }
        }
        (tracks, new)
    }

    /// Queues songs and stations listeners added that are new here to be looked up (up to
    /// [`LOOKUPS`] waiting), and starts on them.
    fn look_up(&mut self, ids: Vec<String>) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        for id in ids {
            if h.looking_up.len() >= LOOKUPS {
                log::info!("together: too many songs to look up, the rest stay as they are");
                break;
            }
            if h.looking_up.insert(id.clone()) {
                h.backlog.push_back(id);
            }
        }
        self.next_lookup();
    }

    /// Looks up the next few waiting, one lookup at a time; [`App::looked_up`] goes on.
    fn next_lookup(&mut self) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        if h.lookup_busy || h.backlog.is_empty() {
            return;
        }
        let n = h.backlog.len().min(LOOKUP_CHUNK);
        let asked: Vec<String> = h.backlog.drain(..n).collect();
        h.lookup_busy = true;
        let (client, session) = (self.client.clone(), h.session);
        crate::workers::spawn(move || {
            let found: Vec<Track> = asked
                .iter()
                .filter_map(|id| match radio::channel_of(id) {
                    Some(c) => radio::station(c).ok().map(|st| crate::radio::track(&st)),
                    None => {
                        let w = client.watch_next(Some(id), None, None).ok()?;
                        w.tracks.into_iter().find(|t| t.video_id == *id)
                    }
                })
                .collect();
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| a.looked_up(session, asked, found));
            });
        });
    }

    fn looked_up(&mut self, session: u64, asked: Vec<String>, found: Vec<Track>) {
        let changed = !found.is_empty();
        for t in found {
            // A station replaces its placeholder; a song the host has since met stays as is.
            if radio::is_station(&t.video_id) {
                self.known
                    .insert(t.video_id.clone(), crate::edits::applied(t));
            } else {
                self.known.entry(t.video_id.clone()).or_insert(t);
            }
        }
        if let Some(Session::Hosting(h)) = &mut self.together
            && h.session == session
        {
            for id in &asked {
                h.looking_up.remove(id);
            }
            h.lookup_busy = false;
            if changed {
                self.queue_changed();
            }
            self.next_lookup();
        }
    }

    // ---- listening --------------------------------------------------------------------------

    fn guest_event(&mut self, e: GuestEvent<Down>) {
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        match e {
            GuestEvent::Connected { host_name } if l.connected => {
                // Rejoined after a dropped link: still playing along, so in from the next start.
                log::info!("together: back with {host_name}");
                l.reconnecting = false;
                l.host = host_name;
                if l.clock {
                    let playing = self.player.engine.timing().is_some();
                    l.link.send(if playing { &Up::InStep } else { &Up::Synced });
                }
                self.show_together();
            }
            GuestEvent::Connected { host_name } => {
                log::info!("together: listening along with {host_name}");
                l.connected = true;
                l.host = host_name;
                // Whatever played here stops; the host's queue shows instead.
                self.player.engine.stop();
                // Nor does its place matter: the host's song would be sent there as it starts, and
                // wait for a start that never comes.
                self.resume_at = None;
                self.player.engine.set_synced(true);
                self.player.follower = true;
                self.together_timer_on();
                self.together_status("");
                self.show_together();
            }
            GuestEvent::Reconnecting => {
                // What plays carries on meanwhile.
                log::info!("together: lost the link to {}, rejoining", l.host);
                l.reconnecting = true;
                l.start = None;
                l.prepared = None;
                // The host knows nothing of it when it's back.
                l.both = None;
                self.show_together();
            }
            GuestEvent::ClockReady => {
                l.clock = true;
                l.link.send(&Up::Synced);
                self.listener_tick();
            }
            GuestEvent::Closed(why) => self.together_leave(&why),
            GuestEvent::Raw(bytes) => {
                if let Some(b) = Beat::parse(&bytes) {
                    return self.follow_beat(b);
                }
                if let Some(heard) = bytes.strip_prefix(&EAR.to_le_bytes()) {
                    if let (Some(both), Some(mut run)) = (&mut l.both, Run::unpack(heard))
                        && let Some(at) = l.link.host_to_local_us(run.at)
                    {
                        run.at = at;
                        both.host(&run);
                    }
                    return;
                }
                if bytes.len() >= 8
                    && let Some((epoch, relay)) = &l.relay
                    && bytes[..8] == epoch.to_le_bytes()
                {
                    relay.push(&bytes[8..]);
                }
            }
            GuestEvent::Msg(m) => self.guest_msg(m),
        }
    }

    fn guest_msg(&mut self, m: Down) {
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        match m {
            Down::Queue {
                tracks,
                by,
                shuffle: _,
                repeat,
                ver,
            } => {
                l.order = tracks.iter().map(|t| t.video_id.clone()).collect();
                l.by = by;
                l.ver = ver;
                // Songs the host is still looking up come bare: what's known here stays.
                for t in tracks {
                    if !t.title.is_empty() || !self.known.contains_key(&t.video_id) {
                        self.known
                            .insert(t.video_id.clone(), crate::edits::applied(t));
                    }
                }
                self.player.repeat = repeat_of(repeat);
                self.guest_queue(0);
                self.guest_find();
            }
            Down::Members(names) => {
                l.members = names;
                self.show_together();
            }
            Down::Prepare { seq, id, ms } => {
                l.prepared = Some(seq);
                l.start = None;
                l.next = None;
                l.ends = None;
                l.follow.reset();
                l.cue = Some((id, ms));
                self.guest_cue();
            }
            Down::Start { seq, at } => {
                if l.prepared == Some(seq) {
                    l.start = Some((seq, at));
                    self.listener_tick();
                }
            }
            Down::Next { id, at } => match at {
                Some(at) => {
                    l.next = Some((id, at));
                    self.listener_tick();
                }
                None => {
                    if let Heard::Here(own) = heard_as(&l.mine, self.client.service(), &id) {
                        self.player.engine.set_next(Some(&own));
                    }
                }
            },
            Down::Missing { title } => {
                let host = l.host.clone();
                self.notify(format!("{host}'s service doesn't have '{title}'"));
            }
            Down::Pause => {
                l.next = None;
                l.ends = None;
                self.player.engine.pause();
            }
            Down::Stop => {
                l.prepared = None;
                l.cue = None;
                l.next = None;
                l.ends = None;
                self.player.engine.stop();
            }
            Down::Title { id, title } => self.station_title(&id, &title),
            Down::RadioStart {
                epoch,
                id,
                content_type,
                kbps,
            } => {
                if let Some((_, old)) = l.relay.take() {
                    old.finish();
                }
                let relay = relay::expect_relay(&id);
                relay.start(&content_type, kbps);
                l.relay = Some((epoch, relay));
            }
            Down::RadioEnd { epoch } => {
                if let Some((e, relay)) = &l.relay
                    && *e == epoch
                {
                    relay.finish();
                }
            }
        }
    }

    /// Applies starts and next-song times once the clock can place them, and reports a start
    /// that was heard late.
    fn listener_tick(&mut self) {
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        let local = |l: &Listening, at: u64| l.link.host_to_local_us(at).map(together::to_instant);
        if let Some((_, at)) = l.start
            && let Some(t) = local(l, at)
        {
            l.start = None;
            l.prepared = None;
            let t = t + l.after;
            if let Some(both) = &mut l.both {
                both.moved();
            }
            if t < Instant::now() {
                log::warn!(
                    "together: start came {} ms late",
                    (Instant::now() - t).as_millis()
                );
            }
            l.started = Some(t.max(Instant::now()));
            self.player.engine.start_at(t);
        }
        if let Some((id, at)) = l.next.clone()
            && let Some(t) = local(l, at)
        {
            self.guest_next(&id, t);
        }
        self.guest_end();
        self.guest_find();
        self.guest_back();
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        // How late the start was heard is known once it was: tell the host.
        if let Some(t) = l.started
            && Instant::now() >= t + Duration::from_secs(1)
        {
            l.started = None;
            let late = self.player.engine.start_late();
            if late > LATE {
                log::info!("together: start heard {} ms late", late.as_millis());
                l.link.send(&Up::Report {
                    offset_us: late.as_micros() as u64,
                });
            }
        }
    }

    // ---- on another service than the host ----------------------------------------------------

    /// Shows the host's queue, each song as this service has it where that's known.
    fn guest_queue(&mut self, at: usize) {
        let Some(Session::Listening(l)) = &self.together else {
            return;
        };
        let service = self.client.service();
        let ids = l
            .order
            .iter()
            .map(|id| match heard_as(&l.mine, service, id) {
                Heard::Here(own) => own,
                _ => id.clone(),
            })
            .collect();
        self.player.restore(ids, at);
        self.queue_changed();
        self.show_now_playing(self.player.engine.position().is_some());
    }

    /// Looks for the host's songs on this service: what's about to play first, one at a time.
    fn guest_find(&mut self) {
        let at = self.player.up_next().1;
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        if l.mine.values().any(|m| *m == Mine::Asked) {
            return;
        }
        let service = self.client.service();
        let wanted = |id: &&String| match l.mine.get(*id) {
            Some(Mine::Failed(_, again)) => Instant::now() >= *again,
            Some(_) => false,
            None => !shared(service, id),
        };
        let soon = l.cue.iter().map(|c| &c.0);
        let soon = soon.chain(l.next.iter().map(|n| &n.0));
        // Known by name so far; the rest come with the next queue.
        let found = soon
            .chain(l.order.iter().skip(at).take(FIND_AHEAD))
            .filter(wanted)
            .find_map(|id| {
                let t = self.known.get(id).filter(|t| !t.title.is_empty())?;
                Some((id.clone(), t.clone()))
            });
        let Some((id, track)) = found else { return };
        let tries = match l.mine.insert(id.clone(), Mine::Asked) {
            Some(Mine::Failed(n, _)) => n,
            _ => 0,
        };
        let (client, session) = (self.client.clone(), l.session);
        crate::workers::spawn(move || {
            let r = crate::import::elsewhere(&client, &track);
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| a.guest_found(session, id, tries, r));
            });
        });
    }

    fn guest_found(
        &mut self,
        session: u64,
        id: String,
        tries: u8,
        r: music_core::Result<Option<Track>>,
    ) {
        if self.together_session() != Some(session) {
            return;
        }
        let at = self.player.up_next().1;
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        let mine = match r {
            Ok(Some(t)) => {
                let own = t.video_id.clone();
                self.known
                    .entry(own.clone())
                    .or_insert_with(|| crate::edits::applied(t));
                Mine::Here(own)
            }
            Ok(None) => Mine::Nowhere,
            Err(e) if tries + 1 < FIND_TRIES => {
                log::info!("together: looking for a song: {e}");
                Mine::Failed(tries + 1, Instant::now() + FIND_AGAIN)
            }
            Err(e) => {
                log::warn!("together: couldn't look for a song: {e}");
                Mine::Nowhere
            }
        };
        let here = matches!(mine, Mine::Here(_));
        l.mine.insert(id, mine);
        if here {
            self.guest_queue(at);
        }
        self.guest_cue();
        self.listener_tick();
    }

    /// Prepares the start the host asked for, once its song is found here.
    fn guest_cue(&mut self) {
        let service = self.client.service();
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        let Some((id, ms)) = l.cue.clone() else {
            return;
        };
        match heard_as(&l.mine, service, &id) {
            Heard::Here(own) => {
                l.cue = None;
                let ms = ms as f64 + ear::shift(&id, &own);
                l.after = Duration::from_secs_f64((-ms).max(0.0) / 1000.0);
                log::info!("together: {own} for {id}, from {ms:.0} ms");
                self.player.engine.cue(&own, ms.max(0.0) as u64, None);
            }
            Heard::Wait => {
                // The song before is over for everyone.
                if self.player.engine.timing().is_some() {
                    self.player.engine.stop();
                }
                self.guest_find();
            }
            Heard::Nowhere => {
                l.cue = None;
                // Nobody waits for this one.
                if let Some(seq) = l.prepared.take() {
                    l.link.send(&Up::Ready { seq });
                }
                self.player.engine.stop();
                self.not_here(&id);
            }
        }
    }

    /// The host's next song is heard at `t`.
    fn guest_next(&mut self, id: &str, t: Instant) {
        let service = self.client.service();
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        let (engine, now) = (&self.player.engine, Instant::now());
        let heard = heard_as(&l.mine, service, id);
        // Where the start of this copy is due.
        let t = match &heard {
            Heard::Here(own) => earlier(t, ear::shift(id, own)),
            _ => t,
        };
        match heard {
            Heard::Here(own) if engine.timing().is_some() && engine.current(&own) => {
                l.next = None;
                l.ends = engine.own().then_some(t);
                engine.set_next_at(&own, t);
            }
            // Nothing it could follow by itself.
            Heard::Here(own) if t < now + CUE_AHEAD => {
                l.next = None;
                l.follow.reset();
                // Too late for its start: in from a little further on.
                let when = t.max(now + Duration::from_millis(JOIN_LEAD_MS as u64 / 2));
                engine.cue(&own, (when - t).as_millis() as u64, Some(when));
            }
            Heard::Nowhere if t <= now => {
                l.next = None;
                engine.stop();
                self.not_here(id);
            }
            _ => {}
        }
    }

    /// A song that runs longer here than at the host's ends when the next one starts.
    fn guest_end(&mut self) {
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        let (Some(next), now) = (l.ends, Instant::now()) else {
            return;
        };
        if next > now + Duration::from_millis(600) {
            return;
        }
        l.ends = None;
        let engine = &self.player.engine;
        let last = Duration::from_millis(60);
        if let Some(t) = engine.timing().filter(|t| !t.held && !t.paused)
            && let Some(d) = t.duration_ms
            && t.instant_of(d as f64) > next + last
            && next > now + last * 2
        {
            engine.realign(
                &t.id,
                d.saturating_sub(last.as_millis() as u64),
                next - last,
            );
        }
    }

    /// Back in once the song that couldn't be played was found by its name.
    fn guest_back(&mut self) {
        let (service, playing) = (self.client.service(), self.player.engine.timing().is_some());
        let current = self.player.up_next().1;
        let Some(Session::Listening(l)) = &mut self.together else {
            return;
        };
        if playing {
            l.lost = None;
        }
        let here = l
            .order
            .get(current)
            .is_some_and(|id| matches!(heard_as(&l.mine, service, id), Heard::Here(_)));
        if here && l.cue.is_none() && l.lost.is_some_and(|t| Instant::now() >= t) {
            l.lost = Some(Instant::now() + RESYNC_EVERY + Duration::from_secs(1));
            l.link.send(&Up::Resync);
        }
    }

    fn not_here(&mut self, id: &str) {
        let title = self.known.get(id).map(|t| t.title.clone());
        let title = title.filter(|t| !t.is_empty());
        let name = self.client.service().name();
        self.notify(match title {
            Some(t) => format!("'{t}' isn't on {name}"),
            None => format!("This song isn't on {name}"),
        });
    }

    /// Hosting: finds songs a listener on another service asked for by name.
    fn find_named(&mut self, peer: PeerId, by: &str, songs: Vec<Wanted>, how: How) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        let mut left: VecDeque<Wanted> = songs.into_iter().take(MAX_NAMED).collect();
        match how {
            // Whatever was still being found belongs to a queue that's gone.
            How::Play { .. } => h.finding.clear(),
            // Each goes right after the current song: the last one first.
            How::Next => left = left.into_iter().rev().collect(),
            How::Last => {}
        }
        if left.is_empty() || h.finding.iter().map(|f| f.left.len()).sum::<usize>() > LOOKUPS {
            return;
        }
        h.finds += 1;
        h.finding.push_back(Finding {
            n: h.finds,
            peer,
            by: by.to_string(),
            left,
            how,
        });
        self.find_more();
    }

    /// Finds the next few songs asked for by name; [`App::found_named`] goes on.
    fn find_more(&mut self) {
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        if h.find_busy {
            return;
        }
        let Some(f) = h.finding.front_mut() else {
            return;
        };
        // The one to play now doesn't wait for others.
        let n = match f.how {
            How::Play { .. } => 1,
            _ => NAMED_CHUNK,
        };
        let songs: Vec<Wanted> = f.left.drain(..n.min(f.left.len())).collect();
        h.find_busy = true;
        let (client, session, finding) = (self.client.clone(), h.session, f.n);
        crate::workers::spawn(move || {
            let found: Vec<(String, Option<Track>)> = songs
                .into_iter()
                .map(|w| {
                    let t = w.track();
                    let r = crate::import::elsewhere(&client, &t);
                    if let Err(e) = &r {
                        log::info!("together: looking for a song: {e}");
                    }
                    (t.title, r.ok().flatten())
                })
                .collect();
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| a.found_named(session, finding, found));
            });
        });
    }

    fn found_named(&mut self, session: u64, finding: u64, found: Vec<(String, Option<Track>)>) {
        let room = self.player.up_next().0.len() < MAX_QUEUE;
        let Some(Session::Hosting(h)) = &mut self.together else {
            return;
        };
        if h.session != session {
            return;
        }
        h.find_busy = false;
        let Some(f) = h.finding.front_mut().filter(|f| f.n == finding) else {
            return self.find_more(); // replaced meanwhile
        };
        let (how, by, peer) = (f.how, f.by.clone(), f.peer);
        let mut tracks = Vec::new();
        for (title, t) in found {
            match t {
                Some(t) if room => {
                    h.by.insert(t.video_id.clone(), by.clone());
                    tracks.push(t);
                }
                Some(_) => {}
                None => h.link.send(peer, &Down::Missing { title }),
            }
        }
        // Once the first one plays, the rest goes after it.
        if !tracks.is_empty() && matches!(how, How::Play { .. }) {
            f.how = How::Last;
        }
        if f.left.is_empty() {
            h.finding.pop_front();
        }
        for t in &tracks {
            self.known
                .entry(t.video_id.clone())
                .or_insert_with(|| crate::edits::applied(t.clone()));
        }
        let ids: Vec<String> = tracks.iter().map(|t| t.video_id.clone()).collect();
        if !tracks.is_empty() {
            match how {
                How::Play { start, shuffle } => self.play_list(tracks, start, shuffle),
                How::Next => {
                    self.player.insert_next(ids.into_iter().rev().collect());
                    self.queue_changed();
                }
                How::Last => {
                    self.player.append(ids);
                    self.queue_changed();
                }
            }
        }
        self.find_more();
    }

    /// The engine's synced-start events.
    pub(crate) fn together_engine(&mut self, e: &Event) {
        match (e, &mut self.together) {
            (Event::Cueing { id, ms }, Some(Session::Hosting(_))) => {
                let (id, ms) = (id.clone(), *ms);
                self.host_cueing(&id, ms);
            }
            (Event::Cued { id }, Some(Session::Hosting(h))) => {
                if let Some(b) = h.barrier.as_mut().filter(|b| b.id == *id) {
                    b.ready = true;
                    self.try_start();
                }
            }
            (Event::Cued { .. }, Some(Session::Listening(l))) => {
                if let Some(seq) = l.prepared {
                    l.link.send(&Up::Ready { seq });
                }
            }
            // The host's own start failed: nobody waits for it any more (the player has moved
            // on, and that song's start makes a new one).
            (Event::Failed { id, .. }, Some(Session::Hosting(h)))
                if h.barrier.as_ref().is_some_and(|b| b.id == *id) =>
            {
                log::info!("together: {id} failed to start, skipping it");
                h.barrier = None;
                h.joins.clear();
                h.link.broadcast(&Down::Stop);
            }
            (Event::Finished, Some(Session::Hosting(h))) => h.link.broadcast(&Down::Stop),
            // The next song: everyone comes into step with it at once.
            (Event::Started { .. }, Some(Session::Hosting(h))) => h.beats = 0,
            // Not to be had by that id here (another country's, say): maybe by its name.
            (
                Event::Failed {
                    id,
                    error: music_core::Error::Unavailable(_),
                    ..
                },
                Some(Session::Listening(l)),
            ) if !radio::is_station(id) && l.order.contains(id) && !l.mine.contains_key(id) => {
                l.mine.insert(id.clone(), Mine::Failed(0, Instant::now()));
                l.lost = Some(Instant::now() + Duration::from_secs(1));
                if let Some(seq) = l.prepared.take() {
                    l.link.send(&Up::Ready { seq });
                }
                self.guest_find();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listener_asking_too_fast_is_held_back() {
        let t0 = Instant::now();
        let mut a = Allowance::new(t0);
        assert!((0..REQUEST_BURST as usize).all(|_| a.take(t0)));
        assert!(!a.take(t0), "the burst is spent");
        assert!(
            a.take(t0 + Duration::from_millis(500)),
            "one more after half a second"
        );
        assert!(!a.take(t0 + Duration::from_millis(500)));
        // A long quiet spell refills only up to the burst.
        let later = t0 + Duration::from_secs(3600);
        assert!((0..REQUEST_BURST as usize).all(|_| a.take(later)));
        assert!(!a.take(later));
    }

    #[test]
    fn stations_new_here_get_a_name_meanwhile() {
        assert_eq!(placeholder("radio:hcx4T119".into()).title, SOME_STATION);
        assert_eq!(placeholder("dQw4w9WgXcQ".into()).title, "");
    }

    #[test]
    fn a_beat_survives_the_trip_and_is_no_station() {
        let b = Beat {
            id: "dQw4w9WgXcQ".into(),
            ms: 61_234.567,
            at: 987_654_321,
            within: 15.0,
            ear: true,
        };
        let f = b.frame();
        assert_eq!(Beat::parse(&f), Some(b));
        // Stations' epochs count up from the first: never the mark.
        assert_eq!(f[..8], u64::MAX.to_le_bytes());
        assert_eq!(
            Beat::parse(&[&7u64.to_le_bytes()[..], b"{}"].concat()),
            None
        );
        assert_eq!(Beat::parse(&f[..12]), None);
    }

    #[test]
    fn a_slow_listener_delays_a_start_by_at_most_two_seconds() {
        assert_eq!(start_margin(None), START_MARGIN);
        assert_eq!(
            start_margin(Some(80_000)),
            START_MARGIN + Duration::from_millis(80)
        );
        assert_eq!(start_margin(Some(u64::MAX)), START_MARGIN + MAX_RTT_MARGIN);
    }

    #[test]
    fn queue_edits_find_the_song_meant() {
        let order = ["a", "b", "c", "d"];
        // Window from 1: position 1 in it is "c".
        assert_eq!(place(&order, 1, 7, 1, "c", 7), Some(2));
        assert_eq!(place(&order, 1, 7, 1, "c", 6), None, "older queue");
        assert_eq!(place(&order, 1, 7, 1, "d", 7), None, "another song there");
        assert_eq!(place(&order, 1, 7, 9, "c", 7), None, "past the end");
        assert_eq!(place(&order, usize::MAX, 7, 1, "c", 7), None, "overflow");
        assert_eq!(place(&order, 1, 7, usize::MAX, "c", 7), None, "overflow");
    }

    #[test]
    fn song_ids_listeners_may_name() {
        assert!(playable_id("dQw4w9WgXcQ"));
        assert!(playable_id("radio:hcx4T119"));
        assert!(playable_id("spotify:track:4uLU6hMCjMI75M1A2tKUQC"));
        assert!(!playable_id("spotify:track:../../x"));
        assert!(plays_on(Service::Spotify, "radio:hcx4T119"));
        assert!(!plays_on(Service::Spotify, "dQw4w9WgXcQ"));
        assert!(!playable_id(""));
        assert!(!playable_id("dQw4w9WgXc"));
        assert!(!playable_id("../../etc/pw"));
        assert!(!playable_id("radio:../x"));
    }

    #[test]
    fn each_song_is_the_listeners_own() {
        let yt = "dQw4w9WgXcQ";
        let sp = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";
        let ap = "apple:song:1440870373";
        let mut mine = HashMap::new();
        let me = Service::Apple;
        assert_eq!(heard_as(&mine, me, ap), Heard::Here(ap.into()));
        assert_eq!(
            heard_as(&mine, me, "radio:hcx4T119"),
            Heard::Here("radio:hcx4T119".into())
        );
        assert_eq!(heard_as(&mine, me, sp), Heard::Wait, "to be found first");
        // Someone's own library is only theirs.
        assert_eq!(heard_as(&mine, me, "apple:song:i.abc"), Heard::Wait);
        mine.insert(sp.to_string(), Mine::Asked);
        assert_eq!(heard_as(&mine, me, sp), Heard::Wait);
        mine.insert(sp.to_string(), Mine::Here(ap.into()));
        assert_eq!(heard_as(&mine, me, sp), Heard::Here(ap.into()));
        mine.insert(yt.to_string(), Mine::Nowhere);
        assert_eq!(heard_as(&mine, me, yt), Heard::Nowhere);
        // Known by the same id, but not to be had here: looked for by name.
        mine.insert(ap.to_string(), Mine::Failed(0, Instant::now()));
        assert_eq!(heard_as(&mine, me, ap), Heard::Wait);
        assert!(playable_id(ap) && !playable_id("apple:song:i.abc") && !playable_id("apple:song:"));
    }

    #[test]
    fn songs_asked_for_by_name_survive_the_trip() {
        let w = Wanted {
            title: "x".repeat(5000),
            artists: vec!["The Weeknd".into(); 50],
            album: String::new(),
            ms: Some(200_000),
            explicit: true,
        };
        let ask = Ask::Named {
            songs: vec![w.clone()],
            how: How::Play {
                start: Some(0),
                shuffle: None,
            },
        };
        let s = serde_json::to_string(&Up::Request(ask)).unwrap();
        let Ok(Up::Request(Ask::Named { mut songs, .. })) = serde_json::from_str(&s) else {
            panic!("{s}");
        };
        let t = songs.remove(0).track();
        assert_eq!((t.title.len(), t.artists.len()), (200, 8));
        assert!(t.video_id.is_empty() && t.album.is_none() && t.explicit);
        // A beat from a version that doesn't say how exact it is.
        let b: Beat = serde_json::from_str(r#"{"id":"a","ms":1.0,"at":2}"#).unwrap();
        assert_eq!(b.within, 0.0);
    }
}
