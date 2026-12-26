//! Finds out whether Windows records sound before or after the master volume.
//!
//! That is up to the driver and not documented. A volume control in the hardware
//! does not settle it either: devices that report one exist with both results.
//! So a tone too high and too quiet to be heard is played and recorded, once for
//! each output device.

use super::{
    audio::{Output, RATE, capture_with},
    init_thread,
};
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    f32::consts::TAU,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{Media::Audio::*, System::Com::CLSCTX_ALL},
    core::GUID,
};

const HZ: f32 = 15_000.0;
const LEVEL: f32 = 0.0002;
const TONE: Duration = Duration::from_millis(1500);
/// Samples per channel that are left out at the start and then measured.
const SKIP: usize = RATE as usize * 3 / 20;
const PART: usize = RATE as usize / 10;
/// Windows spreads stereo over all speakers of a surround device, which makes the
/// recording louder by a factor that depends on their number.
const SURROUND: f32 = 2.0;
/// Tolerated error of the measured level, 1.5 dB.
const TOLERANCE: f32 = 1.19;
const RETRY: Duration = Duration::from_secs(10);
/// Close to full volume both results sound nearly the same. Turned down almost
/// completely, the tone could not be told from other sounds.
const MEASURABLE: std::ops::Range<f32> = 0.001..0.6;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Recorded {
    BeforeVolume,
    AfterVolume,
}

#[derive(Default)]
struct Probe {
    result: Option<Recorded>,
    running: bool,
    tries: u32,
    last: Option<Instant>,
}

static PROBES: LazyLock<Mutex<HashMap<String, Probe>>> = LazyLock::new(Default::default);

/// What is known about this device. Starts a measurement if that is nothing yet.
pub fn recorded(device: &str, volume: f32) -> Option<Recorded> {
    let mut probes = PROBES.lock().unwrap();
    if !probes.contains_key(device) {
        probes.insert(device.to_owned(), Probe::default());
    }
    let probe = probes.get_mut(device)?;
    let due = probe.last.is_none_or(|t| t.elapsed() > RETRY * probe.tries);
    if probe.result.is_none() && !probe.running && due && MEASURABLE.contains(&volume) {
        let device = device.to_owned();
        let work = move || {
            let result = measure(&device).unwrap_or_else(|e| {
                eprintln!("Lautstärke-Messung: {e:#}");
                None
            });
            if let Some(probe) = PROBES.lock().unwrap().get_mut(&device) {
                *probe = Probe { result, running: false, tries: probe.tries + 1, last: Some(Instant::now()) };
            }
        };
        probe.running = std::thread::Builder::new().name("volume-probe".into()).spawn(work).is_ok();
    }
    probe.result
}

fn measure(device: &str) -> Result<Option<Recorded>> {
    init_thread()?;
    let output = Output::current()?;
    let volume = output.volume();
    if output.id != device || output.is_muted() {
        return Ok(None);
    }
    let started = Instant::now();
    let tone = play(&output)?;
    let stop = AtomicBool::new(false);
    let mut left: Vec<f32> = Vec::new();
    let mut sink = |samples: &[f32], _| {
        left.extend(samples.iter().step_by(2));
        stop.store(left.len() >= SKIP + 2 * PART, Relaxed);
    };
    let include = PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE;
    let result = capture_with(None, std::process::id(), include, &stop, &mut sink, || true);
    // Cutting the tone off could be heard as a click.
    std::thread::sleep(TONE.saturating_sub(started.elapsed()));
    unsafe { tone.Stop()? };
    result?;
    ensure!(left.len() >= SKIP + 2 * PART, "zu wenig aufgenommen");
    let parts = [&left[SKIP..][..PART], &left[SKIP + PART..][..PART]].map(|p| tone_level(p) / LEVEL);
    // Somebody may have moved the volume control in the meantime.
    Ok(volume.filter(|_| output.volume() == volume).and_then(|v| judge(parts, v, output.is_surround())))
}

