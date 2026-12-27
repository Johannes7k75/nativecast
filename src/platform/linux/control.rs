//! Mouse and keyboard for remote control.
//!
//! Compositors that offer virtual devices (niri, Sway, Hyprland) get them
//! directly. Everywhere else (KDE, GNOME) the desktop portal is asked, which
//! shows a dialog of its own.

use super::clipboard::open_clipboard;
use crate::remote::{Device, Input, TargetFn};
use anyhow::{Context, Result, anyhow, ensure};
use ashpd::{
    desktop::{
        Session,
        remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
        screencast::{Screencast, SelectSourcesOptions, SourceType, Stream},
    },
    zbus,
};
use rustix::fs::{MemfdFlags, memfd_create};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::Write,
    os::{fd::AsFd, unix::fs::FileExt},
    ptr::null,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_keyboard::{self, KeymapFormat, WlKeyboard},
        wl_output::WlOutput,
        wl_pointer::{Axis, AxisSource, ButtonState},
        wl_registry::WlRegistry,
        wl_seat::{self, Capability, WlSeat},
    },
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xkbcommon_dl::*;

/// What the portal says about the shared picture. Only monitors have a place.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub struct Target {
    pub position: Option<(i32, i32)>,
    pub window: bool,
}

/// Left, right, middle, back and forward.
const BUTTON_CODES: [u32; 5] = [0x110, 0x111, 0x112, 0x113, 0x114];
/// Length of one wheel notch in the unit of touchpads.
const NOTCH: f64 = 15.0;
const UNSUPPORTED: &str = "Dieser Desktop bietet keine Fernsteuerung an";
const WRONG_MONITOR: &str = "Der geteilte Monitor wurde nicht gefunden";

pub async fn open_device(target: TargetFn) -> Result<Device> {
    let shared = target().unwrap_or_default();
    ensure!(!shared.window, "Unter Linux lässt sich nur ein ganzer Monitor steuern, kein einzelnes Fenster");
    let input: Box<dyn FnMut(Input) -> bool + Send> = match VirtualDevices::open(target.clone())? {
        Some(mut devices) => Box::new(move |input| devices.apply(input).is_ok()),
        None => open_portal(target).await?,
    };
    // Whoever has the keyboard focus repeats held keys itself.
    Ok(Device { input, clipboard: open_clipboard(), repeats: false })
}

/// Keys go to whatever has the focus. That may be something else than a window
/// the host has changed to in the meantime.
fn may_press(target: &TargetFn) -> bool {
    target().is_some_and(|t| !t.window)
}

#[derive(Default)]
struct Compositor {
    /// With the position on the desktop.
    outputs: Vec<(WlOutput, (i32, i32))>,
    has_keyboard: bool,
    keymap: Option<String>,
}

impl Compositor {
    fn output(&self, target: &Target) -> Option<&WlOutput> {
        match &self.outputs[..] {
            [(only, _)] => Some(only),
            all => all.iter().find(|(_, position)| Some(*position) == target.position).map(|(o, _)| o),
        }
    }
}

struct VirtualDevices {
    queue: EventQueue<Compositor>,
    compositor: Compositor,
    seat: WlSeat,
    manager: ZwlrVirtualPointerManagerV1,
    /// One for each monitor so far. They stay, because a button may be held on them.
    pointers: Vec<(Target, ZwlrVirtualPointerV1)>,
    target: TargetFn,
    keyboard: ZwpVirtualKeyboardV1,
    layout: Layout,
    start: Instant,
}

impl VirtualDevices {
    /// Returns nothing if the compositor does not offer such devices.
    fn open(target: TargetFn) -> Result<Option<Self>> {
        let Ok(connection) = Connection::connect_to_env() else { return Ok(None) };
        let (globals, mut queue) = registry_queue_init::<Compositor>(&connection)?;
        let handle = queue.handle();
        let (Ok(manager), Ok(keyboards)) = (
            globals.bind::<ZwlrVirtualPointerManagerV1, _, _>(&handle, 2..=2, ()),
            globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&handle, 1..=1, ()),
        ) else {
            return Ok(None);
        };
        let seat: WlSeat = globals.bind(&handle, 1..=5, ())?;
        let positions: ZxdgOutputManagerV1 = globals.bind(&handle, 1..=3, ())?;
        let mut compositor = Compositor::default();
        for global in globals.contents().clone_list().iter().filter(|g| g.interface == "wl_output") {
            let output = globals.registry().bind(global.name, global.version.min(3), &handle, ());
            positions.get_xdg_output(&output, &handle, compositor.outputs.len());
            compositor.outputs.push((output, (0, 0)));
        }
        queue.roundtrip(&mut compositor)?;
        if compositor.has_keyboard {
            seat.get_keyboard(&handle, ());
            queue.roundtrip(&mut compositor)?;
        }
        compositor.output(&target().unwrap_or_default()).context(WRONG_MONITOR)?;

