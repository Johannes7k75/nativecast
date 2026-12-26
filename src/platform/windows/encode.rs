//! H.264 encoding through Media Foundation: the GPU vendor's hardware
//! transform when present, Microsoft's software encoder otherwise.

use super::{Agile, device_manager, pack};
use crate::{
    media::{NAL_SPS, VideoPacket, annexb_has_nal},
    platform::VideoSink,
};
use anyhow::{Context, Result, bail};
use bytes::{Bytes, BytesMut};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Graphics::{Direct3D11::*, Dxgi::IDXGIDevice},
        Media::MediaFoundation::*,
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
            Variant::VARIANT,
        },
    },
    core::Interface,
};

struct Shared {
    transform: Agile<IMFTransform>,
    sink: Arc<dyn VideoSink>,
    /// How many more inputs the transform has asked for.
    credits: AtomicI32,
    in_flight: AtomicI32,
    failed: AtomicBool,
    parameter_sets: Mutex<Bytes>,
}

/// An encoder may swallow a picture, so stopping does not wait forever.
const FINISH_TIMEOUT: Duration = Duration::from_millis(200);

pub struct Encoder {
    shared: Arc<Shared>,
    codec: Option<ICodecAPI>,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    name: String,
    hardware: bool,
    bitrate: u32,
    size: (u32, u32),
    staging: Option<ID3D11Texture2D>,
    last_submit: Instant,
    frame_ticks: i64,
}

impl Encoder {
    pub const MAX_IN_FLIGHT: i32 = 4;