/// Compares the recorded level with the played one. Unclear if both results are
/// possible, or if other sounds or the end of the tone got in the way.
fn judge(parts: [f32; 2], volume: f32, surround: bool) -> Option<Recorded> {
    let most = if surround { SURROUND } else { 1.0 };
    let fits = |full: f32| parts.iter().all(|&p| p > full / TOLERANCE && p < full * most * TOLERANCE);
    let steady = parts[0] < parts[1] * TOLERANCE && parts[1] < parts[0] * TOLERANCE;
    match (fits(1.0), fits(volume)) {
        (true, false) if steady => Some(Recorded::BeforeVolume),
        (false, true) if steady => Some(Recorded::AfterVolume),
        _ => None,
    }
}

fn tone_level(part: &[f32]) -> f32 {
    let (mut re, mut im) = (0f32, 0f32);
    for (i, s) in part.iter().enumerate() {
        // A Hann window keeps other sounds out of the result.
        let window = 1.0 - (TAU * i as f32 / part.len() as f32).cos();
        let (sin, cos) = phase(i).sin_cos();
        re += s * window * cos;
        im += s * window * sin;
    }
    2.0 * re.hypot(im) / part.len() as f32
}

fn phase(sample: usize) -> f32 {
    (sample as f64 * HZ as f64 / RATE as f64).fract() as f32 * TAU
}

/// Plays the tone in a session of its own, whose volume nobody has changed.
fn play(output: &Output) -> Result<IAudioClient> {
    unsafe {
        let client: IAudioClient = output.device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | AUDCLNT_STREAMFLAGS_NOPERSIST
                | AUDCLNT_SESSIONFLAGS_DISPLAY_HIDE,
            TONE.as_nanos() as i64 / 100,
            0,
            &super::audio::FORMAT,
            Some(&GUID::from_u128(0x6d1f0c0e_52a7_4b0a_9a53_0c5f3f1b7e21)),
        )?;
        let session: ISimpleAudioVolume = client.GetService()?;
        session.SetMasterVolume(1.0, std::ptr::null())?;
        session.SetMute(false, std::ptr::null())?;

        let frames = client.GetBufferSize()?.min((TONE.as_secs_f32() * RATE as f32) as u32);
        let render: IAudioRenderClient = client.GetService()?;
        let data = std::slice::from_raw_parts_mut(render.GetBuffer(frames)? as *mut f32, frames as usize * 2);
        for (i, frame) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            // Fades in and out within 10 ms.
            let edge = i.min(frames as usize - 1 - i) as f32 / (RATE / 100) as f32;
            frame.fill(phase(i).sin() * LEVEL * edge.min(1.0));
        }
        render.ReleaseBuffer(frames, 0)?;
        client.Start()?;
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recorded_tone_shows_where_the_volume_is_applied() {
        use Recorded::*;
        let tone = |level: f32| -> Vec<f32> { (0..PART).map(|i| phase(i + 7).sin() * level).collect() };
        let level = |played: f32| tone_level(&tone(played * LEVEL)) / LEVEL;
        assert!((level(1.0) - 1.0).abs() < 0.01 && (level(0.115) - 0.115).abs() < 0.001);

        let judge = |a, b, volume| judge([level(a), level(b)], volume, false);
        assert_eq!(judge(1.0, 1.0, 0.115), Some(BeforeVolume));
        assert_eq!(judge(0.115, 0.115, 0.115), Some(AfterVolume));
        // Turned down by half, which is close to the limit.
        assert_eq!(judge(1.0, 1.0, 0.5), Some(BeforeVolume));
        assert_eq!(judge(0.5, 0.5, 0.5), Some(AfterVolume));
        // The tone ended too early, nothing was recorded, or something else was.
        assert_eq!(judge(1.0, 0.5, 0.5), None);
        assert_eq!(judge(0.0, 0.0, 0.115), None);
        assert_eq!(judge(0.4, 0.4, 0.115), None);
    }

    #[test]
    fn surround_devices_record_stereo_louder() {
        use Recorded::*;
        let judge = |level, volume| judge([level; 2], volume, true);
        // Measured with a headset of eight channels.
        assert_eq!(judge(0.212, 0.115), Some(AfterVolume));
        assert_eq!(judge(1.84, 0.115), Some(BeforeVolume));
        // Could be either.
        assert_eq!(judge(0.92, 0.5), None);
    }
}
