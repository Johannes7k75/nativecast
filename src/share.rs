//! Host side: one encoder, fanned out to all connected viewers.

use crate::{
    audio_select::{AudioSelection, Mode},
    clock::now_us,
    media::{AudioPacket, NAL_SPS, VideoPacket, annexb_has_nal},
    platform::{self, SourceId, VideoConfig, VideoCtl, VideoSink},
    proto,
};
use anyhow::Result;
use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, VarInt};
use std::{
    ops::RangeInclusive,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};

pub const CLOSE_ENDED: VarInt = VarInt::from_u32(3);
const MIN_BITRATE: u32 = 1_500_000;
/// Public relays carry a few hundred kbit/s, and the sound needs 160 of them.
const RELAY_BITRATE: u32 = 300_000;
/// Nobody knows how fast the user's own relay is, so the stream starts low there.
const OWN_RELAY_START: u32 = 4_000_000;

/// Frame rates and qualities (Mbit/s) that can be chosen.
pub const FPS: RangeInclusive<u32> = 5..=240;
pub const MBIT: RangeInclusive<u32> = 3..=60;

#[derive(Clone, Debug)]
pub struct ShareConfig {
    pub source: SourceId,
    pub fps: u32,
    pub bitrate: u32,
    pub audio: AudioSelection,
    /// Linux: ask the portal to remember the source. Holds the token of the
    /// last time, or nothing to let the user choose.
    pub remember: Option<String>,
}

#[derive(Clone, Default, Debug)]
pub struct ShareStatus {
    /// The source has been chosen.
    pub ready: bool,
    /// Shares the same source again without asking, see [`ShareConfig::remember`].
    pub restore_token: Option<String>,
    /// Resolution and encoder name while encoding.
    pub format: Option<(u32, u32, String)>,
    pub error: Option<String>,
    pub audio_error: Option<String>,
    pub fps: f32,
    pub mbps: f32,
}

pub struct ViewerInfo {
    pub name: String,
    pub relay: bool,
    pub rtt_ms: u32,
}

/// How packets reach a viewer.
#[derive(Clone, Copy, PartialEq)]
pub enum Path {
    /// Desktop viewer.
    Iroh,
    /// Browser on the user's own relay.
    OwnRelay,
    /// Browser that is connected directly, bypassing iroh.
    WebDirect,
    /// Browser on a public relay. Those are slow, so it must not decide
    /// about the quality for the others.
    WebRelay,
}

pub struct Viewer {
    name: String,
    conn: Connection,
    path: Path,
    /// Round-trip time in ms on a direct web path.
    pub direct_rtt: AtomicU32,
    video: mpsc::Sender<(VideoPacket, bool)>,
    audio: mpsc::Sender<AudioPacket>,
    /// Set while the viewer waits for the next keyframe.
    skipping: AtomicBool,
    overruns: AtomicU32,
    /// When a slow viewer last caused a keyframe, in µs.
    key_asked: AtomicU64,
    pub abort_epoch: Notify,
}

pub struct Share {
    pub cfg: ShareConfig,
    status: Mutex<ShareStatus>,
    viewers: Mutex<Vec<Arc<Viewer>>>,
    ctl: Mutex<Arc<VideoCtl>>,
    frames: AtomicU32,
    bytes: AtomicU64,
    closed: AtomicBool,
    stopped: Notify,
    repaint: Box<dyn Fn() + Send + Sync>,
}

impl Share {
    pub fn start(
        rt: &tokio::runtime::Handle,
        cfg: ShareConfig,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        let share = Arc::new(Self {
            cfg,
            status: Default::default(),
            viewers: Default::default(),
            ctl: Default::default(),
            frames: AtomicU32::new(0),
            bytes: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            stopped: Notify::new(),
            repaint: Box::new(repaint),
        });
        rt.spawn(supervise(share.clone()));
        share
    }

    pub fn stop(&self) {
        self.closed.store(true, Relaxed);
        self.stopped.notify_one();
        self.ctl.lock().unwrap().stop.store(true, Relaxed);
        for v in self.viewers.lock().unwrap().drain(..) {
            v.conn.close(CLOSE_ENDED, b"ended");
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Relaxed)
    }

