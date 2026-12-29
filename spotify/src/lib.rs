//! Spotify: the library and search over its Web API, the pages that one lacks over the protocol
//! its own apps speak, and the songs in its web player, in a browser no one sees ([`Deck`]).
//!
//! Songs could be had over that protocol too ([`Songs`]), until Spotify stopped handing out
//! their keys, account by account (December 2026: "audio key error").
//!
//! Needs Spotify Premium, and a personal Client ID (Spotify gives its Web API to apps people
//! register for themselves).

mod auth;
mod map;
mod session;
mod vorbis;
mod web;

pub use auth::{REDIRECT, is_client_id};

use deck::{Deck, Kind};
use librespot_core::Session;
use librespot_core::authentication::Credentials;
use music_core::audio::source::Source;
use music_core::audio::stream::Cancel;
use music_core::lyrics::Lyrics;
use music_core::service::{LIKED, Provider, Songs};
use music_core::yt::model::*;
use music_core::{Error, Result, secret};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use web::Method;

/// The sign-in, encrypted, in the settings folder.
const FILE: &str = "spotify.dat";
/// Songs per page of a playlist.
const PAGE: usize = 50;
/// Most songs added, and most uris saved, in one request.
const ADD: usize = 100;

/// Spotify's web player.
pub static PLAYER: Kind = Kind {
    name: "Spotify",
    page: include_str!("page.html"),
    // No such site, by definition: it only has to be a secure page of its own.
    address: "https://ember.invalid/",
    profile: "spotify",
    failure,
    // The sound is in a frame of Spotify's.
    outside: true,
};

