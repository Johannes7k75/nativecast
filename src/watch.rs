//! Viewer side: connection, decoding, presentation and sound.

use crate::{
    clock::now_us,
    media::{AudioPacket, Frame, VideoPacket},
    net::{self, CLOSE_DENIED, CLOSE_OFFLINE, CLOSE_PAUSED, Node},
    platform::{self, Decoder, Limit},
    proto::{self, ALPN, ShareCode},
    remote::Controller,
    share::CLOSE_ENDED,
    sync::{AudioRing, PlayClock},
};
use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use iroh::endpoint::{Connection, ConnectionError, RecvStream, VarInt};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};
use tokio::sync::Notify;

/// How long before presentation a packet is decoded. Holding back compressed
/// packets instead of decoded pictures keeps memory use small.
const DECODE_LEAD_US: u64 = 40_000;
const MIN_DELAY_US: i64 = 150_000;
/// Remote control has to react quickly, that is worth an occasional hiccup.
const CONTROL_DELAY_US: i64 = 70_000;

#[derive(Clone, PartialEq, Debug)]
pub enum WatchStatus {
    Connecting,
    /// Not playing; reconnects automatically.
    Waiting(String),
    Playing,
    Failed(String),
}

#[derive(Clone, Default, Debug)]
pub struct WatchStats {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub mbps: f32,
    pub relay: bool,
    pub rtt_ms: u32,
    pub delay_ms: u32,
    pub skipped: u32,
}

pub struct Watch {
    pub code: ShareCode,
    status: Mutex<WatchStatus>,
    pub host_name: Mutex<String>,
    current: Mutex<Option<Arc<Frame>>>,
    stats: Mutex<WatchStats>,
    volume: AtomicU32,
    limit: Mutex<Limit>,
    limit_changed: Notify,
    closed: AtomicBool,
    close: Notify,
    shown: AtomicU32,
    skipped: AtomicU32,
    bytes: AtomicU64,
    pub audio_packets: AtomicU32,
    /// Loudest received sample since the last reading, as f32 bits.
    peak: AtomicU32,
    repaint: Box<dyn Fn() + Send + Sync>,
    pub remote: Controller,
}

impl Watch {
    pub fn start(
        rt: &tokio::runtime::Handle,
        node: Arc<Node>,
        code: ShareCode,
        repaint: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        let watch = Self::new(code, repaint);
        rt.spawn(run(watch.clone(), node));
        watch
    }

    /// A stream that is not connected yet.
    pub fn new(code: ShareCode, repaint: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            code,
            status: Mutex::new(WatchStatus::Connecting),
            host_name: Default::default(),
            current: Default::default(),
            stats: Default::default(),
            volume: AtomicU32::new(1f32.to_bits()),
            limit: Default::default(),
            limit_changed: Notify::new(),
            closed: AtomicBool::new(false),
            close: Notify::new(),
            shown: AtomicU32::new(0),
            skipped: AtomicU32::new(0),
            bytes: AtomicU64::new(0),
            audio_packets: AtomicU32::new(0),
            peak: AtomicU32::new(0),
            repaint: Box::new(repaint),
            remote: Default::default(),
        })
    }

    /// Asks the host for a picture that is not larger than this.
    pub fn set_limit(&self, limit: Limit) {
        if std::mem::replace(&mut *self.limit.lock().unwrap(), limit) != limit {
            self.limit_changed.notify_one();
        }
    }

    pub fn stop(&self) {
        self.closed.store(true, Relaxed);
        self.close.notify_one();
    }

    pub fn status(&self) -> WatchStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn stats(&self) -> WatchStats {
        self.stats.lock().unwrap().clone()
    }

    pub fn frame(&self) -> Option<Arc<Frame>> {
        self.current.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub fn pretend(&self, frame: Frame) {
        *self.current.lock().unwrap() = Some(Arc::new(frame));
        self.set_status(WatchStatus::Playing);
    }

    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Relaxed))
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.to_bits(), Relaxed);
    }

    fn set_status(&self, s: WatchStatus) {
        *self.status.lock().unwrap() = s;
        (self.repaint)();
    }
}