    pub fn status(&self) -> ShareStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn viewers(&self) -> Vec<ViewerInfo> {
        let viewers = self.viewers.lock().unwrap();
        viewers
            .iter()
            .map(|v| {
                let (relay, rtt_ms) = if v.path == Path::WebDirect {
                    (false, v.direct_rtt.load(Relaxed))
                } else {
                    crate::net::path_info(&v.conn)
                };
                ViewerInfo { name: v.name.clone(), relay, rtt_ms }
            })
            .collect()
    }

    /// Serves one authenticated viewer until it disconnects.
    pub async fn serve(&self, conn: Connection, name: String, mut control: RecvStream) {
        let control_loop = async {
            let mut b = [0u8];
            while control.read_exact(&mut b).await.is_ok() {
                if b[0] == proto::CTRL_KEYFRAME {
                    self.request_key();
                }
            }
        };
        self.serve_streams(&conn, name, Path::Iroh, control_loop).await;
        conn.close(VarInt::from_u32(0), b"");
    }

    /// Sends video and sound over the connection until `control` or the connection ends.
    pub async fn serve_streams(&self, conn: &Connection, name: String, path: Path, control: impl Future<Output = ()>) {
        let (viewer, video_rx, audio_rx) = self.join(conn, name, path);
        tokio::select! {
            _ = write_video(&viewer, video_rx) => {}
            _ = write_audio(conn, audio_rx) => {}
            _ = control => {}
            _ = conn.closed() => {}
        }
        self.leave(&viewer);
    }

    /// Adds a viewer. Its packets arrive in the returned queues.
    pub fn join(
        &self,
        conn: &Connection,
        name: String,
        path: Path,
    ) -> (Arc<Viewer>, mpsc::Receiver<(VideoPacket, bool)>, mpsc::Receiver<AudioPacket>) {
        // Half a second of video; beyond that the viewer skips to a keyframe.
        let (video_tx, video_rx) = mpsc::channel((self.cfg.fps as usize / 2).max(10));
        let (audio_tx, audio_rx) = mpsc::channel(100);
        let viewer = Arc::new(Viewer {
            name,
            conn: conn.clone(),
            path,
            direct_rtt: AtomicU32::new(0),
            video: video_tx,
            audio: audio_tx,
            skipping: AtomicBool::new(true),
            overruns: AtomicU32::new(0),
            key_asked: AtomicU64::new(0),
            abort_epoch: Notify::new(),
        });
        self.viewers.lock().unwrap().push(viewer.clone());
        if self.is_closed() {
            conn.close(CLOSE_ENDED, b"ended");
        }
        self.request_key();
        (self.repaint)();
        (viewer, video_rx, audio_rx)
    }

    pub fn leave(&self, viewer: &Arc<Viewer>) {
        self.viewers.lock().unwrap().retain(|v| !Arc::ptr_eq(v, viewer));
        (self.repaint)();
    }

    /// Lowers the bitrate if nobody could receive more anyway.
    fn limit(&self, bitrate: u32) -> u32 {
        let viewers = self.viewers.lock().unwrap();
        let only_relays = !viewers.is_empty() && viewers.iter().all(|v| v.path == Path::WebRelay);
        if only_relays { bitrate.min(RELAY_BITRATE) } else { bitrate }
    }

    pub fn request_key(&self) {
        self.ctl.lock().unwrap().want_key.store(true, Relaxed);
    }

    fn push_audio(&self, packet: AudioPacket) {
        for v in self.viewers.lock().unwrap().iter() {
            let _ = v.audio.try_send(packet.clone());
        }
    }
}

impl VideoSink for Share {
    fn started(&self, width: u32, height: u32, encoder: &str) {
        let mut s = self.status.lock().unwrap();
        s.format = Some((width, height, encoder.to_owned()));
        s.error = None;
        drop(s);
        (self.repaint)();
    }

