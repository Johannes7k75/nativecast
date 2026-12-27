//! Host side: one encoder, fanned out to all connected viewers.

use crate::{
    audio_select::{AudioSelection, Mode},
    clock::now_us,
    friends::Guest,
    media::{AudioPacket, NAL_SPS, VideoPacket, annexb_has_nal},
    platform::{self, Limit, SourceId, VideoConfig, VideoCtl, VideoSink},
    proto,
    remote::{self, Asker},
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
    thread::JoinHandle,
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

/// Picture heights offered as a limit.
pub const HEIGHTS: [u32; 5] = [2160, 1440, 1080, 720, 480];

/// Corrects a height from a file or the command line. 0 means no limit.
pub fn check_height(height: u32) -> u32 {
    if height == 0 { 0 } else { height.clamp(180, 4320) }
}

/// What can be changed at any time.
#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub fps: u32,
    pub bitrate: u32,
    /// Never send more than this, whatever viewers ask for.
    pub limit: Limit,
    pub audio: AudioSelection,
}

#[derive(Clone, Debug)]
pub struct ShareConfig {
    pub source: SourceId,
    pub settings: Settings,
    /// Linux: ask the portal to remember the source. Holds the token of the
    /// last time, or nothing to let the user choose.
    pub remember: Option<String>,
}

#[derive(Clone, Default, Debug)]
pub struct ShareStatus {
    /// The source has been chosen.
    pub ready: bool,
    /// How many sources have been opened. Grows when another one was chosen.
    pub sources: u32,
    /// Another source is being chosen.
    pub picking: bool,
    /// Why the last change of the source failed.
    pub source_error: Option<String>,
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
    pub token: proto::Token,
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

/// The largest picture that a viewer can make use of, which may change as well.
pub type Wish = Arc<Mutex<Limit>>;

pub struct Viewer {
    guest: Guest,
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
    /// What this viewer can make use of.
    limit: Wish,
}

impl Viewer {
    /// Disconnects somebody who may not watch any more.
    fn check(&self) {
        if let Some(code) = self.guest.refusal() {
            self.conn.close(code, b"");
        }
    }

    fn queued(&self) -> usize {
        self.video.max_capacity() - self.video.capacity()
    }
}

/// Half a second of video; beyond that a viewer skips to a keyframe.
fn queue_limit(fps: u32) -> usize {
    (fps as usize / 2).max(10)
}

enum Request {
    Open(SourceId, Option<String>),
    Cancel,
}

pub struct Share {
    settings: Mutex<Settings>,
    source: Mutex<SourceId>,
    request: Mutex<Option<Request>>,
    status: Mutex<ShareStatus>,
    viewers: Mutex<Vec<Arc<Viewer>>>,
    ctl: Mutex<Arc<VideoCtl>>,
    frames: AtomicU32,
    bytes: AtomicU64,
    closed: AtomicBool,
    stopped: Notify,
    repaint: Box<dyn Fn() + Send + Sync>,
    pub remote: remote::Host,
    /// What the viewers see at the moment.
    target: Mutex<Option<platform::Target>>,
}

impl Share {
    pub fn start(
        rt: &tokio::runtime::Handle,
        cfg: ShareConfig,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        let share = Arc::new(Self {
            settings: Mutex::new(cfg.settings),
            source: Mutex::new(cfg.source),
            request: Default::default(),
            status: Default::default(),
            viewers: Default::default(),
            ctl: Default::default(),
            frames: AtomicU32::new(0),
            bytes: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            stopped: Notify::new(),
            repaint: Box::new(repaint),
            remote: remote::Host::new(Box::new(|target| Box::pin(platform::open_device(target)))),
            target: Default::default(),
        });
        rt.spawn(supervise(share.clone(), cfg.remember));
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

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Used after a moment, while viewers stay connected.
    pub fn set_settings(&self, settings: Settings) {
        *self.settings.lock().unwrap() = settings;
    }

    /// The source that was asked for last.
    pub fn source(&self) -> SourceId {
        *self.source.lock().unwrap()
    }

    /// Opens another source. The current one goes on until that has worked.
    pub fn change_source(&self, id: SourceId, remember: Option<String>) {
        *self.source.lock().unwrap() = id;
        *self.request.lock().unwrap() = Some(Request::Open(id, remember));
        let mut s = self.status.lock().unwrap();
        s.picking = true;
        s.source_error = None;
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub fn cancel_change(&self) {
        *self.request.lock().unwrap() = Some(Request::Cancel);
    }

    fn opened(&self, capture: platform::Capture) -> Arc<platform::Capture> {
        let picking = self.request.lock().unwrap().is_some();
        *self.target.lock().unwrap() = Some(capture.target());
        let mut s = self.status.lock().unwrap();
        s.ready = true;
        s.sources += 1;
        s.picking = picking;
        s.error = None;
        s.restore_token = capture.restore_token().map(str::to_owned);
        drop(s);
        (self.repaint)();
        Arc::new(capture)
    }

    fn not_opened(&self, error: String) {
        let picking = self.request.lock().unwrap().is_some();
        let mut s = self.status.lock().unwrap();
        s.picking = picking;
        s.source_error = Some(error);
        drop(s);
        (self.repaint)();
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
                ViewerInfo { name: v.guest.name(), token: v.guest.token, relay, rtt_ms }
            })
            .collect()
    }

