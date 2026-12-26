//! Finds an open window through a socket, and brings it to the front.

use crate::platform::Raiser;
use anyhow::{Context, Result, ensure};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::{
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener as StdListener, UnixStream as StdStream},
    },
};
use tokio::net::{UnixListener, UnixStream};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_surface::WlSurface},
};
use wayland_protocols::xdg::activation::v1::client::{
    xdg_activation_token_v1::{self, XdgActivationTokenV1},
    xdg_activation_v1::XdgActivationV1,
};

pub struct Listener(UnixListener);

fn user() -> u32 {
    unsafe { libc::geteuid() }
}

/// An abstract address vanishes with its process, even after a crash.
fn address(name: &str) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("{name}-{}", user()))
}

/// Abstract addresses have no file permissions.
fn own(stream: UnixStream) -> io::Result<UnixStream> {
    if stream.peer_cred()?.uid() == user() { Ok(stream) } else { Err(io::ErrorKind::PermissionDenied.into()) }
}

pub fn listen(name: &str) -> io::Result<Listener> {
    let listener = StdListener::bind_addr(&address(name)?)?;
    listener.set_nonblocking(true)?;
    UnixListener::from_std(listener).map(Listener)
}

impl Listener {
    pub async fn accept(&mut self) -> io::Result<UnixStream> {
        own(self.0.accept().await?.0)
    }
}

pub async fn connect(name: &str) -> io::Result<UnixStream> {
    let stream = StdStream::connect_addr(&address(name)?)?;
    stream.set_nonblocking(true)?;
    own(UnixStream::from_std(stream)?)
}

/// Wayland only, where winit cannot do it. The result must not be called once
/// the window is gone.
pub fn window_raiser(window: &(impl HasWindowHandle + HasDisplayHandle)) -> Option<Raiser> {
    let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else { return None };
    let RawWindowHandle::Wayland(surface) = window.window_handle().ok()?.as_raw() else { return None };
    let (display, surface) = (display.display.as_ptr() as usize, surface.surface.as_ptr() as usize);
    Some(Box::new(move |token| {
        if let Err(e) = unsafe { activate(display, surface, token) } {
            eprintln!("Fenster nach vorne holen: {e:#}");
        }
    }))
}

/// # Safety
/// Both have to be valid pointers to a `wl_display` and one of its `wl_surface`s.
unsafe fn activate(display: usize, surface: usize, token: Option<&str>) -> Result<()> {
    let connection = Connection::from_backend(unsafe { Backend::from_foreign_display(display as *mut _) });
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface as *mut _) }?;
    let surface = WlSurface::from_id(&connection, id)?;
    let (globals, mut queue) = registry_queue_init::<Activation>(&connection)?;
    let handle = queue.handle();
    let activation: XdgActivationV1 = globals.bind(&handle, 1..=1, ()).context("Dieser Desktop erlaubt es nicht")?;
    let mut state = Activation { token: token.map(str::to_owned) };
    if state.token.is_none() {
        // Without the user's token most desktops only highlight the window in the taskbar.
        let request = activation.get_activation_token(&handle, ());
        request.set_app_id("nativecast".into());
        request.set_surface(&surface);
        request.commit();
        queue.roundtrip(&mut state)?;
        request.destroy();
    }
    ensure!(state.token.is_some(), "Keine Antwort vom Desktop");
    activation.activate(state.token.take().unwrap(), &surface);
    activation.destroy();
    connection.flush()?;
    Ok(())
}

struct Activation {
    token: Option<String>,
}

impl Dispatch<XdgActivationTokenV1, ()> for Activation {
    fn event(
        state: &mut Self,
        _: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            state.token = Some(token);
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Activation {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Activation: XdgActivationV1);
