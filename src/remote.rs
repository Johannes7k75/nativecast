//! Remote control: a viewer asks, the host agrees, then input and copied text
//! travel over one extra stream that the viewer opens.
//!
//! Every rule is enforced on the host's side. Nothing is read from a viewer
//! before the host has agreed, only one viewer is in control at a time, and
//! whatever is still held down is released when control ends.

use crate::platform::Target;
use anyhow::{Result, bail, ensure};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Notify, mpsc, oneshot},
};

/// First bytes of the stream: what it is for, and the version of the messages.
const HELLO: [u8; 2] = [3, 1];
/// Longer texts stay where they were copied.
pub const MAX_TEXT: usize = 1 << 20;
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// A viewer who was turned down cannot ask again right away.
const COOL_DOWN: Duration = Duration::from_secs(10);
/// Input that piles up because the network stalls. Far more than anyone types.
const MAX_QUEUE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Input {
    /// Position in the picture, from 0 to 65535 in both directions.
    Move(u16, u16),
    /// Left, right, middle, back, forward.
    Button(u8, bool),
    /// Right and up are positive, 120 is one notch.
    Wheel(i16, i16),
    /// Position on the keyboard as a Linux key code.
    Key(u16, bool),
    /// Number of the picture that all positions from now on belong to. Until then
    /// it is the first one. Older hosts only have that one and do not know this.
    Picture(u8),
}

pub const BUTTONS: u8 = 5;
/// Key codes above this belong to buttons and rare devices.
pub const MAX_KEY: u16 = 248;

/// Why the viewer is not in control.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Reason {
    Refused = 0,
    Busy = 1,
    Unavailable = 2,
    Ended = 3,
}

impl Reason {
    pub fn text(self) -> &'static str {
        match self {
            Self::Refused => "Steuerung abgelehnt",
            Self::Busy => "Gerade steuert schon jemand",
            Self::Unavailable => "Steuerung ist beim Host nicht möglich",
            Self::Ended => "Steuerung beendet",
        }
    }
}

#[derive(PartialEq, Debug)]
enum Message {
    Input(Input),
    Text(String),
    Granted,
    Ended(Reason),
}

impl Message {
    fn write_to(&self, out: &mut Vec<u8>) {
        match self {
            Self::Input(Input::Move(x, y)) => {
                out.push(0);
                out.extend(x.to_le_bytes());
                out.extend(y.to_le_bytes());
            }
            Self::Input(Input::Button(button, down)) => out.extend([1, *button, *down as u8]),
            Self::Input(Input::Wheel(x, y)) => {
                out.push(2);
                out.extend(x.to_le_bytes());
                out.extend(y.to_le_bytes());
            }
            Self::Input(Input::Key(code, down)) => {
                out.push(3);
                out.extend(code.to_le_bytes());
                out.push(*down as u8);
            }
            Self::Text(text) => {
                out.push(4);
                out.extend((text.len() as u32).to_le_bytes());
                out.extend(text.as_bytes());
            }
            Self::Granted => out.push(5),
            Self::Ended(reason) => out.extend([6, *reason as u8]),
            Self::Input(Input::Picture(number)) => out.extend([7, *number]),
        }
    }

    async fn send(&self, to: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        let mut out = Vec::new();
        self.write_to(&mut out);
        Ok(to.write_all(&out).await?)
    }

    /// Must not be cancelled, half of a message could get lost.
    async fn read(from: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        Ok(match from.read_u8().await? {
            0 => Self::Input(Input::Move(from.read_u16_le().await?, from.read_u16_le().await?)),
            1 => {
                let (button, down) = (from.read_u8().await?, from.read_u8().await? != 0);
                ensure!(button < BUTTONS, "Unbekannte Maustaste {button}");
                Self::Input(Input::Button(button, down))
            }
            2 => Self::Input(Input::Wheel(from.read_i16_le().await?, from.read_i16_le().await?)),
            3 => {
                let (code, down) = (from.read_u16_le().await?, from.read_u8().await? != 0);
                ensure!((1..=MAX_KEY).contains(&code), "Unbekannte Taste {code}");
                Self::Input(Input::Key(code, down))
            }
            4 => {
                let len = from.read_u32_le().await? as usize;
                ensure!(len <= MAX_TEXT, "Text zu lang ({len} Bytes)");
                let mut text = vec![0; len];
                from.read_exact(&mut text).await?;
                Self::Text(String::from_utf8(text)?)
            }
            5 => Self::Granted,
            6 => Self::Ended(match from.read_u8().await? {
                0 => Reason::Refused,
                1 => Reason::Busy,
                2 => Reason::Unavailable,
                _ => Reason::Ended,
            }),
            7 => Self::Input(Input::Picture(from.read_u8().await?)),
            other => bail!("Unbekannte Nachricht {other}"),
        })
    }
}

/// A text in the clipboard of this computer.
pub struct Copied {
    pub text: String,
    /// It was there before anyone started watching.
    pub old: bool,
}

pub type WriteText = Box<dyn FnMut(String) + Send>;

