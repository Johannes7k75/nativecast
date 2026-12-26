//! Playback clock and audio resampling: keeps picture and sound together.

use std::{collections::VecDeque, sync::Mutex};

/// Time reserved between a packet's arrival and its presentation.
const LEAD_US: i64 = 50_000;
const MAX_DELAY_US: i64 = 2_000_000;
const FLOOR_WINDOW_US: u64 = 10_000_000;

/// Maps host timestamps to local presentation times.
///
/// The fastest recently seen transit time approximates the constant part of
/// clock offset plus network latency. On top of that sits a delay that grows
/// as soon as packets arrive late and shrinks slowly while they do not.
pub struct PlayClock(Mutex<State>);

struct State {
    min_delay: i64,
    delay: i64,
    offset: Option<i64>,
    floor: [i64; 2],
    window_start: u64,
    last_late: u64,
    last_update: u64,
}

impl PlayClock {
    pub fn new(min_delay_us: i64) -> Self {
        Self(Mutex::new(State {
            min_delay: min_delay_us,
            delay: min_delay_us,
            offset: None,
            floor: [i64::MAX; 2],
            window_start: 0,
            last_late: 0,
            last_update: 0,
        }))
    }

    /// Used at once, unless the network needs a longer delay anyway.
    pub fn set_min_delay(&self, min_delay_us: i64) {
        let s = &mut *self.0.lock().unwrap();
        if s.delay <= s.min_delay {
            s.delay = min_delay_us;
            // Jumps with the next packet instead of catching up slowly.
            s.offset = None;
        }
        s.min_delay = min_delay_us;
        s.delay = s.delay.max(min_delay_us);
    }

    pub fn on_arrival(&self, pts_us: u64, now: u64) {
        let s = &mut *self.0.lock().unwrap();
        let transit = now as i64 - pts_us as i64;
        if now.saturating_sub(s.window_start) > FLOOR_WINDOW_US {
            s.floor = [i64::MAX, s.floor[0]];
            s.window_start = now;
        }
        s.floor[0] = s.floor[0].min(transit);
        let floor = s.floor[0].min(s.floor[1]);
        let elapsed = now.saturating_sub(s.last_update) as i64;
        s.last_update = now;

        let needed = transit - floor + LEAD_US;
        if needed > s.delay {
            s.delay = (needed + 20_000).min(MAX_DELAY_US);
            s.last_late = now;
        } else if s.offset.is_some() && now.saturating_sub(s.last_late) > 15_000_000 {
            s.delay = (s.delay - elapsed.min(1_000_000) / 100).max(s.min_delay);
        }

        let target = floor + s.delay;
        s.offset = Some(match s.offset {
            // Waiting longer happens at once, catching up is too slow to notice.
            Some(o) if target < o => o - (o - target).min(elapsed.min(1_000_000) / 200),
            _ => target,
        });
    }

    /// Local time at which a host timestamp should be shown or heard.
    pub fn due(&self, pts_us: u64) -> Option<u64> {
        let s = self.0.lock().unwrap();
        Some((pts_us as i64 + s.offset?).max(0) as u64)
    }

    /// Host timestamp that should be heard at the given local time.
    fn pts_at(&self, local_us: u64) -> Option<i64> {
        Some(local_us as i64 - self.0.lock().unwrap().offset?)
    }

    pub fn delay_ms(&self) -> u32 {
        (self.0.lock().unwrap().delay / 1000) as u32
    }
}

/// Decoded audio waiting for playback, 48 kHz stereo.
#[derive(Default)]
pub struct AudioRing {
    samples: VecDeque<[f32; 2]>,
    /// Host timestamp of `samples[0]`.
    head_us: f64,
    /// Fractional read position in front of `samples[1]`.
    frac: f64,
    playing: bool,
}

const RATE: f64 = 48_000.0;

impl AudioRing {
    pub fn push(&mut self, pts_us: u64, interleaved: &[f32]) {
        let tail = self.head_us + self.samples.len() as f64 / RATE * 1e6;
        let gap = pts_us as f64 - tail;
        if self.samples.is_empty() || gap.abs() > 1_000_000.0 {
            self.samples.clear();
            self.head_us = pts_us as f64;
            self.frac = 0.0;
        } else if gap > 10_000.0 {
            let missing = (gap * RATE / 1e6) as usize;
            self.samples.extend(std::iter::repeat_n([0.0; 2], missing));
        }
        self.samples.extend(interleaved.as_chunks::<2>().0);
        // Safety net in case playback stalls, e.g. while the device changes.
        while self.samples.len() > 48_000 * 4 {
            self.drop_front(48_000);
        }
    }

    fn drop_front(&mut self, n: usize) {
        let n = n.min(self.samples.len());
        self.samples.drain(..n);
        self.head_us += n as f64 / RATE * 1e6;
    }

