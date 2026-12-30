//! What one program plays, on a Mac: a Core Audio tap on its processes. The system asks the person
//! first ("System Audio Recording"); refused, all that's heard is silence.

use super::{RATE, Sound};
use objc2::{AnyThread, rc::Retained};
use objc2_core_audio::*;
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp};
use objc2_core_foundation::CFDictionary;
use objc2_foundation::*;
use std::ffi::{CStr, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Looked this often for processes that came or went.
const LOOK: Duration = Duration::from_secs(1);
/// Checked this often for being told to stop, when nothing plays.
const WAIT: Duration = Duration::from_millis(200);

/// Samples as they came, and when the first was (the system's ticks).
type Piece = (Vec<f32>, u64);

/// Listens until `stop`, on a thread of its own.
pub fn hear(
    pid: u32,
    stop: &AtomicBool,
    heard: &mut impl FnMut(Sound, Instant),
) -> Result<(), String> {
    let pid = pid as i32;
    let mut of = Vec::new();
    let mut tap: Option<Tap> = None;
    let mut looked: Option<Instant> = None;
    let mut out = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        if looked.is_none_or(|t| t.elapsed() > LOOK) {
            looked = Some(Instant::now());
            let now = processes(pid)?;
            if now != of {
                // The old one first: it may be of a process that's gone.
                drop(tap.take());
                if !now.is_empty() {
                    tap = Some(Tap::new(&now)?);
                }
                of = now;
            }
        }
        let Some(t) = &mut tap else {
            std::thread::sleep(WAIT);
            continue;
        };
        match t.pieces.recv_timeout(WAIT) {
            Ok((piece, ticks)) => {
                let at = when(ticks);
                t.rate.convert(&piece, &mut out);
                if out.iter().all(|&s| s == 0.0) {
                    heard(Sound::Silence(out.len() / 2), at);
                } else {
                    heard(Sound::Of(&out), at);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("the tap ended".into()),
        }
    }
    Ok(())
}

/// When `ticks` was.
fn when(ticks: u64) -> Instant {
    static BASE: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    #[allow(deprecated)] // By the crate, in favour of one more crate.
    let (n, d) = *BASE.get_or_init(|| {
        let mut b = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: plain numbers filled in.
        unsafe { libc::mach_timebase_info(&mut b) };
        (b.numer.max(1), b.denom.max(1))
    });
    // SAFETY: only reads the clock.
    #[allow(deprecated)]
    let since = unsafe { libc::mach_absolute_time() }.saturating_sub(ticks);
    let ns = (u128::from(since) * u128::from(n) / u128::from(d)).min(500_000_000);
    let now = Instant::now();
    now.checked_sub(Duration::from_nanos(ns as u64))
        .unwrap_or(now)
}

fn ok(what: &str, status: i32) -> Result<(), String> {
    match status {
        0 => Ok(()),
        n => Err(format!("{what}: {n}")),
    }
}

fn address(selector: AudioObjectPropertySelector) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

/// Fills `out` with a property's value: how many bytes of it there were.
fn read<T: Copy>(
    of: AudioObjectID,
    selector: AudioObjectPropertySelector,
    out: &mut [T],
) -> Result<u32, String> {
    let mut size = size_of_val(out) as u32;
    // SAFETY: no more than there's room for is written, and only plain numbers are asked for.
    let status = unsafe {
        AudioObjectGetPropertyData(
            of,
            NonNull::from(&address(selector)),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(out).cast(),
        )
    };
    ok("audio property", status).map(|()| size)
}

/// Who the system holds responsible for a process: for WebKit's, the app whose view it serves.
fn responsible(pid: i32) -> i32 {
    type Ask = unsafe extern "C" fn(i32) -> i32;
    static ASK: std::sync::OnceLock<Option<Ask>> = std::sync::OnceLock::new();
    let ask = ASK.get_or_init(|| {
        // SAFETY: a function of the system's of that shape, or null.
        unsafe {
            let f = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_get_pid_responsible_for_pid".as_ptr(),
            );
            std::mem::transmute::<*mut c_void, Option<Ask>>(f)
        }
    });
    // SAFETY: takes any number.
    ask.map_or(pid, |f| unsafe { f(pid) })
}

/// Core Audio's names for the program `pid` and what plays on its behalf.
fn processes(pid: i32) -> Result<Vec<AudioObjectID>, String> {
    let mut all = [0; 1024];
    let size = read(
        kAudioObjectSystemObject as AudioObjectID,
        kAudioHardwarePropertyProcessObjectList,
        &mut all,
    )?;
    let mut ours: Vec<_> = all[..size as usize / size_of::<AudioObjectID>()]
        .iter()
        .copied()
        .filter(|&o| {
            let mut p = [0i32];
            // One that's just gone isn't anyone's.
            read(o, kAudioProcessPropertyPID, &mut p).is_ok()
                && (p[0] == pid || responsible(p[0]) == pid)
        })
        .collect();
    ours.sort_unstable();
    Ok(ours)
}

/// To stereo at [`RATE`], from whatever the tap gives. In straight lines: it's measured, not
/// listened to.
struct Rate {
    step: f64,
    channels: usize,
    /// Where the next frame is, counted from the last of the piece before.
    at: f64,
    last: [f32; 2],
}

impl Rate {
    fn new(rate: f64, channels: usize) -> Self {
        Rate {
            step: rate / f64::from(RATE),
            channels,
            at: 1.0,
            last: [0.0; 2],
        }
    }

    fn convert(&mut self, piece: &[f32], out: &mut Vec<f32>) {
        out.clear();
        let frames = piece.len() / self.channels;
        if frames == 0 {
            return;
        }
        let frame = |i: usize| match i {
            0 => self.last,
            i => {
                let f = &piece[(i - 1) * self.channels..][..self.channels];
                [f[0], f[f.len().min(2) - 1]]
            }
        };
        while self.at <= frames as f64 {
            let i = self.at as usize;
            let part = (self.at - i as f64) as f32;
            let (a, b) = (frame(i), frame((i + 1).min(frames)));
            out.extend([0, 1].map(|c| a[c] + (b[c] - a[c]) * part));
            self.at += self.step;
        }
        self.at -= frames as f64;
        self.last = frame(frames);
    }
}

/// A tap, and the device nobody sees that it's read from.
struct Tap {
    tap: AudioObjectID,
    device: AudioObjectID,
    reader: AudioDeviceIOProcID,
    /// What `piece` sends to.
    to: Box<mpsc::SyncSender<Piece>>,
    pieces: mpsc::Receiver<Piece>,
    rate: Rate,
}

impl Tap {
    fn new(of: &[AudioObjectID]) -> Result<Self, String> {
        let of: Vec<_> = of.iter().map(|&o| NSNumber::new_u32(o)).collect();
        let (to, pieces) = mpsc::sync_channel(256);
        // Taken apart by `drop` from here on, however far it gets.
        let mut t = Tap {
            tap: kAudioObjectUnknown,
            device: kAudioObjectUnknown,
            reader: None,
            to: Box::new(to),
            pieces,
            rate: Rate::new(RATE.into(), 2),
        };
        // SAFETY: valid objects and pointers; `to` outlives the reader it's handed to.
        unsafe {
            let what = CATapDescription::initStereoMixdownOfProcesses(
                CATapDescription::alloc(),
                &NSArray::from_retained_slice(&of),
            );
            what.setName(ns_string!("Ember"));
            what.setPrivate(true);
            ok(
                "audio tap",
                AudioHardwareCreateProcessTap(Some(&what), &mut t.tap),
            )?;
            let mut format = [AudioStreamBasicDescription {
                mSampleRate: 0.0,
                mFormatID: 0,
                mFormatFlags: 0,
                mBytesPerPacket: 0,
                mFramesPerPacket: 0,
                mBytesPerFrame: 0,
                mChannelsPerFrame: 0,
                mBitsPerChannel: 0,
                mReserved: 0,
            }];
            read(t.tap, kAudioTapPropertyFormat, &mut format)?;
            let [f] = format;
            if f.mSampleRate <= 0.0 || f.mBitsPerChannel != 32 {
                return Err("audio tap: of a format unheard of".into());
            }
            t.rate = Rate::new(f.mSampleRate, f.mChannelsPerFrame.max(1) as usize);

            let list = [dictionary(&[
                (kAudioSubTapUIDKey, &what.UUID().UUIDString()),
                (kAudioSubTapDriftCompensationKey, &NSNumber::new_bool(true)),
            ])];
            let device = dictionary(&[
                (kAudioAggregateDeviceNameKey, ns_string!("Ember")),
                (
                    kAudioAggregateDeviceUIDKey,
                    &NSString::from_str(&format!("ember-{}", NSUUID::UUID().UUIDString())),
                ),
                (kAudioAggregateDeviceIsPrivateKey, &NSNumber::new_bool(true)),
                (
                    kAudioAggregateDeviceTapListKey,
                    &NSArray::from_retained_slice(&list),
                ),
            ]);
            let device: &CFDictionary = &*Retained::as_ptr(&device).cast();
            ok(
                "audio tap's device",
                AudioHardwareCreateAggregateDevice(device, NonNull::from(&mut t.device)),
            )?;
            ok(
                "audio tap's reader",
                AudioDeviceCreateIOProcID(
                    t.device,
                    Some(piece),
                    (&raw const *t.to).cast_mut().cast(),
                    NonNull::from(&mut t.reader),
                ),
            )?;
            ok("audio tap's start", AudioDeviceStart(t.device, t.reader))?;
        }
        Ok(t)
    }
}

fn dictionary(
    of: &[(&CStr, &objc2::runtime::AnyObject)],
) -> Retained<NSDictionary<NSString, objc2::runtime::AnyObject>> {
    let keys: Vec<_> = of
        .iter()
        .map(|(k, _)| NSString::from_str(&k.to_string_lossy()))
        .collect();
    let keys: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let values: Vec<_> = of.iter().map(|(_, v)| *v).collect();
    NSDictionary::from_slices(&keys, &values)
}

/// Core Audio hands over what was played. Nobody hears this thread, so it may ask for memory.
unsafe extern "C-unwind" fn piece(
    _: AudioObjectID,
    _: NonNull<AudioTimeStamp>,
    input: NonNull<AudioBufferList>,
    at: NonNull<AudioTimeStamp>,
    _: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    to: *mut c_void,
) -> i32 {
    // SAFETY: `Tap::to`, there until the reader is gone; buffers valid during this call.
    unsafe {
        let to = &*to.cast::<mpsc::SyncSender<Piece>>();
        let list = input.as_ref();
        if list.mNumberBuffers > 0 {
            let b = &list.mBuffers[0];
            if !b.mData.is_null() {
                let n = b.mDataByteSize as usize / size_of::<f32>();
                let s = std::slice::from_raw_parts(b.mData.cast::<f32>(), n);
                // Full: whoever listens is behind, and does without.
                let _ = to.try_send((s.to_vec(), at.as_ref().mHostTime));
            }
        }
    }
    0
}

impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: each only if it was made, in the order opposite to that.
        unsafe {
            if self.reader.is_some() {
                AudioDeviceStop(self.device, self.reader);
                AudioDeviceDestroyIOProcID(self.device, self.reader);
            }
            if self.device != kAudioObjectUnknown {
                AudioHardwareDestroyAggregateDevice(self.device);
            }
            if self.tap != kAudioObjectUnknown {
                AudioHardwareDestroyProcessTap(self.tap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_rate_keeps_its_length_and_pitch() {
        for (rate, channels) in [(44_100.0, 2), (48_000.0, 2), (96_000.0, 2), (44_100.0, 1)] {
            let mut r = Rate::new(rate, channels);
            let hz = 441.0;
            let song: Vec<f32> = (0..rate as usize)
                .flat_map(|i| {
                    let s = (i as f64 / rate * hz * std::f64::consts::TAU).sin() as f32;
                    std::iter::repeat_n(s, channels)
                })
                .collect();
            let (mut all, mut out) = (Vec::new(), Vec::new());
            for p in song.chunks(512 * channels) {
                r.convert(p, &mut out);
                all.extend_from_slice(&out);
            }
            assert!((all.len() as i64 / 2 - i64::from(RATE)).abs() <= 2);
            for (i, f) in all.as_chunks::<2>().0.iter().enumerate().skip(10) {
                let want = (i as f64 / f64::from(RATE) * hz * std::f64::consts::TAU).sin();
                assert!(
                    (f64::from(f[0]) - want).abs() < 0.07,
                    "{rate} {channels} {i}"
                );
                assert_eq!(f[0], f[1]);
            }
        }
    }
}