/// The text clipboard of this computer. Dropping it ends the watching.
pub struct Clipboard {
    /// Also reports the texts from `write`.
    pub copied: mpsc::UnboundedReceiver<Copied>,
    pub write: WriteText,
}

/// Mouse and keyboard of this computer, and its clipboard if it can be watched.
pub struct Device {
    /// Returns false once the device is gone.
    pub input: Box<dyn FnMut(Input) -> bool + Send>,
    pub clipboard: Option<Clipboard>,
    /// Holding a key does not repeat it here, so the viewer's repeats are used.
    pub repeats: bool,
}

/// Passes copied text on in both directions. Text that came from the other side
/// turns up as newly copied here and must not be sent back.
struct TextSync {
    last: Mutex<Option<String>>,
    write: Mutex<Option<WriteText>>,
    /// Whether the other side also gets what was copied before control started.
    share_old: bool,
}

impl TextSync {
    fn new(clipboard: Option<Clipboard>, share_old: bool) -> (Self, Option<mpsc::UnboundedReceiver<Copied>>) {
        let (write, copied) = clipboard.map(|c| (c.write, c.copied)).unzip();
        (Self { last: Default::default(), write: Mutex::new(write), share_old }, copied)
    }

    fn received(&self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(write) = &mut *self.write.lock().unwrap() {
            *self.last.lock().unwrap() = Some(text.clone());
            write(text);
        }
    }

    /// Whether the other side should get this text.
    fn is_news(&self, text: &str) -> bool {
        let mut last = self.last.lock().unwrap();
        if text.is_empty() || text.len() > MAX_TEXT || last.as_deref() == Some(text) {
            return false;
        }
        *last = Some(text.to_owned());
        true
    }

    /// Waits for text that the other side does not have yet.
    async fn next(&self, copied: &mut Option<mpsc::UnboundedReceiver<Copied>>) -> String {
        while let Some(receiver) = copied {
            match receiver.recv().await {
                Some(c) if (self.share_old || !c.old) && self.is_news(&c.text) => return c.text,
                Some(_) => {}
                None => *copied = None,
            }
        }
        std::future::pending().await
    }
}

/// Forwards input and releases everything that is still held when dropped.
struct Hands {
    input: Box<dyn FnMut(Input) -> bool + Send>,
    repeats: bool,
    keys: Vec<u16>,
    buttons: Vec<u8>,
}

impl Hands {
    fn new(input: Box<dyn FnMut(Input) -> bool + Send>, repeats: bool) -> Self {
        Self { input, repeats, keys: Vec::new(), buttons: Vec::new() }
    }

    /// Returns false once the device is gone.
    fn apply(&mut self, input: Input) -> bool {
        let changed = match input {
            Input::Key(code, down) => hold(&mut self.keys, code, down) || (down && self.repeats),
            Input::Button(button, down) => hold(&mut self.buttons, button, down),
            _ => true,
        };
        !changed || (self.input)(input)
    }
}

/// Returns false if it is already held or not held anyway.
fn hold<T: PartialEq>(held: &mut Vec<T>, item: T, down: bool) -> bool {
    let position = held.iter().position(|h| *h == item);
    match (position, down) {
        (None, true) => held.push(item),
        (Some(i), false) => drop(held.remove(i)),
        _ => return false,
    }
    true
}

impl Drop for Hands {
    fn drop(&mut self) {
        for button in std::mem::take(&mut self.buttons) {
            (self.input)(Input::Button(button, false));
        }
        // Modifiers were pressed first and are released last.
        for code in std::mem::take(&mut self.keys).into_iter().rev() {
            (self.input)(Input::Key(code, false));
        }
    }
}

/// What happens when a viewer asks for control.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Policy {
    Refuse,
    Ask,
    Accept,
}

impl Policy {
    pub const ALL: [Self; 3] = [Self::Refuse, Self::Ask, Self::Accept];

    pub fn label(self) -> &'static str {
        match self {
            Self::Refuse => "nie",
            Self::Ask => "mit Rückfrage",
            Self::Accept => "ohne Rückfrage",
        }
    }
}

/// A viewer who may ask for control. The answers can change at any time.
pub trait Asker: Send + Sync {
    fn name(&self) -> String;
    fn policy(&self) -> Policy;
}

/// Opens the input devices for a picture that may change while they are used.
pub type Open = Box<dyn Fn(TargetFn) -> OpenFuture + Send + Sync>;
pub type OpenFuture = std::pin::Pin<Box<dyn Future<Output = Result<Device>> + Send>>;
pub type TargetFn = Arc<dyn Fn() -> Option<Target> + Send + Sync>;
/// What a viewer sees under a number, see `Input::Picture`.
pub type PicturesFn = Arc<dyn Fn(u8) -> Option<Target> + Send + Sync>;

struct Asking {
    id: u32,
    who: Arc<dyn Asker>,
    answer: oneshot::Sender<Arc<Notify>>,
}

struct Active {
    id: u32,
    who: Arc<dyn Asker>,
    stop: Arc<Notify>,
}

