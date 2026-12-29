//! What each page shows. Pages are fetched on a worker into a banner or title, the page's own
//! tracks, blocks (headed track lists and card shelves) and a card grid, which the app then lays
//! out as rows.

use crate::search::{self, Heard};
use crate::{Card, PageKind, Route, here, stats};
use music_core::Result;
use music_core::lyrics::{self, Lyrics};
use music_core::service::{Client, Service};
use music_core::yt::model::*;
use std::collections::HashMap;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// How the current page continues.
#[derive(Clone)]
pub enum More {
    Playlist(Continuation),
    /// More cards for the grid.
    Grid(Continuation),
    /// More shelves (Home).
    Shelves(Continuation),
}

/// What the banner's Play and Shuffle play, when it isn't the page's own tracks.
#[derive(Clone)]
pub enum HeroPlay {
    Item(Item),
    Artist {
        radio: Option<WatchRef>,
        shuffle: Option<WatchRef>,
    },
}

/// The banner: albums, playlists, artists and Home's hero.
#[derive(Clone)]
pub struct Header {
    pub label: String,
    pub title: String,
    pub artist: String,
    /// The artists behind `artist`, which link to their pages.
    pub artists: Vec<Named>,
    pub thumbs: Vec<Thumb>,
    /// Rows leave out the artwork, the album column and the album's own artist.
    pub album: bool,
    /// Your own playlist: its tracks can be reordered.
    pub editable: bool,
    /// Artists: a wide picture, no cover.
    pub wide: bool,
    /// Artists: the YouTube channel, which finds their logo.
    pub channel: Option<String>,
    /// Albums and others' playlists: the playlist id that saves it, and whether it's saved.
    pub save: Option<(String, bool)>,
    /// Artists: the channel id that follows them, and whether you do.
    pub follow: Option<(String, bool)>,
    pub play: Option<HeroPlay>,
}

#[derive(Clone)]
pub enum Block {
    /// A heading, then tracks that play together.
    Tracks {
        title: String,
        more: Option<BrowseRef>,
        tracks: Vec<Track>,
    },
    Shelf(Shelf),
    /// A heading, then tracks that play together, each with its own count for the Plays
    /// column (the Artists page: how often you played it).
    Played {
        title: String,
        more: Option<BrowseRef>,
        tracks: Vec<(Track, String)>,
    },
    /// A song's lyrics beside its release date, credits and the artist's bio.
    Details {
        lyrics: Option<Lyrics>,
        /// "Released": "28 November 2019", "Written by": "Max Martin, …".
        info: Vec<(String, String)>,
        about: Option<String>,
    },
}

/// A page's first load.
#[derive(Default, Clone)]
pub struct Loaded {
    pub header: Option<Header>,
    /// A title row, for pages without a banner.
    pub title: Option<String>,
    /// The page's own tracks, after the banner or title.
    pub tracks: Vec<Track>,
    /// The tracks end with "237 tracks, 14 hours 3 minutes".
    pub summary: bool,
    pub blocks: Vec<Block>,
    pub grid: Vec<Item>,
    pub more: Option<More>,
    /// Playlists: where the songs recommended under it come from (fetched after the page).
    pub suggest: Option<SuggestionsFrom>,
    /// Opened by another service's id (from your history): the id it has on this one.
    pub id: Option<String>,
    /// It isn't on this service: what to say instead.
    pub missing: Option<String>,
}

/// What a page shows, in short: a page fetched again is only laid out again when this differs.
pub fn signature(l: &Loaded) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    l.title.hash(&mut h);
    if let Some(x) = &l.header {
        (&x.title, &x.artist, &x.save, &x.follow, x.editable).hash(&mut h);
    }
    let track = |t: &Track, h: &mut std::collections::hash_map::DefaultHasher| {
        (&t.video_id, &t.title, &t.set_video_id, t.unavailable).hash(h);
    };
    for t in &l.tracks {
        track(t, &mut h);
    }
    for b in &l.blocks {
        match b {
            Block::Tracks { title, tracks, .. } => {
                title.hash(&mut h);
                for t in tracks {
                    track(t, &mut h);
                }
            }
            Block::Played { title, tracks, .. } => {
                title.hash(&mut h);
                for (t, plays) in tracks {
                    track(t, &mut h);
                    plays.hash(&mut h);
                }
            }
            Block::Shelf(s) => {
                s.title.hash(&mut h);
                for i in &s.items {
                    item_id(i).hash(&mut h);
                }
            }
            Block::Details { info, about, .. } => (info, about).hash(&mut h),
        }
    }
    for i in &l.grid {
        item_id(i).hash(&mut h);
    }
    l.more.is_some().hash(&mut h);
    h.finish()
}

/// What a continuation brought.
pub enum Extra {
    Tracks(Vec<Track>),
    Grid(Vec<Item>),
    Blocks(Vec<Block>),
}

/// A feed route's id: "browse id|params".
pub fn feed_id(r: &BrowseRef) -> String {
    match &r.params {
        Some(p) => format!("{}|{p}", r.browse_id),
        None => r.browse_id.clone(),
    }
}

