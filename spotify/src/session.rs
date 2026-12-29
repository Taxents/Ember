//! Spotify's own client protocol (librespot): where a song's file is and the key to it, and the
//! pages the Web API doesn't offer: radio, an artist's top songs, Spotify's own playlists.

use crate::vorbis::Vorbis;
use crate::{Spotify, map};
use librespot_core::authentication::Credentials;
use librespot_core::cdn_url::CdnUrl;
use librespot_core::config::SessionConfig;
use librespot_core::error::ErrorKind;
use librespot_core::{FileId, Session, SpotifyId, SpotifyUri};
use librespot_protocol::extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery};
use librespot_protocol::extension_kind::ExtensionKind;
use librespot_protocol::metadata as pb;
use librespot_protocol::metadata::audio_file::Format;
use librespot_protocol::playlist4_external::SelectedListContent;
use music_core::audio::source::Source;
use music_core::audio::stream::{Cancel, HttpStream};
use music_core::lyrics::{Lyrics, Timing, parse_lrc};
use music_core::yt::model::*;
use music_core::{Error, Result};
use protobuf::{EnumOrUnknown, Message, MessageFull};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(15);
/// Entries per metadata request.
const BATCH: usize = 100;
/// Songs whose key and file are remembered: playing one again asks for neither.
const KEPT: usize = 400;

/// What it takes to play a song.
#[derive(Clone, Copy)]
pub struct Found {
    file: FileId,
    key: [u8; 16],
    length_ms: Option<u64>,
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("spotify")
            .enable_all()
            .build()
            .expect("a runtime")
    })
}

fn failed(e: librespot_core::Error) -> Error {
    match e.kind {
        ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::Unavailable => {
            Error::Unavailable(format!("Spotify: {e}"))
        }
        _ => Error::Net(format!("Spotify: {e}")),
    }
}

/// Runs `f` to its end, but not for ever.
fn run<T>(f: impl Future<Output = Result<T, librespot_core::Error>>) -> Result<T> {
    runtime().block_on(async {
        match tokio::time::timeout(PATIENCE, f).await {
            Ok(r) => r.map_err(failed),
            Err(_) => Err(Error::Net("Spotify took too long".into())),
        }
    })
}