#[derive(Default)]
struct State {
    /// Somebody can see who is in control and end it. Until then nobody gets it.
    attended: bool,
    /// The host has taken control back. From then on nobody gets it without
    /// asking until the host agrees again.
    ended: bool,
    next_id: u32,
    asking: Vec<Asking>,
    active: Option<Active>,
    error: Option<String>,
}

/// The host's side of remote control, one for each stream.
pub struct Host {
    state: Mutex<State>,
    open: Open,
}

impl Host {
    pub fn new(open: Open) -> Self {
        Self { state: Default::default(), open }
    }

    /// Has to be called by whoever shows the questions and the viewer in control.
    pub fn attend(&self) {
        self.state.lock().unwrap().attended = true;
    }

    /// Viewers waiting for an answer.
    pub fn asking(&self) -> Vec<(u32, String)> {
        self.state.lock().unwrap().asking.iter().map(|a| (a.id, a.who.name())).collect()
    }

    /// Who is in control.
    pub fn active(&self) -> Option<String> {
        self.state.lock().unwrap().active.as_ref().map(|a| a.who.name())
    }

    /// Takes control from a viewer who has lost the right to it.
    pub fn recheck(&self) {
        let state = &mut *self.state.lock().unwrap();
        // They learn that they were refused.
        state.asking.retain(|a| a.who.policy() != Policy::Refuse);
        if let Some(active) = &state.active
            && active.who.policy() == Policy::Refuse
        {
            active.stop.notify_one();
        }
    }

    /// Why control failed the last time.
    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    #[cfg(test)]
    pub fn pretend_request(&self, who: impl Asker + 'static) {
        let _ = self.request(Arc::new(who));
    }

    /// The host's own answer to a request.
    pub fn answer(&self, id: u32, accept: bool) {
        let state = &mut *self.state.lock().unwrap();
        state.ended &= !accept;
        Self::settle(state, id, accept);
    }

    fn settle(state: &mut State, id: u32, accept: bool) {
        let Some(i) = state.asking.iter().position(|a| a.id == id) else { return };
        let asking = state.asking.remove(i);
        if accept && state.active.is_none() {
            let stop = Arc::new(Notify::new());
            state.active = Some(Active { id, who: asking.who, stop: stop.clone() });
            // If the viewer has just left, the lease ends together with the request.
            let _ = asking.answer.send(stop);
            // The others learn that they are too late.
            state.asking.clear();
        }
    }

    /// Takes control back at once.
    pub fn end(&self) {
        let state = &mut *self.state.lock().unwrap();
        if let Some(active) = &state.active {
            active.stop.notify_one();
            state.ended = true;
        }
    }

    /// Serves one request until control ends.
    pub async fn serve(
        &self,
        who: Arc<dyn Asker>,
        mut send: impl AsyncWrite + Unpin,
        mut recv: impl AsyncRead + Unpin,
        pictures: PicturesFn,
        repaint: &(dyn Fn() + Sync),
    ) -> Result<()> {
        let mut hello = [0; 2];
        tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut hello)).await??;
        ensure!(hello == HELLO, "Unbekannter Stream");
        let end = self.control(who, &mut send, &mut recv, pictures, repaint).await;
        repaint();
        let reason = *end.as_ref().unwrap_or(&Reason::Ended);
        // Fails if the viewer is the one who ended it.
        let _ = Message::Ended(reason).send(&mut send).await;
        let _ = send.shutdown().await;
        if reason == Reason::Refused {
            tokio::time::sleep(COOL_DOWN).await;
        }
        end.map(|_| ())
    }

    async fn control(
        &self,
        who: Arc<dyn Asker>,
        send: &mut (impl AsyncWrite + Unpin),
        recv: &mut (impl AsyncRead + Unpin),
        pictures: PicturesFn,
        repaint: &(dyn Fn() + Sync),
    ) -> Result<Reason> {
        let (id, answer) = match self.request(who) {
            Ok(r) => r,
            Err(reason) => return Ok(reason),
        };
        let _lease = Lease { host: self, id };
        repaint();
        let stop = tokio::select! {
            answer = answer => match answer {
                Ok(stop) => stop,
                Err(_) if self.active().is_some() => return Ok(Reason::Busy),
                Err(_) => return Ok(Reason::Refused),
            },
            // Gone, or sending something without permission.
            _ = recv.read_u8() => return Ok(Reason::Ended),
            _ = tokio::time::sleep(ANSWER_TIMEOUT) => return Ok(Reason::Refused),
        };
        repaint();
        let current = Arc::new(AtomicU8::new(0));
        let number = current.clone();
        let device = tokio::select! {
            device = (self.open)(Arc::new(move || pictures(number.load(Relaxed)))) => device,
            _ = stop.notified() => return Ok(Reason::Refused),
            _ = recv.read_u8() => return Ok(Reason::Ended),
        };
        let device = match device {
            Ok(d) => d,
            Err(e) => {
                self.state.lock().unwrap().error = Some(format!("{e:#}"));
                return Ok(Reason::Unavailable);
            }
        };
        self.state.lock().unwrap().error = None;
        repaint();

        Message::Granted.send(send).await?;
        let mut hands = Hands::new(device.input, device.repeats);
        // Only what is copied from now on leaves this computer.
        let (texts, mut copied) = TextSync::new(device.clipboard, false);
        let receive = async {
            loop {
                // A flood of messages must not keep the host from ending it.
                tokio::task::coop::consume_budget().await;
                match Message::read(recv).await? {
                    Message::Input(Input::Picture(number)) => current.store(number, Relaxed),
                    Message::Input(input) => ensure!(hands.apply(input), "Eingabe nicht mehr möglich"),
                    Message::Text(text) => texts.received(text),
                    other => bail!("Unerwartete Nachricht {other:?}"),
                }
            }
        };
        let share_texts = async {
            loop {
                Message::Text(texts.next(&mut copied).await).send(send).await?;
            }
        };
        tokio::select! {
            r = receive => r,
            r = share_texts => r,
            _ = stop.notified() => Ok(Reason::Ended),
        }
    }

    /// Queues the request. Nobody can queue behind an active viewer.
    fn request(&self, who: Arc<dyn Asker>) -> Result<(u32, oneshot::Receiver<Arc<Notify>>), Reason> {
        let (answer, receiver) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        let policy = who.policy();
        if !state.attended || policy == Policy::Refuse {
            return Err(Reason::Refused);
        }
        if state.active.is_some() {
            return Err(Reason::Busy);
        }
        state.next_id += 1;
        let id = state.next_id;
        state.asking.push(Asking { id, who, answer });
        if policy == Policy::Accept && !state.ended {
            Self::settle(&mut state, id, true);
        }
        Ok((id, receiver))
    }
}

