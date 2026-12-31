//! YouTube's video-only MP4s: a `moov` that says how to decode, a `sidx` that says where each
//! few seconds begin, then those one after another (`moof` and `mdat`), each from a keyframe.

use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom};

/// Nothing real comes near these; a broken file mustn't ask for all the memory there is.
const MAX_HEAD: u64 = 8 << 20;
const MAX_UNIT: usize = 16 << 20;

/// One encoded picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Unit {
    pub at: u64,
    pub size: usize,
    /// When it's shown, in the track's own time.
    pub pts: i64,
}

#[derive(Debug, Default)]
pub(super) struct Movie {
    /// The H.264 parameter sets, and how many bytes a NAL's length takes.
    pub sets: Vec<Vec<u8>>,
    pub nal: u8,
    pub width: u32,
    pub height: u32,
    /// What fragments leave out: each picture's duration and size.
    defaults: (u32, u32),
    /// Where each fragment is, and when its first picture is shown.
    index: Vec<(u64, i64)>,
    end: u64,
}

fn bad(what: &str) -> Error {
    Error::Media(format!("mp4: {what}"))
}

fn io(e: std::io::Error) -> Error {
    match e.get_ref().and_then(|i| i.downcast_ref::<Error>()) {
        Some(inner) => inner.clone(),
        None => bad(&e.to_string()),
    }
}

/// Numbers from the front of a box; past its end, an error.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).ok_or_else(|| bad("cut short"))?;
        self.0 = b;
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    /// 64 bits where the box is of version 1, else 32.
    fn long(&mut self, version: u8) -> Result<u64> {
        match version {
            0 => Ok(self.u32()?.into()),
            _ => Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap())),
        }
    }

    /// A box's version and flags.
    fn head(&mut self) -> Result<(u8, u32)> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0xFF_FFFF))
    }
}

/// The first box of `kind` in `b`.
fn child<'a>(mut b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    while b.len() >= 8 {
        let size = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
        let body = b.get(8..size)?;
        if &b[4..8] == kind {
            return Some(body);
        }
        b = &b[size..];
    }
    None
}

fn within<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Result<&'a [u8]> {
    path.iter().try_fold(b, |b, kind| {
        child(b, kind).ok_or_else(|| bad(&format!("no {}", String::from_utf8_lossy(*kind))))
    })
}

/// The box at `at`: its kind, where its body begins, where it ends.
fn header(r: &mut (impl Read + Seek), at: u64, end: u64) -> Result<([u8; 4], u64, u64)> {
    r.seek(SeekFrom::Start(at)).map_err(io)?;
    let mut b = [0; 8];
    r.read_exact(&mut b).map_err(io)?;
    let kind = b[4..].try_into().unwrap();
    let (body, size) = match u32::from_be_bytes(b[..4].try_into().unwrap()) {
        0 => (at + 8, end - at),
        1 => {
            r.read_exact(&mut b).map_err(io)?;
            (at + 16, u64::from_be_bytes(b))
        }
        n => (at + 8, n.into()),
    };
    let stop = at.checked_add(size).filter(|&s| s >= body && s <= end);
    Ok((kind, body, stop.ok_or_else(|| bad("bad box size"))?))
}

fn body(r: &mut (impl Read + Seek), from: u64, to: u64) -> Result<Vec<u8>> {
    if to - from > MAX_HEAD {
        return Err(bad("a box too large"));
    }
    let mut b = vec![0; (to - from) as usize];
    r.seek(SeekFrom::Start(from)).map_err(io)?;
    r.read_exact(&mut b).map_err(io)?;
    Ok(b)
}

impl Movie {
    pub fn open(r: &mut (impl Read + Seek)) -> Result<Self> {
        let end = r.seek(SeekFrom::End(0)).map_err(io)?;
        let mut m = Movie {
            end,
            ..Default::default()
        };
        let mut at = 0;
        while at + 8 <= end {
            let (kind, from, to) = header(r, at, end)?;
            match &kind {
                b"moov" => m.moov(&body(r, from, to)?)?,
                b"sidx" if m.index.is_empty() => m.sidx(&body(r, from, to)?, to)?,
                b"moof" => {
                    if m.sets.is_empty() {
                        return Err(bad("pictures before their format"));
                    }
                    // No index: from the start only.
                    if m.index.is_empty() {
                        m.index.push((at, 0));
                    }
                    return Ok(m);
                }
                _ => {}
            }
            at = to;
        }
        Err(bad("no pictures"))
    }

