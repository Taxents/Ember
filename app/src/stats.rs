//! Listening stats. YouTube keeps no per-listener counts it would share, so every song heard in
//! Ember (long enough to count, as for YouTube's history) goes into `listens.jsonl` in the config
//! folder, and the Artists page adds them up: who and what you play most, who's rising, who's
//! fading. Live radio isn't logged.
//!
//! One history whatever the service: the same artist, song or album played on two of them adds up
//! as one, told by name since each has ids of its own. What a total opens is the id on the service
//! in use when that's known, else another's, looked up when it's clicked (see `here`).
//!
//! The file is JSON lines, only ever appended to: a song's details once (and again if they
//! change), then one short line per play, `[unix time, video id, seconds heard]`. A year of
//! heavy listening is a few hundred kB, read in a moment at start.

use crate::import::title_of;
use crate::search::plain;
use music_core::service::Service;
use music_core::yt::model::{Named, Thumb, Track};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const FILE: &str = "listens.jsonl";
const DAY: u64 = 24 * 3600;
/// "This month" when telling who's rising or fading.
const MONTH: u64 = 30 * DAY;
/// What "before" is compared with: the three months before this one.
const BEFORE: u64 = 3 * MONTH;

/// A song as the log keeps it: enough to list it and play it again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Song {
    #[serde(rename = "s")]
    pub id: String,
    #[serde(rename = "t")]
    pub title: String,
    /// Name and browse id.
    #[serde(rename = "a", default)]
    pub artists: Vec<(String, Option<String>)>,
    #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
    pub album: Option<(String, Option<String>)>,
    /// Its largest picture: url, width, height.
    #[serde(rename = "i", default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<(String, u32, u32)>,
    #[serde(rename = "d", default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl Song {
    pub fn of(t: &Track) -> Song {
        Song {
            id: t.video_id.clone(),
            title: t.title.clone(),
            artists: t
                .artists
                .iter()
                .map(|a| (a.name.clone(), a.id.clone()))
                .collect(),
            album: t
                .album
                .as_ref()
                .filter(|a| !a.name.is_empty())
                .map(|a| (a.name.clone(), a.id.clone())),
            thumb: t
                .thumbs
                .iter()
                .max_by_key(|th| th.width)
                .map(|th| (th.url.clone(), th.width, th.height)),
            duration_ms: t.duration_ms,
        }
    }

    pub fn track(&self) -> Track {
        let named = |(name, id): &(String, Option<String>)| Named {
            name: name.clone(),
            id: id.clone(),
        };
        Track {
            video_id: self.id.clone(),
            title: self.title.clone(),
            artists: self.artists.iter().map(named).collect(),
            album: self.album.as_ref().map(named),
            duration_ms: self.duration_ms,
            thumbs: self.thumbs(),
            ..Default::default()
        }
    }

    pub fn thumbs(&self) -> Vec<Thumb> {
        self.thumb
            .iter()
            .map(|(url, width, height)| Thumb {
                url: url.clone(),
                width: *width,
                height: *height,
            })
            .collect()
    }
}

/// A line of the file.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Play(u64, String, u32),
    Song(Song),
}

/// One play: when it started being heard, the song (an index into the log's songs), and how
/// long was heard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Play {
    pub at: u64,
    pub song: usize,
    pub secs: u32,
}

#[derive(Debug, Default, Clone)]
pub struct Log {
    pub songs: Vec<Song>,
    index: HashMap<String, usize>,
    pub plays: Vec<Play>,
    /// The service in use, whose ids totals lead to where they can.
    pub service: Service,
}

