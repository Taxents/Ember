//! The music service in use. Ember can stay signed in to several (YouTube Music, Spotify and Apple
//! Music), one of them in use, and everything comes from that one: library, search, pages and the
//! songs themselves.
//!
//! [`Client`] is what the app talks to. YouTube Music is built in ([`yt::Client`]); the others
//! implement [`Provider`] and speak the same plain data ([`yt::model`]). Ids say which service
//! they belong to: `spotify:track:…`, `apple:song:…`; YouTube's have no prefix.

use crate::audio::source::Source;
use crate::audio::stream::Cancel;
use crate::yt::client::Added;
use crate::yt::model::*;
use crate::yt::{self, Session};
use crate::{Error, Result, lyrics};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    #[default]
    YouTube,
    Spotify,
    Apple,
}

impl Service {
    pub const ALL: [Service; 3] = [Service::YouTube, Service::Spotify, Service::Apple];

    pub fn name(self) -> &'static str {
        match self {
            Service::YouTube => "YouTube Music",
            Service::Spotify => "Spotify",
            Service::Apple => "Apple Music",
        }
    }

    /// Whether listening on it takes a paid plan (Spotify's player and Apple's play whole songs
    /// for subscribers only).
    pub fn paid(self) -> bool {
        self != Service::YouTube
    }

    /// The service an id belongs to (songs, albums, artists, playlists).
    pub fn of(id: &str) -> Service {
        if id.starts_with("spotify:") {
            Service::Spotify
        } else if id.starts_with("apple:") {
            Service::Apple
        } else {
            Service::YouTube
        }
    }

    pub fn can(self) -> Can {
        match self {
            Service::YouTube => Can {
                explore: true,
                edit_playlists: true,
                follow: true,
                equalizer: true,
                dislike: true,
            },
            Service::Spotify => Can {
                explore: false,
                edit_playlists: true,
                follow: true,
                // Its songs play in its own web player, which won't have its sound changed.
                equalizer: false,
                dislike: false,
            },
            // Apple's API adds to playlists and nothing more; its songs play in Apple's own
            // player too, though that one lets its sound be changed.
            Service::Apple => Can {
                explore: true,
                edit_playlists: false,
                follow: false,
                equalizer: true,
                dislike: true,
            },
        }
    }
}

/// What a service lets the app do, beyond playing, searching and saving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Can {
    /// New releases and charts to browse.
    pub explore: bool,
    /// Rename, delete, reorder and take songs out of your playlists.
    pub edit_playlists: bool,
    pub follow: bool,
    pub equalizer: bool,
    pub dislike: bool,
}

/// Opens songs for the engine to decode (Spotify). Called on a loader thread: may block, and
/// stops when `cancel` says so. The number is the song's length in ms, when the file doesn't say.
pub trait Songs: Send + Sync {
    fn open(&self, id: &str, cancel: &Cancel) -> Result<(Box<dyn Source>, Option<u64>)>;
}

/// A music service other than YouTube Music. Every call may block on the network.
pub trait Provider: Send + Sync {
    fn signed_in(&self) -> bool;
    /// The service turned the sign-in away for good: only signing in again helps.
    fn expired(&self) -> bool;
    /// Forgets the sign-in, here and on disk.
    fn sign_out(&self);

