//! Signing in, in the person's own browser (OAuth with PKCE: no secret, and Ember never sees
//! the password). Spotify wants two approvals: one for the library, under a personal Client ID,
//! and one for playing, under Spotify's own desktop app. The second page follows the first in
//! the same tab.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use music_core::audio::stream::Cancel;
use music_core::{Error, Result, net, paths};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// What a personal app registers, exactly.
pub const REDIRECT: &str = "http://127.0.0.1:5588/login";
const PORT: u16 = 5588;
/// Spotify's desktop app: the only client whose sign-in may stream.
const DESKTOP: &str = "65b708073fc0480ea92a077233ca87bd";
/// The library, and its web player with what steers it.
const LIBRARY_SCOPES: &str = "streaming user-read-email user-read-private \
     user-modify-playback-state user-read-playback-state \
     user-library-read user-library-modify playlist-read-private \
     playlist-read-collaborative playlist-modify-private playlist-modify-public \
     user-follow-read user-follow-modify user-read-recently-played user-top-read";
const PLAY_SCOPES: &str = "streaming";
/// Someone finding their password, or an app to approve on their phone.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
/// Refreshed this long before it runs out.
const MARGIN: u64 = 120;

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub access: String,
    refresh: String,
    /// Unix seconds.
    expires: u64,
}

impl Tokens {
    pub fn fresh(&self) -> bool {
        paths::unix_now() + MARGIN < self.expires
    }

    fn parse(v: &Value, old_refresh: Option<&str>) -> Option<Tokens> {
        Some(Tokens {
            access: v["access_token"].as_str()?.to_string(),
            // A refresh may keep the old one.
            refresh: v["refresh_token"].as_str().or(old_refresh)?.to_string(),
            expires: paths::unix_now() + v["expires_in"].as_u64().unwrap_or(3600),
        })
    }
}

pub enum Refreshed {
    Ok(Tokens),
    /// Withdrawn (removed in the account's settings, or too old): sign in again.
    Gone,
    Failed(Error),
}

pub fn refresh(client_id: &str, t: &Tokens) -> Refreshed {
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", &t.refresh),
        ("client_id", client_id),
    ];
    match token(&form) {
        Ok((200, v)) => match Tokens::parse(&v, Some(&t.refresh)) {
            Some(t) => Refreshed::Ok(t),
            None => Refreshed::Failed(Error::Net("Spotify's reply had no token".into())),
        },
        Ok((400 | 401, v)) if v["error"] == "invalid_grant" => Refreshed::Gone,
        Ok((code, v)) => Refreshed::Failed(refused(code, &v)),
        Err(e) => Refreshed::Failed(e),
    }
}

/// A personal app's Client ID: 32 hex digits.
pub fn is_client_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Both approvals. `ready` gets the library's token and playing's, connects, and its answer is
/// what the browser's last page says.
pub fn sign_in(
    client_id: &str,
    open: &dyn Fn(&str),
    cancel: &Cancel,
    ready: impl FnOnce(Tokens, Tokens) -> Result<()>,
) -> Result<()> {
    // Bound first: an approval must have somewhere to come back to.
    let listener = TcpListener::bind(("127.0.0.1", PORT))
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
        .map_err(|e| Error::Unavailable(format!("port {PORT} is in use ({e})")))?;
    let library = Approval::new(client_id, LIBRARY_SCOPES)?;
    let play = Approval::new(DESKTOP, PLAY_SCOPES)?;
    open(&library.url());

    let (code, mut tab) = library.wait(&listener, cancel)?;
    let library = match library.exchange(&code) {
        Ok(t) => t,
        Err(e) => return Err(tell(&mut tab, e)),
    };
    let _ = write!(
        tab,
        "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        play.url()
    );
    drop(tab);

    let (code, mut tab) = play.wait(&listener, cancel)?;
    match play.exchange(&code).and_then(|play| ready(library, play)) {
        Ok(()) => {
            answer(&mut tab, "You’re signed in", "Go back to Ember.");
            Ok(())
        }
        Err(e) => Err(tell(&mut tab, e)),
    }
}

/// One page of Spotify's to approve on, and what its answer must carry.
struct Approval<'a> {
    client: &'a str,
    scopes: &'a str,
    verifier: String,
    state: String,
}

impl<'a> Approval<'a> {
    fn new(client: &'a str, scopes: &'a str) -> Result<Self> {
        Ok(Approval {
            client,
            scopes,
            verifier: random(48)?,
            state: random(16)?,
        })
    }

    fn url(&self) -> String {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&self.verifier));
        format!(
            "https://accounts.spotify.com/authorize?response_type=code&client_id={}&scope={}\
             &redirect_uri={}&state={}&code_challenge_method=S256&code_challenge={challenge}",
            self.client,
            enc(self.scopes),
            enc(REDIRECT),
            self.state,
        )
    }

    /// The browser coming back: the code, and the tab waiting for a page.
    fn wait(&self, l: &TcpListener, cancel: &Cancel) -> Result<(String, TcpStream)> {
        let until = Instant::now() + PATIENCE;
        while Instant::now() < until {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let Ok((mut tab, _)) = l.accept() else {
                std::thread::sleep(Duration::from_millis(80));
                continue;
            };
            let Some(query) = asked(&mut tab) else {
                // The tab's icon, or something else on this PC knocking.
                let _ = tab.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            };
            if param(&query, "state").as_deref() != Some(self.state.as_str()) {
                answer(
                    &mut tab,
                    "This page is out of date",
                    "Start again from Ember.",
                );
                continue;
            }
            if let Some(code) = param(&query, "code") {
                return Ok((code, tab));
            }
            answer(&mut tab, "Not signed in", "Go back to Ember to try again.");
            return Err(Error::Cancelled);
        }
        Err(Error::Cancelled)
    }

    fn exchange(&self, code: &str) -> Result<Tokens> {
        let (status, v) = token(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT),
            ("client_id", self.client),
            ("code_verifier", &self.verifier),
        ])?;
        (status == 200)
            .then(|| Tokens::parse(&v, None))
            .flatten()
            .ok_or_else(|| refused(status, &v))
    }
}

