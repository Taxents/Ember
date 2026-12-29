//! Calls to Spotify's Web API.

use music_core::{Error, net};
use serde_json::Value;
use std::time::Duration;

const BASE: &str = "https://api.spotify.com/v1";
/// Waits this long at most when Spotify says to slow down; longer is an error to show.
const WAIT: u64 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

pub struct Call {
    method: Method,
    url: String,
    body: Option<Value>,
}

pub enum Failed {
    /// The token has run out or was withdrawn: a fresh one may do.
    Stale,
    Error(Error),
}

impl From<Failed> for Error {
    fn from(f: Failed) -> Error {
        match f {
            Failed::Stale => Error::Unavailable("Spotify refused the sign-in".into()),
            Failed::Error(e) => e,
        }
    }
}

impl Call {
    /// `path`: "/me/…", or the whole address a page of results gave for the next one.
    pub fn new(method: Method, path: &str) -> Call {
        Call {
            method,
            url: if path.starts_with('/') {
                format!("{BASE}{path}")
            } else {
                path.to_string()
            },
            body: None,
        }
    }

    pub fn body(mut self, v: Value) -> Call {
        self.body = Some(v);
        self
    }

    pub fn send(&self, token: &str) -> Result<Value, Failed> {
        // The token goes to Spotify and nowhere else, whatever a page says comes next.
        if !self.url.starts_with(&format!("{BASE}/")) {
            return Err(Failed::Error(Error::Unavailable(
                "not Spotify's API".into(),
            )));
        }
        let mut waited = false;
        loop {
            let (status, wait, v) = self.once(token).map_err(Failed::Error)?;
            match status {
                200..=299 => return Ok(v),
                401 => return Err(Failed::Stale),
                429 if !waited && wait <= WAIT && v["error"]["reason"] != "QUOTA_EXCEEDED" => {
                    waited = true;
                    std::thread::sleep(Duration::from_secs(wait));
                }
                // Something wrong on their side often isn't a moment later.
                500..=599 if !waited && self.method == Method::Get => {
                    waited = true;
                    std::thread::sleep(Duration::from_millis(400));
                }
                _ => return Err(Failed::Error(refused(status, &v))),
            }
        }
    }

    fn once(&self, token: &str) -> music_core::Result<(u16, u64, Value)> {
        let net = |e: ureq::Error| Error::Net(e.to_string());
        let a = net::agent();
        let auth = format!("Bearer {token}");
        let body = self.body.as_ref().map(Value::to_string);
        let mut r = match self.method {
            Method::Get => a.get(&self.url).header("Authorization", &auth).call(),
            Method::Delete => {
                let r = a.delete(&self.url).header("Authorization", &auth);
                match body {
                    Some(b) => r
                        .header("Content-Type", "application/json")
                        .force_send_body()
                        .send(b),
                    None => r.call(),
                }
            }
            Method::Post | Method::Put => {
                let r = match self.method {
                    Method::Post => a.post(&self.url),
                    _ => a.put(&self.url),
                };
                r.header("Authorization", &auth)
                    .header("Content-Type", "application/json")
                    .send(body.unwrap_or_default())
            }
        }
        .map_err(net)?;
        let status = r.status().as_u16();
        let wait = r
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok()?.parse().ok())
            .unwrap_or(1);
        let bytes = r
            .body_mut()
            .with_config()
            .limit(16 << 20)
            .read_to_vec()
            .map_err(net)?;
        // Many writes answer with nothing.
        Ok((
            status,
            wait,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        ))
    }
}

fn refused(status: u16, v: &Value) -> Error {
    let said = v["error"]["message"].as_str().unwrap_or_default();
    match status {
        429 => Error::Net("Spotify is limiting requests: try again in a while".into()),
        403 if said.is_empty() || said.contains("not registered") => Error::Unavailable(
            "This Spotify account hasn’t been added to the app behind that Client ID".into(),
        ),
        400..=499 => Error::Unavailable(format!("Spotify: {said} (HTTP {status})")),
        _ => Error::Net(format!("Spotify: HTTP {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_only_goes_to_spotify() {
        for url in [
            "https://evil.example/v1/me",
            "https://api.spotify.com.evil.example/v1/",
        ] {
            assert!(matches!(
                Call::new(Method::Get, url).send("t"),
                Err(Failed::Error(Error::Unavailable(_)))
            ));
        }
        assert_eq!(
            Call::new(Method::Get, "/me").url,
            "https://api.spotify.com/v1/me"
        );
    }
}