    fn account(&self) -> Result<Account>;
    fn home(&self) -> Result<Feed>;
    fn explore(&self) -> Result<Feed> {
        Err(unsupported())
    }
    fn feed(&self, r: &BrowseRef) -> Result<Feed>;
    /// The next part of a feed, from the address its continuation carries.
    fn feed_more(&self, next: &str) -> Result<Feed>;
    fn search(&self, query: &str, filter: Option<SearchFilter>) -> Result<SearchResults>;
    fn suggestions(&self, _partial: &str) -> Result<(Vec<String>, Vec<Item>)> {
        Ok(Default::default())
    }
    fn album(&self, id: &str) -> Result<AlbumPage>;
    fn artist(&self, id: &str) -> Result<ArtistPage>;
    /// `LIKED` is the liked songs.
    fn playlist(&self, id: &str) -> Result<PlaylistPage>;
    fn playlist_more(&self, next: &str) -> Result<(Vec<Track>, Option<Continuation>)>;
    /// One song's details.
    fn track(&self, id: &str) -> Result<Track>;
    /// When a song came out ("2021-10-22") and who made it, as far as the service says.
    fn about(&self, _song: &str) -> Result<(Option<String>, Credits)> {
        Ok(Default::default())
    }
    /// The service's own lyrics.
    fn lyrics(&self, _song: &str) -> Result<Option<lyrics::Lyrics>> {
        Ok(None)
    }
    /// What to play after `seed` (a song or an artist), similar songs first.
    fn radio(&self, seed: &str) -> Result<Vec<Track>>;

    fn library_playlists(&self) -> Result<Feed>;
    fn library_albums(&self) -> Result<Feed>;
    fn library_artists(&self) -> Result<Feed>;
    fn history(&self) -> Result<Feed>;

    fn rate(&self, id: &str, like: Like) -> Result<()>;
    /// An album or a playlist, in the library or out of it.
    fn save(&self, id: &str, save: bool) -> Result<()>;
    fn follow(&self, _artist: &str, _follow: bool) -> Result<()> {
        Err(unsupported())
    }
    /// Makes a private playlist; returns its id.
    fn create_playlist(&self, title: &str, description: &str, songs: &[String]) -> Result<String>;
    fn add_to_playlist(&self, id: &str, songs: &[String]) -> Result<()>;
    fn delete_playlist(&self, _id: &str) -> Result<()> {
        Err(unsupported())
    }
    fn rename_playlist(&self, _id: &str, _title: &str) -> Result<()> {
        Err(unsupported())
    }
    fn remove_from_playlist(&self, _id: &str, _tracks: &[Track]) -> Result<()> {
        Err(unsupported())
    }
    /// Moves the song at `set_video_id` to before the one at `before` (to the end without one).
    fn move_in_playlist(&self, _id: &str, _song: &str, _before: Option<&str>) -> Result<()> {
        Err(unsupported())
    }
}

/// The liked songs' id, whatever the service.
pub const LIKED: &str = "LM";
/// A radio or shuffle to start, as a [`WatchRef`]'s playlist id: this, then the seed's id.
const RADIO: &str = "radio:";
const SHUFFLE: &str = "shuffle:";

fn unsupported() -> Error {
    Error::Unavailable("this service doesn't offer that".into())
}

/// How to start an artist's radio and shuffle.
pub fn artist_watch(id: &str) -> (Option<WatchRef>, Option<WatchRef>) {
    let watch = |kind: &str| {
        Some(WatchRef {
            video_id: None,
            playlist_id: format!("{kind}{id}"),
            params: None,
        })
    };
    (watch(RADIO), watch(SHUFFLE))
}

fn next_of(c: &Continuation) -> &str {
    match c {
        Continuation::Query(s) | Continuation::Body(s) => s,
    }
}

/// Songs shown before the page's own order matters, in a seeded order (an artist's shuffle).
fn shuffled(mut v: Vec<Track>) -> Vec<Track> {
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64)
        | 1;
    for i in (1..v.len()).rev() {
        // xorshift64
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        v.swap(i, (seed % (i as u64 + 1)) as usize);
    }
    v
}

/// The service in use, behind one interface.
pub struct Client {
    pub yt: Arc<yt::Client>,
    spotify: Arc<dyn Provider>,
    apple: Arc<dyn Provider>,
    active: Service,
}

impl Client {
    pub fn new(
        yt: Arc<yt::Client>,
        spotify: Arc<dyn Provider>,
        apple: Arc<dyn Provider>,
        active: Service,
    ) -> Self {
        Client {
            yt,
            spotify,
            apple,
            active,
        }
    }

