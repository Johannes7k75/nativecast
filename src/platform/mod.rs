//! Platform backends: capture + encode, audio capture, decode.
//!
//! Both backends expose the same blocking functions. The caller runs them on
//! dedicated threads and stops them through [`VideoCtl`] or a stop flag.

use crate::media::VideoPacket;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU32},
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use self::linux::*;

/// Brings our window to the front, given the activation token of the program
/// that asked for it.
pub type Raiser = Box<dyn Fn(Option<&str>) + Send + Sync>;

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
    /// Linux: synthetic picture of this height for tests without a desktop session.
    #[cfg(target_os = "linux")]
    TestPattern(u32),
}

#[derive(Clone, PartialEq, Debug)]
pub struct Source {
    pub id: SourceId,
    pub label: String,
    /// Finds the source again after a restart: `kind:name`, for windows
    /// followed by a tab and the title. Empty if that is not possible.
    pub key: String,
}

/// Looks for the source a profile was saved with. A window may have changed its
/// title, but then it has to be the only one of its application.
pub fn find_source(sources: &[Source], key: &str) -> Option<usize> {
    if key.is_empty() {
        return None;
    }
    let exact = sources.iter().position(|s| s.key == key);
    exact.or_else(|| {
        let app = key.split_once('\t')?.0;
        let same = |s: &Source| s.key.split_once('\t').is_some_and(|(a, _)| a == app);
        let mut found = sources.iter().enumerate().filter(|(_, s)| same(s)).map(|(i, _)| i);
        found.next().filter(|_| found.next().is_none())
    })
}

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub fps: u32,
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

/// Live controls for a running encoder.
#[derive(Default)]
pub struct VideoCtl {
    pub stop: AtomicBool,
    pub want_key: AtomicBool,
    pub bitrate: AtomicU32,
    pub limit: Mutex<Limit>,
}

pub trait VideoSink: Send + Sync {
    fn started(&self, width: u32, height: u32, encoder: &str);
    fn packet(&self, packet: VideoPacket);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_shrink_but_never_grow() {
        let full_hd = Limit::from_height(1080);
        assert_eq!(full_hd, Limit(1920, 1080));
        assert_eq!(full_hd.shrink(2560, 1440), Some((1920, 1080)));
        assert_eq!(full_hd.shrink(3440, 1440), Some((1920, 804)));
        assert_eq!(full_hd.shrink(1080, 1920), Some((608, 1080)));
        assert_eq!(full_hd.shrink(1920, 1080), None);
        assert_eq!(full_hd.shrink(801, 601), None);
        assert_eq!(Limit::from_height(0).shrink(7680, 4320), None);
        assert_eq!(full_hd.or(Limit(1280, 1440)), Limit(1920, 1440));
        assert_eq!(Limit::NONE.and(full_hd), full_hd);
    }

    #[test]
    fn saved_sources_are_found_again_but_never_confused() {
        #[cfg(windows)]
        let id = SourceId::Monitor(0);
        #[cfg(target_os = "linux")]
        let id = SourceId::Portal;
        let keys = ["monitor:1", "window:firefox\tNews", "window:editor\ta", "window:editor\tb"];
        let sources = keys.map(|k| Source { id, label: String::new(), key: k.into() });
        assert_eq!(find_source(&sources, "monitor:1"), Some(0));
        assert_eq!(find_source(&sources, "monitor:2"), None);
        assert_eq!(find_source(&sources, "window:firefox\tother page"), Some(1));
        assert_eq!(find_source(&sources, "window:editor\tb"), Some(3));
        assert_eq!(find_source(&sources, "window:editor\tc"), None);
        assert_eq!(find_source(&sources, ""), None);
    }
}