    fn moov(&mut self, b: &[u8]) -> Result<()> {
        let stsd = within(b, &[b"trak", b"mdia", b"minf", b"stbl", b"stsd"])?;
        let entries = stsd.get(8..).ok_or_else(|| bad("cut short"))?;
        let avc1 = child(entries, b"avc1").ok_or_else(|| bad("not H.264"))?;
        let mut v = Bytes(avc1);
        v.take(24)?;
        (self.width, self.height) = (v.u16()?.into(), v.u16()?.into());
        v.take(50)?;
        let mut c = Bytes(within(v.0, &[b"avcC"])?);
        c.take(4)?;
        self.nal = (c.u8()? & 3) + 1;
        for mask in [0x1F, 0xFF] {
            for _ in 0..c.u8()? & mask {
                let n = c.u16()?;
                self.sets.push(c.take(n.into())?.to_vec());
            }
        }
        if let Ok(trex) = within(b, &[b"mvex", b"trex"]) {
            let mut t = Bytes(trex);
            t.take(12)?;
            self.defaults = (t.u32()?, t.u32()?);
        }
        Ok(())
    }

    fn sidx(&mut self, b: &[u8], after: u64) -> Result<()> {
        let mut b = Bytes(b);
        let (version, _) = b.head()?;
        b.take(8)?;
        let mut time = b.long(version)?;
        let mut at = b
            .long(version)?
            .checked_add(after)
            .ok_or_else(|| bad("bad index"))?;
        b.take(2)?;
        for _ in 0..b.u16()? {
            let size = b.u32()? & 0x7FFF_FFFF;
            let lasts = b.u32()?;
            b.take(4)?;
            self.index
                .push((at, i64::try_from(time).unwrap_or(i64::MAX)));
            at += u64::from(size);
            time = time.saturating_add(lasts.into());
        }
        Ok(())
    }

    /// Where the fragment holding `pts` begins.
    pub fn fragment_at(&self, pts: i64) -> u64 {
        let n = self.index.partition_point(|&(_, t)| t <= pts);
        self.index[n.saturating_sub(1)].0
    }

    /// The pictures of the first fragment from `at` on, in the order they're decoded, and where
    /// the next may begin. `None`: there are no more.
    pub fn fragment(
        &self,
        r: &mut (impl Read + Seek),
        mut at: u64,
    ) -> Result<Option<(Vec<Unit>, u64)>> {
        while at + 8 <= self.end {
            let (kind, from, to) = header(r, at, self.end)?;
            if &kind == b"moof" {
                return Ok(Some((self.units(&body(r, from, to)?, at)?, to)));
            }
            at = to;
        }
        Ok(None)
    }