    /// Applies changed rights to everybody who is connected.
    pub fn recheck(&self) {
        for v in self.viewers.lock().unwrap().iter() {
            v.check();
        }
        self.remote.recheck();
    }

    /// Serves one authenticated viewer until it disconnects.
    pub async fn serve(self: &Arc<Self>, conn: Connection, guest: Guest, mut control: RecvStream) {
        let limit = Wish::default();
        let control_loop = async {
            let mut b = [0u8];
            while control.read_exact(&mut b).await.is_ok() {
                match b[0] {
                    proto::CTRL_KEYFRAME => self.request_key(),
                    proto::CTRL_LIMIT => {
                        let mut size = [0u8; 4];
                        if control.read_exact(&mut size).await.is_err() {
                            break;
                        }
                        *limit.lock().unwrap() = proto::parse_limit(size);
                    }
                    _ => {}
                }
            }
        };
        // One request at a time. Older viewers never open such a stream.
        let who = Arc::new(guest.clone());
        let remote_control = async {
            while let Ok((send, recv)) = conn.accept_bi().await {
                let share = self.clone();
                let target = Arc::new(move || *share.target.lock().unwrap());
                if let Err(e) = self.remote.serve(who.clone(), send, recv, target, &*self.repaint).await {
                    eprintln!("Fernsteuerung: {e:#}");
                }
            }
        };
        let control = async {
            tokio::select! {
                _ = control_loop => {}
                _ = remote_control => {}
            }
        };
        self.serve_streams(&conn, guest, Path::Iroh, limit.clone(), control).await;
        conn.close(VarInt::from_u32(0), b"");
    }

    /// Sends video and sound over the connection until `control` or the connection ends.
    pub async fn serve_streams(
        &self,
        conn: &Connection,
        guest: Guest,
        path: Path,
        limit: Wish,
        control: impl Future<Output = ()>,
    ) {
        let (viewer, video_rx, audio_rx) = self.join(conn, guest, path, limit);
        tokio::select! {
            // Browsers read the streams in this order, and one of video may never end.
            biased;
            _ = write_audio(conn, audio_rx) => {}
            _ = write_video(&viewer, video_rx) => {}
            _ = control => {}
            _ = conn.closed() => {}
        }
        self.leave(&viewer);
    }

    /// Adds a viewer. Its packets arrive in the returned queues.
    pub fn join(
        &self,
        conn: &Connection,
        guest: Guest,
        path: Path,
        limit: Wish,
    ) -> (Arc<Viewer>, mpsc::Receiver<(VideoPacket, bool)>, mpsc::Receiver<AudioPacket>) {
        // Room for the highest frame rate, `queue_limit` stops earlier.
        let (video_tx, video_rx) = mpsc::channel(queue_limit(*FPS.end()));
        let (audio_tx, audio_rx) = mpsc::channel(100);
        let viewer = Arc::new(Viewer {
            guest,
            conn: conn.clone(),
            path,
            direct_rtt: AtomicU32::new(0),
            video: video_tx,
            audio: audio_tx,
            skipping: AtomicBool::new(true),
            overruns: AtomicU32::new(0),
            key_asked: AtomicU64::new(0),
            abort_epoch: Notify::new(),
            limit,
        });
        self.viewers.lock().unwrap().push(viewer.clone());
        if self.is_closed() {
            conn.close(CLOSE_ENDED, b"ended");
        }
        // Something may have changed since the handshake.
        viewer.check();
        self.request_key();
        (self.repaint)();
        (viewer, video_rx, audio_rx)
    }

