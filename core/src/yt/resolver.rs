//! Stream resolver: videoId → a playable audio URL (and usable H.264 video-only URLs).
//!
//! Uses the `WEB_REMIX` InnerTube client together with a [`JsSolver`] (hosted in a hidden
//! WebView2 by the app):
//! - Fetches YouTube's current `base.js` player script (`signatureTimestamp` + `sig`/`n` solvers)
//!   and caches it on disk.
//! - Runs Google's BotGuard / WAA challenge (`Waa/Create` → VM snapshot → `Waa/GenerateIT`) to
//!   obtain an integrity token and mint a Proof-of-Origin (`poToken`) bound to `visitorData`.
//! - Deciphers `signatureCipher` and `n`-challenge parameters in one batched JS call and appends
//!   `&pot=<poToken>` so `googlevideo.com` serves the entire file without hitting the ~1 MB 403 cap.

use super::client::{CLIENT_VERSION, Client};
use super::session::{ORIGIN, Session};
use crate::paths::{cache_dir, unix_now, write_atomic};
use crate::{Error, Result, net};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const YTM_PLAYER_URL: &str = "https://music.youtube.com/youtubei/v1/player?prettyPrint=false";
const VISITOR_URL: &str = "https://music.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";
const IFRAME_API_URL: &str = "https://www.youtube.com/iframe_api";
const WAA_CREATE_URL: &str = "https://jnn-pa.googleapis.com/$rpc/google.internal.waa.v1.Waa/Create";
const WAA_GENERATE_IT_URL: &str =
    "https://jnn-pa.googleapis.com/$rpc/google.internal.waa.v1.Waa/GenerateIT";
const WAA_REQUEST_KEY: &str = "O43z0dpjhgX20SCx4KAo";
const WAA_API_KEY: &str = "AIzaSyDyT5W0Jh49F30Pqqtyfdf7pDLFKLJoAnw";

const WEB_REMIX_CLIENT_ID: &str = "67";

/// Fallback client when no [`JsSolver`] is configured (e.g. headless tests).
const VISION_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const VISION_CLIENT_ID: &str = "101";
const VISION_VERSION: &str = "1.02";
const VISION_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 \
     (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

/// Bump when the URL format/requirements change so stale cached URLs (e.g. capped VISIONOS ones)
/// are discarded automatically on startup.
const CACHE_VERSION: u32 = 3;

/// visitorData is refreshed daily, or immediately when YouTube rejects a request.
const VISITOR_TTL_S: u64 = 24 * 3600;
/// `base.js` player script is refreshed every 12 h, or immediately when YouTube asks to reload.
const PLAYER_TTL_S: u64 = 12 * 3600;
/// A cached URL is used only while it has at least this long left.
const URL_MARGIN_S: u64 = 30 * 60;
/// Preferred audio formats, best first: Opus ~160k, Opus ~70k, AAC 128k.
const ITAGS: [u32; 3] = [251, 250, 140];

/// Video-only formats are taken up to this height (H.264 MP4 only: Windows decodes it in
/// hardware everywhere).
const VIDEO_MAX_H: u64 = 720;

/// Browser-side JavaScript capabilities needed for YouTube stream resolution: BotGuard PO token
/// minting and `base.js` signature / `n`-parameter deciphering.
pub trait JsSolver: Send + Sync {
    /// Execute the BotGuard VM on `(interpreter_js, program, global_name)` and return the
    /// attestation snapshot string to send to `Waa/GenerateIT`.
    fn bg_snapshot(&self, interpreter_js: &str, program: &str, global_name: &str)
    -> Result<String>;

    /// Mint a WebPO token (`poToken`) for `content_binding` using the base64 `integrity_token`.
    fn bg_mint(&self, integrity_token: &str, content_binding: &str) -> Result<String>;

    /// Preprocess and cache YouTube's `base.js` player script under `player_id`.
    fn load_player(&self, player_id: &str, base_js: &str) -> Result<()>;

    /// Decipher a batch of `sig` and `n` challenges using the player loaded under `player_id`.
    fn decipher(
        &self,
        player_id: &str,
        sigs: &[String],
        ns: &[String],
    ) -> Result<(Vec<String>, Vec<String>)>;
}

/// One playable audio stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamInfo {
    pub video_id: String,
    pub url: String,
    pub itag: u32,
    /// e.g. `audio/webm; codecs="opus"`.
    pub mime: String,
    pub content_length: Option<u64>,
    pub duration_ms: Option<u64>,
    pub sample_rate: Option<u32>,
    /// Unix seconds.
    pub expires_at: u64,
}

impl StreamInfo {
    pub fn is_webm(&self) -> bool {
        self.mime.starts_with("audio/webm")
    }
}

/// A video-only (picture, no sound) stream: H.264 in MP4.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoInfo {
    pub video_id: String,
    pub url: String,
    pub itag: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub content_length: Option<u64>,
    /// Unix seconds.
    pub expires_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Disk {
    #[serde(default)]
    version: u32,
    visitor: Option<(String, u64)>,
    streams: HashMap<String, StreamInfo>,
    /// Video formats from the same responses (empty: none we can use).
    #[serde(default)]
    video_formats: HashMap<String, Vec<VideoInfo>>,
}

#[derive(Clone)]
struct PlayerScript {
    id: String,
    sts: u64,
    fetched_at: u64,
}

