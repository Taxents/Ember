//! What you played on another service, on the one in use. Your history is one whatever you listened
//! on (`stats`), so it holds songs, artists and albums the service in use knows by other ids. They
//! are looked up by name when they're clicked, not before: a page of them would be a hundred
//! searches.

use crate::search::plain;
use crate::{App, PageKind, Route, import, radio, stats, with, workers};
use music_core::Result;
use music_core::service::{Client, Service};
use music_core::yt::model::*;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// What was found since the app started, by the service it's on and the id it was looked up for.
static FOUND: LazyLock<Mutex<HashMap<(Service, String), Item>>> = LazyLock::new(Default::default);

fn id_of(item: &Item) -> &str {
    match item {
        Item::Track(t) => &t.video_id,
        Item::Album(a) => &a.id,
        Item::Artist(a) => &a.id,
        // These only ever come from the service in use.
        Item::Playlist(_) | Item::Link(_) => "",
    }
}

/// Whether `id` (a song's, artist's or album's) belongs to a service other than `on`.
pub fn foreign(on: Service, id: &str) -> bool {
    !id.is_empty() && Service::of(id) != on && !radio::is_station(id)
}

/// `item`, from another service, on the one in use. Blocks (network); call on a worker.
fn find(client: &Client, item: &Item) -> Result<Option<Item>> {
    let key = (client.service(), id_of(item).to_string());
    if let Some(i) = FOUND.lock().unwrap().get(&key) {
        return Ok(Some(i.clone()));
    }
    let found = match item {
        Item::Track(t) => import::counterpart(client, t)?.map(Item::Track),
        Item::Artist(a) => {
            let r = client.search(&a.name, Some(SearchFilter::Artists))?;
            artist(&a.name, r.top.into_iter().chain(r.items)).map(Item::Artist)
        }
        Item::Album(a) => {
            let by = a.artists.first().map(|n| n.name.as_str()).unwrap_or("");
            let q = format!("{} {by}", stats::album_title(&a.title));
            let r = client.search(q.trim(), Some(SearchFilter::Albums))?;
            album(&a.title, by, r.top.into_iter().chain(r.items)).map(Item::Album)
        }
        Item::Playlist(_) | Item::Link(_) => None,
    };
    if let Some(i) = &found
        && client.service() == key.0
    {
        FOUND.lock().unwrap().insert(key, i.clone());
    }
    Ok(found)
}

/// The first artist of exactly that name.
fn artist(name: &str, found: impl Iterator<Item = Item>) -> Option<ArtistCard> {
    let same = |a: &str| match (plain(a), plain(name)) {
        // No letters to go by ("¥$").
        (x, y) if x.is_empty() && y.is_empty() => a.trim() == name.trim(),
        (x, y) => x == y,
    };
    found
        .filter_map(|i| match i {
            Item::Artist(a) => Some(a),
            _ => None,
        })
        .find(|a| same(&a.name))
}

/// The album of that title by `by`, else another edition of it ("Starboy" for "Starboy
/// (Deluxe)").
fn album(title: &str, by: &str, found: impl Iterator<Item = Item>) -> Option<AlbumCard> {
    let whole = |t: &str| plain(stats::album_title(t));
    let edition = |t: &str| {
        let t = stats::album_title(t);
        let cut = [" (", " ["].iter().filter_map(|w| t.find(w)).min();
        plain(&t[..cut.unwrap_or(t.len())])
    };
    let by = plain(by);
    let theirs: Vec<AlbumCard> = found
        .filter_map(|i| match i {
            Item::Album(a) => Some(a),
            _ => None,
        })
        .filter(|a| {
            let named = |n: &Named| plain(&n.name).contains(&by);
            // A soundtrack is by none of the artists on it.
            a.artists.is_empty() || a.artists.iter().any(named) || whole(&a.title) == whole(title)
        })
        .collect();
    let named = |a: &&AlbumCard| a.artists.iter().any(|n| plain(&n.name).contains(&by));
    let exact = |a: &&AlbumCard| whole(&a.title) == whole(title);
    let pick = theirs
        .iter()
        .find(|a| exact(a) && named(a))
        .or_else(|| theirs.iter().find(exact))
        .or_else(|| {
            theirs
                .iter()
                .find(|a| named(a) && edition(&a.title) == edition(title))
        });
    pick.cloned()
}

/// What a page is of, as the log has it, when it's another service's.
fn page_of(log: &stats::Log, r: &Route) -> Option<Item> {
    Some(match r.kind {
        PageKind::Artist => Item::Artist(ArtistCard {
            id: r.id.clone(),
            name: r.title.clone(),
            ..Default::default()
        }),
        PageKind::Album => {
            let on = |s: &&stats::Song| {
                s.album
                    .as_ref()
                    .is_some_and(|a| a.1.as_ref() == Some(&r.id))
            };
            let song = log.songs.iter().find(on);
            Item::Album(AlbumCard {
                id: r.id.clone(),
                title: r.title.clone(),
                artists: song
                    .and_then(|s| s.track().artists.into_iter().next())
                    .into_iter()
                    .collect(),
                ..Default::default()
            })
        }
        PageKind::Song => Item::Track(log.songs.iter().find(|s| s.id == r.id)?.track()),
        _ => return None,
    })
}

/// Where a page leads on the service in use.
pub enum Page {
    /// As it is: it's this service's.
    Here,
    /// This id is it here.
    At(String),
    Missing,
}

/// Looks up the page `r` opens when it's another service's. Blocks (network).
pub fn page(client: &Client, log: &stats::Log, r: &Route) -> Result<Page> {
    let of = matches!(r.kind, PageKind::Artist | PageKind::Album | PageKind::Song);
    if !of || !foreign(client.service(), &r.id) {
        return Ok(Page::Here);
    }
    let found = match page_of(log, r) {
        Some(item) => find(client, &item)?,
        None => None,
    };
    Ok(found.map_or(Page::Missing, |i| Page::At(id_of(&i).to_string())))
}