    /// The same service without your account where it answers without one (YouTube Music).
    pub fn guest(&self) -> Client {
        Client {
            yt: Arc::new(yt::Client::new(None)),
            spotify: self.spotify.clone(),
            apple: self.apple.clone(),
            active: self.active,
        }
    }

    /// The same accounts with `s` in use. What was asked of this one goes on, on the service it
    /// was asked of: a like sent just before switching mustn't land on another one.
    pub fn on(&self, s: Service) -> Client {
        Client {
            yt: self.yt.clone(),
            spotify: self.spotify.clone(),
            apple: self.apple.clone(),
            active: s,
        }
    }

    pub fn service(&self) -> Service {
        self.active
    }

    /// The provider in use; `None`: YouTube Music.
    fn other(&self) -> Option<&dyn Provider> {
        match self.service() {
            Service::YouTube => None,
            Service::Spotify => Some(&*self.spotify),
            Service::Apple => Some(&*self.apple),
        }
    }

    // ---- account ---------------------------------------------------------------------------

    pub fn signed_in(&self) -> bool {
        match self.other() {
            Some(p) => p.signed_in(),
            None => self.yt.signed_in(),
        }
    }

    pub fn session_expired(&self) -> bool {
        match self.other() {
            Some(p) => p.expired(),
            None => self.yt.session_expired(),
        }
    }

    pub fn sign_out(&self) {
        match self.other() {
            Some(p) => p.sign_out(),
            None => {
                Session::delete();
                self.yt.set_session(None);
            }
        }
    }

    pub fn account(&self) -> Result<Account> {
        match self.other() {
            Some(p) => p.account(),
            None => self.yt.account(),
        }
    }

    // ---- pages -----------------------------------------------------------------------------

    pub fn home(&self) -> Result<Feed> {
        match self.other() {
            Some(p) => p.home(),
            None => self.yt.home(),
        }
    }

    pub fn explore(&self) -> Result<Feed> {
        match self.other() {
            Some(p) => p.explore(),
            None => self.yt.explore(),
        }
    }

    pub fn feed(&self, r: &BrowseRef) -> Result<Feed> {
        match self.other() {
            Some(p) => p.feed(r),
            None => self.yt.feed(r),
        }
    }

    pub fn feed_more(&self, c: &Continuation) -> Result<Feed> {
        match self.other() {
            Some(p) => p.feed_more(next_of(c)),
            None => self.yt.feed_more(c),
        }
    }

    /// Follows a feed's continuations until it ends or holds `max_items`.
    pub fn feed_all(&self, mut f: Feed, max_items: usize) -> Result<Feed> {
        if self.other().is_none() {
            return self.yt.feed_all(f, max_items);
        }
        while let Some(c) = f.continuation.take() {
            if f.shelves.iter().map(|s| s.items.len()).sum::<usize>() >= max_items {
                f.continuation = Some(c);
                break;
            }
            let more = self.feed_more(&c)?;
            f.continuation = more.continuation;
            for s in more.shelves {
                match f.shelves.last_mut() {
                    Some(last) if s.title.is_empty() => last.items.extend(s.items),
                    _ => f.shelves.push(s),
                }
            }
        }
        Ok(f)
    }

    pub fn search(&self, query: &str, filter: Option<SearchFilter>) -> Result<SearchResults> {
        match self.other() {
            // Neither has uploads or music videos to offer here.
            Some(_) if filter == Some(SearchFilter::Videos) => Ok(Default::default()),
            Some(p) => p.search(query, filter),
            None => self.yt.search(query, filter),
        }
    }

    /// YouTube's uploads YouTube Music leaves out; other services have none.
    pub fn uploads(&self, query: &str) -> Result<Vec<Track>> {
        match self.other() {
            Some(_) => Ok(Vec::new()),
            None => self.yt.uploads(query),
        }
    }

