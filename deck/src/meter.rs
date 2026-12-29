//! How loud a browser is, for a player whose page can't reach its own sound: Windows hands over
//! what that one program plays, which is measured and let go of.

use music_core::audio::output::Meter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, Ref, Result, implement};

const RATE: u32 = 48_000;
/// 32-bit float samples, as `WAVEFORMATEX` numbers them.
const FLOAT: u16 = 3;
/// Checked this often for being told to stop, when nothing plays (ms).
const WAIT: u32 = 200;

/// Measuring until dropped.
pub struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Tells `heard` how loud the program `pid` and its helpers are, about a hundred times a second
/// while they play: four bands, bass first.
pub fn run(pid: u32, heard: impl Fn([f32; 4]) + Send + 'static) -> Running {
    let stop = Arc::new(AtomicBool::new(false));
    let told = stop.clone();
    let _ = std::thread::Builder::new()
        .name("player-meter".into())
        .spawn(move || {
            // SAFETY: COM for this thread alone, let go of before it ends.
            unsafe {
                let ours = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                if let Err(e) = listen(pid, &told, &heard) {
                    log::warn!("player: its loudness can't be measured: {e}");
                }
                if ours {
                    CoUninitialize();
                }
            }
        });
    Running(stop)
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Opened(mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Opened_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

unsafe fn open(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let mut what = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // Points into `what`, so it mustn't be cleared as if it owned that.
        let params = std::mem::ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of_val(&what) as u32,
                            pBlobData: (&raw mut what).cast(),
                        },
                    },
                    ..Default::default()
                }),
            },
        });
        let (tx, rx) = mpsc::channel();
        let done: IActivateAudioInterfaceCompletionHandler = Opened(tx).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *params),
            &done,
        )?;
        let _ = rx.recv();
        let mut hr = windows::core::HRESULT(0);
        let mut client = None;
        op.GetActivateResult(&mut hr, &mut client)?;
        hr.ok()?;
        client
            .ok_or_else(windows::core::Error::empty)?
            .cast::<IAudioClient>()
    }
}

struct Signal(HANDLE);

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: ours, closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

unsafe fn listen(pid: u32, stop: &AtomicBool, heard: &impl Fn([f32; 4])) -> Result<()> {
    unsafe {
        let client = open(pid)?;
        let frame = 2 * size_of::<f32>() as u16;
        let format = WAVEFORMATEX {
            wFormatTag: FLOAT,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * u32::from(frame),
            nBlockAlign: frame,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            0,
            0,
            &format,
            None,
        )?;
        let ready = Signal(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(ready.0)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut meter = Meter::new(RATE);
        while !stop.load(Ordering::Relaxed) {
            WaitForSingleObject(ready.0, WAIT);
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let levels = if silent || data.is_null() {
                    [0.0; 4]
                } else {
                    // Windows gives whole frames of the format asked for, aligned for it.
                    meter.measure(std::slice::from_raw_parts(
                        data.cast::<f32>(),
                        frames as usize * 2,
                    ))
                };
                capture.ReleaseBuffer(frames)?;
                heard(levels);
            }
        }
        client.Stop()
    }
}
