//! Finds an open window through a named pipe, which only its owner can write to.

use crate::platform::Raiser;
use std::io;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

/// Only one pipe of this name can exist, so it serves one caller after the other.
pub struct Listener(NamedPipeServer);

fn path(name: &str) -> String {
    format!(r"\\.\pipe\{name}")
}

pub fn listen(name: &str) -> io::Result<Listener> {
    ServerOptions::new().first_pipe_instance(true).max_instances(1).create(path(name)).map(Listener)
}

impl Listener {
    pub async fn accept(&mut self) -> io::Result<&mut NamedPipeServer> {
        // Fails before the first caller.
        let _ = self.0.disconnect();
        self.0.connect().await?;
        Ok(&mut self.0)
    }
}

pub async fn connect(name: &str) -> io::Result<NamedPipeClient> {
    let pipe = ClientOptions::new().open(path(name))?;
    // The user has just started us, so we may pass the right to the focus on.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    Ok(pipe)
}

/// winit can do it here.
pub fn window_raiser<T>(_window: &T) -> Option<Raiser> {
    None
}