    pub fn leave(&self, viewer: &Arc<Viewer>) {
        self.viewers.lock().unwrap().retain(|v| !Arc::ptr_eq(v, viewer));
        (self.repaint)();
    }

    /// There is one encoder for everybody, so the most demanding viewer decides,
    /// up to what the host allows. The others scale the picture down themselves.
    /// Nothing without viewers.
    fn limit(&self) -> Option<Limit> {
        let host = self.settings.lock().unwrap().limit;
        let wanted = self.viewers.lock().unwrap().iter().map(|v| *v.limit.lock().unwrap()).reduce(Limit::or);
        Some(host.and(wanted?))
    }

    /// Viewers in the browser may change their name at any time.
    pub fn rename(&self, guest: &Guest, name: String) {
        guest.rename(name);
        (self.repaint)();
    }

    /// Lowers the bitrate if nobody could receive more anyway.
    fn cap_bitrate(&self, bitrate: u32) -> u32 {
        let viewers = self.viewers.lock().unwrap();
        let only_relays = !viewers.is_empty() && viewers.iter().all(|v| v.path == Path::WebRelay);
        if only_relays { bitrate.min(RELAY_BITRATE) } else { bitrate }
    }

    /// What the encoder is told to produce at the moment.
    pub fn bitrate(&self) -> u32 {
        self.ctl.lock().unwrap().bitrate.load(Relaxed)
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

#[cfg(test)]
impl Share {
    /// Without sound, and on Windows without a picture, too.
    pub fn for_test(rt: &tokio::runtime::Handle) -> Arc<Self> {
        #[cfg(windows)]
        let source = SourceId::Monitor(0);
        #[cfg(target_os = "linux")]
        let source = SourceId::TestPattern(360);
        let audio = AudioSelection { mode: Mode::Off, ..Default::default() };
        let settings = Settings { fps: 30, bitrate: 1_000_000, limit: Limit::NONE, audio };
        Self::start(rt, ShareConfig { source, settings, remember: None }, || {})
    }

    /// Waits for the encoder. See `main` for what happens if the process ends too early.
    pub fn wait_for_end(self: Arc<Self>) {
        self.stop();
        let start = Instant::now();
        while Arc::strong_count(&self) > 1 {
            assert!(start.elapsed() < Duration::from_secs(5), "the encoder goes on");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(1));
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
        let limit = queue_limit(self.settings.lock().unwrap().fps);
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
            if v.queued() < limit && v.video.try_send((packet.clone(), new_epoch)).is_ok() {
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

/// How long settings have to stay the same before they are used, so that
/// dragging a slider or ticking several boxes counts as one change.
const SETTLE: Duration = Duration::from_millis(300);

struct Engine {
    ctl: Arc<VideoCtl>,
    video: JoinHandle<Result<()>>,
    audio: Option<AudioTask>,
}

struct AudioTask {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Engine {
    fn start(share: &Arc<Share>, capture: &Arc<platform::Capture>, settings: &Settings, bitrate: u32) -> Self {
        let (ctl, video) = start_video(share, capture, settings.fps, bitrate);
        Self { ctl, video, audio: AudioTask::start(share, &settings.audio) }
    }

    /// Viewers stay connected and go on with the first picture of the new encoder.
    async fn restart_video(&mut self, share: &Arc<Share>, capture: &Arc<platform::Capture>, fps: u32, bitrate: u32) {
        self.ctl.stop.store(true, Relaxed);
        wait_for(&self.video).await;
        (self.ctl, self.video) = start_video(share, capture, fps, bitrate);
    }

    async fn restart_audio(&mut self, share: &Arc<Share>, selection: &AudioSelection) {
        if let Some(a) = self.audio.take() {
            a.stop.store(true, Relaxed);
            wait_for(&a.thread).await;
        }
        share.status.lock().unwrap().audio_error = None;
        self.audio = AudioTask::start(share, selection);
    }

    fn stop(&self) {
        self.ctl.stop.store(true, Relaxed);
        if let Some(a) = &self.audio {
            a.stop.store(true, Relaxed);
        }
    }
}

async fn wait_for<T>(thread: &JoinHandle<T>) {
    while !thread.is_finished() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

impl AudioTask {
    fn start(share: &Arc<Share>, selection: &AudioSelection) -> Option<Self> {
        if selection.mode == Mode::Off {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (share, selection, stop2) = (Arc::downgrade(share), selection.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || run_audio(share, &selection, &stop2))
            .expect("spawn audio thread");
        Some(Self { stop, thread })
    }
}

/// A new source on its way. Dropping it closes the picker.
struct Opening(tokio::task::JoinHandle<Result<platform::Capture>>);

impl Opening {
    /// Returns once the picker is being closed, so that the next one waits for it.
    async fn cancel(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs the encoder only while someone is watching, adapts its bitrate and
/// follows changed settings.
async fn supervise(share: Arc<Share>, remember: Option<String>) {
    let source = share.source();
    let opened = tokio::select! {
        opened = platform::open_source(source, remember.as_deref()) => opened,
        // Dropping the request closes the picker.
        _ = share.stopped.notified() => return,
    };
    let mut capture = match opened {
        Ok(c) => share.opened(c),
        Err(e) => {
            share.status.lock().unwrap().error = Some(format!("{e:#}"));
            share.stop();
            (share.repaint)();
            return;
        }
    };
    let mut engine: Option<Engine> = None;
    let mut last_viewer = Instant::now();
    let mut last_rate = Instant::now();
    let mut retry_at = Instant::now();
    let mut opening: Option<Opening> = None;
    let mut active = share.settings();
    let mut wanted = active.clone();
    let mut limit_wanted = (active.limit, Instant::now());
    let mut wanted_since = Instant::now();
    let mut rate = RateControl::new(active.bitrate);

    while !share.is_closed() {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let watched = !share.viewers.lock().unwrap().is_empty();
        if watched {
            last_viewer = Instant::now();
        }

        let request = share.request.lock().unwrap().take();
        match request {
            Some(Request::Open(id, remember)) => {
                if let Some(previous) = opening.take() {
                    previous.cancel().await;
                }
                let open = async move { platform::open_source(id, remember.as_deref()).await };
                opening = Some(Opening(tokio::spawn(open)));
            }
            Some(Request::Cancel) => {
                opening = None;
                share.status.lock().unwrap().picking = false;
                (share.repaint)();
            }
            None => {}
        }
        let mut new_video = false;
        if opening.as_ref().is_some_and(|o| o.0.is_finished())
            && let Some(mut o) = opening.take()
        {
            match (&mut o.0).await {
                Ok(Ok(c)) => {
                    capture = share.opened(c);
                    retry_at = Instant::now();
                    new_video = true;
                }
                // The previous picture goes on.
                Ok(Err(e)) => share.not_opened(format!("{e:#}")),
                Err(e) => share.not_opened(e.to_string()),
            }
        }

        let now = share.settings();
        if now != wanted {
            wanted = now;
            wanted_since = Instant::now();
        }
        let mut new_audio = false;
        if wanted != active && wanted_since.elapsed() >= SETTLE {
            if wanted.bitrate != active.bitrate {
                rate = RateControl::new(wanted.bitrate);
            }
            new_video |= wanted.fps != active.fps;
            new_audio = wanted.audio != active.audio;
            active = wanted.clone();
        }

        if engine.as_ref().is_some_and(|e| e.video.is_finished()) {
            let e = engine.take().unwrap();
            e.stop();
            let message = match e.video.join() {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(_) => Some("Encoder abgestürzt".to_owned()),
            };
            let mut s = share.status.lock().unwrap();
            s.format = None;
            s.error = message;
            drop(s);
            // A new source or frame rate may work right away.
            retry_at = Instant::now() + if new_video { Duration::ZERO } else { Duration::from_secs(2) };
            (share.repaint)();
        }

        if engine.is_none() && watched && Instant::now() >= retry_at {
            if share.viewers.lock().unwrap().iter().all(|v| v.path == Path::OwnRelay) {
                rate.current = rate.current.min(OWN_RELAY_START);
            }
            engine = Some(Engine::start(&share, &capture, &active, share.cap_bitrate(rate.current)));
        } else if last_viewer.elapsed() > Duration::from_secs(3)
            && let Some(e) = engine.take()
        {
            e.stop();
            wait_for(&e.video).await;
            share.status.lock().unwrap().format = None;
            rate = RateControl::new(active.bitrate);
            (share.repaint)();
        } else if let Some(e) = &mut engine {
            e.ctl.bitrate.store(share.cap_bitrate(rate.current), Relaxed);
            // A new viewer says a moment later what it needs. Without the pause
            // the picture would change twice for everybody.
            let limit = share.limit().unwrap_or(limit_wanted.0);
            if limit != limit_wanted.0 {
                limit_wanted = (limit, Instant::now());
            } else if limit_wanted.1.elapsed() >= SETTLE {
                *e.ctl.limit.lock().unwrap() = limit;
            }
            if new_audio {
                e.restart_audio(&share, &active.audio).await;
            }
            if new_video {
                e.restart_video(&share, &capture, active.fps, share.cap_bitrate(rate.current)).await;
            }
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
                let limit = queue_limit(active.fps) as f32;
                let viewers = share.viewers.lock().unwrap();
                let only_relays = viewers.iter().all(|v| v.path == Path::WebRelay);
                for v in viewers.iter().filter(|v| only_relays || v.path != Path::WebRelay) {
                    overrun |= v.overruns.swap(0, Relaxed) > 0;
                    backlog = backlog.max(v.queued() as f32 / limit);
                }
                drop(viewers);
                let bitrate = rate.update(overrun, backlog);
                e.ctl.bitrate.store(share.cap_bitrate(bitrate), Relaxed);
                (share.repaint)();
            }
        }
    }
    if let Some(e) = engine {
        e.stop();
    }
}

fn start_video(
    share: &Arc<Share>,
    capture: &Arc<platform::Capture>,
    fps: u32,
    bitrate: u32,
) -> (Arc<VideoCtl>, JoinHandle<Result<()>>) {
    let ctl = Arc::new(VideoCtl::default());
    ctl.bitrate.store(bitrate, Relaxed);
    ctl.want_key.store(true, Relaxed);
    *ctl.limit.lock().unwrap() = share.limit().unwrap_or(share.settings().limit);
    *share.ctl.lock().unwrap() = ctl.clone();
    let (share, ctl2, capture) = (share.clone(), ctl.clone(), capture.clone());
    let video = std::thread::Builder::new()
        .name("encode".into())
        .spawn(move || platform::run_video(&capture, &VideoConfig { fps }, &ctl2, share))
        .expect("spawn encoder thread");
    (ctl, video)
}

fn run_audio(share: Weak<Share>, selection: &AudioSelection, stop: &AtomicBool) {
    let mut encoder = match OpusBlocks::new() {
        Ok(e) => e,
        Err(e) => {
            if let Some(s) = share.upgrade() {
                s.status.lock().unwrap().audio_error = Some(format!("{e:#}"));
            }
            return;
        }
    };
    while !stop.load(Relaxed) {
        let result = platform::run_audio(selection, stop, &mut |samples, pts| {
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
            if !stop.load(Relaxed) {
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

    /// Run by ci/e2e-linux.sh, which plays a tone as `mpv`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs PipeWire and a tone"]
    fn settings_change_while_someone_watches() {
        use crate::{net::Node, watch::*};
        let rt = crate::runtime();
        let (host, viewer) = (Node::for_test(&rt, "host"), Node::for_test(&rt, "viewer"));
        let only = |app: &str| AudioSelection { mode: Mode::Only, include: vec![app.into()], exclude: vec![] };
        let mut settings = Settings { fps: 30, bitrate: 5_000_000, limit: Limit::NONE, audio: only("firefox") };
        let source = SourceId::TestPattern(720);
        let share =
            Share::start(rt.handle(), ShareConfig { source, settings: settings.clone(), remember: None }, || {});
        host.set_share(Some(share.clone()));
        let watch = Watch::start(rt.handle(), viewer, host.first_code(), || {});
        watch.set_volume(0.0);

        let started = std::cell::Cell::new(false);
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                let limit = if started.get() { 6 } else { 25 };
                assert!(
                    start.elapsed() < Duration::from_secs(limit),
                    "{what}: {:?} {:?}",
                    watch.stats(),
                    share.status()
                );
                // Nobody is thrown out by a change.
                assert!(!started.get() || watch.status() == WatchStatus::Playing);
                std::thread::sleep(Duration::from_millis(100));
            }
            println!("{what}: {} ms", start.elapsed().as_millis());
        };
        let width = || watch.frame().map_or(0, |f| f.width);
        wait("start", &|| width() == 1280 && (25.0..35.0).contains(&watch.stats().fps));
        started.set(true);
        wait("silence", &|| watch.audio_packets.load(Relaxed) > 100);
        assert!(watch.take_peak() < 0.01);

        settings.audio = only("mpv");
        share.set_settings(settings.clone());
        wait("sound of another application", &|| watch.take_peak() > 0.2);
        settings.fps = 60;
        share.set_settings(settings.clone());
        wait("frame rate", &|| watch.stats().fps > 45.0);
        share.change_source(SourceId::TestPattern(360), None);
        wait("another picture", &|| width() == 640 && watch.stats().fps > 45.0);
        assert_eq!((share.status().sources, share.status().picking), (2, false));
        settings.bitrate = 3_000_000;
        settings.audio.mode = Mode::Off;
        share.set_settings(settings.clone());
        std::thread::sleep(Duration::from_secs(1));
        let packets = watch.audio_packets.load(Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(watch.audio_packets.load(Relaxed), packets);
        watch.take_peak();
        assert_eq!(share.ctl.lock().unwrap().bitrate.load(Relaxed), 3_000_000);
        settings.audio = only("mpv");
        share.set_settings(settings);
        wait("sound again", &|| watch.take_peak() > 0.2);

        assert_eq!(share.viewers().len(), 1);
        watch.stop();
        host.set_share(None);
        share.wait_for_end();
    }

    /// Run by ci/e2e-linux.sh. Slow pictures, so that any computer can keep up.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an encoder"]
    fn the_most_demanding_viewer_decides_the_size() {
        use crate::{net::Node, watch::*};
        let rt = crate::runtime();
        let node = |name: &str| Node::for_test(&rt, name);
        let audio = AudioSelection { mode: Mode::Off, ..Default::default() };
        let mut settings = Settings { fps: 10, bitrate: 3_000_000, limit: Limit::NONE, audio };
        let cfg = ShareConfig { source: SourceId::TestPattern(1440), settings: settings.clone(), remember: None };
        let share = Share::start(rt.handle(), cfg, || {});
        let host = node("host");
        host.set_share(Some(share.clone()));
        let join = |name: &str, limit| {
            let watch = Watch::new(host.first_code(), || {});
            watch.set_limit(limit);
            rt.spawn(run(watch.clone(), node(name)));
            watch
        };
        // Also notices when the picture takes a detour.
        let sizes = Mutex::new(vec![]);
        let wait = |what: &str, size: (u32, u32), watches: &[&Arc<Watch>]| {
            let start = Instant::now();
            let mut good = 0;
            while good < 12 {
                let encoded = share.status().format.map(|(w, h, _)| (w, h));
                let shown = |w: &&Arc<Watch>| w.frame().map(|f| (f.width, f.height)) == Some(size);
                good = if encoded == Some(size) && watches.iter().all(shown) { good + 1 } else { 0 };
                let mut sizes = sizes.lock().unwrap();
                if encoded.is_some() && sizes.last() != Some(&encoded) {
                    sizes.push(encoded);
                }
                assert!(start.elapsed() < Duration::from_secs(25), "{what}: {sizes:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
            println!("{what}: {} ms", start.elapsed().as_millis());
        };
        let a = join("a", Limit(1920, 1080));
        wait("smaller screen", (1920, 1080), &[&a]);
        let b = join("b", Limit(1280, 720));
        wait("even smaller screen", (1920, 1080), &[&a, &b]);
        b.set_limit(Limit::NONE);
        wait("no limit", (2560, 1440), &[&a, &b]);
        settings.limit = Limit::from_height(720);
        share.set_settings(settings.clone());
        wait("limit of the host", (1280, 720), &[&a, &b]);
        settings.limit = Limit::NONE;
        share.set_settings(settings);
        wait("no limit again", (2560, 1440), &[&a, &b]);
        b.stop();
        wait("only the smaller screen is left", (1920, 1080), &[&a]);
        a.set_limit(Limit(1080, 1920));
        wait("upright screen", (1080, 608), &[&a]);
        println!("encoder: {:?}", share.status().format);
        let widths: Vec<_> = sizes.lock().unwrap().iter().map(|s| s.unwrap().0).collect();
        assert_eq!(widths, [1920, 2560, 1280, 2560, 1920, 1080]);
        a.stop();
        host.set_share(None);
        share.wait_for_end();
    }

    /// Run by ci/remote-linux.sh, which checks what has arrived.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs an invisible desktop"]
    fn a_viewer_controls_the_desktop() {
        use crate::{
            net::Node,
            remote::{Input, Phase, Policy, Reason},
            watch::*,
        };
        let rt = crate::runtime();
        let (host, viewer) = (Node::for_test(&rt, "host"), Node::for_test(&rt, "viewer"));
        let audio = AudioSelection { mode: Mode::Off, ..Default::default() };
        let settings = Settings { fps: 30, bitrate: 3_000_000, limit: Limit::NONE, audio };
        let cfg = ShareConfig { source: SourceId::TestPattern(360), settings, remember: None };
        let share = Share::start(rt.handle(), cfg, || {});
        host.set_share(Some(share.clone()));
        let watch = Watch::start(rt.handle(), viewer, host.first_code(), || {});
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(
                    start.elapsed() < Duration::from_secs(25),
                    "{what}: {:?} {:?}",
                    watch.status(),
                    share.remote.error()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("{what}: {} ms", start.elapsed().as_millis());
        };
        wait("picture", &|| watch.frame().is_some());
        watch.remote.ask();
        wait("refused", &|| watch.remote.phase() == Phase::Off(Some(Reason::Refused)));
        share.remote.attend();
        let mut friends = host.friends.list();
        friends[0].control = Policy::Accept;
        host.friends.set(friends);
        host.recheck();
        watch.remote.ask();
        wait("control", &|| watch.remote.phase() == Phase::Active);
        assert_eq!(share.remote.active().as_deref(), Some("Kim („viewer“)"));
        assert!(watch.stats().delay_ms <= 150);

        let send = |inputs: &[Input]| {
            for input in inputs {
                watch.remote.send(*input);
                std::thread::sleep(Duration::from_millis(60));
            }
        };
        let tap = |code| [Input::Key(code, true), Input::Key(code, false)];
        send(&[Input::Move(16384, 32768), Input::Button(0, true), Input::Button(0, false)]);
        send(&[Input::Button(4, true), Input::Button(4, false)]);
        send(&[Input::Wheel(0, -120), Input::Wheel(120, 0), Input::Wheel(0, 40)]);
        // On a German keyboard: z, question mark and the euro sign.
        send(&tap(21));
        for (modifier, code) in [(42, 12), (100, 18)] {
            send(&[Input::Key(modifier, true)]);
            send(&tap(code));
            send(&[Input::Key(modifier, false)]);
        }
        // Still held when the host ends it.
        send(&[Input::Key(29, true), Input::Button(1, true)]);
        share.remote.end();
        wait("end", &|| watch.remote.phase() == Phase::Off(Some(Reason::Ended)));
        assert_eq!(share.remote.active(), None);
        assert_eq!(watch.status(), WatchStatus::Playing);
        watch.stop();
        host.set_share(None);
        std::thread::sleep(Duration::from_secs(2));
    }
}