#[derive(Clone)]
struct BotGuardState {
    integrity_token: String,
    expires_at: u64,
}

/// The last answer for one video (a failure too), shared by everyone who asked while it was
/// being fetched.
type Slot = Arc<Mutex<Option<(Instant, Result<(StreamInfo, Vec<VideoInfo>)>)>>>;

pub struct Resolver {
    state: Mutex<Disk>,
    path: std::path::PathBuf,
    itags: Vec<u32>,
    /// Videos being fetched: a second ask for the same one waits for the first's answer.
    inflight: Mutex<HashMap<String, Slot>>,
    solver: Option<Arc<dyn JsSolver>>,
    client: Option<Arc<Client>>,
    player_script: Mutex<Option<PlayerScript>>,
    botguard: Mutex<Option<BotGuardState>>,
    /// Cached `(content_binding, po_token, expires_at)`.
    pot_cache: Mutex<Option<(String, String, u64)>>,
}

/// Why a `/player` request failed, and what refreshing might cure it.
struct Refused {
    err: Error,
    retry_visitor: bool,
    retry_player: bool,
    age_restricted: bool,
}

impl Resolver {
    /// Loads the cached visitorData and URLs from disk (dropping expired or outdated ones).
    pub fn new() -> Self {
        let path = cache_dir().join("streams.json");
        let mut disk: Disk = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if disk.version != CACHE_VERSION {
            disk.version = CACHE_VERSION;
            disk.streams.clear();
            disk.video_formats.clear();
        }
        let now = unix_now();
        disk.streams
            .retain(|_, s| s.expires_at > now + URL_MARGIN_S);
        // "No usable video" is remembered as long as the audio it came with.
        let audio = &disk.streams;
        disk.video_formats.retain(|id, v| match v.first() {
            Some(v) => v.expires_at > now + URL_MARGIN_S,
            None => audio.contains_key(id),
        });
        Resolver {
            state: Mutex::new(disk),
            path,
            itags: ITAGS.to_vec(),
            inflight: Mutex::new(HashMap::new()),
            solver: None,
            client: None,
            player_script: Mutex::new(None),
            botguard: Mutex::new(None),
            pot_cache: Mutex::new(None),
        }
    }

    /// Attach the WebView2 JS solver for BotGuard PO tokens and `base.js` deciphering.
    pub fn with_solver(mut self, solver: Arc<dyn JsSolver>) -> Self {
        self.solver = Some(solver);
        self
    }

    /// Attach the signed-in YouTube Music client (used for age-restricted tracks).
    pub fn with_client(mut self, client: Arc<Client>) -> Self {
        self.client = Some(client);
        self
    }

    /// Restrict and order the formats to pick from (testing the AAC fallback, for one).
    pub fn with_itags(mut self, itags: &[u32]) -> Self {
        self.itags = itags.to_vec();
        self
    }

    /// A playable stream for `video_id`, from cache when still fresh.
    pub fn resolve(&self, video_id: &str) -> Result<StreamInfo> {
        if let Some(s) = self.cached(video_id) {
            return Ok(s);
        }
        self.refresh(video_id)
    }

    /// Always asks YouTube (used when a cached URL turned out to be dead).
    pub fn refresh(&self, video_id: &str) -> Result<StreamInfo> {
        self.fetch(video_id).map(|(a, _)| a)
    }

    /// The picture of a music video: a video-only stream at least `height` pixels tall when
    /// there is one (else the tallest), from cache when still fresh. It comes with the audio's
    /// `/player` response, so usually no request is needed.
    /// `Ok(None)`: the video has no format we can decode.
    pub fn resolve_video(&self, video_id: &str, height: u32) -> Result<Option<VideoInfo>> {
        let cached = {
            let st = self.state.lock().unwrap();
            st.video_formats
                .get(video_id)
                .filter(|v| {
                    v.first()
                        .is_none_or(|v| v.expires_at > unix_now() + URL_MARGIN_S)
                })
                .cloned()
        };
        let formats = match cached {
            Some(f) => f,
            None => self.fetch(video_id)?.1,
        };
        Ok(pick_video(&formats, height))
    }

    /// Forget a cached video URL (after it was refused).
    pub fn invalidate_video(&self, video_id: &str) {
        let mut st = self.state.lock().unwrap();
        if st.video_formats.remove(video_id).is_some() {
            self.save(&mut st);
        }
    }