fn failure(why: &str) -> Error {
    let up = why.to_ascii_uppercase();
    let has = |w: &[&str]| w.iter().any(|w| up.contains(w));
    if has(&["PREMIUM"]) {
        Error::Refused(session::PREMIUM.into())
    } else if has(&["AUTHENTICATION"]) {
        Error::Refused("Sign in to Spotify again to play songs".into())
    } else if has(&["INITIALIZATION"]) {
        Error::Refused("Spotify's player doesn't work on this PC".into())
    } else if has(&["BUSY"]) {
        Error::Refused("Spotify wants a break. Try again in a while".into())
    } else if has(&["NETWORK", "TIMEOUT", "FETCH", "HTTP 5"]) {
        Error::Net(format!("Spotify: {why}"))
    } else {
        Error::Unavailable(format!("Spotify: {why}"))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    /// `library` may play in the web player (sign-ins from before that may not).
    #[serde(default)]
    web: bool,
    client_id: String,
    /// This PC, to Spotify: the sign-in below only works with it.
    device: String,
    library: auth::Tokens,
    play: Credentials,
}

/// Where Client IDs are made.
pub const DASHBOARD: &str = "https://developer.spotify.com/dashboard";

pub struct Spotify {
    saved: Mutex<Option<Saved>>,
    /// One refresh at a time: Spotify may retire the token it was given.
    refreshing: Mutex<()>,
    expired: AtomicBool,
    session: Mutex<Option<Session>>,
    keys: Mutex<HashMap<String, session::Found>>,
    deck: Arc<Deck>,
}

impl Spotify {
    /// Signed in as last time, if there was one. Asks nothing of the network.
    pub fn from_disk(deck: Arc<Deck>) -> Arc<Self> {
        let me = Arc::new(Self::with(secret::load(FILE), deck.clone()));
        let who = Arc::downgrade(&me);
        deck.set_login(Box::new(move |stale| match who.upgrade() {
            Some(s) => Ok(json!({ "token": s.token(stale)? })),
            None => Err(Error::Cancelled),
        }));
        me
    }

    fn with(saved: Option<Saved>, deck: Arc<Deck>) -> Self {
        // One that can't play is of no use: signing in again it is.
        let old = saved.as_ref().is_some_and(|s| !s.web);
        Spotify {
            saved: Mutex::new(saved),
            deck,
            refreshing: Mutex::new(()),
            expired: AtomicBool::new(old),
            session: Mutex::new(None),
            keys: Mutex::new(HashMap::new()),
        }
    }

    /// Signed in before songs played in the web player, which needs a permission of its own.
    pub fn outdated(&self) -> bool {
        self.saved.lock().unwrap().as_ref().is_some_and(|s| !s.web)
    }

    /// Signs in through the browser (`open` shows it an address). Takes as long as the person
    /// does; `Cancelled` when they or `cancel` gave up.
    pub fn sign_in(&self, client_id: &str, open: &dyn Fn(&str), cancel: &Cancel) -> Result<()> {
        auth::sign_in(client_id, open, cancel, |library, play| {
            let mut id = [0u8; 20];
            getrandom::fill(&mut id).map_err(|e| Error::Unavailable(e.to_string()))?;
            let device: String = id.iter().map(|b| format!("{b:02x}")).collect();
            let (session, play) =
                session::connect(&device, Credentials::with_access_token(play.access))?;
            let saved = Saved {
                web: true,
                client_id: client_id.to_string(),
                device,
                library,
                play,
            };
            // Someone the app's owner hasn't let in finds out now, not on an empty Home.
            web::Call::new(Method::Get, "/me").send(&saved.library.access)?;
            secret::save(FILE, &saved)?;
            *self.saved.lock().unwrap() = Some(saved);
            *self.session.lock().unwrap() = Some(session);
            self.expired.store(false, Ordering::Relaxed);
            Ok(())
        })
    }

    /// The connection songs come over: the open one, or a new one when it dropped.
    fn session(&self) -> Result<Session> {
        let mut s = self.session.lock().unwrap();
        if let Some(s) = s.as_ref().filter(|s| !s.is_invalid()) {
            return Ok(s.clone());
        }
        let saved = self.saved()?;
        let (new, _) = session::connect(&saved.device, saved.play)?;
        *s = Some(new.clone());
        Ok(new)
    }

    fn saved(&self) -> Result<Saved> {
        self.saved
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| Error::Unavailable("not signed in to Spotify".into()))
    }

    /// A token for the Web API, refreshed when it's about to run out (or `stale`: was refused).
    fn token(&self, stale: Option<&str>) -> Result<String> {
        let good = |s: &Saved| s.library.fresh() && stale != Some(s.library.access.as_str());
        let s = self.saved()?;
        if good(&s) {
            return Ok(s.library.access);
        }
        let _one = self.refreshing.lock().unwrap();
        let mut s = self.saved()?;
        if good(&s) {
            return Ok(s.library.access);
        }
        match auth::refresh(&s.client_id, &s.library) {
            auth::Refreshed::Ok(t) => {
                s.library = t;
                let access = s.library.access.clone();
                if let Err(e) = secret::save(FILE, &s) {
                    log::warn!("spotify sign-in not saved: {e}");
                }
                let mut saved = self.saved.lock().unwrap();
                // Signed out meanwhile: stays signed out.
                if saved.is_some() {
                    *saved = Some(s);
                } else {
                    secret::delete(FILE);
                }
                Ok(access)
            }
            auth::Refreshed::Gone => {
                self.expired.store(true, Ordering::Relaxed);
                Err(Error::Unavailable("Spotify signed you out".into()))
            }
            auth::Refreshed::Failed(e) => Err(e),
        }
    }

    fn call(&self, c: web::Call) -> Result<Value> {
        let token = self.token(None)?;
        match c.send(&token) {
            Err(web::Failed::Stale) => c.send(&self.token(Some(&token))?).map_err(Into::into),
            r => r.map_err(Into::into),
        }
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.call(web::Call::new(Method::Get, path))
    }

    /// Saves to the library, or takes out: songs, albums, playlists, artists, by uri.
    fn library(&self, uris: &[String], save: bool) -> Result<()> {
        let m = if save { Method::Put } else { Method::Delete };
        for some in uris.chunks(40) {
            let path = format!("/me/library?uris={}", auth::enc(&some.join(",")));
            self.call(web::Call::new(m, &path))?;
        }
        Ok(())
    }

    /// Whether it's in the library; `None` when Spotify wouldn't say.
    fn has(&self, uri: &str) -> Option<bool> {
        let path = format!("/me/library/contains?uris={}", auth::enc(uri));
        self.get(&path).ok()?[0].as_bool()
    }

    /// The uris of a playlist's songs, in order.
    fn uris(&self, id: &str) -> Result<Vec<String>> {
        let mut next = Some(format!("/playlists/{}/items?limit={PAGE}", bare(id)));
        let mut out = Vec::new();
        while let Some(at) = next.take() {
            let v = self.get(&at)?;
            // Something gone still takes a place.
            out.extend(rows(&v).map(|r| entry(r)["uri"].as_str().unwrap_or("").to_string()));
            next = v["next"].as_str().map(str::to_string);
        }
        Ok(out)
    }
}