pub async fn run(watch: Arc<Watch>, node: Arc<Node>) {
    loop {
        let end = tokio::select! {
            r = session(&watch, &node) => r,
            _ = watch.close.notified() => break,
        };
        let status = match end {
            Err(e) if e.is::<Denied>() => {
                *watch.current.lock().unwrap() = None;
                watch.set_status(WatchStatus::Failed(
                    "Dieser Code gilt nicht mehr.\nLass dir einen neuen schicken.".into(),
                ));
                return;
            }
            Err(e) => WatchStatus::Waiting(format!("{e:#}")),
            Ok(()) => WatchStatus::Waiting("Verbindung getrennt".into()),
        };
        *watch.current.lock().unwrap() = None;
        watch.set_status(status);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = watch.close.notified() => break,
        }
    }
}

#[derive(Debug)]
struct Denied;

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("denied")
    }
}

impl std::error::Error for Denied {}

/// Turns the reason a connection ended into something worth showing.
fn explain(conn: &Connection, error: anyhow::Error) -> anyhow::Error {
    match conn.close_reason() {
        Some(ConnectionError::ApplicationClosed(c)) if c.error_code == CLOSE_DENIED => Denied.into(),
        Some(ConnectionError::ApplicationClosed(c)) if c.error_code == CLOSE_OFFLINE => {
            anyhow!("Stream ist gerade offline")
        }
        Some(ConnectionError::ApplicationClosed(c)) if c.error_code == CLOSE_PAUSED => {
            anyhow!("Du darfst hier gerade nicht zuschauen")
        }
        Some(ConnectionError::ApplicationClosed(c)) if c.error_code == CLOSE_ENDED => anyhow!("Stream beendet"),
        Some(_) => anyhow!("Verbindung verloren"),
        None => error,
    }
}

async fn session(watch: &Arc<Watch>, node: &Node) -> Result<()> {
    let connect = node.ep.connect(watch.code.id, ALPN);
    let conn = tokio::time::timeout(Duration::from_secs(20), connect)
        .await
        .context("Host nicht erreichbar")?
        .map_err(|_| anyhow!("Host nicht erreichbar"))?;
    // Closes the connection on every exit path, including cancellation.
    let _guard = CloseGuard(conn.clone());
    play(watch, node, &conn).await.map_err(|e| explain(&conn, e))
}

struct CloseGuard(Connection);

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.0.close(VarInt::from_u32(0), b"");
    }
}

