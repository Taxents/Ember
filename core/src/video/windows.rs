//! Pictures by Media Foundation, through D3D11 when there is a GPU.

use super::mp4_head;
use crate::audio::stream::HttpStream;
use crate::yt::{Resolver, VideoInfo};
use crate::{Error, Result};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{E_NOTIMPL, HMODULE, S_FALSE, S_OK, STG_E_INVALIDFUNCTION};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::core::{GUID, HRESULT, Interface, implement, w};

pub(super) type Sample = IMFSample;

/// The video's thread gives way to the others.
pub(super) fn give_way() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Media Foundation, for the life of one thread.
pub(super) struct Mf;

impl Mf {
    pub(super) fn start() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(media)?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(media(e));
            }
        }
        Ok(Mf)
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

fn media(e: windows::core::Error) -> Error {
    Error::Media(format!("{} ({:#010x})", e.message(), e.code().0))
}

/// An IMFSourceReader over the downloading stream, giving RGBA frames.
pub(super) struct Decoder {
    reader: IMFSourceReader,
    /// The hidden edit list's start: frame times are this much later than their place in the
    /// song.
    pub(super) offset_ms: i64,
    /// Present with hardware decode: frames are GPU textures, read back through `staging`.
    d3d: Option<(ID3D11Device, ID3D11DeviceContext)>,
    _manager: Option<IMFDXGIDeviceManager>,
    staging: Option<ID3D11Texture2D>,
    pub(super) hardware: bool,
    /// The reader's output is RGBA bytes already (`ABGR32`); otherwise BGRX (`RGB32`).
    rgba_out: bool,
    /// The RGBA output already has opaque alpha (learned from the first frame), so rows are
    /// plain copies.
    opaque: Option<bool>,
    /// Output size, and the picture's place in it (decoders pad to whole macroblocks).
    full: (u32, u32),
    crop: (u32, u32),
    pub(super) width: u32,
    pub(super) height: u32,
    frame: Vec<u8>,
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// `D3DFMT_A8B8G8R8`: R, G, B, A bytes (not in the `windows` crate's list).
const MF_VIDEO_FORMAT_ABGR32: GUID = GUID::from_u128(0x00000020_0000_0010_8000_00aa00389b71);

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
        let stream = HttpStream::open(info.url.clone(), info.content_length, refresh)?;
        let head = mp4_head(&mut stream.reader())?;
        let len = stream.len();
        let source: IStream = Source {
            inner: Mutex::new(stream),
            len,
            hide: head.edts,
            cancel: cancel.clone(),
        }
        .into();
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 4).map_err(media)?;
            let attrs = attrs.ok_or_else(|| Error::Media("no attributes".into()))?;
            // Lets the reader convert (and, with D3D, do it on the GPU).
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                .map_err(media)?;
            let d3d = d3d_device();
            let mut manager = None;
            if let Some((dev, _)) = &d3d {
                let mut token = 0u32;
                let mut m: Option<IMFDXGIDeviceManager> = None;
                if MFCreateDXGIDeviceManager(&mut token, &mut m).is_ok()
                    && let Some(m) = m
                    && m.ResetDevice(dev, token).is_ok()
                {
                    attrs
                        .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &m)
                        .map_err(media)?;
                    attrs
                        .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
                        .map_err(media)?;
                    manager = Some(m);
                }
            }
            let d3d = if manager.is_some() { d3d } else { None };
            let bytes = MFCreateMFByteStreamOnStream(&source).map_err(media)?;
            if let Ok(a) = bytes.cast::<IMFAttributes>() {
                let _ = a.SetString(&MF_BYTESTREAM_CONTENT_TYPE, w!("video/mp4"));
            }
            let reader = MFCreateSourceReaderFromByteStream(&bytes, &attrs).map_err(media)?;
            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .map_err(media)?;
            reader.SetStreamSelection(STREAM, true).map_err(media)?;
            let mt = MFCreateMediaType().map_err(media)?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(media)?;
            // RGBA straight from the video processor when it can; else BGRX, swizzled here.
            mt.SetGUID(&MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_ABGR32)
                .map_err(media)?;
            let rgba_out = reader.SetCurrentMediaType(STREAM, None, &mt).is_ok();
            if !rgba_out {
                mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                    .map_err(media)?;
                reader
                    .SetCurrentMediaType(STREAM, None, &mt)
                    .map_err(media)?;
            }
            let mut d = Decoder {
                reader,
                offset_ms: head.offset_ms(),
                hardware: d3d.is_some(),
                d3d,
                _manager: manager,
                staging: None,
                rgba_out,
                opaque: None,
                full: (0, 0),
                crop: (0, 0),
                width: 0,
                height: 0,
                frame: Vec::new(),
            };
            d.read_size()?;
            Ok(d)
        }
    }

    /// The output size, after opening or a format change.
    fn read_size(&mut self) -> Result<()> {
        unsafe {
            let cur = self.reader.GetCurrentMediaType(STREAM).map_err(media)?;
            let fs = cur.GetUINT64(&MF_MT_FRAME_SIZE).map_err(media)?;
            let (w, h) = ((fs >> 32) as u32, fs as u32);
            self.full = (w, h);
            self.crop = (0, 0);
            self.width = w;
            self.height = h;
            // The visible part, when the decoder padded the picture.
            let mut area = MFVideoArea::default();
            let size = std::mem::size_of::<MFVideoArea>() as u32;
            let p = std::slice::from_raw_parts_mut(&mut area as *mut _ as *mut u8, size as usize);
            if cur
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, p, None)
                .is_ok()
            {
                let (x, y) = (
                    area.OffsetX.value.max(0) as u32,
                    area.OffsetY.value.max(0) as u32,
                );
                let (cw, ch) = (area.Area.cx.max(0) as u32, area.Area.cy.max(0) as u32);
                if cw > 0 && ch > 0 && x + cw <= w && y + ch <= h {
                    self.crop = (x, y);
                    self.width = cw;
                    self.height = ch;
                }
            }
            self.frame = vec![0; (self.width * self.height * 4) as usize];
            self.staging = None;
        }
        Ok(())
    }

    /// The next frame and its time in ms, or `None` at the end.
    pub(super) fn read(&mut self) -> Result<Option<(i64, IMFSample)>> {
        loop {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            unsafe {
                self.reader
                    .ReadSample(
                        STREAM,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample),
                    )
                    .map_err(media)?;
            }
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(Error::Media("video stream error".into()));
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.read_size()?;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
            if let Some(s) = sample {
                return Ok(Some((ts / 10_000 - self.offset_ms, s)));
            }
        }
    }

    pub(super) fn seek(&mut self, ms: i64) -> Result<()> {
        let mut pv = PROPVARIANT::default();
        unsafe {
            let v = &mut *pv.Anonymous.Anonymous;
            v.vt = windows::Win32::System::Variant::VT_I8;
            v.Anonymous.hVal = (ms + self.offset_ms).max(0) * 10_000;
            self.reader
                .SetCurrentPosition(&GUID::zeroed(), &pv)
                .map_err(media)
        }
    }

    /// Reads a frame back into RGBA.
    pub(super) fn copy(&mut self, sample: &IMFSample) -> Result<&[u8]> {
        unsafe {
            let buf = sample.GetBufferByIndex(0).map_err(media)?;
            let d3d = self.d3d.clone();
            if let (Some((dev, ctx)), Ok(dxgi)) = (&d3d, buf.cast::<IMFDXGIBuffer>()) {
                let mut p = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut p)
                    .map_err(media)?;
                let tex = ID3D11Texture2D::from_raw(p);
                let sub = dxgi.GetSubresourceIndex().map_err(media)?;
                if self.staging.is_none() {
                    let mut d = D3D11_TEXTURE2D_DESC::default();
                    tex.GetDesc(&mut d);
                    let sd = D3D11_TEXTURE2D_DESC {
                        Width: d.Width,
                        Height: d.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: d.Format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut s = None;
                    dev.CreateTexture2D(&sd, None, Some(&mut s))
                        .map_err(media)?;
                    self.staging = s;
                }
                let staging = &self.staging.clone().expect("staging");
                ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, sub, None);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                    .map_err(media)?;
                self.convert(m.pData as *const u8, m.RowPitch as isize);
                ctx.Unmap(staging, 0);
            } else if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                let mut p = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut p, &mut pitch).map_err(media)?;
                self.convert(p, pitch as isize);
                b2.Unlock2D().map_err(media)?;
            } else {
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut p, None, Some(&mut len)).map_err(media)?;
                if (len as usize) >= (self.full.0 * self.full.1 * 4) as usize {
                    self.convert(p, self.full.0 as isize * 4);
                }
                buf.Unlock().map_err(media)?;
            }
        }
        Ok(&self.frame)
    }

    /// Copies the visible part of a locked 32-bit frame into `self.frame` as RGBA, opaque.
    ///
    /// # Safety
    /// `src` points at a frame of `self.full` pixels with rows `pitch` bytes apart.
    unsafe fn convert(&mut self, src: *const u8, pitch: isize) {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cx, cy) = (self.crop.0 as isize, self.crop.1 as isize);
        for y in 0..h {
            let row = unsafe {
                let start = src.offset((cy + y as isize) * pitch + cx * 4);
                std::slice::from_raw_parts(start, w * 4)
            };
            let out = &mut self.frame[y * w * 4..(y + 1) * w * 4];
            if self.rgba_out {
                let opaque = *self
                    .opaque
                    .get_or_insert_with(|| row.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
                out.copy_from_slice(row);
                if !opaque {
                    for px in out.as_chunks_mut::<4>().0 {
                        px[3] = 255;
                    }
                }
            } else {
                for (o, i) in out
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(row.as_chunks::<4>().0)
                {
                    o[0] = i[2];
                    o[1] = i[1];
                    o[2] = i[0];
                    o[3] = 255;
                }
            }
        }
    }
}