/// The id alone, as paths want it.
fn bare(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or(uri)
}

fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v["items"].as_array().into_iter().flatten()
}

/// What a row of a playlist, the liked songs or the history holds.
fn entry(row: &Value) -> &Value {
    // The thing itself (a song has an album of its own).
    if row["uri"].is_string() {
        return row;
    }
    ["item", "track", "album"]
        .iter()
        .map(|k| &row[*k])
        .find(|v| v.is_object())
        .unwrap_or(row)
}

fn next(v: &Value) -> Option<Continuation> {
    v["next"]
        .as_str()
        .map(|n| Continuation::Query(n.to_string()))
}

/// Songs of a page of a playlist. Each remembers its place, which is how it's found again to
/// move or remove it: `<place>@<uri>`.
fn list(v: &Value, like: Option<Like>) -> Vec<Track> {
    let from = v["offset"].as_u64().unwrap_or(0);
    rows(v)
        .zip(from..)
        .filter_map(|(r, place)| {
            let mut t = map::json_track(entry(r), None)?;
            t.set_video_id = Some(format!("{place}@{}", t.video_id));
            t.like = like;
            Some(t)
        })
        .collect()
}

/// Where a song that was at a place is now: the nearest one like it.
fn place(uris: &[String], at: &str) -> Option<usize> {
    let (was, uri) = at.split_once('@')?;
    let was: usize = was.parse().ok()?;
    (0..uris.len())
        .filter(|&i| uris[i] == uri)
        .min_by_key(|&i| i.abs_diff(was))
}

fn shelf(title: &str, items: Vec<Item>) -> Option<Shelf> {
    (!items.is_empty()).then(|| Shelf {
        title: title.into(),
        items,
        more: None,
    })
}

/// One unnamed shelf of a library page.
fn feed(items: Vec<Item>, v: &Value) -> Feed {
    Feed {
        shelves: shelf("", items).into_iter().collect(),
        continuation: next(v),
        ..Default::default()
    }
}

/// Home's radio shelves, one per artist, made as the page is scrolled: `mix:<uri>|<name>…`
const MIX: &str = "mix:";
/// The rest of a playlist only the session can read: `list:<from>:<uri>`
const LIST: &str = "list:";

impl Provider for Spotify {
    fn signed_in(&self) -> bool {
        self.saved.lock().unwrap().is_some()
    }