pub fn missing(title: &str, on: Service) -> String {
    format!("\u{201c}{title}\u{201d} isn't on {}", on.name())
}

impl App {
    /// Whether `item` is another service's (from your history).
    pub(crate) fn elsewhere(&self, item: &Item) -> bool {
        foreign(self.client.service(), id_of(item))
    }

    /// Finds `item` on the service in use, then goes on with it; says so if it isn't there.
    pub(crate) fn here(&mut self, item: Item, then: impl FnOnce(&mut App, Item) + Send + 'static) {
        let client = self.client.clone();
        let on = client.service();
        workers::run_urgent(
            move || {
                let r = find(&client, &item);
                (r, item)
            },
            move |(r, item)| {
                with(|a| {
                    if a.client.service() != on {
                        return;
                    }
                    match r {
                        Ok(Some(found)) => {
                            if let Item::Track(t) = &found {
                                a.found_here(id_of(&item), t);
                            }
                            then(a, found)
                        }
                        Ok(None) => a.notify(missing(item.title(), on)),
                        Err(e) => {
                            log::warn!("looking up {}: {e}", id_of(&item));
                            a.notify("Couldn't look that up. Check your connection.");
                        }
                    }
                });
            },
        );
    }

    /// Rows of the page that show the song by its other id are this one from now on, so they
    /// light up when it plays.
    fn found_here(&mut self, old: &str, t: &Track) {
        for p in self.page_tracks.iter_mut().filter(|p| p.video_id == old) {
            *p = Track {
                plays: p.plays,
                ..crate::edits::applied(t.clone())
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(name: &str) -> Vec<Named> {
        vec![Named {
            name: name.into(),
            id: None,
        }]
    }

    fn albums(v: &[(&str, &str, &str)]) -> Vec<Item> {
        v.iter()
            .map(|(id, title, name)| {
                Item::Album(AlbumCard {
                    id: (*id).into(),
                    title: (*title).into(),
                    artists: by(name),
                    ..Default::default()
                })
            })
            .collect()
    }

    fn pick(title: &str, name: &str, found: &[Item]) -> Option<String> {
        album(title, name, found.iter().cloned()).map(|a| a.id)
    }

    #[test]
    fn only_another_services_ids_are_looked_up() {
        assert!(foreign(Service::Apple, "dQw4w9WgXcQ"));
        assert!(foreign(Service::YouTube, "apple:song:1"));
        assert!(foreign(Service::Spotify, "apple:artist:1"));
        assert!(!foreign(Service::Apple, "apple:song:1"));
        assert!(!foreign(Service::YouTube, "UCw"));
        assert!(!foreign(Service::Apple, ""));
    }

    #[test]
    fn an_artist_is_the_one_of_that_name() {
        let found = |names: &[&str]| -> Vec<Item> {
            names
                .iter()
                .map(|n| {
                    Item::Artist(ArtistCard {
                        id: (*n).into(),
                        name: (*n).into(),
                        ..Default::default()
                    })
                })
                .collect()
        };
        let one = |n: &str, f: &[&str]| artist(n, found(f).into_iter()).map(|a| a.id);
        assert_eq!(one("Drake", &["Drake Bell", "Drake"]), Some("Drake".into()));
        assert_eq!(one("Beyoncé", &["BEYONCE"]), Some("BEYONCE".into()));
        assert_eq!(one("¥$", &["Kanye West", "¥$"]), Some("¥$".into()));
        assert_eq!(one("¥$", &["!!!"]), None);
        assert_eq!(one("Drake", &["Drake Bell"]), None);
    }

    #[test]
    fn an_album_is_that_one_or_another_edition() {
        let f = albums(&[
            ("deluxe", "Starboy (Deluxe)", "The Weeknd"),
            ("tribute", "Starboy", "Piano Covers"),
            ("it", "Starboy - Single", "The Weeknd"),
        ]);
        assert_eq!(pick("Starboy", "The Weeknd", &f), Some("it".into()));
        assert_eq!(
            pick("Starboy (Deluxe)", "The Weeknd", &f),
            Some("deluxe".into())
        );
        assert_eq!(
            pick("Starboy", "The Weeknd", &f[..1]),
            Some("deluxe".into())
        );
        assert_eq!(pick("Starboy (Live)", "Nobody", &f), None);
        // A soundtrack's artist isn't the song's.
        let film = albums(&[("film", "Film", "Various Artists")]);
        assert_eq!(pick("Film", "Justice", &film), Some("film".into()));
    }

    #[test]
    fn a_page_from_the_log_knows_what_to_look_for() {
        let mut log = stats::Log::default();
        let t = Track {
            video_id: "yt".into(),
            title: "Often".into(),
            artists: by("The Weeknd"),
            album: Some(Named {
                name: "Trilogy".into(),
                id: Some("MPREt".into()),
            }),
            ..Default::default()
        };
        log.add(&t, 1, 60);
        let r = |kind, id: &str, title: &str| Route {
            kind,
            id: id.into(),
            title: title.into(),
        };
        let Some(Item::Album(a)) = page_of(&log, &r(PageKind::Album, "MPREt", "Trilogy")) else {
            panic!("no album");
        };
        assert_eq!(a.artists[0].name, "The Weeknd");
        let song = page_of(&log, &r(PageKind::Song, "yt", ""));
        assert_eq!(song.unwrap().title(), "Often");
        assert!(page_of(&log, &r(PageKind::Song, "gone", "")).is_none());
        assert!(page_of(&log, &r(PageKind::Playlist, "x", "")).is_none());
    }
}
