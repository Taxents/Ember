//! Search: what the results page shows and in what order, and the suggestions under the search
//! field.
//!
//! YouTube Music's plain search mixes everything and names only a handful of songs, often not
//! the one meant; its Songs filter finds that one, but orders by its own idea of relevance. So
//! both are asked, and the songs are put in order here ([`rank`]): by how well title and artist
//! match what was typed, YouTube's own order, how much the world plays each, and how much you
//! do (from the listening log, which stays on this PC).

use crate::pages::{Block, Loaded, artists_of};
use crate::{App, PageKind, Route, Suggestion, Ui, stats, with};
use music_core::service::Service;
use music_core::yt::model::*;
use slint::ComponentHandle;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

/// Songs listed.
const SONGS: usize = 12;
/// Songs further apart in length than this are different recordings.
const SAME_LENGTH_MS: u64 = 3000;

/// How often you've played each artist and song.
#[derive(Default)]
pub struct Heard {
    artists: HashMap<String, u32>,
    songs: HashMap<(String, String), u32>,
    most_artist: u32,
    most_song: u32,
}

impl Heard {
    pub fn of(log: &stats::Log) -> Heard {
        let mut h = Heard::default();
        for p in &log.plays {
            let s = &log.songs[p.song];
            for (name, _) in &s.artists {
                let n = h.artists.entry(plain(name)).or_default();
                *n += 1;
                h.most_artist = h.most_artist.max(*n);
            }
            let by = s.artists.first().map(|a| plain(&a.0)).unwrap_or_default();
            let n = h.songs.entry((plain(base(&s.title)), by)).or_default();
            *n += 1;
            h.most_song = h.most_song.max(*n);
        }
        h
    }

    /// 0 (never) to 1 (your most played), on a log scale: a favourite needn't be *the*
    /// favourite to count.
    fn artist(&self, artists: &[Named]) -> f64 {
        let n = artists
            .iter()
            .filter_map(|a| self.artists.get(&plain(&a.name)))
            .max();
        share(n, self.most_artist)
    }

    fn song(&self, t: &Track) -> f64 {
        let by = t.artists.first().map(|a| plain(&a.name));
        let n = self
            .songs
            .get(&(plain(base(&t.title)), by.unwrap_or_default()));
        share(n, self.most_song)
    }
}

fn share(n: Option<&u32>, most: u32) -> f64 {
    n.map_or(0.0, |&n| (1.0 + n as f64).ln() / (1.0 + most as f64).ln())
}

/// Lowercase letters and digits without accents, single-spaced: "Beyoncé" is found by
/// "beyonce" and "Don't" by "dont".
pub fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        match c {
            '\'' | '’' | '‘' | '`' | '.' => {}
            c if c.is_alphanumeric() => match unaccented(c) {
                Some(s) => out.push_str(s),
                None => out.push(c),
            },
            _ if !out.is_empty() && !out.ends_with(' ') => out.push(' '),
            _ => {}
        }
    }
    out.truncate(out.trim_end().len());
    out
}

fn unaccented(c: char) -> Option<&'static str> {
    Some(match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => "a",
        'ç' | 'ć' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è'..='ë' | 'ē' | 'ę' | 'ě' | 'ė' => "e",
        'ğ' => "g",
        'ì'..='ï' | 'ī' | 'ı' | 'į' => "i",
        'ł' => "l",
        'ñ' | 'ń' | 'ň' => "n",
        'ò'..='ö' | 'ø' | 'ō' | 'ő' => "o",
        'ř' => "r",
        'ś' | 'š' | 'ş' | 'ș' => "s",
        'ť' | 'ţ' | 'ț' => "t",
        'ù'..='ü' | 'ū' | 'ů' | 'ű' => "u",
        'ý' | 'ÿ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        'æ' => "ae",
        'œ' => "oe",
        'ß' => "ss",
        _ => return None,
    })
}

/// A title without its guests: "Starboy (feat. Daft Punk)" is "Starboy".
pub fn base(title: &str) -> &str {
    let l = title.to_ascii_lowercase();
    let cut = [
        "(feat", "[feat", "(ft", "[ft", "(with ", "[with ", " feat. ", " ft. ",
    ]
    .iter()
    .filter_map(|w| l.find(w))
    .filter(|&i| i > 0)
    .min()
    .unwrap_or(title.len());
    title[..cut].trim_end()
}