    /// Fills `out` (interleaved, `channels` wide) with audio due at `local_us`.
    pub fn fill(&mut self, out: &mut [f32], channels: usize, rate: u32, local_us: u64, clock: &PlayClock, volume: f32) {
        out.fill(0.0);
        let Some(want) = clock.pts_at(local_us) else { return };
        let mut frames = out.chunks_exact_mut(channels);

        let mut error_us = self.head_us - want as f64;
        if error_us < -60_000.0 || (!self.playing && error_us < 0.0) {
            self.drop_front((-error_us * RATE / 1e6) as usize);
            error_us = self.head_us - want as f64;
        }
        if error_us > 60_000.0 || (!self.playing && error_us > 0.0) {
            let silent = (error_us * rate as f64 / 1e6) as usize;
            self.playing = false;
            if silent >= frames.len() {
                return;
            }
            frames.by_ref().take(silent).for_each(drop);
            error_us = 0.0;
        }

        // Steer small deviations away by playing up to 0.5 % faster or slower.
        let steer = if error_us.abs() < 4_000.0 { 0.0 } else { (error_us / 1e6).clamp(-0.005, 0.005) };
        let step = RATE / rate as f64 * (1.0 - steer);
        self.playing = true;
        for frame in frames {
            if self.samples.len() < 4 {
                self.playing = false;
                break;
            }
            let s = [self.samples[0], self.samples[1], self.samples[2], self.samples[3]];
            for (c, o) in frame.iter_mut().enumerate().take(2) {
                *o = hermite(s[0][c], s[1][c], s[2][c], s[3][c], self.frac as f32) * volume;
            }
            if channels == 1 {
                let right = hermite(s[0][1], s[1][1], s[2][1], s[3][1], self.frac as f32) * volume;
                frame[0] = (frame[0] + right) * 0.5;
            }
            self.frac += step;
            let whole = self.frac as usize;
            self.frac -= whole as f64;
            self.drop_front(whole);
        }
    }
}

/// Catmull-Rom interpolation between `b` and `c`.
fn hermite(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let c1 = 0.5 * (c - a);
    let c2 = a - 2.5 * b + 2.0 * c - 0.5 * d;
    let c3 = 0.5 * (d - a) + 1.5 * (b - c);
    ((c3 * t + c2) * t + c1) * t + b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_adds_minimum_delay_to_fastest_transit() {
        let c = PlayClock::new(150_000);
        c.on_arrival(1_000, 501_000);
        c.on_arrival(21_000, 531_000); // 10 ms slower
        assert_eq!(c.due(21_000), Some(21_000 + 500_000 + 150_000));
    }

    #[test]
    fn late_packets_increase_the_delay_which_later_recovers() {
        let c = PlayClock::new(150_000);
        c.on_arrival(0, 100_000);
        c.on_arrival(20_000, 520_000); // 400 ms late
        assert_eq!(c.delay_ms(), 470);
        for i in 1..6000u64 {
            c.on_arrival(520_000 + i * 20_000, 620_000 + i * 20_000);
        }
        assert_eq!(c.delay_ms(), 150);
    }

    #[test]
    fn a_shorter_delay_is_used_at_once_unless_the_network_is_slow() {
        let c = PlayClock::new(150_000);
        c.on_arrival(0, 100_000);
        c.set_min_delay(70_000);
        c.on_arrival(10_000, 110_000);
        assert_eq!(c.due(10_000), Some(180_000));
        c.set_min_delay(150_000);
        c.on_arrival(20_000, 120_000);
        assert_eq!(c.due(20_000), Some(270_000));
        // 200 ms late, which needs 270 ms.
        c.on_arrival(30_000, 330_000);
        c.set_min_delay(70_000);
        assert_eq!(c.delay_ms(), 270);
    }

    #[test]
    fn audio_starts_exactly_when_due() {
        let clock = PlayClock::new(100_000);
        clock.on_arrival(0, 0); // offset = 100 ms
        let mut ring = AudioRing::default();
        ring.push(0, &[0.5; 9600]);
        let mut out = [0f32; 960]; // 10 ms
        ring.fill(&mut out, 2, 48_000, 95_000, &clock, 1.0);
        assert_eq!(out[470], 0.0);
        assert!((out[490] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn stale_audio_is_dropped_and_gaps_become_silence() {
        let clock = PlayClock::new(100_000);
        clock.on_arrival(0, 0);
        let mut ring = AudioRing::default();
        ring.push(0, &[1.0; 96_00]);
        ring.push(200_000, &[1.0; 960]); // 100 ms gap
        assert_eq!(ring.samples.len(), 4800 + 4800 + 480);
        let mut out = [0f32; 96];
        ring.fill(&mut out, 2, 48_000, 350_000, &clock, 1.0);
        assert!(ring.head_us >= 200_000.0);
    }

    #[test]
    fn device_drift_is_steered_back() {
        let clock = PlayClock::new(100_000);
        clock.on_arrival(0, 0);
        let mut ring = AudioRing::default();
        let mut out = [0f32; 960];
        // Audio arrives in real time, but the device takes 10.02 ms to play
        // 480 frames. Uncorrected that would add up to 100 ms here.
        let mut produced = 0u64;
        for i in 0..5000u64 {
            let now = i * 10_020;
            while produced * 10_000 < now + 30_000 {
                ring.push(produced * 10_000, &[0.1; 960]);
                produced += 1;
            }
            ring.fill(&mut out, 2, 48_000, 100_000 + now, &clock, 1.0);
            let error = ring.head_us - (now + 10_020) as f64;
            assert!(error.abs() < 8_000.0, "step {i}: {error}");
        }
    }
}