    fn expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }

    fn sign_out(&self) {
        *self.saved.lock().unwrap() = None;
        secret::delete(FILE);
        if let Some(s) = self.session.lock().unwrap().take() {
            s.shutdown();
        }
        self.keys.lock().unwrap().clear();
        self.expired.store(false, Ordering::Relaxed);
        let deck = self.deck.clone();
        // The browser takes a moment to let go of its folder.
        let _ = std::thread::Builder::new()
            .name("spotify-forget".into())
            .spawn(move || deck.forget());
    }

    fn account(&self) -> Result<Account> {
        let v = self.get("/me")?;
        Ok(Account {
            name: v["display_name"]
                .as_str()
                .or(v["id"].as_str())
                .unwrap_or("Spotify")
                .to_string(),
            handle: None,
            photo: map::thumbs(&v["images"]),
        })
    }

    fn home(&self) -> Result<Feed> {
        let (recent, songs, artists, lists, albums) = std::thread::scope(|s| {
            let get = |p: &'static str| s.spawn(move || self.get(p));
            let all = [
                get("/me/player/recently-played?limit=50"),
                get("/me/top/tracks?time_range=short_term&limit=20"),
                get("/me/top/artists?time_range=medium_term&limit=20"),
                get("/me/playlists?limit=20"),
                get("/me/albums?limit=20"),
            ];
            let [a, b, c, d, e] = all.map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Net("Spotify".into())))
            });
            (a, b, c, d, e)
        });
        // Any one may be missing; all of them missing is a problem worth telling.
        let recent = match recent {
            Err(e) if songs.is_err() && lists.is_err() && albums.is_err() => return Err(e),
            r => r.unwrap_or_default(),
        };
        let of = |v: &Value, f: &dyn Fn(&Value) -> Option<Item>| -> Vec<Item> {
            rows(v).filter_map(|r| f(entry(r))).collect()
        };
        let mut back = of(&recent, &|t| map::json_album(&t["album"]).map(Item::Album));
        let mut seen = HashSet::new();
        back.retain(|i| matches!(i, Item::Album(a) if seen.insert(a.id.clone())));
        let artists = of(&artists.unwrap_or_default(), &|a| {
            map::json_artist(a).map(Item::Artist)
        });
        let mixes: Vec<String> = artists
            .iter()
            .filter_map(|i| match i {
                Item::Artist(a) => Some(format!("{}|{}", a.id, a.name.replace(['|', '\n'], " "))),
                _ => None,
            })
            .take(8)
            .collect();
        Ok(Feed {
            title: None,
            shelves: [
                shelf("Jump back in", back),
                shelf(
                    "Your top songs",
                    of(&songs.unwrap_or_default(), &|t| {
                        map::json_track(t, None).map(Item::Track)
                    }),
                ),
                shelf(
                    "Your playlists",
                    of(&lists.unwrap_or_default(), &|p| {
                        map::json_playlist(p).map(Item::Playlist)
                    }),
                ),
                shelf("Your top artists", artists),
                shelf(
                    "Saved albums",
                    of(&albums.unwrap_or_default(), &|a| {
                        map::json_album(a).map(Item::Album)
                    }),
                ),
            ]
            .into_iter()
            .flatten()
            .collect(),
            continuation: (!mixes.is_empty())
                .then(|| Continuation::Query(format!("{MIX}{}", mixes.join("\n")))),
        })
    }

    fn feed(&self, r: &BrowseRef) -> Result<Feed> {
        self.feed_more(&r.browse_id)
    }

    fn feed_more(&self, next: &str) -> Result<Feed> {
        if let Some(mixes) = next.strip_prefix(MIX) {
            let (one, rest) = mixes.split_once('\n').unwrap_or((mixes, ""));
            let (id, name) = one.split_once('|').unwrap_or((one, ""));
            let songs = session::radio(&self.session()?, id).unwrap_or_default();
            return Ok(Feed {
                title: None,
                shelves: shelf(
                    &format!("Because you like {name}"),
                    songs.into_iter().take(20).map(Item::Track).collect(),
                )
                .into_iter()
                .collect(),
                continuation: (!rest.is_empty())
                    .then(|| Continuation::Query(format!("{MIX}{rest}"))),
            });
        }
        let v = self.get(next)?;
        // Followed artists come inside an object of their own.
        let v = if v["artists"].is_object() {
            &v["artists"]
        } else {
            &v
        };
        Ok(feed(
            rows(v).filter_map(|r| map::json_item(entry(r))).collect(),
            v,
        ))
    }

    fn search(&self, query: &str, filter: Option<SearchFilter>) -> Result<SearchResults> {
        let kinds = match filter {
            None => "track,artist,album,playlist",
            Some(SearchFilter::Songs) => "track",
            Some(SearchFilter::Albums) => "album",
            Some(SearchFilter::Artists) => "artist",
            Some(SearchFilter::Playlists) => "playlist",
            Some(SearchFilter::Videos) => return Ok(Default::default()),
        };
        let q: String = query.chars().take(250).collect();
        let path = format!("/search?q={}&type={kinds}&limit=10", auth::enc(&q));
        // Ten at a time is Spotify's most; one kind alone gets a second page.
        let pages = if filter.is_some() {
            std::thread::scope(|s| {
                let more = s.spawn(|| self.get(&format!("{path}&offset=10")));
                let first = self.get(&path)?;
                Ok::<_, Error>(vec![
                    first,
                    more.join().ok().and_then(|r| r.ok()).unwrap_or_default(),
                ])
            })?
        } else {
            vec![self.get(&format!("{path}&best_match=true"))?]
        };
        let items =
            |v: &Value, k: &str| -> Vec<Item> { rows(&v[k]).filter_map(map::json_item).collect() };
        Ok(SearchResults {
            top: rows(&pages[0]["best_match"]).find_map(map::json_item),
            items: pages
                .iter()
                .flat_map(|v| {
                    ["tracks", "artists", "albums", "playlists"]
                        .into_iter()
                        .flat_map(|k| items(v, k))
                })
                .collect(),
            ..Default::default()
        })
    }

    fn album(&self, id: &str) -> Result<AlbumPage> {
        let (v, saved) = std::thread::scope(|s| {
            let saved = s.spawn(|| self.has(id));
            let v = self.get(&format!("/albums/{}", bare(id)));
            (v, saved.join().unwrap_or(None))
        });
        let v = v?;
        let card = map::json_album(&v).ok_or_else(|| Error::Unavailable("no such album".into()))?;
        let name = Named {
            name: card.title.clone(),
            id: Some(card.id.clone()),
        };
        let mut tracks = Vec::new();
        let mut page = v["tracks"].clone();
        loop {
            tracks.extend(
                rows(&page).filter_map(|t| map::json_track(t, Some((&name, &card.thumbs)))),
            );
            let Some(more) = page["next"].as_str() else {
                break;
            };
            page = self.get(more)?;
        }
        let mut p = map::json_album_page(&v, tracks)
            .ok_or_else(|| Error::Unavailable("no such album".into()))?;
        p.saved = saved;
        Ok(p)
    }

    fn artist(&self, id: &str) -> Result<ArtistPage> {
        let session = self.session()?;
        std::thread::scope(|s| {
            let followed = s.spawn(|| self.has(id));
            let mut p = session::artist(&session, id)?;
            p.subscribed = followed.join().unwrap_or(None);
            Ok(p)
        })
    }

    fn playlist(&self, id: &str) -> Result<PlaylistPage> {
        if id == LIKED {
            let v = self.get(&format!("/me/tracks?limit={PAGE}"))?;
            return Ok(PlaylistPage {
                id: LIKED.into(),
                title: "Liked songs".into(),
                summary: map::songs(v["total"].as_u64().unwrap_or(0)),
                tracks: list(&v, Some(Like::Like)),
                continuation: next(&v),
                ..Default::default()
            });
        }
        let (about, items, me) = std::thread::scope(|s| {
            let about = s.spawn(|| self.get(&format!("/playlists/{}", bare(id))));
            let me = s.spawn(|| self.get("/me"));
            let items = self.get(&format!("/playlists/{}/items?limit={PAGE}", bare(id)));
            let gone = || Err(Error::Net("Spotify".into()));
            (
                about.join().unwrap_or_else(|_| gone()),
                items,
                me.join().unwrap_or_else(|_| gone()),
            )
        });
        let items = match items {
            Ok(v) => v,
            // One of Spotify's own.
            Err(Error::Unavailable(_)) => return self.own_playlist(id),
            Err(e) => return Err(e),
        };
        let about = about?;
        let card =
            map::json_playlist(&about).ok_or_else(|| Error::Unavailable("no such list".into()))?;
        let owned = me.is_ok_and(|m| m["id"].is_string() && m["id"] == about["owner"]["id"]);
        Ok(PlaylistPage {
            id: card.id,
            title: card.title,
            author: about["owner"]["display_name"].as_str().map(|n| Named {
                name: n.to_string(),
                id: None,
            }),
            subtitle: "Playlist".into(),
            summary: map::songs(items["total"].as_u64().unwrap_or(0)),
            description: about["description"]
                .as_str()
                .map(map::plain)
                .filter(|d| !d.is_empty()),
            thumbs: card.thumbs,
            tracks: list(&items, None),
            continuation: next(&items),
            owned,
            saved: if owned { None } else { self.has(id) },
            suggestions: None,
        })
    }

    fn playlist_more(&self, at: &str) -> Result<(Vec<Track>, Option<Continuation>)> {
        if let Some((from, id)) = at.strip_prefix(LIST).and_then(|r| r.split_once(':')) {
            let from: usize = from.parse().unwrap_or(0);
            let (_, tracks, more) = session::playlist(&self.session()?, id, from, ADD)?;
            let next = more.then(|| Continuation::Query(format!("{LIST}{}:{id}", from + ADD)));
            return Ok((tracks, next));
        }
        let v = self.get(at)?;
        let like = at.contains("/me/tracks").then_some(Like::Like);
        Ok((list(&v, like), next(&v)))
    }

    fn track(&self, id: &str) -> Result<Track> {
        std::thread::scope(|s| {
            let liked = s.spawn(|| self.has(id));
            let v = self.get(&format!("/tracks/{}", bare(id)))?;
            let mut t = map::json_track(&v, None)
                .ok_or_else(|| Error::Unavailable("no such song".into()))?;
            // A song moved to another release answers under its new id.
            t.video_id = id.to_string();
            t.like = liked.join().unwrap_or(None).map(|l| match l {
                true => Like::Like,
                false => Like::Indifferent,
            });
            Ok(t)
        })
    }

    fn about(&self, song: &str) -> Result<(Option<String>, Credits)> {
        let v = self.get(&format!("/tracks/{}", bare(song)))?;
        // Spotify keeps who wrote it to itself.
        let date = v["album"]["release_date"].as_str().map(str::to_string);
        Ok((date, Credits::default()))
    }

    fn lyrics(&self, song: &str) -> Result<Option<Lyrics>> {
        session::lyrics(&self.session()?, song)
    }

    fn radio(&self, seed: &str) -> Result<Vec<Track>> {
        session::radio(&self.session()?, seed)
    }

    fn library_playlists(&self) -> Result<Feed> {
        self.feed_more("/me/playlists?limit=50")
    }

    fn library_albums(&self) -> Result<Feed> {
        self.feed_more("/me/albums?limit=50")
    }

    fn library_artists(&self) -> Result<Feed> {
        self.feed_more("/me/following?type=artist&limit=50")
    }

    fn history(&self) -> Result<Feed> {
        self.feed_more("/me/player/recently-played?limit=50")
    }

    fn rate(&self, id: &str, like: Like) -> Result<()> {
        self.library(&[id.to_string()], like == Like::Like)
    }

    fn save(&self, id: &str, save: bool) -> Result<()> {
        self.library(&[id.to_string()], save)
    }

    fn follow(&self, artist: &str, follow: bool) -> Result<()> {
        self.library(&[artist.to_string()], follow)
    }

    fn create_playlist(&self, title: &str, description: &str, songs: &[String]) -> Result<String> {
        let mut body = json!({ "name": title, "public": false });
        if !description.is_empty() {
            body["description"] = json!(description);
        }
        let v = self.call(web::Call::new(Method::Post, "/me/playlists").body(body))?;
        let id = v["uri"]
            .as_str()
            .ok_or_else(|| Error::Net("Spotify's reply named no playlist".into()))?;
        self.add_to_playlist(id, songs)?;
        Ok(id.to_string())
    }

    fn add_to_playlist(&self, id: &str, songs: &[String]) -> Result<()> {
        let path = format!("/playlists/{}/items", bare(id));
        for some in songs.chunks(ADD) {
            self.call(web::Call::new(Method::Post, &path).body(json!({ "uris": some })))?;
        }
        Ok(())
    }

    /// Spotify has no deleting: leaving the library is what its own app does too (and it can
    /// be brought back from the account page).
    fn delete_playlist(&self, id: &str) -> Result<()> {
        self.library(&[id.to_string()], false)
    }

    fn rename_playlist(&self, id: &str, title: &str) -> Result<()> {
        let path = format!("/playlists/{}", bare(id));
        self.call(web::Call::new(Method::Put, &path).body(json!({ "name": title })))
            .map(|_| ())
    }

    fn remove_from_playlist(&self, id: &str, tracks: &[Track]) -> Result<()> {
        let uris = self.uris(id)?;
        let gone: Vec<usize> = tracks
            .iter()
            .filter_map(|t| place(&uris, t.set_video_id.as_deref()?))
            .collect();
        let (remove, back) = removal(&uris, &gone);
        let path = format!("/playlists/{}/items", bare(id));
        for some in remove.chunks(ADD) {
            let items: Vec<Value> = some.iter().map(|u| json!({ "uri": u })).collect();
            self.call(web::Call::new(Method::Delete, &path).body(json!({ "items": items })))?;
        }
        for (uri, at) in back {
            let body = json!({ "uris": [uri], "position": at });
            self.call(web::Call::new(Method::Post, &path).body(body))?;
        }
        Ok(())
    }

    fn move_in_playlist(&self, id: &str, song: &str, before: Option<&str>) -> Result<()> {
        let uris = self.uris(id)?;
        let lost = || Error::Unavailable("the playlist has changed".into());
        let from = place(&uris, song).ok_or_else(lost)?;
        let to = match before {
            Some(b) => place(&uris, b).ok_or_else(lost)?,
            None => uris.len(),
        };
        let path = format!("/playlists/{}/items", bare(id));
        let body = json!({ "range_start": from, "insert_before": to });
        self.call(web::Call::new(Method::Put, &path).body(body))
            .map(|_| ())
    }
}

