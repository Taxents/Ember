//! A service's own player in a browser no one sees. Apple Music's and Spotify's songs are locked
//! to theirs (they never reach Ember's own engine), so it is kept as small and as short-lived as
//! can be: started for the first song, and ended after a while of silence.

pub mod meter;
mod timed;

use music_core::audio::{EqSettings, Event, Position};
use music_core::{Error, Result};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NewWindowRequestedEventHandler,
    ProcessFailedEventHandler, WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
    take_pwstr,
};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PWSTR, w};

/// Whose player it is.
pub struct Kind {
    /// The service, as people know it.
    pub name: &'static str,
    /// The page the player runs in.
    pub page: &'static str,
    /// Where the page says it's from. Nothing is asked of that address: the browser gets the
    /// page from here.
    pub address: &'static str,
    /// Its folder: the sign-in and the licences for its songs.
    pub profile: &'static str,
    /// What went wrong, as the rest of Ember tells it.
    pub failure: fn(&str) -> Error,
    /// The page has no hold of the sound: its loudness is measured from outside.
    pub outside: bool,
}

/// Sound comes from the browser's main process, not a helper of its: Discord and OBS share what a
/// window's program plays, and Windows counts what it started itself but nothing further down.
const ARGS: &str = "--autoplay-policy=no-user-gesture-required --disable-gpu \
     --disable-gpu-compositing --disable-sync --no-first-run --disable-extensions \
     --disable-features=AudioServiceOutOfProcess,msSmartScreenProtection,Translate,msEdgeTranslate,MediaRouter,\
     msShoppingTrigger,msEdgeShoppingUI,AutofillServerCommunication";
/// Paused or finished for this long, the browser ends; playing on starts it again.
const IDLE: Duration = Duration::from_secs(5 * 60);
/// The meter runs only while someone looks at it.
const WATCHED: Duration = Duration::from_millis(700);
/// The sign-in page should have opened by now: show the button instead.
const POPUP: u32 = 4000;

const WM_WAKE: u32 = WM_APP + 1;
const IDLE_TIMER: usize = 1;
const POPUP_TIMER: usize = 2;

/// What the page signs in with, merged into its `init`. Given one the service turned away, it
/// finds another.
type Logins = Box<dyn Fn(Option<&str>) -> Result<Value> + Send + Sync>;

#[derive(Default)]
struct State {
    /// The song asked for, and the one to follow it.
    id: Option<String>,
    next: Option<String>,
    /// The one being heard, once the player says so.
    heard: Option<Heard>,
    paused: bool,
    /// Where to start `id` when the browser is (back) up.
    from: u64,
    volume: f32,
    eq: Option<EqSettings>,
    levels: [f32; 4],
    metered: Option<Instant>,
    host: Option<Host>,
    /// Counts browsers, so an old one ending doesn't take the new one's place.
    hosts: u64,
    signing: Option<mpsc::Sender<std::result::Result<String, String>>>,
    /// Listen Along: every start waits for its time.
    synced: bool,
    /// The start being prepared or waited with.
    cue: Option<timed::Cue>,
    /// It's being brought into step.
    moving: bool,
}

struct Heard {
    id: String,
    /// `ms` into it at `at`.
    ms: f64,
    at: Instant,
    playing: bool,
    duration_ms: Option<u64>,
}

struct Host {
    n: u64,
    tx: mpsc::Sender<Do>,
    /// Its window, once there is one.
    hwnd: Arc<OnceLock<isize>>,
    /// The player is set up; until then only what's wanted is remembered.
    ready: bool,
}

enum Do {
    Post(String),
    Show(bool),
    /// Look for its sign-in page having opened.
    Expect,
    /// Measure the browser's loudness from outside.
    Meter(bool),
    Idle(bool),
    Quit,
}

