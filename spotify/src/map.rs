//! Spotify's data as Ember's: the Web API's JSON, and the client protocol's messages.

use librespot_core::SpotifyId;
use librespot_protocol::metadata as pb;
use music_core::yt::model::*;
use serde_json::Value;

// ---- the Web API ----------------------------------------------------------------------------

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

pub fn thumbs(v: &Value) -> Vec<Thumb> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| {
            // Playlist covers come without a size: they're 640 across, or a mosaic that is.
            let side = |k: &str| i[k].as_u64().unwrap_or(640) as u32;
            Some(Thumb {
                url: i["url"].as_str()?.to_string(),
                width: side("width"),
                height: side("height"),
            })
        })
        .collect()
}

fn artists(v: &Value) -> Vec<Named> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|a| Named {
            name: text(&a["name"]),
            id: a["uri"].as_str().map(str::to_string),
        })
        .filter(|a| !a.name.is_empty())
        .collect()
}

/// A song. `album`: the one it's listed on, when the song itself doesn't say.
pub fn json_track(v: &Value, album: Option<(&Named, &[Thumb])>) -> Option<Track> {
    let uri = v["uri"].as_str()?;
    if v["type"].as_str().is_some_and(|t| t != "track") {
        return None;
    }
    let (named, covers) = match album {
        Some((n, t)) => (Some(n.clone()), t.to_vec()),
        None => (
            v["album"]["name"].as_str().map(|n| Named {
                name: n.to_string(),
                id: v["album"]["uri"].as_str().map(str::to_string),
            }),
            thumbs(&v["album"]["images"]),
        ),
    };
    Some(Track {
        video_id: uri.to_string(),
        title: text(&v["name"]),
        artists: artists(&v["artists"]),
        album: named,
        duration_ms: v["duration_ms"].as_u64(),
        thumbs: covers,
        explicit: v["explicit"] == true,
        // Files from someone's own disk; songs not out here.
        unavailable: v["is_local"] == true
            || v["is_playable"] == false
            || !uri.starts_with("spotify:track:"),
        ..Default::default()
    })
}

fn kind(v: &Value) -> AlbumKind {
    let v = v["album_type"].as_str().unwrap_or_default();
    match v.to_ascii_lowercase().as_str() {
        "single" => AlbumKind::Single,
        "ep" => AlbumKind::Ep,
        _ => AlbumKind::Album,
    }
}

pub fn json_album(v: &Value) -> Option<AlbumCard> {
    Some(AlbumCard {
        id: v["uri"].as_str()?.to_string(),
        title: text(&v["name"]),
        artists: artists(&v["artists"]),
        year: v["release_date"]
            .as_str()
            .and_then(|d| d.get(..4)?.parse().ok()),
        kind: kind(v),
        thumbs: thumbs(&v["images"]),
        ..Default::default()
    })
}

pub fn json_artist(v: &Value) -> Option<ArtistCard> {
    Some(ArtistCard {
        id: v["uri"].as_str()?.to_string(),
        name: text(&v["name"]),
        subtitle: "Artist".into(),
        thumbs: thumbs(&v["images"]),
    })
}

pub fn json_playlist(v: &Value) -> Option<PlaylistCard> {
    let count = v["items"]["total"]
        .as_u64()
        .or(v["tracks"]["total"].as_u64());
    Some(PlaylistCard {
        id: v["uri"].as_str()?.to_string(),
        title: text(&v["name"]),
        subtitle: [
            v["owner"]["display_name"].as_str().map(str::to_string),
            count.map(songs),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" • "),
        thumbs: thumbs(&v["images"]),
        ..Default::default()
    })
}

/// "12 songs"
pub fn songs(n: u64) -> String {
    format!("{n} song{}", if n == 1 { "" } else { "s" })
}

/// Any search result.
pub fn json_item(v: &Value) -> Option<Item> {
    match v["type"].as_str()? {
        "track" => json_track(v, None).map(Item::Track),
        "album" => json_album(v).map(Item::Album),
        "artist" => json_artist(v).map(Item::Artist),
        "playlist" => json_playlist(v).map(Item::Playlist),
        _ => None,
    }
}

