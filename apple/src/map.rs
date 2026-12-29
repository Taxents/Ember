//! Apple Music's resources as Ember's data.

use music_core::service::LIKED;
use music_core::yt::model::*;
use serde_json::Value;

/// `apple:<kind>:<id>`
pub fn id(kind: &str, raw: &str) -> String {
    format!("apple:{kind}:{raw}")
}

pub fn raw(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}

/// In the person's library, rather than Apple's catalogue: `i.…` a song, `l.…` an album,
/// `p.…` a playlist, `r.…` an artist.
pub fn is_library(raw: &str) -> bool {
    raw.as_bytes().get(1) == Some(&b'.')
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

pub fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

/// The things a relationship or a view holds.
pub fn related<'a>(v: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    list(&v["relationships"][name]["data"])
}

/// Its size is part of the address, filled in when it's fetched.
fn thumbs(art: &Value) -> Vec<Thumb> {
    let Some(url) = art["url"].as_str() else {
        return Vec::new();
    };
    let side = |k: &str| art[k].as_u64().unwrap_or(1200).clamp(1, 3000) as u32;
    vec![Thumb {
        url: url.replace("{f}", "jpg").replace("{c}", "bb"),
        width: side("width"),
        height: side("height"),
    }]
}

/// The artists by name and link; without links, the names as they're written.
fn artists(v: &Value) -> Vec<Named> {
    // Something in the library is linked by what it is in the catalogue.
    let v = related(v, "catalog").next().unwrap_or(v);
    let linked: Vec<Named> = related(v, "artists")
        .filter_map(|a| {
            Some(Named {
                name: a["attributes"]["name"].as_str()?.to_string(),
                id: a["id"].as_str().map(|i| id("artist", i)),
            })
        })
        .collect();
    if !linked.is_empty() {
        return linked;
    }
    let name = text(&v["attributes"]["artistName"]);
    if name.is_empty() {
        return Vec::new();
    }
    vec![Named {
        name,
        // One artist whose id came without the rest.
        id: match related(v, "artists").collect::<Vec<_>>()[..] {
            [one] => one["id"].as_str().map(|i| id("artist", i)),
            _ => None,
        },
    }]
}

pub fn track(v: &Value) -> Option<Track> {
    if !v["type"].as_str()?.ends_with("songs") {
        return None;
    }
    let (a, own) = (&v["attributes"], v["id"].as_str()?);
    let play = &a["playParams"];
    // A library song Apple also sells under a catalogue id goes by that one: liking it, its
    // radio and its lyrics all need it.
    let key = play["catalogId"].as_str().unwrap_or(own);
    let album = related(v, "albums").next();
    let page = related(v, "catalog")
        .next()
        .map(|c| &c["attributes"]["url"]);
    Some(Track {
        video_id: id("song", key),
        title: text(&a["name"]),
        artists: artists(v),
        album: a["albumName"].as_str().map(|n| Named {
            name: n.to_string(),
            id: album
                .and_then(|al| al["id"].as_str())
                .or_else(|| album_in(page.unwrap_or(&a["url"]).as_str()?))
                .map(|i| id("album", i)),
        }),
        duration_ms: a["durationInMillis"].as_u64(),
        thumbs: thumbs(&a["artwork"]),
        explicit: a["contentRating"] == "explicit",
        // Nothing to play: gone from the catalogue, or not out yet.
        unavailable: play.is_null(),
        ..Default::default()
    })
}

/// The album's id in a song's address: `…/album/name/<album>?i=<song>`.
fn album_in(url: &str) -> Option<&str> {
    let (page, _) = url.split_once("?i=")?;
    let last = page.rsplit('/').next()?;
    (page.contains("/album/") && last.bytes().all(|b| b.is_ascii_digit())).then_some(last)
}

pub fn album(v: &Value) -> Option<AlbumCard> {
    let a = &v["attributes"];
    let name = text(&a["name"]);
    // Apple says it in the title: "Style - Single".
    let (title, kind) = if let Some(t) = name.strip_suffix(" - Single") {
        (t.to_string(), AlbumKind::Single)
    } else if let Some(t) = name.strip_suffix(" - EP") {
        (t.to_string(), AlbumKind::Ep)
    } else {
        (name, AlbumKind::Album)
    };
    Some(AlbumCard {
        id: id("album", v["id"].as_str()?),
        title,
        artists: artists(v),
        year: a["releaseDate"]
            .as_str()
            .and_then(|d| d.get(..4)?.parse().ok()),
        kind,
        thumbs: thumbs(&a["artwork"]),
        explicit: a["contentRating"] == "explicit",
        ..Default::default()
    })
}

