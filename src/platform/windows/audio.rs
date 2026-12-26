//! Audio capture through WASAPI process loopback (Windows 10 2004+).
//!
//! Unlike plain loopback this can leave out one process tree, which keeps
//! Discord voices out of the stream, or record a single application.

use super::init_thread;
use crate::platform::{AudioSource, CHAT_APPS};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::CloseHandle,
        Media::Audio::*,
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

/// Root process of the running Discord client, if any.
fn chat_app() -> Option<u32> {
    let map = processes();
    let pid = *map.iter().find(|(_, p)| CHAT_APPS.contains(&p.name.to_lowercase().as_str()))?.0;
    Some(tree_root(&map, pid))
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
                        sink(std::slice::from_raw_parts(data as *const f32, len), qpc / 10);
                    }
                    capture.ReleaseBuffer(frames)?;
                }
                if last_check.elapsed() > Duration::from_secs(5) {
                    last_check = Instant::now();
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