    pub fn suggestions(&self, partial: &str) -> Result<(Vec<String>, Vec<Item>)> {
        match self.other() {
            Some(p) => p.suggestions(partial),
            None => self.yt.suggestions(partial),
        }
    }

    pub fn album(&self, id: &str) -> Result<AlbumPage> {
        match self.other() {
            Some(p) => p.album(id),
            None => self.yt.album(id),
        }
    }

    pub fn artist(&self, id: &str) -> Result<ArtistPage> {
        match self.other() {
            Some(p) => p.artist(id),
            None => self.yt.artist(id),
        }
    }

    pub fn playlist(&self, id: &str) -> Result<PlaylistPage> {
        match self.other() {
            Some(p) => p.playlist(id),
            None => self.yt.playlist(id),
        }
    }

    pub fn playlist_more(&self, c: &Continuation) -> Result<(Vec<Track>, Option<Continuation>)> {
        match self.other() {
            Some(p) => p.playlist_more(next_of(c)),
            None => self.yt.playlist_more(c),
        }
    }

    /// The whole playlist, following continuations (bounded, for very long lists).
    pub fn playlist_all(&self, id: &str, max_tracks: usize) -> Result<PlaylistPage> {
        if self.other().is_none() {
            return self.yt.playlist_all(id, max_tracks);
        }
        let mut p = self.playlist(id)?;
        while p.tracks.len() < max_tracks {
            let Some(c) = p.continuation.take() else {
                break;
            };
            // An empty page (all podcasts, say) may still be followed by more.
            let (more, next) = self.playlist_more(&c)?;
            p.tracks.extend(more);
            p.continuation = next;
        }
        Ok(p)
    }

    pub fn playlist_suggestions(&self, from: &SuggestionsFrom) -> Result<Suggestions> {
        let Some(p) = self.other() else {
            return self.yt.playlist_suggestions(from);
        };
        let SuggestionsFrom::Radio { playlist_id, .. } = from else {
            return Ok(Default::default());
        };
        // Radios of one of its songs, another each time.
        let songs = p.playlist(playlist_id)?.tracks;
        let Some(seed) = shuffled(songs).into_iter().find(|t| !t.unavailable) else {
            return Ok(Default::default());
        };
        Ok(Suggestions {
            tracks: p.radio(&seed.video_id)?,
            next: Some(from.clone()),
        })
    }

    pub fn watch_next(
        &self,
        video_id: Option<&str>,
        playlist_id: Option<&str>,
        params: Option<&str>,
    ) -> Result<WatchNext> {
        let Some(p) = self.other() else {
            return self.yt.watch_next(video_id, playlist_id, params);
        };
        let tracks = match (video_id, playlist_id) {
            (_, Some(l)) if l.starts_with(RADIO) => p.radio(&l[RADIO.len()..])?,
            (_, Some(l)) if l.starts_with(SHUFFLE) => {
                let page = p.artist(&l[SHUFFLE.len()..])?;
                let songs = page.shelves.into_iter().flat_map(|s| s.items);
                shuffled(
                    songs
                        .filter_map(|i| match i {
                            Item::Track(t) => Some(t),
                            _ => None,
                        })
                        .collect(),
                )
            }
            (_, Some(l)) => p.playlist(l)?.tracks,
            (Some(v), None) => vec![p.track(v)?],
            (None, None) => Vec::new(),
        };
        Ok(WatchNext {
            tracks,
            related_id: video_id.map(str::to_string),
            ..Default::default()
        })
    }

    pub fn radio(&self, id: &str) -> Result<WatchNext> {
        match self.other() {
            Some(p) => Ok(WatchNext {
                tracks: p.radio(id)?,
                ..Default::default()
            }),
            None => self.yt.radio(id),
        }
    }

    // ---- library ---------------------------------------------------------------------------