impl Log {
    /// The log as written. A line that doesn't read (half a line, after a crash) is skipped.
    pub fn parse(text: &str) -> Log {
        let mut log = Log::default();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<Line>(line) {
                Ok(Line::Song(s)) => {
                    log.put(s);
                }
                Ok(Line::Play(at, id, secs)) => {
                    if let Some(&song) = log.index.get(&id) {
                        log.push(Play { at, song, secs });
                    }
                }
                Err(_) => {}
            }
        }
        log
    }

    /// An empty log, for `service`.
    pub fn on(service: Service) -> Log {
        Log {
            service,
            ..Log::default()
        }
    }

    pub fn load(service: Service) -> Log {
        let path = music_core::paths::config_dir().join(FILE);
        let log = std::fs::read_to_string(path)
            .map(|t| Log::parse(&t))
            .unwrap_or_default();
        Log { service, ..log }
    }

    /// Whether `id` is the service in use's own.
    pub fn own(&self, id: &str) -> bool {
        Service::of(id) == self.service
    }

    /// Adds a play, returning the lines that record it: the song's details first when they're
    /// new or changed.
    pub fn add(&mut self, t: &Track, at: u64, secs: u32) -> String {
        let s = Song::of(t);
        let mut out = String::new();
        let known = self.index.get(&s.id).map(|&i| &self.songs[i]);
        if known != Some(&s) {
            out += &serde_json::to_string(&Line::Song(s.clone())).expect("json");
            out.push('\n');
        }
        let song = self.put(s);
        self.push(Play { at, song, secs });
        out += &serde_json::to_string(&Line::Play(at, t.video_id.clone(), secs)).expect("json");
        out.push('\n');
        out
    }

    /// Forgets every play: the file goes.
    pub fn clear() {
        let path = music_core::paths::config_dir().join(FILE);
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("clearing {FILE}: {e}");
        }
    }

    /// Adds a play and appends it to the file.
    pub fn record(&mut self, t: &Track, at: u64, secs: u32) {
        use std::io::Write;
        let lines = self.add(t, at, secs);
        let path = music_core::paths::config_dir().join(FILE);
        let res = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(lines.as_bytes()));
        if let Err(e) = res {
            log::warn!("saving {FILE}: {e}");
        }
    }

    /// A play, or the last one again heard for longer (logged once it counted, then when it
    /// ended): same start, same song.
    fn push(&mut self, p: Play) {
        match self.plays.last_mut() {
            Some(last) if last.at == p.at && last.song == p.song => last.secs = p.secs,
            _ => self.plays.push(p),
        }
    }

    /// Keeps a song's details (the latest win), returning its index.
    fn put(&mut self, s: Song) -> usize {
        match self.index.get(&s.id) {
            Some(&i) => {
                self.songs[i] = s;
                i
            }
            None => {
                self.index.insert(s.id.clone(), self.songs.len());
                self.songs.push(s);
                self.songs.len() - 1
            }
        }
    }
}

/// How far back the Artists page looks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Period {
    Week,
    TwoWeeks,
    Month,
    HalfYear,
    Year,
    All,
}

impl Period {
    pub const EVERY: [Period; 6] = [
        Period::Week,
        Period::TwoWeeks,
        Period::Month,
        Period::HalfYear,
        Period::Year,
        Period::All,
    ];

    /// As it goes in the page's route.
    pub fn id(self) -> &'static str {
        match self {
            Period::Week => "1w",
            Period::TwoWeeks => "2w",
            Period::Month => "1m",
            Period::HalfYear => "6m",
            Period::Year => "1y",
            Period::All => "all",
        }
    }

    pub fn from_id(id: &str) -> Period {
        Period::EVERY
            .into_iter()
            .find(|p| p.id() == id)
            .unwrap_or(Period::Month)
    }

    /// "in the last month".
    pub fn phrase(self) -> &'static str {
        match self {
            Period::Week => "in the last week",
            Period::TwoWeeks => "in the last 2 weeks",
            Period::Month => "in the last month",
            Period::HalfYear => "in the last 6 months",
            Period::Year => "in the last year",
            Period::All => "since you started listening in Ember",
        }
    }

    /// When it starts, as unix time.
    pub fn since(self, now: u64) -> u64 {
        match self {
            Period::Week => now.saturating_sub(7 * DAY),
            Period::TwoWeeks => now.saturating_sub(14 * DAY),
            Period::Month => now.saturating_sub(30 * DAY),
            Period::HalfYear => now.saturating_sub(182 * DAY),
            Period::Year => now.saturating_sub(365 * DAY),
            Period::All => 0,
        }
    }
}