/// What to ask for so that only the songs at `gone` go. Spotify removes every copy of a song,
/// so copies that should stay are put back where they were: `(uri, place)`, first to last.
fn removal(uris: &[String], gone: &[usize]) -> (Vec<String>, Vec<(String, usize)>) {
    let mut remove: Vec<String> = Vec::new();
    for &i in gone {
        if !remove.contains(&uris[i]) {
            remove.push(uris[i].clone());
        }
    }
    let back = (0..uris.len())
        .filter(|i| !gone.contains(i))
        .enumerate()
        .filter(|(_, i)| remove.contains(&uris[*i]))
        .map(|(at, i)| (uris[i].clone(), at))
        .collect();
    (remove, back)
}

impl Spotify {
    fn own_playlist(&self, id: &str) -> Result<PlaylistPage> {
        let (list, tracks, more) = session::playlist(&self.session()?, id, 0, ADD)?;
        let thumbs = tracks.first().map(|t| t.thumbs.clone()).unwrap_or_default();
        Ok(PlaylistPage {
            id: id.to_string(),
            title: list.attributes.name().to_string(),
            author: Some(Named {
                name: "Spotify".into(),
                id: None,
            }),
            subtitle: "Playlist".into(),
            summary: map::songs(list.length().max(0) as u64),
            description: Some(map::plain(list.attributes.description())).filter(|d| !d.is_empty()),
            thumbs,
            tracks,
            continuation: more.then(|| Continuation::Query(format!("{LIST}{ADD}:{id}"))),
            saved: self.has(id),
            ..Default::default()
        })
    }
}

