//! Turns what happens in our window into input for the computer that is being
//! controlled. Those events never reach our own buttons and shortcuts.

use crate::remote::Input;
use eframe::egui::{Event, Key, MouseWheelUnit, PointerButton, Pos2, RawInput, Rect, Vec2};

/// One notch of the wheel on the wire, and in points for touchpads.
const NOTCH: f32 = 120.0;
const NOTCH_POINTS: f32 = 40.0;

#[derive(Default)]
pub struct Grab {
    /// The pictures of the other computer and where they are on our screen.
    pub pictures: Vec<(u8, Rect)>,
    /// The one that the other computer thinks the pointer is on.
    current: u8,
    pointer: Pos2,
    buttons: Vec<PointerButton>,
    /// Keys that are held down and the codes they were sent as.
    keys: Vec<(Key, u16)>,
    /// Movement of the wheel that was too small to be sent.
    wheel: Vec2,
    /// The key press that belongs to the next release was reported as a paste.
    pasted: bool,
}

impl Grab {
    /// Takes the events that belong to the other computer. `typing` tells
    /// whether one of our own text fields has the keyboard, and `covered` where
    /// something of ours lies on top of the pictures. Returns true if the user
    /// wants to stop.
    pub fn take(
        &mut self,
        input: &mut RawInput,
        typing: bool,
        covered: &dyn Fn(Pos2) -> bool,
        send: &mut dyn FnMut(Input),
    ) -> bool {
        let mut stop = false;
        let ours = std::mem::take(&mut input.events);
        let mut events = ours.into_iter().peekable();
        // Text without a key press comes from keys that egui does not know.
        let mut explained = false;
        while let Some(event) = events.next() {
            let after_key = std::mem::take(&mut explained);
            match event {
                Event::PointerMoved(pos) => {
                    self.pointer = pos;
                    if (self.is_over(pos) && !covered(pos)) || !self.buttons.is_empty() {
                        self.send_position(send);
                    }
                    // Our own cursor and the controls still need it.
                    input.events.push(Event::PointerMoved(pos));
                }
                Event::PointerButton { pos, button, pressed: true, .. } if self.is_over(pos) && !covered(pos) => {
                    self.pointer = pos;
                    self.send_position(send);
                    if !self.buttons.contains(&button) {
                        self.buttons.push(button);
                    }
                    send(Input::Button(button_number(button), true));
                }
                Event::PointerButton { button, pressed: false, .. } if self.buttons.contains(&button) => {
                    self.buttons.retain(|b| *b != button);
                    send(Input::Button(button_number(button), false));
                }
                Event::MouseWheel { unit, delta, .. } if self.is_over(self.pointer) && !covered(self.pointer) => {
                    let notches = match unit {
                        MouseWheelUnit::Point => delta / NOTCH_POINTS,
                        MouseWheelUnit::Line => delta,
                        MouseWheelUnit::Page => delta * 3.0,
                    };
                    // egui says where the content goes, not where the wheel goes.
                    self.wheel += Vec2::new(-notches.x, notches.y) * NOTCH;
                    let (x, y) = (self.wheel.x as i16, self.wheel.y as i16);
                    self.wheel -= Vec2::new(x as f32, y as f32);
                    if (x, y) != (0, 0) {
                        send(Input::Wheel(x, y));
                    }
                }
                Event::WindowFocused(focused) => {
                    if !focused {
                        self.release(send);
                    }
                    input.events.push(Event::WindowFocused(focused));
                }
                _ if typing => input.events.push(event),
                Event::Key { key, physical_key, pressed: true, .. } => {
                    explained = true;
                    let text = match events.peek() {
                        Some(Event::Text(text)) => Some(text.as_str()),
                        _ => None,
                    };
                    let physical = physical_key.unwrap_or(key);
                    if let Some(code) = code_for(key, physical, text) {
                        if !self.keys.iter().any(|(k, _)| *k == physical) {
                            self.keys.push((physical, code));
                        }
                        // Not AltGr, which some layouts need for letters.
                        if physical == Key::X && self.holds([29, 97]) && self.holds([56, 56]) {
                            stop = true;
                            break;
                        }
                        send(Input::Key(code, true));
                    }
                }
                Event::Key { key, physical_key, pressed: false, modifiers, .. } => {
                    let physical = physical_key.unwrap_or(key);
                    if let Some(i) = self.keys.iter().position(|(k, _)| *k == physical) {
                        send(Input::Key(self.keys.remove(i).1, false));
                    } else if !std::mem::take(&mut self.pasted) {
                        // There was nothing here to paste, but maybe there is over there.
                        match physical {
                            Key::V if modifiers.ctrl => tap(47, send),
                            Key::Insert if modifiers.shift => tap(110, send),
                            _ => {}
                        }
                    }
                }
                // egui reports these instead of the key press. The release has no
                // counterpart then and is ignored above.
                Event::Copy => tap(46, send),
                Event::Cut => tap(if self.holds([29, 97]) { 45 } else { 111 }, send),
                Event::Paste(_) | Event::PasteImage(_) => {
                    self.pasted = true;
                    tap(if self.holds([29, 97]) { 47 } else { 110 }, send);
                }
                Event::Text(text) if !after_key => match text.as_str() {
                    "*" => tap(55, send),
                    "," | "." => tap(83, send),
                    _ => {}
                },
                Event::Text(_) | Event::Ime(_) => {}
                other => input.events.push(other),
            }
        }
        input.events.extend(events);
        stop
    }

