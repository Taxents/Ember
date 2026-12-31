//! Bringing playlists over: a public link from another service, songs copied out of Spotify, or
//! a file (see `music_core::import`). Each song is looked up on YouTube Music, you see what was
//! found before anything is made, and it becomes a private playlist on your account.
//!
//! The look-ups go on with the window closed; opening it again shows them where they are.

use crate::search::{base, fit, plain};
use crate::*;
use music_core::import::{self, Link, List, Song};

/// Songs looked up at once. Gentle on purpose: a long playlist is hundreds of searches, and
/// YouTube turns away an address that asks too fast.
const AT_ONCE: usize = 2;
/// Tries per song before the import waits for you to continue it.
const TRIES: u32 = 3;
/// Songs sent to YouTube in one go when the playlist is made.
const CHUNK: usize = 100;
/// Matches kept per song, to choose another from.
const PICKS: usize = 5;
/// The largest file read.
const MOST_BYTES: u64 = 16 << 20;

/// What was found for a song.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Match {
    #[default]
    Waiting,
    Sure,
    /// Something like it: worth a look.
    Unsure,
    Missing,
}

#[derive(Debug, Clone, Default)]
struct Entry {
    want: Song,
    picks: Vec<Track>,
    /// Which of `picks` goes in.
    at: usize,
    found: Match,
    /// Its look-up is out.
    asked: bool,
    /// Left out by hand.
    out: bool,
}

impl Entry {
    fn pick(&self) -> Option<&Track> {
        self.picks.get(self.at)
    }
}

#[derive(Default)]
pub struct Import {
    /// Bumped when an import starts or is dropped: answers to an older one are ignored.
    seq: u64,
    songs: Vec<Entry>,
    /// How many look-ups are out.
    running: usize,
    /// YouTube or the network failed: nothing more is asked until you continue.
    paused: bool,
    /// The window's rows: which songs they show (all, or those to check).
    shown: Vec<usize>,
    only_check: bool,
    rows: Rc<VecModel<ImportRow>>,
}

// ---- matching -----------------------------------------------------------------------------------

/// Words that make a different recording of a song.
const VERSIONS: [&str; 15] = [
    "live",
    "remix",
    "acoustic",
    "instrumental",
    "karaoke",
    "cover",
    "demo",
    "sped",
    "slowed",
    "nightcore",
    "reverb",
    "8d",
    "tribute",
    "acapella",
    "orchestral",
];

/// A title without what services add to it: guests, the film it's from, and "- Remastered 2011".
pub(crate) fn title_of(t: &str) -> &str {
    let t = base(t);
    let l = t.to_ascii_lowercase();
    let from = ["(from ", "[from ", " - from "].iter();
    if let Some(i) = from.filter_map(|w| l.find(w)).filter(|&i| i > 0).min() {
        return title_of(t[..i].trim_end());
    }
    let noted = |s: &str| {
        s.contains("remaster") || s.contains("original mix") || s.contains("single version")
    };
    for (open, skip) in [(" - ", 3), (" (", 2), (" [", 2)] {
        if let Some(i) = l.rfind(open)
            && i > 0
            && noted(&l[i + skip..])
        {
            return t[..i].trim_end();
        }
    }
    t
}

fn versions(title: &str) -> Vec<&'static str> {
    let t = plain(title);
    let mut w: Vec<&str> = VERSIONS.to_vec();
    w.retain(|v| t.split(' ').any(|x| x == *v));
    w
}

/// What to search for.
fn query(s: &Song) -> String {
    match s.artists.first() {
        Some(a) => format!("{} {a}", title_of(&s.title)),
        None => s.title.clone(),
    }
}

