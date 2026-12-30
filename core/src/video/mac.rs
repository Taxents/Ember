//! Pictures by VideoToolbox, on the GPU wherever there's one for it.

use super::fmp4::{Movie, Unit};
use super::mp4_head;
use crate::audio::stream::HttpStream;
use crate::yt::{Resolver, VideoInfo};
use crate::{Error, Result};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, kCFAllocatorNull,
};
use objc2_core_media::*;
use objc2_core_video::*;
use objc2_video_toolbox::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};
use std::ptr::{NonNull, null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A decoded picture, still where the decoder put it.
pub(super) type Sample = CFRetained<CVPixelBuffer>;

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
}

/// The video's thread gives way to the window's. No lower than this: the system lets threads that
/// matter less sleep on by some 25 ms, and each picture would be late by that.
pub(super) fn give_way() {
    const QOS_CLASS_DEFAULT: u32 = 0x15;
    // SAFETY: only this thread's priority changes.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_DEFAULT, 0) };
}

/// Windows' decoder has to be started; this one is just there.
pub(super) struct Mf;

impl Mf {
    pub(super) fn start() -> Result<Self> {
        Ok(Mf)
    }
}

fn ok(what: &str, status: i32) -> Result<()> {
    match status {
        0 => Ok(()),
        n => Err(Error::Media(format!("{what}: {n}"))),
    }
}

/// Takes what a function that creates something put in `p`.
fn made<T: objc2_core_foundation::Type>(what: &str, p: *mut T) -> Result<CFRetained<T>> {
    let p = NonNull::new(p).ok_or_else(|| Error::Media(format!("{what}: nothing made")))?;
    // SAFETY: ours to release, as the functions this is used for say.
    Ok(unsafe { CFRetained::from_raw(p) })
}

/// The decoder gives its picture before the call that asked for it returns.
unsafe extern "C-unwind" fn decoded(
    out: *mut c_void,
    _: *mut c_void,
    status: i32,
    _: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _: CMTime,
    _: CMTime,
) {
    // SAFETY: `Decoder::out`, which nothing else touches meanwhile.
    let out = unsafe { &mut *out.cast::<Out>() };
    // SAFETY: a valid picture or null, kept past this call.
    let image = NonNull::new(image).map(|p| unsafe { CFRetained::retain(p) });
    *out = (status, image);
}

type Out = (i32, Option<Sample>);