fn feed_ref(id: &str) -> BrowseRef {
    match id.split_once('|') {
        Some((b, p)) => BrowseRef {
            browse_id: b.into(),
            params: Some(p.into()),
        },
        None => BrowseRef {
            browse_id: id.into(),
            params: None,
        },
    }
}

/// The page Spotify's and Apple Music's ids open: `spotify:album:…`, `apple:artist:…`.
fn kind_of(id: &str) -> Option<PageKind> {
    let (service, rest) = id.split_once(':')?;
    if !matches!(service, "spotify" | "apple") {
        return None;
    }
    Some(match rest.split_once(':')?.0 {
        "track" | "song" => PageKind::Song,
        "album" => PageKind::Album,
        "artist" => PageKind::Artist,
        "playlist" => PageKind::Playlist,
        _ => return None,
    })
}

/// The page a link to the service in use opens, when that's what was pasted.
pub fn pasted(service: Service, text: &str) -> Option<Route> {
    let text = text.trim();
    let id = match service {
        // Its own look at links knows YouTube's many shapes (`yt::uploads::pasted`).
        Service::YouTube => return None,
        Service::Spotify if text.starts_with("spotify:") => text.to_string(),
        Service::Spotify => {
            let path = text.split_once("open.spotify.com/")?.1;
            let path = path.split(['?', '#']).next()?;
            let mut parts = path.split('/').filter(|p| !p.starts_with("intl-"));
            format!("spotify:{}:{}", parts.next()?, parts.next()?)
        }
        Service::Apple => {
            let path = text.split_once("music.apple.com/")?.1;
            let (path, query) = path.split_once('?').unwrap_or((path, ""));
            // us/album/name/123, or us/album/123; `?i=` names one of its songs.
            let kind = path.split('/').nth(1)?;
            let id = path.trim_end_matches('/').rsplit('/').next()?;
            match query.split('&').find_map(|q| q.strip_prefix("i=")) {
                Some(song) => format!("apple:song:{song}"),
                None => format!("apple:{kind}:{id}"),
            }
        }
    };
    let last = id.rsplit(':').next()?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    (!last.is_empty() && last.bytes().all(plain)).then_some(())?;
    Some(Route {
        kind: kind_of(&id)?,
        id,
        title: String::new(),
    })
}

/// Where a browse link leads in the app.
pub fn route_for(r: &BrowseRef, title: &str) -> Route {
    if let Some(radio) = crate::radio::route(&r.browse_id, title) {
        return radio;
    }
    let id = &r.browse_id;
    if let Some(kind) = kind_of(id) {
        return Route {
            kind,
            id: id.clone(),
            title: title.into(),
        };
    }
    let (kind, id) = if id.starts_with("VL") {
        (PageKind::Playlist, id.clone())
    } else if id.starts_with("MPRE") {
        (PageKind::Album, id.clone())
    } else if id.starts_with("UC") {
        (PageKind::Artist, id.clone())
    } else {
        (PageKind::Feed, feed_id(r))
    };
    Route {
        kind,
        id,
        title: title.into(),
    }
}

/// Fetches a page (on a worker), with your edits on its songs. `hidden` playlists are left out
/// of All playlists.
/// `heard`: what you play, which search results go by.
/// `log`: what a page of another service's, from your history, is found by.
pub fn load(
    client: &Arc<Client>,
    r: &Route,
    hidden: &[String],
    heard: &Heard,
    log: &stats::Log,
) -> Result<Loaded> {
    let mut l = match here::page(client, log, r)? {
        here::Page::Here => fetch(client, r, hidden, heard)?,
        here::Page::At(id) => {
            let r = Route { id, ..r.clone() };
            Loaded {
                id: Some(r.id.clone()),
                ..fetch(client, &r, hidden, heard)?
            }
        }
        here::Page::Missing => Loaded {
            missing: Some(here::missing(&r.title, client.service())),
            ..Default::default()
        },
    };
    crate::edits::apply_loaded(&mut l);
    Ok(l)
}

/// Runs `job` beside the page's own request; what it found, or nothing if it failed.
fn alongside(
    what: &'static str,
    job: impl FnOnce() -> Result<Vec<Track>> + Send + 'static,
) -> mpsc::Receiver<Vec<Track>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let found = job().unwrap_or_else(|e| {
            log::warn!("{what}: {e}");
            Vec::new()
        });
        let _ = tx.send(found);
    });
    rx
}