/// The same word, give or take one letter in a longer one ("weekend" finds The Weeknd).
fn same_word(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (s, l) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if s.len() < 5 || l.len() - s.len() > 1 {
        return false;
    }
    let front = s.iter().zip(&l).take_while(|(x, y)| x == y).count();
    let rest = |v: &[char], skip: usize| v[(front + skip).min(v.len())..].to_vec();
    if s.len() == l.len() {
        // One letter changed, or two neighbours swapped.
        rest(&s, 1) == rest(&l, 1)
            || front + 1 < s.len()
                && s[front] == l[front + 1]
                && s[front + 1] == l[front]
                && rest(&s, 2) == rest(&l, 2)
    } else {
        rest(&s, 0) == rest(&l, 1)
    }
}

/// How well something called `title` by `artists` fits what was typed, 0 to 1. 1: every word
/// typed is in it and its whole title was typed, with or without the artist.
pub fn fit(query: &str, title: &str, artists: &[Named]) -> f64 {
    let (q, t) = (plain(query), plain(base(title)));
    let who = artists
        .iter()
        .map(|a| plain(&a.name))
        .collect::<Vec<_>>()
        .join(" ");
    let q: Vec<&str> = q.split(' ').filter(|w| !w.is_empty()).collect();
    let t: Vec<&str> = t.split(' ').filter(|w| !w.is_empty()).collect();
    if q.is_empty() || t.is_empty() {
        return 0.0;
    }
    let who: Vec<&str> = who.split(' ').collect();
    let has = |v: &[&str], w: &str| v.iter().any(|x| same_word(x, w));
    let found = q.iter().filter(|w| has(&t, w) || has(&who, w)).count() as f64 / q.len() as f64;
    let titled = t.iter().filter(|w| has(&q, w)).count() as f64 / t.len() as f64;
    // Mostly what was typed being there; then the title having nothing else in it.
    found * found * (0.55 + 0.45 * titled * titled)
}

/// Fits what was typed as well as anything can.
const EXACT: f64 = 0.99;

