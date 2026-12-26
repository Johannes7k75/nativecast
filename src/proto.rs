//! Wire format and share codes.
//!
//! A viewer opens one bidirectional stream and sends a hello containing the
//! secret from the share code. The host answers and then opens unidirectional
//! streams: one long-lived audio stream and one video stream per "epoch".
//! When a viewer falls behind, the host resets the current video stream and
//! continues with a fresh one that starts at a keyframe.

use anyhow::{Context, Result, bail, ensure};
use bytes::{BufMut, Bytes, BytesMut};
use iroh::{
    EndpointId,
    endpoint::{RecvStream, SendStream},
};

pub const ALPN: &[u8] = b"nativecast/1";
pub const STREAM_VIDEO: u8 = 1;
pub const STREAM_AUDIO: u8 = 2;
pub const CTRL_KEYFRAME: u8 = b'K';
/// Followed by the largest useful width and height as u16, little endian. Hosts
/// that do not know it read on byte by byte and find nothing, or at worst send
/// one more keyframe.
pub const CTRL_LIMIT: u8 = b'L';

const MAX_VIDEO_PACKET: usize = 16 << 20;
const MAX_AUDIO_PACKET: usize = 4096;
const MEDIA_HEADER: usize = 13;

pub type Token = [u8; 16];

/// Everything a viewer needs to join: who to call and proof of invitation.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ShareCode {
    pub id: EndpointId,
    pub token: Token,
}

const PREFIX: &str = "nc1";
const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

impl std::fmt::Display for ShareCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut raw = self.id.as_bytes().to_vec();
        raw.extend_from_slice(&self.token);
        write!(f, "{PREFIX}{}", base32(&raw))
    }
}

impl std::str::FromStr for ShareCode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        // Tolerate whitespace, quotes and backticks from chat messages.
        let s: String = s.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
        let raw = s.strip_prefix(PREFIX).and_then(unbase32).context("Ungültiger Code")?;
        ensure!(raw.len() == 48, "Code unvollständig");
        let id = EndpointId::from_bytes(raw[..32].try_into().unwrap()).ok().context("Ungültiger Code")?;
        Ok(Self { id, token: raw[32..].try_into().unwrap() })
    }
}