    fn packet(&self, packet: VideoPacket) {
        self.frames.fetch_add(1, Relaxed);
        self.bytes.fetch_add(packet.data.len() as u64, Relaxed);
        // Decoders can only join at keyframes that carry their parameter sets.
        let joinable = packet.key && annexb_has_nal(&packet.data[..packet.data.len().min(256)], NAL_SPS);
        let mut need_key = false;
        for v in self.viewers.lock().unwrap().iter() {
            let new_epoch = v.skipping.load(Relaxed);
            let slow = v.path == Path::WebRelay;
            if new_epoch && !joinable {
                // Slow relays overflow often, and keyframes are large.
                let now = now_us();
                if slow && now > v.key_asked.load(Relaxed) + 3_000_000 {
                    v.key_asked.store(now, Relaxed);
                    need_key = true;
                }
                continue;
            }
            if v.video.try_send((packet.clone(), new_epoch)).is_ok() {
                v.skipping.store(false, Relaxed);
            } else {
                if !new_epoch {
                    v.overruns.fetch_add(1, Relaxed);
                }
                v.skipping.store(true, Relaxed);
                v.abort_epoch.notify_one();
                need_key |= !slow;
            }
        }
        if need_key {
            self.request_key();
        }
    }
}

async fn write_video(viewer: &Viewer, mut rx: mpsc::Receiver<(VideoPacket, bool)>) -> Result<()> {
    let mut stream = None;
    while let Some((packet, new_epoch)) = rx.recv().await {
        if new_epoch {
            let mut s = viewer.conn.open_uni().await?;
            s.write_all(&[proto::STREAM_VIDEO]).await?;
            stream = Some(s);
        }
        let Some(s) = &mut stream else { continue };
        let header = proto::media_header(packet.pts_us, packet.key, packet.data.len());
        let write = async {
            s.write_all(&header).await?;
            s.write_chunk(packet.data).await
        };
        let aborted = tokio::select! {
            r = write => { r?; false }
            _ = viewer.abort_epoch.notified() => true,
        };
        if aborted {
            // Discards everything still queued for this viewer.
            let _ = s.reset(VarInt::from_u32(0));
            stream = None;
        }
    }
    Ok(())
}

async fn write_audio(conn: &Connection, mut rx: mpsc::Receiver<AudioPacket>) -> Result<()> {
    let mut s = conn.open_uni().await?;
    s.set_priority(1)?;
    s.write_all(&[proto::STREAM_AUDIO]).await?;
    while let Some(p) = rx.recv().await {
        s.write_all(&proto::media_header(p.pts_us, true, p.data.len())).await?;
        s.write_chunk(p.data).await?;
    }
    Ok(())
}

struct Engine {
    ctl: Arc<VideoCtl>,
    video: std::thread::JoinHandle<Result<()>>,
}

