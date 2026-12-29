//! Apple Music: the library, search and pages over the API its web player uses, and the songs in
//! Apple's own player, in a browser no one sees ([`Deck`]).

mod map;
mod token;
mod web;

use deck::{Deck, Kind};
use music_core::lyrics::{self, Lyrics};
use music_core::service::{LIKED, Provider};
use music_core::yt::model::*;
use music_core::{Error, Result, secret};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use web::{Failed, Method, enc};

/// The sign-in, encrypted, in the settings folder.
const FILE: &str = "apple.dat";
/// Apple's player. Its key only works on an `apple.com` page.
pub static PLAYER: Kind = Kind {
    name: "Apple Music",
    page: include_str!("page.html"),
    address: "https://ember.apple.com/",
    profile: "apple",
    failure,
    outside: false,
};

fn failure(why: &str) -> Error {
    let up = why.to_ascii_uppercase();
    let has = |w: &[&str]| w.iter().any(|w| up.contains(w));
    if has(&["NETWORK", "TIMEOUT", "FETCH"]) {
        Error::Net(format!("Apple Music: {why}"))
    } else if has(&["SUBSCRIPTION"]) {
        Error::Refused("Apple Music needs a subscription".into())
    } else {
        Error::Unavailable(format!("Apple Music: {why}"))
    }
}

/// Songs of a radio.
const RADIO: usize = 40;

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    user: String,
    /// The shop the account belongs to: "gb".
    country: String,
}

pub struct Apple {
    saved: Mutex<Option<Saved>>,
    expired: AtomicBool,
    deck: Arc<Deck>,
    /// The playlist Apple keeps the favourites in, once seen: "p.…".
    favourites: Mutex<Option<String>>,
}

impl Apple {
    /// Signed in as last time, if there was one. Asks nothing of the network.
    pub fn from_disk(deck: Arc<Deck>) -> Arc<Self> {
        let me = Arc::new(Self::with(secret::load(FILE), deck.clone()));
        let who = Arc::downgrade(&me);
        deck.set_login(Box::new(move |_| {
            let user = who
                .upgrade()
                .and_then(|a| Some(a.saved.lock().unwrap().as_ref()?.user.clone()));
            Ok(json!({ "token": token::get(None)?, "user": user }))
        }));
        me
    }

    fn with(saved: Option<Saved>, deck: Arc<Deck>) -> Self {
        Apple {
            saved: Mutex::new(saved),
            expired: AtomicBool::new(false),
            deck,
            favourites: Mutex::new(None),
        }
    }

    /// Signs in on Apple's own page, in a window of its own. `Cancelled` when it's closed.
    pub fn sign_in(&self, cancelled: &dyn Fn() -> bool) -> Result<()> {
        // Before any window: without the key there's nothing to sign in to.
        token::get(None)?;
        let user = self.deck.sign_in(cancelled)?.ok_or(Error::Cancelled)?;
        let v = web::call(Method::Get, "/v1/me/storefront", None, &user)?;
        let country = v["data"][0]["id"]
            .as_str()
            .ok_or_else(|| Error::Unavailable("Apple Music needs a subscription".into()))?
            .to_string();
        let saved = Saved { user, country };
        secret::save(FILE, &saved)?;
        *self.saved.lock().unwrap() = Some(saved);
        self.expired.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn saved(&self) -> Result<Saved> {
        self.saved
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::Unavailable("not signed in to Apple Music".into()))
    }

    fn call(
        &self,
        m: Method,
        path: &str,
        body: Option<&Value>,
    ) -> std::result::Result<Value, Failed> {
        let s = self.saved()?;
        let r = web::call(m, &path.replace("{sf}", &s.country), body, &s.user);
        if matches!(r, Err(Failed::SignedOut)) {
            self.expired.store(true, Ordering::Relaxed);
        }
        r
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.call(Method::Get, path, None).map_err(Into::into)
    }