fn base32(data: &[u8]) -> String {
    let mut out = String::new();
    let (mut acc, mut bits) = (0u32, 0);
    for &b in data {
        acc = acc << 8 | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[(acc >> bits & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[(acc << (5 - bits) & 31) as usize] as char);
    }
    out
}

fn unbase32(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        acc = acc << 5 | ALPHABET.iter().position(|&a| a == c)? as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

pub async fn write_hello(s: &mut SendStream, token: &Token, name: &str) -> Result<()> {
    let mut b = BytesMut::new();
    b.put_slice(token);
    put_name(&mut b, name);
    s.write_all(&b).await?;
    Ok(())
}

pub async fn read_hello(r: &mut RecvStream) -> Result<(Token, String)> {
    let mut token = Token::default();
    r.read_exact(&mut token).await?;
    Ok((token, read_name(r).await?))
}

pub async fn write_welcome(s: &mut SendStream, name: &str) -> Result<()> {
    let mut b = BytesMut::new();
    put_name(&mut b, name);
    s.write_all(&b).await?;
    Ok(())
}

pub async fn read_name(r: &mut RecvStream) -> Result<String> {
    let mut len = [0u8];
    r.read_exact(&mut len).await?;
    let mut buf = vec![0; len[0] as usize];
    r.read_exact(&mut buf).await?;
    Ok(clean_name(&buf))
}

/// Names come from strangers and are shown in one line.
pub fn clean_name(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).chars().filter(|c| !c.is_control()).take(40).collect()
}

fn put_name(b: &mut BytesMut, name: &str) {
    let mut end = name.len().min(255);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    b.put_u8(end as u8);
    b.put_slice(&name.as_bytes()[..end]);
}

/// Largest width and height that a picture may be transmitted with.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Limit(pub u32, pub u32);

impl Default for Limit {
    fn default() -> Self {
        Self::NONE
    }
}

impl Limit {
    pub const NONE: Self = Self(u32::MAX, u32::MAX);

    /// Limit for the usual 16:9 sizes. 0 stands for the original size.
    pub fn from_height(height: u32) -> Self {
        if height == 0 { Self::NONE } else { Self((height * 16).div_ceil(9), height) }
    }

    /// Fits into both.
    pub fn and(self, other: Self) -> Self {
        Self(self.0.min(other.0), self.1.min(other.1))
    }

    /// Has room for both.
    pub fn or(self, other: Self) -> Self {
        Self(self.0.max(other.0), self.1.max(other.1))
    }

    /// The smaller size for a picture that does not fit. Keeps its proportions,
    /// and 4:2:0 video needs even numbers.
    pub fn shrink(self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width <= self.0 && height <= self.1 {
            return None;
        }
        let scale = (self.0 as f64 / width as f64).min(self.1 as f64 / height as f64);
        let even = |v: u32| ((v as f64 * scale / 2.0).round() as u32 * 2).max(2);
        Some((even(width), even(height)))
    }
}

pub fn limit_message(limit: Limit) -> [u8; 5] {
    let mut m = [CTRL_LIMIT; 5];
    m[1..3].copy_from_slice(&(limit.0.min(u16::MAX as u32) as u16).to_le_bytes());
    m[3..].copy_from_slice(&(limit.1.min(u16::MAX as u32) as u16).to_le_bytes());
    m
}

/// Reads what follows `CTRL_LIMIT`.
pub fn parse_limit(b: [u8; 4]) -> Limit {
    let size = |v: [u8; 2], min| (u16::from_le_bytes(v) as u32).max(min);
    // Encoders refuse tiny pictures.
    Limit(size([b[0], b[1]], 320), size([b[2], b[3]], 180))
}

/// Media packet header: length, timestamp, flags.
pub fn media_header(pts_us: u64, key: bool, len: usize) -> [u8; MEDIA_HEADER] {
    let mut h = [0; MEDIA_HEADER];
    h[..4].copy_from_slice(&(len as u32).to_le_bytes());
    h[4..12].copy_from_slice(&pts_us.to_le_bytes());
    h[12] = key as u8;
    h
}

/// Reads one media packet, or `None` when the stream ended or was reset.
pub async fn read_media(r: &mut RecvStream, kind: u8) -> Result<Option<(u64, bool, Bytes)>> {
    let mut h = [0u8; MEDIA_HEADER];
    if r.read_exact(&mut h).await.is_err() {
        return Ok(None);
    }
    let len = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
    let limit = if kind == STREAM_VIDEO { MAX_VIDEO_PACKET } else { MAX_AUDIO_PACKET };
    if len > limit {
        bail!("Paket zu groß ({len} Bytes)");
    }
    let mut data = vec![0; len];
    if r.read_exact(&mut data).await.is_err() {
        return Ok(None);
    }
    Ok(Some((u64::from_le_bytes(h[4..12].try_into().unwrap()), h[12] != 0, data.into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_code_round_trips_through_chat_formatting() {
        let code = ShareCode { id: iroh::SecretKey::from_bytes(&[7; 32]).public(), token: [0xa5; 16] };
        let text = format!(" `{}`\n", code.to_string().to_uppercase());
        assert_eq!(text.parse::<ShareCode>().unwrap(), code);
    }

    #[test]
    fn limits_survive_the_wire() {
        let send = |limit| parse_limit(limit_message(limit)[1..].try_into().unwrap());
        assert_eq!(send(Limit(1920, 1080)), Limit(1920, 1080));
        assert_eq!(send(Limit(0, 0)), Limit(320, 180));
        assert_eq!(send(Limit::NONE).shrink(15360, 8640), None);
    }

    #[test]
    fn rejects_broken_codes() {
        let code = ShareCode { id: iroh::SecretKey::from_bytes(&[7; 32]).public(), token: [1; 16] }.to_string();
        assert!(code[..code.len() - 4].parse::<ShareCode>().is_err());
        assert!("hallo".parse::<ShareCode>().is_err());
        assert!("".parse::<ShareCode>().is_err());
    }
}
