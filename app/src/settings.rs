//! What the app remembers between runs: `settings.json` and `queue.json` in the config folder.

use music_core::audio::EqSettings;
use music_core::paths::{config_dir, write_atomic};
use music_core::player::Repeat;
use music_core::service::Service;
use music_core::yt::model::{Account, Chip, Track};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Slider position, 0..1 (the gain is its square).
    pub volume: f32,
    pub eq: EqSettings,
    /// "Flat", "Bass", "Vocal", "Treble", or empty for custom.
    pub eq_preset: String,
    /// Logical pixels: the size a first start (or one without `place`) opens at.
    pub window: (f32, f32),
    /// Where the window was: x, y, width, height in screen pixels, and maximized.
    pub place: Option<(i32, i32, i32, i32, bool)>,
    pub sidebar_collapsed: bool,
    pub panel_open: bool,
    pub panel_tab: i32,
    /// Playlists hidden from the app (YouTube playlists that aren't music), by id.
    pub hidden_playlists: Vec<String>,
    /// The sidebar's playlists in the order you dragged them into, by id (ones not in it, new
    /// since, go first).
    pub playlist_order: Vec<String>,
    /// Your name in Listen Along.
    pub together_name: String,
    /// Lyrics are also looked up on Unison and LRCLIB, which are sent the song's details.
    pub lyrics_third_party: bool,
    /// How the library's Albums are sorted and grouped.
    pub album_sort: crate::albums::AlbumSort,
    /// The autoplay choice last picked ("Familiar", "Discover"…), by its label.
    pub autoplay_mode: String,
    /// Discord shows what's playing ("Listening to Ember").
    pub discord: bool,
    /// The accent follows the playing song's cover.
    pub song_accent: bool,
    /// Songs played are logged (on this PC only) for the Artists page's stats.
    pub listening_history: bool,
    /// The music service signed in to (last).
    pub service: Service,
    /// Whose account each service signed in to is, as last heard: shown without asking them all.
    pub accounts: HashMap<Service, Account>,
    /// Spotify's Client ID, when one was typed in.
    pub spotify_client_id: String,
    /// Shown under the empty search field, latest first (kept with the listening history).
    pub recent_searches: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            volume: 1.0,
            eq: EqSettings::default(),
            eq_preset: "Flat".into(),
            window: (1280.0, 800.0),
            place: None,
            sidebar_collapsed: false,
            panel_open: false,
            panel_tab: 1,
            hidden_playlists: Vec::new(),
            playlist_order: Vec::new(),
            together_name: default_name(),
            lyrics_third_party: true,
            album_sort: Default::default(),
            autoplay_mode: String::new(),
            discord: true,
            song_accent: true,
            listening_history: true,
            service: Service::default(),
            accounts: HashMap::new(),
            spotify_client_id: String::new(),
            recent_searches: Vec::new(),
        }
    }
}

/// A Listen Along name that doesn't give away the Windows account's: "Ember listener 417".
pub(crate) fn default_name() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        % 900
        + 100;
    format!("Ember listener {n}")
}

/// Whether `name` is one `default_name` made up.
pub(crate) fn is_default_name(name: &str) -> bool {
    name.strip_prefix("Ember listener ")
        .is_some_and(|n| n.len() == 3 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The queue as it was, in play order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedQueue {
    pub tracks: Vec<Track>,
    pub at: usize,
    pub position_ms: u64,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// The queue is a radio: the song it grows from, its choices and the one picked.
    pub autoplay: Option<(String, Vec<Chip>, usize)>,
    /// Shuffled: where each of `tracks` (play order) was in the queue before shuffling, so
    /// turning shuffle off after a restart goes back to that order. Empty when not shuffled.
    pub shuffled_from: Vec<usize>,
}

pub(crate) fn load<T: for<'a> Deserialize<'a> + Default>(name: &str) -> T {
    std::fs::read(config_dir().join(name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub(crate) fn save<T: Serialize>(name: &str, v: &T) {
    let json = serde_json::to_vec(v).expect("json");
    if let Err(e) = write_atomic(&config_dir().join(name), &json) {
        log::warn!("saving {name}: {e}");
    }
}

impl Settings {
    pub fn load() -> Self {
        let mut s: Settings = load("settings.json");
        // Older versions defaulted to the Windows user name, which friends would see.
        if std::env::var("USERNAME").is_ok_and(|u| !u.is_empty() && u == s.together_name) {
            s.together_name = default_name();
        }
        s
    }

    pub fn save(&self) {
        save("settings.json", self)
    }
}

impl SavedQueue {
    pub fn load() -> Self {
        load("queue.json")
    }

    pub fn save(&self) {
        save("queue.json", self)
    }

    fn park_name(s: Service) -> String {
        format!("queue-{}.json", format!("{s:?}").to_lowercase())
    }

    /// Kept while another service than `s`, whose songs these are, is in use.
    pub fn park(&self, s: Service) {
        save(&Self::park_name(s), self)
    }

    /// What `park` kept (nothing: an empty one), which is in use or forgotten from here on.
    pub fn parked(s: Service) -> Self {
        let name = Self::park_name(s);
        let q = load(&name);
        let _ = std::fs::remove_file(config_dir().join(name));
        q
    }
}

/// Play counts looked up earlier (video id → count, unix time), kept a week: they change
/// slowly, and each lookup costs a request.
pub fn load_plays() -> std::collections::HashMap<String, (u64, u64)> {
    let path = music_core::paths::cache_dir().join("plays.json");
    let mut m: std::collections::HashMap<String, (u64, u64)> = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let week_ago = music_core::paths::unix_now().saturating_sub(7 * 24 * 3600);
    m.retain(|_, (_, t)| *t >= week_ago);
    m
}

pub fn save_plays(m: &std::collections::HashMap<String, (u64, u64)>) {
    let json = serde_json::to_vec(m).expect("json");
    let _ =
        music_core::paths::write_atomic(&music_core::paths::cache_dir().join("plays.json"), &json);
}