impl Host {
    fn send(&self, d: Do) {
        let _ = self.tx.send(d);
        if let Some(h) = self.hwnd.get() {
            // SAFETY: a stale window handle only makes this fail.
            unsafe {
                let _ = PostMessageW(Some(HWND(*h as _)), WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct Inner {
    kind: &'static Kind,
    st: Mutex<State>,
    events: crossbeam_channel::Sender<Event>,
    folder: PathBuf,
    login: OnceLock<Logins>,
}

pub struct Deck {
    inner: Arc<Inner>,
    events: crossbeam_channel::Receiver<Event>,
}

impl Deck {
    /// Starts nothing yet. `folder`: where the browser's own goes.
    pub fn new(kind: &'static Kind, folder: PathBuf) -> Self {
        let (tx, events) = crossbeam_channel::unbounded();
        Deck {
            inner: Arc::new(Inner {
                kind,
                st: Mutex::new(State {
                    volume: 1.0,
                    ..Default::default()
                }),
                events: tx,
                folder: folder.join(kind.profile),
                login: OnceLock::new(),
            }),
            events,
        }
    }

    pub fn set_login(&self, f: Logins) {
        let _ = self.inner.login.set(f);
    }

    pub fn events(&self) -> &crossbeam_channel::Receiver<Event> {
        &self.events
    }

    pub fn play(&self, id: &str) {
        let mut st = self.inner.st.lock().unwrap();
        if st.synced {
            return self.inner.cue(&mut st, id, 0, None);
        }
        st.id = Some(id.to_string());
        st.next = None;
        st.heard = None;
        st.paused = false;
        st.from = 0;
        self.inner.tell(&mut st, start);
    }

    pub fn set_next(&self, id: Option<&str>) {
        let mut st = self.inner.st.lock().unwrap();
        if st.next.as_deref() == id {
            return;
        }
        st.next = id.map(str::to_string);
        if st.up() {
            let id = st.next.as_deref().map(raw);
            st.post(json!({ "op": "next", "id": id }));
        }
    }

    pub fn pause(&self) {
        let mut st = self.inner.st.lock().unwrap();
        st.paused = true;
        st.settle();
        if st.up() {
            st.post(json!({ "op": "pause" }));
        }
        st.idle(true);
    }

    pub fn resume(&self) {
        let mut st = self.inner.st.lock().unwrap();
        if st.id.is_none() {
            return;
        }
        st.paused = false;
        if let Some(c) = st.cue.take() {
            st.from = c.ms;
        }
        // Paused before it was heard, or its browser ended meanwhile: from where it should be.
        let again = !st.up() || st.heard.is_none();
        self.inner.tell(&mut st, |st| match again {
            true => start(st),
            false => json!({ "op": "resume" }),
        });
    }

    pub fn seek(&self, ms: u64) {
        let mut st = self.inner.st.lock().unwrap();
        if st.synced
            && let Some(id) = st.id.clone()
        {
            return self.inner.cue(&mut st, &id, ms, None);
        }
        st.from = ms;
        if let Some(h) = &mut st.heard {
            (h.ms, h.at) = (ms as f64, Instant::now());
        }
        if st.up() {
            st.post(json!({ "op": "seek", "ms": ms }));
        }
    }

    pub fn stop(&self) {
        let mut st = self.inner.st.lock().unwrap();
        (st.id, st.next, st.heard, st.cue) = (None, None, None, None);
        if st.up() {
            st.post(json!({ "op": "stop" }));
        }
        st.idle(true);
    }

    pub fn set_volume(&self, v: f32) {
        let mut st = self.inner.st.lock().unwrap();
        st.volume = v.clamp(0.0, 1.0);
        if st.up() {
            st.post(json!({ "op": "volume", "v": st.volume }));
        }
    }

    pub fn set_eq(&self, eq: &EqSettings) {
        let mut st = self.inner.st.lock().unwrap();
        st.eq = (!eq.is_flat()).then_some(*eq);
        if st.up() {
            st.post(json!({ "op": "eq", "eq": curve(&st.eq) }));
        }
    }

    /// Loudness in four bands, bass first, as the engine's own.
    pub fn levels(&self) -> [f32; 4] {
        let mut st = self.inner.st.lock().unwrap();
        let on = st.metered.is_some();
        st.metered = Some(Instant::now());
        if !on && st.up() {
            self.inner.meter(&st, true);
        }
        match &st.heard {
            Some(h) if h.playing => st.levels,
            _ => [0.0; 4],
        }
    }

    pub fn position(&self) -> Option<Position> {
        self.inner.position()
    }

    /// Has the service's sign-in page open (its own window), and waits for the answer: what
    /// signs in its library. `None`: closed without signing in.
    pub fn sign_in(&self, cancelled: &dyn Fn() -> bool) -> Result<Option<String>> {
        let (tx, rx) = mpsc::channel();
        {
            let mut st = self.inner.st.lock().unwrap();
            // A fresh browser: one waiting on an old sign-in would only confuse it.
            st.quit();
            st.signing = Some(tx);
            self.inner.ensure(&mut st);
        }
        let r = loop {
            match rx.recv_timeout(Duration::from_millis(150)) {
                Ok(Ok(user)) => break Ok(Some(user)),
                Ok(Err(why)) if why.trim().is_empty() => break Ok(None),
                Ok(Err(why)) => break Err((self.inner.kind.failure)(&why)),
                Err(mpsc::RecvTimeoutError::Timeout) if !cancelled() => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break Ok(None),
                Err(_) => break Err(Error::Unavailable("the sign-in window closed".into())),
            }
        };
        let mut st = self.inner.st.lock().unwrap();
        st.signing = None;
        if let Some(h) = &st.host {
            h.send(Do::Show(false));
        }
        if !matches!(r, Ok(Some(_))) {
            st.quit();
        }
        st.idle(true);
        r
    }

    /// Ends the browser and deletes what it kept (its sign-in). May take a few seconds.
    pub fn forget(&self) {
        {
            let mut st = self.inner.st.lock().unwrap();
            (st.id, st.next, st.heard, st.cue) = (None, None, None, None);
            st.quit();
        }
        // Its processes let go of the folder shortly after.
        for _ in 0..25 {
            if std::fs::remove_dir_all(&self.inner.folder).is_ok() || !self.inner.folder.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        log::warn!("{}'s browser folder is still in use", self.inner.kind.name);
    }
}

impl Drop for Deck {
    fn drop(&mut self) {
        self.inner.st.lock().unwrap().quit();
    }
}

/// The service's id in one of ours: `apple:song:1440870373`.
fn raw(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}

fn curve(eq: &Option<EqSettings>) -> Value {
    match eq {
        Some(e) => json!({ "preamp": e.preamp_db(), "gains": e.gains }),
        None => Value::Null,
    }
}

/// Playing `id` (and what follows it) from where it should be.
fn start(st: &State) -> Value {
    if let Some(c) = &st.cue {
        return json!({ "op": "cue", "id": st.id.as_deref().map(raw), "ms": c.ms });
    }
    let ids: Vec<&str> = [&st.id, &st.next]
        .into_iter()
        .flatten()
        .map(|i| raw(i))
        .collect();
    json!({ "op": "play", "ids": ids, "ms": st.from })
}

impl State {
    fn up(&self) -> bool {
        self.host.as_ref().is_some_and(|h| h.ready)
    }

    fn post(&self, v: Value) {
        if let Some(h) = &self.host {
            h.send(Do::Post(v.to_string()));
        }
    }

    fn idle(&self, on: bool) {
        if let Some(h) = &self.host {
            h.send(Do::Idle(on));
        }
    }

    fn quit(&mut self) {
        self.settle();
        if let Some(h) = self.host.take() {
            h.send(Do::Quit);
        }
    }

    /// Stops the clock where it is, remembering the place.
    fn settle(&mut self) {
        if let Some(h) = &mut self.heard {
            h.ms = h.now();
            (h.at, h.playing) = (Instant::now(), false);
            self.from = h.ms as u64;
        }
    }
}

impl Heard {
    fn now(&self) -> f64 {
        let ms = if self.playing {
            self.ms + self.at.elapsed().as_secs_f64() * 1000.0
        } else {
            self.ms
        };
        self.duration_ms.map_or(ms, |d| ms.min(d as f64))
    }
}

impl Inner {
    fn position(&self) -> Option<Position> {
        let st = self.st.lock().unwrap();
        if let (Some(c), Some(id)) = (&st.cue, &st.id) {
            return Some(Position {
                id: id.clone(),
                ms: c.ms,
                duration_ms: c.duration_ms,
                paused: st.paused,
            });
        }
        let h = st.heard.as_ref()?;
        Some(Position {
            id: h.id.clone(),
            ms: h.now() as u64,
            duration_ms: h.duration_ms,
            paused: st.paused,
        })
    }

    fn meter(&self, st: &State, on: bool) {
        if !self.kind.outside {
            st.post(json!({ "op": "meter", "on": on }));
        } else if let Some(h) = &st.host {
            h.send(Do::Meter(on));
        }
    }

    /// How loud the browser is, measured from outside: after its volume, unlike the page's own.
    fn heard(&self, n: u64, levels: [f32; 4]) {
        let mut st = self.st.lock().unwrap();
        if st.host.as_ref().is_some_and(|h| h.n == n) {
            let v = st.volume.max(0.05);
            st.levels = levels.map(|l| (l / v).min(1.0));
        }
    }

    /// The page wants a fresh sign-in (`stale`: the one turned away). May ask the network.
    fn renew(self: &Arc<Self>, n: u64, stale: Option<String>) {
        let me = self.clone();
        let _ = std::thread::Builder::new()
            .name("player-token".into())
            .spawn(move || {
                let r = me.sign(stale.as_deref());
                let mut st = me.st.lock().unwrap();
                if st.host.as_ref().is_none_or(|h| h.n != n) {
                    return;
                }
                match r {
                    Ok(v) => st.post(with_op(v, "token")),
                    Err(e) => {
                        log::warn!("{} player: {e}", me.kind.name);
                        me.fail(&mut st, e);
                        st.quit();
                    }
                }
            });
    }

    fn sign(&self, stale: Option<&str>) -> Result<Value> {
        match self.login.get() {
            Some(f) => f(stale),
            None => Err(Error::Refused(format!(
                "not signed in to {}",
                self.kind.name
            ))),
        }
    }

    /// Tells the player, or starts it: once up, it gets what `State` says is wanted.
    fn tell(self: &Arc<Self>, st: &mut State, what: impl FnOnce(&State) -> Value) {
        if st.up() {
            st.post(what(st));
            st.idle(false);
        } else {
            self.ensure(st);
        }
    }

    fn ensure(self: &Arc<Self>, st: &mut State) {
        if st.host.is_some() {
            return;
        }
        st.hosts += 1;
        let (tx, rx) = mpsc::channel();
        let hwnd = Arc::new(OnceLock::new());
        let n = st.hosts;
        st.host = Some(Host {
            n,
            tx,
            hwnd: hwnd.clone(),
            ready: false,
        });
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("player".into())
            .spawn(move || {
                let r = me.sign(None).and_then(|login| {
                    browser(&me, n, login, rx, &hwnd).map_err(|e| {
                        Error::Refused(format!("{}'s player didn't start ({e})", me.kind.name))
                    })
                });
                me.ended(n, r.err());
            });
        if let Err(e) = spawned {
            st.host = None;
            log::error!("{} player: {e}", self.kind.name);
        }
    }

    /// The browser is gone, by itself (`e`) or because it was told to.
    fn ended(self: &Arc<Self>, n: u64, e: Option<Error>) {
        let mut st = self.st.lock().unwrap();
        if st.host.as_ref().is_none_or(|h| h.n != n) {
            return;
        }
        st.settle();
        st.host = None;
        let Some(e) = e else {
            // Asked to play just as it was ending.
            if st.id.is_some() && !st.paused {
                self.ensure(&mut st);
            }
            return;
        };
        log::warn!("{} player: {e}", self.kind.name);
        if let Some(tx) = st.signing.take() {
            let _ = tx.send(Err(e.to_string()));
        }
        self.fail(&mut st, e);
    }

    /// The song asked for can't play.
    fn fail(&self, st: &mut State, error: Error) {
        (st.heard, st.cue) = (None, None);
        if let Some(id) = st.id.clone() {
            let _ = self.events.send(Event::Failed {
                id,
                error,
                handed_over: false,
            });
        }
    }

    fn hear(self: &Arc<Self>, n: u64, v: &Value) {
        let mut st = self.st.lock().unwrap();
        let Some(host) = st.host.as_mut().filter(|h| h.n == n) else {
            return;
        };
        let ours = |st: &State| {
            let said = v["id"].as_str()?;
            [&st.id, &st.next]
                .into_iter()
                .flatten()
                .find(|i| raw(i) == said)
                .cloned()
        };
        let ms = |k: &str| v[k].as_f64().filter(|d| d.is_finite() && *d > 0.0);
        match v["e"].as_str().unwrap_or_default() {
            "ready" => {
                host.ready = true;
                if st.signing.is_some() {
                    st.post(json!({ "op": "authorize" }));
                    if let Some(h) = &st.host {
                        h.send(Do::Expect);
                    }
                    return;
                }
                if v["user"].is_null() {
                    // The player forgot who it is: previews are all it would play.
                    let e = Error::Refused(format!("{} signed you out", self.kind.name));
                    self.fail(&mut st, e);
                    return;
                }
                if st.metered.is_some() {
                    self.meter(&st, true);
                }
                if st.synced {
                    st.post(json!({ "op": "sync", "on": true }));
                }
                if st.id.is_some() && !st.paused {
                    if let Some(c) = &mut st.cue {
                        c.ready = false;
                    }
                    st.post(start(&st));
                } else {
                    st.idle(true);
                }
            }
            "signed" => {
                if let Some(tx) = st.signing.take() {
                    let _ = tx.send(match v["user"].as_str() {
                        Some(u) => Ok(u.to_string()),
                        // Closed: nothing went wrong.
                        None => Err(match v["message"].as_str().unwrap_or_default() {
                            m if m.to_ascii_lowercase().contains("unauthorized") => "",
                            m => m,
                        }
                        .to_string()),
                    });
                }
            }
            "started" => {
                let Some(id) = ours(&st) else { return };
                // The song before went over into this one: nothing follows it yet.
                if st.heard.is_some() {
                    st.next = None;
                }
                st.id = Some(id.clone());
                let duration_ms = ms("duration").map(|d| d as u64);
                let cue = st.cue.take();
                st.heard = Some(Heard {
                    id: id.clone(),
                    ms: cue.as_ref().map_or(0.0, |c| c.ms as f64),
                    at: Instant::now(),
                    playing: true,
                    duration_ms,
                });
                st.from = 0;
                // Only moved within the song: that's no news.
                if cue.is_some_and(|c| c.again) {
                    return;
                }
                let _ = self.events.send(Event::Started { id, duration_ms });
            }
            "state" => {
                let Some(id) = ours(&st) else { return };
                let paused = st.paused;
                if let Some(h) = st.heard.as_mut().filter(|h| h.id == id) {
                    h.ms = ms("ms").unwrap_or(0.0);
                    h.at = v["at"].as_f64().map_or_else(Instant::now, timed::instant);
                    h.playing = v["playing"] == true && !paused;
                    h.duration_ms = ms("duration").map(|d| d as u64).or(h.duration_ms);
                }
                if let Some(m) = v["moving"].as_bool() {
                    st.moving = m;
                }
                if st.metered.is_some_and(|m| m.elapsed() > WATCHED) {
                    st.metered = None;
                    self.meter(&st, false);
                }
            }
            "levels" => {
                for (l, v) in st
                    .levels
                    .iter_mut()
                    .zip(v["v"].as_array().into_iter().flatten())
                {
                    *l = v.as_f64().unwrap_or(0.0) as f32;
                }
            }
            "finished" => {
                (st.id, st.next, st.heard, st.cue) = (None, None, None, None);
                st.idle(true);
                let _ = self.events.send(Event::Finished);
            }
            "failed" => {
                let why = v["message"].as_str().unwrap_or_default().trim();
                self.fail(&mut st, (self.kind.failure)(why));
            }
            "broken" => {
                let why = v["message"].as_str().unwrap_or_default().trim().to_string();
                log::warn!("{} player: {why}", self.kind.name);
                if let Some(tx) = st.signing.take() {
                    let _ = tx.send(Err(why.clone()));
                }
                self.fail(&mut st, (self.kind.failure)(&why));
                st.quit();
            }
            "cued" => self.cued(&mut st),
            // Its clock against ours.
            "clock" => {
                st.post(json!({ "op": "clock", "t": v["t"], "at": timed::ms(Instant::now()) }))
            }
            "token" => self.renew(n, v["stale"].as_str().map(str::to_string)),
            "log" => log::info!(
                "{} player: {}",
                self.kind.name,
                v["message"].as_str().unwrap_or_default()
            ),
            _ => {}
        }
    }
}

// ---- the browser ----------------------------------------------------------------------------

fn with_op(login: Value, op: &str) -> Value {
    let mut v = login;
    v["op"] = op.into();
    v
}

/// This thread's browser.
struct Window {
    rx: mpsc::Receiver<Do>,
    view: Option<ICoreWebView2>,
    controller: Option<ICoreWebView2Controller>,
    /// The sign-in page opened by itself.
    popup: bool,
    /// Its processes died under it.
    crashed: bool,
    n: u64,
    meter: Option<meter::Running>,
    inner: Arc<Inner>,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
}

/// Runs a browser until it's told to quit.
fn browser(
    inner: &Arc<Inner>,
    n: u64,
    login: Value,
    rx: mpsc::Receiver<Do>,
    hwnd_out: &OnceLock<isize>,
) -> std::result::Result<(), String> {
    let text = |e: windows::core::Error| e.to_string();
    // SAFETY: plain COM and window calls on this thread, which owns them all.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hwnd = window(inner.kind.name).map_err(text)?;
        WINDOW.set(Some(Window {
            rx,
            view: None,
            controller: None,
            popup: false,
            crashed: false,
            n,
            meter: None,
            inner: inner.clone(),
        }));
        let made = make(hwnd, inner, n, login);
        if made.is_ok() {
            let _ = hwnd_out.set(hwnd.0 as isize);
            // What was asked meanwhile.
            let _ = PostMessageW(Some(hwnd), WM_WAKE, WPARAM(0), LPARAM(0));
            let mut m = MSG::default();
            while GetMessageW(&mut m, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        } else {
            let _ = DestroyWindow(hwnd);
        }
        let w = WINDOW.take();
        let crashed = w.as_ref().is_some_and(|w| w.crashed);
        if let Some(c) = w.and_then(|w| w.controller) {
            let _ = c.Close();
        }
        made.map_err(text)?;
        if crashed {
            let _ = DestroyWindow(hwnd);
            return Err("its browser stopped".into());
        }
        Ok(())
    }
}

unsafe fn window(title: &str) -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("EmberPlayer");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(on_message),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        });
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            &HSTRING::from(title),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            480,
            320,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

unsafe fn make(hwnd: HWND, inner: &Arc<Inner>, n: u64, login: Value) -> windows::core::Result<()> {
    unsafe {
        let options = CoreWebView2EnvironmentOptions::default();
        options.set_additional_browser_arguments(ARGS.into());
        let options: ICoreWebView2EnvironmentOptions = options.into();
        let folder = HSTRING::from(inner.folder.as_os_str());
        let (tx, rx) = mpsc::channel();
        CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
            Box::new(move |h| {
                CreateCoreWebView2EnvironmentWithOptions(None, &folder, &options, &h)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, env| {
                hr?;
                let _ = tx.send(env);
                Ok(())
            }),
        )
        .map_err(com)?;
        let env = rx.recv().ok().flatten().ok_or_else(none)?;

        let (tx, rx) = mpsc::channel();
        let e = env.clone();
        CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
            Box::new(move |h| {
                e.CreateCoreWebView2Controller(hwnd, &h)
                    .map_err(webview2_com::Error::WindowsError)
            }),
            Box::new(move |hr, c| {
                hr?;
                let _ = tx.send(c);
                Ok(())
            }),
        )
        .map_err(com)?;
        let controller = rx.recv().ok().flatten().ok_or_else(none)?;
        let mut size = RECT::default();
        GetClientRect(hwnd, &mut size)?;
        controller.SetBounds(size)?;
        // "Visible" to the browser though its window isn't shown: a hidden page gets no sound.
        // The page never changes, so nothing is drawn for it.
        controller.SetIsVisible(true)?;
        let view = controller.CoreWebView2()?;
        let settings = view.Settings()?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        if let Ok(v) = view.cast::<ICoreWebView2_19>() {
            let _ = v.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }

        let mut token = 0;
        let me = inner.clone();
        let mut login = Some(login);
        view.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |view, args| {
                let (Some(view), Some(args)) = (view, args) else {
                    return Ok(());
                };
                let mut raw = PWSTR::null();
                // Only the page itself talks, not something it opened.
                args.Source(&mut raw)?;
                if take_pwstr(raw) != me.kind.address {
                    return Ok(());
                }
                let mut raw = PWSTR::null();
                args.TryGetWebMessageAsString(&mut raw)?;
                let Ok(v) = serde_json::from_str::<Value>(&take_pwstr(raw)) else {
                    return Ok(());
                };
                if v["e"] == "loaded" {
                    if let Some(l) = login.take() {
                        let st = me.st.lock().unwrap();
                        let mut init = with_op(l, "init");
                        init["volume"] = st.volume.into();
                        init["eq"] = curve(&st.eq);
                        drop(st);
                        view.PostWebMessageAsJson(&HSTRING::from(init.to_string()))?;
                    }
                } else {
                    me.hear(n, &v);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NewWindowRequested(
            // Left to open: it's the service's sign-in, and it answers to the page that opened it.
            &NewWindowRequestedEventHandler::create(Box::new(|_, _| {
                WINDOW.with_borrow_mut(|w| {
                    if let Some(w) = w {
                        w.popup = true;
                    }
                });
                Ok(())
            })),
            &mut token,
        )?;
        view.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                if let Some(a) = args {
                    a.ProcessFailedKind(&mut kind)?;
                }
                // The browser starts its helpers again by itself.
                if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                    || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                {
                    WINDOW.with_borrow_mut(|w| {
                        if let Some(w) = w {
                            w.crashed = true;
                        }
                    });
                    PostQuitMessage(0);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.AddWebResourceRequestedFilter(
            &HSTRING::from(inner.kind.address),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        )?;
        let page = env.clone();
        // What every player needs for Listen Along comes before the page's own.
        let html = inner.kind.page.replacen(
            "<script>",
            &format!("<script>{}</script>\n<script>", timed::PAGE),
            1,
        );
        view.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let body = windows::Win32::UI::Shell::SHCreateMemStream(Some(html.as_bytes()));
                    let r = page.CreateWebResourceResponse(
                        body.as_ref(),
                        200,
                        w!("OK"),
                        w!("Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store"),
                    )?;
                    args.SetResponse(&r)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.Navigate(&HSTRING::from(inner.kind.address))?;
        WINDOW.with_borrow_mut(|w| {
            if let Some(w) = w {
                (w.view, w.controller) = (Some(view), Some(controller));
            }
        });
        Ok(())
    }
}

fn com(e: webview2_com::Error) -> windows::core::Error {
    match e {
        webview2_com::Error::WindowsError(e) => e,
        e => windows::core::Error::new(E_FAIL, format!("{e:?}")),
    }
}

fn none() -> windows::core::Error {
    E_POINTER.into()
}

extern "system" fn on_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: called by Windows for this thread's own window.
    unsafe {
        match msg {
            WM_WAKE => {
                // One at a time, without holding the window: a call may run messages.
                while let Some((what, view)) = WINDOW.with_borrow(|w| {
                    let w = w.as_ref()?;
                    Some((w.rx.try_recv().ok()?, w.view.clone()))
                }) {
                    act(hwnd, what, view);
                }
            }
            WM_TIMER if wp.0 == IDLE_TIMER => {
                log::info!("player: idle, ending it");
                let _ = DestroyWindow(hwnd);
            }
            WM_TIMER if wp.0 == POPUP_TIMER => {
                let _ = KillTimer(Some(hwnd), POPUP_TIMER);
                if !WINDOW.with_borrow(|w| w.as_ref().is_some_and(|w| w.popup)) {
                    act(hwnd, Do::Show(true), None);
                }
            }
            // Closed with the X: only ever seen while signing in.
            WM_CLOSE => {
                if let Some(i) = WINDOW.with_borrow(|w| w.as_ref().map(|w| w.inner.clone()))
                    && let Some(tx) = i.st.lock().unwrap().signing.take()
                {
                    let _ = tx.send(Err(String::new()));
                }
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

unsafe fn act(hwnd: HWND, what: Do, view: Option<ICoreWebView2>) {
    unsafe {
        match what {
            Do::Post(s) => {
                if let Some(v) = view
                    && let Err(e) = v.PostWebMessageAsJson(&HSTRING::from(s))
                {
                    log::warn!("player: {e}");
                }
            }
            Do::Show(true) => {
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(hwnd);
            }
            Do::Show(false) => {
                let _ = KillTimer(Some(hwnd), POPUP_TIMER);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            Do::Expect => {
                SetTimer(Some(hwnd), POPUP_TIMER, POPUP, None);
            }
            Do::Meter(on) => WINDOW.with_borrow_mut(|w| {
                let Some(w) = w else { return };
                w.meter = None;
                let mut pid = 0;
                if on && view.is_some_and(|v| v.BrowserProcessId(&mut pid).is_ok()) {
                    let (inner, n) = (w.inner.clone(), w.n);
                    w.meter = Some(meter::run(pid, move |l| inner.heard(n, l)));
                }
            }),
            Do::Idle(true) => {
                SetTimer(Some(hwnd), IDLE_TIMER, IDLE.as_millis() as u32, None);
            }
            Do::Idle(false) => {
                let _ = KillTimer(Some(hwnd), IDLE_TIMER);
            }
            Do::Quit => {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn failure(why: &str) -> Error {
        Error::Unavailable(why.into())
    }

    const KIND: Kind = Kind {
        name: "Test",
        page: "",
        address: "https://ember.invalid/",
        profile: "ember-no-such-deck",
        failure,
        outside: false,
    };

    /// A deck whose browser is up, as far as it knows; what it's told lands in the receiver.
    pub(crate) fn deck() -> (Deck, mpsc::Receiver<Do>) {
        let d = Deck::new(&KIND, std::env::temp_dir());
        let (tx, rx) = mpsc::channel();
        d.inner.st.lock().unwrap().host = Some(Host {
            n: 1,
            tx,
            hwnd: Arc::default(),
            ready: true,
        });
        (d, rx)
    }

    pub(crate) fn told(rx: &mpsc::Receiver<Do>) -> Vec<Value> {
        rx.try_iter()
            .filter_map(|d| match d {
                Do::Post(s) => serde_json::from_str(&s).ok(),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn says(d: &Deck, v: Value) {
        d.inner.hear(1, &v);
    }

    #[test]
    fn a_song_plays_and_the_next_follows() {
        let (d, rx) = deck();
        d.play("apple:song:1");
        assert_eq!(told(&rx), [json!({"op": "play", "ids": ["1"], "ms": 0})]);
        // Nothing is heard until the player says so.
        assert!(d.position().is_none());
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        assert!(
            matches!(d.events().try_recv(), Ok(Event::Started { id, duration_ms: Some(200_000) }) if id == "apple:song:1")
        );
        d.set_next(Some("apple:song:2"));
        d.set_next(Some("apple:song:2"));
        assert_eq!(told(&rx), [json!({"op": "next", "id": "2"})]);
        says(&d, json!({"e": "started", "id": "2", "duration": 100_000}));
        assert!(
            matches!(d.events().try_recv(), Ok(Event::Started { id, .. }) if id == "apple:song:2")
        );
        assert_eq!(d.position().unwrap().id, "apple:song:2");
        says(&d, json!({"e": "finished"}));
        assert!(matches!(d.events().try_recv(), Ok(Event::Finished)));
        assert!(d.position().is_none());
    }

    #[test]
    fn the_clock_runs_between_reports_and_stops_when_paused() {
        let (d, _rx) = deck();
        d.play("apple:song:1");
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        says(
            &d,
            json!({"e": "state", "id": "1", "ms": 50_000.0, "playing": true, "duration": 200_000}),
        );
        std::thread::sleep(Duration::from_millis(60));
        let p = d.position().unwrap();
        assert!((50_050..51_000).contains(&p.ms), "{}", p.ms);
        d.pause();
        // A report sent before the pause reached it doesn't start the clock again.
        says(
            &d,
            json!({"e": "state", "id": "1", "ms": 50_100.0, "playing": true, "duration": 200_000}),
        );
        let a = d.position().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(d.position().unwrap().ms, a.ms);
        assert!(a.paused);
        // Never past the end.
        says(
            &d,
            json!({"e": "state", "id": "1", "ms": 300_000.0, "playing": false, "duration": 200_000}),
        );
        assert_eq!(d.position().unwrap().ms, 200_000);
    }

    #[test]
    fn an_ended_browser_is_picked_up_where_it_was() {
        let (d, rx) = deck();
        d.play("apple:song:1");
        d.set_next(Some("apple:song:2"));
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        d.set_next(Some("apple:song:2"));
        says(
            &d,
            json!({"e": "state", "id": "1", "ms": 42_000.0, "playing": true, "duration": 200_000}),
        );
        d.pause();
        drop(rx);
        d.inner.ended(1, None);
        let st = d.inner.st.lock().unwrap();
        assert!(st.host.is_none());
        let v = start(&st);
        assert_eq!(v["ids"], json!(["1", "2"]));
        assert!((42_000..42_500).contains(&v["ms"].as_u64().unwrap()));
    }

    #[test]
    fn an_old_browser_says_nothing_any_more() {
        let (d, _rx) = deck();
        d.play("apple:song:1");
        d.inner.hear(7, &json!({"e": "started", "id": "1"}));
        d.inner.ended(7, Some(Error::Cancelled));
        assert!(d.events().try_recv().is_err());
        assert!(d.inner.st.lock().unwrap().host.is_some());
    }

    /// A page of our own in the hidden browser: whether it can play locked songs, and whether its
    /// sound (a faint bass tone) is measured from outside.
    #[test]
    #[ignore = "needs WebView2 and a sound device"]
    fn a_browser_is_measured_from_outside() {
        static LIVE: Kind = Kind {
            page: r#"<!doctype html><script>
                const say = (e, o) => chrome.webview.postMessage(JSON.stringify({ e, ...o }));
                chrome.webview.addEventListener('message', (m) => {
                  if (m.data.op === 'init') say('ready', { user: 1 });
                  if (m.data.op !== 'play') return;
                  const c = new AudioContext(), o = c.createOscillator(), g = c.createGain();
                  o.frequency.value = 60; g.gain.value = 0.02;
                  o.connect(g).connect(c.destination); o.start();
                  say('started', { id: '1', duration: 60000 });
                  navigator.requestMediaKeySystemAccess('com.widevine.alpha', [{ initDataTypes: ['cenc'],
                    audioCapabilities: [{ contentType: 'audio/mp4; codecs="mp4a.40.2"' }] }])
                    .then((a) => a.createMediaKeys())
                    .then(() => say('state', { id: '1', ms: 1000, playing: true, duration: 11111 }),
                          (x) => say('state', { id: '1', ms: 1000, playing: true, duration: 22222 }));
                });
                say('loaded');
            </script>"#,
            profile: "ember-live-test",
            outside: true,
            ..KIND
        };
        let d = Deck::new(&LIVE, std::env::temp_dir());
        d.set_login(Box::new(|_| Ok(json!({}))));
        d.play("test:1");
        let e = d.events().recv_timeout(Duration::from_secs(20));
        assert!(matches!(e, Ok(Event::Started { .. })), "{e:?}");
        let mut top = [0f32; 4];
        // As Discord and OBS listen: to us and what we started.
        let ours = Arc::new(Mutex::new(0f32));
        let loudest = ours.clone();
        let _shared = meter::run(std::process::id(), move |l| {
            let mut m = loudest.lock().unwrap();
            *m = m.max(l[0]);
        });
        for _ in 0..60 {
            let l = d.levels();
            if l[0] > top[0] {
                top = l;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let widevine = d.position().and_then(|p| p.duration_ms);
        let ours = *ours.lock().unwrap();
        println!("levels {top:?}, shared {ours}, locked songs {widevine:?}");
        d.stop();
        d.forget();
        // 0.02 at its peak is 0.014 on average, nearly all of it bass.
        assert!((0.009..0.02).contains(&top[0]) && top[0] > top[3] * 5.0);
        assert!(ours > 0.009, "screen sharing hears nothing");
        assert_eq!(widevine, Some(11_111));
    }

    #[test]
    fn a_song_that_cant_play_says_so() {
        let (d, _rx) = deck();
        d.play("apple:song:1");
        says(
            &d,
            json!({"e": "failed", "id": "1", "message": "CONTENT_UNAVAILABLE "}),
        );
        assert!(matches!(
            d.events().try_recv(),
            Ok(Event::Failed {
                error: Error::Unavailable(_),
                handed_over: false,
                ..
            })
        ));
    }

    #[test]
    fn the_meter_runs_while_watched() {
        let (d, rx) = deck();
        d.play("apple:song:1");
        says(&d, json!({"e": "started", "id": "1", "duration": 200_000}));
        told(&rx);
        assert_eq!(d.levels(), [0.0; 4]);
        d.levels();
        assert_eq!(told(&rx), [json!({"op": "meter", "on": true})]);
        says(&d, json!({"e": "levels", "v": [0.5, 0.25, 0.1, 0.0]}));
        assert_eq!(d.levels()[0], 0.5);
        d.inner.st.lock().unwrap().metered = Instant::now().checked_sub(WATCHED * 2);
        says(
            &d,
            json!({"e": "state", "id": "1", "ms": 1.0, "playing": true}),
        );
        assert_eq!(told(&rx), [json!({"op": "meter", "on": false})]);
    }
}