    pub fn library_playlists(&self) -> Result<Feed> {
        match self.other() {
            Some(p) => p.library_playlists(),
            None => self.yt.library_playlists(),
        }
    }

    pub fn library_albums(&self) -> Result<Feed> {
        match self.other() {
            Some(p) => p.library_albums(),
            None => self.yt.library_albums(),
        }
    }

    pub fn library_artists(&self) -> Result<Feed> {
        match self.other() {
            Some(p) => p.library_artists(),
            None => self.yt.library_artists(),
        }
    }

    pub fn history(&self) -> Result<Feed> {
        match self.other() {
            Some(p) => p.history(),
            None => self.yt.history(),
        }
    }

    pub fn rate(&self, id: &str, like: Like) -> Result<()> {
        match self.other() {
            Some(p) => p.rate(id, like),
            None => self.yt.rate(id, like),
        }
    }

    pub fn save_playlist(&self, id: &str, save: bool) -> Result<()> {
        match self.other() {
            Some(p) => p.save(id, save),
            None => self.yt.save_playlist(id, save),
        }
    }

    pub fn subscribe(&self, artist: &str, follow: bool) -> Result<()> {
        match self.other() {
            Some(p) => p.follow(artist, follow),
            None => self.yt.subscribe(artist, follow),
        }
    }

    pub fn create_playlist(
        &self,
        title: &str,
        description: &str,
        songs: &[String],
    ) -> Result<String> {
        match self.other() {
            Some(p) => p.create_playlist(title, description, songs),
            None => self.yt.create_playlist(title, description, songs),
        }
    }

    /// The id a playlist just made has in lists and pages.
    pub fn playlist_page_id(&self, id: &str) -> String {
        match Service::of(id) {
            Service::YouTube => format!("VL{}", id.trim_start_matches("VL")),
            _ => id.to_string(),
        }
    }

    pub fn delete_playlist(&self, id: &str) -> Result<()> {
        match self.other() {
            Some(p) => p.delete_playlist(id),
            None => self.yt.delete_playlist(id),
        }
    }

    pub fn rename_playlist(&self, id: &str, title: &str) -> Result<()> {
        match self.other() {
            Some(p) => p.rename_playlist(id, title),
            None => self.yt.rename_playlist(id, title),
        }
    }

    pub fn add_to_playlist(&self, id: &str, songs: &[String]) -> Result<()> {
        self.add_to_playlist_checked(id, songs, true).map(|_| ())
    }

    /// Adds songs, leaving out (and reporting) ones the playlist already has unless `force`.
    pub fn add_to_playlist_checked(
        &self,
        id: &str,
        songs: &[String],
        force: bool,
    ) -> Result<Added> {
        let Some(p) = self.other() else {
            return self.yt.add_to_playlist_checked(id, songs, force);
        };
        let (fresh, skipped): (Vec<String>, Vec<String>) = if force {
            (songs.to_vec(), Vec::new())
        } else {
            let have: std::collections::HashSet<String> = self
                .playlist_all(id, 10_000)?
                .tracks
                .into_iter()
                .map(|t| t.video_id)
                .collect();
            songs.iter().cloned().partition(|s| !have.contains(s))
        };
        if !fresh.is_empty() {
            p.add_to_playlist(id, &fresh)?;
        }
        Ok(Added { skipped })
    }

    pub fn remove_from_playlist(&self, id: &str, tracks: &[Track]) -> Result<()> {
        match self.other() {
            Some(p) => p.remove_from_playlist(id, tracks),
            None => self.yt.remove_from_playlist(id, tracks),
        }
    }

    pub fn move_in_playlist(&self, id: &str, song: &str, before: Option<&str>) -> Result<()> {
        match self.other() {
            Some(p) => p.move_in_playlist(id, song, before),
            None => self.yt.move_in_playlist(id, song, before),
        }
    }

    // ---- YouTube Music's own ---------------------------------------------------------------

