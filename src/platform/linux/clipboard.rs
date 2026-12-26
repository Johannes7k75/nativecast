//! Watches the clipboard through the data-control protocol, which works
//! without a focused window. GNOME does not offer it.

use crate::remote::{Clipboard, Copied, MAX_TEXT};
use anyhow::{Context, Result};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use std::{
    io::{PipeReader, Read, pipe},
    os::fd::{AsFd, BorrowedFd},
    sync::{Mutex, mpsc},
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, EVT_DATA_OFFER_OPCODE, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
};

/// The thread ends when the returned clipboard is dropped.
pub fn open_clipboard() -> Option<Clipboard> {
    let (sender, copied) = unbounded_channel();
    let (ready, started) = mpsc::channel();
    let (stop, watching) = pipe().ok()?;
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            if let Err(e) = watch(&sender, &ready, &stop) {
                eprintln!("Zwischenablage: {e:#}");
            }
        })
        .ok()?;
    started.recv().ok()?;
    let write = Box::new(move |text: String| {
        // Belongs to the closure, so that the watching ends with it.
        let _ = &watching;
        if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            eprintln!("Zwischenablage: {e}");
        }
    });
    Some(Clipboard { copied, write })
}

#[derive(Default)]
struct Selection {
    current: Option<ExtDataControlOfferV1>,
    changed: bool,
    finished: bool,
}

/// The formats of an offer.
type Formats = Mutex<Vec<String>>;

fn watch(copied: &UnboundedSender<Copied>, ready: &mpsc::Sender<()>, stop: &PipeReader) -> Result<()> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Selection>(&connection)?;
    let handle = queue.handle();
    let manager: ExtDataControlManagerV1 =
        globals.bind(&handle, 1..=1, ()).context("Dieser Desktop erlaubt keinen Abgleich")?;
    let seat: WlSeat = globals.bind(&handle, 1..=1, ())?;
    manager.get_data_device(&seat, &handle, ());
    let mut selection = Selection::default();
    let _ = ready.send(());

    // Whatever is there at the start is announced first, even if it is nothing.
    let mut old = true;
    while !selection.finished {
        queue.flush()?;
        if queue.dispatch_pending(&mut selection)? == 0 && !wait(&mut queue, stop)? {
            break;
        }
        queue.dispatch_pending(&mut selection)?;
        if std::mem::take(&mut selection.changed) {
            if let Some(text) = selection.current.as_ref().and_then(|offer| read(offer, &connection)) {
                let _ = copied.send(Copied { text: text.replace("\r\n", "\n"), old });
            }
            old = false;
        }
    }
    Ok(())
}

/// Sleeps until the compositor has something to say. Returns false to stop.
fn wait(queue: &mut EventQueue<Selection>, stop: &PipeReader) -> Result<bool> {
    let Some(guard) = queue.prepare_read() else { return Ok(true) };
    let compositor = guard.connection_fd();
    let ready = wait_for([compositor, stop.as_fd()], None)?;
    if ready[1] {
        return Ok(false);
    }
    if ready[0] {
        guard.read()?;
    }
    Ok(true)
}

fn wait_for<const N: usize>(fds: [BorrowedFd; N], timeout: Option<Timespec>) -> rustix::io::Result<[bool; N]> {
    let mut polled = fds.map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN));
    match poll(&mut polled, timeout.as_ref()) {
        Ok(_) | Err(Errno::INTR) => Ok(polled.map(|p| !p.revents().is_empty())),
        Err(e) => Err(e),
    }
}

/// Fetches the text from the program that has it.
fn read(offer: &ExtDataControlOfferV1, connection: &Connection) -> Option<String> {
    let format = {
        let formats = offer.data::<Formats>()?.lock().unwrap();
        // Set by password managers.
        if formats.iter().any(|f| f == "x-kde-passwordManagerHint") {
            return None;
        }
        let wanted = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
        wanted.into_iter().find(|w| formats.iter().any(|f| f == w))?
    };
    let (mut reader, writer) = pipe().ok()?;
    offer.receive(format.into(), writer.as_fd());
    connection.flush().ok()?;
    drop(writer);
    let mut text = Vec::new();
    let mut part = vec![0; 1 << 16];
    // A program that hangs must not stop everything.
    while wait_for([reader.as_fd()], Some(Timespec { tv_sec: 1, tv_nsec: 0 })).ok()?[0] {
        let n = reader.read(&mut part).ok()?;
        if n == 0 {
            return String::from_utf8(text).ok();
        }
        text.extend_from_slice(&part[..n]);
        if text.len() > MAX_TEXT {
            return None;
        }
    }
    None
}

impl Dispatch<ExtDataControlDeviceV1, ()> for Selection {
    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.current, id) {
                    old.destroy();
                }
                state.changed = true;
            }
            // What was marked with the mouse is not wanted.
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            ext_data_control_device_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(Selection, ExtDataControlDeviceV1, [
        EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, Formats::default()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, Formats> for Selection {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        formats: &Formats,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            formats.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Selection {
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

delegate_noop!(Selection: ignore WlSeat);
delegate_noop!(Selection: ExtDataControlManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc::error::TryRecvError;

    fn copy(args: &[&str], text: &str) {
        let mut child = Command::new("wl-copy").args(args).stdin(Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), text.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());
    }

    fn next(clipboard: &mut Clipboard) -> Option<(String, bool)> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1500) {
            match clipboard.copied.try_recv() {
                Ok(c) => return Some((c.text, c.old)),
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(10)),
                Err(TryRecvError::Disconnected) => panic!("not watching any more"),
            }
        }
        None
    }

    /// Run by ci/remote-linux.sh.
    #[test]
    #[ignore = "needs an invisible desktop"]
    fn the_clipboard_is_watched_and_written() {
        copy(&[], "before");
        let mut clipboard = open_clipboard().unwrap();
        assert_eq!(next(&mut clipboard), Some(("before".into(), true)));
        copy(&[], "Zeile 1\r\nZeile 2 äöü");
        assert_eq!(next(&mut clipboard), Some(("Zeile 1\nZeile 2 äöü".into(), false)));
        copy(&["--type", "image/png"], "not a text");
        copy(&["--sensitive"], "password");
        copy(&[], &"x".repeat(MAX_TEXT + 1));
        assert_eq!(next(&mut clipboard), None);
        copy(&[], &"y".repeat(MAX_TEXT));
        assert_eq!(next(&mut clipboard).unwrap().0.len(), MAX_TEXT);

        (clipboard.write)("from the other side".into());
        assert_eq!(next(&mut clipboard), Some(("from the other side".into(), false)));
        let pasted = Command::new("wl-paste").arg("--no-newline").output().unwrap();
        assert_eq!(pasted.stdout, b"from the other side");

        // Without the clipboard nobody watches any more.
        let Clipboard { mut copied, write } = clipboard;
        drop(write);
        std::thread::sleep(Duration::from_millis(300));
        assert!(matches!(copied.try_recv(), Err(TryRecvError::Disconnected)));
    }
}