/// The downloading stream as a COM `IStream` for Media Foundation, with one box hidden.
#[implement(IStream)]
struct Source {
    inner: Mutex<HttpStream>,
    len: u64,
    /// Where the edit list's box type is, to read as `free`.
    hide: Option<u64>,
    /// The player is stopping: reads fail from now on.
    cancel: Arc<AtomicBool>,
}

impl ISequentialStream_Impl for Source_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if self.cancel.load(Ordering::Relaxed) {
            return STG_E_INVALIDFUNCTION;
        }
        let mut s = self.inner.lock().unwrap();
        let Ok(at) = s.stream_position() else {
            return STG_E_INVALIDFUNCTION;
        };
        // SAFETY: COM hands us a buffer of `cb` bytes.
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let mut n = 0;
        while n < out.len() {
            if self.cancel.load(Ordering::Relaxed) {
                return STG_E_INVALIDFUNCTION;
            }
            match s.read(&mut out[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) => {
                    log::info!("video stream: {e}");
                    return STG_E_INVALIDFUNCTION;
                }
            }
        }
        if let Some(h) = self.hide {
            for (i, b) in b"free".iter().enumerate() {
                if let Some(k) = h
                    .checked_add(i as u64)
                    .and_then(|p| p.checked_sub(at))
                    .filter(|&k| k < n as u64)
                {
                    out[k as usize] = *b;
                }
            }
        }
        if !pcbread.is_null() {
            // SAFETY: a valid out pointer when not null.
            unsafe { *pcbread = n as u32 };
        }
        if n < out.len() { S_FALSE } else { S_OK }
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_INVALIDFUNCTION
    }
}