    /// "Not interested" and "save this song", by the tokens only YouTube's pages carry.
    pub fn feedback(&self, token: &str) -> Result<()> {
        match self.other() {
            Some(_) => Err(unsupported()),
            None => self.yt.feedback(token),
        }
    }

    pub fn video_stats(&self, id: &str) -> Result<VideoStats> {
        match self.other() {
            Some(_) => Ok(Default::default()),
            None => self.yt.video_stats(id),
        }
    }

    /// When a song came out and who made it; what one source lacks is left out.
    pub fn about(&self, id: &str) -> (Option<String>, Credits) {
        match self.other() {
            Some(p) => p.about(id).unwrap_or_default(),
            None => std::thread::scope(|s| {
                let credits = s.spawn(|| self.yt.credits(id).unwrap_or_default());
                let stats = self.yt.video_stats(id).unwrap_or_default();
                (stats.published, credits.join().unwrap_or_default())
            }),
        }
    }

    /// What goes with a song, by its `related_id`, and a text about it. The other services'
    /// is the start of its radio.
    pub fn related(&self, id: &str) -> Result<(Feed, Option<String>)> {
        match self.other() {
            Some(p) => {
                let items: Vec<Item> = p
                    .radio(id)?
                    .into_iter()
                    .filter(|t| t.video_id != id && !t.unavailable)
                    .take(20)
                    .map(Item::Track)
                    .collect();
                let shelves = match items.is_empty() {
                    true => Vec::new(),
                    false => vec![Shelf {
                        title: "You might also like".into(),
                        items,
                        more: None,
                    }],
                };
                Ok((
                    Feed {
                        shelves,
                        ..Default::default()
                    },
                    None,
                ))
            }
            None => self.yt.related(id),
        }
    }

    pub fn lyrics(&self, id: &str) -> Result<Option<lyrics::Lyrics>> {
        match self.other() {
            Some(_) => Ok(None),
            None => self.yt.lyrics(id),
        }
    }

    pub fn timed_lyrics(&self, id: &str) -> Result<Option<lyrics::Lyrics>> {
        match self.other() {
            Some(_) => Ok(None),
            None => self.yt.timed_lyrics(id),
        }
    }

    /// The lyrics Spotify or Apple Music has (YouTube's are found by the ids above).
    pub fn own_lyrics(&self, song: &str) -> Result<Option<lyrics::Lyrics>> {
        match self.other() {
            Some(p) => p.lyrics(song),
            None => Ok(None),
        }
    }

    /// Into YouTube's history (Apple's player tells Apple itself; Spotify offers no way).
    pub fn report_play(&self, id: &str) -> Result<()> {
        match self.other() {
            Some(_) => Ok(()),
            None => self.yt.report_play(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_name_their_service() {
        assert_eq!(
            Service::of("spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            Service::Spotify
        );
        assert_eq!(Service::of("apple:song:1440870373"), Service::Apple);
        assert_eq!(Service::of("dQw4w9WgXcQ"), Service::YouTube);
        assert_eq!(Service::of("VLPL123"), Service::YouTube);
    }

    #[test]
    fn a_shuffle_keeps_every_song() {
        let songs: Vec<Track> = (0..50)
            .map(|i| Track {
                video_id: i.to_string(),
                ..Default::default()
            })
            .collect();
        let mut out: Vec<usize> = shuffled(songs)
            .iter()
            .map(|t| t.video_id.parse().unwrap())
            .collect();
        assert_ne!(out, (0..50).collect::<Vec<_>>());
        out.sort_unstable();
        assert_eq!(out, (0..50).collect::<Vec<_>>());
        assert!(shuffled(Vec::new()).is_empty());
    }

    #[test]
    fn settings_name_services_in_lower_case() {
        assert_eq!(serde_json::to_string(&Service::Apple).unwrap(), "\"apple\"");
        assert_eq!(
            serde_json::from_str::<Service>("\"spotify\"").unwrap(),
            Service::Spotify
        );
    }
}