/// Removes the request or ends control on every way out.
struct Lease<'a> {
    host: &'a Host,
    id: u32,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = self.host.state.lock().unwrap();
        state.asking.retain(|a| a.id != self.id);
        if state.active.as_ref().is_some_and(|a| a.id == self.id) {
            state.active = None;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    /// Not in control, and why if there was an attempt.
    Off(Option<Reason>),
    Asking,
    Active,
}

/// The viewer's side of remote control, one for each stream being watched.
pub struct Controller {
    phase: Mutex<Phase>,
    ask: Notify,
    stop: Notify,
    queue: Mutex<Vec<Input>>,
    filled: Notify,
    connected: AtomicBool,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            phase: Mutex::new(Phase::Off(None)),
            ask: Notify::new(),
            stop: Notify::new(),
            queue: Default::default(),
            filled: Notify::new(),
            connected: AtomicBool::new(false),
        }
    }
}

impl Controller {
    pub fn phase(&self) -> Phase {
        *self.phase.lock().unwrap()
    }

    pub fn ask(&self) {
        let mut phase = self.phase.lock().unwrap();
        if matches!(*phase, Phase::Off(_)) && self.connected.load(Relaxed) {
            *phase = Phase::Asking;
            self.ask.notify_one();
        }
    }

    /// Withdraws the request or gives control back.
    pub fn stop(&self) {
        // Under the lock, so that nothing is left over for the next request.
        let phase = self.phase.lock().unwrap();
        if !matches!(*phase, Phase::Off(_)) {
            self.stop.notify_one();
        }
    }

    pub fn send(&self, input: Input) {
        if self.phase() != Phase::Active {
            return;
        }
        let mut queue = self.queue.lock().unwrap();
        // Only the latest position matters.
        if matches!((queue.last(), input), (Some(Input::Move(..)), Input::Move(..))) {
            queue.pop();
        }
        let full = queue.len() >= MAX_QUEUE;
        queue.push(input);
        drop(queue);
        self.filled.notify_one();
        if full {
            self.stop();
        }
    }

    /// Whether `stop` was called and nobody has reacted yet.
    #[cfg(test)]
    pub fn is_stopping(&self) -> bool {
        std::pin::pin!(self.stop.notified()).enable()
    }

    #[cfg(test)]
    pub fn pretend(&self, phase: Phase) {
        *self.phase.lock().unwrap() = phase;
        self.connected.store(true, Relaxed);
    }

    #[cfg(test)]
    pub fn take_queue(&self) -> Vec<Input> {
        std::mem::take(&mut self.queue.lock().unwrap())
    }

    /// Handles requests as long as the connection lasts. `active` is told when
    /// control starts and ends.
    pub async fn run<W: AsyncWrite + Unpin, R: AsyncRead + Unpin, F: Future<Output = Result<(W, R)>>>(
        &self,
        connect: impl Fn() -> F,
        clipboard: impl Fn() -> Option<Clipboard>,
        active: impl Fn(bool),
        repaint: &(dyn Fn() + Sync),
    ) -> Result<()> {
        let _online = Online::new(self);
        loop {
            self.ask.notified().await;
            let (mut send, mut recv) = connect().await?;
            let end = self.session(&mut send, &mut recv, &clipboard, &active, repaint).await;
            active(false);
            *self.phase.lock().unwrap() = Phase::Off(end.unwrap_or(Some(Reason::Ended)));
            clear(&self.stop);
            self.queue.lock().unwrap().clear();
            repaint();
        }
    }