/// Puts `songs` (in YouTube's order) in ours, best first. `by_name`: an artist's name was typed,
/// so their songs go first, not songs called that.
pub fn rank(query: &str, songs: Vec<Track>, heard: &Heard, by_name: bool) -> Vec<Track> {
    let q = plain(query);
    let mut scored: Vec<(f64, Track)> = songs
        .into_iter()
        .enumerate()
        .map(|(i, t)| {
            let fit = if by_name {
                f64::from(t.artists.iter().any(|a| plain(&a.name) == q))
            } else {
                fit(query, &t.title, &t.artists)
            };
            // Signed in, YouTube's order is a poor guide: it counts for less than plays.
            let order = 0.6 / (1.0 + i as f64 * 0.15);
            // Not said: as a middling song.
            let plays = (t.plays.unwrap_or(1_000_000) as f64 + 1.0).log10();
            let yours = heard.artist(&t.artists) + 0.7 * heard.song(&t);
            (4.0 * fit + order + 0.5 * plays + yours, t)
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    // The same song released twice is listed once.
    let mut out: Vec<Track> = Vec::new();
    for (_, t) in scored {
        let twin = |o: &Track| {
            let apart = match (o.duration_ms, t.duration_ms) {
                (Some(a), Some(b)) => a.abs_diff(b),
                _ => 0,
            };
            o.video_id == t.video_id
                || o.explicit == t.explicit
                    && apart <= SAME_LENGTH_MS
                    && plain(&o.title) == plain(&t.title)
                    && plain(&o.artist_line()) == plain(&t.artist_line())
        };
        if !out.iter().any(twin) {
            out.push(t);
        }
    }
    out
}

/// The results page: the best matches as cards, the songs as a list, then the uploads that
/// score as songs (YouTube's own, and YouTube Music's), then artists, albums, playlists and
/// videos. `found`: the songs of YouTube Music's Songs filter.
pub fn page(
    query: &str,
    s: SearchResults,
    found: Vec<Track>,
    uploads: Vec<Track>,
    heard: &Heard,
) -> Loaded {
    let (mut songs, mut uploaded) = (found, Vec::new());
    let (mut artists, mut albums, mut playlists, mut videos) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    // The top card names less than the filter does (no album or plays): it counts as one more
    // song, after those.
    let lead = s.top.clone();
    for i in s.top.into_iter().chain(s.top_extra).chain(s.items) {
        match i {
            Item::Track(t) if t.kind == TrackKind::Song && t.upload => uploaded.push(t),
            Item::Track(t) if t.kind == TrackKind::Song => songs.push(t),
            Item::Track(_) => videos.push(i),
            Item::Artist(_) => artists.push(i),
            Item::Album(_) => albums.push(i),
            Item::Playlist(_) => playlists.push(i),
            Item::Link(_) => {}
        }
    }
    let by_name = matches!(&lead, Some(Item::Artist(a)) if plain(&a.name) == plain(query));
    let songs = rank(query, songs, heard, by_name);
    for v in [&mut artists, &mut albums, &mut playlists, &mut videos] {
        let mut seen = HashSet::new();
        v.retain(|i| seen.insert(crate::pages::item_id(i).to_string()));
    }

    // YouTube's uploads after YouTube Music's own, each video once.
    let mut seen: HashSet<String> = videos
        .iter()
        .filter_map(|i| match i {
            Item::Track(t) => Some(t.video_id.clone()),
            _ => None,
        })
        .chain(songs.iter().chain(&uploaded).map(|t| t.video_id.clone()))
        .collect();
    // The artists YouTube Music found: which side of an upload's dash names the artist.
    let mut known: Vec<String> = Vec::new();
    for i in artists.iter().chain(&albums).chain(&videos) {
        match i {
            Item::Artist(a) => known.push(a.name.clone()),
            Item::Album(a) => known.extend(a.artists.iter().map(|n| n.name.clone())),
            Item::Track(t) if !t.upload => known.extend(t.artists.iter().map(|n| n.name.clone())),
            _ => {}
        }
    }
    known.extend(
        songs
            .iter()
            .flat_map(|t| t.artists.iter().map(|n| n.name.clone())),
    );
    known.sort();
    known.dedup();
    for mut t in uploads {
        if !seen.insert(t.video_id.clone()) {
            continue;
        }
        match t.kind {
            TrackKind::Song => {
                music_core::yt::uploads::tidy(&mut t, &known);
                uploaded.push(t);
            }
            TrackKind::Video => videos.push(Item::Track(t)),
        }
    }

    let top = top(query, lead, &songs, &artists, &albums, &playlists, heard);
    let shelf = |title: &str, items: Vec<Item>| {
        Block::Shelf(Shelf {
            title: title.into(),
            items,
            more: None,
        })
    };
    let mut b = Vec::new();
    if !top.is_empty() {
        b.push(shelf(TOP, top));
    }
    for (title, mut tracks) in [("Songs", songs), ("Songs from YouTube", uploaded)] {
        if !tracks.is_empty() {
            tracks.truncate(SONGS);
            b.push(Block::Tracks {
                title: title.into(),
                more: None,
                tracks,
            });
        }
    }
    for (title, items) in [
        ("Artists", artists),
        ("Albums", albums),
        ("Playlists", playlists),
        ("Videos", videos),
    ] {
        if !items.is_empty() {
            b.push(shelf(title, items));
        }
    }
    Loaded {
        title: Some(query.to_string()),
        blocks: b,
        ..Default::default()
    }
}

/// The cards on top. A song leads when it is what was typed (rather than its music video or
/// its album), unless an artist's name was; else what YouTube Music puts first. Then what else
/// goes by that name: the song's album, or an artist or album you play. Strangers' don't: any
/// title is also the name of some album, artist and playlist.
fn top(
    query: &str,
    lead: Option<Item>,
    songs: &[Track],
    artists: &[Item],
    albums: &[Item],
    playlists: &[Item],
    heard: &Heard,
) -> Vec<Item> {
    let exact = |i: &Item| fit(query, i.title(), &artists_of(i)) >= EXACT;
    let mut top: Vec<Item> = Vec::new();
    let mut add = |i: &Item| {
        if !top
            .iter()
            .any(|t| crate::pages::item_id(t) == crate::pages::item_id(i))
        {
            top.push(i.clone());
        }
    };
    let song = songs.first().map(|t| Item::Track(t.clone()));
    let meant = song.as_ref().filter(|i| exact(i));
    if let Some(l) = lead.as_ref().filter(|l| matches!(l, Item::Artist(_))) {
        add(l);
    }
    match meant {
        Some(s) => add(s),
        None => {
            if let Some(l) = lead.as_ref().or(song.as_ref()) {
                add(l);
            }
        }
    }
    let by = meant.map(artists_of).unwrap_or_default();
    for kind in [artists, albums, playlists] {
        let best = kind
            .iter()
            .enumerate()
            .filter(|(_, i)| exact(i))
            .map(|(n, i)| {
                let who = match i {
                    Item::Artist(a) => vec![Named {
                        name: a.name.clone(),
                        id: None,
                    }],
                    _ => artists_of(i),
                };
                let theirs = who
                    .iter()
                    .any(|a| by.iter().any(|b| plain(&a.name) == plain(&b.name)));
                (heard.artist(&who) + f64::from(theirs), n, i)
            })
            .filter(|&(known, ..)| known > 0.0 || meant.is_none())
            .max_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)));
        if let Some((.., i)) = best {
            add(i);
        }
    }
    top
}

