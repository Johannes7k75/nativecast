//! H.264 decoding through Media Foundation, using DXVA when available.

use super::{Agile, create_device, device_manager, init_thread};
use crate::media::{BufferPool, Frame, VideoPacket};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use windows::{
    Win32::{
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::*,
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::Interface,
};

pub struct Decoder(Agile<Inner>);

type Output = Box<dyn FnMut(Frame) + Send>;

struct Inner {
    transform: IMFTransform,
    gpu: Option<(ID3D11Device, ID3D11DeviceContext)>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    /// Visible picture size and row stride of the negotiated output.
    size: (u32, u32),
    coded_height: u32,
    stride: usize,
    pool: Arc<BufferPool>,
    out: Output,
}

impl Decoder {
    pub fn new(out: Output) -> Result<Self> {
        init_thread()?;
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                .context("H.264-Decoder fehlt (Windows N: Media Feature Pack installieren)")?;
            let attributes = transform.GetAttributes()?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            // Without a usable GPU the same transform decodes on the CPU.
            let gpu = create_device().ok().filter(|(device, _)| {
                device_manager(device)
                    .is_ok_and(|m| transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize).is_ok())
            });
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            transform.SetInputType(0, &input, 0)?;
            let mut inner = Inner {
                transform,
                gpu,
                staging: None,
                size: (0, 0),
                coded_height: 0,
                stride: 0,
                pool: Default::default(),
                out,
            };
            inner.negotiate()?;
            inner.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(Self(Agile(inner)))
        }
    }

    pub fn decode(&mut self, packet: &VideoPacket) -> Result<()> {
        let inner = &mut self.0.0;
        unsafe {
            let buffer = MFCreateMemoryBuffer(packet.data.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(packet.data.as_ptr(), ptr, packet.data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(packet.data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(packet.pts_us as i64 * 10)?;
            match inner.transform.ProcessInput(0, &sample, 0) {
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    while inner.collect()? {}
                    inner.transform.ProcessInput(0, &sample, 0)?;
                }
                r => r?,
            }
            while inner.collect()? {}
        }
        Ok(())
    }
}

impl Inner {
    unsafe fn negotiate(&mut self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let Ok(t) = self.transform.GetOutputAvailableType(0, i) else { break };
                if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 {
                    continue;
                }
                self.transform.SetOutputType(0, &t, 0)?;
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                let (width, height) = ((size >> 32) as u32, size as u32);
                self.size = (width, height);
                self.coded_height = height;
                self.stride = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(width) as usize;
                // Heights such as 1080 are coded as 1088 and cropped here.
                let mut area = MFVideoArea::default();
                let raw = std::slice::from_raw_parts_mut(&mut area as *mut _ as *mut u8, size_of::<MFVideoArea>());
                if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, raw, None).is_ok() && area.Area.cx > 0 {
                    self.size = (area.Area.cx as u32, area.Area.cy as u32);
                }
                return Ok(());
            }
        }
        bail!("Decoder bietet kein NV12 an")
    }

    /// Fetches one decoded picture. Returns false when more input is needed.
    unsafe fn collect(&mut self) -> Result<bool> {
        unsafe {
            let info = self.transform.GetOutputStreamInfo(0)?;
            let mut data = MFT_OUTPUT_DATA_BUFFER::default();
            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                data.pSample = std::mem::ManuallyDrop::new(Some(sample));
            }
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, std::slice::from_mut(&mut data), &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut data.pSample);
            drop(std::mem::ManuallyDrop::take(&mut data.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.negotiate()?;
                    return Ok(true);
                }
                Err(e) => return Err(e).context("Decodieren fehlgeschlagen"),
            }
            if let Some(sample) = sample {
                let frame = self.read(&sample)?;
                (self.out)(frame);
            }
            Ok(true)
        }
    }

    unsafe fn read(&mut self, sample: &IMFSample) -> Result<Frame> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            let pts_us = (sample.GetSampleTime()? / 10) as u64;
            if let (Some((device, ctx)), Ok(dxgi)) = (&self.gpu, buffer.cast::<IMFDXGIBuffer>()) {
                let mut raw = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                let texture = ID3D11Texture2D::from_raw(raw);
                let index = dxgi.GetSubresourceIndex()?;
                let (w, h) = (self.size.0.next_multiple_of(2), self.size.1.next_multiple_of(2));
                if self.staging.as_ref().is_none_or(|s| (s.1, s.2) != (w, h)) {
                    self.staging = Some((staging_texture(device, w, h)?, w, h));
                }
                let staging = &self.staging.as_ref().unwrap().0;
                let area = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                ctx.CopySubresourceRegion(staging, 0, 0, 0, 0, &texture, index, Some(&area));
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                let frame = self.frame(map.pData as *const u8, map.RowPitch as usize, h as usize, pts_us);
                ctx.Unmap(staging, 0);
                Ok(frame)
            } else {
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None)?;
                let frame = self.frame(ptr, self.stride, self.coded_height as usize, pts_us);
                buffer.Unlock()?;
                Ok(frame)
            }
        }
    }

    unsafe fn frame(&self, src: *const u8, stride: usize, plane_height: usize, pts_us: u64) -> Frame {
        let uv_offset = stride * plane_height;
        let len = uv_offset + stride * plane_height / 2;
        let mut data = self.pool.get();
        data.extend_from_slice(unsafe { std::slice::from_raw_parts(src, len) });
        Frame {
            width: self.size.0,
            height: self.size.1,
            stride,
            pts_us,
            uv_offset,
            data,
            pool: Some(self.pool.clone()),
        }
    }
}

/// CPU-readable NV12 texture.
pub fn staging_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    Ok(texture.unwrap())
}