fn fetch(client: &Arc<Client>, r: &Route, hidden: &[String], heard: &Heard) -> Result<Loaded> {
    Ok(match r.kind {
        PageKind::Home => home(client.home()?),
        PageKind::Explore => {
            let f = client.explore()?;
            Loaded {
                title: Some(r.title.clone()),
                blocks: blocks(f.shelves, false),
                more: f.continuation.map(More::Shelves),
                ..Default::default()
            }
        }
        PageKind::Feed => {
            let f = client.feed(&feed_ref(&r.id))?;
            let title = f.title.clone().filter(|t| !t.is_empty());
            // A single shelf (new releases, a discography) is the whole page: a grid.
            if f.shelves.len() == 1 {
                let s = f.shelves.into_iter().next().unwrap_or_default();
                let title = title
                    .or(Some(s.title).filter(|t| !t.is_empty()))
                    .unwrap_or_else(|| r.title.clone());
                Loaded {
                    title: Some(title),
                    grid: s.items,
                    more: f.continuation.map(More::Grid),
                    ..Default::default()
                }
            } else {
                Loaded {
                    title: Some(title.unwrap_or_else(|| r.title.clone())),
                    blocks: blocks(f.shelves, false),
                    more: f.continuation.map(More::Shelves),
                    ..Default::default()
                }
            }
        }
        PageKind::Song => song(client, &r.id)?,
        PageKind::Search => {
            // Its Songs filter alongside, which finds the song meant when the plain search
            // doesn't, and YouTube itself, for the uploads YouTube Music leaves out. The page
            // does without either when it fails or keeps it waiting.
            let (c, q) = (client.clone(), r.id.clone());
            let songs = alongside("songs search", move || {
                let found = c.search(&q, Some(SearchFilter::Songs))?;
                Ok(tracks_of(found.items))
            });
            let (c, q) = (client.clone(), r.id.clone());
            let uploads = alongside("uploads search", move || c.uploads(&q));
            // What it suggests for the same words, too: signed in, both searches can bury the
            // song (for "after hours", under others by The Weeknd), which suggestions don't.
            let (c, q) = (client.clone(), r.id.clone());
            let named = alongside("suggestions", move || Ok(tracks_of(c.suggestions(&q)?.1)));
            let music = client.search(&r.id, None)?;
            let mut found = named
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or_default();
            found.retain(|t| t.kind == TrackKind::Song);
            found.extend(
                songs
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap_or_default(),
            );
            let uploads = uploads
                .recv_timeout(Duration::from_millis(500))
                .unwrap_or_default();
            search::page(&r.id, music, found, uploads, heard)
        }
        PageKind::History => Loaded {
            title: Some(r.title.clone()),
            tracks: tracks_of(client.history()?.shelves.into_iter().flat_map(|s| s.items)),
            ..Default::default()
        },
        PageKind::Albums | PageKind::AllPlaylists => {
            let f = match r.kind {
                // All of them, so any order covers the whole library.
                PageKind::Albums => client.feed_all(client.library_albums()?, 10_000)?,
                _ => client.library_playlists()?,
            };
            Loaded {
                title: Some(r.title.clone()),
                more: f.continuation.clone().map(More::Grid),
                grid: visible(f.shelves.into_iter().flat_map(|s| s.items), hidden),
                ..Default::default()
            }
        }
        PageKind::Album => {
            let a = client.album(&r.id)?;
            Loaded {
                header: Some(Header {
                    label: String::new(),
                    title: a.title,
                    artist: names(&a.artists),
                    artists: a.artists,
                    thumbs: a.thumbs,
                    album: true,
                    editable: false,
                    wide: false,
                    channel: None,
                    save: a.playlist_id.zip(a.saved),
                    follow: None,
                    play: None,
                }),
                tracks: a.tracks,
                summary: true,
                blocks: blocks(a.shelves, false),
                ..Default::default()
            }
        }
        PageKind::Artist => {
            let a = client.artist(&r.id)?;
            Loaded {
                header: Some(Header {
                    label: String::new(),
                    title: a.name,
                    artist: a.audience.unwrap_or_default(),
                    artists: Vec::new(),
                    thumbs: a.thumbs,
                    album: false,
                    editable: false,
                    wide: true,
                    channel: a.channel_id.clone().or(Some(a.id)),
                    save: None,
                    follow: a.channel_id.zip(a.subscribed),
                    play: Some(HeroPlay::Artist {
                        radio: a.radio,
                        shuffle: a.shuffle,
                    }),
                }),
                blocks: blocks(a.shelves, true),
                ..Default::default()
            }
        }
        _ => {
            let p = client.playlist(&r.id)?;
            // Without a cover of its own (Liked songs), the first track's stands in.
            let thumbs = if p.thumbs.is_empty() {
                p.tracks
                    .first()
                    .map(|t| t.thumbs.clone())
                    .unwrap_or_default()
            } else {
                p.thumbs
            };
            let editable = p.owned && r.kind == PageKind::Playlist;
            let suggest = (r.kind == PageKind::Playlist).then(|| match p.suggestions {
                Some(c) if editable => SuggestionsFrom::Shelf(c),
                _ => SuggestionsFrom::Radio {
                    playlist_id: p.id.clone(),
                    continuation: None,
                },
            });
            Loaded {
                header: Some(Header {
                    label: "Playlist".into(),
                    title: if r.kind == PageKind::Liked {
                        r.title.clone()
                    } else {
                        p.title
                    },
                    artist: p.author.map(|a| a.name).unwrap_or_default(),
                    artists: Vec::new(),
                    thumbs,
                    album: false,
                    editable,
                    wide: false,
                    channel: None,
                    save: p.saved.map(|s| (p.id.clone(), s)),
                    follow: None,
                    play: None,
                }),
                tracks: p.tracks,
                more: p.continuation.map(More::Playlist),
                summary: true,
                suggest,
                ..Default::default()
            }
        }
    })
}