    pub fn new(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        sink: Arc<dyn VideoSink>,
    ) -> Result<Self> {
        let mut last_error = None;
        for (transform, name, hardware) in candidates(device) {
            match Self::open(&transform, &name, hardware, device, ctx, (width, height), fps, bitrate, &sink) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    eprintln!("Encoder {name}: {e:#}");
                    unsafe { shutdown(&transform) };
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("nicht vorhanden"))).context("Kein H.264-Encoder nutzbar")
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        transform: &IMFTransform,
        name: &str,
        hardware: bool,
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        size: (u32, u32),
        fps: u32,
        bitrate: u32,
        sink: &Arc<dyn VideoSink>,
    ) -> Result<Self> {
        unsafe {
            if hardware {
                transform.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                let manager = device_manager(device)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }
            let codec = transform.cast::<ICodecAPI>().ok();
            if let Some(c) = &codec {
                // Individual drivers reject some of these; defaults are fine then.
                let set = |key, v: VARIANT| {
                    let _ = c.SetValue(key, &v);
                };
                let mode = eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32;
                set(&CODECAPI_AVEncCommonRateControlMode, mode.into());
                set(&CODECAPI_AVEncCommonMeanBitRate, bitrate.into());
                set(&CODECAPI_AVEncCommonMaxBitRate, peak(bitrate).into());
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
                // Keyframes are sent on demand, periodic ones only as a fallback.
                set(&CODECAPI_AVEncMPVGOPSize, (fps * 10).into());
                set(&CODECAPI_AVLowLatencyMode, true.into());
            }

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            describe(&output, size, fps)?;
            transform.SetOutputType(0, &output, 0).context("Ausgabeformat abgelehnt")?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            describe(&input, size, fps)?;
            transform.SetInputType(0, &input, 0).context("Eingabeformat abgelehnt")?;

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let shared = Arc::new(Shared {
                transform: Agile(transform.clone()),
                sink: sink.clone(),
                credits: AtomicI32::new(if hardware { 0 } else { i32::MAX / 2 }),
                in_flight: AtomicI32::new(0),
                failed: AtomicBool::new(false),
                parameter_sets: Default::default(),
            });
            if hardware {
                let events = Agile(transform.cast::<IMFMediaEventGenerator>()?);
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name("encoder-events".into())
                    .spawn(move || event_loop(&shared, events.get()))?;
            }
            Ok(Self {
                shared,
                codec,
                device: device.clone(),
                ctx: ctx.clone(),
                name: name.to_owned(),
                hardware,
                bitrate,
                size,
                staging: None,
                last_submit: Instant::now(),
                frame_ticks: 10_000_000 / fps as i64,
            })
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn check(&self) -> Result<()> {
        if self.shared.failed.load(Relaxed) {
            bail!("Encoder ausgefallen");
        }
        Ok(())
    }

    /// Whether another frame can be submitted without blocking.
    pub fn ready(&self) -> bool {
        if self.shared.in_flight.load(Relaxed) >= Self::MAX_IN_FLIGHT {
            // An encoder may swallow a frame; do not wait for it forever.
            if self.last_submit.elapsed().as_millis() < 300 {
                return false;
            }
            self.shared.in_flight.store(0, Relaxed);
        }
        self.shared.credits.load(Relaxed) > 0
    }

    pub fn set_bitrate(&mut self, bitrate: u32) {
        if bitrate == self.bitrate || bitrate == 0 {
            return;
        }
        self.bitrate = bitrate;
        if let Some(c) = &self.codec {
            unsafe {
                let _ = c.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &peak(bitrate).into());
                let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate.into());
            }
        }
    }

    pub fn submit(&mut self, texture: &ID3D11Texture2D, pts_us: u64, key: bool) -> Result<()> {
        unsafe {
            let buffer = if self.hardware {
                let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
                b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
                b
            } else {
                self.download(texture)?
            };
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_us as i64 * 10)?;
            sample.SetSampleDuration(self.frame_ticks)?;
            if key && let Some(c) = &self.codec {
                let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into());
            }
            self.shared.credits.fetch_sub(1, Relaxed);
            self.shared.in_flight.fetch_add(1, Relaxed);
            self.last_submit = Instant::now();
            self.shared.transform.get().ProcessInput(0, &sample, 0).context("Encoder nimmt kein Bild an")?;
            if !self.hardware {
                while self.shared.collect()? {}
            }
        }
        Ok(())
    }

    /// Software path: copies the picture into system memory.
    unsafe fn download(&mut self, texture: &ID3D11Texture2D) -> Result<IMFMediaBuffer> {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        unsafe {
            if self.staging.is_none() {
                self.staging = Some(super::decode::staging_texture(&self.device, self.size.0, self.size.1)?);
            }
            let staging = self.staging.as_ref().unwrap();
            self.ctx.CopyResource(staging, texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let len = w * h * 3 / 2;
            let buffer = MFCreateMemoryBuffer(len as u32)?;
            let mut dst = std::ptr::null_mut();
            buffer.Lock(&mut dst, None, None)?;
            for row in 0..h * 3 / 2 {
                let src = (map.pData as *const u8).add(row * map.RowPitch as usize);
                std::ptr::copy_nonoverlapping(src, dst.add(row * w), w);
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(len as u32)?;
            self.ctx.Unmap(staging, 0);
            Ok(buffer)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // The encoder of AMD may never return if it is stopped while it still
        // works on a picture, which takes it a few milliseconds.
        let start = Instant::now();
        while self.hardware
            && self.shared.in_flight.load(Relaxed) > 0
            && !self.shared.failed.load(Relaxed)
            && start.elapsed() < FINISH_TIMEOUT
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        // Also ends the event thread.
        unsafe { shutdown(self.shared.transform.get()) };
    }
}

unsafe fn shutdown(transform: &IMFTransform) {
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        if let Ok(s) = transform.cast::<IMFShutdown>() {
            let _ = s.Shutdown();
        }
    }
}

fn peak(bitrate: u32) -> u32 {
    bitrate / 2 * 3
}

unsafe fn describe(t: &IMFMediaType, size: (u32, u32), fps: u32) -> Result<()> {
    unsafe {
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(size.0, size.1))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(())
}

/// Hardware encoders of the GPU that captures, then the software encoder.
fn candidates(device: &ID3D11Device) -> Vec<(IMFTransform, String, bool)> {
    let mut found = Vec::new();
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    unsafe {
        let mut attributes = None;
        if MFCreateAttributes(&mut attributes, 1).is_ok()
            && let Some(a) = &attributes
            && let Ok(luid) = adapter_luid(device)
        {
            let _ = a.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid);
        }
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        let result = MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            attributes.as_ref(),
            &mut list,
            &mut count,
        );
        if result.is_ok() && !list.is_null() {
            for i in 0..count as usize {
                let Some(activate) = std::ptr::read(list.add(i)) else { continue };
                let mut len = 0;
                let mut buf = [0u16; 128];
                let name = match activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)) {
                    Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
                    Err(_) => "Hardware-Encoder".into(),
                };
                if let Ok(t) = activate.ActivateObject::<IMFTransform>() {
                    found.push((t, name, true));
                }
            }
            CoTaskMemFree(Some(list as *const _));
        }
        if let Ok(t) = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) {
            found.push((t, "Software-Encoder (CPU)".into(), false));
        }
    }
    found
}

