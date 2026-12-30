//! Music-video pictures, kept in step with the audio engine.
//!
//! The sound of a music video always comes from the audio engine, like any song. This only
//! shows its picture: a video-only H.264 stream (see `Resolver::resolve_video`) decoded by
//! Media Foundation (hardware through D3D11 when there is a GPU, else Windows' software
//! decoder), each frame handed over when the engine's position reaches its timestamp.
//!
//! The stream is fetched by the same `HttpStream` as audio (Media Foundation's own HTTP source
//! stalls on YouTube's URLs) and handed to Media Foundation as an `IStream`. YouTube's DASH MP4s
//! carry an edit list that makes Media Foundation's MP4 source report an empty stream, so it is
//! hidden (read as a `free` box) and its offset applied to the timestamps here instead.
//!
//! One thread per shown video. It exists only while the picture is on screen: stopping it frees
//! the decoder, the D3D device and the network source. Frames are read back one at a time,
//! only when due, so at most one decoded frame waits here. Stopping also cancels the stream
//! (Media Foundation's reads fail at once); a helper thread waits for the thread to end, so
//! whoever stops it never does.

use crate::audio::Clock;
use crate::yt::{Resolver, VideoInfo};
use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as system;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as system;
use system::{Decoder, Mf, Sample};

/// A frame this late is skipped (decoding catches up faster than real time).
const LATE_MS: i64 = 100;
/// Shown this early: a frame is due when the audio is within this of it.
const EARLY_MS: i64 = 8;
/// The audio jumped back further than this, or ahead further than `JUMP_AHEAD_MS`: seek the
/// video instead of decoding up to it.
const JUMP_BACK_MS: i64 = 500;
const JUMP_AHEAD_MS: i64 = 3000;
/// Longest sleep while waiting, so pauses, seeks and stops are noticed quickly.
const POLL: Duration = Duration::from_millis(40);
/// While paused or waiting for the audio to start.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// One decoded picture: `width × height` RGBA pixels, rows packed.
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
    /// Its time in the video.
    pub ms: u64,
}

/// What the player tells its owner.
pub enum Note<'a> {
    /// A frame to show now.
    Frame(Frame<'a>),
    /// The picture can't be shown (no usable format, decode or network failure). Final.
    Failed(Error),
}

/// Shows one music video's picture while it lives. Dropping it stops the thread without
/// waiting for it (it is joined on a helper thread); one still finishing a network read may
/// hand over one last frame the owner should ignore.
pub struct VideoPlayer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VideoPlayer {
    /// Starts decoding `video_id`'s picture, paced by `clock` while the engine plays that same
    /// id, from a stream about `height` pixels tall. `sink` gets every frame when it's due, from
    /// the player's thread.
    pub fn start(
        video_id: String,
        height: u32,
        resolver: Arc<Resolver>,
        clock: Clock,
        mut sink: impl FnMut(Note) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let spawned = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                system::give_way();
                if let Err(e) = run(&video_id, height, &resolver, &clock, &st, &mut sink)
                    && !st.load(Ordering::Relaxed)
                {
                    log::warn!("video {video_id}: {e}");
                    sink(Note::Failed(e));
                }
            });
        let thread = match spawned {
            Ok(h) => Some(h),
            Err(e) => {
                log::warn!("video thread: {e}");
                None
            }
        };
        VideoPlayer { stop, thread }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        // Also makes the stream's reads fail, so a waiting `ReadSample` returns.
        self.stop.store(true, Ordering::Relaxed);
        // Dropped on the UI thread: the wait for the thread to end happens elsewhere.
        if let Some(h) = self.thread.take() {
            let _ = std::thread::Builder::new()
                .name("video-join".into())
                .spawn(move || {
                    let _ = h.join();
                });
        }
    }
}

/// Whether opening failed on the stream itself (refused, expired, network), which a fresh URL
/// may fix, rather than on what it holds (format, decoder), which it won't.
fn stream_error(e: &Error) -> bool {
    matches!(e, Error::Net(_) | Error::Unavailable(_))
}

/// The stream and its decoder: from cache, else after resolving again (an expired URL).
fn open(
    id: &str,
    height: u32,
    resolver: &Arc<Resolver>,
    cancel: &Arc<AtomicBool>,
) -> Result<(VideoInfo, Decoder)> {
    let resolve = || {
        resolver
            .resolve_video(id, height)?
            .ok_or_else(|| Error::Unavailable(format!("{id}: no video format")))
    };
    let info = resolve()?;
    match Decoder::open(&info, resolver, cancel) {
        Ok(d) => Ok((info, d)),
        Err(e) if stream_error(&e) && !cancel.load(Ordering::Relaxed) => {
            log::info!("video {id}: {e}; resolving again");
            resolver.invalidate_video(id);
            let info = resolve()?;
            let d = Decoder::open(&info, resolver, cancel)?;
            Ok((info, d))
        }
        Err(e) => Err(e),
    }
}

