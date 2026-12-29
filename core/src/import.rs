//! Playlists from elsewhere: a public Spotify, Deezer or Apple Music link, songs copied out of
//! Spotify, or a list as text, CSV, TSV or M3U. Gives what the songs are called; finding them on
//! YouTube Music is the app's part.

use crate::{Error, Result, net};
use serde_json::Value;

/// More songs than this aren't taken from one list (YouTube's own limit on a playlist).
pub const MOST: usize = 5000;

/// One song as the other service names it. `artists` is empty when a line of text didn't say
/// which part is which.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Song {
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub duration_ms: Option<u64>,
    /// A YouTube video id, when the list had one: nothing to look for.
    pub video_id: Option<String>,
    /// A copied Spotify song: only its id so far (see [`spotify_song`]).
    pub spotify: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct List {
    pub title: String,
    pub songs: Vec<Song>,
    /// The service shows only the first songs of a long playlist, and this one is cut short
    /// (or may be: Spotify doesn't say).
    pub cut: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    /// "playlist" or "album", and its id.
    Spotify(&'static str, String),
    Deezer(&'static str, String),
    /// The page's address.
    Apple(String),
}

/// The playlist or album on another service a link points to.
pub fn link(text: &str) -> Option<Link> {
    let t = text.trim();
    if t.contains(char::is_whitespace) {
        return None;
    }
    if let Some(rest) = t.strip_prefix("spotify:") {
        let (kind, id) = rest.split_once(':')?;
        return Some(Link::Spotify(kind_of(kind)?, plain_id(id)?));
    }
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .unwrap_or(t);
    let (host, path) = rest.split_once('/')?;
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // Links carry a language in front of the kind ("intl-de", "en").
    let kind_at = parts.iter().position(|p| kind_of(p).is_some())?;
    let kind = kind_of(parts[kind_at])?;
    let id = parts.get(kind_at + 1)?;
    match host.strip_prefix("www.").unwrap_or(host) {
        "open.spotify.com" => Some(Link::Spotify(kind, plain_id(id)?)),
        "deezer.com" => Some(Link::Deezer(kind, plain_id(id)?)),
        "music.apple.com" => {
            let ok = |c: char| c.is_ascii_alphanumeric() || "-_.%/".contains(c);
            path.chars()
                .all(ok)
                .then(|| Link::Apple(format!("https://music.apple.com/{path}")))
        }
        _ => None,
    }
}

fn kind_of(s: &str) -> Option<&'static str> {
    match s {
        "playlist" => Some("playlist"),
        "album" => Some("album"),
        _ => None,
    }
}

fn plain_id(s: &str) -> Option<String> {
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric())).then(|| s.to_string())
}

/// Reads the playlist from the service's public pages.
pub fn fetch(link: &Link) -> Result<List> {
    let list = match link {
        Link::Spotify(kind, id) => spotify(&spotify_entity(kind, id)?, kind),
        Link::Deezer(kind, id) => return deezer(kind, id),
        Link::Apple(url) => apple(&embedded(&page(url)?, "serialized-server-data")?),
    };
    if list.songs.is_empty() {
        return Err(Error::Unavailable("no songs in that link".into()));
    }
    Ok(list)
}

fn page(url: &str) -> Result<String> {
    let fail = |e: ureq::Error| Error::Net(e.to_string());
    let mut r = net::agent()
        .get(url)
        .header("User-Agent", net::BROWSER_UA)
        .header("Accept-Language", "en")
        .call()
        .map_err(fail)?;
    let status = r.status().as_u16();
    match status {
        200..300 => {}
        // Private, deleted, or never there: the link is at fault, not the network.
        400..429 => return Err(Error::Unavailable(format!("HTTP {status}"))),
        _ => {
            return Err(Error::Net(format!(
                "HTTP {status} from {}",
                net::short(url)
            )));
        }
    }
    let body = r.body_mut().with_config().limit(32 << 20).read_to_vec();
    Ok(String::from_utf8_lossy(&body.map_err(fail)?).into_owned())
}