/// Runs the encoder only while someone is watching and adapts its bitrate.
async fn supervise(share: Arc<Share>) {
    let opened = tokio::select! {
        opened = platform::open_source(share.cfg.source, share.cfg.remember.as_deref()) => opened,
        // Dropping the request closes the picker.
        _ = share.stopped.notified() => return,
    };
    let capture = match opened {
        Ok(c) => {
            let mut s = share.status.lock().unwrap();
            s.ready = true;
            s.restore_token = c.restore_token().map(str::to_owned);
            Arc::new(c)
        }
        Err(e) => {
            share.status.lock().unwrap().error = Some(format!("{e:#}"));
            share.stop();
            (share.repaint)();
            return;
        }
    };
    (share.repaint)();
    let mut engine: Option<Engine> = None;
    let mut last_viewer = Instant::now();
    let mut last_rate = Instant::now();
    let mut retry_at = Instant::now();
    let mut rate = RateControl::new(share.cfg.bitrate);

    while !share.is_closed() {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let watched = !share.viewers.lock().unwrap().is_empty();
        if watched {
            last_viewer = Instant::now();
        }

        if engine.as_ref().is_some_and(|e| e.video.is_finished()) {
            let e = engine.take().unwrap();
            e.ctl.stop.store(true, Relaxed);
            let message = match e.video.join() {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(_) => Some("Encoder abgestürzt".to_owned()),
            };
            let mut s = share.status.lock().unwrap();
            s.format = None;
            s.error = message;
            drop(s);
            retry_at = Instant::now() + Duration::from_secs(2);
            (share.repaint)();
        }

        if engine.is_none() && watched && Instant::now() >= retry_at {
            if share.viewers.lock().unwrap().iter().all(|v| v.path == Path::OwnRelay) {
                rate.current = rate.current.min(OWN_RELAY_START);
            }
            engine = Some(start_engine(&share, &capture, share.limit(rate.current)));
        } else if last_viewer.elapsed() > Duration::from_secs(3)
            && let Some(e) = engine.take()
        {
            e.ctl.stop.store(true, Relaxed);
            let _ = tokio::task::spawn_blocking(move || e.video.join()).await;
            share.status.lock().unwrap().format = None;
            rate = RateControl::new(share.cfg.bitrate);
            (share.repaint)();
        }

        let elapsed = last_rate.elapsed();
        if elapsed >= Duration::from_secs(1) {
            last_rate = Instant::now();
            let mut s = share.status.lock().unwrap();
            s.fps = share.frames.swap(0, Relaxed) as f32 / elapsed.as_secs_f32();
            s.mbps = share.bytes.swap(0, Relaxed) as f32 * 8e-6 / elapsed.as_secs_f32();
            drop(s);
            if let Some(e) = &engine {
                let (mut overrun, mut backlog) = (false, 0f32);
                let viewers = share.viewers.lock().unwrap();
                let only_relays = viewers.iter().all(|v| v.path == Path::WebRelay);
                for v in viewers.iter().filter(|v| only_relays || v.path != Path::WebRelay) {
                    overrun |= v.overruns.swap(0, Relaxed) > 0;
                    backlog = backlog.max(1.0 - v.video.capacity() as f32 / v.video.max_capacity() as f32);
                }
                drop(viewers);
                let bitrate = rate.update(overrun, backlog);
                e.ctl.bitrate.store(share.limit(bitrate), Relaxed);
                (share.repaint)();
            }
        }
    }
    if let Some(e) = engine {
        e.ctl.stop.store(true, Relaxed);
    }
}

fn start_engine(share: &Arc<Share>, capture: &Arc<platform::Capture>, bitrate: u32) -> Engine {
    let ctl = Arc::new(VideoCtl::default());
    ctl.bitrate.store(bitrate, Relaxed);
    ctl.want_key.store(true, Relaxed);
    *share.ctl.lock().unwrap() = ctl.clone();

    let video = {
        let (share, ctl, capture) = (share.clone(), ctl.clone(), capture.clone());
        std::thread::Builder::new()
            .name("encode".into())
            .spawn(move || platform::run_video(&capture, &VideoConfig { fps: share.cfg.fps }, &ctl, share.clone()))
            .expect("spawn encoder thread")
    };
    if share.cfg.audio.mode != Mode::Off {
        let (share, ctl) = (Arc::downgrade(share), ctl.clone());
        std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || run_audio(share, &ctl))
            .expect("spawn audio thread");
    }
    Engine { ctl, video }
}