// ---- the search field's suggestions ------------------------------------------------------------

/// Suggestions wait this long after a key, so a quick typist asks once.
const TYPING: std::time::Duration = std::time::Duration::from_millis(120);
/// Recent searches kept.
const RECENT: usize = 8;
/// Rows of each kind, at most: songs you've played, searches, and what YouTube Music names.
const YOURS: usize = 2;
const WORDS: usize = 5;
const NAMED: usize = 3;

/// A row under the search field.
#[derive(Clone, PartialEq, Debug)]
pub enum Suggested {
    Recent(String),
    Words(String),
    /// Something to play or open right away.
    Item(Box<Item>),
}

#[derive(Default)]
pub struct Field {
    /// Bumped by every key: only the latest answer shows.
    seq: u64,
    rows: Vec<Suggested>,
    timer: slint::Timer,
}

/// Songs you've played that `typed` (its last word perhaps half typed) could mean, most played
/// first. Needs no network, so it's there at once.
fn yours(log: &stats::Log, typed: &str) -> Vec<Track> {
    let typed = plain(typed);
    if typed.chars().count() < 2 {
        return Vec::new();
    }
    let words: Vec<&str> = typed.split(' ').collect();
    let (whole, part) = words.split_at(words.len() - 1);
    let fits = |s: &stats::Song| {
        let title = plain(&s.title);
        let mut all = title.clone();
        for (a, _) in &s.artists {
            all.push(' ');
            all.push_str(&plain(a));
        }
        // It begins the title, or names the song and the artist in any order.
        title.starts_with(&typed)
            || title.split(' ').any(|w| w == words[0])
                && whole.iter().all(|w| all.split(' ').any(|x| x == *w))
                && all.split(' ').any(|x| x.starts_with(part[0]))
    };
    // The same song from two services (or two albums) is one, played as often as both.
    let keys: Vec<Option<String>> = log
        .songs
        .iter()
        .map(|s| fits(s).then(|| stats::song_key(s)))
        .collect();
    let mut plays = vec![0; log.songs.len()];
    let mut total: HashMap<&str, u32> = HashMap::new();
    for p in &log.plays {
        if let Some(k) = &keys[p.song] {
            plays[p.song] += 1;
            *total.entry(k).or_default() += 1;
        }
    }
    let mut found: Vec<(&str, u32, usize)> = keys
        .iter()
        .enumerate()
        .filter_map(|(i, k)| Some((k.as_deref()?, i)))
        .filter_map(|(k, i)| Some((k, *total.get(k)?, i)))
        .collect();
    // The service's own first among the same.
    found.sort_by_key(|&(_, n, i)| {
        let theirs = !log.own(&log.songs[i].id);
        (Reverse(n), theirs, Reverse(plays[i]), i)
    });
    let mut out: Vec<(&str, Track)> = Vec::new();
    for (k, _, i) in found {
        if !out.iter().any(|(o, _)| *o == k) {
            out.push((k, log.songs[i].track()));
        }
        if out.len() == YOURS {
            break;
        }
    }
    out.into_iter().map(|(_, t)| t).collect()
}

fn same_song(a: &Track, b: &Track) -> bool {
    a.video_id == b.video_id
        || plain(base(&a.title)) == plain(base(&b.title))
            && a.artists.first().map(|n| plain(&n.name))
                == b.artists.first().map(|n| plain(&n.name))
}

/// The rows for what's typed: your songs, YouTube's searches, then what it names.
fn rows(mut yours: Vec<Track>, words: Vec<String>, items: Vec<Item>) -> Vec<Suggested> {
    let mut named: Vec<Item> = Vec::new();
    for i in items {
        let twice = match &i {
            Item::Track(t) => match yours.iter_mut().find(|y| same_song(y, t)) {
                Some(y) => {
                    // Played on another service: this is it on the one in use.
                    if Service::of(&y.video_id) != Service::of(&t.video_id) {
                        *y = t.clone();
                    }
                    true
                }
                None => false,
            },
            Item::Link(_) => true,
            _ => false,
        };
        if !twice && named.len() < NAMED {
            named.push(i);
        }
    }
    yours
        .into_iter()
        .map(|t| Suggested::Item(Box::new(Item::Track(t))))
        .chain(words.into_iter().take(WORDS).map(Suggested::Words))
        .chain(named.into_iter().map(|i| Suggested::Item(Box::new(i))))
        .collect()
}