/// How well `t` is the song wanted, and whether it surely is.
fn score(want: &Song, t: &Track) -> (f64, bool) {
    let named = !want.artists.is_empty();
    let (title, artist) = if named {
        let title = if plain(title_of(&want.title)) == plain(title_of(&t.title)) {
            1.0
        } else {
            fit(title_of(&want.title), title_of(&t.title), &[])
        };
        // The artist wanted, whole: "Drake" isn't "Drake Bell".
        let by = |a: &String| {
            let a = plain(a);
            !a.is_empty() && t.artists.iter().any(|b| plain(&b.name) == a)
        };
        (title, want.artists.iter().any(by))
    } else {
        // A line of text: the title and the artist are both somewhere in it.
        let line = plain(&want.title);
        let line: Vec<&str> = line.split(' ').collect();
        let there = |n: &Named| {
            let n = plain(&n.name);
            !n.is_empty() && n.split(' ').all(|w| line.contains(&w))
        };
        (
            fit(&want.title, title_of(&t.title), &t.artists),
            t.artists.iter().any(there),
        )
    };
    let apart = match (want.duration_ms, t.duration_ms) {
        (Some(a), Some(b)) => Some(a.abs_diff(b)),
        _ => None,
    };
    let length = match apart {
        None => 0.5,
        Some(..=3_000) => 1.0,
        Some(..=10_000) => 0.6,
        Some(..=30_000) => 0.2,
        Some(_) => 0.0,
    };
    let same_version = {
        let mut asked = versions(&want.title);
        // "Live" may be said by the album alone.
        let of_album = versions(&want.album);
        let got = versions(&t.title);
        asked.extend(of_album.iter().filter(|v| got.contains(v)));
        asked.sort_unstable();
        asked.dedup();
        let mut got = got;
        got.sort_unstable();
        asked == got
    };
    let s = 2.0 * title + if artist { 1.5 } else { 0.0 } + length
        - if same_version { 0.0 } else { 1.0 };
    let sure = title >= 0.95 && artist && same_version && apart.is_none_or(|a| a <= 10_000);
    (s, sure)
}

/// The likeliest of what a search found, best first, and how sure the first is.
fn choose(want: &Song, found: Vec<Track>) -> (Vec<Track>, Match) {
    let mut scored: Vec<(f64, bool, Track)> = found
        .into_iter()
        .filter(|t| !t.unavailable && !t.video_id.is_empty())
        .enumerate()
        .map(|(i, t)| {
            let (s, sure) = score(want, &t);
            // Alike otherwise: as YouTube Music has them.
            (s - i as f64 * 0.01, sure, t)
        })
        // Another song by them, or that title by someone else, may be it; neither isn't.
        .filter(|(s, _, _)| *s >= 1.6)
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.total_cmp(&a.0)));
    let state = match scored.first() {
        None => Match::Missing,
        Some((_, true, _)) => Match::Sure,
        Some(_) => Match::Unsure,
    };
    let mut picks: Vec<Track> = Vec::new();
    for (_, _, t) in scored {
        if picks.len() < PICKS && !picks.iter().any(|p| p.video_id == t.video_id) {
            picks.push(t);
        }
    }
    (picks, state)
}