    /// Lets go of everything, for example because another window is in front now.
    pub fn release(&mut self, send: &mut dyn FnMut(Input)) {
        for button in std::mem::take(&mut self.buttons) {
            send(Input::Button(button_number(button), false));
        }
        for (_, code) in std::mem::take(&mut self.keys).into_iter().rev() {
            send(Input::Key(code, false));
        }
        self.wheel = Vec2::ZERO;
        self.pasted = false;
    }

    fn holds(&self, either: [u16; 2]) -> bool {
        self.keys.iter().any(|(_, code)| either.contains(code))
    }

    fn is_over(&self, pos: Pos2) -> bool {
        self.pictures.iter().any(|(_, p)| p.contains(pos))
    }

    fn send_position(&mut self, send: &mut dyn FnMut(Input)) {
        // Outside of all of them, something is being dragged past an edge.
        let over = self.pictures.iter().find(|(_, p)| p.contains(self.pointer));
        let over = over.or_else(|| self.pictures.iter().find(|(number, _)| *number == self.current));
        let Some(&(number, picture)) = over else { return };
        if number != self.current {
            self.current = number;
            send(Input::Picture(number));
        }
        let at = (self.pointer - picture.min) / picture.size().max(Vec2::splat(1.0));
        let [x, y] = [at.x, at.y].map(|v| (v.clamp(0.0, 1.0) * 65535.0).round() as u16);
        send(Input::Move(x, y));
    }
}

fn tap(code: u16, send: &mut dyn FnMut(Input)) {
    send(Input::Key(code, true));
    send(Input::Key(code, false));
}

fn button_number(button: PointerButton) -> u8 {
    match button {
        PointerButton::Primary => 0,
        PointerButton::Secondary => 1,
        PointerButton::Middle => 2,
        PointerButton::Extra1 => 3,
        PointerButton::Extra2 => 4,
    }
}

/// The key that was pressed. egui does not tell the number pad from the other
/// keys, so what the key has typed or done has to help.
fn code_for(key: Key, physical: Key, text: Option<&str>) -> Option<u16> {
    match (physical, text) {
        (Key::Minus, Some("-")) => return Some(74),
        (Key::Slash, Some("/")) => return Some(98),
        _ => {}
    }
    // The number pad without num lock.
    let digit = matches!(
        physical,
        Key::Num0
            | Key::Num1
            | Key::Num2
            | Key::Num3
            | Key::Num4
            | Key::Num5
            | Key::Num6
            | Key::Num7
            | Key::Num8
            | Key::Num9
    );
    code(if digit { key } else { physical }).filter(|c| !digit || *c >= 102).or_else(|| code(physical))
}