fn run(
    id: &str,
    height: u32,
    resolver: &Arc<Resolver>,
    clock: &Clock,
    stop: &Arc<AtomicBool>,
    sink: &mut dyn FnMut(Note),
) -> Result<()> {
    let _mf = Mf::start()?;
    let (info, mut dec) = open(id, height, resolver, stop)?;
    log::info!(
        "video {id}: itag {} {}x{} @{} ({}), starts {} ms in",
        info.itag,
        dec.width,
        dec.height,
        info.fps,
        if dec.hardware { "hardware" } else { "software" },
        dec.offset_ms
    );

    // The next frame, decoded but not yet read back, and its time.
    let mut held: Option<(i64, Sample)> = None;
    // Where the picture is: the newest frame decoded, or the last seek's target while the
    // decoder works up to it from the keyframe before.
    let mut cursor: i64 = 0;
    // The last seek's target: frames before it are skipped without being shown.
    let mut target: i64 = 0;
    // Nothing shown since opening or seeking: show the next frame even if paused.
    let mut fresh = true;
    let mut eof = false;
    let mut dropped = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let Some(pos) = clock.position().filter(|p| p.id == id) else {
            std::thread::sleep(IDLE_POLL);
            continue;
        };
        let t = pos.ms as i64;
        // The audio moved somewhere else (seek, restart, or the page opened mid-song): follow
        // it.
        if t < cursor - JUMP_BACK_MS || t > cursor + JUMP_AHEAD_MS {
            held = None;
            dec.seek(t)?;
            cursor = t;
            target = t;
            fresh = true;
            eof = false;
            dropped = 0;
        }
        if held.is_none() {
            if eof {
                std::thread::sleep(IDLE_POLL);
                continue;
            }
            match dec.read()? {
                Some((ms, s)) => {
                    cursor = cursor.max(ms);
                    held = Some((ms, s));
                }
                None => {
                    eof = true;
                    continue;
                }
            }
        }
        let due = held.as_ref().map_or(0, |h| h.0);
        if due > t + EARLY_MS && !(fresh && pos.paused) {
            let wait = if pos.paused {
                IDLE_POLL
            } else {
                Duration::from_millis((due - t - EARLY_MS) as u64).min(POLL)
            };
            std::thread::sleep(wait);
            continue;
        }
        let (ms, sample) = held.take().expect("held frame");
        // Too late to be worth showing: on the way to a seek's target, or behind (then
        // still one in 15, so the picture never freezes).
        if ms < t - LATE_MS && (ms < target - LATE_MS || dropped < 15) {
            dropped += 1;
            continue;
        }
        dropped = 0;
        fresh = false;
        let (width, height) = (dec.width, dec.height);
        let rgba = dec.copy(&sample)?;
        sink(Note::Frame(Frame {
            width,
            height,
            rgba,
            ms: ms.max(0) as u64,
        }));
    }
    Ok(())
}

/// What `mp4_head` finds in the first track: its edit list's box (where its type is) and how
/// far into the media the presentation starts.
#[cfg_attr(target_os = "macos", allow(dead_code))] // Until its decoder is there.
#[derive(Default, Debug)]
struct Head {
    edts: Option<u64>,
    media_time: i64,
    timescale: u64,
    in_trak: bool,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
impl Head {
    fn offset_ms(&self) -> i64 {
        if self.timescale > 0 && self.media_time > 0 {
            let ms = i128::from(self.media_time) * 1000 / i128::from(self.timescale);
            i64::try_from(ms).unwrap_or(0)
        } else {
            0
        }
    }
}

/// Reads an MP4's `moov` for its first track's edit list and media timescale. A failure to
/// read the stream comes back as the stream's own error; anything else is a format error.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn mp4_head(r: &mut (impl Read + Seek)) -> Result<Head> {
    let err = |e: std::io::Error| match e.get_ref().and_then(|i| i.downcast_ref::<Error>()) {
        Some(inner) => inner.clone(),
        None => Error::Media(format!("mp4: {e}")),
    };
    let end = r.seek(SeekFrom::End(0)).map_err(err)?;
    let mut head = Head::default();
    walk(r, 0, end, 0, &mut head).map_err(err)?;
    Ok(head)
}