impl Songs for Spotify {
    fn open(&self, id: &str, cancel: &Cancel) -> Result<(Box<dyn Source>, Option<u64>)> {
        session::open(self, id, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uris(s: &str) -> Vec<String> {
        s.chars().map(|c| c.to_string()).collect()
    }

    #[test]
    fn a_song_is_found_again_after_the_list_changed() {
        let list = uris("abcab");
        assert_eq!(place(&list, "3@a"), Some(3));
        assert_eq!(place(&list, "0@a"), Some(0));
        assert_eq!(place(&list, "9@c"), Some(2));
        assert_eq!(place(&list, "1@z"), None);
        assert_eq!(place(&list, "nonsense"), None);
    }

    #[test]
    fn removing_one_copy_keeps_the_others() {
        // a b a c a, without the middle a.
        let (remove, back) = removal(&uris("abaca"), &[2]);
        assert_eq!(remove, uris("a"));
        // Left: a b c a.
        assert_eq!(back, [("a".to_string(), 0), ("a".to_string(), 3)]);
        // Nothing to put back when it's there once.
        assert_eq!(removal(&uris("abc"), &[1]), (uris("b"), vec![]));
        assert_eq!(removal(&uris("aba"), &[0, 2]), (uris("a"), vec![]));
    }

    #[test]
    fn rows_of_every_page_kind() {
        let song = json!({"type": "track", "uri": "spotify:track:x", "name": "X", "artists": []});
        // The playlist field was renamed; the liked songs' wasn't.
        for key in ["item", "track"] {
            let v = json!({"offset": 50, "items": [{key: null}, {key: song}], "next": "n"});
            let l = list(&v, None);
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].set_video_id.as_deref(), Some("51@spotify:track:x"));
        }
        let own = json!({"uri": "spotify:track:x", "album": {"uri": "spotify:album:y"}});
        assert_eq!(entry(&own)["uri"], "spotify:track:x");
    }

