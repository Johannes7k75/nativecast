//! Audio capture through WASAPI process loopback (Windows 10 2004+).
//!
//! Unlike plain loopback this can leave out one process tree, which keeps
//! Discord voices out of the stream, or record a single application.

use super::init_thread;
use crate::platform::{AudioSource, CHAT_APPS};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::CloseHandle,
        Media::Audio::{Endpoints::IAudioEndpointVolume, *},
        System::{
            Com::{BLOB, CLSCTX_ALL, CoCreateInstance, StructuredStorage::*},
            Diagnostics::ToolHelp::*,
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::VT_BLOB,
        },
    },
    core::{Interface, Ref, implement},
};

const RATE: u32 = 48_000;

struct Process {
    parent: u32,
    name: String,
}

fn processes() -> HashMap<u32, Process> {
    let mut map = HashMap::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return map };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut e).is_ok();
        while more {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]);
            let name = name.strip_suffix(".exe").unwrap_or(&name).to_owned();
            map.insert(e.th32ProcessID, Process { parent: e.th32ParentProcessID, name });
            more = Process32NextW(snapshot, &mut e).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    map
}

/// Walks up to the topmost process with the same executable name.
fn tree_root(map: &HashMap<u32, Process>, mut pid: u32) -> u32 {
    for _ in 0..16 {
        let Some(p) = map.get(&pid) else { break };
        match map.get(&p.parent) {
            Some(parent) if parent.name.eq_ignore_ascii_case(&p.name) && p.parent != pid => pid = p.parent,
            _ => break,
        }
    }
    pid
}

/// Root process of the running Discord client, if any. Windows can only leave
/// out one process tree, so with several clients it is always the same one.
fn chat_app() -> Option<u32> {
    let map = processes();
    let chat = map.iter().filter(|(_, p)| CHAT_APPS.contains(&p.name.to_lowercase().as_str()));
    chat.map(|(&pid, _)| tree_root(&map, pid)).min()
}

/// Applications that currently own an audio session.
pub fn list_audio_apps() -> Vec<AudioSource> {
    let mut pids = Vec::new();
    let result = (|| unsafe {
        init_thread()?;
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let sessions = manager.GetSessionEnumerator()?;
        for i in 0..sessions.GetCount()? {
            let session: IAudioSessionControl2 = sessions.GetSession(i)?.cast()?;
            pids.push(session.GetProcessId().unwrap_or(0));
        }
        anyhow::Ok(())
    })();
    if let Err(e) = result {
        eprintln!("Audio-Apps: {e:#}");
    }
    let map = processes();
    let mut apps: Vec<(u32, String)> = pids
        .into_iter()
        .filter(|&p| p != 0 && p != std::process::id())
        .map(|p| tree_root(&map, p))
        .filter_map(|p| Some((p, map.get(&p)?.name.clone())))
        .filter(|(_, name)| !CHAT_APPS.contains(&name.to_lowercase().as_str()))
        .collect();
    apps.sort_by_key(|(pid, name)| (name.to_lowercase(), *pid));
    apps.dedup();
    apps.into_iter().map(|(pid, name)| AudioSource::App { pid, name }).collect()
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

fn activate(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    };
    let blob = BLOB { cbSize: size_of_val(&params) as u32, pBlobData: &mut params as *mut _ as *mut u8 };
    // The blob points at the stack, so this must never be cleared or dropped.
    let variant = std::mem::ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                Anonymous: PROPVARIANT_0_0_0 { blob },
                ..Default::default()
            }),
        },
    });
    let (tx, rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    unsafe {
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        rx.recv_timeout(Duration::from_secs(5)).context("Audioaufnahme antwortet nicht")?;
        let (mut hr, mut client) = (Default::default(), None);
        op.GetActivateResult(&mut hr, &mut client)?;
        hr.ok().context("Audioaufnahme abgelehnt (Windows 10 2004 oder neuer nötig)")?;
        Ok(client.context("Audioaufnahme leer")?.cast()?)
    }
}

/// Sound that would come out this far above full scale was never turned down.
const IMPOSSIBLE_PEAK: f32 = 3.0;

/// Largest amplification, reached when Windows is turned down to -60 dB.
const MAX_GAIN: f32 = 1000.0;