    /// Asks YouTube for the streams and caches them. Asks made while the same video is being
    /// fetched wait and share that answer rather than sending their own.
    fn fetch(&self, video_id: &str) -> Result<(StreamInfo, Vec<VideoInfo>)> {
        /// Takes the video out of `inflight` when the last one holding its slot is done, however
        /// that ends (a panic included).
        struct Leave<'a> {
            inflight: &'a Mutex<HashMap<String, Slot>>,
            id: &'a str,
            slot: Option<Slot>,
        }
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                // Let go of the slot under the map's lock, so every count is seen in order.
                let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
                drop(self.slot.take());
                // Only the map's left: nobody else is waiting on it.
                if inflight
                    .get(self.id)
                    .is_some_and(|s| Arc::strong_count(s) == 1)
                {
                    inflight.remove(self.id);
                }
            }
        }

        let asked = Instant::now();
        let slot = self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(video_id.to_string())
            .or_default()
            .clone();
        let leave = Leave {
            inflight: &self.inflight,
            id: video_id,
            slot: Some(slot),
        };
        // A panic in an earlier fetch only means it left no answer.
        let mut last = leave
            .slot
            .as_ref()
            .expect("slot")
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &*last {
            // Answered while this one waited, success or not: that's the answer.
            Some((at, got)) if *at >= asked => got.clone(),
            _ => {
                let r = self.fetch_now(video_id);
                *last = Some((Instant::now(), r.clone()));
                r
            }
        }
    }

    fn fetch_now(&self, video_id: &str) -> Result<(StreamInfo, Vec<VideoInfo>)> {
        let (info, video) = if let Some(solver) = &self.solver {
            self.fetch_web_remix(video_id, solver.as_ref())?
        } else {
            self.fetch_visionos(video_id)?
        };
        // A resolver restricted to other formats (testing) doesn't touch the shared cache.
        if self.itags == ITAGS {
            let mut st = self.state.lock().unwrap();
            st.version = CACHE_VERSION;
            st.streams.insert(video_id.to_string(), info.clone());
            st.video_formats.insert(video_id.to_string(), video.clone());
            self.save(&mut st);
        }
        Ok((info, video))
    }

    fn fetch_web_remix(
        &self,
        video_id: &str,
        solver: &dyn JsSolver,
    ) -> Result<(StreamInfo, Vec<VideoInfo>)> {
        let visitor = self.visitor(false)?;
        let script = self.ensure_player(solver, false)?;
        let pot = self.ensure_po_token(solver, video_id, false)?;
        match self.player_web_remix(video_id, &visitor, &script, &pot, None, solver) {
            Ok(i) => Ok(i),
            Err(Refused {
                age_restricted: true,
                err,
                ..
            }) => {
                let Some(session) = self.client.as_ref().and_then(|c| c.session()) else {
                    return Err(err);
                };
                log::debug!("resolve {video_id}: age-restricted; retrying with signed-in session");
                self.player_web_remix(video_id, &visitor, &script, &pot, Some(&session), solver)
                    .map_err(|_| err)
            }
            Err(Refused {
                retry_player: true,
                err,
                ..
            }) => {
                log::debug!("resolve {video_id}: {err}; refreshing base.js player");
                let script = self.ensure_player(solver, true).map_err(|_| err.clone())?;
                self.player_web_remix(video_id, &visitor, &script, &pot, None, solver)
                    .map_err(|_| err)
            }
            Err(Refused {
                retry_visitor: true,
                err,
                ..
            }) => {
                log::debug!("resolve {video_id}: {err}; retrying with fresh visitorData & poToken");
                let visitor = self.visitor(true).map_err(|_| err.clone())?;
                let pot = self
                    .ensure_po_token(solver, video_id, true)
                    .map_err(|_| err.clone())?;
                self.player_web_remix(video_id, &visitor, &script, &pot, None, solver)
                    .map_err(|_| err)
            }
            Err(Refused { err, .. }) => Err(err),
        }
    }

    fn fetch_visionos(&self, video_id: &str) -> Result<(StreamInfo, Vec<VideoInfo>)> {
        let visitor = self.visitor(false)?;
        match self.player_visionos(video_id, &visitor) {
            Ok(i) => Ok(i),
            Err(Refused {
                err,
                retry_visitor: true,
                ..
            }) => {
                log::debug!("resolve {video_id}: {err}; retrying with a fresh visitorData");
                let visitor = self.visitor(true).map_err(|_| err.clone())?;
                self.player_visionos(video_id, &visitor).map_err(|_| err)
            }
            Err(Refused { err, .. }) => Err(err),
        }
    }

    /// Forget a cached URL (e.g. after a 403).
    pub fn invalidate(&self, video_id: &str) {
        let mut st = self.state.lock().unwrap();
        if st.streams.remove(video_id).is_some() {
            self.save(&mut st);
        }
    }

    fn cached(&self, video_id: &str) -> Option<StreamInfo> {
        let st = self.state.lock().unwrap();
        st.streams
            .get(video_id)
            .filter(|s| s.expires_at > unix_now() + URL_MARGIN_S && self.itags.contains(&s.itag))
            .cloned()
    }

    fn visitor(&self, force: bool) -> Result<String> {
        {
            let st = self.state.lock().unwrap();
            if let Some((v, at)) = &st.visitor
                && !force
                && unix_now() < at + VISITOR_TTL_S
            {
                return Ok(v.clone());
            }
        }
        let body = json!({"context": {"client": {
            "clientName": "WEB_REMIX", "clientVersion": CLIENT_VERSION,
            "hl": "en", "gl": "US"
        }}});
        let v = net::post_json(
            VISITOR_URL,
            &[("User-Agent", net::BROWSER_UA), ("Origin", ORIGIN)],
            &body,
        )?;
        let data = v["responseContext"]["visitorData"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Net("no visitorData in response".into()))?
            .to_string();
        let mut st = self.state.lock().unwrap();
        st.visitor = Some((data.clone(), unix_now()));
        self.save(&mut st);
        Ok(data)
    }

    fn ensure_player(&self, solver: &dyn JsSolver, force: bool) -> Result<PlayerScript> {
        {
            let guard = self.player_script.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(p) = &*guard
                && !force
                && unix_now() < p.fetched_at + PLAYER_TTL_S
            {
                return Ok(p.clone());
            }
        }
        let iframe = http_get_text(IFRAME_API_URL)?;
        let id = extract_player_id(&iframe)
            .ok_or_else(|| Error::Net("could not find YouTube player id in iframe_api".into()))?;
        let disk_path = cache_dir().join(format!("player-{id}.js"));
        let base_js = if !force
            && let Ok(text) = std::fs::read_to_string(&disk_path)
            && !text.is_empty()
        {
            text
        } else {
            let url =
                format!("https://www.youtube.com/s/player/{id}/player_ias.vflset/en_US/base.js");
            let text = http_get_text(&url)?;
            let _ = write_atomic(&disk_path, text.as_bytes());
            remove_other_players(&disk_path);
            text
        };
        let sts = extract_sts(&base_js)
            .ok_or_else(|| Error::Net(format!("no signatureTimestamp in player {id}")))?;
        solver.load_player(&id, &base_js)?;
        let script = PlayerScript {
            id,
            sts,
            fetched_at: unix_now(),
        };
        *self.player_script.lock().unwrap_or_else(|e| e.into_inner()) = Some(script.clone());
        Ok(script)
    }

    fn ensure_integrity_token(&self, solver: &dyn JsSolver, force: bool) -> Result<String> {
        {
            let guard = self.botguard.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bg) = &*guard
                && !force
                && unix_now() + 600 < bg.expires_at
            {
                return Ok(bg.integrity_token.clone());
            }
        }
        let create_resp = waa_post(WAA_CREATE_URL, &json!([WAA_REQUEST_KEY]))?;
        let scrambled = create_resp
            .as_array()
            .and_then(|a| a.get(1))
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Net("Waa/Create: missing challenge payload".into()))?;
        let challenge = descramble_waa(scrambled)?;
        let interpreter_js = if let Some(inline) = challenge
            .get(1)
            .and_then(|v| v.get(5))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            inline.to_string()
        } else if let Some(url) = challenge
            .get(1)
            .and_then(|v| v.get(4))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let full = if url.starts_with("//") {
                format!("https:{url}")
            } else {
                url.to_string()
            };
            http_get_text(&full)?
        } else {
            return Err(Error::Net("Waa/Create: missing interpreter script".into()));
        };
        let program = challenge
            .get(4)
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Net("Waa/Create: missing program".into()))?;
        let global_name = challenge
            .get(5)
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Net("Waa/Create: missing globalName".into()))?;

        let bg_resp = solver.bg_snapshot(&interpreter_js, program, global_name)?;
        let it_resp = waa_post(WAA_GENERATE_IT_URL, &json!([WAA_REQUEST_KEY, bg_resp]))?;
        let integrity_token = it_resp
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Net("Waa/GenerateIT: missing integrityToken".into()))?
            .to_string();
        let ttl = it_resp
            .as_array()
            .and_then(|a| a.get(1))
            .and_then(Value::as_u64)
            .unwrap_or(12 * 3600);
        let state = BotGuardState {
            integrity_token: integrity_token.clone(),
            expires_at: unix_now() + ttl,
        };
        *self.botguard.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
        Ok(integrity_token)
    }

    fn ensure_po_token(&self, solver: &dyn JsSolver, binding: &str, force: bool) -> Result<String> {
        {
            let guard = self.pot_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((b, pot, exp)) = &*guard
                && !force
                && b == binding
                && unix_now() + 600 < *exp
            {
                return Ok(pot.clone());
            }
        }
        let it = self.ensure_integrity_token(solver, force)?;
        let pot = match solver.bg_mint(&it, binding) {
            Ok(p) => p,
            Err(_) if !force => {
                // Solver worker may have restarted; re-init BotGuard once.
                let it = self.ensure_integrity_token(solver, true)?;
                solver.bg_mint(&it, binding)?
            }
            Err(e) => return Err(e),
        };
        let exp = self
            .botguard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(unix_now() + 6 * 3600, |b| b.expires_at);
        *self.pot_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((binding.to_string(), pot.clone(), exp));
        Ok(pot)
    }

    fn player_web_remix(
        &self,
        video_id: &str,
        visitor: &str,
        script: &PlayerScript,
        po_token: &str,
        session: Option<&Session>,
        solver: &dyn JsSolver,
    ) -> std::result::Result<(StreamInfo, Vec<VideoInfo>), Refused> {
        let body = json!({
            "context": {"client": {
                "clientName": "WEB_REMIX",
                "clientVersion": CLIENT_VERSION,
                "hl": "en",
                "gl": "US",
                "visitorData": visitor,
            }},
            "videoId": video_id,
            "playbackContext": {"contentPlaybackContext": {
                "html5Preference": "HTML5_PREF_WANTS",
                "signatureTimestamp": script.sts,
            }},
            "serviceIntegrityDimensions": {"poToken": po_token},
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        let (cookie, auth);
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", net::BROWSER_UA),
            ("Origin", ORIGIN),
            ("X-Origin", ORIGIN),
            ("X-YouTube-Client-Name", WEB_REMIX_CLIENT_ID),
            ("X-YouTube-Client-Version", CLIENT_VERSION),
            ("X-Goog-Visitor-Id", visitor),
        ];
        if let Some(s) = session {
            cookie = s.cookie_header();
            auth = s.authorization();
            headers.push(("Cookie", &cookie));
            headers.push(("Authorization", &auth));
            headers.push(("X-Goog-AuthUser", "0"));
        }
        let v = net::post_json(YTM_PLAYER_URL, &headers, &body).map_err(|err| Refused {
            retry_visitor: http_refused(&err),
            retry_player: false,
            age_restricted: false,
            err,
        })?;
        let raw_audio = parse_player_raw(video_id, &v, &self.itags).map_err(|err| Refused {
            err,
            retry_visitor: rejected(&v),
            retry_player: needs_reload(&v),
            age_restricted: is_age_restricted(&v),
        })?;
        let raw_videos = parse_video_raw(video_id, &v);

        let mut all: Vec<RawFormat> = Vec::with_capacity(1 + raw_videos.len());
        all.push(raw_audio.fmt);
        for rv in &raw_videos {
            all.push(rv.fmt.clone());
        }
        // The solver may have started over since the script was loaded into it: load it again.
        let urls = decipher_formats(&all, &script.id, po_token, solver).map_err(|err| Refused {
            err,
            retry_visitor: false,
            retry_player: true,
            age_restricted: false,
        })?;
        let mut urls_iter = urls.into_iter();
        let audio_url = urls_iter.next().expect("audio url");
        let audio = StreamInfo {
            video_id: raw_audio.info.video_id,
            url: audio_url,
            itag: raw_audio.info.itag,
            mime: raw_audio.info.mime,
            content_length: raw_audio.info.content_length,
            duration_ms: raw_audio.info.duration_ms,
            sample_rate: raw_audio.info.sample_rate,
            expires_at: raw_audio.info.expires_at,
        };
        let videos = raw_videos
            .into_iter()
            .zip(urls_iter)
            .map(|(rv, url)| VideoInfo { url, ..rv.info })
            .collect();
        Ok((audio, videos))
    }

    fn player_visionos(
        &self,
        video_id: &str,
        visitor: &str,
    ) -> std::result::Result<(StreamInfo, Vec<VideoInfo>), Refused> {
        let body = json!({
            "context": {"client": {
                "clientName": "VISIONOS", "clientVersion": VISION_VERSION,
                "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
                "userAgent": VISION_UA, "osName": "visionOS", "osVersion": "26.5.23O471",
                "hl": "en", "gl": "US", "visitorData": visitor,
            }},
            "videoId": video_id,
            "playbackContext": {"contentPlaybackContext": {"html5Preference": "HTML5_PREF_WANTS"}},
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        let v = net::post_json(
            VISION_PLAYER_URL,
            &[
                ("User-Agent", VISION_UA),
                ("X-YouTube-Client-Name", VISION_CLIENT_ID),
                ("X-YouTube-Client-Version", VISION_VERSION),
                ("Origin", "https://www.youtube.com"),
                ("X-Goog-Visitor-Id", visitor),
            ],
            &body,
        )
        .map_err(|err| Refused {
            retry_visitor: http_refused(&err),
            retry_player: false,
            age_restricted: false,
            err,
        })?;
        let audio = parse_player(video_id, &v, &self.itags).map_err(|err| Refused {
            err,
            retry_visitor: rejected(&v),
            retry_player: false,
            age_restricted: false,
        })?;
        Ok((audio, parse_video(video_id, &v)))
    }

    fn save(&self, st: &mut Disk) {
        // Written on every resolve, so it only keeps what's still usable.
        let now = unix_now();
        st.streams.retain(|_, s| s.expires_at > now + URL_MARGIN_S);
        let audio = &st.streams;
        st.video_formats.retain(|id, v| match v.first() {
            Some(v) => v.expires_at > now + URL_MARGIN_S,
            None => audio.contains_key(id),
        });
        if let Ok(b) = serde_json::to_vec(&*st) {
            let _ = write_atomic(&self.path, &b);
        }
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct RawFormat {
    url: String,
    sig: Option<(String, String)>, // (sp, s)
}

struct RawAudio {
    info: StreamInfo,
    fmt: RawFormat,
}

struct RawVideo {
    info: VideoInfo,
    fmt: RawFormat,
}

fn extract_raw_format(f: &Value) -> Option<RawFormat> {
    if let Some(url) = f["url"].as_str() {
        return Some(RawFormat {
            url: url.to_string(),
            sig: None,
        });
    }
    let cipher = f["signatureCipher"]
        .as_str()
        .or_else(|| f["cipher"].as_str())?;
    let (url, sp, s) = parse_signature_cipher(cipher)?;
    Some(RawFormat {
        url,
        sig: Some((sp, s)),
    })
}

fn decipher_formats(
    formats: &[RawFormat],
    player_id: &str,
    po_token: &str,
    solver: &dyn JsSolver,
) -> Result<Vec<String>> {
    let mut sigs: Vec<String> = Vec::new();
    let mut sig_idx: Vec<Option<usize>> = Vec::with_capacity(formats.len());
    let mut ns: Vec<String> = Vec::new();
    let mut n_idx: Vec<Option<usize>> = Vec::with_capacity(formats.len());

    for f in formats {
        if let Some((_, s)) = &f.sig {
            let idx = sigs.iter().position(|x| x == s).unwrap_or_else(|| {
                sigs.push(s.clone());
                sigs.len() - 1
            });
            sig_idx.push(Some(idx));
        } else {
            sig_idx.push(None);
        }
        if let Some(n) = extract_query_param(&f.url, "n") {
            let idx = ns.iter().position(|x| x == &n).unwrap_or_else(|| {
                ns.push(n);
                ns.len() - 1
            });
            n_idx.push(Some(idx));
        } else {
            n_idx.push(None);
        }
    }

    let (solved_sigs, solved_ns) = if sigs.is_empty() && ns.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        solver.decipher(player_id, &sigs, &ns)?
    };
    if solved_sigs.len() != sigs.len() || solved_ns.len() != ns.len() {
        return Err(Error::Net("decipher result length mismatch".into()));
    }

    let mut out = Vec::with_capacity(formats.len());
    for (i, f) in formats.iter().enumerate() {
        let mut url = f.url.clone();
        if let Some(ni) = n_idx[i] {
            url = replace_query_param(&url, "n", &solved_ns[ni]);
        }
        if let (Some((sp, _)), Some(si)) = (&f.sig, sig_idx[i]) {
            url = append_query_param(&url, sp, &solved_sigs[si]);
        }
        if !po_token.is_empty() {
            url = append_query_param(&url, "pot", po_token);
        }
        out.push(url);
    }
    Ok(out)
}

/// YouTube changes its player every few days, 3 MB each: only the current one is kept.
fn remove_other_players(keep: &std::path::Path) {
    let Some(dir) = keep.parent() else { return };
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("player-") && name.ends_with(".js") && e.path() != keep {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn http_get_text(url: &str) -> Result<String> {
    let mut r = net::agent()
        .get(url)
        .header("User-Agent", net::BROWSER_UA)
        .call()
        .map_err(|e| Error::Net(e.to_string()))?;
    let status = r.status().as_u16();
    let bytes = r
        .body_mut()
        .with_config()
        .limit(16 << 20)
        .read_to_vec()
        .map_err(|e| Error::Net(e.to_string()))?;
    if !(200..300).contains(&status) {
        return Err(Error::Net(format!(
            "HTTP {status} from {}",
            net::short(url)
        )));
    }
    String::from_utf8(bytes).map_err(|e| Error::Net(e.to_string()))
}

fn waa_post(url: &str, body: &Value) -> Result<Value> {
    let mut r = net::agent()
        .post(url)
        .header("Content-Type", "application/json+protobuf")
        .header("User-Agent", net::BROWSER_UA)
        .header("X-Goog-Api-Key", WAA_API_KEY)
        .header("Origin", "https://www.youtube.com")
        .header("Referer", "https://www.youtube.com/")
        .send(serde_json::to_vec(body).expect("json"))
        .map_err(|e| Error::Net(e.to_string()))?;
    let status = r.status().as_u16();
    let bytes = r
        .body_mut()
        .with_config()
        .limit(8 << 20)
        .read_to_vec()
        .map_err(|e| Error::Net(e.to_string()))?;
    if !(200..300).contains(&status) {
        return Err(Error::Net(format!(
            "HTTP {status} from {}",
            net::short(url)
        )));
    }
    serde_json::from_slice(&bytes).map_err(|e| Error::Net(format!("bad WAA JSON: {e}")))
}

fn extract_player_id(iframe_api: &str) -> Option<String> {
    for needle in ["/s/player/", r"\/s\/player\/"] {
        if let Some(pos) = iframe_api.find(needle) {
            let rest = &iframe_api[pos + needle.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn extract_sts(base_js: &str) -> Option<u64> {
    let needle = "signatureTimestamp:";
    let pos = base_js.find(needle)?;
    let rest = &base_js[pos + needle.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok()
}

fn descramble_waa(scrambled_b64: &str) -> Result<Vec<Value>> {
    let raw = base64_decode(scrambled_b64)
        .ok_or_else(|| Error::Net("Waa/Create: invalid base64".into()))?;
    let descrambled: Vec<u8> = raw.into_iter().map(|b| b.wrapping_add(97)).collect();
    let v: Value = serde_json::from_slice(&descrambled)
        .map_err(|e| Error::Net(format!("Waa/Create: bad descrambled JSON: {e}")))?;
    v.as_array()
        .cloned()
        .ok_or_else(|| Error::Net("Waa/Create: expected JSON array".into()))
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn parse_signature_cipher(cipher: &str) -> Option<(String, String, String)> {
    let mut url = None;
    let mut sp = None;
    let mut s = None;
    for pair in cipher.split('&') {
        let (k, v) = pair.split_once('=')?;
        match k {
            "url" => url = Some(percent_decode(v)),
            "sp" => sp = Some(percent_decode(v)),
            "s" => s = Some(percent_decode(v)),
            _ => {}
        }
    }
    Some((url?, sp.unwrap_or_else(|| "signature".into()), s?))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn replace_query_param(url: &str, key: &str, value: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return format!("{url}?{key}={}", percent_encode(value));
    };
    let mut replaced = false;
    let mut parts: Vec<String> = Vec::new();
    for pair in query.split('&') {
        let (k, _) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            parts.push(format!("{key}={}", percent_encode(value)));
            replaced = true;
        } else {
            parts.push(pair.to_string());
        }
    }
    if !replaced {
        parts.push(format!("{key}={}", percent_encode(value)));
    }
    format!("{base}?{}", parts.join("&"))
}

fn append_query_param(url: &str, key: &str, value: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}{key}={}", percent_encode(value))
}

/// An HTTP refusal a fresh visitorData can cure (400, 403); not timeouts, 404s or 5xx.
fn http_refused(e: &Error) -> bool {
    matches!(e, Error::Net(m) if m.starts_with("HTTP 400 ") || m.starts_with("HTTP 403 "))
}

/// A `/player` answer that turned the client away rather than said the video can't play: the
/// "confirm you're not a bot" sign-in demand, or OK with no usable URLs. Private, age-restricted,
/// removed or region-locked videos stay that way with any visitorData.
fn rejected(v: &Value) -> bool {
    let ps = &v["playabilityStatus"];
    let reason = ps["reason"].as_str().unwrap_or("").to_lowercase();
    match ps["status"].as_str().unwrap_or("") {
        "LOGIN_REQUIRED" => !reason.contains("private") && !reason.contains("age"),
        "OK" => true,
        _ => false,
    }
}

fn needs_reload(v: &Value) -> bool {
    let ps = &v["playabilityStatus"];
    ps["status"].as_str() == Some("UNPLAYABLE")
        && ps["reason"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("reload")
}

fn is_age_restricted(v: &Value) -> bool {
    let ps = &v["playabilityStatus"];
    ps["status"].as_str() == Some("LOGIN_REQUIRED")
        && ps["reason"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("age")
}

/// Picks the best audio format (plain URL or `signatureCipher`) out of a `/player` response.
fn parse_player_raw(video_id: &str, v: &Value, itags: &[u32]) -> Result<RawAudio> {
    let ps = &v["playabilityStatus"];
    let status = ps["status"].as_str().unwrap_or("");
    if status != "OK" {
        let reason = ps["reason"].as_str().unwrap_or(status);
        return Err(Error::Unavailable(format!("{video_id}: {reason}")));
    }
    let sd = &v["streamingData"];
    let expires_in = sd["expiresInSeconds"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(6 * 3600);
    let formats = sd["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let num = |f: &Value, k: &str| f[k].as_str().and_then(|s| s.parse::<u64>().ok());
    for &want in itags {
        let Some(f) = formats
            .iter()
            .find(|f| f["itag"].as_u64() == Some(want as u64))
        else {
            continue;
        };
        let Some(fmt) = extract_raw_format(f) else {
            continue;
        };
        return Ok(RawAudio {
            info: StreamInfo {
                video_id: video_id.to_string(),
                url: fmt.url.clone(),
                itag: want,
                mime: f["mimeType"].as_str().unwrap_or("").to_string(),
                content_length: num(f, "contentLength").filter(|&n| n > 0),
                duration_ms: num(f, "approxDurationMs"),
                sample_rate: num(f, "audioSampleRate").map(|r| r as u32),
                expires_at: unix_now() + expires_in,
            },
            fmt,
        });
    }
    Err(Error::Unavailable(format!(
        "{video_id}: no usable audio format"
    )))
}

/// Picks the best plain-URL audio format out of a `/player` response (VISIONOS fallback).
fn parse_player(video_id: &str, v: &Value, itags: &[u32]) -> Result<StreamInfo> {
    let raw = parse_player_raw(video_id, v, itags)?;
    if raw.fmt.sig.is_some() {
        return Err(Error::Unavailable(format!(
            "{video_id}: no plain audio format"
        )));
    }
    Ok(raw.info)
}

/// The video-only formats a music video can be shown with: H.264 MP4 (hardware-decoded
/// everywhere) up to 720p.
fn parse_video_raw(video_id: &str, v: &Value) -> Vec<RawVideo> {
    let sd = &v["streamingData"];
    let expires_in = sd["expiresInSeconds"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(6 * 3600);
    let num = |f: &Value, k: &str| f[k].as_str().and_then(|s| s.parse::<u64>().ok());
    sd["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter(|f| {
            let mime = f["mimeType"].as_str().unwrap_or("");
            mime.starts_with("video/mp4") && mime.contains("avc1")
        })
        .filter_map(|f| {
            let fmt = extract_raw_format(f)?;
            let height = f["height"]
                .as_u64()
                .filter(|&h| h > 0 && h <= VIDEO_MAX_H)? as u32;
            Some(RawVideo {
                info: VideoInfo {
                    video_id: video_id.to_string(),
                    url: fmt.url.clone(),
                    itag: f["itag"].as_u64()? as u32,
                    width: f["width"].as_u64().unwrap_or(0) as u32,
                    height,
                    fps: f["fps"].as_u64().unwrap_or(30) as u32,
                    content_length: num(f, "contentLength").filter(|&n| n > 0),
                    expires_at: unix_now() + expires_in,
                },
                fmt,
            })
        })
        .collect()
}

fn parse_video(video_id: &str, v: &Value) -> Vec<VideoInfo> {
    parse_video_raw(video_id, v)
        .into_iter()
        .filter(|rv| rv.fmt.sig.is_none())
        .map(|rv| rv.info)
        .collect()
}

/// The format to show at `height` pixels: ≤ 30 fps when there is one (half the decode work, and
/// plenty for a panel), the smallest at least `height` tall, else the tallest.
fn pick_video(formats: &[VideoInfo], height: u32) -> Option<VideoInfo> {
    let calm = formats.iter().any(|f| f.fps <= 30);
    let ok: Vec<&VideoInfo> = formats.iter().filter(|f| !calm || f.fps <= 30).collect();
    ok.iter()
        .filter(|f| f.height >= height)
        .min_by_key(|f| f.height)
        .or_else(|| ok.iter().max_by_key(|f| f.height))
        .map(|f| (*f).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_a_video_format() {
        let v = json!({"streamingData": {"expiresInSeconds": "21540", "adaptiveFormats": [
            {"itag": 137, "url": "u137", "mimeType": "video/mp4; codecs=\"avc1.640028\"", "height": 1080, "fps": 30},
            {"itag": 298, "url": "u298", "mimeType": "video/mp4; codecs=\"avc1.4d4020\"", "height": 720, "fps": 60},
            {"itag": 136, "url": "u136", "mimeType": "video/mp4; codecs=\"avc1.4d401f\"", "height": 720, "fps": 30},
            {"itag": 135, "url": "u135", "mimeType": "video/mp4; codecs=\"avc1.4d401e\"", "height": 480, "fps": 30},
            {"itag": 134, "url": "u134", "mimeType": "video/mp4; codecs=\"avc1.4d401e\"", "height": 360, "fps": 30},
            {"itag": 244, "url": "u244", "mimeType": "video/webm; codecs=\"vp9\"", "height": 480, "fps": 30},
            {"itag": 251, "url": "u251", "mimeType": "audio/webm; codecs=\"opus\""}
        ]}});
        let f = parse_video("x", &v);
        assert_eq!(
            f.iter().map(|f| f.itag).collect::<Vec<_>>(),
            [298, 136, 135, 134]
        );
        assert_eq!(pick_video(&f, 300).unwrap().itag, 134);
        assert_eq!(pick_video(&f, 450).unwrap().itag, 135);
        assert_eq!(pick_video(&f, 600).unwrap().itag, 136);
        assert_eq!(pick_video(&f, 2000).unwrap().itag, 136);
        assert!(pick_video(&[], 300).is_none());
    }

    #[test]
    fn shared_answers_survive_a_panic() {
        let r = Resolver {
            state: Mutex::new(Disk::default()),
            path: std::env::temp_dir().join("ember-resolver-test.json"),
            itags: vec![],
            inflight: Mutex::new(HashMap::new()),
            solver: None,
            client: None,
            player_script: Mutex::new(None),
            botguard: Mutex::new(None),
            pot_cache: Mutex::new(None),
        };
        // A fetch that panicked holding the slot, and an answer arriving after this ask.
        let slot: Slot = Default::default();
        let s2 = slot.clone();
        let _ = std::thread::spawn(move || {
            let _held = s2.lock().unwrap();
            panic!("fetch panicked");
        })
        .join();
        assert!(slot.is_poisoned());
        let later = Instant::now() + std::time::Duration::from_secs(60);
        *slot.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((later, Err(Error::Unavailable("first".into()))));
        r.inflight.lock().unwrap().insert("x".into(), slot);
        let got = r.fetch("x");
        assert!(matches!(got, Err(Error::Unavailable(m)) if m == "first"));
        assert!(r.inflight.lock().unwrap().is_empty(), "the entry is gone");
    }

    #[test]
    fn retries_only_refusals() {
        let net = |m: &str| Error::Net(m.to_string());
        assert!(http_refused(&net(
            "HTTP 403 from https://www.youtube.com/x"
        )));
        assert!(http_refused(&net(
            "HTTP 400 from https://www.youtube.com/x"
        )));
        assert!(!http_refused(&net(
            "HTTP 404 from https://www.youtube.com/x"
        )));
        assert!(!http_refused(&net(
            "HTTP 500 from https://www.youtube.com/x"
        )));
        assert!(!http_refused(&net("timeout")));
        assert!(!http_refused(&Error::Unavailable("x".into())));

        let status = |s: &str, r: &str| json!({"playabilityStatus": {"status": s, "reason": r}});
        assert!(rejected(&status(
            "LOGIN_REQUIRED",
            "Sign in to confirm you’re not a bot"
        )));
        assert!(rejected(&status("OK", "")));
        assert!(!rejected(&status(
            "LOGIN_REQUIRED",
            "This video is private"
        )));
        assert!(!rejected(&status(
            "LOGIN_REQUIRED",
            "Sign in to confirm your age"
        )));
        assert!(!rejected(&status(
            "UNPLAYABLE",
            "Not available in your country"
        )));
        assert!(!rejected(&status("ERROR", "Video unavailable")));
    }

    #[test]
    fn parses_signature_cipher_and_query_params() {
        let c =
            "s=abc%3D123&sp=sig&url=https%3A%2F%2Fexample.com%2Fvp%3Ffoo%3D1%26n%3Dold_n%26bar%3D2";
        let (url, sp, s) = parse_signature_cipher(c).unwrap();
        assert_eq!(url, "https://example.com/vp?foo=1&n=old_n&bar=2");
        assert_eq!(sp, "sig");
        assert_eq!(s, "abc=123");
        assert_eq!(extract_query_param(&url, "n").as_deref(), Some("old_n"));
        let replaced = replace_query_param(&url, "n", "new+n/1");
        assert_eq!(replaced, "https://example.com/vp?foo=1&n=new%2Bn%2F1&bar=2");
        let with_sig = append_query_param(&replaced, "sig", "A=B");
        assert!(with_sig.ends_with("&sig=A%3DB"));
    }

    #[test]
    fn extracts_player_id_and_sts() {
        let iframe = r#"var scriptUrl = 'https:\/\/www.youtube.com\/s\/player\/1ba5f3ca\/www-widgetapi.vflset\/www-widgetapi.js';"#;
        assert_eq!(extract_player_id(iframe).as_deref(), Some("1ba5f3ca"));
        assert_eq!(extract_sts("foo,signatureTimestamp:20801,bar"), Some(20801));
    }
}