/// An artist, song or album added up over some time.
#[derive(Debug, Clone, PartialEq)]
pub struct Total {
    /// What tells them apart, on every service: the name, as `artist_key` and the others put it.
    pub key: String,
    pub name: String,
    /// Browse id (artists, albums) or video id (songs): the service in use's when it's known,
    /// else another's.
    pub id: Option<String>,
    pub plays: u32,
    pub secs: u64,
    /// The song heard longest among these plays (an index into the log's songs), for a
    /// picture. For a song, the one `id` names.
    pub top_song: usize,
    /// The first and last play counted.
    pub first: u64,
    pub last: u64,
}

/// A name however it's written ("Beyoncé", "BEYONCE"). One without letters stays as it is ("¥$").
pub fn same(name: &str) -> String {
    let p = plain(name);
    if p.is_empty() {
        name.trim().to_lowercase()
    } else {
        p
    }
}

/// What a song or album leads to: its key, name and id.
type Key = (String, String, Option<String>);

/// Who a song counts for: each of its artists, in full.
fn artists(s: &Song) -> Vec<Key> {
    let mut out: Vec<Key> = Vec::new();
    for (name, id) in &s.artists {
        let key = same(name);
        if !out.iter().any(|a| a.0 == key) {
            out.push((key, name.clone(), id.clone()));
        }
    }
    out
}

/// The same song on any service: its title without what services add to it, and its first artist.
pub fn song_key(s: &Song) -> String {
    let by = s.artists.first().map(|a| same(&a.0)).unwrap_or_default();
    format!("{}|{by}", same(title_of(&s.title)))
}

fn song_keys(s: &Song) -> Vec<Key> {
    vec![(song_key(s), s.title.clone(), Some(s.id.clone()))]
}

/// An album's title as every service has it: Apple says in it what kind it is.
pub fn album_title(name: &str) -> &str {
    let cut = |end| name.strip_suffix(end);
    cut(" - Single").or_else(|| cut(" - EP")).unwrap_or(name)
}

/// Each song's album, by the song's index. Albums of one title are the same when they share an id
/// or an artist: a soundtrack's songs are all by someone else, and two albums called "Greatest
/// Hits" aren't one.
fn albums(log: &Log) -> Vec<Vec<Key>> {
    #[derive(Default)]
    struct Group {
        ids: HashSet<String>,
        by: HashSet<String>,
    }
    let by = |s: &Song| s.artists.first().map(|a| same(&a.0)).unwrap_or_default();
    let mut titled: HashMap<String, Vec<Group>> = HashMap::new();
    for s in &log.songs {
        let Some((name, id)) = &s.album else { continue };
        let groups = titled.entry(same(album_title(name))).or_default();
        let mut all = Group::default();
        all.by.insert(by(s));
        all.ids.extend(id.clone());
        groups.retain_mut(|g| {
            let one = !g.by.is_disjoint(&all.by) || !g.ids.is_disjoint(&all.ids);
            if one {
                all.by.extend(g.by.drain());
                all.ids.extend(g.ids.drain());
            }
            !one
        });
        groups.push(all);
    }
    let key = |s: &Song| {
        let (name, id) = s.album.as_ref()?;
        let title = same(album_title(name));
        let at = titled[&title].iter().position(|g| g.by.contains(&by(s)))?;
        let name = album_title(name).to_string();
        Some((format!("{title}|{at}"), name, id.clone()))
    };
    log.songs
        .iter()
        .map(|s| key(s).into_iter().collect())
        .collect()
}