    /// The same, where nothing there is an answer too.
    fn look(&self, path: &str) -> Result<Value> {
        match self.call(Method::Get, path, None) {
            Err(Failed::NotFound) => Ok(Value::Null),
            r => r.map_err(Into::into),
        }
    }

    /// `apple:album:…` as `(path of the kind, id)`, in the library or the catalogue.
    fn path(id: &str, kind: &str) -> String {
        let raw = map::raw(id);
        match map::is_library(raw) {
            true => format!("/v1/me/library/{kind}/{}", enc(raw)),
            false => format!("/v1/catalog/{{sf}}/{kind}/{}", enc(raw)),
        }
    }

    /// The playlist of the favourites; `None` when nothing was ever made one.
    fn favourites(&self) -> Result<Option<String>> {
        let seen = self.favourites.lock().unwrap().clone();
        if seen.is_some() {
            return Ok(seen);
        }
        let mut at = Some(PLAYLISTS.to_string());
        while let Some(path) = at.take() {
            let v = self.look(&path)?;
            if let Some(id) = map::list(&v["data"]).find_map(map::favourites) {
                *self.favourites.lock().unwrap() = Some(id.to_string());
                return Ok(Some(id.to_string()));
            }
            if let Some(Continuation::Query(n)) = next(&v) {
                at = Some(n);
            }
        }
        Ok(None)
    }

    /// The songs liked among these.
    fn like(&self, id: &str) -> Option<Like> {
        let raw = map::raw(id);
        if map::is_library(raw) {
            return None;
        }
        let v = self.look(&format!("/v1/me/ratings/songs/{raw}")).ok()?;
        Some(match v["data"][0]["attributes"]["value"].as_i64() {
            Some(1) => Like::Like,
            Some(-1) => Like::Dislike,
            _ => Like::Indifferent,
        })
    }

    /// Apple's radio for a song.
    fn station(&self, raw: &str) -> Result<Vec<Track>> {
        let v = self.get(&format!("/v1/catalog/{{sf}}/songs/{raw}/station"))?;
        let station = v["data"][0]["id"]
            .as_str()
            .ok_or_else(|| Error::Unavailable("no station".into()))?;
        let path = format!(
            "/v1/me/stations/next-tracks/{}?limit=10&include%5Bsongs%5D=artists",
            enc(station)
        );
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        // A handful each time it's asked.
        for _ in 0..RADIO / 10 {
            let Ok(v) = self.call(Method::Post, &path, None) else {
                break;
            };
            let before = out.len();
            out.extend(
                map::list(&v["data"])
                    .filter_map(map::track)
                    .filter(|t| seen.insert(t.video_id.clone())),
            );
            if out.len() == before {
                break;
            }
        }
        Ok(out)
    }

    /// An artist's best and that of artists like them, one of each in turn.
    fn around(&self, artist: &str) -> Result<Vec<Track>> {
        let top = |raw: &str| -> Result<Vec<Track>> {
            let v = self.get(&format!(
                "/v1/catalog/{{sf}}/artists/{raw}/view/top-songs?limit=10&include%5Bsongs%5D=artists"
            ))?;
            Ok(map::list(&v["data"]).filter_map(map::track).collect())
        };
        let raw = map::raw(artist);
        let similar = self
            .get(&format!(
                "/v1/catalog/{{sf}}/artists/{raw}/view/similar-artists?limit=7"
            ))
            .unwrap_or_default();
        let others: Vec<&str> = map::list(&similar["data"])
            .filter_map(|a| a["id"].as_str())
            .collect();
        let lists: Vec<Vec<Track>> = std::thread::scope(|s| {
            let jobs: Vec<_> = std::iter::once(raw)
                .chain(others)
                .map(|a| s.spawn(move || top(a)))
                .collect();
            jobs.into_iter()
                .filter_map(|j| j.join().ok()?.ok())
                .collect()
        });
        Ok(in_turn(lists))
    }
}