        // The same layout as the real keyboard, so that every key means the same.
        let (layout, keymap) = Layout::new(compositor.keymap.take())?;
        let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());
        let mut file = File::from(memfd_create("keymap", MemfdFlags::CLOEXEC)?);
        file.write_all(keymap.to_bytes_with_nul())?;
        keyboard.keymap(KeymapFormat::XkbV1 as u32, file.as_fd(), keymap.to_bytes_with_nul().len() as u32);
        queue.roundtrip(&mut compositor)?;
        let start = Instant::now();
        Ok(Some(Self { queue, compositor, seat, manager, pointers: vec![], target, keyboard, layout, start }))
    }

    /// Fails if the compositor is gone.
    fn apply(&mut self, input: Input) -> Result<()> {
        let time = self.start.elapsed().as_millis() as u32;
        if let Input::Key(code, down) = input {
            if down && !may_press(&self.target) {
                return Ok(());
            }
            self.keyboard.key(time, code as u32, down as u32);
            // Compositors do not work this out themselves.
            let [depressed, latched, locked, group] = self.layout.update(code, down);
            self.keyboard.modifiers(depressed, latched, locked, group);
        } else if let Some(pointer) = self.pointer(matches!(input, Input::Button(_, false))) {
            match input {
                Input::Move(x, y) => pointer.motion_absolute(time, x as u32, y as u32, 1 << 16, 1 << 16),
                Input::Button(button, down) => {
                    let state = if down { ButtonState::Pressed } else { ButtonState::Released };
                    pointer.button(time, BUTTON_CODES[button as usize], state);
                }
                Input::Wheel(x, y) => {
                    // Down is positive here.
                    let (x, y) = (x as i32, -(y as i32));
                    let notches = x % 120 == 0 && y % 120 == 0;
                    pointer.axis_source(if notches { AxisSource::Wheel } else { AxisSource::Continuous });
                    for (axis, delta) in [(Axis::HorizontalScroll, x), (Axis::VerticalScroll, y)] {
                        let value = delta as f64 / 120.0 * NOTCH;
                        match delta {
                            0 => {}
                            _ if notches => pointer.axis_discrete(time, axis, value, delta / 120),
                            _ => pointer.axis(time, axis, value),
                        }
                    }
                }
                Input::Key(..) | Input::Picture(_) => {}
            }
            pointer.frame();
        }
        self.queue.flush()?;
        // Nothing to wait for, but it must not pile up.
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        self.queue.dispatch_pending(&mut self.compositor)?;
        Ok(())
    }

    /// Follows the viewer to another picture and the host to another monitor.
    /// Releasing is always possible, or a button could get stuck.
    fn pointer(&mut self, releasing: bool) -> Option<&ZwlrVirtualPointerV1> {
        let target = (self.target)().filter(|t| !t.window);
        let known = self.pointers.iter().position(|(t, _)| Some(*t) == target);
        if known.is_none()
            && let Some(target) = target
            && let Some(output) = self.compositor.output(&target)
        {
            let (seat, handle) = (Some(&self.seat), self.queue.handle());
            let pointer = self.manager.create_virtual_pointer_with_output(seat, Some(output), &handle, ());
            self.pointers.push((target, pointer));
            return self.pointers.last().map(|(_, p)| p);
        }
        known.or(self.pointers.len().checked_sub(1).filter(|_| releasing)).map(|i| &self.pointers[i].1)
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Compositor {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for Compositor {
    fn event(state: &mut Self, _: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = event {
            state.has_keyboard = c.contains(Capability::Keyboard);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Compositor {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format: WEnum::Value(KeymapFormat::XkbV1), fd, size } = event {
            let mut text = vec![0; size as usize];
            if File::from(fd).read_exact_at(&mut text, 0).is_ok() {
                text.retain(|b| *b != 0);
                state.keymap = String::from_utf8(text).ok();
            }
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for Compositor {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalPosition { x, y } = event
            && let Some((_, position)) = state.outputs.get_mut(*index)
        {
            *position = (x, y);
        }
    }
}

delegate_noop!(Compositor: ignore WlOutput);
delegate_noop!(Compositor: ZxdgOutputManagerV1);
delegate_noop!(Compositor: ZwlrVirtualPointerManagerV1);
delegate_noop!(Compositor: ZwlrVirtualPointerV1);
delegate_noop!(Compositor: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Compositor: ZwpVirtualKeyboardV1);

/// Knows which keys are modifiers.
struct Layout {
    xkb: &'static XkbCommon,
    context: *mut xkb_context,
    keymap: *mut xkb_keymap,
    state: *mut xkb_state,
}

// Nothing else has the pointers.
unsafe impl Send for Layout {}

impl Layout {
    /// Uses the default layout of the system if there is no real keyboard.
    /// Also returns the layout as text.
    fn new(text: Option<String>) -> Result<(Self, CString)> {
        let xkb = xkbcommon_option().context("libxkbcommon fehlt")?;
        let text = text.map(CString::new).transpose()?;
        let format = xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1;
        let flags = xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS;
        unsafe {
            let context = (xkb.xkb_context_new)(xkb_context_flags::XKB_CONTEXT_NO_FLAGS);
            ensure!(!context.is_null(), "Tastaturlayout nicht verfügbar");
            let keymap = match &text {
                Some(text) => (xkb.xkb_keymap_new_from_string)(context, text.as_ptr(), format, flags),
                None => (xkb.xkb_keymap_new_from_names)(context, null(), flags),
            };
            let state = if keymap.is_null() { std::ptr::null_mut() } else { (xkb.xkb_state_new)(keymap) };
            let layout = Self { xkb, context, keymap, state };
            ensure!(!state.is_null(), "Tastaturlayout nicht lesbar");
            let text = match text {
                Some(text) => text,
                None => {
                    let text = (xkb.xkb_keymap_get_as_string)(keymap, format).cast_mut();
                    ensure!(!text.is_null(), "Tastaturlayout nicht lesbar");
                    let copy = CStr::from_ptr(text).to_owned();
                    libc::free(text.cast());
                    copy
                }
            };
            Ok((layout, text))
        }
    }

    /// Pressed, latched and locked modifiers, and the active group.
    fn update(&mut self, code: u16, down: bool) -> [u32; 4] {
        use xkb_state_component as Part;
        let direction = if down { xkb_key_direction::XKB_KEY_DOWN } else { xkb_key_direction::XKB_KEY_UP };
        unsafe {
            (self.xkb.xkb_state_update_key)(self.state, code as u32 + 8, direction);
            let mods = |part| (self.xkb.xkb_state_serialize_mods)(self.state, part);
            [
                mods(Part::XKB_STATE_MODS_DEPRESSED),
                mods(Part::XKB_STATE_MODS_LATCHED),
                mods(Part::XKB_STATE_MODS_LOCKED),
                (self.xkb.xkb_state_serialize_layout)(self.state, Part::XKB_STATE_LAYOUT_EFFECTIVE),
            ]
        }
    }
}

impl Drop for Layout {
    fn drop(&mut self) {
        unsafe {
            if !self.state.is_null() {
                (self.xkb.xkb_state_unref)(self.state);
            }
            if !self.keymap.is_null() {
                (self.xkb.xkb_keymap_unref)(self.keymap);
            }
            (self.xkb.xkb_context_unref)(self.context);
        }
    }
}

/// Leaving the bus ends everything that belongs to the connection, also a
/// dialog that is still open.
struct Leave(zbus::Connection, tokio::runtime::Handle);

impl Drop for Leave {
    fn drop(&mut self) {
        let connection = self.0.clone();
        self.1.spawn(async move { tokio::time::timeout(Duration::from_secs(1), connection.close()).await });
    }
}

async fn open_portal(target: TargetFn) -> Result<Box<dyn FnMut(Input) -> bool + Send>> {
    let connection = zbus::Connection::session().await.context("D-Bus nicht erreichbar")?;
    let leave = Leave(connection.clone(), tokio::runtime::Handle::current());
    let portal = RemoteDesktop::with_connection(connection.clone()).await.context(UNSUPPORTED)?;
    let session = portal.create_session(Default::default()).await.context(UNSUPPORTED)?;
    let devices = SelectDevicesOptions::default().set_devices(DeviceType::KEYBOARD | DeviceType::POINTER);
    portal.select_devices(&session, devices).await.context(UNSUPPORTED)?;
    // Positions are only valid inside a stream of the same session. Nobody
    // reads that stream, so it costs nothing.
    let sources = SelectSourcesOptions::default().set_sources(SourceType::MONITOR).set_multiple(true);
    Screencast::with_connection(connection).await?.select_sources(&session, sources).await?;
    let selected = portal
        .start(&session, super::parent_window(), Default::default())
        .await?
        .response()
        .map_err(|_| anyhow!("Im Systemdialog abgelehnt"))?;
    let streams = selected.streams().to_vec();
    find_stream(&streams, &target).context(WRONG_MONITOR)?;

    let (sender, inputs) = unbounded_channel();
    tokio::spawn(async move {
        let _leave = leave;
        if let Err(e) = forward(&portal, &session, &streams, target, inputs).await {
            eprintln!("Fernsteuerung: {e:#}");
        }
    });
    Ok(Box::new(move |input| sender.send(input).is_ok()))
}

/// The monitor that is controlled at the moment, and its size.
fn find_stream(streams: &[Stream], target: &TargetFn) -> Option<(u32, (i32, i32))> {
    let target = target().filter(|t| !t.window)?;
    let stream = match streams {
        [only] if only.position().is_none() || target.position.is_none() => only,
        all => all.iter().find(|s| s.position() == target.position)?,
    };
    Some((stream.pipe_wire_node_id(), stream.size()?))
}

/// Ends with the sender, or when the desktop has ended the session.
async fn forward(
    portal: &RemoteDesktop,
    session: &Session<RemoteDesktop>,
    streams: &[Stream],
    target: TargetFn,
    mut inputs: UnboundedReceiver<Input>,
) -> Result<()> {
    let mut next = None;
    loop {
        let input = match next.take() {
            Some(input) => input,
            None => match inputs.recv().await {
                Some(input) => input,
                None => return Ok(()),
            },
        };
        if matches!(input, Input::Move(..)) {
            next = inputs.try_recv().ok();
            if matches!(next, Some(Input::Move(..))) {
                continue;
            }
        }
        let state = |down| if down { KeyState::Pressed } else { KeyState::Released };
        match input {
            Input::Move(x, y) => {
                let Some((stream, size)) = find_stream(streams, &target) else { continue };
                let [x, y] = [(x, size.0), (y, size.1)].map(|(at, size)| at as f64 / 65536.0 * size as f64);
                portal.notify_pointer_motion_absolute(session, stream, x, y, Default::default()).await?
            }
            Input::Button(button, down) => {
                let code = BUTTON_CODES[button as usize] as i32;
                portal.notify_pointer_button(session, code, state(down), Default::default()).await?
            }
            Input::Wheel(x, y) => {
                let [dx, dy] = [x as f64, -(y as f64)].map(|d| d / 120.0 * NOTCH);
                portal.notify_pointer_axis(session, dx, dy, Default::default()).await?
            }
            Input::Key(code, down) if !down || may_press(&target) => {
                portal.notify_keyboard_keycode(session, code as i32, state(down), Default::default()).await?
            }
            Input::Key(..) | Input::Picture(_) => {}
        }
    }
}

/// Run by ci/remote-linux.sh, which checks what has arrived.
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Mutex},
        thread::sleep,
    };

    const PAUSE: Duration = Duration::from_millis(150);

    fn monitor(x: i32) -> Option<Target> {
        Some(Target { position: Some((x, 0)), window: false })
    }

    /// The target can be changed later.
    fn open(rt: &tokio::runtime::Runtime, target: Option<Target>) -> (Result<Device>, Arc<Mutex<Option<Target>>>) {
        let shared = Arc::new(Mutex::new(target));
        let target = shared.clone();
        (rt.block_on(open_device(Arc::new(move || *target.lock().unwrap()))), shared)
    }

    fn play(device: &mut Device, inputs: &[Input]) {
        for input in inputs {
            assert!((device.input)(*input));
            sleep(PAUSE);
        }
    }

    /// Stands for the real keyboard and leaves its layout to the others.
    #[test]
    #[ignore = "needs an invisible desktop"]
    fn hold_a_keyboard() {
        let _device = open(&crate::runtime(), monitor(0)).0.unwrap();
        sleep(Duration::from_secs(60));
    }

    #[test]
    #[ignore = "needs an invisible desktop"]
    fn virtual_devices_reach_the_second_monitor() {
        let rt = crate::runtime();
        let (device, target) = open(&rt, monitor(1280));
        let mut device = device.unwrap();
        play(&mut device, &[Input::Move(32768, 32768), Input::Button(0, true), Input::Button(0, false)]);
        // The viewer goes on with another picture, which then disappears.
        *target.lock().unwrap() = monitor(0);
        play(&mut device, &[Input::Move(16384, 16384), Input::Button(1, true)]);
        *target.lock().unwrap() = None;
        play(&mut device, &[Input::Move(0, 0), Input::Button(2, true), Input::Button(1, false)]);
        assert!(open(&rt, monitor(77)).0.is_err());
        assert!(open(&rt, Some(Target { position: None, window: true })).0.is_err());
    }

    #[test]
    #[ignore = "needs the mock portal"]
    fn portal_devices_reach_the_second_monitor() {
        let rt = crate::runtime();
        let (device, target) = open(&rt, monitor(1920));
        let mut device = device.unwrap();
        assert!(device.clipboard.is_none());
        let all = [Input::Move(32768, 16384), Input::Button(1, true), Input::Wheel(0, -120), Input::Key(30, true)];
        play(&mut device, &all);
        *target.lock().unwrap() = monitor(0);
        play(&mut device, &[Input::Move(32768, 32768)]);
        drop(device);
        assert!(open(&rt, monitor(77)).0.is_err());
        sleep(Duration::from_secs(1));
    }
}