fn run_audio(share: Weak<Share>, ctl: &VideoCtl) {
    let Some(selection) = share.upgrade().map(|s| s.cfg.audio.clone()) else { return };
    let mut encoder = match OpusBlocks::new() {
        Ok(e) => e,
        Err(e) => {
            if let Some(s) = share.upgrade() {
                s.status.lock().unwrap().audio_error = Some(format!("{e:#}"));
            }
            return;
        }
    };
    while !ctl.stop.load(Relaxed) {
        let result = platform::run_audio(&selection, &ctl.stop, &mut |samples, pts| {
            encoder.push(samples, pts, |p| {
                if let Some(s) = share.upgrade() {
                    s.push_audio(p);
                }
            })
        });
        let Some(s) = share.upgrade() else { return };
        s.status.lock().unwrap().audio_error = result.err().map(|e| format!("{e:#}"));
        drop(s);
        for _ in 0..20 {
            if !ctl.stop.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// Cuts a stream of interleaved stereo samples into 20 ms Opus packets.
struct OpusBlocks {
    encoder: opus::Encoder,
    pending: Vec<f32>,
    pending_pts: u64,
    out: Vec<u8>,
}

const BLOCK_SAMPLES: usize = 960 * 2;

impl OpusBlocks {
    fn new() -> Result<Self> {
        let mut encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio)?;
        encoder.set_bitrate(opus::Bitrate::Bits(160_000))?;
        Ok(Self { encoder, pending: Vec::new(), pending_pts: 0, out: vec![0; 4000] })
    }

    fn push(&mut self, samples: &[f32], pts: u64, mut emit: impl FnMut(AudioPacket)) {
        let expected = self.pending_pts + samples_to_us(self.pending.len());
        if self.pending.is_empty() || expected.abs_diff(pts) > 40_000 {
            self.pending.clear();
            self.pending_pts = pts;
        }
        self.pending.extend_from_slice(samples);
        let mut used = 0;
        while self.pending.len() - used >= BLOCK_SAMPLES {
            let block = &self.pending[used..used + BLOCK_SAMPLES];
            if let Ok(n) = self.encoder.encode_float(block, &mut self.out) {
                emit(AudioPacket { pts_us: self.pending_pts, data: Bytes::copy_from_slice(&self.out[..n]) });
            }
            used += BLOCK_SAMPLES;
            self.pending_pts += samples_to_us(BLOCK_SAMPLES);
        }
        self.pending.drain(..used);
        // Follow the capture clock so rounding never accumulates.
        if !self.pending.is_empty() {
            let end = pts + samples_to_us(samples.len());
            self.pending_pts = end.saturating_sub(samples_to_us(self.pending.len()));
        }
    }
}

fn samples_to_us(interleaved: usize) -> u64 {
    interleaved as u64 / 2 * 1_000_000 / 48_000
}

/// Lowers the bitrate quickly on congestion and recovers slowly.
struct RateControl {
    target: u32,
    current: u32,
    calm_secs: u32,
    /// Whether there was congestion before. Until then the bitrate rises quickly.
    congested: bool,
}

impl RateControl {
    fn new(target: u32) -> Self {
        Self { target, current: target, calm_secs: 0, congested: false }
    }

    fn update(&mut self, overrun: bool, backlog: f32) -> u32 {
        let factor = match (overrun, backlog) {
            (true, _) => 0.7,
            (_, b) if b > 0.5 => 0.85,
            _ => 1.0,
        };
        if factor < 1.0 {
            self.calm_secs = 0;
            self.congested = true;
            self.current = ((self.current as f32 * factor) as u32).max(MIN_BITRATE.min(self.target));
        } else {
            self.calm_secs += 1;
            let (wait, pause, growth) = if self.congested { (8, 4, 1.15) } else { (2, 2, 1.3) };
            if self.calm_secs >= wait && self.current < self.target {
                self.calm_secs = wait - pause;
                self.current = ((self.current as f32 * growth) as u32).min(self.target);
            }
        }
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_rises_quickly_until_the_first_congestion() {
        let mut r = RateControl::new(15_000_000);
        r.current = OWN_RELAY_START;
        for _ in 0..6 {
            r.update(false, 0.0);
        }
        assert!(r.current > 8_000_000);
        let low = r.update(true, 1.0);
        for _ in 0..6 {
            assert_eq!(r.update(false, 0.0), low);
        }
    }

    #[test]
    fn bitrate_drops_on_congestion_and_recovers_to_target() {
        let mut r = RateControl::new(10_000_000);
        assert_eq!(r.update(false, 0.0), 10_000_000);
        let low = r.update(true, 1.0);
        assert!(low < 7_100_000);
        for _ in 0..20 {
            r.update(true, 1.0);
        }
        assert_eq!(r.current, MIN_BITRATE);
        for _ in 0..200 {
            r.update(false, 0.0);
        }
        assert_eq!(r.current, 10_000_000);
    }

    #[test]
    fn audio_blocks_are_contiguous_and_resync_after_gaps() {
        let mut enc = OpusBlocks::new().unwrap();
        let mut pts = Vec::new();
        // 10 ms chunks: every second push completes one block.
        for i in 0..10u64 {
            enc.push(&[0.0; 960], 1_000_000 + i * 10_000, |p| pts.push(p.pts_us));
        }
        assert_eq!(pts, [1_000_000, 1_020_000, 1_040_000, 1_060_000, 1_080_000]);
        enc.push(&[0.0; 1920], 5_000_000, |p| pts.push(p.pts_us));
        assert_eq!(pts.last(), Some(&5_000_000));
    }
}