fn token(form: &[(&str, &str)]) -> Result<(u16, Value)> {
    let mut r = net::agent()
        .post("https://accounts.spotify.com/api/token")
        .send_form(form.iter().copied())
        .map_err(|e| Error::Net(e.to_string()))?;
    let status = r.status().as_u16();
    let body = r
        .body_mut()
        .read_to_vec()
        .map_err(|e| Error::Net(e.to_string()))?;
    Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
}

fn refused(status: u16, v: &Value) -> Error {
    let why = v["error_description"].as_str().or(v["error"].as_str());
    Error::Unavailable(format!(
        "Spotify refused the sign-in ({})",
        why.map_or_else(|| format!("HTTP {status}"), str::to_string)
    ))
}

/// The query of a `GET /login?…`; `None` for anything else.
fn asked(tab: &mut TcpStream) -> Option<String> {
    tab.set_nonblocking(false).ok()?;
    tab.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let mut line = String::new();
    let mut r = BufReader::new(tab.take(16 * 1024));
    r.read_line(&mut line).ok()?;
    // The rest of the request, so closing doesn't cut the reply off.
    let mut rest = String::new();
    while r.read_line(&mut rest).is_ok_and(|n| n > 2) {
        rest.clear();
    }
    Some(
        line.strip_prefix("GET /login?")?
            .split(' ')
            .next()?
            .to_string(),
    )
}

/// A query's value, decoded.
fn param(query: &str, name: &str) -> Option<String> {
    let v = query
        .split('&')
        .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))?;
    let mut out = Vec::with_capacity(v.len());
    let mut b = v.bytes();
    while let Some(c) = b.next() {
        out.push(match c {
            b'+' => b' ',
            b'%' => {
                let hex = [b.next()?, b.next()?];
                u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?
            }
            c => c,
        });
    }
    String::from_utf8(out).ok()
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

fn random(bytes: usize) -> Result<String> {
    let mut b = vec![0; bytes];
    getrandom::fill(&mut b).map_err(|e| Error::Unavailable(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

/// Says what went wrong in the tab too, and hands the error on.
fn tell(tab: &mut TcpStream, e: Error) -> Error {
    let why = match &e {
        Error::Unavailable(s) => s.clone(),
        e => e.to_string(),
    };
    answer(tab, "Not signed in", &why);
    e
}

fn answer(tab: &mut TcpStream, title: &str, text: &str) {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    let page = format!(
        "<!doctype html><meta charset=utf-8><title>Ember</title><style>body{{margin:0;height:\
         100vh;display:grid;place-content:center;text-align:center;background:#14100d;\
         color:#f1e5d2;font:16px system-ui}}h1{{font-size:28px;margin:0 0 8px}}p{{margin:0;\
         color:#b8a58d}}</style><h1>{title}</h1><p>{text}</p>"
    );
    let _ = write!(
        tab,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{page}",
        page.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_id_is_32_hex_digits() {
        assert!(is_client_id(DESKTOP));
        assert!(!is_client_id("65b708073fc0480ea92a077233ca87b"));
        assert!(!is_client_id("65b708073fc0480ea92a077233ca87bz"));
        assert!(!is_client_id(""));
    }

    #[test]
    fn values_survive_a_query() {
        let v = "a b/ç&=+%";
        assert_eq!(param(&format!("x=1&code={}", enc(v)), "code").unwrap(), v);
        assert_eq!(param("code=a+b", "code").unwrap(), "a b");
        assert_eq!(param("xcode=1", "code"), None);
        assert_eq!(param("code=%4", "code"), None);
    }

    #[test]
    fn the_browser_comes_back_with_a_code() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let addr = l.local_addr().unwrap();
        let a = Approval::new(DESKTOP, PLAY_SCOPES).unwrap();
        let state = a.state.clone();
        let browser = std::thread::spawn(move || {
            let get = |path: String| {
                let mut s = TcpStream::connect(addr).unwrap();
                write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
                out
            };
            // Neither an icon nor someone else's answer counts.
            assert!(get("/favicon.ico".into()).starts_with("HTTP/1.1 404"));
            assert!(get("/login?code=bad&state=other".into()).contains("out of date"));
            get(format!("/login?code=good&state={state}"))
        });
        let (code, mut tab) = a.wait(&l, &Cancel::new()).unwrap();
        assert_eq!(code, "good");
        answer(&mut tab, "Done", "<b>");
        drop(tab);
        assert!(browser.join().unwrap().contains("&lt;b>"));
    }

    #[test]
    fn cancelling_stops_the_wait() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let c = Cancel::new();
        c.cancel();
        let a = Approval::new(DESKTOP, PLAY_SCOPES).unwrap();
        assert!(matches!(a.wait(&l, &c), Err(Error::Cancelled)));
    }
}