/// Looks one song up. The song comes back with its name, for one that was only a link.
fn look_up(client: &Client, mut want: Song) -> music_core::Result<(Song, Vec<Track>, Match)> {
    if let Some(id) = want.spotify.take() {
        match import::spotify_song(&id) {
            Ok(s) => want = s,
            Err(music_core::Error::Unavailable(e)) => {
                log::debug!("import: {id}: {e}");
                want.title = "Unavailable on Spotify".into();
                return Ok((want, Vec::new(), Match::Missing));
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(id) = &want.video_id
        && client.service() == Service::YouTube
    {
        // Already on YouTube: only what it's called is missing.
        let v = client.radio(id)?;
        let t = v.tracks.into_iter().find(|t| t.video_id == *id);
        let state = if t.is_some() {
            Match::Sure
        } else {
            Match::Missing
        };
        return Ok((want, t.into_iter().collect(), state));
    }
    if let Some(id) = want.video_id.take().filter(|id| *id == want.title) {
        // A bare YouTube link, for another service: what it's called, to look for it there.
        let v = music_core::yt::Client::new(None).radio(&id)?;
        let Some(t) = v.tracks.into_iter().find(|t| t.video_id == id) else {
            want.title = "Unavailable on YouTube".into();
            return Ok((want, Vec::new(), Match::Missing));
        };
        want.album = t.album.map(|a| a.name).unwrap_or_default();
        want.artists = t.artists.into_iter().map(|a| a.name).collect();
        want.duration_ms = t.duration_ms;
        want.title = t.title;
    }
    let q = query(&want);
    let songs = |filter| -> music_core::Result<Vec<Track>> {
        let r = client.search(&q, Some(filter))?;
        let tracks = r.items.into_iter().filter_map(|i| match i {
            Item::Track(t) => Some(t),
            _ => None,
        });
        Ok(tracks.take(12).collect())
    };
    let (picks, state) = choose(&want, songs(SearchFilter::Songs)?);
    if state != Match::Missing {
        return Ok((want, picks, state));
    }
    // Not released there: maybe as a video.
    let (picks, state) = choose(&want, songs(SearchFilter::Videos)?);
    Ok((want, picks, state))
}

/// The same recording on the service signed in to (Listen Along, from someone on another one).
/// Wrong is worse than missing here, and it must run alongside: only one just as long will do.
pub(crate) fn elsewhere(client: &Client, t: &Track) -> music_core::Result<Option<Track>> {
    let want = wanted(t);
    if want.title.trim().is_empty() || want.artists.is_empty() {
        return Ok(None);
    }
    let (want, picks, _) = look_up(client, want)?;
    Ok(alike(&want, t.explicit, picks))
}

fn wanted(t: &Track) -> Song {
    Song {
        title: t.title.clone(),
        artists: t.artists.iter().map(|a| a.name.clone()).collect(),
        album: t.album.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
        duration_ms: t.duration_ms,
        ..Default::default()
    }
}

/// A song of yours from another service, to play on this one: that title by that artist, in that
/// version. A music video runs longer than its song, so length only chooses among them.
pub(crate) fn counterpart(client: &Client, t: &Track) -> music_core::Result<Option<Track>> {
    let want = wanted(t);
    if want.title.trim().is_empty() || want.artists.is_empty() {
        return Ok(None);
    }
    let (want, picks, _) = look_up(client, want)?;
    Ok(closest(want, picks))
}

fn closest(want: Song, picks: Vec<Track>) -> Option<Track> {
    let length = want.duration_ms;
    let any = Song {
        duration_ms: None,
        ..want
    };
    let apart = |t: &Track| match (length, t.duration_ms) {
        (Some(a), Some(b)) => a.abs_diff(b),
        _ => 0,
    };
    // The log doesn't say which was explicit; a clean one is the edit.
    picks
        .into_iter()
        .filter(|t| score(&any, t).1)
        .min_by_key(|t| (apart(t) > 4_000, !t.explicit, apart(t)))
}

/// The pick closest in length that surely is the song, the clean or explicit one as wanted.
fn alike(want: &Song, explicit: bool, picks: Vec<Track>) -> Option<Track> {
    const APART: u64 = 4_000;
    let apart = |t: &Track| match (want.duration_ms, t.duration_ms) {
        (Some(a), Some(b)) => a.abs_diff(b),
        _ => 0,
    };
    picks
        .into_iter()
        .filter(|t| score(want, t).1 && apart(t) <= APART)
        .min_by_key(|t| (t.explicit != explicit, apart(t)))
}

fn failure(e: &music_core::Error, link: Option<&Link>) -> String {
    match (e, link) {
        (music_core::Error::Net(_), _) => "Couldn't reach it. Check your connection.".into(),
        (_, Some(Link::Spotify(..))) => {
            "Spotify doesn't show that one. Make it public, or copy its songs and paste them here."
                .into()
        }
        _ => "Couldn't read that link. Is it public?".into(),
    }
}

// ---- the window ---------------------------------------------------------------------------------

impl App {
    /// Opens the import window: where a running import is, or empty with the clipboard's link.
    pub(crate) fn import_open(&mut self) {
        if self.needs_account("import playlists") {
            return;
        }
        let ui = self.ui();
        let g = ui.global::<Ui>();
        if g.get_import_stage() == 0 {
            let copied = self.hwnd.and_then(platform::paste_text).unwrap_or_default();
            let copied = copied.trim();
            let link = import::link(copied).is_some() || copied.contains("open.spotify.com/track/");
            g.set_import_text(if link { copied.into() } else { "".into() });
            g.set_import_error("".into());
        }
        g.set_import_open(true);
    }

    /// Reads what was pasted or typed.
    pub(crate) fn import_read(&mut self, text: &str) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let one_line = !text.contains('\n');
        let youtube = self.client.service() == Service::YouTube;
        if one_line
            && (youtube && music_core::yt::uploads::pasted(&text).is_some()
                || crate::pages::pasted(self.client.service(), &text).is_some())
        {
            // Already there: nothing to bring over.
            self.ui().global::<Ui>().set_import_open(false);
            return self.search_for(&text);
        }
        let link = import::link(&text);
        if one_line && link.is_none() && (text.contains("://") || text.starts_with("spotify:")) {
            let single = text.contains("/track/") || text.contains(":track:");
            if !single {
                return self.import_failed("That isn't a playlist or album link Ember can read.");
            }
        }
        self.import_start(move || match &link {
            Some(l) => import::fetch(l).map_err(|e| {
                log::warn!("import: {e}");
                failure(&e, Some(l))
            }),
            None => Ok(import::read(&text)),
        });
    }

    /// Asks for a file, then reads it.
    pub(crate) fn import_file(&mut self) {
        let Some(hwnd) = self.hwnd else { return };
        let owner = hwnd.0 as isize;
        // The file window runs its own message loop: never on this thread, mid-callback.
        std::thread::spawn(move || {
            let Some(path) =
                platform::pick_file(owner, "Playlists", "*.csv;*.tsv;*.txt;*.m3u;*.m3u8")
            else {
                return;
            };
            let _ = slint::invoke_from_event_loop(move || {
                with(|a| {
                    a.import_start(move || {
                        let size = std::fs::metadata(&path).map_or(0, |m| m.len());
                        if size > MOST_BYTES {
                            return Err("That file is too large.".into());
                        }
                        let bytes = std::fs::read(&path).map_err(|e| {
                            log::warn!("import: {e}");
                            String::from("Couldn't open that file.")
                        })?;
                        let mut list = import::read(&import::decode(&bytes));
                        if list.title.is_empty() {
                            let name = path.file_stem().map(|n| n.to_string_lossy());
                            list.title = name.unwrap_or_default().replace('_', " ");
                        }
                        Ok(list)
                    });
                });
            });
        });
    }

    fn import_failed(&mut self, why: &str) {
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_import_stage(0);
        g.set_import_error(why.into());
    }

    /// Reads a list with `job`, then looks its songs up.
    fn import_start(&mut self, job: impl FnOnce() -> Result<List, String> + Send + 'static) {
        self.import.seq += 1;
        let seq = self.import.seq;
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_import_stage(1);
        g.set_import_error("".into());
        workers::run(job, move |r| {
            with(|a| {
                if a.import.seq != seq {
                    return;
                }
                match r {
                    Ok(l) if l.songs.is_empty() => a.import_failed("No songs found in that."),
                    Ok(l) => a.import_list(l),
                    Err(why) => a.import_failed(&why),
                }
            });
        });
    }

    fn import_list(&mut self, l: List) {
        let im = &mut self.import;
        im.songs = l
            .songs
            .into_iter()
            .map(|want| Entry {
                want,
                ..Entry::default()
            })
            .collect();
        (im.running, im.paused, im.only_check) = (0, false, false);
        let ui = self.ui();
        let g = ui.global::<Ui>();
        let title = l.title.trim();
        let title = if title.is_empty() {
            "Imported songs"
        } else {
            title
        };
        g.set_import_title(title.into());
        g.set_import_cut(l.cut);
        g.set_import_only_check(false);
        g.set_import_stage(2);
        self.import_rows();
        self.import_step();
    }

    /// Asks for the next songs, as many as may be out at once.
    fn import_step(&mut self) {
        while self.import.running < AT_ONCE && !self.import.paused {
            let next = |e: &Entry| e.found == Match::Waiting && !e.asked;
            let Some(i) = self.import.songs.iter().position(next) else {
                break;
            };
            self.import.songs[i].asked = true;
            self.import.running += 1;
            let want = self.import.songs[i].want.clone();
            let seq = self.import.seq;
            // Not as you on YouTube: hundreds of searches would fill your search history, and
            // that steers what it recommends.
            let client = self.client.guest();
            workers::run_background(
                move || {
                    let mut tried = 0;
                    loop {
                        match look_up(&client, want.clone()) {
                            Err(music_core::Error::Net(e)) if tried + 1 < TRIES => {
                                log::debug!("import: {e}");
                                tried += 1;
                                std::thread::sleep(Duration::from_secs(2 * u64::from(tried)));
                            }
                            r => break r,
                        }
                    }
                },
                move |r| {
                    with(|a| a.import_found(seq, i, r));
                },
            );
        }
        self.import_counts();
    }

    fn import_found(
        &mut self,
        seq: u64,
        i: usize,
        r: music_core::Result<(Song, Vec<Track>, Match)>,
    ) {
        if self.import.seq != seq {
            return;
        }
        self.import.running -= 1;
        match r {
            Ok((want, picks, found)) => {
                self.import.songs[i] = Entry {
                    want,
                    picks,
                    found,
                    ..Entry::default()
                };
                if self.import.only_check {
                    if matches!(found, Match::Unsure | Match::Missing) {
                        self.import_rows();
                    }
                } else {
                    self.import_row(i);
                }
            }
            Err(e) => {
                // This one again, and what follows, once you say so.
                log::warn!("import: {e}");
                self.import.paused = true;
                self.import.songs[i].asked = false;
            }
        }
        self.import_step();
        let im = &self.import;
        let done = im.running == 0 && !im.paused;
        if im.running == 0 && !self.ui().global::<Ui>().get_import_open() {
            let title = self.ui().global::<Ui>().get_import_title();
            let msg = if done {
                format!("'{title}' is ready to import")
            } else {
                format!("Importing '{title}' has stopped")
            };
            self.notify_with(msg, "Show", |a| a.import_open());
        }
    }

    pub(crate) fn import_continue(&mut self) {
        self.import.paused = false;
        self.import_step();
    }

    /// Back to the start, dropping this import.
    pub(crate) fn import_again(&mut self) {
        self.import = Import {
            seq: self.import.seq + 1,
            rows: self.import.rows.clone(),
            ..Import::default()
        };
        self.import.rows.set_vec(Vec::new());
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_import_stage(0);
        g.set_import_text("".into());
        g.set_import_error("".into());
    }

    fn import_row_for(&self, i: usize) -> ImportRow {
        let e = &self.import.songs[i];
        let asked = match e.want.artists.is_empty() {
            true => e.want.title.clone(),
            false => format!("{} \u{b7} {}", e.want.title, e.want.artists.join(", ")),
        };
        let px = self.px(QUEUE_ART);
        let (title, by, art) = match e.pick() {
            Some(t) => (
                t.title.clone(),
                t.artist_line(),
                images::url_for(&t.thumbs, px).and_then(|u| self.images.peek(&u)),
            ),
            None if e.want.title.is_empty() => ("\u{2026}".into(), String::new(), None),
            None => (e.want.title.clone(), e.want.artists.join(", "), None),
        };
        ImportRow {
            title: title.into(),
            artist: by.into(),
            // Only where what was asked for may not be what was found.
            asked: match e.found {
                Match::Unsure => asked.into(),
                _ => "".into(),
            },
            art: art.unwrap_or_default(),
            state: match e.found {
                Match::Waiting => 0,
                Match::Sure => 1,
                Match::Unsure => 2,
                Match::Missing => 3,
            },
            on: e.pick().is_some() && !e.out,
            others: e.picks.len() as i32 - 1,
            time: e
                .pick()
                .and_then(|t| t.duration_ms)
                .or(e.want.duration_ms)
                .unwrap_or(0) as i32,
        }
    }

    /// Fills the list again (another filter, or more to check).
    fn import_rows(&mut self) {
        let im = &mut self.import;
        let check = |e: &Entry| matches!(e.found, Match::Unsure | Match::Missing);
        im.shown = (0..im.songs.len())
            .filter(|&i| !im.only_check || check(&im.songs[i]))
            .collect();
        let rows = im.shown.clone();
        let rows: Vec<ImportRow> = rows.into_iter().map(|i| self.import_row_for(i)).collect();
        self.import.rows.set_vec(rows);
        self.ui()
            .global::<Ui>()
            .set_import_rows(self.import.rows.clone().into());
    }

    /// Shows song `i` as it is now.
    fn import_row(&mut self, i: usize) {
        let Ok(at) = self.import.shown.binary_search(&i) else {
            return;
        };
        self.import.rows.set_row_data(at, self.import_row_for(i));
        self.import_art(at);
    }

    /// A row came on screen: its cover, if it hasn't got it.
    pub(crate) fn import_art(&mut self, at: usize) {
        let px = self.px(QUEUE_ART);
        let url = self
            .import
            .shown
            .get(at)
            .and_then(|&i| self.import.songs[i].pick())
            .and_then(|t| images::url_for(&t.thumbs, px));
        if let Some(url) = url
            && let Some(mut row) = self.import.rows.row_data(at)
            && row.art.size().width == 0
            && let Some(img) = self.images.get(&url, px, image_loaded)
        {
            row.art = img;
            self.import.rows.set_row_data(at, row);
        }
    }

    /// Artwork came: the rows that show it get it.
    pub(crate) fn import_art_arrived(&mut self, url: &str, img: &Image) {
        if self.import.shown.is_empty() {
            return;
        }
        let px = self.px(QUEUE_ART);
        for (at, &i) in self.import.shown.iter().enumerate() {
            let t = self.import.songs[i].pick();
            if t.and_then(|t| images::url_for(&t.thumbs, px)).as_deref() == Some(url)
                && let Some(mut row) = self.import.rows.row_data(at)
            {
                row.art = img.clone();
                self.import.rows.set_row_data(at, row);
            }
        }
    }

    fn import_counts(&mut self) {
        let im = &self.import;
        let n = |f: &dyn Fn(&Entry) -> bool| im.songs.iter().filter(|e| f(e)).count() as i32;
        let ui = self.ui();
        let g = ui.global::<Ui>();
        g.set_import_total(im.songs.len() as i32);
        g.set_import_done(n(&|e| e.found != Match::Waiting));
        g.set_import_picked(n(&|e| e.pick().is_some() && !e.out));
        g.set_import_check(n(&|e| matches!(e.found, Match::Unsure | Match::Missing)));
        g.set_import_paused(im.paused);
    }

    /// A row pressed: in or out.
    pub(crate) fn import_toggle(&mut self, at: usize) {
        let Some(&i) = self.import.shown.get(at) else {
            return;
        };
        let e = &mut self.import.songs[i];
        if e.pick().is_some() {
            e.out = !e.out;
            self.import_row(i);
            self.import_counts();
        }
    }

    /// The next of the matches found for a row.
    pub(crate) fn import_other(&mut self, at: usize) {
        let Some(&i) = self.import.shown.get(at) else {
            return;
        };
        let e = &mut self.import.songs[i];
        if e.picks.len() > 1 {
            e.at = (e.at + 1) % e.picks.len();
            e.out = false;
            self.import_row(i);
            self.import_counts();
        }
    }

    pub(crate) fn import_filter(&mut self, only_check: bool) {
        self.import.only_check = only_check;
        self.import_rows();
    }

    /// Makes the playlist from what's picked.
    pub(crate) fn import_create(&mut self, name: &str) {
        let mut ids: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for e in &self.import.songs {
            if let Some(t) = e.pick()
                && !e.out
                && seen.insert(t.video_id.as_str())
            {
                ids.push(t.video_id.clone());
            }
        }
        if ids.is_empty() || self.needs_account("import playlists") {
            return;
        }
        let name = match name.trim() {
            "" => "Imported songs".to_string(),
            n => n.to_string(),
        };
        self.ui().global::<Ui>().set_import_stage(3);
        self.forget_pages(PageKind::AllPlaylists);
        let client = self.client.clone();
        let made = name.clone();
        let all = ids.len();
        let seq = self.import.seq;
        workers::run_ordered(
            move || {
                let mut parts = ids.chunks(CHUNK);
                let id = client.create_playlist(&name, "", parts.next().unwrap_or_default())?;
                let mut added = all.min(CHUNK);
                for part in parts {
                    // Forced: nothing is in it twice, and asking first would read it each time.
                    let add = || client.add_to_playlist_checked(&id, part, true);
                    let r = add().or_else(|e| {
                        log::warn!("import: {e}");
                        std::thread::sleep(Duration::from_secs(2));
                        add()
                    });
                    if let Err(e) = r {
                        log::warn!("import: stopped after {added} of {all}: {e}");
                        break;
                    }
                    added += part.len();
                }
                Ok((id, added))
            },
            move |r: music_core::Result<(String, usize)>| {
                with(|a| match r {
                    Ok((id, added)) => {
                        let id = a.playlist_made(id, &made);
                        if a.import.seq == seq {
                            a.import_again();
                            a.ui().global::<Ui>().set_import_open(false);
                        }
                        let msg = if added < all {
                            format!("Only {added} of {all} songs made it into '{made}'")
                        } else {
                            format!("Imported '{made}' with {added} songs")
                        };
                        if here::foreign(a.client.service(), &id) {
                            return a.notify(msg);
                        }
                        a.notify_with(msg, "Open", move |a| {
                            a.navigate(Route {
                                kind: PageKind::Playlist,
                                id,
                                title: made,
                            })
                        });
                    }
                    Err(e) => {
                        if a.import.seq == seq {
                            a.ui().global::<Ui>().set_import_stage(2);
                        }
                        a.account_failed("create the playlist", &e, None);
                    }
                });
            },
        );
    }
}

pub fn wire(g: &Ui) {
    g.on_import_show(|| {
        with(|a| a.import_open());
    });
    g.on_import_read(|t| {
        with(|a| a.import_read(&t));
    });
    g.on_import_file(|| {
        with(|a| a.import_file());
    });
    g.on_import_again(|| {
        with(|a| a.import_again());
    });
    g.on_import_continue(|| {
        with(|a| a.import_continue());
    });
    g.on_import_toggle(|i| {
        with(|a| a.import_toggle(i as usize));
    });
    g.on_import_other(|i| {
        with(|a| a.import_other(i as usize));
    });
    g.on_import_row_shown(|i| {
        // Asked while the list lays itself out: after it.
        let _ = slint::invoke_from_event_loop(move || {
            with(|a| a.import_art(i as usize));
        });
    });
    g.on_import_filter(|check| {
        with(|a| a.import_filter(check));
    });
    g.on_import_create(|name| {
        with(|a| a.import_create(&name));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, title: &str, by: &str, secs: u64) -> Track {
        Track {
            video_id: id.into(),
            title: title.into(),
            artists: by
                .split(", ")
                .map(|n| Named {
                    name: n.into(),
                    id: None,
                })
                .collect(),
            duration_ms: Some(secs * 1000),
            ..Track::default()
        }
    }

    fn want(title: &str, by: &str, secs: u64) -> Song {
        Song {
            title: title.into(),
            artists: by
                .split(", ")
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .collect(),
            duration_ms: (secs > 0).then_some(secs * 1000),
            ..Song::default()
        }
    }

    fn first(w: &Song, found: Vec<Track>) -> (String, Match) {
        let (p, m) = choose(w, found);
        (p.first().map_or("", |t| &t.video_id).to_string(), m)
    }

    #[test]
    fn the_recording_asked_for() {
        let found = || {
            vec![
                track("live", "In the Night (Live)", "The Weeknd", 250),
                track("other", "In The Night", "Someone Else", 235),
                track("it", "In The Night", "The Weeknd", 236),
            ]
        };
        let w = want("In the Night", "The Weeknd", 235);
        assert_eq!(first(&w, found()), ("it".into(), Match::Sure));
        let w = want("In the Night - Live", "The Weeknd", 250);
        assert_eq!(first(&w, found()), ("live".into(), Match::Sure));
    }

    #[test]
    fn someone_elses_song_is_the_same_recording_or_none() {
        let w = want("Blinding Lights", "The Weeknd", 200);
        let mut clean = track("clean", "Blinding Lights", "The Weeknd", 200);
        clean.explicit = false;
        let mut other = track("other", "Blinding Lights", "The Weeknd", 202);
        other.explicit = true;
        let live = track("live", "Blinding Lights (Live)", "The Weeknd", 200);
        let long = track("long", "Blinding Lights", "The Weeknd", 208);
        let all = vec![live.clone(), long.clone(), clean, other];
        let id = |v, e| alike(&w, e, v).map(|t: Track| t.video_id);
        assert_eq!(id(all.clone(), false).as_deref(), Some("clean"));
        assert_eq!(id(all, true).as_deref(), Some("other"));
        assert_eq!(id(vec![live, long], false), None);
    }

    #[test]
    fn a_song_of_yours_is_found_whatever_its_length() {
        let w = want("Blinding Lights", "The Weeknd", 262);
        let mut clean = track("clean", "Blinding Lights", "The Weeknd", 200);
        let mut own = clean.clone();
        own.video_id = "own".into();
        own.explicit = true;
        clean.explicit = false;
        let live = track("live", "Blinding Lights (Live)", "The Weeknd", 262);
        let cover = track("cover", "Blinding Lights", "Someone", 262);
        let found = vec![live.clone(), cover.clone(), clean, own];
        assert_eq!(closest(w.clone(), found).unwrap().video_id, "own");
        assert!(closest(w, vec![live, cover]).is_none());
    }

    #[test]
    fn what_other_services_add_to_titles() {
        for t in [
            "Dreams - 2004 Remaster",
            "Dreams (Remastered 2004)",
            "Dreams [Remastered]",
        ] {
            assert_eq!(title_of(t), "Dreams", "{t}");
        }
        assert_eq!(title_of("Popular (with Madonna)"), "Popular");
        assert_eq!(title_of("Popular (From The Idol) (feat. Carti)"), "Popular");
        assert_eq!(title_of("Stay - Live"), "Stay - Live");
        let w = want("Dreams - 2004 Remaster", "Fleetwood Mac", 257);
        let f = vec![track("a", "Dreams", "Fleetwood Mac", 258)];
        assert_eq!(first(&w, f), ("a".into(), Match::Sure));
    }

    #[test]
    fn anything_doubtful_is_to_check() {
        let w = want("Hello", "Adele", 295);
        let by_another = vec![track("a", "Hello", "Lionel Richie", 250)];
        assert_eq!(first(&w, by_another).1, Match::Unsure);
        let much_longer = vec![track("a", "Hello", "Adele", 420)];
        assert_eq!(first(&w, much_longer).1, Match::Unsure);
        let remix = vec![track("a", "Hello (Remix)", "Adele", 296)];
        assert_eq!(first(&w, remix).1, Match::Unsure);
        let nothing_like = vec![track("a", "Goodbye Moon", "Nobody", 100)];
        assert_eq!(first(&w, nothing_like).1, Match::Missing);
        assert_eq!(first(&w, Vec::new()).1, Match::Missing);
    }

    #[test]
    fn a_line_of_text_either_way_round() {
        let f = || vec![track("it", "In The Night", "The Weeknd", 236)];
        for t in ["The Weeknd - In the Night", "In the Night, The Weeknd"] {
            assert_eq!(
                first(&want(t, "", 0), f()),
                ("it".into(), Match::Sure),
                "{t}"
            );
        }
        // No artist said: found, but not surely the one meant.
        assert_eq!(first(&want("In the Night", "", 0), f()).1, Match::Unsure);
    }

    #[test]
    fn a_greyed_out_song_is_no_match() {
        let mut t = track("a", "Hello", "Adele", 295);
        t.unavailable = true;
        assert_eq!(
            first(&want("Hello", "Adele", 295), vec![t]).1,
            Match::Missing
        );
    }

    /// Looks up songs on YouTube Music, signed out and no faster than an import does.
    #[test]
    #[ignore = "uses the network"]
    fn live_look_ups() {
        let client = crate::live_tests::guest();
        for (t, by, secs) in [
            ("In the Night", "The Weeknd", 235),
            ("Dreams - 2004 Remaster", "Fleetwood Mac", 257),
            ("Bohemian Rhapsody - Remastered 2011", "Queen", 354),
            ("Popular (with Playboi Carti & Madonna)", "The Weeknd", 215),
            ("Back In Black", "AC/DC", 255),
            ("Déjà vu (feat. JAY-Z)", "Beyoncé", 240),
        ] {
            let (_, p, m) = look_up(&client, want(t, by, secs)).unwrap();
            let got = p.first().map(|t| (t.title.clone(), t.artist_line()));
            println!("{m:?} {t} -> {got:?}");
            assert_eq!(m, Match::Sure, "{t}");
        }
    }
}