/// Connects and makes sure the account can play. Returns the session and what signs in the
/// next one.
pub fn connect(device: &str, credentials: Credentials) -> Result<(Session, Credentials)> {
    let _in = runtime().enter();
    let session = Session::new(
        SessionConfig {
            device_id: device.to_string(),
            ..Default::default()
        },
        None,
    );
    runtime().block_on(async {
        match tokio::time::timeout(PATIENCE, session.connect(credentials, false)).await {
            Ok(r) => r.map_err(failed)?,
            Err(_) => return Err(Error::Net("Spotify took too long".into())),
        }
        // The account's type follows on its own; without it, the first song will tell.
        for _ in 0..40 {
            if let Some(kind) = session.get_user_attribute("type") {
                if kind != "premium" {
                    session.shutdown();
                    return Err(Error::Unavailable(PREMIUM.into()));
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    })?;
    let next = Credentials {
        username: Some(session.username()),
        auth_type:
            librespot_protocol::authentication::AuthenticationType::AUTHENTICATION_STORED_SPOTIFY_CREDENTIALS,
        auth_data: session.auth_data(),
    };
    Ok((session, next))
}

pub const PREMIUM: &str = "Playing from Spotify needs Spotify Premium";

pub fn open(sp: &Spotify, id: &str, cancel: &Cancel) -> Result<(Box<dyn Source>, Option<u64>)> {
    let session = sp.session()?;
    let known = sp.keys.lock().unwrap().get(id).copied();
    let song = match known {
        Some(f) => f,
        None => {
            let f = run(locate(&session, id))?;
            let mut keys = sp.keys.lock().unwrap();
            if keys.len() >= KEPT {
                keys.clear();
            }
            keys.insert(id.to_string(), f);
            f
        }
    };
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let url = address(&session, song.file)?;
    // The address runs out after a while; the file stays the same.
    let refresh = Box::new(move || address(&session, song.file));
    let stream = HttpStream::open_with(url, None, refresh, cancel.clone())?;
    let src = Vorbis::open(stream, &song.key, song.length_ms).inspect_err(|_| {
        sp.keys.lock().unwrap().remove(id);
    })?;
    Ok((Box::new(src), song.length_ms))
}

/// Spotify's own lyrics, timed line by line where it has the times.
pub fn lyrics(session: &Session, id: &str) -> Result<Option<Lyrics>> {
    let bytes = run(async {
        let song = SpotifyId::from_base62(id.rsplit(':').next().unwrap_or_default())?;
        match session.spclient().get_lyrics(&song).await {
            Ok(b) => Ok(Some(b)),
            // A song without any.
            Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    })?;
    Ok(bytes
        .and_then(|b| serde_json::from_slice(&b).ok())
        .and_then(|v| read_lyrics(&v)))
}

fn read_lyrics(v: &serde_json::Value) -> Option<Lyrics> {
    let v = &v["lyrics"];
    let timed = v["syncType"] != "UNSYNCED";
    let mut text = String::new();
    for l in v["lines"].as_array()? {
        // A note stands for a stretch without singing.
        let words = l["words"].as_str().unwrap_or_default().replace('♪', "");
        let ms: u64 = l["startTimeMs"].as_str().and_then(|t| t.parse().ok())?;
        let (min, sec, cs) = (ms / 60_000, ms / 1000 % 60, ms / 10 % 100);
        text += &format!("[{min:02}:{sec:02}.{cs:02}]{words}\n");
    }
    let mut lines = parse_lrc(&text);
    if !timed {
        for l in &mut lines {
            (l.start, l.end) = (0, 0);
            for w in &mut l.words {
                (w.start, w.end) = (0, 0);
            }
        }
    }
    (!lines.is_empty()).then(|| Lyrics {
        lines,
        timing: if timed { Timing::Line } else { Timing::None },
        source: "Spotify".into(),
    })
}

fn address(session: &Session, file: FileId) -> Result<String> {
    let cdn = run(CdnUrl::new(file).resolve_audio(session))?;
    let urls = cdn.try_get_urls().map_err(failed)?;
    Ok(urls[0].to_string())
}

/// The song's best file and its key. A song gone from the shelf here may be there under
/// another id (another release of it).
async fn locate(session: &Session, id: &str) -> Result<Found, librespot_core::Error> {
    let uri = SpotifyUri::from_uri(id)?;
    let bytes = session.spclient().get_track_metadata(&uri).await?;
    let track = pb::Track::parse_from_bytes(&bytes)?;
    let country = session.country();
    let best = std::iter::once(&track)
        .chain(&track.alternative)
        .filter(|t| map::allowed(&t.restriction, &country))
        .find_map(|t| Some((SpotifyId::from_raw(t.gid()).ok()?, best_file(&t.file)?)));
    let Some((gid, file)) = best else {
        return Err(librespot_core::Error::unavailable(
            "this song can't be played where you are",
        ));
    };
    let key = match session.audio_key().request(gid, file).await {
        Ok(k) => k,
        // One lost packet shouldn't skip a song.
        Err(e) if e.kind == ErrorKind::DeadlineExceeded || e.kind == ErrorKind::Aborted => {
            session.audio_key().request(gid, file).await?
        }
        Err(e) => return Err(e),
    };
    Ok(Found {
        file,
        key: key.0,
        length_ms: u64::try_from(track.duration()).ok().filter(|&d| d > 0),
    })
}

fn best_file(files: &[pb::AudioFile]) -> Option<FileId> {
    [
        Format::OGG_VORBIS_320,
        Format::OGG_VORBIS_160,
        Format::OGG_VORBIS_96,
    ]
    .iter()
    .find_map(|f| files.iter().find(|x| x.format() == *f))
    .map(|f| FileId::from(f.file_id()))
}

/// Details of many songs, albums or artists at once, by uri. What isn't found is left out.
async fn details<M: MessageFull>(
    session: &Session,
    kind: ExtensionKind,
    uris: &[String],
) -> Result<HashMap<String, M>, librespot_core::Error> {
    let mut out = HashMap::with_capacity(uris.len());
    for uris in uris.chunks(BATCH) {
        let request = BatchedEntityRequest {
            entity_request: uris
                .iter()
                .map(|u| EntityRequest {
                    entity_uri: u.clone(),
                    query: vec![ExtensionQuery {
                        extension_kind: EnumOrUnknown::new(kind),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let reply = session.spclient().get_extended_metadata(request).await?;
        for e in reply
            .extended_metadata
            .into_iter()
            .flat_map(|a| a.extension_data)
        {
            if let Some(m) = e
                .extension_data
                .as_ref()
                .and_then(|d| M::parse_from_bytes(&d.value).ok())
            {
                out.insert(e.entity_uri, m);
            }
        }
    }
    Ok(out)
}

/// The songs at `uris`, in that order.
async fn songs(session: &Session, uris: &[String]) -> Result<Vec<Track>, librespot_core::Error> {
    let found: HashMap<String, pb::Track> = details(session, ExtensionKind::TRACK_V4, uris).await?;
    let country = session.country();
    Ok(uris
        .iter()
        .filter_map(|u| map::track(u, found.get(u)?, &country))
        .collect())
}

/// Spotify's radio for a song or an artist: the songs in its order, each once.
pub fn radio(session: &Session, seed: &str) -> Result<Vec<Track>> {
    let station = format!("spotify:station:{}", seed.trim_start_matches("spotify:"));
    run(async {
        let context = session.spclient().get_context(&station).await?;
        let mut seen = HashSet::new();
        let uris: Vec<String> = context
            .pages
            .iter()
            .flat_map(|p| &p.tracks)
            .map(|t| t.uri().to_string())
            .filter(|u| u.starts_with("spotify:track:") && seen.insert(u.clone()))
            .take(BATCH)
            .collect();
        songs(session, &uris).await
    })
}

pub fn artist(session: &Session, id: &str) -> Result<ArtistPage> {
    run(async {
        let one = [id.to_string()];
        let mut found: HashMap<String, pb::Artist> =
            details(session, ExtensionKind::ARTIST_V4, &one).await?;
        let a = found
            .remove(id)
            .ok_or_else(|| librespot_core::Error::not_found("no such artist"))?;
        let country = session.country();
        let top: Vec<String> = a
            .top_track
            .iter()
            .find(|t| t.country() == country)
            .or(a.top_track.first())
            .into_iter()
            .flat_map(|t| &t.track)
            .filter_map(|t| map::uri("track", t.gid()))
            .collect();
        // Each group is one release in its several editions: the first is the one shown.
        let ids = |groups: &[pb::AlbumGroup]| -> Vec<String> {
            groups
                .iter()
                .filter_map(|g| map::uri("album", g.album.first()?.gid()))
                .take(BATCH)
                .collect()
        };
        let (albums, singles) = (ids(&a.album_group), ids(&a.single_group));
        let related: Vec<String> = a
            .related
            .iter()
            .filter_map(|r| map::uri("artist", r.gid()))
            .take(20)
            .collect();
        let releases = [&albums[..], &singles].concat();
        let (top, releases, others) = tokio::join!(
            songs(session, &top),
            details::<pb::Album>(session, ExtensionKind::ALBUM_V4, &releases),
            details::<pb::Artist>(session, ExtensionKind::ARTIST_V4, &related),
        );
        // The page is worth showing with any of them missing.
        let (top, releases) = (top.unwrap_or_default(), releases.unwrap_or_default());
        let others = others.unwrap_or_default();
        let albums_of = |uris: &[String]| {
            let mut v: Vec<AlbumCard> = uris
                .iter()
                .filter_map(|u| Some(map::album(u, releases.get(u)?)))
                .collect();
            v.sort_by_key(|a| std::cmp::Reverse(a.year));
            v.into_iter().map(Item::Album).collect::<Vec<_>>()
        };
        let similar = related
            .iter()
            .filter_map(|u| Some(Item::Artist(map::artist(u, others.get(u)?))))
            .collect();
        let shelves = [
            ("Top songs", top.into_iter().map(Item::Track).collect()),
            ("Albums", albums_of(&albums)),
            ("Singles & EPs", albums_of(&singles)),
            ("Fans might also like", similar),
        ];
        let (radio, shuffle) = music_core::service::artist_watch(id);
        Ok(ArtistPage {
            id: id.to_string(),
            name: a.name().to_string(),
            description: a.biography.first().map(|b| map::plain(b.text())),
            thumbs: map::portrait(&a),
            channel_id: Some(id.to_string()),
            radio,
            shuffle,
            shelves: shelves
                .into_iter()
                .filter(|(_, items): &(&str, Vec<Item>)| !items.is_empty())
                .map(|(title, items)| Shelf {
                    title: title.into(),
                    items,
                    more: None,
                })
                .collect(),
            ..Default::default()
        })
    })
}

/// A playlist the Web API won't show (Spotify's own): `count` songs from `from`, and whether
/// there are more.
pub fn playlist(
    session: &Session,
    id: &str,
    from: usize,
    count: usize,
) -> Result<(SelectedListContent, Vec<Track>, bool)> {
    run(async {
        let plain = SpotifyId::from_base62(id.rsplit(':').next().unwrap_or_default())?;
        let bytes = session.spclient().get_playlist(&plain).await?;
        let list = SelectedListContent::parse_from_bytes(&bytes)?;
        let uris: Vec<String> = list
            .contents
            .items
            .iter()
            .map(|i| i.uri().to_string())
            .filter(|u| u.starts_with("spotify:track:"))
            .collect();
        let end = (from + count).min(uris.len());
        let tracks = songs(session, &uris[from.min(end)..end]).await?;
        Ok((list, tracks, end < uris.len()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lyrics_are_timed_by_line() {
        let line = |ms: &str, w: &str| serde_json::json!({"startTimeMs": ms, "words": w});
        let v = |sync: &str| {
            serde_json::json!({"lyrics": {"syncType": sync, "lines": [
                line("960", "All alone she was living"),
                line("61500", "♪"),
                line("70000", "In a world")]}})
        };
        let l = read_lyrics(&v("LINE_SYNCED")).unwrap();
        assert_eq!((l.lines.len(), l.timing), (2, Timing::Line));
        assert_eq!((l.lines[0].start, l.lines[1].start), (960, 70_000));
        // The song plays on without singing from there.
        assert_eq!(l.lines[0].end, 61_500);
        assert!(!read_lyrics(&v("UNSYNCED")).unwrap().synced());
        assert!(read_lyrics(&serde_json::json!({})).is_none());
    }
}