impl IStream_Impl for Source_Impl {
    fn Seek(&self, mv: i64, origin: STREAM_SEEK, newpos: *mut u64) -> windows::core::Result<()> {
        let to = match origin {
            STREAM_SEEK_SET => SeekFrom::Start(mv.max(0) as u64),
            STREAM_SEEK_CUR => SeekFrom::Current(mv),
            STREAM_SEEK_END => SeekFrom::End(mv),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let p = self
            .inner
            .lock()
            .unwrap()
            .seek(to)
            .map_err(|_| windows::core::Error::from(STG_E_INVALIDFUNCTION))?;
        if !newpos.is_null() {
            // SAFETY: a valid out pointer when not null.
            unsafe { *newpos = p };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(
        &self,
        _: windows::core::Ref<IStream>,
        _: u64,
        _: *mut u64,
        _: *mut u64,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if stat.is_null() {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        // SAFETY: a valid out pointer, checked above.
        unsafe {
            *stat = STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: self.len,
                grfMode: STGM_READ,
                ..Default::default()
            };
        }
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

/// A D3D11 device that can decode video, on the default adapter.
fn d3d_device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    unsafe {
        let mut dev = None;
        let mut ctx = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .ok()?;
        let dev: ID3D11Device = dev?;
        // The decoder and our readback share the device from different threads.
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Some((dev, ctx?))
    }
}
