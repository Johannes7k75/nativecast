//! Platform backends: capture + encode, audio capture, decode.
//!
//! Both backends expose the same blocking functions. The caller runs them on
//! dedicated threads and stops them through [`VideoCtl`] or a stop flag.

use crate::media::VideoPacket;
use std::sync::atomic::{AtomicBool, AtomicU32};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use self::linux::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SourceId {
    /// Windows monitor handle.
    #[cfg(windows)]
    Monitor(isize),
    /// Windows window handle.
    #[cfg(windows)]
    Window(isize),
    /// Linux: the desktop portal shows its own picker.
    #[cfg(target_os = "linux")]
    Portal,
    /// Linux: synthetic picture for tests without a desktop session.
    #[cfg(target_os = "linux")]
    TestPattern,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Source {
    pub id: SourceId,
    pub label: String,
}

#[derive(Clone, PartialEq, Debug)]
pub enum AudioSource {
    Off,
    /// Everything except Discord, so viewers do not hear themselves.
    System,
    App {
        pid: u32,
        name: String,
    },
}

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub fps: u32,
}

/// Live controls for a running encoder.
#[derive(Default)]
pub struct VideoCtl {
    pub stop: AtomicBool,
    pub want_key: AtomicBool,
    pub bitrate: AtomicU32,
}

pub trait VideoSink: Send + Sync {
    fn started(&self, width: u32, height: u32, encoder: &str);
    fn packet(&self, packet: VideoPacket);
}

/// Executables whose sound is never part of the "System" audio source.
pub const CHAT_APPS: [&str; 5] = ["discord", "discordptb", "discordcanary", "vesktop", "legcord"];