pub fn json_album_page(v: &Value, tracks: Vec<Track>) -> Option<AlbumPage> {
    let card = json_album(v)?;
    let minutes = tracks.iter().filter_map(|t| t.duration_ms).sum::<u64>() / 60_000;
    Some(AlbumPage {
        summary: format!("{} • {minutes} minutes", songs(tracks.len() as u64)),
        explicit: tracks.iter().any(|t| t.explicit),
        playlist_id: Some(card.id.clone()),
        id: card.id,
        title: card.title,
        kind: card.kind,
        year: card.year,
        artists: card.artists,
        thumbs: card.thumbs,
        tracks,
        ..Default::default()
    })
}

// ---- the client protocol --------------------------------------------------------------------

/// `spotify:<kind>:<id>` from the raw id.
pub fn uri(kind: &str, gid: &[u8]) -> Option<String> {
    let id = SpotifyId::from_raw(gid).ok()?.to_base62().ok()?;
    Some(format!("spotify:{kind}:{id}"))
}

fn images(v: &[pb::Image]) -> Vec<Thumb> {
    use pb::image::Size;
    v.iter()
        .filter(|i| !i.file_id().is_empty())
        .map(|i| {
            let side = match (
                i.width(),
                i.size.unwrap_or_default().enum_value_or_default(),
            ) {
                (w, _) if w > 0 => w as u32,
                (_, Size::SMALL) => 64,
                (_, Size::DEFAULT) => 300,
                (_, Size::LARGE | Size::XLARGE) => 640,
            };
            let hex: String = i.file_id().iter().map(|b| format!("{b:02x}")).collect();
            Thumb {
                url: format!("https://i.scdn.co/image/{hex}"),
                width: side,
                height: side,
            }
        })
        .collect()
}

fn group(own: &[pb::Image], group: Option<&pb::ImageGroup>) -> Vec<Thumb> {
    match group.map(|g| images(&g.image)).filter(|v| !v.is_empty()) {
        Some(v) => v,
        None => images(own),
    }
}

pub fn portrait(a: &pb::Artist) -> Vec<Thumb> {
    group(&a.portrait, a.portrait_group.as_ref())
}

fn named(v: &[pb::Artist]) -> Vec<Named> {
    v.iter()
        .map(|a| Named {
            name: a.name().to_string(),
            id: uri("artist", a.gid()),
        })
        .collect()
}

pub fn track(id: &str, t: &pb::Track, country: &str) -> Option<Track> {
    let album = t.album.as_ref();
    let playable = std::iter::once(t)
        .chain(&t.alternative)
        .any(|t| !t.file.is_empty() && allowed(&t.restriction, country));
    Some(Track {
        video_id: id.to_string(),
        title: t.name.clone()?,
        artists: named(&t.artist),
        album: album.map(|a| Named {
            name: a.name().to_string(),
            id: uri("album", a.gid()),
        }),
        duration_ms: u64::try_from(t.duration()).ok().filter(|&d| d > 0),
        thumbs: album.map_or_else(Vec::new, |a| group(&a.cover, a.cover_group.as_ref())),
        explicit: t.explicit(),
        unavailable: !playable,
        ..Default::default()
    })
}

pub fn album(id: &str, a: &pb::Album) -> AlbumCard {
    use pb::album::Type;
    AlbumCard {
        id: id.to_string(),
        title: a.name().to_string(),
        artists: named(&a.artist),
        year: a.date.year.and_then(|y| u32::try_from(y).ok()),
        kind: match a.type_() {
            Type::SINGLE => AlbumKind::Single,
            Type::EP => AlbumKind::Ep,
            _ => AlbumKind::Album,
        },
        thumbs: group(&a.cover, a.cover_group.as_ref()),
        ..Default::default()
    }
}

pub fn artist(id: &str, a: &pb::Artist) -> ArtistCard {
    ArtistCard {
        id: id.to_string(),
        name: a.name().to_string(),
        subtitle: "Artist".into(),
        thumbs: portrait(a),
    }
}

