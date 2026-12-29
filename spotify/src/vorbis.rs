//! A Spotify song as an Ember [`Source`]: Ogg Vorbis, encrypted, read while it downloads.
//!
//! The pages are walked here rather than by a general Ogg reader, which would fetch the end of
//! the file before the first note (for its length) and wait on the network while decoding. A
//! page is decoded whole, and the sample count written on it places its audio exactly: so the
//! encoder's padding goes, and seeks land on the frame asked for.

use aes::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use music_core::audio::source::Source;
use music_core::audio::stream::HttpStream;
use music_core::{Error, Result};
use std::io::{Read, Seek, SeekFrom};
use symphonia::core::codecs::audio::well_known::CODEC_ID_VORBIS;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::packet::Packet;
use symphonia::core::units::{Duration, Timestamp};

type Aes = ctr::Ctr128BE<aes::Aes128>;
const IV: [u8; 16] = [
    0x72, 0xe0, 0x67, 0xfb, 0xdd, 0xcb, 0xcf, 0x77, 0xeb, 0xe8, 0xbc, 0x64, 0x3f, 0x63, 0x0d, 0x93,
];
/// Spotify's own header, before the Ogg stream starts.
const HEADER: u64 = 0xa7;
/// The largest page there can be: 27 bytes, 255 lengths, 255 × 255 of data.
const PAGE_MAX: u64 = 27 + 255 + 255 * 255;
/// Pages here are far smaller than that; reading starts once this much is there.
const AHEAD: u64 = 16 * 1024;
/// A bisection within this much audio of its target reads on from there.
const NEAR: i64 = 44_100;

/// The bytes of a song, wherever they come from (the download; a file in tests).
pub trait Bytes: Read + Seek + Send {
    fn len(&self) -> u64;
    fn stalled(&self, ahead: u64) -> bool;
    /// Whether reads wait for the network, or fail with `WouldBlock`.
    fn wait(&mut self, on: bool);
}

impl Bytes for HttpStream {
    fn len(&self) -> u64 {
        HttpStream::len(self)
    }
    fn stalled(&self, ahead: u64) -> bool {
        HttpStream::stalled(self, ahead)
    }
    fn wait(&mut self, on: bool) {
        self.set_nonblocking(!on);
    }
}

struct Page {
    /// Where it starts, and how long it is.
    at: u64,
    len: u64,
    /// The sample its last whole packet ends at; -1: no packet ends on it.
    end: i64,
    last: bool,
    /// It starts with the rest of the page before's last packet.
    continued: bool,
    serial: u32,
    lengths: Vec<u8>,
    data: Vec<u8>,
}

pub struct Vorbis<B> {
    src: B,
    cipher: Aes,
    dec: Box<dyn AudioDecoder>,
    rate: u32,
    ch: usize,
    serial: u32,
    total: Option<u64>,
    /// The first page with audio on it, and the next one to read.
    start: u64,
    at: u64,
    /// A packet still going when its page ended.
    partial: Vec<u8>,
    /// Decoded nothing since opening or a seek: the first packet only primes the decoder.
    fresh: bool,
    /// The frame that comes next; `None` until a page says (after a seek).
    next: Option<i64>,
    /// Frames before this are dropped (a seek lands a page early).
    skip_until: i64,
    done: bool,
    pcm: Vec<f32>,
    tmp: Vec<f32>,
}

fn media(e: impl std::fmt::Display) -> Error {
    Error::Media(format!("vorbis: {e}"))
}

fn io(e: std::io::Error) -> Error {
    match e.kind() {
        std::io::ErrorKind::WouldBlock => Error::WouldBlock,
        _ => match e.downcast::<Error>() {
            Ok(e) => e,
            Err(e) => Error::Net(e.to_string()),
        },
    }
}