/// Linux key codes, they stand for positions on the keyboard.
fn code(key: Key) -> Option<u16> {
    Some(match key {
        Key::Escape => 1,
        Key::Num1 => 2,
        Key::Num2 => 3,
        Key::Num3 => 4,
        Key::Num4 => 5,
        Key::Num5 => 6,
        Key::Num6 => 7,
        Key::Num7 => 8,
        Key::Num8 => 9,
        Key::Num9 => 10,
        Key::Num0 => 11,
        Key::Minus => 12,
        Key::Equals => 13,
        Key::Backspace => 14,
        Key::Tab => 15,
        Key::Q => 16,
        Key::W => 17,
        Key::E => 18,
        Key::R => 19,
        Key::T => 20,
        Key::Y => 21,
        Key::U => 22,
        Key::I => 23,
        Key::O => 24,
        Key::P => 25,
        Key::OpenBracket => 26,
        Key::CloseBracket => 27,
        Key::Enter => 28,
        Key::ControlLeft => 29,
        Key::A => 30,
        Key::S => 31,
        Key::D => 32,
        Key::F => 33,
        Key::G => 34,
        Key::H => 35,
        Key::J => 36,
        Key::K => 37,
        Key::L => 38,
        Key::Semicolon => 39,
        Key::Quote => 40,
        Key::Backtick => 41,
        Key::ShiftLeft => 42,
        Key::Backslash => 43,
        Key::Z => 44,
        Key::X => 45,
        Key::C => 46,
        Key::V => 47,
        Key::B => 48,
        Key::N => 49,
        Key::M => 50,
        Key::Comma => 51,
        Key::Period => 52,
        Key::Slash => 53,
        Key::ShiftRight => 54,
        Key::AltLeft => 56,
        Key::Space => 57,
        Key::CapsLock => 58,
        Key::F1 => 59,
        Key::F2 => 60,
        Key::F3 => 61,
        Key::F4 => 62,
        Key::F5 => 63,
        Key::F6 => 64,
        Key::F7 => 65,
        Key::F8 => 66,
        Key::F9 => 67,
        Key::F10 => 68,
        Key::NumLock => 69,
        Key::ScrollLock => 70,
        Key::Plus => 78, // only the number pad has a key for this
        Key::IntlBackslash => 86,
        Key::F11 => 87,
        Key::F12 => 88,
        Key::ControlRight => 97,
        Key::PrintScreen => 99,
        Key::AltRight => 100,
        Key::Home => 102,
        Key::ArrowUp => 103,
        Key::PageUp => 104,
        Key::ArrowLeft => 105,
        Key::ArrowRight => 106,
        Key::End => 107,
        Key::ArrowDown => 108,
        Key::PageDown => 109,
        Key::Insert => 110,
        Key::Delete => 111,
        Key::SuperLeft => 125,
        Key::SuperRight => 126,
        Key::Menu => 127,
        // Volume and media keys work on the own computer already.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Modifiers, MouseWheelSource, TouchPhase, pos2};

    struct Desk {
        grab: Grab,
        modifiers: Modifiers,
        menu: Rect,
    }

    impl Desk {
        fn new() -> Self {
            // The only picture of an older host.
            let pictures = vec![(0, Rect::from_min_max(pos2(100.0, 50.0), pos2(300.0, 150.0)))];
            Self { grab: Grab { pictures, ..Default::default() }, modifiers: Modifiers::NONE, menu: Rect::NOTHING }
        }

        /// Returns what was sent, what is left for us and whether to stop.
        fn feed(&mut self, events: Vec<Event>, typing: bool) -> (Vec<Input>, usize, bool) {
            let mut input = RawInput { events, ..Default::default() };
            let mut sent = Vec::new();
            let menu = self.menu;
            let stop = self.grab.take(&mut input, typing, &|pos| menu.contains(pos), &mut |i| sent.push(i));
            (sent, input.events.len(), stop)
        }

        fn sent(&mut self, events: Vec<Event>) -> Vec<Input> {
            self.feed(events, false).0
        }

        fn key(&self, key: Key, physical: Key, pressed: bool) -> Event {
            Event::Key { key, physical_key: Some(physical), pressed, repeat: false, modifiers: self.modifiers }
        }
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
    }

    #[test]
    fn clicks_in_the_picture_go_to_the_other_computer() {
        let mut d = Desk::new();
        let (inside, outside) = (pos2(200.0, 100.0), pos2(20.0, 20.0));
        let middle = Input::Move(32768, 32768);
        assert_eq!(d.feed(vec![button(inside, true)], false), (vec![middle, Input::Button(0, true)], 0, false));
        // Dragging goes on at the edge, and the release counts wherever it is.
        assert_eq!(d.feed(vec![Event::PointerMoved(outside)], false), (vec![Input::Move(0, 0)], 1, false));
        assert_eq!(d.feed(vec![button(outside, false)], false), (vec![Input::Button(0, false)], 0, false));
        // Our own buttons keep working, also those in a menu above the picture.
        assert_eq!(d.feed(vec![Event::PointerMoved(outside), button(outside, true)], false), (vec![], 2, false));
        d.menu = Rect::from_center_size(inside, Vec2::splat(10.0));
        assert_eq!(d.feed(vec![Event::PointerMoved(inside), button(inside, true)], false), (vec![], 2, false));
    }

    #[test]
    fn the_other_computer_learns_which_picture_is_meant() {
        let mut d = Desk::new();
        let place = |x: f32| Rect::from_min_size(pos2(x, 50.0), Vec2::new(200.0, 100.0));
        d.grab.pictures = vec![(1, place(100.0)), (2, place(320.0))];
        let (left, right, middle) = (pos2(200.0, 100.0), pos2(420.0, 100.0), Input::Move(32768, 32768));
        assert_eq!(d.sent(vec![Event::PointerMoved(right)]), [Input::Picture(2), middle]);
        assert_eq!(d.sent(vec![button(right, true)]), [middle, Input::Button(0, true)]);
        // Dragging across the gap in between to the other one.
        assert_eq!(d.sent(vec![Event::PointerMoved(pos2(310.0, 100.0))]), [Input::Move(0, 32768)]);
        assert_eq!(d.sent(vec![Event::PointerMoved(left)]), [Input::Picture(1), middle]);
        assert_eq!(d.sent(vec![button(left, false)]), [Input::Button(0, false)]);
        // The one in use has disappeared.
        d.grab.pictures.remove(0);
        assert!(d.sent(vec![Event::PointerMoved(left)]).is_empty());
        assert_eq!(d.sent(vec![Event::PointerMoved(right)]), [Input::Picture(2), middle]);
    }

    #[test]
    fn the_wheel_keeps_its_direction_and_small_steps() {
        let mut d = Desk::new();
        let wheel = |unit, x, y| Event::MouseWheel {
            unit,
            delta: Vec2::new(x, y),
            phase: TouchPhase::Move,
            source: MouseWheelSource::Unknown,
            modifiers: Modifiers::NONE,
        };
        assert_eq!(d.feed(vec![wheel(MouseWheelUnit::Line, 0.0, 1.0)], false), (vec![], 1, false));
        d.sent(vec![Event::PointerMoved(pos2(200.0, 100.0))]);
        assert_eq!(d.sent(vec![wheel(MouseWheelUnit::Line, 0.0, -1.0)]), [Input::Wheel(0, -120)]);
        assert_eq!(d.sent(vec![wheel(MouseWheelUnit::Line, 1.0, 0.0)]), [Input::Wheel(-120, 0)]);
        assert!(d.sent(vec![wheel(MouseWheelUnit::Point, 0.0, 0.25)]).is_empty());
        assert_eq!(d.sent(vec![wheel(MouseWheelUnit::Point, 0.0, 0.25)]), [Input::Wheel(0, 1)]);
    }

    #[test]
    fn keys_are_sent_by_position() {
        let mut d = Desk::new();
        let text = |t: &str| Event::Text(t.into());
        let press = |code| vec![Input::Key(code, true)];
        // German Z, ß and minus, then minus on the number pad.
        assert_eq!(d.sent(vec![d.key(Key::Z, Key::Y, true), text("z")]), press(21));
        assert_eq!(d.sent(vec![d.key(Key::Minus, Key::Minus, true), text("ß")]), press(12));
        assert_eq!(d.sent(vec![d.key(Key::Minus, Key::Minus, false)]), [Input::Key(12, false)]);
        assert_eq!(d.sent(vec![d.key(Key::Minus, Key::Slash, true), text("-")]), press(53));
        assert_eq!(d.sent(vec![d.key(Key::Minus, Key::Minus, true), text("-")]), press(74));
        assert_eq!(d.sent(vec![d.key(Key::Minus, Key::Minus, false)]), [Input::Key(74, false)]);
        // The number pad with and without num lock.
        assert_eq!(d.sent(vec![d.key(Key::Num7, Key::Num7, true), text("7")]), press(8));
        d.sent(vec![d.key(Key::Num7, Key::Num7, false)]);
        assert_eq!(d.sent(vec![d.key(Key::Home, Key::Num7, true)]), press(102));
        // Shift and 7 on a German keyboard.
        assert_eq!(d.sent(vec![d.key(Key::Slash, Key::Num7, true), text("/")]), press(8));
        // Keys that egui only knows by their text.
        assert_eq!(d.sent(vec![text("*")]), [Input::Key(55, true), Input::Key(55, false)]);
    }

    #[test]
    fn copy_and_paste_become_keys_again() {
        let mut d = Desk::new();
        d.modifiers = Modifiers { ctrl: true, command: true, ..Default::default() };
        let tap = |code| vec![Input::Key(code, true), Input::Key(code, false)];
        assert_eq!(d.sent(vec![d.key(Key::ControlLeft, Key::ControlLeft, true)]), [Input::Key(29, true)]);
        assert_eq!(d.sent(vec![Event::Copy, d.key(Key::C, Key::C, false)]), tap(46));
        assert_eq!(d.sent(vec![Event::Cut, d.key(Key::X, Key::X, false)]), tap(45));
        assert_eq!(d.sent(vec![Event::Paste("text".into()), d.key(Key::V, Key::V, false)]), tap(47));
        // Nothing to paste here, then egui only reports the release.
        assert_eq!(d.sent(vec![d.key(Key::V, Key::V, false)]), tap(47));
    }

    #[test]
    fn leaving_the_window_releases_everything() {
        let mut d = Desk::new();
        d.sent(vec![d.key(Key::ShiftLeft, Key::ShiftLeft, true), d.key(Key::A, Key::A, true)]);
        d.sent(vec![button(pos2(200.0, 100.0), true)]);
        let released = [Input::Button(0, false), Input::Key(30, false), Input::Key(42, false)];
        assert_eq!(d.sent(vec![Event::WindowFocused(false)]), released);
        assert!(d.sent(vec![Event::WindowFocused(false)]).is_empty());
    }

    #[test]
    fn typing_here_and_stopping_stay_here() {
        let mut d = Desk::new();
        assert_eq!(d.feed(vec![d.key(Key::A, Key::A, true), Event::Text("a".into())], true), (vec![], 2, false));
        let combination =
            |d: &Desk, alt| [Key::ControlLeft, alt, Key::X].map(|k| d.key(k, k, true)).into_iter().collect::<Vec<_>>();
        // AltGr arrives as Ctrl and right Alt on Windows.
        let (sent, _, stop) = d.feed(combination(&d, Key::AltRight), false);
        assert_eq!((sent.len(), stop), (3, false));
        d.grab.release(&mut |_| {});
        let (sent, _, stop) = d.feed(combination(&d, Key::AltLeft), false);
        assert_eq!((sent, stop), (vec![Input::Key(29, true), Input::Key(56, true)], true));
    }
}