/// The JSON a page carries in `<script id=…>`.
fn embedded(html: &str, id: &str) -> Result<Value> {
    let gone = || Error::Unavailable(format!("no {id} in the page"));
    let at = html
        .find(&format!("id=\"{id}\""))
        .or_else(|| html.find(&format!("id={id}")))
        .ok_or_else(gone)?;
    let body = &html[at..];
    let body = &body[body.find('>').ok_or_else(gone)? + 1..];
    let body = &body[..body.find("</script>").ok_or_else(gone)?];
    serde_json::from_str(body).map_err(|e| Error::Unavailable(format!("{id}: {e}")))
}

fn text(v: &Value) -> String {
    // Spotify joins artists with no-break spaces.
    let s = v.as_str().unwrap_or_default().replace('\u{a0}', " ");
    s.trim().to_string()
}

// ---- Spotify ------------------------------------------------------------------------------------

/// What Spotify's player for other websites says about a playlist, album or song.
fn spotify_entity(kind: &str, id: &str) -> Result<Value> {
    let html = page(&format!("https://open.spotify.com/embed/{kind}/{id}"))?;
    let mut v = embedded(&html, "__NEXT_DATA__")?;
    let e = v["props"]["pageProps"]["state"]["data"]["entity"].take();
    if e.is_null() {
        return Err(Error::Unavailable("Spotify doesn't show it".into()));
    }
    Ok(e)
}

/// That player lists at most this many songs, and not how many there are.
const SPOTIFY_SHOWS: usize = 100;

fn spotify(e: &Value, kind: &str) -> List {
    let title = text(&e["name"]);
    let songs: Vec<Song> = e["trackList"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| Song {
            title: text(&t["title"]),
            artists: text(&t["subtitle"])
                .split(", ")
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .collect(),
            album: if kind == "album" {
                title.clone()
            } else {
                String::new()
            },
            duration_ms: t["duration"].as_u64().filter(|&d| d > 0),
            ..Song::default()
        })
        .filter(|s| !s.title.is_empty())
        .collect();
    List {
        cut: songs.len() >= SPOTIFY_SHOWS,
        title,
        songs,
    }
}

/// The name, artists and length of a song copied out of Spotify.
pub fn spotify_song(id: &str) -> Result<Song> {
    let e = spotify_entity("track", id)?;
    let song = Song {
        title: text(&e["name"]),
        artists: names(&e["artists"]),
        duration_ms: e["duration"].as_u64().filter(|&d| d > 0),
        ..Song::default()
    };
    if song.title.is_empty() {
        return Err(Error::Unavailable("a song without a name".into()));
    }
    Ok(song)
}

fn names(v: &Value) -> Vec<String> {
    let all = v.as_array().into_iter().flatten();
    all.map(|a| text(&a["name"]))
        .filter(|n| !n.is_empty())
        .collect()
}

// ---- Deezer -------------------------------------------------------------------------------------

fn deezer(kind: &str, id: &str) -> Result<List> {
    let get = |path: &str| {
        let v = net::get_json(&format!("https://api.deezer.com/{kind}/{id}{path}"), &[])?;
        match v["error"]["message"].as_str() {
            Some(e) => Err(Error::Unavailable(e.to_string())),
            None => Ok(v),
        }
    };
    let title = text(&get("")?["title"]);
    let album = if kind == "album" { title.as_str() } else { "" };
    let mut songs: Vec<Song> = Vec::new();
    let mut at = 0;
    loop {
        let v = get(&format!("/tracks?limit=100&index={at}"))?;
        let got = v["data"].as_array().map_or(0, Vec::len);
        songs.extend(deezer_songs(&v, album));
        at += got;
        if got == 0 || v["next"].is_null() || at >= MOST {
            break;
        }
    }
    if songs.is_empty() {
        return Err(Error::Unavailable("no songs in that link".into()));
    }
    Ok(List {
        title,
        songs,
        cut: at >= MOST,
    })
}