impl<B: Bytes> Vorbis<B> {
    /// Waits for the headers (the start of the file). `length_ms`: what the catalogue says,
    /// good enough to show and to aim seeks by.
    pub fn open(mut src: B, key: &[u8; 16], length_ms: Option<u64>) -> Result<Self> {
        src.wait(true);
        let mut cipher = Aes::new(key.into(), &IV.into());
        // The identification, comment and setup packets; the audio starts on a page of its own.
        let (mut at, mut serial) = (HEADER, None);
        let mut packets: Vec<Vec<u8>> = Vec::new();
        let mut partial = Vec::new();
        while packets.len() < 3 {
            let p = page(&mut src, &mut cipher, at)?;
            if *serial.get_or_insert(p.serial) != p.serial {
                return Err(media("more than one stream"));
            }
            at = p.at + p.len;
            split(&p, &mut partial, |b| packets.push(b.to_vec()));
        }
        let ident = &packets[0];
        if ident.len() != 30 || &ident[..7] != b"\x01vorbis" {
            return Err(media("not a Vorbis stream"));
        }
        let ch = ident[11] as usize;
        let rate = u32::from_le_bytes(ident[12..16].try_into().expect("four bytes"));
        if ch == 0 || rate == 0 {
            return Err(media("no channels or rate"));
        }
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_VORBIS)
            .with_sample_rate(rate)
            .with_extra_data([&packets[0][..], &packets[2]].concat().into());
        let dec = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(media)?;
        // From here on the decoder thread reads: never wait on the network there.
        src.wait(false);
        Ok(Vorbis {
            src,
            cipher,
            dec,
            rate,
            ch,
            serial: serial.unwrap_or_default(),
            total: length_ms.map(|ms| ms * rate as u64 / 1000),
            start: at,
            at,
            partial: Vec::new(),
            fresh: true,
            next: Some(0),
            skip_until: 0,
            done: false,
            pcm: Vec::new(),
            tmp: Vec::new(),
        })
    }

    /// Decodes one packet onto `pcm`.
    fn decode(&mut self, data: &[u8]) {
        let p = Packet::new(self.serial, Timestamp::ZERO, Duration::ZERO, data);
        match self.dec.decode(&p) {
            // The first packet has nothing before it to overlap with: no sound of its own.
            Ok(_) if std::mem::take(&mut self.fresh) => {}
            Ok(b) => {
                self.tmp.resize(b.samples_interleaved(), 0.0);
                b.copy_to_slice_interleaved(&mut self.tmp);
                self.pcm.extend_from_slice(&self.tmp);
            }
            Err(e) => log::warn!("vorbis decode error: {e}"),
        }
    }

    /// The first page of this stream starting at or after `at`.
    fn sync(&mut self, mut at: u64) -> Result<Option<Page>> {
        const PIECE: u64 = 4096;
        let stop = (at + PAGE_MAX).min(self.src.len());
        let mut buf = Vec::new();
        while at + 27 < stop {
            let n = PIECE.min(self.src.len() - at) as usize;
            buf.resize(n, 0);
            read_at(&mut self.src, &mut self.cipher, at, &mut buf)?;
            for i in memfind(&buf, b"OggS") {
                match page(&mut self.src, &mut self.cipher, at + i as u64) {
                    Ok(p) if p.serial == self.serial => return Ok(Some(p)),
                    // "OggS" inside the music.
                    Ok(_) | Err(Error::Media(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            at += n as u64 - 3;
        }
        Ok(None)
    }

    /// Where to read from for `target`: the start of a page that ends before it. Aims by how
    /// far in it should be, so a couple of looks are enough and little is downloaded for it.
    fn find(&mut self, target: i64) -> Result<u64> {
        let (mut lo, mut lo_t) = (self.start, 0i64);
        let mut hi = self.src.len();
        let mut hi_t = self.total.map_or(i64::MAX, |t| t as i64).max(target + 1);
        for _ in 0..24 {
            if hi.saturating_sub(lo) <= PAGE_MAX || target - lo_t <= NEAR {
                break;
            }
            let share = (target - lo_t) as f64 / (hi_t - lo_t).max(1) as f64;
            // A little early: a page past the target only narrows the other side.
            let aim = lo + ((hi - lo) as f64 * share) as u64;
            let mid = aim.saturating_sub(AHEAD).clamp(lo + 1, hi - 1);
            let mut found = self.sync(mid)?;
            while let Some(p) = found.as_ref().filter(|p| p.end < 0) {
                found = self.sync(p.at + p.len)?;
            }
            match found {
                Some(p) if p.at < hi && p.end < target => (lo, lo_t) = (p.at, p.end),
                Some(p) if p.at < hi => (hi, hi_t) = (mid, p.end),
                _ => hi = mid,
            }
        }
        Ok(lo)
    }
}

impl<B: Bytes> Source for Vorbis<B> {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn total_frames(&self) -> Option<u64> {
        self.total
    }

    fn stalled(&self) -> bool {
        !self.done && self.src.stalled(AHEAD)
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool> {
        if self.done || self.at >= self.src.len() {
            return Ok(false);
        }
        // Not all there yet: `at` hasn't moved, so the next call reads the same page.
        let p = page(&mut self.src, &mut self.cipher, self.at)?;
        self.at = p.at + p.len;
        self.done = p.last || self.at >= self.src.len();
        if p.serial != self.serial {
            return Ok(true);
        }
        if !p.continued {
            self.partial.clear();
        }
        self.pcm.clear();
        let mut partial = std::mem::take(&mut self.partial);
        // After a seek, the end of a packet whose start wasn't read is no use.
        let orphan = p.continued && partial.is_empty();
        let mut n = 0;
        split(&p, &mut partial, |packet| {
            if !(orphan && n == 0) {
                self.decode(packet);
            }
            n += 1;
        });
        self.partial = partial;
        let frames = (self.pcm.len() / self.ch) as i64;
        // The page says where it ends. On the last one that cuts the encoder's padding off, so
        // there the start has to come from the page before.
        let (first, end) = match self.next {
            Some(next) if p.last && p.end >= 0 => (next, p.end.min(next + frames)),
            _ if p.end >= 0 => (p.end - frames, p.end),
            Some(next) => (next, next + frames),
            None => return Ok(!self.done),
        };
        self.next = Some(end);
        let from = (self.skip_until.max(0) - first).clamp(0, frames);
        let to = (end - first).clamp(from, frames);
        let ch = self.ch;
        music_core::audio::source::push_stereo(
            out,
            &self.pcm[from as usize * ch..to as usize * ch],
            ch,
            1.0,
        );
        Ok(!self.done)
    }

    fn seek(&mut self, frame: u64) -> Result<()> {
        // A few looks around the file; each may wait for its piece of the download.
        self.src.wait(true);
        let at = self.find(frame as i64);
        self.src.wait(false);
        self.at = at?;
        self.next = (self.at == self.start).then_some(0);
        self.skip_until = frame as i64;
        self.partial.clear();
        self.fresh = true;
        self.done = false;
        self.dec.reset();
        Ok(())
    }
}

fn read_at(src: &mut impl Bytes, cipher: &mut Aes, at: u64, out: &mut [u8]) -> Result<()> {
    src.seek(SeekFrom::Start(at)).map_err(io)?;
    src.read_exact(out).map_err(io)?;
    cipher.seek(at);
    cipher.apply_keystream(out);
    Ok(())
}

/// The page starting at `at`.
fn page(src: &mut impl Bytes, cipher: &mut Aes, at: u64) -> Result<Page> {
    let mut h = [0u8; 27];
    read_at(src, cipher, at, &mut h)?;
    if &h[..5] != b"OggS\0" {
        return Err(media("no page where one should be"));
    }
    let mut lengths = vec![0; h[26] as usize];
    read_at(src, cipher, at + 27, &mut lengths)?;
    let body: u64 = lengths.iter().map(|&l| l as u64).sum();
    let mut data = vec![0; body as usize];
    let start = at + 27 + lengths.len() as u64;
    read_at(src, cipher, start, &mut data)?;
    Ok(Page {
        at,
        len: start + body - at,
        end: i64::from_le_bytes(h[6..14].try_into().expect("eight bytes")),
        last: h[5] & 4 != 0,
        continued: h[5] & 1 != 0,
        serial: u32::from_le_bytes(h[14..18].try_into().expect("four bytes")),
        lengths,
        data,
    })
}

/// Hands over the packets that end on a page; what's left of the last one stays in `partial`.
fn split(p: &Page, partial: &mut Vec<u8>, mut packet: impl FnMut(&[u8])) {
    let (mut from, mut to) = (0, 0);
    for &l in &p.lengths {
        to += l as usize;
        if l < 255 {
            if partial.is_empty() {
                packet(&p.data[from..to]);
            } else {
                partial.extend_from_slice(&p.data[from..to]);
                packet(partial);
                partial.clear();
            }
            from = to;
        }
    }
    partial.extend_from_slice(&p.data[from..to]);
}

fn memfind<'a>(hay: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    hay.windows(needle.len())
        .enumerate()
        .filter(move |(_, w)| *w == needle)
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const KEY: [u8; 16] = *b"not a real key!!";
    /// 20.5 s of two sweeps, made with ffmpeg.
    const SWEEP: &[u8] = include_bytes!("../tests/data/sweep.ogg");

    /// The file as Spotify would serve it; while `.1`, every fourth read isn't there yet.
    struct Served(Cursor<Vec<u8>>, bool, u32);

    impl Read for Served {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.2 += 1;
            if self.1 && self.2.is_multiple_of(4) {
                return Err(Error::WouldBlock.into());
            }
            self.0.read(out)
        }
    }
    impl Seek for Served {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(to)
        }
    }
    impl Bytes for Served {
        fn len(&self) -> u64 {
            self.0.get_ref().len() as u64
        }
        fn stalled(&self, _: u64) -> bool {
            false
        }
        fn wait(&mut self, _: bool) {
            self.1 = false;
        }
    }

    fn open() -> Vorbis<Served> {
        let mut file = vec![0; HEADER as usize];
        file.extend_from_slice(SWEEP);
        Aes::new(&KEY.into(), &IV.into()).apply_keystream(&mut file);
        Vorbis::open(Served(Cursor::new(file), false, 0), &KEY, Some(20_500)).unwrap()
    }

    fn drain(v: &mut Vorbis<Served>) -> Vec<f32> {
        let mut out = Vec::new();
        while v.read(&mut out).unwrap() {}
        out
    }

    #[test]
    fn plays_every_sample_and_no_padding() {
        let mut v = open();
        assert_eq!(v.rate(), 44_100);
        assert_eq!(v.total_frames(), Some(904_050));
        let all = drain(&mut v);
        assert_eq!(all.len() / 2, 904_050);
        // The sweeps start at zero (nothing cut off the front) and the left one is the louder.
        assert!(all[..4].iter().all(|s| s.abs() < 0.06), "{:?}", &all[..4]);
        let peak = |c: usize| {
            all.iter()
                .skip(c)
                .step_by(2)
                .fold(0f32, |m, s| m.max(s.abs()))
        };
        assert!((0.35..0.5).contains(&peak(0)), "{}", peak(0));
        assert!((0.25..0.4).contains(&peak(1)), "{}", peak(1));
    }

    #[test]
    fn matches_a_general_ogg_reader() {
        use symphonia::core::formats::probe::Hint;
        use symphonia::core::formats::{FormatOptions, TrackType};
        use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
        let mss = MediaSourceStream::new(
            Box::new(Cursor::new(SWEEP)),
            MediaSourceStreamOptions::default(),
        );
        let mut f = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                mss,
                FormatOptions::default(),
                Default::default(),
            )
            .unwrap();
        let params = f
            .default_track(TrackType::Audio)
            .unwrap()
            .codec_params
            .clone();
        let mut dec = symphonia::default::get_codecs()
            .make_audio_decoder(
                params.as_ref().unwrap().audio().unwrap(),
                &Default::default(),
            )
            .unwrap();
        let (mut theirs, mut tmp) = (Vec::new(), Vec::new());
        while let Ok(Some(p)) = f.next_packet() {
            let b = dec.decode(&p).unwrap();
            tmp.resize(b.samples_interleaved(), 0f32);
            b.copy_to_slice_interleaved(&mut tmp);
            theirs.extend_from_slice(&tmp);
        }
        let ours = drain(&mut open());
        // Lined up at the start; theirs may keep padding at the end.
        let off = (0..4096).find(|o| {
            theirs[o * 2..]
                .iter()
                .zip(&ours[..8000])
                .all(|(a, b)| (a - b).abs() < 1e-5)
        });
        assert!(off.is_some(), "no alignment");
    }

    #[test]
    fn seeks_land_on_the_frame() {
        let all = drain(&mut open());
        let mut v = open();
        for frame in [
            441_000u64, 44_100, 903_000, 0, 700_001, 12, 220_500, 904_049,
        ] {
            v.seek(frame).unwrap();
            let rest = drain(&mut v);
            let want = &all[frame as usize * 2..];
            assert_eq!(rest.len(), want.len(), "from {frame}");
            let worst = rest
                .iter()
                .zip(want)
                .fold(0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(worst < 1e-4, "from {frame}: off by {worst}");
        }
    }

    #[test]
    fn a_read_that_must_wait_loses_nothing() {
        let all = drain(&mut open());
        let mut v = open();
        v.src.1 = true;
        let (mut out, mut waits) = (Vec::new(), 0);
        loop {
            match v.read(&mut out) {
                Ok(true) => v.src.1 = true,
                Ok(false) => break,
                Err(Error::WouldBlock) => {
                    waits += 1;
                    // The rest arrives.
                    v.src.1 = false;
                }
                Err(e) => panic!("{e}"),
            }
        }
        assert!(waits > 10);
        assert!(out == all);
    }

    #[test]
    fn a_wrong_key_is_an_error_not_noise() {
        let file = SWEEP.to_vec();
        assert!(Vorbis::open(Served(Cursor::new(file), false, 0), &KEY, None).is_err());
    }
}
