//! Linux backend: desktop portal, PipeWire and GStreamer.

mod audio;
mod capture;
mod clipboard;
mod control;
mod decode;
mod desktop_entry;
mod instance;
mod names;

pub use audio::{list_audio_sources, run_audio};
pub use capture::{Capture, list_sources, open_source, run_video};
pub use clipboard::open_clipboard;
pub use control::{Target, open_device};
pub use decode::Decoder;
pub use desktop_entry::{Installed, install, installed, renew_registration, uninstall};
pub use instance::{Listener, connect, listen, window_raiser};

use ashpd::{
    WindowIdentifier,
    desktop::inhibit::{InhibitFlags, InhibitOptions, InhibitProxy},
};
use gstreamer::{self as gst, prelude::*};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use std::{
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::oneshot;

/// Sets a property if this element version has it and accepts the value.
fn set_property(element: &gst::Element, name: &str, value: &str) {
    if let Some(spec) = element.find_property(name)
        && let Ok(value) = gst::glib::Value::deserialize(value, spec.value_type())
    {
        element.set_property_from_value(name, &value);
    }
}

/// First error waiting on the pipeline's bus.
fn pipeline_error(pipeline: &gst::Pipeline) -> Option<String> {
    let message = pipeline.bus()?.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])?;
    Some(match message.view() {
        gst::MessageView::Error(e) => e.error().to_string(),
        _ => "Quelle wurde beendet".into(),
    })
}

fn has_elements(names: &[&str]) -> bool {
    names.iter().all(|n| gst::ElementFactory::find(n).is_some())
}

/// Never dropped, because the window system may be gone first at exit.
static PARENT: OnceLock<Option<WindowIdentifier>> = OnceLock::new();

/// Makes the picker open in front of our window instead of somewhere behind it.
pub fn set_parent_window(rt: &tokio::runtime::Handle, window: &(impl HasWindowHandle + HasDisplayHandle)) {
    let (Ok(handle), Ok(display)) = (window.window_handle(), window.display_handle()) else { return };
    let (handle, display) = (handle.as_raw(), display.as_raw());
    let id = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), WindowIdentifier::from_raw_handle(&handle, Some(&display))).await
    });
    let _ = PARENT.set(id.ok().flatten());
}

fn parent_window() -> Option<&'static WindowIdentifier> {
    PARENT.get()?.as_ref()
}

/// Keeps the display awake through the desktop portal. The runtime has to stay
/// alive: it drives the D-Bus connection that all portal calls of this process share.
pub fn keep_awake(rt: &tokio::runtime::Handle, on: bool) {
    static ACTIVE: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);
    let mut active = ACTIVE.lock().unwrap();
    // Dropping the sender ends the previous inhibition.
    *active = None;
    if on {
        let (tx, rx) = oneshot::channel::<()>();
        *active = Some(tx);
        rt.spawn(async move {
            let options = InhibitOptions::default().set_reason("Stream läuft");
            let request = InhibitProxy::new().await?.inhibit(None, InhibitFlags::IDLE, options).await?;
            let _ = rx.await;
            request.close().await
        });
    }
}

/// Shows a message on the desktop. Without a service for that nothing happens.
pub fn notify(rt: &tokio::runtime::Handle, title: String, text: &'static str) {
    use ashpd::zbus::{Connection, Variant};
    use std::collections::HashMap;
    rt.spawn(async move {
        let service = "org.freedesktop.Notifications";
        let hints: HashMap<&str, Variant<'_>> = HashMap::new();
        let message = ("nativecast", 0u32, "", title.as_str(), text, Vec::<&str>::new(), hints, -1i32);
        let bus = Connection::session().await?;
        bus.call_method(Some(service), "/org/freedesktop/Notifications", Some(service), "Notify", &message).await
    });
}

/// Wayland places windows itself, so any position is acceptable.
pub fn is_on_screen(_x: i32, _y: i32) -> bool {
    true
}
