//! The iroh endpoint: identity, incoming viewers and connection details.

use crate::{
    config::Config,
    proto::{self, ALPN, ShareCode, Token},
    share::{Path, Share},
    web,
};
use anyhow::{Context, Result};
use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    endpoint::{Connection, Incoming, QuicTransportConfig, QuicTransportConfigBuilder, VarInt, presets},
};
use noq_proto::congestion::Bbr3Config;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

pub const CLOSE_DENIED: VarInt = VarInt::from_u32(1);
pub const CLOSE_OFFLINE: VarInt = VarInt::from_u32(2);

pub struct Node {
    pub ep: Endpoint,
    pub code: ShareCode,
    pub name: Mutex<String>,
    share: Mutex<Option<Arc<Share>>>,
    web_url: watch::Sender<String>,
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
    /// `web_url` is the address of the page for viewers in the browser, or empty.
    pub async fn start(secret: SecretKey, token: Token, name: String, web_url: String) -> Result<Arc<Self>> {
        let ep = Endpoint::builder(presets::N0)
            .secret_key(secret)
            .alpns(vec![ALPN.to_vec(), web::ALPN.to_vec()])
            .transport_config(transport(1_500_000)?.build())
            .bind()
            .await
            .context("Netzwerk konnte nicht gestartet werden")?;
        let node = Arc::new(Self {
            code: ShareCode { id: ep.id(), token },
            ep,
            name: Mutex::new(name),
            share: Mutex::new(None),
            web_url: watch::Sender::new(web_url),
        });
        tokio::spawn(accept_loop(node.clone(), node.ep.clone(), false));
        tokio::spawn(own_relay_loop(node.clone()));
        Ok(node)
    }

    pub fn set_web_url(&self, url: &str) {
        self.web_url.send_if_modified(|old| {
            old != url && {
                *old = url.to_owned();
                true
            }
        });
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

/// `window` bounds how much stale video can pile up below our own queue.
fn transport(window: u64) -> Result<QuicTransportConfigBuilder> {
    Ok(QuicTransportConfig::builder()
        .send_window(window)
        .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
        .keep_alive_interval(Duration::from_secs(2)))
}

/// Where the page from `web/compose.yml` is reachable if it runs on this computer.
/// The environment variable `NATIVECAST_LOCAL_PAGE` replaces it.
const LOCAL_PAGE: &str = "http://localhost:8080";

/// Listens on the relay that belongs to the user's page, for browsers without a
/// direct path. It has an endpoint of its own, because the main one only stays
/// connected to a single relay, and other viewers do not know this one.
async fn own_relay_loop(node: Arc<Node>) {
    let mut urls = node.web_url.subscribe();
    loop {
        let page = web::page_url(&urls.borrow_and_update());
        let listen = async {
            let Some(page) = page else { return std::future::pending().await };
            match own_relay_endpoint(&node, &page).await {
                Ok(ep) => accept_loop(node.clone(), ep, true).await,
                Err(e) => eprintln!("Eigenes Relay: {e:#}"),
            }
            std::future::pending().await
        };
        tokio::select! {
            () = listen => {}
            r = urls.changed() => if r.is_err() { return },
        }
    }
}

async fn own_relay_endpoint(node: &Node, page: &str) -> Result<Endpoint> {
    // The nearest one wins. The way through the internet and back would take the
    // stream through our own line twice.
    let local = std::env::var("NATIVECAST_LOCAL_PAGE").unwrap_or_else(|_| LOCAL_PAGE.to_owned());
    let relays = [local.as_str(), page].into_iter().map(|url| Ok(RelayConfig::new(url.parse::<RelayUrl>()?, None)));
    let relays: RelayMap = relays.collect::<Result<Vec<_>>>()?.into_iter().collect();
    // Relays never lose anything, they let it pile up. So the delay has to tell
    // how much fits through, not the losses.
    let transport = transport(400_000)?.congestion_controller_factory(Arc::new(Bbr3Config::default())).build();
    Endpoint::builder(presets::Minimal)
        .secret_key(node.ep.secret_key().clone())
        .alpns(vec![web::ALPN.to_vec()])
        .transport_config(transport)
        .relay_mode(RelayMode::Custom(relays))
        .bind()
        .await
        .context("konnte nicht gestartet werden")
}

async fn accept_loop(node: Arc<Node>, ep: Endpoint, own_relay: bool) {
    while let Some(incoming) = ep.accept().await {
        let node = node.clone();
        tokio::spawn(async move {
            let _ = handle_incoming(node, incoming, own_relay).await;
        });
    }
}

async fn handle_incoming(node: Arc<Node>, incoming: Incoming, own_relay: bool) -> Result<()> {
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
        let fallback = if own_relay { Path::OwnRelay } else { Path::WebRelay };
        web::serve(share, conn, name, send, recv, fallback).await;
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