    fn units(&self, moof: &[u8], start: u64) -> Result<Vec<Unit>> {
        let traf = within(moof, &[b"traf"])?;
        let mut h = Bytes(within(traf, &[b"tfhd"])?);
        let (_, flags) = h.head()?;
        h.take(4)?;
        let base = match flags & 0x1 {
            0 => start,
            _ => h.long(1)?,
        };
        if flags & 0x2 != 0 {
            h.take(4)?;
        }
        let (mut lasts, mut size) = self.defaults;
        if flags & 0x8 != 0 {
            lasts = h.u32()?;
        }
        if flags & 0x10 != 0 {
            size = h.u32()?;
        }
        let mut t = Bytes(within(traf, &[b"tfdt"])?);
        let (version, _) = t.head()?;
        let mut dts = i64::try_from(t.long(version)?).map_err(|_| bad("bad time"))?;

        let mut b = Bytes(within(traf, &[b"trun"])?);
        let (_, flags) = b.head()?;
        let count = b.u32()?;
        let offset = match flags & 0x1 {
            0 => 0,
            _ => b.u32()? as i32,
        };
        if flags & 0x4 != 0 {
            b.take(4)?;
        }
        let mut at = base
            .checked_add_signed(offset.into())
            .ok_or_else(|| bad("bad offset"))?;
        let mut all = Vec::new();
        for _ in 0..count {
            let mut or = |flag: u32, other: u32| match flags & flag {
                0 => Ok(other),
                _ => b.u32(),
            };
            let (lasts, size) = (or(0x100, lasts)?, or(0x200, size)?);
            or(0x400, 0)?;
            // Signed in one version of the box; in the other nothing real is that large.
            let shown = or(0x800, 0)? as i32;
            let end = at.checked_add(size.into()).filter(|&e| e <= self.end);
            let end = end.ok_or_else(|| bad("a picture past the end"))?;
            if size as usize > MAX_UNIT {
                return Err(bad("a picture too large"));
            }
            all.push(Unit {
                at,
                size: size as usize,
                pts: dts.saturating_add(shown.into()),
            });
            at = end;
            dts = dts.saturating_add(lasts.into());
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make(kind: &[u8; 4], body: &[&[u8]]) -> Vec<u8> {
        let body = body.concat();
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, &body].concat()
    }

    fn n(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// Two fragments of three pictures (I, P, B), 10 apart from 0 and 30.
    fn file() -> Vec<u8> {
        let avcc = [1, 100, 0, 31, 0xFF, 0xE1, 0, 2, 0x67, 1, 1, 0, 1, 0x68];
        let avc1 = make(
            b"avc1",
            &[
                &[0; 24],
                &n(&[1280 << 16 | 720]),
                &[0; 50],
                &make(b"avcC", &[&avcc]),
            ],
        );
        let stsd = make(b"stsd", &[&n(&[0, 1]), &avc1]);
        let stbl = make(b"minf", &[&make(b"stbl", &[&stsd])]);
        let trak = make(b"trak", &[&make(b"mdia", &[&stbl])]);
        let mvex = make(b"mvex", &[&make(b"trex", &[&n(&[0, 1, 1, 10, 7, 0])])]);
        let moov = make(b"moov", &[&trak, &mvex]);
        let part = |t: u32| {
            let run = |to: u32| {
                make(
                    b"trun",
                    &[&n(&[0xA01, 3, to, 5, 10, 6, 20, 4, u32::MAX - 9])],
                )
            };
            let moof = |to| {
                let tfhd = make(b"tfhd", &[&n(&[0x20000, 1])]);
                let tfdt = make(b"tfdt", &[&n(&[0, t])]);
                make(b"moof", &[&make(b"traf", &[&tfhd, &tfdt, &run(to)])])
            };
            let to = moof(0).len() as u32 + 8;
            [moof(to), make(b"mdat", &[&[9; 15]])].concat()
        };
        let (a, b) = (part(0), part(30));
        let sizes = n(&[
            0,
            1,
            1000,
            10,
            0,
            2,
            a.len() as u32,
            30,
            0,
            b.len() as u32,
            30,
            0,
        ]);
        [
            make(b"ftyp", &[b"dash"]),
            moov,
            make(b"sidx", &[&sizes]),
            a,
            b,
        ]
        .concat()
    }

    #[test]
    fn finds_every_picture_and_its_time() {
        let f = file();
        let mut r = Cursor::new(&f);
        let m = Movie::open(&mut r).unwrap();
        assert_eq!((m.width, m.height, m.nal), (1280, 720, 4));
        assert_eq!(m.sets, [vec![0x67, 1], vec![0x68]]);
        let first = m.fragment_at(0);
        let (a, next) = m.fragment(&mut r, first).unwrap().unwrap();
        assert_eq!(a.iter().map(|u| u.pts).collect::<Vec<_>>(), [10, 30, 10]);
        assert_eq!(a.iter().map(|u| u.size).collect::<Vec<_>>(), [5, 6, 4]);
        assert!(f[a[0].at as usize..][..15].iter().all(|&b| b == 9));
        let (b, end) = m.fragment(&mut r, next).unwrap().unwrap();
        assert_eq!(b[0].pts, 40);
        assert!(m.fragment(&mut r, end).unwrap().is_none());
        // Straight to the second.
        let second = m.fragment_at(45);
        assert!(second > first);
        assert_eq!(m.fragment(&mut r, second).unwrap().unwrap().0, b);
    }

    #[test]
    fn a_broken_file_only_fails() {
        let f = file();
        let all = |f: &[u8]| {
            let mut r = Cursor::new(f);
            let m = Movie::open(&mut r)?;
            let mut at = m.fragment_at(0);
            while let Some((_, next)) = m.fragment(&mut r, at)? {
                at = next;
            }
            Ok::<_, Error>(())
        };
        all(&f).unwrap();
        for i in 0..f.len() {
            let _ = all(&f[..i]);
            for v in [0, 1, 0x7F, 0xFF] {
                let mut g = f.clone();
                g[i] = v;
                let _ = all(&g);
            }
        }
    }
}