/// Whether Premium may stream it in `country` ("GB"). Countries come as "GBUSDE…".
pub fn allowed(restrictions: &[pb::Restriction], country: &str) -> bool {
    use pb::restriction::Country_restriction::{CountriesAllowed, CountriesForbidden};
    let lists = |s: &str| {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .any(|c| c == country.as_bytes())
    };
    country.len() != 2
        || restrictions
            .iter()
            .filter(|r| {
                r.catalogue_str.is_empty() || r.catalogue_str.iter().any(|c| c == "premium")
            })
            .all(|r| match &r.country_restriction {
                Some(CountriesAllowed(s)) => lists(s),
                Some(CountriesForbidden(s)) => !lists(s),
                Some(_) | None => true,
            })
}

/// A biography or description without its links and markup.
pub fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut tag = false;
    for c in s.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => tag = false,
            c if !tag => out.push(c),
            _ => {}
        }
    }
    for (from, to) in [
        ("&quot;", "\""),
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&#x2F;", "/"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&amp;", "&"),
    ] {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn song() -> Value {
        json!({
            "type": "track", "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "name": "In the Night",
            "duration_ms": 235_000, "explicit": false,
            "artists": [{"name": "The Weeknd", "uri": "spotify:artist:1Xyo4u8uXC1ZmMpatF05PJ"}],
            "album": {"name": "Beauty Behind the Madness", "uri": "spotify:album:0P3oVJBFOv3TDXlYRhGL7s",
                "images": [{"url": "https://i.scdn.co/image/ab", "width": 300, "height": 300}]}
        })
    }

    #[test]
    fn a_song() {
        let t = json_track(&song(), None).unwrap();
        assert_eq!(t.video_id, "spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(t.artist_line(), "The Weeknd");
        assert_eq!(t.album.unwrap().name, "Beauty Behind the Madness");
        assert_eq!(t.duration_ms, Some(235_000));
        assert_eq!(t.thumbs[0].width, 300);
        assert!(!t.unavailable);
    }

    #[test]
    fn podcasts_are_left_out_and_own_files_greyed() {
        let mut v = song();
        v["type"] = json!("episode");
        assert!(json_track(&v, None).is_none());
        let mut v = song();
        v["is_local"] = json!(true);
        v["uri"] = json!("spotify:local:a:b:c:200");
        assert!(json_track(&v, None).unwrap().unavailable);
        assert!(json_track(&Value::Null, None).is_none());
    }

    #[test]
    fn playlists_count_their_songs() {
        let v = json!({"uri": "spotify:playlist:x", "name": "Mix", "images": null,
            "owner": {"display_name": "Someone"}, "items": {"total": 1}});
        assert_eq!(json_playlist(&v).unwrap().subtitle, "Someone • 1 song");
    }

    #[test]
    fn countries_decide_what_plays() {
        let rule = |allowed: bool, s: &str, catalogue: &str| {
            let mut r = pb::Restriction::new();
            if !catalogue.is_empty() {
                r.catalogue_str.push(catalogue.into());
            }
            if allowed {
                r.set_countries_allowed(s.into());
            } else {
                r.set_countries_forbidden(s.into());
            }
            [r]
        };
        assert!(allowed(&[], "GB"));
        assert!(allowed(&rule(true, "DEGB", "premium"), "GB"));
        assert!(!allowed(&rule(true, "DEUS", ""), "GB"));
        // "EG" + "BE" isn't GB.
        assert!(!allowed(&rule(true, "EGBE", ""), "GB"));
        assert!(!allowed(&rule(false, "GB", "premium"), "GB"));
        // A rule for free accounts doesn't matter.
        assert!(allowed(&rule(true, "", "free"), "GB"));
    }

    #[test]
    fn markup_goes() {
        assert_eq!(
            plain("By <a href=\"spotify:artist:1\">A &amp; B</a> isn&#39;t 1 > 0"),
            "By A & B isn't 1 > 0"
        );
    }

    #[test]
    fn ids_come_from_raw_bytes() {
        let id = SpotifyId::from_base62("4uLU6hMCjMI75M1A2tKUQC").unwrap();
        assert_eq!(
            uri("track", &id.to_raw()).unwrap(),
            "spotify:track:4uLU6hMCjMI75M1A2tKUQC"
        );
        assert_eq!(uri("track", &[1, 2]), None);
    }
}
