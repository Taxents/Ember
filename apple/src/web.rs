//! Calls to Apple Music's API, as its web player makes them.

use crate::token;
use music_core::{Error, Result, net};
use serde_json::Value;
use std::time::Duration;

const BASE: &str = "https://amp-api.music.apple.com";
const SITE: &str = "https://music.apple.com";
/// Tries again after these when Apple says there were too many requests.
const WAITS: [u64; 2] = [1, 3];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

pub enum Failed {
    /// The person's own sign-in isn't accepted (any more).
    SignedOut,
    NotFound,
    Error(Error),
}

impl From<Error> for Failed {
    fn from(e: Error) -> Self {
        Failed::Error(e)
    }
}

impl From<Failed> for Error {
    fn from(f: Failed) -> Error {
        match f {
            Failed::SignedOut => Error::Unavailable("Apple Music signed you out".into()),
            Failed::NotFound => Error::Unavailable("not on Apple Music".into()),
            Failed::Error(e) => e,
        }
    }
}

/// `path`: "/v1/…", as given or as a page of results names the next one.
pub fn call(
    method: Method,
    path: &str,
    body: Option<&Value>,
    user: &str,
) -> std::result::Result<Value, Failed> {
    // What signs the person in goes to Apple and nowhere else.
    if !path.starts_with("/v1/") {
        return Err(Error::Unavailable("not Apple's API".into()).into());
    }
    let url = format!("{BASE}{path}");
    let mut key = token::get(None)?;
    let (mut renewed, mut waits) = (false, WAITS.iter());
    loop {
        let (status, v) = once(method, &url, body, &key, user)?;
        match status {
            200..=299 => return Ok(v),
            401 if !renewed => {
                renewed = true;
                key = token::get(Some(&key))?;
            }
            401 | 403 => return Err(Failed::SignedOut),
            404 => return Err(Failed::NotFound),
            429 => match waits.next() {
                Some(&s) => std::thread::sleep(Duration::from_secs(s)),
                None => {
                    return Err(Error::Net("Apple Music is limiting requests".into()).into());
                }
            },
            500.. => return Err(Error::Net(format!("Apple Music: HTTP {status}")).into()),
            _ => {
                let why = v["errors"][0]["detail"].as_str().unwrap_or("refused");
                return Err(
                    Error::Unavailable(format!("Apple Music: {why} (HTTP {status})")).into(),
                );
            }
        }
    }
}

fn once(
    method: Method,
    url: &str,
    body: Option<&Value>,
    key: &str,
    user: &str,
) -> Result<(u16, Value)> {
    let failed = |e: ureq::Error| Error::Net(e.to_string());
    let auth = format!("Bearer {key}");
    let headers = [
        ("Authorization", auth.as_str()),
        ("Music-User-Token", user),
        ("Origin", SITE),
        ("Referer", "https://music.apple.com/"),
        ("User-Agent", net::BROWSER_UA),
    ];
    let a = net::agent();
    let mut r = match method {
        Method::Get | Method::Delete => {
            let mut r = if method == Method::Get {
                a.get(url)
            } else {
                a.delete(url)
            };
            for (k, v) in headers {
                r = r.header(k, v);
            }
            r.call()
        }
        Method::Post | Method::Put => {
            let mut r = if method == Method::Post {
                a.post(url)
            } else {
                a.put(url)
            };
            for (k, v) in headers {
                r = r.header(k, v);
            }
            match body {
                Some(b) => r
                    .header("Content-Type", "application/json")
                    .send(b.to_string()),
                None => r.send_empty(),
            }
        }
    }
    .map_err(failed)?;
    let status = r.status().as_u16();
    let bytes = r
        .body_mut()
        .with_config()
        .limit(16 << 20)
        .read_to_vec()
        .map_err(failed)?;
    // Many writes answer with nothing.
    Ok((status, serde_json::from_slice(&bytes).unwrap_or_default()))
}

/// Percent-encodes a query value.
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out += &format!("%{b:02X}"),
        }
    }
    out
}