/// Boxes in `start..end` at `depth` (0 = file), following moov > trak > edts > elst and
/// moov > trak > mdia > mdhd. Stops after `moov`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn walk(
    r: &mut (impl Read + Seek),
    start: u64,
    end: u64,
    depth: u32,
    h: &mut Head,
) -> std::io::Result<()> {
    let bad = || std::io::Error::other("bad box size");
    let mut at = start;
    while at.checked_add(8).is_some_and(|h| h <= end) {
        r.seek(SeekFrom::Start(at))?;
        let mut b = [0u8; 8];
        r.read_exact(&mut b)?;
        let size = u32::from_be_bytes(b[..4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = b[4..].try_into().unwrap();
        let (body, box_end) = match size {
            1 => {
                let mut l = [0u8; 8];
                r.read_exact(&mut l)?;
                (
                    at + 16,
                    at.checked_add(u64::from_be_bytes(l)).ok_or_else(bad)?,
                )
            }
            0 => (at + 8, end),
            s => (at + 8, at + s),
        };
        if box_end <= at || box_end > end || body > box_end {
            return Err(bad());
        }
        match (&kind, depth) {
            (b"moov", 0) => return walk(r, body, box_end, 1, h),
            (b"trak", 1) if !h.in_trak => {
                h.in_trak = true;
                return walk(r, body, box_end, 2, h);
            }
            (b"edts", 2) => {
                h.edts = Some(at + 4);
                walk(r, body, box_end, 3, h)?;
            }
            (b"mdia", 2) => walk(r, body, box_end, 3, h)?,
            (b"elst", 3) => {
                let mut v = [0u8; 8];
                r.read_exact(&mut v)?;
                let entries = u32::from_be_bytes(v[4..].try_into().unwrap());
                if entries > 0 {
                    if v[0] == 1 {
                        let mut e = [0u8; 16];
                        r.read_exact(&mut e)?;
                        h.media_time = i64::from_be_bytes(e[8..].try_into().unwrap());
                    } else {
                        let mut e = [0u8; 8];
                        r.read_exact(&mut e)?;
                        h.media_time = i32::from_be_bytes(e[4..].try_into().unwrap()) as i64;
                    }
                }
            }
            (b"mdhd", 3) => {
                let mut v = [0u8; 4];
                r.read_exact(&mut v)?;
                let skip = if v[0] == 1 { 16 } else { 8 };
                r.seek(SeekFrom::Current(skip))?;
                let mut t = [0u8; 4];
                r.read_exact(&mut t)?;
                h.timescale = u32::from_be_bytes(t) as u64;
            }
            _ => {}
        }
        at = box_end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn finds_the_edit_list() {
        // elst v0: one entry, duration 1000, media_time 512, rate 1.0.
        let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 1];
        elst.extend(1000u32.to_be_bytes());
        elst.extend(512u32.to_be_bytes());
        elst.extend([0, 1, 0, 0]);
        // mdhd v0: created, modified, timescale 12800, duration.
        let mut mdhd = vec![0u8; 12];
        mdhd.extend(12800u32.to_be_bytes());
        mdhd.extend([0u8; 8]);
        let edts = mp4_box(b"edts", &mp4_box(b"elst", &elst));
        let mdia = mp4_box(b"mdia", &mp4_box(b"mdhd", &mdhd));
        let tkhd = mp4_box(b"tkhd", &[0u8; 20]);
        let trak = mp4_box(b"trak", &[tkhd.clone(), edts, mdia].concat());
        let moov = mp4_box(b"moov", &[mp4_box(b"mvhd", &[0u8; 100]), trak].concat());
        let ftyp = mp4_box(b"ftyp", b"dash0000");
        let file = [ftyp.clone(), moov, mp4_box(b"mdat", &[0u8; 64])].concat();
        let h = mp4_head(&mut std::io::Cursor::new(&file)).unwrap();
        let at = h.edts.unwrap() as usize;
        assert_eq!(&file[at..at + 4], b"edts");
        assert_eq!(h.offset_ms(), 40);
        // No edit list: nothing hidden, no offset.
        let plain = [ftyp, mp4_box(b"moov", &mp4_box(b"trak", &tkhd))].concat();
        let h = mp4_head(&mut std::io::Cursor::new(&plain)).unwrap();
        assert!(h.edts.is_none());
        assert_eq!(h.offset_ms(), 0);
    }

    #[test]
    fn hostile_box_sizes_fail_cleanly() {
        let ftyp = mp4_box(b"ftyp", b"dash0000");
        // A 64-bit size that would wrap around.
        let mut huge = vec![0, 0, 0, 1];
        huge.extend_from_slice(b"moov");
        huge.extend_from_slice(&u64::MAX.to_be_bytes());
        let file = [ftyp.clone(), huge].concat();
        assert!(matches!(
            mp4_head(&mut std::io::Cursor::new(&file)),
            Err(Error::Media(_))
        ));
        // A 64-bit size smaller than its own header.
        let mut tiny = vec![0, 0, 0, 1];
        tiny.extend_from_slice(b"moov");
        tiny.extend_from_slice(&9u64.to_be_bytes());
        let file = [ftyp, tiny, vec![0; 16]].concat();
        assert!(mp4_head(&mut std::io::Cursor::new(&file)).is_err());
        // Edit-list and timescale values at their extremes.
        let h = Head {
            media_time: i64::MAX,
            timescale: 1,
            ..Default::default()
        };
        assert_eq!(h.offset_ms(), 0);
        let h = Head {
            media_time: i64::MAX,
            timescale: u64::MAX,
            ..Default::default()
        };
        assert_eq!(h.offset_ms(), 499);
    }

    #[test]
    fn stream_failures_are_told_apart_from_format_ones() {
        struct Failing;
        impl Read for Failing {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::Net("connection reset".into()).into())
            }
        }
        impl Seek for Failing {
            fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
                Ok(64)
            }
        }
        let e = mp4_head(&mut Failing).unwrap_err();
        assert!(matches!(e, Error::Net(_)), "{e}");
        assert!(stream_error(&e));
        assert!(!stream_error(&Error::Media("no decoder".into())));
    }
}