impl App {
    /// The search field changed, or got the keyboard.
    pub(crate) fn search_typed(&mut self, text: &str) {
        self.search.seq += 1;
        let seq = self.search.seq;
        self.search.timer.stop();
        self.ui().global::<Ui>().set_suggest_at(-1);
        let typed = text.trim().to_string();
        if typed.is_empty() {
            let recent = self.settings.recent_searches.iter().cloned();
            let recent = recent.map(Suggested::Recent).collect();
            return self.suggest(recent);
        }
        if music_core::yt::uploads::pasted(&typed).is_some()
            || music_core::import::link(&typed).is_some()
        {
            return self.suggest(Vec::new());
        }
        let listens = self
            .settings
            .listening_history
            .then(|| self.listens.clone());
        let own = listens
            .as_deref()
            .map(|l| yours(l, &typed))
            .unwrap_or_default();
        // Meanwhile what was suggested for the last letter mostly still fits.
        let mut now = rows(own.clone(), Vec::new(), Vec::new());
        now.extend(
            self.search
                .rows
                .iter()
                .filter(
                    |r| matches!(r, Suggested::Words(w) if plain(w).starts_with(&plain(&typed))),
                )
                .cloned(),
        );
        self.suggest(now);
        let client = self.client.clone();
        let job = std::cell::Cell::new(Some((typed, own, listens)));
        self.search
            .timer
            .start(slint::TimerMode::SingleShot, TYPING, move || {
                let Some((typed, own, listens)) = job.take() else {
                    return;
                };
                let client = client.clone();
                crate::workers::run_background(
                    move || {
                        let (words, mut items) = client.suggestions(&typed)?;
                        // Who you play first, else as YouTube Music has them.
                        if let Some(l) = listens {
                            let heard = Heard::of(&l);
                            let by = |i: &Item| heard.artist(&artists_of(i));
                            items.sort_by(|a, b| by(b).total_cmp(&by(a)));
                        }
                        Ok::<_, music_core::Error>((words, items))
                    },
                    move |res| {
                        with(|a| {
                            if a.search.seq != seq {
                                return;
                            }
                            match res {
                                Ok((words, items)) => a.suggest(rows(own, words, items)),
                                Err(e) => log::debug!("suggestions: {e}"),
                            }
                        });
                    },
                );
            });
    }

    /// Shows `rows` under the search field.
    fn suggest(&mut self, rows: Vec<Suggested>) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        if rows == self.search.rows {
            return;
        }
        let shown: Vec<Suggestion> = rows
            .iter()
            .map(|r| {
                let (icon, title, by) = match r {
                    Suggested::Recent(q) => ("history", q.clone(), String::new()),
                    Suggested::Words(q) => ("search", q.clone(), String::new()),
                    Suggested::Item(i) => {
                        let icon = match **i {
                            Item::Artist(_) => "artist",
                            Item::Album(_) => "album",
                            Item::Playlist(_) => "queue",
                            _ => "song",
                        };
                        let by = crate::pages::names(&artists_of(i));
                        (icon, i.title().to_string(), by)
                    }
                };
                Suggestion {
                    icon: icon.into(),
                    title: title.into(),
                    subtitle: by.into(),
                    removable: matches!(r, Suggested::Recent(_)),
                }
            })
            .collect();
        self.search.rows = rows;
        g.set_suggest_at(-1);
        g.set_suggestions(slint::ModelRc::new(slint::VecModel::from(shown)));
    }

    pub(crate) fn suggestion_picked(&mut self, i: usize) {
        match self.search.rows.get(i).cloned() {
            Some(Suggested::Recent(q) | Suggested::Words(q)) => {
                self.ui().global::<Ui>().set_search_text(q.clone().into());
                self.search_for(&q);
            }
            Some(Suggested::Item(i)) => {
                self.search_done();
                self.open_item(*i);
            }
            None => {}
        }
    }

    pub(crate) fn suggestion_removed(&mut self, i: usize) {
        if let Some(Suggested::Recent(q)) = self.search.rows.get(i).cloned() {
            self.settings.recent_searches.retain(|r| *r != q);
            self.save_later();
            self.search_typed("");
        }
    }

    /// The suggestions go; an answer still on its way is ignored.
    fn search_done(&mut self) {
        self.search.seq += 1;
        self.search.timer.stop();
        self.ui().global::<Ui>().set_suggest_open(false);
    }

    /// Enter in the search field, or a search picked: its page, or what a pasted link points to.
    pub(crate) fn search_for(&mut self, q: &str) {
        use music_core::yt::uploads::{Pasted, pasted};
        self.search_done();
        let q = q.trim();
        if q.is_empty() {
            return;
        }
        // Another service's playlist: brought over.
        if crate::pages::pasted(self.client.service(), q).is_none()
            && music_core::import::link(q).is_some()
        {
            self.ui().global::<Ui>().set_search_text("".into());
            self.import_again();
            self.import_open();
            if self.client.signed_in() {
                self.import_read(q);
            }
            return;
        }
        let route = |kind, id: String, title: &str| Route {
            kind,
            id,
            title: title.into(),
        };
        if let Some(r) = crate::pages::pasted(self.client.service(), q) {
            return self.navigate(r);
        }
        let yt = self.client.service() == Service::YouTube;
        let r = match pasted(q).filter(|_| yt) {
            Some(Pasted::Video(id)) => route(PageKind::Song, id, ""),
            Some(Pasted::Playlist(id)) => route(PageKind::Playlist, id, ""),
            None => {
                if self.settings.listening_history {
                    remember(&mut self.settings.recent_searches, q);
                    self.save_later();
                }
                route(PageKind::Search, q.to_string(), q)
            }
        };
        self.navigate(r);
    }
}

