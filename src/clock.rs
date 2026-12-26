//! Monotonic microsecond clock shared by video and audio capture.
//!
//! Capture APIs report timestamps in the system's monotonic domain (QPC on
//! Windows, CLOCK_MONOTONIC on Linux). Using the same domain for "now" keeps
//! both media in sync without any conversion.

#[cfg(windows)]
pub fn now_us() -> u64 {
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f).ok() };
        f.max(1)
    });
    let mut t = 0i64;
    unsafe { QueryPerformanceCounter(&mut t).ok() };
    (t as i128 * 1_000_000 / freq as i128) as u64
}

#[cfg(target_os = "linux")]
pub fn now_us() -> u64 {
    // GStreamer's monotonic system clock is CLOCK_MONOTONIC.
    use gstreamer::prelude::ClockExt;
    use std::sync::OnceLock;
    static CLOCK: OnceLock<gstreamer::Clock> = OnceLock::new();
    CLOCK
        .get_or_init(|| {
            let _ = gstreamer::init();
            gstreamer::SystemClock::obtain()
        })
        .time()
        .useconds()
}