/// The first of each list, then the second of each…, each song once.
fn in_turn(lists: Vec<Vec<Track>>) -> Vec<Track> {
    let most = lists.iter().map(Vec::len).max().unwrap_or(0);
    let mut seen = HashSet::new();
    (0..most)
        .flat_map(|i| lists.iter().filter_map(move |l| l.get(i)))
        .filter(|t| seen.insert(t.video_id.clone()))
        .cloned()
        .collect()
}

fn next(v: &Value) -> Option<Continuation> {
    // It forgets how many were asked for.
    let n = v["next"].as_str()?;
    Some(Continuation::Query(match n.contains("limit=") {
        true => n.to_string(),
        false => format!("{n}{}limit=100", if n.contains('?') { '&' } else { '?' }),
    }))
}

fn shelf(title: &str, items: Vec<Item>) -> Option<Shelf> {
    (!items.is_empty()).then(|| Shelf {
        title: title.into(),
        items,
        more: None,
    })
}

/// Songs from the favourites: liked, all of them.
fn favourite(mut songs: Vec<Track>) -> Vec<Track> {
    for t in &mut songs {
        t.like = Some(Like::Like);
    }
    songs
}

fn items(v: &Value) -> Vec<Item> {
    map::list(v).filter_map(map::item).collect()
}

fn tracks(v: &Value) -> Vec<Track> {
    map::list(v).filter_map(map::track).collect()
}

/// The library's playlists, Apple's own list of the favourites among them.
const PLAYLISTS: &str = "/v1/me/library/playlists?limit=100";

impl Provider for Apple {
    fn signed_in(&self) -> bool {
        self.saved.lock().unwrap().is_some()
    }