/// Puts `q` first among the recent searches, once.
fn remember(recent: &mut Vec<String>, q: &str) {
    recent.retain(|r| plain(r) != plain(q));
    recent.insert(0, q.to_string());
    recent.truncate(RECENT);
}

/// The title of the shelf of best matches.
pub const TOP: &str = "Top results";

/// A top result's second line with what it is in front, unless it already says.
pub fn labelled(item: &Item, subtitle: &str) -> String {
    let kind = match item {
        Item::Track(t) if t.kind == TrackKind::Video => "Video",
        Item::Track(_) => "Song",
        Item::Album(a) => match a.kind {
            AlbumKind::Album => "Album",
            AlbumKind::Single => "Single",
            AlbumKind::Ep => "EP",
        },
        Item::Artist(_) => "Artist",
        Item::Playlist(_) => "Playlist",
        Item::Link(_) => return subtitle.to_string(),
    };
    if subtitle.is_empty() {
        kind.to_string()
    } else if subtitle.starts_with(kind) {
        subtitle.to_string()
    } else {
        format!("{kind} · {subtitle}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(s: &str) -> Vec<Named> {
        s.split(", ")
            .map(|n| Named {
                name: n.into(),
                id: None,
            })
            .collect()
    }

    fn song(id: &str, title: &str, by: &str, plays: u64) -> Track {
        Track {
            video_id: id.into(),
            title: title.into(),
            artists: named(by),
            plays: Some(plays),
            ..Default::default()
        }
    }

    fn heard(plays: &[(&str, &str, u32)]) -> Heard {
        Heard::of(&log(plays))
    }

    fn log(plays: &[(&str, &str, u32)]) -> stats::Log {
        let mut log = stats::Log::default();
        for (title, by, n) in plays {
            let t = song(title, title, by, 0);
            for i in 0..*n {
                log.add(&t, u64::from(i), 200);
            }
        }
        log
    }

    fn ids(v: &[Track]) -> Vec<&str> {
        v.iter().map(|t| t.video_id.as_str()).collect()
    }

    /// What YouTube Music answered to "in the night" in December 2026, plain search first.
    fn in_the_night() -> Vec<Track> {
        vec![
            song("oques", "In The Night", "Oques Grasses", 7_100_000),
            song("cor", "In the Night", "Cor", 12_000),
            song(
                "gambino",
                "In The Night (feat. Jorja Smith & Amaarae)",
                "Childish Gambino",
                4_500_000,
            ),
            song(
                "zep",
                "In the Evening (1990 Remaster)",
                "Led Zeppelin",
                16_000_000,
            ),
            song("weeknd", "In The Night", "The Weeknd", 219_000_000),
            song("phil", "In the Air Tonight", "Phil Collins", 704_000_000),
            song(
                "jlo",
                "On The Floor (Radio Edit)",
                "Jennifer Lopez",
                3_900_000_000,
            ),
        ]
    }

    #[test]
    fn the_song_meant_comes_first() {
        let none = Heard::default();
        let r = rank("in the night", in_the_night(), &none, false);
        assert_eq!(ids(&r)[..2], ["weeknd", "oques"]);
        // However it's typed.
        for q in [
            "In the Night The Weeknd",
            "the weeknd in the night",
            "in the night weekend",
            "in the nigth weeknd",
        ] {
            assert_eq!(
                rank(q, in_the_night(), &none, false)[0].video_id,
                "weeknd",
                "{q}"
            );
        }
        // Songs that only share a word or two stay last, however famous.
        assert!(["phil", "jlo", "zep"].contains(ids(&r).last().unwrap()));
    }

    /// Signed in, YouTube Music answers in a far worse order (December 2026).
    #[test]
    fn a_scrambled_answer_is_put_right() {
        let r = rank(
            "after hours",
            vec![
                song("out", "Out of Time", "The Weeknd", 358_000_000),
                song("late", "Too Late", "The Weeknd", 80_000_000),
                song("dj", "After Hours (feat. Aionic)", "Dj Arabic", 40_000),
                song("eyes", "In Your Eyes", "The Weeknd", 522_000_000),
                song("ah", "After Hours", "The Weeknd", 677_000_000),
            ],
            &Heard::default(),
            false,
        );
        assert_eq!(ids(&r)[..2], ["ah", "dj"]);
        let mut songs = in_the_night();
        songs.swap(4, 6);
        let r = rank("in the night", songs, &Heard::default(), false);
        assert_eq!(r[0].video_id, "weeknd");
    }

    #[test]
    fn what_you_play_most_tips_it() {
        let songs = || {
            vec![
                song("w", "After Hours", "The Weeknd", 677_000_000),
                song("k", "After Hours", "Kehlani", 133_000_000),
            ]
        };
        assert_eq!(
            rank("after hours", songs(), &Heard::default(), false)[0].video_id,
            "w"
        );
        let kehlani = heard(&[("After Hours", "Kehlani", 40), ("Other", "Someone", 3)]);
        assert_eq!(
            rank("after hours", songs(), &kehlani, false)[0].video_id,
            "k"
        );
        // But never over a title that was typed out.
        let other = heard(&[("Anything", "Phil Collins", 500)]);
        assert_eq!(
            rank("in the night", in_the_night(), &other, false)[0].video_id,
            "weeknd"
        );
    }

    #[test]
    fn an_artists_name_lists_their_songs() {
        let songs = vec![
            song("drake", "The Weeknd", "Someone Else", 90_000),
            song("a", "Blinding Lights", "The Weeknd", 3_700_000_000),
            song("b", "Often", "The Weeknd", 737_000_000),
            song(
                "c",
                "Starboy (feat. Daft Punk)",
                "The Weeknd",
                4_200_000_000,
            ),
        ];
        let r = rank("the weeknd", songs, &Heard::default(), true);
        assert_eq!(r[3].video_id, "drake");
    }

    #[test]
    fn the_same_song_twice_is_listed_once() {
        let mut a = song("a", "Often", "The Weeknd", 10);
        let mut b = song("b", "Often", "The Weeknd", 20);
        (a.duration_ms, b.duration_ms) = (Some(249_000), Some(249_900));
        let mut live = song("c", "Often", "The Weeknd", 1);
        live.duration_ms = Some(300_000);
        let mut clean = a.clone();
        (clean.video_id, a.explicit, b.explicit, live.explicit) = ("d".into(), true, true, true);
        let r = rank("often", vec![a, b, live, clean], &Heard::default(), false);
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn plain_text_ignores_accents_and_apostrophes() {
        assert_eq!(plain("Beyoncé – Déjà Vu!"), "beyonce deja vu");
        assert_eq!(plain("Don't  Stop"), "dont stop");
        assert_eq!(plain("RÜFÜS DU SOL"), "rufus du sol");
        assert_eq!(plain("米津玄師"), "米津玄師");
        assert_eq!(base("Starboy (feat. Daft Punk)"), "Starboy");
        assert_eq!(base("Often (Kygo Remix)"), "Often (Kygo Remix)");
        assert_eq!(base("(ft)"), "(ft)");
    }

    #[test]
    fn a_typo_in_a_long_word_still_matches() {
        assert!(same_word("weekend", "weeknd"));
        assert!(same_word("nigth", "night"));
        assert!(same_word("blindng", "blinding"));
        assert!(!same_word("night", "light1"));
        assert!(!same_word("cor", "for"));
        assert!(!same_word("hours", "house1"));
    }

    fn album(id: &str, title: &str, by: &str) -> Item {
        Item::Album(AlbumCard {
            id: id.into(),
            title: title.into(),
            artists: named(by),
            ..Default::default()
        })
    }

    fn top_ids(l: &Loaded) -> Vec<String> {
        match &l.blocks[0] {
            Block::Shelf(s) => s
                .items
                .iter()
                .map(|i| crate::pages::item_id(i).to_string())
                .collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn the_song_leads_over_its_video_and_unrelated_albums() {
        let mut video = song("video", "In The Night (Official Audio)", "The Weeknd", 0);
        video.kind = TrackKind::Video;
        let s = SearchResults {
            top: Some(Item::Track(video)),
            items: vec![
                album("kisses", "Kisses In The Night", "She's All Music"),
                album("mndr", "In The Night", "MNDR"),
            ],
            ..Default::default()
        };
        let l = page(
            "in the night",
            s,
            in_the_night(),
            Vec::new(),
            &Heard::default(),
        );
        assert_eq!(top_ids(&l), ["weeknd"]);
        let Block::Tracks { title, tracks, .. } = &l.blocks[1] else {
            panic!("no songs");
        };
        assert_eq!((title.as_str(), ids(tracks)[0]), ("Songs", "weeknd"));
    }

    #[test]
    fn an_artist_or_album_searched_for_leads() {
        let artist = Item::Artist(ArtistCard {
            id: "tw".into(),
            name: "The Weeknd".into(),
            ..Default::default()
        });
        let s = SearchResults {
            top: Some(artist),
            ..Default::default()
        };
        let songs = vec![
            song("a", "Blinding Lights", "The Weeknd", 3_700_000_000),
            song("b", "Often", "The Weeknd", 737_000_000),
            song("c", "Starboy", "The Weeknd", 4_200_000_000),
        ];
        let l = page("the weeknd", s, songs, Vec::new(), &Heard::default());
        assert_eq!(top_ids(&l), ["tw"]);
    }

    #[test]
    fn a_song_you_play_is_suggested_from_its_first_letters() {
        let log = log(&[
            ("In The Night", "The Weeknd", 9),
            ("Into You", "Ariana Grande", 30),
            ("Night Drive", "Someone", 2),
        ]);
        let first = |q: &str| yours(&log, q).first().map(|t| t.title.clone());
        assert_eq!(first("in the ni").as_deref(), Some("In The Night"));
        assert_eq!(first("in the night wee").as_deref(), Some("In The Night"));
        assert_eq!(first("int").as_deref(), Some("Into You"));
        assert_eq!(first("zzz"), None);
        assert_eq!(first("i"), None, "one letter says nothing");
        assert_eq!(first(""), None);
        assert_eq!(first(" !"), None);
    }

    #[test]
    fn a_song_played_on_two_services_is_suggested_once_from_this_one() {
        let mut log = log(&[("Often", "The Weeknd", 9), ("Of Life", "Someone", 5)]);
        log.add(&song("apple:song:1", "Often", "The Weeknd", 0), 99, 60);
        log.add(&song("apple:song:2", "Of Life", "Someone", 0), 100, 60);
        let ids = |log: &stats::Log| -> Vec<String> {
            yours(log, "of").into_iter().map(|t| t.video_id).collect()
        };
        assert!(ids(&log).iter().all(|id| !id.starts_with("apple:")));
        log.service = Service::Apple;
        assert_eq!(ids(&log), ["apple:song:1", "apple:song:2"]);
        // One only played elsewhere gives way to the service's own, once it answers.
        let there = song("apple:song:3", "Earned It", "The Weeknd", 0);
        let r = rows(
            vec![song("yt", "Earned It", "The Weeknd", 0)],
            Vec::new(),
            vec![Item::Track(there.clone())],
        );
        assert_eq!(r, [Suggested::Item(Box::new(Item::Track(there)))]);
    }

    #[test]
    fn suggestions_name_a_song_once() {
        let own = vec![song("mine", "In The Night", "The Weeknd", 0)];
        let r = rows(
            own.clone(),
            vec!["in the night".into()],
            vec![
                Item::Track(song("other-id", "In the Night", "The Weeknd", 0)),
                album("a", "In The Night", "MNDR"),
            ],
        );
        assert_eq!(r.len(), 3);
        assert_eq!(r[0], Suggested::Item(Box::new(Item::Track(own[0].clone()))));
        assert_eq!(r[1], Suggested::Words("in the night".into()));
    }

    #[test]
    fn recent_searches_keep_the_latest_once() {
        let mut r = Vec::new();
        for i in 0..10 {
            remember(&mut r, &format!("song {i}"));
        }
        remember(&mut r, "Song 5");
        assert_eq!(r.len(), RECENT);
        assert_eq!(r[..2], ["Song 5", "song 9"]);
    }

    #[test]
    fn nothing_found_is_an_empty_page() {
        let l = page(
            "x",
            SearchResults::default(),
            vec![],
            vec![],
            &Heard::default(),
        );
        assert!(l.blocks.is_empty());
    }
}
