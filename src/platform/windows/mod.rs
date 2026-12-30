//! Windows backend: Windows.Graphics.Capture, Media Foundation and WASAPI.

mod audio;
mod capture;
mod control;
mod decode;
mod encode;
mod install;
mod instance;
mod volume_probe;

pub use audio::{list_audio_sources, run_audio};
pub use capture::{Capture, list_sources, open_source, run_video};
pub use control::{Target, open_clipboard, open_device};
pub use decode::Decoder;
pub use install::{Installed, install, installed, renew_registration, uninstall};
pub use instance::{Listener, connect, listen, window_raiser};

use anyhow::{Context, Result};
use std::sync::OnceLock;
use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{Direct3D::*, Direct3D11::*},
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx},
            Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState},
        },
    },
    core::Interface,
};

/// Moves free-threaded COM pointers across threads.
struct Agile<T>(T);
unsafe impl<T> Send for Agile<T> {}
unsafe impl<T> Sync for Agile<T> {}

impl<T> Agile<T> {
    fn get(&self) -> &T {
        &self.0
    }
}

/// Prepares the calling thread for COM and starts Media Foundation once.
fn init_thread() -> Result<()> {
    static MF: OnceLock<bool> = OnceLock::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let ok = *MF.get_or_init(|| MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok());
        anyhow::ensure!(ok, "Media Foundation fehlt (Windows N: Media Feature Pack installieren)");
    }
    Ok(())
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut ctx),
        )
        .context("Keine passende Grafikkarte gefunden")?;
        let (device, ctx): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), ctx.unwrap());
        // Media Foundation uses the device from its own worker threads.
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        Ok((device, ctx))
    }
}

fn device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let (mut token, mut manager) = (0, None);
    unsafe {
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.unwrap();
        manager.ResetDevice(device, token)?;
        Ok(manager)
    }
}

fn pack(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

/// Keeps the display awake. Must be called from a thread that stays alive.
pub fn keep_awake(_rt: &tokio::runtime::Handle, on: bool) {
    let flags = if on { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
    unsafe { SetThreadExecutionState(flags) };
}

/// The window already flashes in the taskbar.
pub fn notify(_rt: &tokio::runtime::Handle, _title: String, _text: &'static str) {}

/// Only the picker of the Linux desktops needs to know our window.
pub fn set_parent_window<T>(_rt: &tokio::runtime::Handle, _window: &T) {}

/// Whether a remembered window position is still on a connected monitor.
pub fn is_on_screen(x: i32, y: i32) -> bool {
    use windows::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint},
    };
    // Test a point inside the title bar, not the invisible window border.
    unsafe { !MonitorFromPoint(POINT { x: x + 40, y: y + 20 }, MONITOR_DEFAULTTONULL).is_invalid() }
}