fn deezer_songs(v: &Value, album: &str) -> Vec<Song> {
    let all = v["data"].as_array().into_iter().flatten();
    all.map(|t| Song {
        title: text(&t["title"]),
        artists: vec![text(&t["artist"]["name"])],
        album: match text(&t["album"]["title"]) {
            a if a.is_empty() => album.to_string(),
            a => a,
        },
        duration_ms: t["duration"].as_u64().filter(|&d| d > 0).map(|s| s * 1000),
        ..Song::default()
    })
    .filter(|s| !s.title.is_empty())
    .collect()
}

// ---- Apple Music --------------------------------------------------------------------------------

fn apple(v: &Value) -> List {
    let page = &v["data"][0]["data"];
    let mut list = List::default();
    let mut said = 0;
    for s in page["sections"].as_array().into_iter().flatten() {
        let items = s["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        match s["itemKind"].as_str() {
            Some("containerDetailHeaderLockup") => {
                list.title = text(&items.first().unwrap_or(&Value::Null)["title"]);
                let n = items.first().and_then(|h| h["trackCount"].as_u64());
                said = n.unwrap_or(0) as usize;
            }
            Some("trackLockup") => list.songs.extend(items.iter().map(|t| {
                let by = t["subtitleLinks"].as_array().into_iter().flatten();
                let mut artists: Vec<String> = by.map(|l| text(&l["title"])).collect();
                artists.retain(|a| !a.is_empty());
                if artists.is_empty() {
                    // An album's page names no artist on its songs, only over them.
                    artists.push(text(&t["artistName"]));
                }
                Song {
                    title: text(&t["title"]),
                    artists,
                    album: text(&t["tertiaryLinks"][0]["title"]),
                    duration_ms: t["duration"].as_u64().filter(|&d| d > 0),
                    ..Song::default()
                }
            })),
            _ => {}
        }
    }
    list.songs.retain(|s| !s.title.is_empty());
    list.cut = said > list.songs.len();
    list
}

// ---- text ---------------------------------------------------------------------------------------

/// The songs in a list of text: a CSV or TSV with a heading line, an M3U, or a song a line
/// ("The Weeknd - In the Night", or a Spotify or YouTube link to it).
pub fn read(text: &str) -> List {
    let text = text.trim_start_matches('\u{feff}').trim();
    let mut list = List::default();
    list.songs = if text.starts_with("#EXTM3U") || text.contains("#EXTINF:") {
        list.title = text
            .lines()
            .find_map(|l| l.strip_prefix("#PLAYLIST:"))
            .map(|t| t.trim().to_string())
            .unwrap_or_default();
        m3u(text)
    } else {
        table(text).unwrap_or_else(|| text.lines().filter_map(line).collect())
    };
    list.cut = list.songs.len() > MOST;
    list.songs.truncate(MOST);
    list
}