/// Plays from `since` until (not including) `until`, added up by each song's `keys` (by its
/// index), most heard first.
fn sum(log: &Log, since: u64, until: u64, keys: &[Vec<Key>]) -> Vec<Total> {
    let mut totals: HashMap<&str, Total> = HashMap::new();
    // Per total, seconds per song.
    let mut by_song: HashMap<&str, HashMap<usize, u64>> = HashMap::new();
    for p in log.plays.iter().filter(|p| p.at >= since && p.at < until) {
        for (key, name, _) in &keys[p.song] {
            let t = totals.entry(key).or_insert_with(|| Total {
                key: key.clone(),
                name: name.clone(),
                id: None,
                plays: 0,
                secs: 0,
                top_song: p.song,
                first: p.at,
                last: p.at,
            });
            t.plays += 1;
            t.secs += u64::from(p.secs);
            t.first = t.first.min(p.at);
            t.last = t.last.max(p.at);
            // The name as last seen.
            if p.at >= t.last {
                t.name = name.clone();
            }
            *by_song.entry(key).or_default().entry(p.song).or_default() += u64::from(p.secs);
        }
    }
    // What the service in use calls each, from any song of its own, heard in this time or not.
    let mut own: HashMap<&str, &str> = HashMap::new();
    for (key, _, id) in keys.iter().flatten() {
        if let Some(id) = id.as_deref().filter(|id| log.own(id)) {
            own.insert(key, id);
        }
    }
    let mut out: Vec<Total> = totals
        .into_values()
        .map(|mut t| {
            let songs = &by_song[t.key.as_str()];
            let most = |&(&i, &secs): &(&usize, &u64)| (secs, std::cmp::Reverse(i));
            if let Some((&i, _)) = songs.iter().max_by_key(most) {
                t.top_song = i;
            }
            // The id of the most heard one that's the service's own, else that it has, else
            // another service's.
            let id = |i: usize| {
                let k = keys[i].iter().find(|k| k.0 == t.key)?;
                k.2.as_deref()
            };
            let heard = |ours: bool| {
                songs
                    .iter()
                    .filter(|&(&i, _)| id(i).is_some_and(|id| !ours || log.own(id)))
                    .max_by_key(most)
                    .and_then(|(&i, _)| id(i))
            };
            t.id = heard(true)
                .or_else(|| own.get(t.key.as_str()).copied())
                .or_else(|| heard(false))
                .map(str::to_string);
            t
        })
        .collect();
    out.sort_by(|a, b| {
        (b.secs, b.plays)
            .cmp(&(a.secs, a.plays))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// The songs `keys` picks, each total standing for the song it names.
fn sum_songs(log: &Log, since: u64, until: u64, keys: &[Vec<Key>]) -> Vec<Total> {
    let mut out = sum(log, since, until, keys);
    for t in &mut out {
        if let Some(&i) = t.id.as_ref().and_then(|id| log.index.get(id)) {
            t.top_song = i;
        }
    }
    out
}

pub fn top_artists(log: &Log, since: u64, until: u64) -> Vec<Total> {
    let keys: Vec<_> = log.songs.iter().map(artists).collect();
    sum(log, since, until, &keys)
}

pub fn top_songs(log: &Log, since: u64, until: u64) -> Vec<Total> {
    let keys: Vec<_> = log.songs.iter().map(song_keys).collect();
    sum_songs(log, since, until, &keys)
}

pub fn top_albums(log: &Log, since: u64, until: u64) -> Vec<Total> {
    sum(log, since, until, &albums(log))
}

/// An artist's most heard songs from `since` on.
pub fn songs_by(log: &Log, artist: &str, since: u64, until: u64) -> Vec<Total> {
    let theirs = |s: &Song| {
        if s.artists.iter().any(|a| same(&a.0) == artist) {
            song_keys(s)
        } else {
            Vec::new()
        }
    };
    let keys: Vec<_> = log.songs.iter().map(theirs).collect();
    sum_songs(log, since, until, &keys)
}

/// When each artist was first heard, by key.
pub fn first_heard(log: &Log) -> HashMap<String, u64> {
    let keys: Vec<_> = log.songs.iter().map(artists).collect();
    let mut out: HashMap<String, u64> = HashMap::new();
    for p in &log.plays {
        for (key, _, _) in &keys[p.song] {
            match out.get_mut(key) {
                Some(at) => *at = (*at).min(p.at),
                None => {
                    out.insert(key.clone(), p.at);
                }
            }
        }
    }
    out
}

/// An artist this month next to how they were before.
#[derive(Debug, Clone, PartialEq)]
pub struct Trend {
    /// This month (for rising) or the months before (for fading).
    pub total: Total,
    /// Seconds a month this month, and over the three months before.
    pub now: u64,
    pub before: u64,
}

/// Each artist's seconds this month and per month over the three before.
fn months(log: &Log, now: u64) -> (Vec<Total>, HashMap<String, Total>) {
    let this = top_artists(log, now.saturating_sub(MONTH), u64::MAX);
    let before = top_artists(
        log,
        now.saturating_sub(MONTH + BEFORE),
        now.saturating_sub(MONTH),
    )
    .into_iter()
    .map(|t| (t.key.clone(), t))
    .collect();
    (this, before)
}

/// Artists heard much more this month than in the three before: at least twice as much a month,
/// and some real listening (3 plays, 10 minutes). Ones new this month are `new_artists`.
pub fn rising(log: &Log, now: u64) -> Vec<Trend> {
    let (this, before) = months(log, now);
    let first = first_heard(log);
    let fresh = now.saturating_sub(MONTH);
    let mut out: Vec<Trend> = this
        .into_iter()
        .filter(|t| t.plays >= 3 && t.secs >= 600)
        .filter(|t| first.get(&t.key).is_some_and(|&f| f < fresh))
        .map(|t| {
            let was = before.get(&t.key).map_or(0, |b| b.secs) / 3;
            Trend {
                now: t.secs,
                before: was,
                total: t,
            }
        })
        .filter(|t| t.now >= 2 * t.before)
        .collect();
    out.sort_by_key(|t| std::cmp::Reverse(t.now - t.before));
    out
}

/// Artists heard first this month, with some real listening (2 plays).
pub fn new_artists(log: &Log, now: u64) -> Vec<Total> {
    let first = first_heard(log);
    let fresh = now.saturating_sub(MONTH);
    top_artists(log, fresh, u64::MAX)
        .into_iter()
        .filter(|t| t.plays >= 2 && first.get(&t.key).is_some_and(|&f| f >= fresh))
        .collect()
}

/// Artists played a lot in the three months before this one (5 plays, half an hour a month)
/// and a third as much or less this month.
pub fn fading(log: &Log, now: u64) -> Vec<Trend> {
    let (this, before) = months(log, now);
    let this: HashMap<String, u64> = this.into_iter().map(|t| (t.key, t.secs)).collect();
    let mut out: Vec<Trend> = before
        .into_values()
        .map(|t| Trend {
            now: this.get(&t.key).copied().unwrap_or(0),
            before: t.secs / 3,
            total: t,
        })
        .filter(|t| t.total.plays >= 5 && t.before >= 1800 && t.now * 3 <= t.before)
        .collect();
    out.sort_by(|a, b| {
        (b.before - b.now)
            .cmp(&(a.before - a.now))
            .then_with(|| a.total.name.cmp(&b.total.name))
    });
    out
}

/// "45 min", "3 h 20 min", "120 h".
pub fn duration(secs: u64) -> String {
    let mins = secs / 60;
    match mins {
        0 => "<1 min".into(),
        1..60 => format!("{mins} min"),
        60..6000 if !mins.is_multiple_of(60) => format!("{} h {} min", mins / 60, mins % 60),
        _ => format!("{} h", mins / 60),
    }
}

/// "1 play", "12 plays".
pub fn plays(n: u32) -> String {
    if n == 1 {
        "1 play".into()
    } else {
        format!("{n} plays")
    }
}

/// Unix time as "3 Mar 2026" (UTC).
pub fn date(at: u64) -> String {
    let (y, m, d) = civil(at / DAY);
    format!("{d} {} {y}", MONTHS[m as usize - 1])
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Days since 1970-01-01 as year, month (1–12), day (Howard Hinnant's `civil_from_days`).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_790_000_000;

    fn track(id: &str, artists: &[(&str, &str)], album: Option<&str>) -> Track {
        Track {
            video_id: id.into(),
            title: format!("Song {id}"),
            artists: artists
                .iter()
                .map(|(n, i)| Named {
                    name: (*n).into(),
                    id: (!i.is_empty()).then(|| (*i).into()),
                })
                .collect(),
            album: album.map(|a| Named {
                name: a.into(),
                id: Some(format!("MPRE{a}")),
            }),
            duration_ms: Some(200_000),
            thumbs: vec![
                Thumb {
                    url: "small".into(),
                    width: 60,
                    height: 60,
                },
                Thumb {
                    url: "big".into(),
                    width: 544,
                    height: 544,
                },
            ],
            ..Default::default()
        }
    }

    /// `n` plays of `secs` each, `days_ago` days back.
    fn play(log: &mut Log, t: &Track, days_ago: u64, n: u32, secs: u32) {
        for i in 0..n {
            log.add(t, NOW - days_ago * DAY + u64::from(i), secs);
        }
    }

    fn named(id: &str, title: &str, by: &[(&str, &str)], album: (&str, &str)) -> Track {
        Track {
            title: title.into(),
            album: Some(Named {
                name: album.0.into(),
                id: Some(album.1.into()),
            }),
            ..track(id, by, None)
        }
    }

    #[test]
    fn plays_on_every_service_add_up() {
        let mut log = Log::default();
        let yt = named(
            "yt1",
            "Starboy (feat. Daft Punk)",
            &[("The Weeknd", "UCw"), ("Daft Punk", "UCd")],
            ("Starboy", "MPREs"),
        );
        let ap = named(
            "apple:song:1",
            "Starboy",
            &[("The Weeknd", "apple:artist:w")],
            ("Starboy - Single", "apple:album:s"),
        );
        // Only ever heard on YouTube Music.
        let old = named("yt2", "Often", &[("The Weeknd", "UCw")], ("Often", "MPREo"));
        play(&mut log, &yt, 40, 5, 200);
        play(&mut log, &old, 40, 9, 200);
        play(&mut log, &ap, 1, 2, 200);
        log.service = Service::Apple;

        let a = top_artists(&log, 0, u64::MAX);
        assert_eq!((a[0].name.as_str(), a[0].plays), ("The Weeknd", 16));
        assert_eq!(a[0].id.as_deref(), Some("apple:artist:w"));
        // Never heard on Apple Music: YouTube Music's, to be looked up.
        assert_eq!(a[1].id.as_deref(), Some("UCd"));

        let s = top_songs(&log, 0, u64::MAX);
        assert_eq!((s[0].name.as_str(), s[0].plays), ("Often", 9));
        assert_eq!(s[0].id.as_deref(), Some("yt2"));
        assert_eq!((s[1].plays, s[1].id.as_deref()), (7, Some("apple:song:1")));
        assert_eq!(log.songs[s[1].top_song].id, "apple:song:1");
        // The service's own, even for a time it wasn't played there.
        let before = top_songs(&log, 0, NOW - 30 * DAY);
        assert_eq!(before[1].id.as_deref(), Some("apple:song:1"));
        assert_eq!(songs_by(&log, &a[0].key, 0, u64::MAX).len(), 2);

        let al = top_albums(&log, 0, u64::MAX);
        assert_eq!((al[1].name.as_str(), al[1].plays), ("Starboy", 7));
        assert_eq!(al[1].id.as_deref(), Some("apple:album:s"));

        // Back on YouTube Music: its own again.
        log.service = Service::YouTube;
        assert_eq!(top_songs(&log, 0, u64::MAX)[1].id.as_deref(), Some("yt1"));
        // Known for over a month, so not new, whatever they're played on now.
        assert!(new_artists(&log, NOW).is_empty());
    }

    #[test]
    fn albums_of_one_title_are_told_apart() {
        let mut log = Log::default();
        let one = |id: &str, by: &str, album: (&str, &str)| named(id, id, &[(by, "")], album);
        // A soundtrack: one album, a different artist on every song.
        play(&mut log, &one("a", "Justice", ("Film", "MPREf")), 1, 1, 100);
        play(
            &mut log,
            &one("b", "Yung Lean", ("Film", "MPREf")),
            1,
            1,
            100,
        );
        let there = one("apple:song:c", "Yung Lean", ("Film", "apple:album:f"));
        play(&mut log, &there, 1, 1, 100);
        play(
            &mut log,
            &one("d", "Queen", ("Greatest Hits", "MPREq")),
            1,
            1,
            90,
        );
        play(
            &mut log,
            &one("e", "ABBA", ("Greatest Hits", "MPREa")),
            1,
            1,
            80,
        );
        let al = top_albums(&log, 0, u64::MAX);
        let got: Vec<_> = al.iter().map(|t| (t.name.as_str(), t.plays)).collect();
        assert_eq!(
            got,
            [("Film", 3), ("Greatest Hits", 1), ("Greatest Hits", 1)]
        );
    }

    #[test]
    fn names_without_letters_stay_apart() {
        assert_ne!(same("¥$"), same("!!!"));
        assert_eq!(same("BEYONCÉ"), same("Beyonce"));
    }

    #[test]
    fn a_play_logged_when_it_counts_is_updated_when_it_ends() {
        let mut log = Log::default();
        let a = track("a", &[("Ada", "UCada")], None);
        let mut text = log.add(&a, 100, 30);
        text += &log.add(&a, 100, 185);
        // The same song again later is another play.
        text += &log.add(&a, 400, 40);
        let want = vec![
            Play {
                at: 100,
                song: 0,
                secs: 185,
            },
            Play {
                at: 400,
                song: 0,
                secs: 40,
            },
        ];
        assert_eq!(log.plays, want);
        assert_eq!(Log::parse(&text).plays, want);
    }

    #[test]
    fn the_file_reads_back_as_written() {
        let mut log = Log::default();
        let a = track("a", &[("Ada", "UCada")], Some("First"));
        let mut text = log.add(&a, 100, 180);
        text += &log.add(&a, 200, 190);
        // A song's details go in once, and again only when they change.
        assert_eq!(text.lines().count(), 3);
        let mut renamed = a.clone();
        renamed.title = "Song a (Remastered)".into();
        text += &log.add(&renamed, 300, 30);
        assert_eq!(text.lines().count(), 5);
        // A torn last line is skipped.
        text += "[400,\"a\",";
        let back = Log::parse(&text);
        assert_eq!(back.plays, log.plays);
        assert_eq!(back.songs, log.songs);
        assert_eq!(back.songs[0].title, "Song a (Remastered)");
        assert_eq!(back.songs[0].thumb.as_ref().unwrap().0, "big");
        let t = back.songs[0].track();
        assert_eq!(t.artists[0].id.as_deref(), Some("UCada"));
        assert_eq!(t.album.unwrap().name, "First");
        // A play line is short.
        assert!(text.lines().nth(1).unwrap().len() < 20);
    }

    #[test]
    fn totals_add_up_by_artist_song_and_album() {
        let mut log = Log::default();
        let a = track("a", &[("Ada", "UCada")], Some("First"));
        let b = track("b", &[("Ada", "UCada"), ("Bo", "UCbo")], Some("First"));
        let c = track("c", &[("Cy", "")], None);
        play(&mut log, &a, 2, 3, 200);
        play(&mut log, &b, 3, 1, 100);
        play(&mut log, &c, 1, 5, 100);
        // Long ago: outside the last month.
        play(&mut log, &c, 100, 10, 200);

        let since = Period::Month.since(NOW);
        let top = top_artists(&log, since, u64::MAX);
        let names: Vec<&str> = top.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Ada", "Cy", "Bo"]);
        assert_eq!((top[0].plays, top[0].secs), (4, 700));
        assert_eq!(top[0].id.as_deref(), Some("UCada"));
        assert_eq!(log.songs[top[0].top_song].id, "a");
        // An artist without an id has no page to open.
        assert_eq!(top[1].key, "cy");
        assert_eq!(top[1].id, None);

        let all = top_artists(&log, Period::All.since(NOW), u64::MAX);
        assert_eq!(all[0].name, "Cy");
        assert_eq!(all[0].plays, 15);

        let songs = top_songs(&log, since, u64::MAX);
        assert_eq!(songs[0].id.as_deref(), Some("a"));
        assert_eq!(songs.len(), 3);

        let albums = top_albums(&log, since, u64::MAX);
        assert_eq!(albums.len(), 1);
        assert_eq!((albums[0].name.as_str(), albums[0].plays), ("First", 4));

        let by = songs_by(&log, "ada", since, u64::MAX);
        let ids: Vec<_> = by.iter().filter_map(|t| t.id.as_deref()).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn first_heard_is_the_earliest_play() {
        let mut log = Log::default();
        let a = track("a", &[("Ada", "UCada")], None);
        play(&mut log, &a, 3, 1, 100);
        play(&mut log, &a, 40, 1, 100);
        play(&mut log, &a, 1, 1, 100);
        assert_eq!(first_heard(&log)["ada"], NOW - 40 * DAY);
    }

    #[test]
    fn rising_new_and_fading() {
        let mut log = Log::default();
        let up = track("up", &[("Up", "UCup")], None);
        let steady = track("steady", &[("Steady", "UCsteady")], None);
        let down = track("down", &[("Down", "UCdown")], None);
        let new = track("new", &[("New", "UCnew")], None);
        // Up: a little before, a lot now.
        play(&mut log, &up, 60, 2, 200);
        play(&mut log, &up, 5, 10, 200);
        // Steady: the same each month.
        for m in 0..4 {
            play(&mut log, &steady, 5 + 30 * m, 6, 200);
        }
        // Down: a lot before, once now.
        play(&mut log, &down, 50, 20, 200);
        play(&mut log, &down, 80, 20, 200);
        play(&mut log, &down, 5, 1, 200);
        // New: first heard this month.
        play(&mut log, &new, 3, 4, 200);

        let r: Vec<String> = rising(&log, NOW)
            .into_iter()
            .map(|t| t.total.name)
            .collect();
        assert_eq!(r, ["Up"]);
        let n: Vec<String> = new_artists(&log, NOW).into_iter().map(|t| t.name).collect();
        assert_eq!(n, ["New"]);
        let f = fading(&log, NOW);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].total.name, "Down");
        assert_eq!(f[0].now, 200);
        assert_eq!(f[0].total.last, NOW - 50 * DAY + 19);
    }

    #[test]
    fn periods_go_through_the_route() {
        for p in Period::EVERY {
            assert_eq!(Period::from_id(p.id()), p);
        }
        assert_eq!(Period::from_id(""), Period::Month);
        assert_eq!(Period::All.since(NOW), 0);
    }

    #[test]
    fn durations_and_dates_read_well() {
        assert_eq!(duration(30), "<1 min");
        assert_eq!(duration(45 * 60), "45 min");
        assert_eq!(duration(200 * 60), "3 h 20 min");
        assert_eq!(duration(180 * 60), "3 h");
        assert_eq!(duration(120 * 3600 + 300), "120 h");
        assert_eq!(plays(1), "1 play");
        assert_eq!(plays(3), "3 plays");
        assert_eq!(date(0), "1 Jan 1970");
        // 2026-10-25 12:00 UTC.
        assert_eq!(date(1_792_929_600), "25 Oct 2026");
        assert_eq!(date(1_709_251_200), "1 Mar 2024"); // after a leap day
        assert_eq!(date(1_709_164_800), "29 Feb 2024");
    }
}