/// Takes the Windows master volume back out of the captured sound. Otherwise
/// viewers would hear less whenever the host turns down their own speakers.
/// Not documented, and possibly up to the driver, so `Gain` checks the result.
struct MasterVolume {
    endpoint: Option<IAudioEndpointVolume>,
    gain: Gain,
}

impl MasterVolume {
    fn new() -> Self {
        let mut volume = Self { endpoint: None, gain: Gain::default() };
        volume.refresh();
        volume
    }

    /// Follows a change of the default output device.
    fn refresh(&mut self) {
        self.endpoint = (|| unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
            let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
            Some(volume)
        })();
    }

    fn undo<'a>(&'a mut self, samples: &[f32]) -> &'a [f32] {
        let level = self.endpoint.as_ref().and_then(|e| unsafe { e.GetMasterVolumeLevel() }.ok());
        self.gain.apply(level.map_or(1.0, |db| 10f32.powf(-db / 20.0).clamp(0.0, MAX_GAIN)), samples)
    }
}

#[derive(Default)]
struct Gain {
    recent: VecDeque<f32>,
    current: Option<f32>,
    /// This device is captured at full volume already.
    unneeded: bool,
    out: Vec<f32>,
}

impl Gain {
    /// Amplifies one packet (10 ms). A higher gain is used only once it has been
    /// wanted for a few packets, because the sound follows the volume with a
    /// delay and would be far too loud until then.
    fn apply(&mut self, wanted: f32, samples: &[f32]) -> &[f32] {
        self.recent.push_back(wanted);
        if self.recent.len() > 8 {
            self.recent.pop_front();
        }
        let steady = self.recent.len() == 8 && self.recent.iter().all(|&g| g == wanted);
        let peak = samples.iter().fold(0f32, |peak, s| peak.max(s.abs()));
        self.unneeded |= steady && peak * wanted > IMPOSSIBLE_PEAK;
        let target = if self.unneeded { 1.0 } else { self.recent.iter().copied().fold(wanted, f32::min) };
        let start = self.current.replace(target).unwrap_or(target);
        let step = (target - start) / samples.len().max(1) as f32;
        self.out.clear();
        self.out.extend(samples.iter().enumerate().map(|(i, s)| (s * (start + step * i as f32)).clamp(-1.0, 1.0)));
        &self.out
    }
}

/// Captures 48 kHz stereo until stopped. Blocks the calling thread.
pub fn run_audio(source: &AudioSource, stop: &AtomicBool, sink: &mut dyn FnMut(&[f32], u64)) -> Result<()> {
    init_thread()?;
    while !stop.load(Relaxed) {
        let excluded = chat_app();
        let (pid, mode) = match source {
            AudioSource::Off => return Ok(()),
            AudioSource::App { pid, name } => {
                let alive = processes().get(pid).is_some_and(|p| p.name.eq_ignore_ascii_case(name));
                ensure!(alive, "{name} läuft nicht mehr");
                (*pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)
            }
            AudioSource::System => {
                (excluded.unwrap_or(std::process::id()), PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)
            }
        };
        capture(pid, mode, stop, sink, || match source {
            // Discord was started, restarted or closed.
            AudioSource::System => chat_app() != excluded,
            _ => !processes().contains_key(&pid),
        })?;
    }
    Ok(())
}