    fn expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }

    fn sign_out(&self) {
        *self.saved.lock().unwrap() = None;
        secret::delete(FILE);
        *self.favourites.lock().unwrap() = None;
        self.expired.store(false, Ordering::Relaxed);
        let deck = self.deck.clone();
        // The browser takes a moment to let go of its folder.
        let _ = std::thread::Builder::new()
            .name("apple-forget".into())
            .spawn(move || deck.forget());
    }

    fn account(&self) -> Result<Account> {
        // Apple only tells the name of people who made a profile.
        let v = self.look("/v1/me/social-profile").unwrap_or_default();
        let a = &v["data"][0]["attributes"];
        Ok(Account {
            name: a["name"].as_str().unwrap_or("Apple Music").to_string(),
            handle: a["handle"].as_str().map(str::to_string),
            photo: map::wide(a),
        })
    }

    fn home(&self) -> Result<Feed> {
        let (recent, made) = std::thread::scope(|s| {
            let recent = s.spawn(|| self.get("/v1/me/recent/played?limit=10"));
            let made = self.get("/v1/me/recommendations?limit=20");
            (recent.join().ok().and_then(|r| r.ok()), made)
        });
        let made = made?;
        let mut shelves: Vec<Shelf> =
            shelf("Jump back in", items(&recent.unwrap_or_default()["data"]))
                .into_iter()
                .collect();
        shelves.extend(map::list(&made["data"]).filter_map(|r| {
            let title = r["attributes"]["title"]["stringForDisplay"]
                .as_str()
                .unwrap_or("For you");
            shelf(title, items(&r["relationships"]["contents"]["data"]))
        }));
        Ok(Feed {
            title: None,
            shelves,
            continuation: None,
        })
    }

    fn explore(&self) -> Result<Feed> {
        let v = self.get(
            "/v1/catalog/{sf}/charts?types=songs,albums,playlists&limit=25&include%5Bsongs%5D=artists",
        )?;
        let r = &v["results"];
        Ok(Feed {
            title: Some("Explore".into()),
            shelves: ["songs", "albums", "playlists"]
                .iter()
                .flat_map(|k| map::list(&r[*k]))
                .filter_map(|c| shelf(c["name"].as_str().unwrap_or("Charts"), items(&c["data"])))
                .collect(),
            continuation: None,
        })
    }

    fn feed(&self, r: &BrowseRef) -> Result<Feed> {
        self.feed_more(&r.browse_id)
    }

    fn feed_more(&self, at: &str) -> Result<Feed> {
        // An empty library answers "not found".
        let v = self.look(at)?;
        Ok(Feed {
            title: None,
            shelves: shelf("", items(&v["data"])).into_iter().collect(),
            continuation: next(&v),
        })
    }

    fn search(&self, query: &str, filter: Option<SearchFilter>) -> Result<SearchResults> {
        let kinds = match filter {
            None => "songs,artists,albums,playlists",
            Some(SearchFilter::Songs) => "songs",
            Some(SearchFilter::Albums) => "albums",
            Some(SearchFilter::Artists) => "artists",
            Some(SearchFilter::Playlists) => "playlists",
            Some(SearchFilter::Videos) => return Ok(Default::default()),
        };
        let v = self.get(&format!(
            "/v1/catalog/{{sf}}/search?term={}&types={kinds}&limit=25&with=topResults\
             &include%5Bsongs%5D=artists",
            enc(query)
        ))?;
        let r = &v["results"];
        let top = [&r["top"], &r["topResults"]]
            .into_iter()
            .flat_map(|t| items(&t["data"]))
            .next();
        Ok(SearchResults {
            top: top.filter(|_| filter.is_none()),
            items: kinds
                .split(',')
                .flat_map(|k| items(&r[k]["data"]))
                .collect(),
            ..Default::default()
        })
    }

    fn suggestions(&self, partial: &str) -> Result<(Vec<String>, Vec<Item>)> {
        let v = self.get(&format!(
            "/v1/catalog/{{sf}}/search/suggestions?term={}&kinds=terms,topResults\
             &types=songs,artists,albums&limit=8",
            enc(partial)
        ))?;
        let (mut terms, mut found) = (Vec::new(), Vec::new());
        for s in map::list(&v["results"]["suggestions"]) {
            match s["kind"].as_str() {
                Some("terms") => {
                    terms.extend(s["displayTerm"].as_str().map(str::to_string));
                }
                _ => found.extend(map::item(&s["content"])),
            }
        }
        Ok((terms, found))
    }

    fn album(&self, id: &str) -> Result<AlbumPage> {
        let more = if map::is_library(map::raw(id)) {
            "include=tracks,artists&include%5Blibrary-songs%5D=catalog&include%5Bsongs%5D=artists"
        } else {
            "include=artists,tracks&include%5Bsongs%5D=artists&relate=library"
        };
        let v = self.get(&format!("{}?{more}", Self::path(id, "albums")))?;
        let v = &v["data"][0];
        let card = map::album(v).ok_or_else(|| Error::Unavailable("no such album".into()))?;
        let list = &v["relationships"]["tracks"];
        let mut songs = tracks(&list["data"]);
        let mut at = next(list);
        while let Some(Continuation::Query(n)) = at.take() {
            let v = self.get(&n)?;
            songs.extend(tracks(&v["data"]));
            at = next(&v);
        }
        for t in &mut songs {
            t.album = Some(Named {
                name: card.title.clone(),
                id: Some(card.id.clone()),
            });
        }
        let minutes = songs.iter().filter_map(|t| t.duration_ms).sum::<u64>() / 60_000;
        Ok(AlbumPage {
            summary: format!("{} • {minutes} minutes", map::songs(songs.len())),
            playlist_id: Some(card.id.clone()),
            saved: Some(
                map::is_library(map::raw(id)) || map::related(v, "library").next().is_some(),
            ),
            id: card.id,
            title: card.title,
            kind: card.kind,
            year: card.year,
            artists: card.artists,
            thumbs: card.thumbs,
            explicit: card.explicit,
            description: map::description(&v["attributes"]),
            tracks: songs,
            shelves: Vec::new(),
        })
    }

    fn artist(&self, id: &str) -> Result<ArtistPage> {
        let raw = map::raw(id);
        if map::is_library(raw) {
            // Only in the library (their own files, say): their albums there.
            let v = self.get(&format!(
                "/v1/me/library/artists/{}?include=albums",
                enc(raw)
            ))?;
            let v = &v["data"][0];
            return Ok(ArtistPage {
                id: id.to_string(),
                name: v["attributes"]["name"].as_str().unwrap_or("").to_string(),
                shelves: shelf("Albums", items(&v["relationships"]["albums"]["data"]))
                    .into_iter()
                    .collect(),
                ..Default::default()
            });
        }
        let v = self.get(&format!(
            "/v1/catalog/{{sf}}/artists/{}?views=top-songs,full-albums,singles,\
             featured-playlists,similar-artists&extend=artistBio,editorialArtwork\
             &include%5Bsongs%5D=artists",
            enc(raw)
        ))?;
        let v = &v["data"][0];
        let a = &v["attributes"];
        let (radio, shuffle) = music_core::service::artist_watch(id);
        Ok(ArtistPage {
            id: id.to_string(),
            name: a["name"]
                .as_str()
                .ok_or_else(|| Error::Unavailable("no such artist".into()))?
                .to_string(),
            description: map::description(a),
            thumbs: map::wide(a),
            radio,
            shuffle,
            shelves: [
                ("Top songs", "top-songs"),
                ("Albums", "full-albums"),
                ("Singles & EPs", "singles"),
                ("Featured on", "featured-playlists"),
                ("Fans might also like", "similar-artists"),
            ]
            .iter()
            .filter_map(|(title, view)| shelf(title, items(&v["views"][*view]["data"])))
            .collect(),
            ..Default::default()
        })
    }

    fn playlist(&self, id: &str) -> Result<PlaylistPage> {
        if id == LIKED {
            let page = PlaylistPage {
                id: LIKED.into(),
                title: "Favourite Songs".into(),
                ..Default::default()
            };
            let Some(own) = self.favourites()? else {
                return Ok(PlaylistPage {
                    summary: map::songs(0),
                    ..page
                });
            };
            let v = self.look(&format!(
                "/v1/me/library/playlists/{}/tracks?limit=100&include=catalog\
                 &include%5Bsongs%5D=artists",
                enc(&own)
            ))?;
            return Ok(PlaylistPage {
                summary: map::songs(v["meta"]["total"].as_u64().unwrap_or(0) as usize),
                tracks: favourite(tracks(&v["data"])),
                continuation: next(&v),
                ..page
            });
        }
        let (path, own) = (Self::path(id, "playlists"), map::is_library(map::raw(id)));
        let (about, songs) = std::thread::scope(|s| {
            let songs = s.spawn(|| {
                // An empty playlist answers "not found".
                self.look(&format!(
                    "{path}/tracks?limit=100&include%5Bsongs%5D=artists{}",
                    // A library's songs name their artists; the catalogue's link them.
                    if own { "&include=catalog" } else { "" }
                ))
            });
            let about = self.get(&format!(
                "{path}{}",
                if own { "" } else { "?relate=library" }
            ));
            (
                about,
                songs
                    .join()
                    .unwrap_or_else(|_| Err(Error::Net("Apple Music".into()))),
            )
        });
        let (about, songs) = (about?, songs?);
        let v = &about["data"][0];
        let card = map::playlist(v).ok_or_else(|| Error::Unavailable("no such playlist".into()))?;
        let a = &v["attributes"];
        let list = tracks(&songs["data"]);
        let thumbs = match card.thumbs.is_empty() {
            true => list.first().map(|t| t.thumbs.clone()).unwrap_or_default(),
            false => card.thumbs,
        };
        Ok(PlaylistPage {
            id: card.id,
            title: card.title,
            author: a["curatorName"].as_str().map(|n| Named {
                name: n.to_string(),
                id: None,
            }),
            subtitle: "Playlist".into(),
            summary: songs["meta"]["total"]
                .as_u64()
                .map(|n| map::songs(n as usize))
                .unwrap_or_default(),
            description: map::description(a),
            thumbs,
            tracks: list,
            continuation: next(&songs),
            // Apple lets apps add songs to these, and nothing else.
            owned: false,
            saved: Some(own || map::related(v, "library").next().is_some()),
            suggestions: None,
        })
    }

    fn playlist_more(&self, at: &str) -> Result<(Vec<Track>, Option<Continuation>)> {
        let v = self.get(at)?;
        let songs = tracks(&v["data"]);
        let own = self.favourites.lock().unwrap().clone();
        let songs = match own.is_some_and(|id| at.contains(&format!("/{id}/"))) {
            true => favourite(songs),
            false => songs,
        };
        Ok((songs, next(&v)))
    }

    fn track(&self, id: &str) -> Result<Track> {
        std::thread::scope(|s| {
            let like = s.spawn(|| self.like(id));
            let v = self.get(&format!(
                "{}?include=artists,albums",
                Self::path(id, "songs")
            ))?;
            let mut t = map::track(&v["data"][0])
                .ok_or_else(|| Error::Unavailable("no such song".into()))?;
            t.video_id = id.to_string();
            t.like = like.join().unwrap_or(None);
            Ok(t)
        })
    }

    fn about(&self, song: &str) -> Result<(Option<String>, Credits)> {
        let v = self.get(&Self::path(song, "songs"))?;
        Ok(map::about(&v["data"][0]["attributes"]))
    }

    fn lyrics(&self, song: &str) -> Result<Option<Lyrics>> {
        let raw = map::raw(song);
        if map::is_library(raw) {
            return Ok(None);
        }
        // Word by word where Apple has it, else line by line.
        for kind in ["syllable-lyrics", "lyrics"] {
            let v = self.look(&format!("/v1/catalog/{{sf}}/songs/{raw}/{kind}"))?;
            if let Some(ttml) = v["data"][0]["attributes"]["ttml"].as_str() {
                let mut l = lyrics::parse_ttml(ttml);
                if !l.lines.is_empty() {
                    l.source = "Apple Music".into();
                    return Ok(Some(l));
                }
            }
        }
        Ok(None)
    }

    fn radio(&self, seed: &str) -> Result<Vec<Track>> {
        if seed.starts_with("apple:artist:") {
            return self.around(seed);
        }
        let raw = map::raw(seed);
        if !map::is_library(raw) {
            match self.station(raw) {
                Ok(v) if !v.is_empty() => return Ok(v),
                Ok(_) => {}
                Err(e) => log::info!("{seed}: no station ({e})"),
            }
        }
        let t = self.track(seed)?;
        match t.artists.iter().find_map(|a| a.id.as_deref()) {
            Some(a) => self.around(a),
            None => Ok(Vec::new()),
        }
    }

    fn library_playlists(&self) -> Result<Feed> {
        self.feed_more(PLAYLISTS)
    }

    fn library_albums(&self) -> Result<Feed> {
        self.feed_more("/v1/me/library/albums?limit=100&sort=-dateAdded")
    }

    fn library_artists(&self) -> Result<Feed> {
        self.feed_more("/v1/me/library/artists?limit=100&include=catalog")
    }

    fn history(&self) -> Result<Feed> {
        self.feed_more("/v1/me/recent/played/tracks?limit=30&include%5Bsongs%5D=artists")
    }

    fn rate(&self, id: &str, like: Like) -> Result<()> {
        let raw = map::raw(id);
        let kind = if map::is_library(raw) {
            "library-songs"
        } else {
            "songs"
        };
        let path = format!("/v1/me/ratings/{kind}/{raw}");
        let value = match like {
            Like::Like => 1,
            Like::Dislike => -1,
            Like::Indifferent => {
                return match self.call(Method::Delete, &path, None) {
                    Ok(_) | Err(Failed::NotFound) => Ok(()),
                    Err(e) => Err(e.into()),
                };
            }
        };
        let body = json!({ "type": "rating", "attributes": { "value": value } });
        self.call(Method::Put, &path, Some(&body))?;
        // As in Apple's own app: a favourite is in the library too.
        if like == Like::Like && !map::is_library(raw) {
            self.call(
                Method::Post,
                &format!("/v1/me/library?ids%5Bsongs%5D={raw}"),
                None,
            )?;
        }
        Ok(())
    }

    fn save(&self, id: &str, save: bool) -> Result<()> {
        let raw = map::raw(id);
        let kind = if id.starts_with("apple:album:") {
            "albums"
        } else {
            "playlists"
        };
        if save {
            self.call(
                Method::Post,
                &format!("/v1/me/library?ids%5B{kind}%5D={raw}"),
                None,
            )?;
            return Ok(());
        }
        // Taken out by the id it has in the library.
        let own = if map::is_library(raw) {
            raw.to_string()
        } else {
            let v = self.look(&format!("/v1/catalog/{{sf}}/{kind}/{raw}/library"))?;
            match v["data"][0]["id"].as_str() {
                Some(i) => i.to_string(),
                None => return Ok(()),
            }
        };
        self.call(
            Method::Delete,
            &format!("/v1/me/library/{kind}/{own}"),
            None,
        )?;
        Ok(())
    }

    fn create_playlist(&self, title: &str, description: &str, songs: &[String]) -> Result<String> {
        let mut body = json!({ "attributes": { "name": title, "description": description } });
        if !songs.is_empty() {
            body["relationships"] = json!({ "tracks": refs(songs) });
        }
        let v = self.call(Method::Post, "/v1/me/library/playlists", Some(&body))?;
        v["data"][0]["id"]
            .as_str()
            .map(|i| map::id("playlist", i))
            .ok_or_else(|| Error::Net("Apple Music's reply named no playlist".into()))
    }

    fn add_to_playlist(&self, id: &str, songs: &[String]) -> Result<()> {
        let path = format!("/v1/me/library/playlists/{}/tracks", enc(map::raw(id)));
        for some in songs.chunks(100) {
            self.call(Method::Post, &path, Some(&refs(some)))?;
        }
        Ok(())
    }
}