pub fn artist(v: &Value) -> Option<ArtistCard> {
    // A library artist is only a name; the catalogue's has the picture.
    let v = related(v, "catalog").next().unwrap_or(v);
    let a = &v["attributes"];
    Some(ArtistCard {
        id: id("artist", v["id"].as_str()?),
        name: a["name"].as_str()?.to_string(),
        subtitle: list(&a["genreNames"]).next().map_or("Artist".into(), text),
        thumbs: thumbs(&a["artwork"]),
    })
}

/// The id of the library's list of favourites, if this is it: of the lists in a library, the
/// only one that can't be deleted. (Its name is in the account's language.)
pub fn favourites(v: &Value) -> Option<&str> {
    (v["type"] == "library-playlists" && v["attributes"]["canDelete"] == false)
        .then(|| v["id"].as_str())?
}

pub fn playlist(v: &Value) -> Option<PlaylistCard> {
    let a = &v["attributes"];
    Some(PlaylistCard {
        // The favourites have their own page, as liked songs do everywhere.
        id: match favourites(v) {
            Some(_) => LIKED.into(),
            None => id("playlist", v["id"].as_str()?),
        },
        title: a["name"].as_str()?.to_string(),
        subtitle: a["curatorName"].as_str().unwrap_or("Playlist").to_string(),
        thumbs: thumbs(&a["artwork"]),
        ..Default::default()
    })
}

/// Whatever it is; stations, videos and the like are left out.
pub fn item(v: &Value) -> Option<Item> {
    match v["type"].as_str()? {
        "songs" | "library-songs" => track(v).map(Item::Track),
        "albums" | "library-albums" => album(v).map(Item::Album),
        "artists" | "library-artists" => artist(v).map(Item::Artist),
        "playlists" | "library-playlists" => playlist(v).map(Item::Playlist),
        _ => None,
    }
}

/// "12 songs"
pub fn songs(n: usize) -> String {
    format!("{n} song{}", if n == 1 { "" } else { "s" })
}

pub fn description(a: &Value) -> Option<String> {
    let v = [
        &a["editorialNotes"]["standard"],
        &a["description"]["standard"],
        &a["artistBio"],
        &a["editorialNotes"]["short"],
    ]
    .into_iter()
    .find_map(Value::as_str)?;
    // Titles come in <i>.
    let mut out = String::with_capacity(v.len());
    let mut tag = false;
    for c in v.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => tag = false,
            c if !tag => out.push(c),
            _ => {}
        }
    }
    Some(out.replace("&amp;", "&").trim().to_string()).filter(|s| !s.is_empty())
}

/// When a song came out, and who wrote it.
pub fn about(a: &Value) -> (Option<String>, Credits) {
    let writers: Vec<String> = text(&a["composerName"])
        .split([',', '&'])
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect();
    let sections = match writers.is_empty() {
        true => Vec::new(),
        false => vec![CreditSection {
            role: "Written by".into(),
            names: writers,
        }],
    };
    let date = a["releaseDate"].as_str().map(str::to_string);
    (date, Credits { sections })
}