fn capture(
    pid: u32,
    mode: PROCESS_LOOPBACK_MODE,
    stop: &AtomicBool,
    sink: &mut dyn FnMut(&[f32], u64),
    outdated: impl Fn() -> bool,
) -> Result<()> {
    let client = activate(pid, mode)?;
    let format = WAVEFORMATEX {
        wFormatTag: 3, // IEEE float
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000,
                0,
                &format,
                None,
            )
            .context("Audioformat abgelehnt")?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let result = (|| {
            let mut volume = MasterVolume::new();
            let mut silence = Vec::new();
            let mut last_check = Instant::now();
            while !stop.load(Relaxed) {
                WaitForSingleObject(event, 100);
                while capture.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0u64);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                    let len = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                        silence.resize(len, 0.0);
                        sink(&silence, qpc / 10);
                    } else {
                        sink(volume.undo(std::slice::from_raw_parts(data as *const f32, len)), qpc / 10);
                    }
                    capture.ReleaseBuffer(frames)?;
                }
                if last_check.elapsed() > Duration::from_secs(5) {
                    last_check = Instant::now();
                    volume.refresh();
                    if outdated() {
                        break;
                    }
                }
            }
            anyhow::Ok(())
        })();
        let _ = client.Stop();
        let _ = CloseHandle(event);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};

    struct Player(Child);

    impl Drop for Player {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Strength of the test tone in two seconds of captured sound.
    fn tone_level(hz: u32, run: impl FnOnce(&AtomicBool, &mut dyn FnMut(&[f32], u64)) -> Result<()>) -> f32 {
        let stop = AtomicBool::new(false);
        let mut left: Vec<f32> = Vec::new();
        run(&stop, &mut |samples, _| {
            left.extend(samples.iter().step_by(2));
            stop.store(left.len() >= RATE as usize * 5 / 2, Relaxed);
        })
        .unwrap();
        // The first half second may contain the start-up of the stream.
        let part = &left[RATE as usize / 2..][..RATE as usize * 2];
        let (mut re, mut im) = (0f64, 0f64);
        for (i, &s) in part.iter().enumerate() {
            let phase = std::f64::consts::TAU * hz as f64 * i as f64 / RATE as f64;
            // A Hann window keeps other sounds out of the result.
            let window = 1.0 - (std::f64::consts::TAU * i as f64 / part.len() as f64).cos();
            re += s as f64 * window * phase.cos();
            im += s as f64 * window * phase.sin();
        }
        (2.0 * re.hypot(im) / part.len() as f64) as f32
    }

    fn play(hz: u32, amplitude: f32) -> (Player, AudioSource) {
        // The generator itself has an amplitude of 1/8.
        let sine = format!("sine=frequency={hz}:sample_rate=48000,aformat=sample_fmts=flt,volume={}", amplitude * 8.0);
        let child = Command::new("ffplay").args(["-nodisp", "-loglevel", "error", "-f", "lavfi", "-i", &sine]).spawn();
        let player = Player(child.unwrap());
        std::thread::sleep(Duration::from_millis(1500));
        let app = AudioSource::App { pid: player.0.id(), name: "ffplay".into() };
        (player, app)
    }

    /// Plays tones too low or too quiet to be noticed.
    #[test]
    #[ignore = "needs ffplay and a sound device"]
    fn one_app_can_be_recorded_or_left_out() {
        let (player, app) = play(25, 0.01);
        let pid = player.0.id();
        assert!(list_audio_apps().iter().any(|a| matches!(a, AudioSource::App { pid: p, .. } if *p == pid)));
        let only = tone_level(25, |stop, sink| run_audio(&app, stop, sink));
        let system = tone_level(25, |stop, sink| run_audio(&AudioSource::System, stop, sink));
        let exclude = PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
        let without = tone_level(25, |stop, sink| capture(pid, exclude, stop, sink, || false));
        drop(player);

        let (_player, app) = play(1000, 0.001);
        let level = tone_level(1000, |stop, sink| run_audio(&app, stop, sink)) / 0.001;
        println!("nur App {only:.5}, System {system:.5}, ohne App {without:.5}, Lautstärke {level:.2}");
        assert!(only > 0.0005 && system > only * 0.7 && without < only * 0.1);
        assert!((0.7..1.4).contains(&level), "the master volume must not change the stream");
    }

    #[test]
    fn volume_changes_never_make_the_stream_louder() {
        let mut gain = Gain::default();
        // Turned down to a tenth. The captured sound follows three packets later.
        for packet in 0..40 {
            let wanted = if packet < 10 { 1.0 } else { 10.0 };
            let captured = if packet < 13 { 0.5 } else { 0.05 };
            let out = gain.apply(wanted, &[captured; 960]);
            assert!(out.iter().all(|&s| s <= 0.5001), "packet {packet}");
            if packet > 20 {
                assert!((out[959] - 0.5).abs() < 0.001);
            }
        }
        // Turned up again: the lower gain counts at once.
        assert!((gain.apply(1.0, &[0.05; 960])[959] - 0.05).abs() < 0.001);
        assert!((gain.apply(1.0, &[0.5; 960])[0] - 0.5).abs() < 0.001);
    }

    #[test]
    fn sound_that_was_not_turned_down_is_left_alone() {
        let mut gain = Gain::default();
        for _ in 0..20 {
            gain.apply(10.0, &[0.5; 960]);
        }
        assert_eq!(gain.apply(10.0, &[0.5; 960]), [0.5; 960]);
    }
}
