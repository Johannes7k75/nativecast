//! Screen capture through the desktop portal, encoded with GStreamer.
//!
//! The first pipeline that delivers a picture wins: VA-API (AMD, Intel),
//! NVENC (NVIDIA), then software encoders. With VA-API and NVENC the frames
//! are imported as DMA-BUFs and never touch system memory.

use super::{has_elements, pipeline_error, set_property};
use crate::{
    media::VideoPacket,
    platform::{Source, SourceId, VideoConfig, VideoCtl, VideoSink},
};
use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::{
    PersistMode, Session,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use bytes::Bytes;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::{
    os::fd::{AsRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

pub enum Capture {
    Portal { proxy: Screencast, session: Arc<Session<Screencast>>, node: u32, rt: tokio::runtime::Handle },
    TestPattern,
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Self::Portal { session, rt, .. } = self {
            // Also removes the desktop's "screen is being shared" indicator.
            let session = session.clone();
            rt.spawn(async move { session.close().await });
        }
    }
}

pub fn list_sources() -> Vec<Source> {
    vec![Source { id: SourceId::Portal, label: "Auswahl im Systemdialog".into() }]
}

/// Shows the desktop's own picker and waits for the user's choice.
pub async fn open_source(id: SourceId) -> Result<Capture> {
    gst::init()?;
    if id == SourceId::TestPattern {
        return Ok(Capture::TestPattern);
    }
    let proxy = Screencast::new().await.context("Desktop-Portal nicht erreichbar (xdg-desktop-portal nötig)")?;
    let session = proxy.create_session(Default::default()).await?;
    let options = SelectSourcesOptions::default()
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_sources(SourceType::MONITOR | SourceType::WINDOW)
        .set_multiple(false)
        .set_persist_mode(PersistMode::DoNot);
    proxy.select_sources(&session, options).await?;
    let streams = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .map_err(|_| anyhow!("Auswahl abgebrochen"))?;
    let node = streams.streams().first().context("Keine Quelle ausgewählt")?.pipe_wire_node_id();
    Ok(Capture::Portal { proxy, session: Arc::new(session), node, rt: tokio::runtime::Handle::current() })
}

struct Candidate {
    encoder: &'static str,
    needs: &'static [&'static str],
    /// Elements between source and encoder.
    convert: &'static str,
    /// Bitrate property counts bits instead of kilobits.
    bits: bool,
    settings: &'static [(&'static str, &'static str)],
}

/// BT.709 matrix and range, but the sRGB curve (7) that the picture already has.
/// With plain "bt709" the driver converts the curve and brightens dark scenes.
const VA: &str = "vapostproc ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=2:3:7:1";
const VA_SETTINGS: &[(&str, &str)] =
    &[("rate-control", "vbr"), ("b-frames", "0"), ("ref-frames", "1"), ("target-usage", "4")];
const NV_SETTINGS: &[(&str, &str)] = &[
    ("rc-mode", "vbr"),
    ("bframes", "0"),
    ("b-frames", "0"),
    ("zerolatency", "true"),
    ("preset", "p4"),
    ("tune", "low-latency"),
];

const CANDIDATES: &[Candidate] = &[
    Candidate { encoder: "vah264enc", needs: &["vapostproc"], convert: VA, bits: false, settings: VA_SETTINGS },
    Candidate { encoder: "vah264lpenc", needs: &["vapostproc"], convert: VA, bits: false, settings: VA_SETTINGS },
    Candidate {
        encoder: "nvh264enc",
        needs: &["glupload", "glcolorconvert"],
        convert: "glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12,colorimetry=bt709",
        bits: false,
        settings: NV_SETTINGS,
    },
    Candidate {
        encoder: "nvh264enc",
        needs: &["videoconvert"],
        convert: "videoconvert n-threads=2 ! video/x-raw,format=NV12,colorimetry=bt709",
        bits: false,
        settings: NV_SETTINGS,
    },
    Candidate {
        encoder: "x264enc",
        needs: &["videoconvert"],
        convert: "videoconvert n-threads=2 ! video/x-raw,format=NV12,colorimetry=bt709",
        bits: false,
        settings: &[("tune", "zerolatency"), ("speed-preset", "veryfast"), ("bframes", "0")],
    },
    Candidate {
        encoder: "openh264enc",
        needs: &["videoconvert"],
        convert: "videoconvert n-threads=2 ! video/x-raw,format=I420,colorimetry=bt709",
        bits: true,
        settings: &[("complexity", "low"), ("rate-control", "bitrate")],
    },
];

/// Captures and encodes until stopped. Blocks the calling thread.
pub fn run_video(capture: &Capture, cfg: &VideoConfig, ctl: &VideoCtl, sink: Arc<dyn VideoSink>) -> Result<()> {
    let mut last_error = anyhow!("Kein H.264-Encoder installiert (gst-plugins-bad oder gst-plugins-ugly)");
    for candidate in CANDIDATES {
        if ctl.stop.load(Relaxed) {
            return Ok(());
        }
        if !has_elements(&[candidate.encoder]) || !has_elements(candidate.needs) {
            continue;
        }
        match Running::start(capture, candidate, cfg, ctl, sink.clone()) {
            Ok(running) => return running.run(ctl),
            Err(e) => {
                eprintln!("{}: {e:#}", candidate.encoder);
                last_error = e.context(candidate.encoder);
            }
        }
    }
    Err(last_error)
}

struct Running {
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    output: gst_app::AppSink,
    bits: bool,
    /// The portal connection has to outlive the pipeline.
    _remote: Option<OwnedFd>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Running {
    fn start(
        capture: &Capture,
        candidate: &Candidate,
        cfg: &VideoConfig,
        ctl: &VideoCtl,
        sink: Arc<dyn VideoSink>,
    ) -> Result<Self> {
        let (source, remote) = match capture {
            Capture::Portal { proxy, session, node, rt } => {
                let fd = rt.block_on(proxy.open_pipe_wire_remote(session, Default::default()))?;
                let source = format!(
                    "pipewiresrc name=src fd={} path={node} do-timestamp=true keepalive-time=500",
                    fd.as_raw_fd()
                );
                (source, Some(fd))
            }
            Capture::TestPattern => {
                let caps = format!("video/x-raw,format=BGRx,width=1280,height=720,framerate={}/1", cfg.fps);
                (format!("videotestsrc name=src is-live=true pattern=smpte ! {caps}"), None)
            }
        };
        let description = format!(
            "{source} ! queue name=q max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream \
             ! {} ! {} name=enc ! h264parse config-interval=-1 \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=out sync=false max-buffers=8",
            candidate.convert, candidate.encoder
        );
        let pipeline = gst::parse::launch(&description)
            .context("Pipeline nicht baubar")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("Pipeline nicht baubar"))?;
        // Timestamps in the domain of clock::now_us(), shared with audio.
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));

        let encoder = pipeline.by_name("enc").context("Encoder fehlt")?;
        for (name, value) in candidate.settings {
            set_property(&encoder, name, value);
        }
        let gop = (cfg.fps * 10).to_string();
        for name in ["key-int-max", "gop-size"] {
            set_property(&encoder, name, &gop);
        }

        let queue = pipeline.by_name("q").context("Queue fehlt")?;
        pace(&queue.static_pad("sink").context("Queue fehlt")?, cfg.fps);

        let output =
            pipeline.by_name("out").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).context("Ausgabe fehlt")?;
        let delivered = Arc::new(AtomicBool::new(false));
        output.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample({
                    let delivered = delivered.clone();
                    let name = candidate.encoder;
                    let weak = pipeline.downgrade();
                    move |out| {
                        let sample = out.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let pipeline = weak.upgrade().ok_or(gst::FlowError::Eos)?;
                        if !delivered.swap(true, Relaxed) {
                            let (w, h) = picture_size(&sample).unwrap_or_default();
                            sink.started(w, h, name);
                        }
                        if let Some(packet) = to_packet(&sample, &pipeline) {
                            sink.packet(packet);
                        }
                        Ok(gst::FlowSuccess::Ok)
                    }
                })
                .build(),
        );

        let running = Self { pipeline, encoder, output, bits: candidate.bits, _remote: remote };
        running.set_bitrate(ctl.bitrate.load(Relaxed));
        running.pipeline.set_state(gst::State::Playing).context("Pipeline startet nicht")?;
        let start = Instant::now();
        while !delivered.load(Relaxed) && !ctl.stop.load(Relaxed) {
            if let Some(e) = pipeline_error(&running.pipeline) {
                bail!(e);
            }
            if start.elapsed() > Duration::from_secs(6) {
                bail!("liefert kein Bild");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(running)
    }

    fn run(&self, ctl: &VideoCtl) -> Result<()> {
        let mut bitrate = ctl.bitrate.load(Relaxed);
        while !ctl.stop.load(Relaxed) {
            if let Some(e) = pipeline_error(&self.pipeline) {
                bail!(e);
            }
            if ctl.want_key.swap(false, Relaxed) {
                let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
                self.output.send_event(event);
            }
            let wanted = ctl.bitrate.load(Relaxed);
            if wanted != bitrate {
                bitrate = wanted;
                self.set_bitrate(bitrate);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn set_bitrate(&self, bps: u32) {
        let value = if self.bits { bps } else { bps / 1000 };
        set_property(&self.encoder, "bitrate", &value.to_string());
        set_property(&self.encoder, "max-bitrate", &(value / 2 * 3).to_string());
    }
}

/// Limits the frame rate and announces it to the encoder.
///
/// Compositors deliver frames on change with an unspecified rate, which would
/// make encoders assume 30 fps and miss their bitrate.
fn pace(pad: &gst::Pad, fps: u32) {
    let interval = 1_000_000_000 / fps as u64;
    let next_due = std::sync::Mutex::new(0u64);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(pts) = info.buffer().and_then(|b| b.pts()).map(|t| t.nseconds()) else {
            return gst::PadProbeReturn::Ok;
        };
        let mut due = next_due.lock().unwrap();
        if pts + interval * 2 / 5 < *due {
            return gst::PadProbeReturn::Drop;
        }
        *due = (*due + interval).max(pts.saturating_sub(interval / 2));
        gst::PadProbeReturn::Ok
    });
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let replacement = info.event().and_then(|event| match event.view() {
            gst::EventView::Caps(c) => {
                let mut caps = c.caps_owned();
                let unknown = caps
                    .structure(0)
                    .and_then(|s| s.get::<gst::Fraction>("framerate").ok())
                    .is_none_or(|f| f.numer() == 0);
                unknown.then(|| {
                    caps.make_mut().set("framerate", gst::Fraction::new(fps as i32, 1));
                    gst::event::Caps::new(&caps)
                })
            }
            _ => None,
        });
        if let Some(event) = replacement {
            info.data = Some(gst::PadProbeData::Event(event));
        }
        gst::PadProbeReturn::Ok
    });
}

fn picture_size(sample: &gst::Sample) -> Option<(u32, u32)> {
    let s = sample.caps()?.structure(0)?;
    Some((s.get::<i32>("width").ok()? as u32, s.get::<i32>("height").ok()? as u32))
}

fn to_packet(sample: &gst::Sample, pipeline: &gst::Pipeline) -> Option<VideoPacket> {
    let buffer = sample.buffer()?;
    let running = sample.segment()?.downcast_ref::<gst::ClockTime>()?.to_running_time(buffer.pts()?)?;
    Some(VideoPacket {
        pts_us: (pipeline.base_time()? + running).useconds(),
        key: !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
        data: Bytes::copy_from_slice(&buffer.map_readable().ok()?),
    })
}