pub fn wide(a: &Value) -> Vec<Thumb> {
    let e = &a["editorialArtwork"];
    let mut v: Vec<Thumb> = ["bannerUber", "superHeroWide", "subscriptionHero"]
        .iter()
        .flat_map(|k| thumbs(&e[*k]))
        .collect();
    v.extend(thumbs(&a["artwork"]));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn song() -> Value {
        json!({"id": "1440870373", "type": "songs", "attributes": {
            "name": "In the Night", "artistName": "The Weeknd", "albumName": "Beauty Behind the Madness",
            "durationInMillis": 235_000, "contentRating": "explicit",
            "url": "https://music.apple.com/us/album/in-the-night/1440870150?i=1440870373",
            "artwork": {"url": "https://is1-ssl.mzstatic.com/image/thumb/a/{w}x{h}{c}.{f}", "width": 3000, "height": 3000},
            "playParams": {"id": "1440870373", "kind": "song"}}})
    }

    #[test]
    fn a_song() {
        let t = track(&song()).unwrap();
        assert_eq!(t.video_id, "apple:song:1440870373");
        assert_eq!(
            t.album.unwrap().id.as_deref(),
            Some("apple:album:1440870150")
        );
        assert!(t.explicit && !t.unavailable);
        assert_eq!(
            sized(&t.thumbs[0].url, 80, 80),
            "https://is1-ssl.mzstatic.com/image/thumb/a/80x80bb.jpg"
        );
    }

    #[test]
    fn artists_are_linked_when_apple_says_who() {
        let mut v = song();
        v["relationships"] = json!({"artists": {"data": [
            {"id": "1", "type": "artists", "attributes": {"name": "A"}},
            {"id": "2", "type": "artists", "attributes": {"name": "B"}}]}});
        let t = track(&v).unwrap();
        assert_eq!(t.artist_line(), "A, B");
        assert_eq!(t.artists[1].id.as_deref(), Some("apple:artist:2"));
        // Only the id: the name is the one on the song.
        v["relationships"] = json!({"artists": {"data": [{"id": "7", "type": "artists"}]}});
        let t = track(&v).unwrap();
        assert_eq!(t.artist_line(), "The Weeknd");
        assert_eq!(t.artists[0].id.as_deref(), Some("apple:artist:7"));
    }

    #[test]
    fn a_library_songs_artists_come_from_the_catalogue() {
        let mut v = song();
        v["id"] = json!("i.abc");
        v["type"] = json!("library-songs");
        v["attributes"]["artistName"] = json!("Swedish House Mafia & The Weeknd");
        let by =
            |id: &str, n: &str| json!({"id": id, "type": "artists", "attributes": {"name": n}});
        let mut c = song();
        c["relationships"] = json!({"artists": {"data":
            [by("1", "Swedish House Mafia"), by("2", "The Weeknd")]}});
        v["relationships"] = json!({"catalog": {"data": [c]}});
        v["attributes"]["url"].take();
        let t = track(&v).unwrap();
        assert_eq!(t.artists[1].id.as_deref(), Some("apple:artist:2"));
        assert_eq!(
            t.album.unwrap().id.as_deref(),
            Some("apple:album:1440870150")
        );
    }

    #[test]
    fn the_favourites_are_the_list_that_cant_be_deleted() {
        let list = |delete: bool| {
            json!({"id": "p.abc", "type": "library-playlists", "attributes":
                {"name": "Lieblingstitel", "canEdit": false, "canDelete": delete}})
        };
        assert_eq!(playlist(&list(false)).unwrap().id, LIKED);
        assert_eq!(playlist(&list(true)).unwrap().id, "apple:playlist:p.abc");
        assert_eq!(favourites(&list(true)), None);
        // A catalogue playlist doesn't say.
        let v = json!({"id": "pl.x", "type": "playlists", "attributes": {"name": "Chill"}});
        assert_eq!(playlist(&v).unwrap().id, "apple:playlist:pl.x");
    }

    #[test]
    fn a_songs_date_and_writers() {
        let (date, c) = about(&json!({"releaseDate": "2021-10-22",
            "composerName": "Abel Tesfaye, Axel Hedfors & Steve Angello"}));
        assert_eq!(date.as_deref(), Some("2021-10-22"));
        assert_eq!(c.sections[0].names.len(), 3);
        assert!(about(&json!({})).1.sections.is_empty());
    }

    #[test]
    fn library_songs_go_by_their_catalogue_id() {
        let mut v = song();
        v["id"] = json!("i.abc");
        v["type"] = json!("library-songs");
        v["attributes"]["playParams"] =
            json!({"id": "i.abc", "isLibrary": true, "catalogId": "99"});
        assert_eq!(track(&v).unwrap().video_id, "apple:song:99");
        v["attributes"]["playParams"] = json!({"id": "i.abc", "isLibrary": true});
        assert_eq!(track(&v).unwrap().video_id, "apple:song:i.abc");
        v["attributes"]["playParams"] = Value::Null;
        assert!(track(&v).unwrap().unavailable);
        assert!(
            is_library("i.abc") && is_library("p.x") && !is_library("pl.x") && !is_library("99")
        );
    }

    #[test]
    fn singles_and_eps_say_so_in_their_title() {
        let v = |n: &str| json!({"id": "1", "type": "albums", "attributes": {"name": n, "releaseDate": "2015-08-28"}});
        let a = album(&v("Style - Single")).unwrap();
        assert_eq!(
            (a.title.as_str(), a.kind, a.year),
            ("Style", AlbumKind::Single, Some(2015))
        );
        assert_eq!(album(&v("X - EP")).unwrap().kind, AlbumKind::Ep);
        assert_eq!(album(&v("1989")).unwrap().kind, AlbumKind::Album);
    }

    #[test]
    fn library_artists_take_the_catalogues_picture() {
        let v = json!({"id": "r.x", "type": "library-artists", "attributes": {"name": "A"},
            "relationships": {"catalog": {"data": [{"id": "5", "type": "artists",
                "attributes": {"name": "A", "genreNames": ["Pop"], "artwork": {"url": "u"}}}]}}});
        let a = artist(&v).unwrap();
        assert_eq!(
            (a.id.as_str(), a.subtitle.as_str()),
            ("apple:artist:5", "Pop")
        );
        assert_eq!(a.thumbs.len(), 1);
    }

    #[test]
    fn stations_and_videos_are_left_out() {
        assert!(item(&json!({"id": "ra.1", "type": "stations"})).is_none());
        assert!(item(&json!({"id": "1", "type": "music-videos"})).is_none());
        assert!(item(&Value::Null).is_none());
    }
}