    async fn session(
        &self,
        send: &mut (impl AsyncWrite + Unpin),
        recv: &mut (impl AsyncRead + Unpin),
        clipboard: &impl Fn() -> Option<Clipboard>,
        active: &impl Fn(bool),
        repaint: &(dyn Fn() + Sync),
    ) -> Result<Option<Reason>> {
        send.write_all(&HELLO).await?;
        let answer = tokio::select! {
            answer = Message::read(recv) => answer?,
            _ = self.stop.notified() => return Ok(None),
            // Older hosts never answer.
            _ = tokio::time::sleep(ANSWER_TIMEOUT + Duration::from_secs(5)) => return Ok(Some(Reason::Unavailable)),
        };
        match answer {
            Message::Granted => {}
            Message::Ended(reason) => return Ok(Some(reason)),
            other => bail!("Unerwartete Nachricht {other:?}"),
        }
        self.queue.lock().unwrap().clear();
        *self.phase.lock().unwrap() = Phase::Active;
        active(true);
        repaint();

        // What was copied before can be pasted over there right away.
        let (texts, mut copied) = TextSync::new(clipboard(), true);
        let receive = async {
            loop {
                match Message::read(recv).await? {
                    Message::Text(text) => texts.received(text),
                    Message::Ended(reason) => return anyhow::Ok(Some(reason)),
                    other => bail!("Unerwartete Nachricht {other:?}"),
                }
            }
        };
        let transmit = async {
            loop {
                let mut out = Vec::new();
                tokio::select! {
                    // Text first, it has to be there before the keys that paste it.
                    biased;
                    text = texts.next(&mut copied) => Message::Text(text).write_to(&mut out),
                    _ = self.filled.notified() => {
                        let inputs = std::mem::take(&mut *self.queue.lock().unwrap());
                        inputs.into_iter().for_each(|i| Message::Input(i).write_to(&mut out));
                    }
                }
                send.write_all(&out).await?;
            }
        };
        tokio::select! {
            r = receive => r,
            r = transmit => r,
            _ = self.stop.notified() => Ok(None),
        }
    }
}

struct Online<'a>(&'a Controller);

impl<'a> Online<'a> {
    fn new(controller: &'a Controller) -> Self {
        *controller.phase.lock().unwrap() = Phase::Off(None);
        controller.connected.store(true, Relaxed);
        Self(controller)
    }
}

impl Drop for Online<'_> {
    fn drop(&mut self) {
        self.0.connected.store(false, Relaxed);
        *self.0.phase.lock().unwrap() = Phase::Off(None);
        // A request that nobody will pick up must not start later on its own.
        clear(&self.0.ask);
        clear(&self.0.stop);
    }
}