/// Songs as Apple wants them named in a playlist.
fn refs(songs: &[String]) -> Value {
    let data: Vec<Value> = songs
        .iter()
        .map(|s| {
            let raw = map::raw(s);
            let kind = if map::is_library(raw) {
                "library-songs"
            } else {
                "songs"
            };
            json!({ "id": raw, "type": kind })
        })
        .collect();
    json!({ "data": data })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_and_catalogue_have_their_own_addresses() {
        assert_eq!(
            Apple::path("apple:album:l.x", "albums"),
            "/v1/me/library/albums/l.x"
        );
        assert_eq!(
            Apple::path("apple:playlist:pl.y", "playlists"),
            "/v1/catalog/{sf}/playlists/pl.y"
        );
    }

    #[test]
    fn the_next_page_is_a_whole_one() {
        let n = |s: &str| match next(&json!({ "next": s })) {
            Some(Continuation::Query(s)) => s,
            _ => String::new(),
        };
        assert_eq!(n("/v1/x?offset=100"), "/v1/x?offset=100&limit=100");
        assert_eq!(n("/v1/x"), "/v1/x?limit=100");
        assert_eq!(n("/v1/x?limit=5&offset=1"), "/v1/x?limit=5&offset=1");
        assert!(next(&json!({})).is_none());
    }

    #[test]
    fn a_radio_takes_turns() {
        let t = |s: &str| Track {
            video_id: s.into(),
            ..Default::default()
        };
        let v = in_turn(vec![
            vec![t("a"), t("b"), t("c")],
            vec![t("x"), t("a")],
            vec![],
        ]);
        let ids: Vec<&str> = v.iter().map(|t| t.video_id.as_str()).collect();
        assert_eq!(ids, ["a", "x", "b", "c"]);
    }

    #[test]
    fn songs_are_named_by_where_they_are() {
        let v = refs(&["apple:song:12".into(), "apple:song:i.x".into()]);
        assert_eq!(v["data"][0], json!({"id": "12", "type": "songs"}));
        assert_eq!(v["data"][1], json!({"id": "i.x", "type": "library-songs"}));
    }
}