/// A file's bytes as text: UTF-8, or UTF-16 with its mark (Apple Music's "Export Playlist").
pub fn decode(b: &[u8]) -> String {
    let wide = |big: bool| {
        let (pairs, _) = b[2..].as_chunks::<2>();
        let units: Vec<u16> = pairs
            .iter()
            .map(|&c| match big {
                true => u16::from_be_bytes(c),
                false => u16::from_le_bytes(c),
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match b {
        [0xff, 0xfe, ..] => wide(false),
        [0xfe, 0xff, ..] => wide(true),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

fn m3u(text: &str) -> Vec<Song> {
    text.lines()
        .filter_map(|l| {
            let (secs, name) = l.trim().strip_prefix("#EXTINF:")?.split_once(',')?;
            let secs = secs.split_whitespace().next().unwrap_or("");
            let mut s = line(name)?;
            s.duration_ms = secs
                .parse::<f64>()
                .ok()
                .filter(|&s| s > 0.0)
                .map(|s| (s * 1000.0) as u64);
            Some(s)
        })
        .collect()
}

/// One line naming a song. Which side of the dash is the artist isn't known, so it's all kept as
/// the title.
fn line(l: &str) -> Option<Song> {
    let l = l.trim().trim_matches('"').trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let song = |id: &str| Song {
        spotify: plain_id(id),
        ..Song::default()
    };
    if let Some(id) = l.strip_prefix("spotify:track:") {
        return plain_id(id).map(|id| song(&id));
    }
    if l.contains("open.spotify.com/") {
        let id = l.split("/track/").nth(1)?;
        let id = id.split(['?', '#', '/']).next()?;
        return plain_id(id).map(|id| song(&id));
    }
    if l.starts_with("http") {
        return match crate::yt::uploads::pasted(l)? {
            crate::yt::uploads::Pasted::Video(id) => Some(Song {
                title: id.clone(),
                video_id: Some(id),
                ..Song::default()
            }),
            crate::yt::uploads::Pasted::Playlist(_) => None,
        };
    }
    // "12. " and "12) " in front, but not a title that is a number ("99 Problems").
    let rest = l.trim_start_matches(|c: char| c.is_ascii_digit());
    let title = match rest.strip_prefix(['.', ')']) {
        Some(r) if rest.len() < l.len() && r.starts_with(char::is_whitespace) => r.trim(),
        _ => l,
    };
    (!title.is_empty()).then(|| Song {
        title: title.into(),
        ..Song::default()
    })
}

/// The songs of a CSV or TSV whose first line names its columns; `None` when it doesn't.
fn table(text: &str) -> Option<Vec<Song>> {
    let first = text.lines().next()?;
    let by = ['\t', ';', ',']
        .into_iter()
        .max_by_key(|&d| (first.matches(d).count(), d == ','))?;
    let mut rows = cells(text, by).into_iter();
    let head: Vec<String> = rows
        .next()?
        .iter()
        .map(|h| h.trim().to_lowercase())
        .collect();
    let col = |names: &[&str]| names.iter().find_map(|n| head.iter().position(|h| h == n));
    let title = col(&[
        "track name",
        "song name",
        "track title",
        "song title",
        "title",
        "track",
        "song",
        "name",
    ]);
    let artist = col(&[
        "artist name(s)",
        "artist names",
        "artist name",
        "artists",
        "artist",
        "track artist",
        "creator",
    ]);
    let video = col(&["video id", "videoid", "youtube id"]);
    // "Song" or "Name" alone could be any line of text: two known columns make it a table.
    if video.is_none() && (title.is_none() || artist.is_none()) {
        return None;
    }
    let album = col(&["album name", "album title", "album"]);
    let uri = col(&["track uri", "spotify uri", "uri", "spotify id"]);
    let ms = col(&[
        "duration (ms)",
        "track duration (ms)",
        "duration_ms",
        "duration ms",
    ]);
    let time = col(&["duration", "time", "length", "total time"]);
    let songs = rows
        .filter_map(|r| {
            let at = |i: Option<usize>| i.and_then(|i| r.get(i)).map_or("", |s| s.trim());
            let video_id = Some(at(video)).filter(|v| v.len() == 11);
            let named = at(title);
            if named.is_empty() && video_id.is_none() && at(uri).is_empty() {
                return None;
            }
            let artists = at(artist).split([',', ';']);
            Some(Song {
                title: match (named, video_id) {
                    ("", Some(v)) => v.into(),
                    (t, _) => t.into(),
                },
                artists: artists
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .collect(),
                album: at(album).into(),
                duration_ms: at(ms).parse().ok().or_else(|| length(at(time))),
                video_id: video_id.map(str::to_string),
                spotify: if named.is_empty() {
                    line(at(uri)).and_then(|s| s.spotify)
                } else {
                    None
                },
            })
        })
        .collect();
    Some(songs)
}

/// "3:45", "1:02:03", or seconds.
fn length(s: &str) -> Option<u64> {
    let mut secs = 0u64;
    for p in s.split(':') {
        secs = secs.checked_mul(60)?.checked_add(p.trim().parse().ok()?)?;
    }
    // More than a day is some other unit.
    (1..86_400).contains(&secs).then_some(secs * 1000)
}

/// The cells of a table; a quoted cell may hold the separator, line breaks and "" for a quote.
fn cells(text: &str, by: char) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut cell) = (Vec::new(), Vec::new(), String::new());
    let mut quoted = false;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' if quoted && it.peek() == Some(&'"') => {
                it.next();
                cell.push('"');
            }
            '"' if quoted => quoted = false,
            // Only at the start of a cell: 12" is inches.
            '"' if cell.is_empty() => quoted = true,
            c if quoted => cell.push(c),
            c if c == by => row.push(std::mem::take(&mut cell)),
            // One of a pair, or a line's whole end (Apple Music's export).
            '\r' if it.peek() == Some(&'\n') => {}
            '\n' | '\r' => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            c => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn links_of_every_shape() {
        let sp = |k, id: &str| Some(Link::Spotify(k, id.into()));
        let id = "37i9dQZF1DXcBWIGoYBM5M";
        for t in [
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc",
            "open.spotify.com/intl-de/playlist/37i9dQZF1DXcBWIGoYBM5M",
            " spotify:playlist:37i9dQZF1DXcBWIGoYBM5M ",
        ] {
            assert_eq!(link(t), sp("playlist", id), "{t}");
        }
        assert_eq!(
            link("https://www.deezer.com/en/album/123"),
            Some(Link::Deezer("album", "123".into()))
        );
        assert_eq!(
            link("https://music.apple.com/us/playlist/todays-hits/pl.f4d1?l=en"),
            Some(Link::Apple(
                "https://music.apple.com/us/playlist/todays-hits/pl.f4d1".into()
            ))
        );
        for t in [
            "https://open.spotify.com/track/0VjIjW4GlUZAMYd2vXMi3b",
            "https://evil.example/playlist/37i9dQZF1DXcBWIGoYBM5M",
            "https://open.spotify.com.evil.example/playlist/1",
            "https://open.spotify.com/playlist/../x",
            "The Weeknd - playlist/one",
            "in the night",
            "",
        ] {
            assert_eq!(link(t), None, "{t}");
        }
    }

    #[test]
    fn spotify_playlists_say_when_they_may_be_cut() {
        let t = json!({"title": "Popular", "subtitle": "The Weeknd,\u{a0}Playboi Carti",
            "duration": 215000});
        let l = spotify(&json!({"name": "Mine", "trackList": [t]}), "playlist");
        assert_eq!((l.title.as_str(), l.cut), ("Mine", false));
        assert_eq!(l.songs[0].artists, ["The Weeknd", "Playboi Carti"]);
        assert_eq!(l.songs[0].duration_ms, Some(215000));
        let full = spotify(&json!({"name": "", "trackList": vec![t; 100]}), "playlist");
        assert!(full.cut);
    }

    #[test]
    fn apple_and_deezer_songs() {
        let v = json!({"data": [{"data": {"sections": [
            {"itemKind": "containerDetailHeaderLockup",
             "items": [{"title": "Hits", "trackCount": 3}]},
            {"itemKind": "trackLockup", "items": [
                {"title": "In the Night", "duration": 235000, "artistName": "The Weeknd",
                 "subtitleLinks": [{"title": "The Weeknd"}],
                 "tertiaryLinks": [{"title": "Beauty Behind the Madness"}]},
                {"title": "Alone", "duration": 1000, "artistName": "Someone"}]}]}}]});
        let l = apple(&v);
        assert_eq!((l.title.as_str(), l.songs.len(), l.cut), ("Hits", 2, true));
        assert_eq!(l.songs[0].album, "Beauty Behind the Madness");
        assert_eq!(l.songs[1].artists, ["Someone"]);
        let d = json!({"data": [{"title": "One", "duration": 200,
            "artist": {"name": "A"}, "album": {"title": "B"}}]});
        assert_eq!(deezer_songs(&d, "")[0].duration_ms, Some(200_000));
    }

    #[test]
    fn json_in_a_page() {
        let p = r#"<p></p><script type="application/json" id="x">{"a":1}</script><b>"#;
        assert_eq!(embedded(p, "x").unwrap()["a"], 1);
        assert!(embedded(p, "y").is_err());
    }

    #[test]
    fn a_csv_with_quotes() {
        let l = read(
            "\u{feff}Track URI,Track Name,Album Name,Artist Name(s),Duration (ms)\r\n\
             spotify:track:1,\"Me, \"\"Myself\"\"\nand I\",Al,\"A;B\",61000\r\n\
             spotify:track:2,12\" Mix,,C,\r\n",
        );
        assert_eq!(l.songs.len(), 2);
        assert_eq!(l.songs[0].title, "Me, \"Myself\"\nand I");
        assert_eq!(l.songs[0].artists, ["A", "B"]);
        assert_eq!(l.songs[0].duration_ms, Some(61_000));
        assert_eq!(l.songs[1].title, "12\" Mix");
    }

    #[test]
    fn apple_musics_export_and_youtubes() {
        let mut b = vec![0xff, 0xfe];
        for u in "Name\tArtist\tAlbum\tTime\rStarboy\tThe Weeknd\tStarboy\t230\r".encode_utf16() {
            b.extend(u.to_le_bytes());
        }
        let l = read(&decode(&b));
        assert_eq!(l.songs.len(), 1);
        assert_eq!(l.songs[0].duration_ms, Some(230_000));
        let l = read("Video ID,Playlist Video Creation Timestamp\n4NRXx6U8ABQ,2024\n");
        assert_eq!(l.songs[0].video_id.as_deref(), Some("4NRXx6U8ABQ"));
    }

    #[test]
    fn a_song_a_line() {
        let l = read(
            "1. The Weeknd - In the Night\n\n99 Problems\n2) Starboy, The Weeknd\n\
             https://open.spotify.com/track/0VjIjW4GlUZAMYd2vXMi3b?si=1\n\
             https://youtu.be/4NRXx6U8ABQ\nhttps://example.com/x\n",
        );
        let t: Vec<&str> = l.songs.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            t,
            [
                "The Weeknd - In the Night",
                "99 Problems",
                "Starboy, The Weeknd",
                "",
                "4NRXx6U8ABQ"
            ]
        );
        assert_eq!(
            l.songs[3].spotify.as_deref(),
            Some("0VjIjW4GlUZAMYd2vXMi3b")
        );
        assert!(l.songs[4].video_id.is_some());
    }

    #[test]
    fn an_m3u() {
        let l = read(
            "#EXTM3U\n#PLAYLIST:Night drive\n#EXTINF:235,The Weeknd - In the Night\nC:\\a.mp3\n\
             #EXTINF:-1,Radio\nb.mp3",
        );
        assert_eq!((l.title.as_str(), l.songs.len()), ("Night drive", 2));
        assert_eq!(l.songs[0].duration_ms, Some(235_000));
        assert_eq!(l.songs[1].duration_ms, None);
    }

    /// Reads real public playlists: `cargo test -p music-core --lib import -- --ignored`.
    #[test]
    #[ignore = "uses the network"]
    fn live_links() {
        for t in [
            "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M",
            "https://open.spotify.com/album/4yP0hdKOZPNshxUOjY0cZj",
            "https://www.deezer.com/en/playlist/1771076742",
            "https://music.apple.com/us/playlist/todays-hits/pl.f4d106fed2bd41149aaacabb233eb5eb",
        ] {
            let l = fetch(&link(t).unwrap()).unwrap();
            println!(
                "{} | {} songs, cut {} | {:?}",
                l.title,
                l.songs.len(),
                l.cut,
                l.songs[0]
            );
            assert!(l.songs.len() >= 10 && !l.title.is_empty());
            assert!(l.songs.iter().all(|s| !s.artists.is_empty()));
        }
        assert_eq!(
            spotify_song("0VjIjW4GlUZAMYd2vXMi3b").unwrap().artists,
            ["The Weeknd"]
        );
    }
}