    fn deck(folder: &str) -> Arc<Deck> {
        Arc::new(Deck::new(&PLAYER, std::env::temp_dir().join(folder)))
    }

    #[test]
    fn a_sign_in_from_before_the_web_player_is_asked_for_again() {
        let saved = |web: bool| -> Saved {
            let mut v = json!({
                "client_id": "c", "device": "d",
                "library": {"access": "a", "refresh": "r", "expires": 0},
                "play": Credentials::with_access_token("p"),
            });
            if web {
                v["web"] = true.into();
            }
            serde_json::from_value(v).unwrap()
        };
        let s = Spotify::with(Some(saved(false)), deck("ember-none"));
        assert!(s.expired() && s.outdated());
        let s = Spotify::with(Some(saved(true)), deck("ember-none"));
        assert!(!s.expired() && !s.outdated());
    }

    #[test]
    fn what_goes_wrong_is_told_apart() {
        let refused =
            |why, says: &str| matches!(failure(why), Error::Refused(s) if s.contains(says));
        assert!(refused(
            "HTTP 403 PREMIUM_REQUIRED Player command failed",
            "Premium"
        ));
        assert!(refused(
            "AUTHENTICATION HTTP 401  Insufficient client scope",
            "Sign in"
        ));
        assert!(refused("BUSY HTTP 429 too many requests", "break"));
        assert!(matches!(failure("Failed to fetch"), Error::Net(_)));
        assert!(matches!(failure("HTTP 502 "), Error::Net(_)));
        // One song's trouble: the next may play.
        assert!(matches!(failure("PLAYBACK x"), Error::Unavailable(_)));
    }

    /// Spotify's real web player, in the hidden browser, with a key it can't accept.
    #[test]
    #[ignore = "needs the internet and WebView2"]
    fn the_real_player_starts_and_turns_a_made_up_key_away() {
        let d = deck("ember-live-test");
        d.set_login(Box::new(|_| Ok(json!({"token": "made-up"}))));
        d.play("spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        let e = d
            .events()
            .recv_timeout(std::time::Duration::from_secs(40))
            .expect("an answer");
        println!("{e:?}");
        d.forget();
        assert!(
            matches!(e, music_core::audio::Event::Failed { error: Error::Refused(why), .. } if why.contains("Sign in"))
        );
    }

    #[test]
    fn signed_out_asks_nothing() {
        let s = Spotify::with(None, deck("ember-none"));
        assert!(!s.signed_in() && !s.expired());
        assert!(matches!(s.home(), Err(Error::Unavailable(_))));
        assert!(matches!(
            s.open("spotify:track:x", &Cancel::new()),
            Err(Error::Unavailable(_))
        ));
    }
}
