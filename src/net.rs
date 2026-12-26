//! The iroh endpoint: identity, incoming viewers and connection details.

use crate::{
    config::Config,
    proto::{self, ALPN, ShareCode, Token},
    share::Share,
    web,
};
use anyhow::{Context, Result};
use iroh::{
    Endpoint, SecretKey,
    endpoint::{Connection, Incoming, QuicTransportConfig, VarInt, presets},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub const CLOSE_DENIED: VarInt = VarInt::from_u32(1);
pub const CLOSE_OFFLINE: VarInt = VarInt::from_u32(2);

pub struct Node {
    pub ep: Endpoint,
    pub code: ShareCode,
    pub name: Mutex<String>,
    share: Mutex<Option<Arc<Share>>>,
}

/// Loads the persistent identity so the share code stays the same.
pub fn load_identity(cfg: &mut Config) -> (SecretKey, Token) {
    let stored = cfg.get("identity").and_then(|s| {
        let raw: Vec<u8> =
            (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
        <[u8; 48]>::try_from(raw).ok()
    });
    let raw = stored.unwrap_or_else(|| {
        let raw = new_identity();
        cfg.set("identity", raw.iter().map(|b| format!("{b:02x}")).collect::<String>());
        raw
    });
    (SecretKey::from_bytes(raw[..32].try_into().unwrap()), raw[32..].try_into().unwrap())
}

fn new_identity() -> [u8; 48] {
    let mut raw = [0; 48];
    raw[..32].copy_from_slice(&SecretKey::generate().to_bytes());
    raw[32..].copy_from_slice(&SecretKey::generate().to_bytes()[..16]);
    raw
}

impl Node {
    pub async fn start(secret: SecretKey, token: Token, name: String) -> Result<Arc<Self>> {
        let transport = QuicTransportConfig::builder()
            // Bounds how much stale video can pile up below our own queue.
            .send_window(1_500_000)
            .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
            .keep_alive_interval(Duration::from_secs(2))
            .build();
        let ep = Endpoint::builder(presets::N0)
            .secret_key(secret)
            .alpns(vec![ALPN.to_vec(), web::ALPN.to_vec()])
            .transport_config(transport)
            .bind()
            .await
            .context("Netzwerk konnte nicht gestartet werden")?;
        let node = Arc::new(Self {
            code: ShareCode { id: ep.id(), token },
            ep,
            name: Mutex::new(name),
            share: Mutex::new(None),
        });
        tokio::spawn(accept_loop(node.clone()));
        Ok(node)
    }

    /// Replaces the active share; the previous one is stopped.
    pub fn set_share(&self, share: Option<Arc<Share>>) {
        if let Some(old) = std::mem::replace(&mut *self.share.lock().unwrap(), share) {
            old.stop();
        }
    }

    pub fn share(&self) -> Option<Arc<Share>> {
        self.share.lock().unwrap().clone().filter(|s| !s.is_closed())
    }
}

async fn accept_loop(node: Arc<Node>) {
    while let Some(incoming) = node.ep.accept().await {
        let node = node.clone();
        tokio::spawn(async move {
            let _ = handle_incoming(node, incoming).await;
        });
    }
}

async fn handle_incoming(node: Arc<Node>, incoming: Incoming) -> Result<()> {
    let conn = incoming.await?;
    let handshake = async {
        let (send, mut recv) = conn.accept_bi().await?;
        let (token, name) = proto::read_hello(&mut recv).await?;
        anyhow::Ok((send, recv, token, name))
    };
    let (mut send, recv, token, name) = tokio::time::timeout(Duration::from_secs(10), handshake).await??;
    if token != node.code.token {
        conn.close(CLOSE_DENIED, b"denied");
        return Ok(());
    }
    let Some(share) = node.share() else {
        conn.close(CLOSE_OFFLINE, b"offline");
        return Ok(());
    };
    let own_name = node.name.lock().unwrap().clone();
    proto::write_welcome(&mut send, &own_name).await?;
    if conn.alpn() == web::ALPN {
        web::serve(share, conn, name, send, recv).await;
    } else {
        share.serve(conn, name, recv).await;
    }
    Ok(())
}

/// Whether the active path runs through a relay, and its round-trip time.
pub fn path_info(conn: &Connection) -> (bool, u32) {
    let paths = conn.paths();
    let active = paths.iter().find(|p| p.is_selected());
    active.map_or((false, 0), |p| (p.is_relay(), p.rtt().as_millis() as u32))
}

/// Says goodbye to all peers so they notice right away.
pub fn close(rt: &tokio::runtime::Runtime, node: &Node) {
    node.set_share(None);
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(1), node.ep.close()).await });
}
