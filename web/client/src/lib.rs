//! The part of the web viewer that needs iroh: finds the host by its share code
//! and carries messages between it and the page. `site/player.js` does the rest.

#[path = "../../../src/proto.rs"]
#[allow(dead_code)]
mod proto;
#[path = "../../../src/sync.rs"]
#[allow(dead_code)]
mod sync;

use iroh::{
    Endpoint,
    endpoint::{ApplicationClose, Connection, ConnectionError, QuicTransportConfig, RecvStream, SendStream, presets},
};
use js_sys::{Function, Uint8Array};
use std::{cell::RefCell, rc::Rc, time::Duration};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

const ALPN: &[u8] = b"nativecast-web/1";
const MAX_MESSAGE: usize = 64 << 10;

/// Data on its way through the relay. The public ones carry about 1 to 2 Mbit/s,
/// so more than this would only pile up and delay the stream by many seconds.
const RELAY_WINDOW: u32 = 150_000;

/// Errors are keywords, `player.js` has the texts for them.
fn reason(conn: &Connection) -> &'static str {
    match conn.close_reason() {
        Some(ConnectionError::ApplicationClosed(ApplicationClose { error_code, .. })) => match u64::from(error_code) {
            1 => "denied",
            2 => "offline",
            3 => "ended",
            _ => "lost",
        },
        _ => "lost",
    }
}

/// Whether the host does not know web viewers yet (TLS alert 120).
fn is_outdated(error: &dyn std::fmt::Debug) -> bool {
    format!("{error:?}").contains("error 120:")
}

#[wasm_bindgen(js_name = isValidCode)]
pub fn is_valid_code(code: &str) -> bool {
    code.parse::<proto::ShareCode>().is_ok()
}

/// This browser's end of all connections.
#[wasm_bindgen]
pub struct Client(Endpoint);

#[wasm_bindgen]
impl Client {
    pub async fn start() -> Result<Client, JsError> {
        let transport = QuicTransportConfig::builder()
            .receive_window(RELAY_WINDOW.into())
            .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
            .keep_alive_interval(Duration::from_secs(2))
            .build();
        let ep = Endpoint::builder(presets::N0)
            .transport_config(transport)
            .bind()
            .await
            .map_err(|e| JsError::new(&format!("{e:#}")))?;
        Ok(Self(ep))
    }

    /// Calls the host and introduces itself.
    pub async fn connect(&self, code: &str, name: &str) -> Result<Session, JsValue> {
        let code: proto::ShareCode = code.parse().map_err(|_| "invalid")?;
        let conn = self.0.connect(code.id, ALPN).await.map_err(|e| {
            web_sys::console::warn_1(&format!("{e:?}").into());
            if is_outdated(&e) { "outdated" } else { "unreachable" }
        })?;
        let hello = async {
            let (mut send, mut recv) = conn.open_bi().await?;
            proto::write_hello(&mut send, &code.token, name).await?;
            let host_name = proto::read_name(&mut recv).await?;
            anyhow::Ok((send, recv, host_name))
        };
        match hello.await {
            Ok((send, recv, host_name)) => {
                Ok(Session { conn, send: Rc::new(RefCell::new(Some(send))), recv: RefCell::new(Some(recv)), host_name })
            }
            Err(_) => Err(reason(&conn).into()),
        }
    }
}

/// A connection to one host, always through a relay.
#[wasm_bindgen]
pub struct Session {
    conn: Connection,
    send: Rc<RefCell<Option<SendStream>>>,
    recv: RefCell<Option<RecvStream>>,
    host_name: String,
}

#[wasm_bindgen]
impl Session {
    #[wasm_bindgen(getter, js_name = hostName)]
    pub fn host_name(&self) -> String {
        self.host_name.clone()
    }

    /// Sends control messages, one after the other. Wait for the previous one.
    pub async fn send(&self, kind: char, body: &str) -> Result<(), JsValue> {
        let Some(mut stream) = self.send.borrow_mut().take() else { return Err("busy".into()) };
        let mut message = vec![kind as u8];
        message.extend_from_slice(&(body.len() as u32).to_le_bytes());
        message.extend_from_slice(body.as_bytes());
        let result = stream.write_all(&message).await;
        *self.send.borrow_mut() = Some(stream);
        result.map_err(|_| "lost".into())
    }

    /// Calls `on_message(kind, body)` for everything the host says.
    pub fn listen(&self, on_message: Function) {
        let Some(mut recv) = self.recv.borrow_mut().take() else { return };
        spawn_local(async move {
            loop {
                let mut head = [0u8; 5];
                if recv.read_exact(&mut head).await.is_err() {
                    return;
                }
                let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
                let mut body = vec![0; len.min(MAX_MESSAGE)];
                if len > MAX_MESSAGE || recv.read_exact(&mut body).await.is_err() {
                    return;
                }
                let kind = (head[0] as char).to_string();
                let _ = on_message.call2(&JsValue::NULL, &kind.into(), &String::from_utf8_lossy(&body).as_ref().into());
            }
        });
    }

    /// Calls `on_packet(is_video, pts_us, key, data)` for media sent through the relay.
    pub fn receive(&self, on_packet: Function) {
        let conn = self.conn.clone();
        spawn_local(async move {
            while let Ok(mut stream) = conn.accept_uni().await {
                let mut kind = [0u8];
                if stream.read_exact(&mut kind).await.is_err() {
                    continue;
                }
                let read = read_stream(stream, kind[0], on_packet.clone());
                match kind[0] {
                    proto::STREAM_AUDIO => spawn_local(read),
                    // Streams of video follow each other.
                    proto::STREAM_VIDEO => read.await,
                    _ => {}
                }
            }
        });
    }

    /// Waits for the end of the connection and tells why.
    pub async fn closed(&self) -> String {
        let conn = self.conn.clone();
        conn.closed().await;
        reason(&conn).into()
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"");
    }

    /// Round-trip time through the relay in ms.
    #[wasm_bindgen(getter)]
    pub fn rtt(&self) -> f64 {
        let paths = self.conn.paths();
        paths.iter().find(|p| p.is_selected()).map_or(0.0, |p| p.rtt().as_secs_f64() * 1000.0)
    }
}

async fn read_stream(mut stream: RecvStream, kind: u8, on_packet: Function) {
    let video = kind == proto::STREAM_VIDEO;
    while let Ok(Some((pts_us, key, data))) = proto::read_media(&mut stream, kind).await {
        let args = js_sys::Array::of4(
            &video.into(),
            &(pts_us as f64).into(),
            &key.into(),
            &Uint8Array::from(data.as_ref()).into(),
        );
        let _ = on_packet.apply(&JsValue::NULL, &args);
    }
}

/// Decides when to present what, like the desktop viewer. Times are in µs.
#[wasm_bindgen]
pub struct Clock(sync::PlayClock);

#[wasm_bindgen]
impl Clock {
    #[wasm_bindgen(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(sync::PlayClock::new(150_000))
    }

    pub fn arrived(&self, pts_us: f64, now_us: f64) {
        self.0.on_arrival(pts_us as u64, now_us as u64);
    }

    pub fn due(&self, pts_us: f64) -> Option<f64> {
        self.0.due(pts_us as u64).map(|t| t as f64)
    }

    #[wasm_bindgen(getter, js_name = delayMs)]
    pub fn delay_ms(&self) -> u32 {
        self.0.delay_ms()
    }
}