unsafe fn adapter_luid(device: &ID3D11Device) -> Result<[u8; 8]> {
    let luid = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid };
    let mut raw = [0; 8];
    raw[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
    raw[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
    Ok(raw)
}

fn event_loop(shared: &Shared, events: &IMFMediaEventGenerator) {
    loop {
        // Fails once the transform has been shut down.
        let Ok(event) = (unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }) else { return };
        let kind = unsafe { event.GetType() }.unwrap_or_default();
        if kind == METransformNeedInput.0 as u32 {
            shared.credits.fetch_add(1, Relaxed);
        } else if kind == METransformHaveOutput.0 as u32 {
            if let Err(e) = shared.collect() {
                eprintln!("Encoder: {e:#}");
                shared.failed.store(true, Relaxed);
                return;
            }
        } else if kind == MEError.0 as u32 {
            shared.failed.store(true, Relaxed);
            return;
        }
    }
}

impl Shared {
    /// Fetches one encoded picture. Returns false if none is available.
    fn collect(&self) -> Result<bool> {
        let transform = self.transform.get();
        unsafe {
            let info = transform.GetOutputStreamInfo(0)?;
            let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            let mut out = MFT_OUTPUT_DATA_BUFFER::default();
            if info.dwFlags & provides as u32 == 0 {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
                out.pSample = std::mem::ManuallyDrop::new(Some(sample));
            }
            let mut status = 0;
            let result = transform.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut out.pSample);
            drop(std::mem::ManuallyDrop::take(&mut out.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = transform.GetOutputAvailableType(0, 0)?;
                    transform.SetOutputType(0, &t, 0)?;
                    return Ok(true);
                }
                Err(e) => return Err(e).context("Encoder liefert kein Bild"),
            }
            self.in_flight.fetch_sub(1, Relaxed);
            if let Some(sample) = sample {
                self.deliver(&sample)?;
            }
            Ok(true)
        }
    }

    unsafe fn deliver(&self, sample: &IMFSample) -> Result<()> {
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut ptr, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let mut data = Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, len as usize));
            buffer.Unlock()?;

            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            if key && !annexb_has_nal(&data[..data.len().min(256)], NAL_SPS) {
                // Some encoders only expose SPS/PPS through the media type.
                let sets = self.parameter_sets()?;
                let mut joined = BytesMut::with_capacity(sets.len() + data.len());
                joined.extend_from_slice(&sets);
                joined.extend_from_slice(&data);
                data = joined.freeze();
            }
            let pts_us = (sample.GetSampleTime()? / 10) as u64;
            self.sink.packet(VideoPacket { pts_us, key, data });
        }
        Ok(())
    }

    fn parameter_sets(&self) -> Result<Bytes> {
        let mut cached = self.parameter_sets.lock().unwrap();
        if cached.is_empty() {
            unsafe {
                let t = self.transform.get().GetOutputCurrentType(0)?;
                let mut buf = vec![0; t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)?;
                *cached = buf.into();
            }
        }
        Ok(cached.clone())
    }
}
