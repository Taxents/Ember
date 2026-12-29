//! The key Apple's API wants from an app. Ember has none of its own (that takes a paid Apple
//! developer account): it uses the one Apple's web player carries, which is good for some
//! seventy days and only from an `apple.com` page.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use music_core::{Error, Result, net, paths};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

const SITE: &str = "https://music.apple.com";
const FILE: &str = "apple-key.json";
/// Replaced this long before it runs out.
const MARGIN: u64 = 3 * 86_400;

#[derive(Clone, Serialize, Deserialize)]
struct Key {
    token: String,
    expires: u64,
}

static KEY: Mutex<Option<Key>> = Mutex::new(None);

/// The key; `refused`: Apple turned this one away, so look for another.
pub fn get(refused: Option<&str>) -> Result<String> {
    let mut k = KEY.lock().unwrap();
    let path = paths::cache_dir().join(FILE);
    if k.is_none() {
        *k = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
    }
    let good =
        |k: &Key| k.expires > paths::unix_now() + MARGIN && refused.is_none_or(|r| r != k.token);
    if let Some(k) = k.as_ref().filter(|k| good(k)) {
        return Ok(k.token.clone());
    }
    let new = fetch()?;
    if refused == Some(new.token.as_str()) {
        return Err(Error::Unavailable("Apple Music turned Ember away".into()));
    }
    if let Ok(b) = serde_json::to_vec(&new) {
        let _ = paths::write_atomic(&path, &b);
    }
    let token = new.token.clone();
    *k = Some(new);
    Ok(token)
}

fn fetch() -> Result<Key> {
    let page = text(&format!("{SITE}/us/browse"))?;
    let script = script(&page).ok_or_else(|| changed("no script on its page"))?;
    find(&text(&format!("{SITE}{script}"))?).ok_or_else(|| changed("no key in its script"))
}

fn changed(what: &str) -> Error {
    Error::Unavailable(format!("Apple’s web player has changed ({what})"))
}

fn text(url: &str) -> Result<String> {
    let mut r = net::agent()
        .get(url)
        .header("User-Agent", net::BROWSER_UA)
        .call()
        .map_err(|e| Error::Net(e.to_string()))?;
    if r.status().as_u16() != 200 {
        return Err(Error::Net(format!("HTTP {} from {url}", r.status())));
    }
    r.body_mut()
        .with_config()
        .limit(32 << 20)
        .read_to_string()
        .map_err(|e| Error::Net(e.to_string()))
}

/// The address of the player's main script: `/assets/index~1a2b3c.js`.
fn script(page: &str) -> Option<&str> {
    page.match_indices("/assets/index").find_map(|(i, _)| {
        let rest = &page[i..];
        let path = &rest[..rest.find(['"', '\'', ' ', '>'])?];
        path.ends_with(".js").then_some(path)
    })
}

/// The web player's own key among the tokens in a script: the one that lasts longest.
fn find(js: &str) -> Option<Key> {
    js.match_indices("eyJ")
        .filter_map(|(i, _)| {
            let rest = &js[i..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && !"-_.".contains(c))
                .unwrap_or(rest.len());
            let token = &rest[..end];
            let mut parts = token.split('.');
            let (_, claims, _) = (parts.next()?, parts.next()?, parts.next()?);
            let v: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).ok()?).ok()?;
            (v["iss"] == "AMPWebPlay" && parts.next().is_none()).then(|| Key {
                token: token.to_string(),
                expires: v["exp"].as_u64().unwrap_or(0),
            })
        })
        .max_by_key(|k| k.expires)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(iss: &str, exp: u64) -> String {
        let e = |s: String| URL_SAFE_NO_PAD.encode(s);
        format!(
            "{}.{}.c2ln",
            e(r#"{"alg":"ES256"}"#.into()),
            e(format!(r#"{{"iss":"{iss}","exp":{exp}}}"#))
        )
    }

    #[test]
    fn the_players_script_is_found() {
        let page =
            r#"<link href="/assets/index~aa.css"><script src="/assets/index~1f.js"></script>"#;
        assert_eq!(script(page), Some("/assets/index~1f.js"));
        assert_eq!(script("<html>"), None);
    }

    #[test]
    fn its_own_key_is_the_one_taken() {
        let (old, new) = (token("AMPWebPlay", 5), token("AMPWebPlay", 9));
        let js = format!(
            "a=\"{}\";b=\"{old}\";c='{new}';d=\"eyJoops\"",
            token("Other", 99)
        );
        let k = find(&js).unwrap();
        assert_eq!((k.token, k.expires), (new, 9));
        assert!(find("nothing here").is_none());
    }
}
