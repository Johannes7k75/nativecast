//! Shows the host a picture the way viewers get it, by decoding its own stream.
//!
//! The capture is not touched for that. Another reader could interrupt it.

use crate::{
    clock::now_us,
    media::{Frame, VideoPacket},
    platform::{Decoder, Limit},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering::Relaxed},
    mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
};

/// Large enough for the window. Upright pictures need the height.
pub const SIZE: Limit = Limit(640, 640);
/// How long it goes on after it was last looked at, in µs.
const LINGER: u64 = 2_000_000;
/// The window is not drawn more often than this, in µs. A picture that contains
/// the window itself would otherwise never come to rest.
const INTERVAL: u64 = 66_000;
/// Keyframes cost all viewers quality, in µs.
const KEY_INTERVAL: u64 = 3_000_000;

type Shown = Arc<Mutex<Option<Arc<Frame>>>>;

#[derive(Default)]
pub struct Preview {
    /// When somebody last looked at it, in µs. 0 for never.
    looked: AtomicU64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The decoder ends together with this.
    packets: Option<SyncSender<VideoPacket>>,
    /// Every decoder has a place of its own. The last picture of an old one would
    /// otherwise turn up when the preview is opened again.
    shown: Shown,
    /// When a keyframe was last asked for, in µs.
    key_asked: u64,
}

impl Preview {
    /// The latest picture. Has to be called again and again, otherwise it ends.
    pub fn look(&self) -> Option<Arc<Frame>> {
        self.looked.store(now_us(), Relaxed);
        self.state.lock().unwrap().shown.lock().unwrap().clone()
    }

    /// Whether anybody is looking.
    pub fn is_open(&self) -> bool {
        let looked = self.looked.load(Relaxed);
        looked != 0 && now_us() < looked + LINGER
    }

    /// Ends right away.
    pub fn close(&self) {
        self.looked.store(0, Relaxed);
        self.tidy();
    }

    /// Frees everything once nobody is looking any more.
    pub fn tidy(&self) {
        if !self.is_open() {
            let mut state = self.state.lock().unwrap();
            state.packets = None;
            state.shown = Default::default();
        }
    }

    /// Takes a packet if it is needed, without waiting. `joinable` tells whether a
    /// decoder can start with it. Returns true if a keyframe is needed.
    pub fn push(&self, packet: &VideoPacket, joinable: bool, repaint: impl Fn() + Send + 'static) -> bool {
        if !self.is_open() {
            return false;
        }
        let mut state = self.state.lock().unwrap();
        if joinable && state.packets.is_none() {
            let (packets, queue) = sync_channel(30);
            let current = state.shown.lock().unwrap().clone();
            let shown = Arc::new(Mutex::new(current));
            state.shown = shown.clone();
            let run = move || decode(queue, shown, repaint);
            state.packets = std::thread::Builder::new().name("preview".into()).spawn(run).ok().map(|_| packets);
        }
        if let Some(packets) = &state.packets {
            match packets.try_send(packet.clone()) {
                Ok(()) => return false,
                // Too slow or broken. A new one starts at the next keyframe.
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => state.packets = None,
            }
        }
        let now = now_us();
        let ask = now >= state.key_asked + KEY_INTERVAL;
        if ask {
            state.key_asked = now;
        }
        ask
    }
}

fn decode(queue: Receiver<VideoPacket>, shown: Shown, repaint: impl Fn() + Send + 'static) {
    let mut last = 0;
    let decoder = Decoder::new(Box::new(move |frame| {
        let now = now_us();
        if now >= last + INTERVAL {
            last = now;
            *shown.lock().unwrap() = Some(Arc::new(frame));
            repaint();
        }
    }));
    let result = decoder.and_then(|mut decoder| {
        while let Ok(packet) = queue.recv() {
            decoder.decode(&packet)?;
        }
        Ok(())
    });
    if let Err(e) = result {
        eprintln!("Vorschau: {e:#}");
    }
}