pub(super) struct Decoder {
    stream: HttpStream,
    cancel: Arc<AtomicBool>,
    movie: Movie,
    timescale: i64,
    format: CFRetained<CMFormatDescription>,
    session: CFRetained<VTDecompressionSession>,
    /// Where `decoded` leaves its picture.
    out: Box<std::cell::UnsafeCell<Out>>,
    /// Where the next fragment begins.
    next: u64,
    /// This fragment's pictures still to be decoded, and all of their times still to be shown.
    units: VecDeque<Unit>,
    order: VecDeque<i64>,
    /// Decoded ahead of their time: later pictures are made from them.
    ahead: Vec<(i64, Sample)>,
    data: Vec<u8>,
    frame: Vec<u8>,
    /// The hidden edit list's start: frame times are this much later than their place in the
    /// song.
    pub(super) offset_ms: i64,
    pub(super) hardware: bool,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Decoder {
    pub(super) fn open(
        info: &VideoInfo,
        resolver: &Arc<Resolver>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Self> {
        let r = resolver.clone();
        let (vid, height) = (info.video_id.clone(), info.height);
        let refresh = Box::new(move || {
            r.invalidate_video(&vid);
            r.resolve_video(&vid, height)?
                .map(|v| v.url)
                .ok_or_else(|| Error::Unavailable(format!("{vid}: no video format")))
        });
        let mut stream = HttpStream::open(info.url.clone(), info.content_length, refresh)?;
        let head = mp4_head(&mut stream)?;
        let timescale = i64::try_from(head.timescale).unwrap_or(0);
        if timescale == 0 {
            return Err(Error::Media("mp4: no timescale".into()));
        }
        let movie = Movie::open(&mut stream)?;
        let format = format(&movie)?;
        let out = Box::new(std::cell::UnsafeCell::new((0, None)));
        let session = session(&format, out.get())?;
        Ok(Decoder {
            next: movie.fragment_at(0),
            hardware: hardware(&session),
            width: movie.width,
            height: movie.height,
            frame: Vec::new(),
            stream,
            cancel: cancel.clone(),
            movie,
            timescale,
            format,
            session,
            out,
            units: VecDeque::new(),
            order: VecDeque::new(),
            ahead: Vec::new(),
            data: Vec::new(),
            offset_ms: head.offset_ms(),
        })
    }

    fn ms(&self, pts: i64) -> i64 {
        let ms = i128::from(pts) * 1000 / i128::from(self.timescale);
        i64::try_from(ms).unwrap_or(i64::MAX) - self.offset_ms
    }

    /// The next frame and its time in ms, or `None` at the end.
    pub(super) fn read(&mut self) -> Result<Option<(i64, Sample)>> {
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if let Some(&due) = self.order.front()
                && let Some(i) = self.ahead.iter().position(|(pts, _)| *pts == due)
            {
                self.order.pop_front();
                return Ok(Some((self.ms(due), self.ahead.swap_remove(i).1)));
            }
            if let Some(u) = self.units.pop_front() {
                match self.decode(u)? {
                    Some(s) => self.ahead.push((u.pts, s)),
                    // Given up on: nobody waits for it.
                    None => {
                        if let Some(i) = self.order.iter().position(|&p| p == u.pts) {
                            self.order.remove(i);
                        }
                    }
                }
                continue;
            }
            let Some((units, next)) = self.movie.fragment(&mut self.stream, self.next)? else {
                return Ok(None);
            };
            self.next = next;
            let mut order: Vec<_> = units.iter().map(|u| u.pts).collect();
            order.sort_unstable();
            (self.units, self.order) = (units.into(), order.into());
            self.ahead.clear();
        }
    }

    fn decode(&mut self, u: Unit) -> Result<Option<Sample>> {
        let net = |e: std::io::Error| match e.get_ref().and_then(|i| i.downcast_ref::<Error>()) {
            Some(inner) => inner.clone(),
            None => Error::Net(e.to_string()),
        };
        self.data.resize(u.size, 0);
        self.stream.seek(SeekFrom::Start(u.at)).map_err(net)?;
        self.stream.read_exact(&mut self.data).map_err(net)?;
        let mut block = null_mut();
        let mut sample = null_mut();
        // SAFETY: `data` isn't touched before the picture is made and both of these are gone; the
        // out pointers are valid.
        unsafe {
            ok(
                "video data",
                CMBlockBuffer::create_with_memory_block(
                    None,
                    self.data.as_mut_ptr().cast(),
                    self.data.len(),
                    kCFAllocatorNull,
                    null(),
                    0,
                    self.data.len(),
                    0,
                    NonNull::from(&mut block),
                ),
            )?;
            let block = made("video data", block)?;
            ok(
                "video sample",
                CMSampleBuffer::create_ready(
                    None,
                    Some(&block),
                    Some(&self.format),
                    1,
                    0,
                    null(),
                    1,
                    &self.data.len(),
                    NonNull::from(&mut sample),
                ),
            )?;
            let sample = made("video sample", sample)?;
            *self.out.get() = (0, None);
            let mut status =
                self.session
                    .decode_frame(&sample, VTDecodeFrameFlags(0), null_mut(), null_mut());
            let (failed, image) = std::mem::take(&mut *self.out.get());
            if status == 0 {
                status = failed;
            }
            // Taken away, as when the Mac slept: another one, from the next keyframe on.
            if status == kVTInvalidSessionErr {
                self.session.invalidate();
                self.session = session(&self.format, self.out.get())?;
                return Ok(None);
            }
            // A picture missing what it's made from isn't the end of the video.
            if status == kVTVideoDecoderBadDataErr {
                return Ok(None);
            }
            ok("video decoder", status)?;
            // What the stream itself says, should its file have it wrong.
            if let Some(i) = &image {
                self.width = CVPixelBufferGetWidth(i) as u32;
                self.height = CVPixelBufferGetHeight(i) as u32;
            }
            Ok(image)
        }
    }

    pub(super) fn seek(&mut self, ms: i64) -> Result<()> {
        let pts = i128::from((ms + self.offset_ms).max(0)) * i128::from(self.timescale) / 1000;
        self.next = self
            .movie
            .fragment_at(i64::try_from(pts).unwrap_or(i64::MAX));
        self.units.clear();
        self.order.clear();
        self.ahead.clear();
        Ok(())
    }

    /// Reads a frame back into RGBA.
    pub(super) fn copy(&mut self, sample: &Sample) -> Result<&[u8]> {
        let (w, h) = (
            CVPixelBufferGetWidth(sample),
            CVPixelBufferGetHeight(sample),
        );
        self.frame.resize(w * h * 4, 0);
        let flags = CVPixelBufferLockFlags::ReadOnly;
        // SAFETY: read only while locked, and only the rows it says it has.
        unsafe {
            ok("video frame", CVPixelBufferLockBaseAddress(sample, flags))?;
            let from = CVPixelBufferGetBaseAddress(sample).cast::<u8>();
            let pitch = CVPixelBufferGetBytesPerRow(sample);
            if !from.is_null() && pitch >= w * 4 {
                for (y, out) in self.frame.chunks_exact_mut(w * 4).enumerate() {
                    let row = std::slice::from_raw_parts(from.add(y * pitch), w * 4);
                    let out = out.as_chunks_mut::<4>().0;
                    for (o, i) in out.iter_mut().zip(row.as_chunks::<4>().0) {
                        *o = [i[2], i[1], i[0], 255];
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(sample, flags);
        }
        Ok(&self.frame)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Before `out` goes: nothing is given to it after this.
        // SAFETY: a valid session.
        unsafe { self.session.invalidate() };
    }
}

fn format(m: &Movie) -> Result<CFRetained<CMFormatDescription>> {
    let mut sets = Vec::new();
    for s in &m.sets {
        sets.push(NonNull::from(
            s.first()
                .ok_or_else(|| Error::Media("mp4: an empty format".into()))?,
        ));
    }
    let mut sizes: Vec<usize> = m.sets.iter().map(Vec::len).collect();
    let mut out = null();
    // SAFETY: as many sets as sizes, all of them there until it returns.
    unsafe {
        ok(
            "video format",
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                m.sets.len(),
                NonNull::new_unchecked(sets.as_mut_ptr()),
                NonNull::new_unchecked(sizes.as_mut_ptr()),
                m.nal.into(),
                NonNull::from(&mut out),
            ),
        )?;
    }
    made("video format", out.cast_mut())
}

/// `out` must outlive the session, or its being invalidated.
fn session(
    format: &CMFormatDescription,
    out: *mut Out,
) -> Result<CFRetained<VTDecompressionSession>> {
    let call = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(decoded),
        decompressionOutputRefCon: out.cast(),
    };
    let mut session = null_mut();
    // SAFETY: CoreVideo's own key, and a number for it; valid pointers.
    unsafe {
        let want: CFRetained<CFDictionary<CFString, CFNumber>> = CFDictionary::from_slices(
            &[kCVPixelBufferPixelFormatTypeKey],
            &[&*CFNumber::new_i64(kCVPixelFormatType_32BGRA.into())],
        );
        ok(
            "video decoder",
            VTDecompressionSession::create(
                None,
                format,
                None,
                Some(want.as_opaque()),
                &call,
                NonNull::from(&mut session),
            ),
        )?;
    }
    made("video decoder", session)
}

fn hardware(session: &VTDecompressionSession) -> bool {
    let mut on: *const CFBoolean = null();
    // SAFETY: a property that is a boolean; what's copied is released here.
    unsafe {
        let r = VTSessionCopyProperty(
            session,
            kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
            None,
            (&raw mut on).cast(),
        );
        r == 0 && made("", on.cast_mut()).is_ok_and(|b| b.as_bool())
    }
}