async fn play(watch: &Arc<Watch>, node: &Node, conn: &Connection) -> Result<()> {
    let (mut control, mut recv) = conn.open_bi().await?;
    let own_name = node.name.lock().unwrap().clone();
    proto::write_hello(&mut control, &watch.code.token, &own_name).await?;
    // Right away, so that the first picture already has the right size.
    let limit = *watch.limit.lock().unwrap();
    control.write_all(&proto::limit_message(limit)).await?;
    *watch.host_name.lock().unwrap() = proto::read_name(&mut recv).await?;
    watch.set_status(WatchStatus::Playing);

    let clock = Arc::new(PlayClock::new(MIN_DELAY_US));
    let want_key = Arc::new(Notify::new());
    let alive = Arc::new(AtomicBool::new(true));
    let _stop_threads = StopFlag(alive.clone());

    let (frame_tx, frame_rx) = mpsc::sync_channel::<Frame>(2);
    let (video_tx, video_rx) = mpsc::channel::<VideoPacket>();
    let (audio_tx, audio_rx) = mpsc::channel::<AudioPacket>();
    {
        let (clock, want_key, alive) = (clock.clone(), want_key.clone(), alive.clone());
        spawn_thread("decode", move || decode_loop(video_rx, frame_tx, &clock, &want_key, &alive));
    }
    {
        let (watch, clock, alive) = (watch.clone(), clock.clone(), alive.clone());
        spawn_thread("present", move || present_loop(frame_rx, &watch, &clock, &alive));
    }
    {
        let (watch, clock) = (watch.clone(), clock.clone());
        spawn_thread("audio", move || audio_loop(audio_rx, &watch, &clock));
    }

    let receive = async {
        let mut video: Option<tokio::task::JoinHandle<Result<()>>> = None;
        loop {
            let mut stream = conn.accept_uni().await?;
            let mut kind = [0u8];
            if stream.read_exact(&mut kind).await.is_err() {
                continue;
            }
            match kind[0] {
                proto::STREAM_VIDEO => {
                    // The previous epoch was reset; finish it before the next.
                    if let Some(v) = video.take() {
                        v.await??;
                    }
                    let (watch, clock, tx) = (watch.clone(), clock.clone(), video_tx.clone());
                    video = Some(tokio::spawn(read_video(stream, watch, clock, tx)));
                }
                proto::STREAM_AUDIO => {
                    tokio::spawn(read_audio(stream, watch.clone(), clock.clone(), audio_tx.clone()));
                }
                other => bail!("Unbekannter Stream-Typ {other}"),
            }
        }
    };
    let requests = async {
        loop {
            tokio::select! {
                _ = want_key.notified() => control.write_all(&[proto::CTRL_KEYFRAME]).await?,
                _ = watch.limit_changed.notified() => {
                    let limit = *watch.limit.lock().unwrap();
                    control.write_all(&proto::limit_message(limit)).await?;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };
    let measure = async {
        let mut last = now_us();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let now = now_us();
            let secs = (now - last) as f32 * 1e-6;
            last = now;
            let (relay, rtt_ms) = net::path_info(conn);
            let mut s = watch.stats.lock().unwrap();
            s.fps = watch.shown.swap(0, Relaxed) as f32 / secs;
            s.mbps = watch.bytes.swap(0, Relaxed) as f32 * 8e-6 / secs;
            s.skipped = watch.skipped.load(Relaxed);
            s.delay_ms = clock.delay_ms();
            (s.relay, s.rtt_ms) = (relay, rtt_ms);
            drop(s);
            (watch.repaint)();
        }
    };
    let set_delay = |active| clock.set_min_delay(if active { CONTROL_DELAY_US } else { MIN_DELAY_US });
    let connect = || async { Ok(conn.open_bi().await?) };
    let remote_control = watch.remote.run(connect, platform::open_clipboard, set_delay, &*watch.repaint);
    tokio::select! {
        r = receive => r,
        r = requests => r,
        r = remote_control => r,
        _ = measure => Ok(()),
        e = conn.closed() => Err(e.into()),
    }
}

struct StopFlag(Arc<AtomicBool>);

impl Drop for StopFlag {
    fn drop(&mut self) {
        self.0.store(false, Relaxed);
    }
}

fn spawn_thread(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawn thread");
}

async fn read_video(
    mut stream: RecvStream,
    watch: Arc<Watch>,
    clock: Arc<PlayClock>,
    tx: mpsc::Sender<VideoPacket>,
) -> Result<()> {
    while let Some((pts_us, key, data)) = proto::read_media(&mut stream, proto::STREAM_VIDEO).await? {
        clock.on_arrival(pts_us, now_us());
        watch.bytes.fetch_add(data.len() as u64, Relaxed);
        if tx.send(VideoPacket { pts_us, key, data }).is_err() {
            break;
        }
    }
    Ok(())
}

async fn read_audio(
    mut stream: RecvStream,
    watch: Arc<Watch>,
    clock: Arc<PlayClock>,
    tx: mpsc::Sender<AudioPacket>,
) -> Result<()> {
    while let Some((pts_us, _, data)) = proto::read_media(&mut stream, proto::STREAM_AUDIO).await? {
        clock.on_arrival(pts_us, now_us());
        watch.bytes.fetch_add(data.len() as u64, Relaxed);
        watch.audio_packets.fetch_add(1, Relaxed);
        if tx.send(AudioPacket { pts_us, data }).is_err() {
            break;
        }
    }
    Ok(())
}

/// Sleeps until the timestamp is due (minus `lead`), following clock changes.
fn wait_until_due(clock: &PlayClock, pts_us: u64, lead: u64, alive: &AtomicBool) {
    while alive.load(Relaxed) {
        let Some(due) = clock.due(pts_us) else { return };
        let left = due.saturating_sub(lead).saturating_sub(now_us());
        if left == 0 {
            return;
        }
        std::thread::sleep(Duration::from_micros(left.min(50_000)));
    }
}

fn decode_loop(
    rx: mpsc::Receiver<VideoPacket>,
    tx: mpsc::SyncSender<Frame>,
    clock: &PlayClock,
    want_key: &Notify,
    alive: &AtomicBool,
) {
    let mut decoder: Option<Decoder> = None;
    for packet in rx {
        if !alive.load(Relaxed) {
            return;
        }
        if decoder.is_none() && !packet.key {
            want_key.notify_one();
            continue;
        }
        wait_until_due(clock, packet.pts_us, DECODE_LEAD_US, alive);
        let result = (|| {
            if decoder.is_none() {
                let tx = tx.clone();
                decoder = Some(Decoder::new(Box::new(move |frame| {
                    let _ = tx.send(frame);
                }))?);
            }
            decoder.as_mut().unwrap().decode(&packet)
        })();
        if let Err(e) = result {
            eprintln!("Decoder: {e:#}");
            decoder = None;
            want_key.notify_one();
        }
    }
}

fn present_loop(rx: mpsc::Receiver<Frame>, watch: &Watch, clock: &PlayClock, alive: &AtomicBool) {
    let mut next = rx.recv().ok();
    while let Some(frame) = next {
        wait_until_due(clock, frame.pts_us, 0, alive);
        if !alive.load(Relaxed) {
            return;
        }
        next = rx.try_recv().ok();
        let late = clock.due(frame.pts_us).is_some_and(|d| now_us() > d + 50_000);
        if late && next.is_some() {
            watch.skipped.fetch_add(1, Relaxed);
            continue;
        }
        {
            let mut s = watch.stats.lock().unwrap();
            (s.width, s.height) = (frame.width, frame.height);
        }
        *watch.current.lock().unwrap() = Some(Arc::new(frame));
        watch.shown.fetch_add(1, Relaxed);
        (watch.repaint)();
        if next.is_none() {
            next = rx.recv().ok();
        }
    }
}

fn audio_loop(rx: mpsc::Receiver<AudioPacket>, watch: &Arc<Watch>, clock: &Arc<PlayClock>) {
    let Ok(mut decoder) = opus::Decoder::new(48_000, opus::Channels::Stereo) else { return };
    let ring = Arc::new(Mutex::new(AudioRing::default()));
    let broken = Arc::new(AtomicBool::new(true));
    let mut output: Option<cpal::Stream> = None;
    let mut retry_at = 0;
    let mut pcm = vec![0f32; 5760 * 2];

    for packet in rx {
        if broken.load(Relaxed) && now_us() >= retry_at {
            drop(output.take());
            retry_at = now_us() + 1_000_000;
            broken.store(false, Relaxed);
            match open_output(&ring, watch, clock, &broken) {
                Ok(s) => output = Some(s),
                Err(e) => {
                    eprintln!("Audioausgabe: {e:#}");
                    broken.store(true, Relaxed);
                }
            }
        }
        if let Ok(n) = decoder.decode_float(&packet.data, &mut pcm, false) {
            let peak = pcm[..n * 2].iter().fold(f32::from_bits(watch.peak.load(Relaxed)), |m, s| m.max(s.abs()));
            watch.peak.store(peak.to_bits(), Relaxed);
            ring.lock().unwrap().push(packet.pts_us, &pcm[..n * 2]);
        }
    }
}

fn open_output(
    ring: &Arc<Mutex<AudioRing>>,
    watch: &Arc<Watch>,
    clock: &Arc<PlayClock>,
    broken: &Arc<AtomicBool>,
) -> Result<cpal::Stream> {
    let device = cpal::default_host().default_output_device().context("kein Ausgabegerät")?;
    let config = device.default_output_config()?.config();
    let (channels, rate) = (config.channels as usize, config.sample_rate);
    let (ring, watch, clock, broken) = (ring.clone(), watch.clone(), clock.clone(), broken.clone());
    let stream = device.build_output_stream(
        config,
        move |out: &mut [f32], info: &cpal::OutputCallbackInfo| {
            let t = info.timestamp();
            let latency = t.playback.duration_since(t.callback);
            let local = now_us() + latency.as_micros() as u64;
            ring.lock().unwrap().fill(out, channels, rate, local, &clock, watch.volume());
        },
        move |e| {
            eprintln!("Audioausgabe: {e}");
            if !matches!(e.kind(), cpal::ErrorKind::Xrun) {
                broken.store(true, Relaxed);
            }
        },
        None,
    )?;
    stream.play()?;
    Ok(stream)
}
