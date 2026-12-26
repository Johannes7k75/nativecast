//! H.264 decoding with GStreamer, preferring the GPU.

use super::{has_elements, pipeline_error, set_property};
use crate::media::{BufferPool, Frame, VideoPacket};
use anyhow::{Context, Result, anyhow, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video::{self as gst_video, prelude::*};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

/// Vulkan comes after the CPU decoder: AMD drivers hand out its pictures in
/// memory that is slow to read, which limits 1080p to less than 40 fps.
const CANDIDATES: [(&str, &str); 5] = [
    ("vah264dec", ""),
    ("nvh264dec", ""),
    ("avdec_h264", "videoconvert n-threads=2 !"),
    ("vulkanh264dec", "vulkandownload !"),
    ("openh264dec", "videoconvert n-threads=2 !"),
];

/// Skips decoders that turned out not to work on this machine.
static FIRST: AtomicUsize = AtomicUsize::new(0);

/// How far a decoder may be behind.
const MAX_BACKLOG: gst::ClockTime = gst::ClockTime::SECOND;

/// How often the current decoder was too slow. Once may have been a hiccup.
static STALLS: AtomicUsize = AtomicUsize::new(0);

pub struct Decoder {
    pipeline: gst::Pipeline,
    input: gst_app::AppSrc,
    index: usize,
    delivered: Arc<AtomicBool>,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Decoder {
    pub fn new(mut out: Box<dyn FnMut(Frame) + Send>) -> Result<Self> {
        gst::init()?;
        let first = FIRST.load(Relaxed);
        let (index, (decoder, download)) = CANDIDATES
            .iter()
            .enumerate()
            .skip(first)
            .find(|(_, (d, _))| has_elements(&[d]))
            .context("Kein H.264-Decoder installiert (gst-libav oder gst-plugin-va)")?;
        eprintln!("Decoder: {decoder}");
        let description = format!(
            "appsrc name=in is-live=true format=time caps=video/x-h264,stream-format=byte-stream,alignment=au \
             ! h264parse ! {decoder} name=dec ! {download} video/x-raw,format=NV12 \
             ! appsink name=out sync=false max-buffers=2"
        );
        let pipeline = gst::parse::launch(&description)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("Decoder-Pipeline nicht baubar"))?;
        // Frame threading would delay every picture by several frames.
        if let Some(dec) = pipeline.by_name("dec") {
            set_property(&dec, "thread-type", "slice");
        }
        let input =
            pipeline.by_name("in").and_then(|e| e.downcast::<gst_app::AppSrc>().ok()).context("appsrc fehlt")?;
        let output =
            pipeline.by_name("out").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).context("appsink fehlt")?;
        let delivered = Arc::new(AtomicBool::new(false));
        let pool = Arc::new(BufferPool::default());
        output.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample({
                    let delivered = delivered.clone();
                    move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        out(to_frame(&sample, &pool).ok_or(gst::FlowError::Error)?);
                        delivered.store(true, Relaxed);
                        Ok(gst::FlowSuccess::Ok)
                    }
                })
                .build(),
        );
        let decoder = Self { pipeline, input, index, delivered };
        if decoder.pipeline.set_state(gst::State::Playing).is_err() {
            decoder.give_up();
            bail!("Decoder startet nicht");
        }
        Ok(decoder)
    }

    pub fn decode(&mut self, packet: &VideoPacket) -> Result<()> {
        if let Some(e) = pipeline_error(&self.pipeline) {
            self.give_up();
            bail!(e);
        }
        if self.input.current_level_time() > MAX_BACKLOG {
            // Starting over at a keyframe drops the backlog, which would only grow.
            if STALLS.fetch_add(1, Relaxed) > 0 {
                self.skip();
            }
            bail!("zu langsam");
        }
        let mut buffer = gst::Buffer::from_slice(packet.data.clone());
        let pts = gst::ClockTime::from_useconds(packet.pts_us);
        buffer.get_mut().unwrap().set_pts(pts);
        self.input.push_buffer(buffer).map_err(|e| anyhow!("Decoder nimmt keine Daten an: {e}"))?;
        Ok(())
    }

    /// A decoder that never produced a picture is not tried again.
    fn give_up(&self) {
        if !self.delivered.load(Relaxed) {
            self.skip();
        }
    }

    /// Moves on to the next decoder, if there is another one.
    fn skip(&self) {
        if CANDIDATES[self.index + 1..].iter().any(|(d, _)| has_elements(&[d])) {
            FIRST.store(self.index + 1, Relaxed);
            STALLS.store(0, Relaxed);
        }
    }
}

fn to_frame(sample: &gst::Sample, pool: &Arc<BufferPool>) -> Option<Frame> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let buffer = sample.buffer()?;
    let picture = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let (width, height) = (info.width(), info.height());
    let stride = picture.plane_stride()[0] as usize;
    let chroma_stride = picture.plane_stride()[1] as usize;
    let chroma_rows = height.div_ceil(2) as usize;

    let mut data = pool.get();
    let luma = picture.plane_data(0).ok()?;
    data.extend_from_slice(&luma[..(stride * height as usize).min(luma.len())]);
    data.resize(stride * height as usize, 0);
    let uv_offset = data.len();
    let row = (width.next_multiple_of(2) as usize).min(stride);
    for line in picture.plane_data(1).ok()?.chunks(chroma_stride).take(chroma_rows) {
        let start = data.len();
        data.extend_from_slice(&line[..row.min(line.len())]);
        data.resize(start + stride, 128);
    }
    Some(Frame { width, height, stride, pts_us: buffer.pts()?.useconds(), uv_offset, data, pool: Some(pool.clone()) })
}