pub fn load_more(client: &Client, m: More, hidden: &[String]) -> Result<(Extra, Option<More>)> {
    let (mut extra, more) = fetch_more(client, m, hidden)?;
    crate::edits::apply_extra(&mut extra);
    Ok((extra, more))
}

fn fetch_more(client: &Client, m: More, hidden: &[String]) -> Result<(Extra, Option<More>)> {
    Ok(match m {
        More::Playlist(c) => {
            let (t, c) = client.playlist_more(&c)?;
            (Extra::Tracks(t), c.map(More::Playlist))
        }
        More::Grid(c) => {
            let f = client.feed_more(&c)?;
            (
                Extra::Grid(visible(f.shelves.into_iter().flat_map(|s| s.items), hidden)),
                f.continuation.map(More::Grid),
            )
        }
        More::Shelves(c) => {
            let f = client.feed_more(&c)?;
            (
                Extra::Blocks(blocks(f.shelves, false)),
                f.continuation.map(More::Shelves),
            )
        }
    })
}

/// The Artists page: what you've listened to in Ember over the period in the route (the top
/// artists and their songs, the songs and albums you played most), who's rising and fading this
/// month, then the artists in your library. With `logging` off (Settings), it says nothing new
/// is counted.
pub fn artists(client: &Client, r: &Route, log: &stats::Log, logging: bool) -> Result<Loaded> {
    let library = if client.signed_in() {
        match client.library_artists() {
            Ok(f) => Some(f),
            // The stats are here all the same.
            Err(e) if !log.plays.is_empty() => {
                log::warn!("library artists: {e}");
                None
            }
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    let period = stats::Period::from_id(&r.id);
    let now = music_core::paths::unix_now();
    let mut l = stats_page(log, period, now, library.as_ref());
    l.title = Some(r.title.clone());
    if !logging {
        // Nothing yet, and nothing coming: no "songs add up here".
        if log.plays.is_empty() {
            l.blocks.clear();
        }
        l.blocks.insert(
            0,
            Block::Tracks {
                title: "Listening history is off in Settings, so nothing new is counted.".into(),
                more: None,
                tracks: Vec::new(),
            },
        );
    }
    if let Some(f) = library {
        let grid: Vec<Item> = f.shelves.into_iter().flat_map(|s| s.items).collect();
        if !grid.is_empty() {
            // A heading over the grid that follows.
            l.blocks.push(Block::Tracks {
                title: "In your library".into(),
                more: None,
                tracks: Vec::new(),
            });
        }
        l.grid = grid;
        l.more = f.continuation.map(More::Grid);
    }
    Ok(l)
}

/// The Artists page's stats, as of `now`. Artist cards take their picture from the library
/// when it has one, else from the song of theirs you played most.
fn stats_page(log: &stats::Log, period: stats::Period, now: u64, library: Option<&Feed>) -> Loaded {
    use stats::{duration, plays};
    let known: Vec<&ArtistCard> = library
        .into_iter()
        .flat_map(|f| f.shelves.iter().flat_map(|s| &s.items))
        .filter_map(|i| match i {
            Item::Artist(a) if !a.thumbs.is_empty() => Some(a),
            _ => None,
        })
        .collect();
    let by_id: HashMap<&str, &ArtistCard> = known.iter().map(|a| (a.id.as_str(), *a)).collect();
    let by_name: HashMap<String, &ArtistCard> =
        known.iter().map(|a| (stats::same(&a.name), *a)).collect();
    // Only artists with a page to open get a card.
    let artist = |t: &stats::Total, subtitle: String| -> Option<Item> {
        let id = t.id.clone()?;
        let mine = by_id.get(id.as_str()).or_else(|| {
            // Heard on another service only, and in your library on this one.
            (!log.own(&id)).then(|| by_name.get(&t.key)).flatten()
        });
        let (id, thumbs) = match mine {
            Some(a) => (a.id.clone(), a.thumbs.clone()),
            None => (id, log.songs[t.top_song].thumbs()),
        };
        Some(Item::Artist(ArtistCard {
            id,
            name: t.name.clone(),
            subtitle,
            thumbs,
        }))
    };
    let shelf = |title: String, items: Vec<Item>| {
        Block::Shelf(Shelf {
            title,
            items,
            more: None,
        })
    };
    let played = |totals: &[stats::Total], n: usize| -> Vec<(Track, String)> {
        totals
            .iter()
            .take(n)
            .map(|t| (log.songs[t.top_song].track(), t.plays.to_string()))
            .collect()
    };

    let since = period.since(now);
    let top = stats::top_artists(log, since, u64::MAX);
    let mut b = Vec::new();
    if top.is_empty() {
        b.push(Block::Tracks {
            title: if log.plays.is_empty() {
                "No listening stats yet".into()
            } else {
                format!("Nothing played {}.", period.phrase())
            },
            more: None,
            tracks: Vec::new(),
        });
    } else {
        let songs = stats::top_songs(log, since, u64::MAX);
        let items: Vec<Item> = top
            .iter()
            .filter_map(|t| artist(t, format!("{} · {}", duration(t.secs), plays(t.plays))))
            .take(20)
            .collect();
        b.push(shelf("Top artists".to_string(), items));
        // The top three, each with the songs of theirs you played most; "See all" opens them.
        for t in top.iter().filter(|t| t.id.is_some()).take(3) {
            let theirs = stats::songs_by(log, &t.key, since, u64::MAX);
            b.push(Block::Played {
                title: format!("{} · {}", t.name, duration(t.secs)),
                more: t.id.clone().map(|id| BrowseRef {
                    browse_id: id,
                    params: None,
                }),
                tracks: played(&theirs, 5),
            });
        }
        b.push(Block::Played {
            title: "Most played".into(),
            more: None,
            tracks: played(&songs, 20),
        });
        let albums: Vec<Item> = stats::top_albums(log, since, u64::MAX)
            .iter()
            .filter_map(|t| {
                let song = &log.songs[t.top_song];
                let by = song
                    .artists
                    .first()
                    .map(|a| a.0.as_str())
                    .unwrap_or_default();
                Some(Item::Album(AlbumCard {
                    id: t.id.clone()?,
                    title: t.name.clone(),
                    // The card's line under the title.
                    artists: vec![Named {
                        name: format!("{by} · {}", plays(t.plays)),
                        id: None,
                    }],
                    thumbs: song.thumbs(),
                    ..Default::default()
                }))
            })
            .take(20)
            .collect();
        if !albums.is_empty() {
            b.push(shelf("Top albums".into(), albums));
        }
    }
    // This month against the ones before, whatever the period.
    let rising: Vec<Item> = stats::rising(log, now)
        .iter()
        .filter_map(|t| {
            artist(
                &t.total,
                format!("{}, up from {}", duration(t.now), duration(t.before)),
            )
        })
        .take(20)
        .collect();
    if !rising.is_empty() {
        b.push(shelf("Rising this month".into(), rising));
    }
    let first = stats::first_heard(log);
    let new: Vec<Item> = stats::new_artists(log, now)
        .iter()
        .filter_map(|t| {
            let at = first.get(&t.key).copied().unwrap_or(t.first);
            artist(t, format!("First heard {}", stats::date(at)))
        })
        .take(20)
        .collect();
    if !new.is_empty() {
        b.push(shelf("New to you".into(), new));
    }
    let fading = stats::fading(log, now);
    if !fading.is_empty() {
        let last: std::collections::HashMap<String, u64> = stats::top_artists(log, 0, u64::MAX)
            .into_iter()
            .map(|t| (t.key, t.last))
            .collect();
        let items: Vec<Item> = fading
            .iter()
            .filter_map(|t| {
                let at = last.get(&t.total.key).copied().unwrap_or(t.total.last);
                artist(&t.total, format!("Last played {}", stats::date(at)))
            })
            .take(20)
            .collect();
        if !items.is_empty() {
            b.push(shelf("Fading".into(), items));
        }
    }
    Loaded {
        blocks: b,
        ..Default::default()
    }
}

/// Home: YouTube's first pick as the hero, then every shelf as cards.
fn home(f: Feed) -> Loaded {
    let mut l = Loaded {
        more: f.continuation.clone().map(More::Shelves),
        ..Default::default()
    };
    // A mix or album from a recommendation shelf; else the first song (its radio); else anything.
    let pick = |want: fn(&Item) -> bool| {
        f.shelves.iter().find_map(|s| {
            let ours = s.title.to_lowercase().contains("library");
            s.items
                .iter()
                .find(|i| !ours && want(i))
                .map(|i| (s.title.clone(), i.clone()))
        })
    };
    let hero = pick(|i| matches!(i, Item::Album(_) | Item::Playlist(_)))
        .or_else(|| pick(|i| matches!(i, Item::Track(_))))
        .or_else(|| {
            f.shelves
                .iter()
                .find_map(|s| s.items.first().map(|i| (s.title.clone(), i.clone())))
        });
    // The shelf the hero comes from doesn't show it again.
    let mut shelves = f.shelves;
    if let Some((title, item)) = &hero {
        let id = item_id(item);
        if let Some(s) = shelves.iter_mut().find(|s| s.title == *title) {
            s.items.retain(|i| item_id(i) != id);
        }
    }
    match hero {
        Some((shelf, item)) => {
            let (title, artist, thumbs) = match &item {
                Item::Track(t) => (t.title.clone(), t.artist_line(), t.thumbs.clone()),
                Item::Album(a) => (a.title.clone(), names(&a.artists), a.thumbs.clone()),
                Item::Playlist(p) => (p.title.clone(), p.subtitle.clone(), p.thumbs.clone()),
                Item::Artist(a) => (a.name.clone(), a.subtitle.clone(), a.thumbs.clone()),
                Item::Link(l) => (l.title.clone(), String::new(), Vec::new()),
            };
            let artists = artists_of(&item);
            l.header = Some(Header {
                label: if shelf.is_empty() {
                    "For you".into()
                } else {
                    shelf
                },
                title,
                artist,
                artists,
                thumbs,
                album: false,
                editable: false,
                wide: false,
                channel: None,
                save: None,
                follow: None,
                play: Some(HeroPlay::Item(item)),
            });
        }
        None => l.title = Some("Home".into()),
    }
    l.blocks = blocks(shelves, false);
    l
}

/// Shelves as blocks. With `lists`, a shelf of songs (an artist's top songs) is a track list.
fn blocks(shelves: Vec<Shelf>, lists: bool) -> Vec<Block> {
    shelves
        .into_iter()
        .filter(|s| !s.items.is_empty())
        .map(|s| {
            let songs = s
                .items
                .iter()
                .all(|i| matches!(i, Item::Track(t) if t.kind == TrackKind::Song));
            if lists && songs {
                Block::Tracks {
                    title: s.title,
                    more: s.more,
                    tracks: tracks_of(s.items),
                }
            } else {
                Block::Shelf(s)
            }
        })
        .collect()
}

fn visible(items: impl Iterator<Item = Item>, hidden: &[String]) -> Vec<Item> {
    items
        .filter(|i| !matches!(i, Item::Playlist(p) if hidden.contains(&p.id)))
        .collect()
}

pub fn tracks_of(items: impl IntoIterator<Item = Item>) -> Vec<Track> {
    items
        .into_iter()
        .filter_map(|i| match i {
            Item::Track(t) => Some(t),
            _ => None,
        })
        .collect()
}

/// Its address on its service's site, for sharing.
pub fn link(item: &Item) -> String {
    const SITE: &str = "https://music.youtube.com";
    let id = item_id(item);
    if let Some((kind, raw)) = id.strip_prefix("spotify:").and_then(|r| r.split_once(':')) {
        return format!("https://open.spotify.com/{kind}/{raw}");
    }
    if let Some((kind, raw)) = id.strip_prefix("apple:").and_then(|r| r.split_once(':')) {
        return format!("https://music.apple.com/us/{kind}/{raw}");
    }
    match item {
        Item::Track(t) => format!("{SITE}/watch?v={}", t.video_id),
        Item::Album(a) => format!("{SITE}/browse/{}", a.id),
        Item::Artist(a) => format!("{SITE}/channel/{}", a.id),
        Item::Playlist(p) => format!("{SITE}/playlist?list={}", p.id.trim_start_matches("VL")),
        Item::Link(l) => format!("{SITE}/browse/{}", l.browse_id),
    }
}

/// A song's page: the song on the banner, its other versions (live, remixes, acoustic…) and
/// YouTube's Related tab (similar songs, other performances, similar artists, more from them).
fn song(client: &Client, id: &str) -> Result<Loaded> {
    let w = client.watch_next(Some(id), None, None)?;
    let Some(t) = w.tracks.iter().find(|t| t.video_id == id).cloned() else {
        return Err(music_core::Error::Unavailable("song not found".into()));
    };
    let t = crate::edits::applied(t);
    let artist = t
        .artists
        .first()
        .map(|a| a.name.clone())
        .unwrap_or_default();
    let query = format!("{} {artist}", base_title(&t.title));
    // Everything else at once: each is its own request.
    let (related, versions, videos, (released, credits), lyrics) = std::thread::scope(|s| {
        let related = s.spawn(|| match &w.related_id {
            Some(r) => client.related(r).unwrap_or_default(),
            None => Default::default(),
        });
        let versions = s.spawn(|| {
            client
                .search(&query, Some(SearchFilter::Songs))
                .map(|r| versions_of(&t, r.top.into_iter().chain(r.items)))
                .unwrap_or_default()
        });
        let videos = s.spawn(|| {
            client
                .search(&query, Some(SearchFilter::Videos))
                .map(|r| videos_of(&t, &artist, r.top.into_iter().chain(r.items)))
                .unwrap_or_default()
        });
        let about = s.spawn(|| client.about(id));
        let lyrics = s.spawn(|| lyrics_for(client, &t, w.lyrics_id.as_deref()));
        (
            related.join().unwrap_or_default(),
            versions.join().unwrap_or_default(),
            videos.join().unwrap_or_default(),
            about.join().unwrap_or_default(),
            lyrics.join().ok().flatten(),
        )
    });
    let (related, about) = related;
    let mut label = match t.kind {
        TrackKind::Video => "Music video",
        TrackKind::Song => "Song",
    }
    .to_string();
    if let Some(a) = t.album.as_ref().filter(|a| !a.name.is_empty()) {
        label += &format!(" · {}", a.name);
    }
    if let Some(y) = released.as_deref().and_then(|d| d.get(..4)) {
        label += &format!(" · {y}");
    }
    let mut info: Vec<(String, String)> = released
        .as_deref()
        .and_then(long_date)
        .map(|d| ("Released".to_string(), d))
        .into_iter()
        .collect();
    info.extend(
        credits
            .sections
            .into_iter()
            .map(|s| (s.role, s.names.join(", "))),
    );
    let about = about.map(|a| first_sentences(&a, 420));
    let mut blocks = Vec::new();
    if lyrics.is_some() || !info.is_empty() || about.is_some() {
        blocks.push(Block::Details {
            lyrics,
            info,
            about,
        });
    }
    if !versions.is_empty() {
        blocks.push(Block::Tracks {
            title: "Other versions".into(),
            more: None,
            tracks: versions,
        });
    }
    if !videos.is_empty() {
        blocks.push(Block::Shelf(Shelf {
            title: "Music videos".into(),
            items: videos.into_iter().map(Item::Track).collect(),
            more: None,
        }));
    }
    blocks.extend(self::blocks(related.shelves, false));
    Ok(Loaded {
        header: Some(Header {
            label,
            title: t.title.clone(),
            artist: names(&t.artists),
            artists: t.artists.clone(),
            thumbs: t.thumbs.clone(),
            album: false,
            editable: false,
            wide: false,
            channel: None,
            save: None,
            follow: None,
            play: Some(HeroPlay::Item(Item::Track(t))),
        }),
        blocks,
        ..Default::default()
    })
}

/// Whether lyrics may come from Unison and LRCLIB too (Settings > Lyrics).
pub static THIRD_PARTY_LYRICS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// A song's lyrics (`lyrics::find`: Unison, YouTube's timed ones, LRCLIB, then plain; cached).
/// `lyrics_id` is the watch page's lyrics tab when the caller has it.
pub fn lyrics_for(client: &Client, t: &Track, lyrics_id: Option<&str>) -> Option<Lyrics> {
    let artist = t
        .artists
        .first()
        .map(|a| a.name.as_str())
        .unwrap_or_default();
    let q = lyrics::Query {
        video_id: &t.video_id,
        title: &t.title,
        artist,
        album: t.album.as_ref().map(|a| a.name.as_str()),
        duration_ms: t.duration_ms,
        lyrics_id,
        third_party: THIRD_PARTY_LYRICS.load(std::sync::atomic::Ordering::Relaxed),
    };
    let l = lyrics::find(client, &q);
    log::info!(
        "lyrics {}: {}",
        t.video_id,
        l.as_ref()
            .map_or("none".into(), |l| format!("{} {:?}", l.source, l.timing))
    );
    l
}

/// "2019-11-28" -> "28 November 2019".
fn long_date(d: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let mut p = d.splitn(3, '-');
    let (y, m, day) = (p.next()?, p.next()?, p.next()?);
    let m: usize = m.parse().ok()?;
    let day: u32 = day.parse().ok()?;
    Some(format!("{day} {} {y}", MONTHS.get(m.checked_sub(1)?)?))
}

/// The opening of a long text, cut at a sentence end near `max` characters.
fn first_sentences(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    match cut.rfind(". ") {
        Some(i) if i > max / 3 => cut[..=i].to_string(),
        _ => format!("{}…", cut.trim_end()),
    }
}

/// Search results that are videos of this song by the same artist (its music video, live
/// performances).
fn videos_of(t: &Track, artist: &str, found: impl Iterator<Item = Item>) -> Vec<Track> {
    let base = base_title(&t.title);
    let artist = artist.to_lowercase();
    found
        .filter_map(|i| match i {
            Item::Track(x) => Some(x),
            _ => None,
        })
        .filter(|x| x.video_id != t.video_id && !x.unavailable)
        .filter(|x| {
            let title = x.title.to_lowercase();
            title.contains(&base)
                && (title.contains(&artist)
                    || x.artists.iter().any(|a| a.name.to_lowercase() == artist))
        })
        .take(8)
        .collect()
}

/// A title without its "(Live…)", "[Remix]" or " - Acoustic" part, lowercased.
fn base_title(title: &str) -> String {
    let end = [" (", " [", " - "]
        .iter()
        .filter_map(|p| title.find(p))
        .min()
        .unwrap_or(title.len());
    title[..end].trim().to_lowercase()
}

/// Search results that are this song in another form: the same base title, but not the same
/// title again (the same recording on another release).
fn versions_of(t: &Track, found: impl Iterator<Item = Item>) -> Vec<Track> {
    let base = base_title(&t.title);
    let same = t.title.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    found
        .filter_map(|i| match i {
            Item::Track(x) => Some(x),
            _ => None,
        })
        .filter(|x| x.video_id != t.video_id && !x.unavailable)
        .filter(|x| {
            let title = x.title.to_lowercase();
            base_title(&x.title) == base && title != same && seen.insert(title)
        })
        .take(12)
        .collect()
}

/// What tells two items apart.
pub fn item_id(item: &Item) -> &str {
    match item {
        Item::Track(t) => &t.video_id,
        Item::Album(a) => &a.id,
        Item::Artist(a) => &a.id,
        Item::Playlist(p) => &p.id,
        Item::Link(l) => &l.browse_id,
    }
}

/// The token "Not interested" sends, on Home recommendations.
pub fn not_interested(item: &Item) -> Option<&str> {
    match item {
        Item::Track(t) => t.not_interested.as_deref(),
        Item::Album(a) => a.not_interested.as_deref(),
        Item::Playlist(p) => p.not_interested.as_deref(),
        _ => None,
    }
}

/// The artists of a song or album.
pub fn artists_of(item: &Item) -> Vec<Named> {
    match item {
        Item::Track(t) => t.artists.clone(),
        Item::Album(a) => a.artists.clone(),
        _ => Vec::new(),
    }
}

pub fn names(n: &[Named]) -> String {
    n.iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A card for an item, without its artwork (that's asked for when it's drawn).
pub fn card_for(item: &Item) -> Card {
    let (title, subtitle) = match item {
        Item::Track(t) => (t.title.clone(), t.artist_line()),
        Item::Album(a) => {
            let kind = match a.kind {
                AlbumKind::Album => "Album",
                AlbumKind::Single => "Single",
                AlbumKind::Ep => "EP",
            };
            // On an artist's page the artist goes without saying.
            let sub = match (names(&a.artists), a.year) {
                (n, _) if !n.is_empty() => n,
                (_, Some(y)) if a.kind == AlbumKind::Album => y.to_string(),
                (_, Some(y)) => format!("{kind} · {y}"),
                _ => kind.to_string(),
            };
            (a.title.clone(), sub)
        }
        Item::Artist(a) => (a.name.clone(), a.subtitle.clone()),
        Item::Playlist(p) => (p.title.clone(), p.subtitle.clone()),
        Item::Link(l) => (l.title.clone(), String::new()),
    };
    let color = match item {
        Item::Link(l) => match l.color {
            Some(c) => slint::Color::from_argb_encoded(c),
            None => slint::Color::from_rgb_u8(0x76, 0x29, 0x1E),
        },
        _ => slint::Color::default(),
    };
    Card {
        title: title.into(),
        subtitle: subtitle.into(),
        art: Default::default(),
        round: matches!(item, Item::Artist(_)),
        tile: matches!(item, Item::Link(_)),
        color,
        playable: !matches!(item, Item::Link(_)),
        video: matches!(item, Item::Track(t) if t.kind == TrackKind::Video),
        at: 0.0,
    }
}

/// The picture to load for a card shown `px` wide. A music video shows its 16:9 YouTube
/// thumbnail: the one it came with when that's wide, else YouTube's own.
pub fn card_url(item: &Item, px: u32) -> Option<String> {
    if let Item::Track(t) = item
        && t.kind == TrackKind::Video
    {
        let wide: Vec<Thumb> = t
            .thumbs
            .iter()
            .filter(|th| {
                th.url.contains("ytimg.com") && th.height > 0 && th.width * 9 >= th.height * 15
            })
            .cloned()
            .collect();
        return crate::images::url_for(&wide, px).or_else(|| {
            Some(format!(
                "https://i.ytimg.com/vi/{}/mqdefault.jpg",
                t.video_id
            ))
        });
    }
    crate::images::url_for(thumbs(item), px)
}

/// The artwork a card shows.
pub fn thumbs(item: &Item) -> &[Thumb] {
    match item {
        Item::Track(t) => &t.thumbs,
        Item::Album(a) => &a.thumbs,
        Item::Artist(a) => &a.thumbs,
        Item::Playlist(p) => &p.thumbs,
        Item::Link(_) => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_open_and_copy_on_their_own_service() {
        let id = |s, t: &str| pasted(s, t).map(|r| (r.kind, r.id));
        let sp = |t: &str| id(Service::Spotify, t);
        assert_eq!(
            sp("https://open.spotify.com/intl-nl/album/4yP0hdKOZPNshxUOjY0cZj?si=x"),
            Some((
                PageKind::Album,
                "spotify:album:4yP0hdKOZPNshxUOjY0cZj".into()
            ))
        );
        assert_eq!(sp("spotify:track:7x9n").unwrap().0, PageKind::Song);
        assert_eq!(sp("https://open.spotify.com/show/7x9n"), None);
        assert_eq!(sp("https://music.apple.com/us/album/a/1"), None);
        let ap = |t: &str| id(Service::Apple, t);
        assert_eq!(
            ap("https://music.apple.com/gb/album/in-the-night/1440870150?i=1440870373"),
            Some((PageKind::Song, "apple:song:1440870373".into()))
        );
        assert_eq!(
            ap("https://music.apple.com/us/playlist/hits/pl.f4d106fed2bd41149aaacabb233eb5eb")
                .unwrap()
                .0,
            PageKind::Playlist
        );
        assert_eq!(ap("in the night"), None);
        // And back again.
        let t = |v: &str| {
            link(&Item::Track(Track {
                video_id: v.into(),
                ..Default::default()
            }))
        };
        assert_eq!(
            t("spotify:track:7x9n"),
            "https://open.spotify.com/track/7x9n"
        );
        assert_eq!(t("apple:song:12"), "https://music.apple.com/us/song/12");
        assert_eq!(
            t("dQw4w9WgXcQ"),
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
        );
    }
}
