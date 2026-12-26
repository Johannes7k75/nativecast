//! Linux backend: desktop portal, PipeWire and GStreamer.

mod audio;
mod capture;
mod decode;

pub use audio::{list_audio_apps, run_audio};
pub use capture::{Capture, list_sources, open_source, run_video};
pub use decode::Decoder;

use ashpd::desktop::inhibit::{InhibitFlags, InhibitOptions, InhibitProxy};
use gstreamer::{self as gst, prelude::*};
use std::sync::Mutex;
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

/// Keeps the display awake through the desktop portal.
pub fn keep_awake(on: bool) {
    static ACTIVE: Mutex<Option<oneshot::Sender<()>>> = Mutex::new(None);
    let mut active = ACTIVE.lock().unwrap();
    // Dropping the sender ends the previous inhibition.
    *active = None;
    if on {
        let (tx, rx) = oneshot::channel::<()>();
        *active = Some(tx);
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
            let _: ashpd::Result<()> = rt.block_on(async {
                let options = InhibitOptions::default().set_reason("Stream läuft");
                let request = InhibitProxy::new().await?.inhibit(None, InhibitFlags::IDLE, options).await?;
                let _ = rx.await;
                request.close().await
            });
        });
    }
}

/// Wayland places windows itself, so any position is acceptable.
pub fn is_on_screen(_x: i32, _y: i32) -> bool {
    true
}