/// Takes back a notification that nobody has waited for.
fn clear(notify: &Notify) {
    let _ = std::pin::pin!(notify.notified()).enable();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf, duplex, split};

    /// A viewer whose rights can be changed.
    #[derive(Clone)]
    struct Person(&'static str, Arc<Mutex<Policy>>);

    impl Person {
        fn new(name: &'static str, policy: Policy) -> Self {
            Self(name, Arc::new(Mutex::new(policy)))
        }

        fn set(&self, policy: Policy) {
            *self.1.lock().unwrap() = policy;
        }
    }

    impl Asker for Person {
        fn name(&self) -> String {
            self.0.into()
        }

        fn policy(&self) -> Policy {
            *self.1.lock().unwrap()
        }
    }

    /// Records what would have happened to a real computer.
    #[derive(Clone, Default)]
    struct Fake {
        inputs: Arc<Mutex<Vec<Input>>>,
        copy: Arc<Mutex<Option<mpsc::UnboundedSender<Copied>>>>,
        written: Arc<Mutex<Vec<String>>>,
    }

    const UNPLUG: Input = Input::Key(1, true);

    impl Fake {
        /// Like a real clipboard it also reports what was written into it.
        fn clipboard(&self, old: &str) -> Clipboard {
            let (sender, copied) = mpsc::unbounded_channel();
            sender.send(Copied { text: old.into(), old: true }).unwrap();
            *self.copy.lock().unwrap() = Some(sender.clone());
            let written = self.written.clone();
            let write = Box::new(move |text: String| {
                written.lock().unwrap().push(text.clone());
                let _ = sender.send(Copied { text, old: false });
            });
            Clipboard { copied, write }
        }

        fn copy(&self, text: &str) {
            let copied = Copied { text: text.into(), old: false };
            self.copy.lock().unwrap().as_ref().unwrap().send(copied).ok().unwrap();
        }

        fn host(&self) -> Arc<Host> {
            let fake = self.clone();
            let host = Host::new(Box::new(move |_| {
                let fake = fake.clone();
                Box::pin(async move {
                    let inputs = fake.inputs.clone();
                    let input = Box::new(move |i| {
                        inputs.lock().unwrap().push(i);
                        i != UNPLUG
                    });
                    Ok(Device { input, clipboard: Some(fake.clipboard("secret of the host")), repeats: false })
                })
            }));
            host.attend();
            Arc::new(host)
        }

        fn inputs(&self) -> Vec<Input> {
            self.inputs.lock().unwrap().clone()
        }

        fn written(&self) -> Vec<String> {
            self.written.lock().unwrap().clone()
        }
    }

    type Stream = (WriteHalf<DuplexStream>, ReadHalf<DuplexStream>);

    /// The viewer's end of a stream that the host is serving.
    fn open(host: &Arc<Host>, who: &Person) -> Stream {
        let (ours, theirs) = duplex(64 * 1024);
        let (host, who) = (host.clone(), Arc::new(who.clone()));
        tokio::spawn(async move {
            let (recv, send) = split(theirs);
            let _ = host.serve(who, send, recv, Arc::new(|_| None), &|| {}).await;
        });
        let (recv, send) = split(ours);
        (send, recv)
    }

    fn viewer(host: &Arc<Host>, who: &Person, fake: &Fake) -> (Arc<Controller>, tokio::task::JoinHandle<()>) {
        let controller = Arc::new(Controller::default());
        let (c, host, who, fake) = (controller.clone(), host.clone(), who.clone(), fake.clone());
        let task = tokio::spawn(async move {
            let connect = || async { Ok(open(&host, &who)) };
            let _ = c.run(connect, || Some(fake.clipboard("from the viewer")), |_| {}, &|| {}).await;
        });
        (controller, task)
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{what}");
    }

    /// Long enough for anything that is on its way to arrive.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn ask(controller: &Controller) {
        until("connected", || controller.connected.load(Relaxed)).await;
        controller.ask();
    }

    #[tokio::test]
    async fn the_host_decides_and_can_end_it() {
        let (local, remote) = (Fake::default(), Fake::default());
        let host = remote.host();
        let (viewer, _task) = viewer(&host, &Person::new("Anna", Policy::Ask), &local);
        ask(&viewer).await;
        until("asking", || !host.asking().is_empty()).await;
        viewer.send(Input::Key(30, true));
        settle().await;
        assert_eq!((viewer.phase(), host.active()), (Phase::Asking, None));
        assert!(remote.inputs().is_empty() && remote.written().is_empty());

        let (id, name) = host.asking().remove(0);
        assert_eq!(name, "Anna");
        host.answer(id, true);
        until("active", || viewer.phase() == Phase::Active).await;
        assert_eq!((host.active(), host.asking().len()), (Some("Anna".into()), 0));
        let held = [Input::Move(1, 2), Input::Key(29, true), Input::Key(46, true), Input::Button(0, true)];
        held.into_iter().for_each(|i| viewer.send(i));
        let ignored = [Input::Key(46, true), Input::Key(47, false), Input::Button(1, false)];
        ignored.into_iter().for_each(|i| viewer.send(i));
        until("inputs", || remote.inputs() == held).await;

        host.end();
        until("ended", || viewer.phase() == Phase::Off(Some(Reason::Ended))).await;
        assert_eq!(host.active(), None);
        let released = [Input::Button(0, false), Input::Key(46, false), Input::Key(29, false)];
        assert_eq!(remote.inputs()[4..], released);
        // Repeats and strange releases change nothing.
        assert_eq!(remote.inputs().len(), 7);
        viewer.send(Input::Move(9, 9));
        settle().await;
        assert_eq!(remote.inputs().len(), 7);
    }

    #[tokio::test]
    async fn accepting_on_its_own_stops_after_the_host_took_control_back() {
        let (local, remote) = (Fake::default(), Fake::default());
        let host = remote.host();
        let (viewer, _task) = viewer(&host, &Person::new("Anna", Policy::Accept), &local);
        ask(&viewer).await;
        until("active", || viewer.phase() == Phase::Active).await;
        viewer.stop();
        until("stopped", || viewer.phase() == Phase::Off(None) && host.active().is_none()).await;
        viewer.ask();
        until("active again", || viewer.phase() == Phase::Active).await;

        host.end();
        until("ended", || viewer.phase() == Phase::Off(Some(Reason::Ended))).await;
        viewer.ask();
        until("asking", || !host.asking().is_empty()).await;
        assert_eq!(host.active(), None);
        host.answer(host.asking()[0].0, true);
        until("allowed again", || viewer.phase() == Phase::Active).await;
        viewer.send(UNPLUG);
        until("unplugged", || viewer.phase() == Phase::Off(Some(Reason::Ended)) && host.active().is_none()).await;
    }

    #[tokio::test]
    async fn only_one_viewer_controls() {
        let (local, remote) = (Fake::default(), Fake::default());
        let host = remote.host();
        let join = |name, fake: Fake| viewer(&host, &Person::new(name, Policy::Ask), &fake);
        let (anna, task) = join("Anna", local.clone());
        let (ben, _task) = join("Ben", Fake::default());
        let (cleo, _task) = join("Cleo", Fake::default());
        ask(&anna).await;
        until("Anna asks", || host.asking().len() == 1).await;
        ask(&ben).await;
        until("Ben asks", || host.asking().len() == 2).await;
        host.answer(host.asking()[0].0, true);
        until("Anna", || anna.phase() == Phase::Active).await;
        until("Ben is too late", || ben.phase() == Phase::Off(Some(Reason::Busy))).await;
        ask(&cleo).await;
        until("Cleo is too late", || cleo.phase() == Phase::Off(Some(Reason::Busy))).await;

        // Losing the connection is enough to end it.
        anna.send(Input::Key(42, true));
        until("held", || !remote.inputs().is_empty()).await;
        task.abort();
        until("free", || host.active().is_none()).await;
        assert_eq!(remote.inputs(), [Input::Key(42, true), Input::Key(42, false)]);
        cleo.ask();
        until("Cleo asks", || host.asking().len() == 1).await;
        host.answer(host.asking()[0].0, false);
        until("refused", || cleo.phase() == Phase::Off(Some(Reason::Refused))).await;
    }

    #[tokio::test]
    async fn copied_text_travels_both_ways_without_echo() {
        let (local, remote) = (Fake::default(), Fake::default());
        let host = remote.host();
        let (viewer, _task) = viewer(&host, &Person::new("Anna", Policy::Accept), &local);
        ask(&viewer).await;
        until("old text", || remote.written() == ["from the viewer"]).await;
        remote.copy("from the host");
        until("host to viewer", || local.written() == ["from the host"]).await;
        local.copy("äöü\nsecond line");
        until("viewer to host", || remote.written().len() == 2).await;
        local.copy(&"x".repeat(MAX_TEXT + 1));
        settle().await;
        assert_eq!(remote.written(), ["from the viewer", "äöü\nsecond line"]);
        assert_eq!(local.written(), ["from the host"]);
        // The same text again after something else.
        remote.copy("from the host");
        until("again", || local.written().len() == 2).await;

        host.end();
        until("ended", || host.active().is_none()).await;
        settle().await;
        assert!(remote.copy.lock().unwrap().as_ref().unwrap().is_closed());
        assert!(local.copy.lock().unwrap().as_ref().unwrap().is_closed());
    }

    #[tokio::test]
    async fn a_viewer_cannot_break_the_rules() {
        let remote = Fake::default();
        let host = remote.host();
        let eve = Person::new("Eve", Policy::Ask);
        // Input before the host has agreed withdraws the request.
        let (mut send, mut recv) = open(&host, &eve);
        send.write_all(&HELLO).await.unwrap();
        until("asking", || !host.asking().is_empty()).await;
        Message::Input(Input::Button(0, true)).send(&mut send).await.unwrap();
        assert_eq!(Message::read(&mut recv).await.unwrap(), Message::Ended(Reason::Ended));
        assert!(host.asking().is_empty());

        eve.set(Policy::Accept);
        for broken in [&[1, BUTTONS, 1][..], &[3, 0, 0, 1], &[3, 0xff, 0xff, 1], &[4, 1, 0, 16, 0], &[5], &[99]] {
            let (mut send, mut recv) = open(&host, &eve);
            send.write_all(&HELLO).await.unwrap();
            assert_eq!(Message::read(&mut recv).await.unwrap(), Message::Granted);
            send.write_all(broken).await.unwrap();
            assert_eq!(Message::read(&mut recv).await.unwrap(), Message::Ended(Reason::Ended), "{broken:?}");
        }
        eve.set(Policy::Refuse);
        let (mut send, mut recv) = open(&host, &eve);
        send.write_all(&HELLO).await.unwrap();
        assert_eq!(Message::read(&mut recv).await.unwrap(), Message::Ended(Reason::Refused));
        assert!(remote.inputs().is_empty() && remote.written().is_empty());
    }

    #[tokio::test]
    async fn everybody_has_rights_of_their_own_and_can_lose_them() {
        let (local, remote) = (Fake::default(), Fake::default());
        let host = remote.host();
        let (anna, ben) = (Person::new("Anna", Policy::Accept), Person::new("Ben", Policy::Ask));
        let (annas, _task) = viewer(&host, &anna, &local);
        let (bens, _task) = viewer(&host, &ben, &Fake::default());
        ask(&bens).await;
        until("Ben asks", || host.asking().len() == 1).await;
        host.recheck();
        assert_eq!(host.asking().len(), 1);
        ben.set(Policy::Refuse);
        host.recheck();
        until("Ben is refused", || bens.phase() == Phase::Off(Some(Reason::Refused))).await;

        // Nobody has to agree here.
        ask(&annas).await;
        until("Anna", || annas.phase() == Phase::Active).await;
        annas.send(Input::Key(42, true));
        until("held", || !remote.inputs().is_empty()).await;
        host.recheck();
        settle().await;
        assert_eq!(host.active().as_deref(), Some("Anna"));
        anna.set(Policy::Refuse);
        host.recheck();
        until("Anna is out", || annas.phase() == Phase::Off(Some(Reason::Ended)) && host.active().is_none()).await;
        assert_eq!(remote.inputs(), [Input::Key(42, true), Input::Key(42, false)]);

        // Without a window nobody could end it, so nobody gets it.
        let unattended = Arc::new(Host::new(Box::new(|_| unreachable!())));
        let (mut send, mut recv) = open(&unattended, &Person::new("Cleo", Policy::Accept));
        send.write_all(&HELLO).await.unwrap();
        assert_eq!(Message::read(&mut recv).await.unwrap(), Message::Ended(Reason::Refused));
    }

    #[tokio::test]
    async fn input_belongs_to_the_picture_it_was_made_on() {
        let host = Host::new(Box::new(|target| {
            let input = Box::new(move |_| target().is_none());
            Box::pin(async move { Ok(Device { input, clipboard: None, repeats: false }) })
        }));
        host.attend();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let numbers = asked.clone();
        let pictures = Arc::new(move |number| {
            numbers.lock().unwrap().push(number);
            None
        });
        let (ours, theirs) = duplex(1024);
        let anna = Arc::new(Person::new("Anna", Policy::Accept));
        tokio::spawn(async move {
            let (recv, send) = split(theirs);
            host.serve(anna, send, recv, pictures, &|| {}).await
        });
        let (mut recv, mut send) = split(ours);
        send.write_all(&HELLO).await.unwrap();
        assert_eq!(Message::read(&mut recv).await.unwrap(), Message::Granted);
        let click = Input::Button(0, true);
        for input in
            [Input::Move(1, 1), Input::Picture(2), Input::Move(1, 1), click, Input::Picture(7), Input::Move(1, 1)]
        {
            Message::Input(input).send(&mut send).await.unwrap();
        }
        // 0 is the first one, whatever its number is.
        until("inputs", || *asked.lock().unwrap() == [0, 2, 2, 7]).await;
    }

    /// Never stops sending once it has started.
    struct Flood(Arc<AtomicBool>, usize);

    impl AsyncRead for Flood {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.1 >= HELLO.len() && !self.0.load(Relaxed) {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            while buf.remaining() > 0 {
                // After the greeting only zeros, which moves the pointer to 0, 0.
                buf.put_slice(&[HELLO.get(self.1).copied().unwrap_or(0)]);
                self.1 += 1;
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flood_of_input_cannot_keep_control() {
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = count.clone();
        let host = Host::new(Box::new(move |_| {
            let counter = counter.clone();
            let input = Box::new(move |_| counter.fetch_add(1, Relaxed) < u32::MAX);
            Box::pin(async move { Ok(Device { input, clipboard: None, repeats: false }) })
        }));
        host.attend();
        let host = Arc::new(host);
        let (ours, theirs) = duplex(1024);
        let granted = Arc::new(AtomicBool::new(false));
        let (server, flood) = (host.clone(), Flood(granted.clone(), 0));
        let eve = Arc::new(Person::new("Eve", Policy::Accept));
        tokio::spawn(async move { server.serve(eve, theirs, flood, Arc::new(|_| None), &|| {}).await });
        let mut answers = ours;
        assert_eq!(Message::read(&mut answers).await.unwrap(), Message::Granted);
        granted.store(true, Relaxed);
        until("flood", || count.load(Relaxed) > 10_000).await;
        host.end();
        until("ended", || host.active().is_none()).await;
        assert_eq!(Message::read(&mut answers).await.unwrap(), Message::Ended(Reason::Ended));
    }

    #[tokio::test]
    async fn messages_survive_the_trip() {
        let messages = [
            Message::Input(Input::Move(0, 65535)),
            Message::Input(Input::Button(4, false)),
            Message::Input(Input::Wheel(-120, 32)),
            Message::Input(Input::Key(MAX_KEY, true)),
            Message::Input(Input::Picture(255)),
            Message::Text("ä\n".into()),
            Message::Granted,
            Message::Ended(Reason::Unavailable),
        ];
        let mut bytes = Vec::new();
        messages.iter().for_each(|m| m.write_to(&mut bytes));
        let mut rest = &bytes[..];
        for message in &messages {
            assert_eq!(&Message::read(&mut rest).await.unwrap(), message);
        }
        assert!(rest.is_empty());
    }

    #[test]
    fn only_the_latest_position_waits() {
        let controller = Controller::default();
        controller.send(Input::Move(1, 1));
        assert!(controller.take_queue().is_empty());
        controller.pretend(Phase::Active);
        let press = Input::Button(0, true);
        let moves = [Input::Move(1, 1), Input::Move(2, 2), press, Input::Move(3, 3), Input::Move(4, 4)];
        moves.into_iter().for_each(|i| controller.send(i));
        assert_eq!(controller.take_queue(), [Input::Move(2, 2), press, Input::Move(4, 4)]);
    }
}
