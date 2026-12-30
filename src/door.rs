//! Asks the host before a device that is new may watch with a friend's code, if
//! the host wants that for this friend. A device is recognized by its key. Names
//! prove nothing, because viewers choose them.

use crate::{
    friends::{Friends, Guest},
    proto::Token,
    remote::Asker,
};
use iroh::{EndpointId, SecretKey};
use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
};
use tokio::sync::oneshot;

/// More questions at once would only bury the host.
const MAX_ASKING: usize = 8;
/// Far more than there are viewers who change to the relay at the same time.
const MAX_PASSES: usize = 256;

/// Somebody who waits for an answer.
#[derive(Clone)]
pub struct Visitor {
    pub guest: Guest,
    pub id: EndpointId,
    /// Browsers have a new key each time the page is loaded.
    pub browser: bool,
}

impl Visitor {
    pub fn name(&self) -> String {
        self.guest.name()
    }

    fn key(&self) -> (Token, EndpointId) {
        (self.guest.token, self.id)
    }
}

struct Asking {
    serial: u32,
    visitor: Visitor,
    answer: oneshot::Sender<bool>,
}

#[derive(Default)]
struct State {
    /// Without a window nobody can answer.
    unattended: bool,
    ended: bool,
    serial: u32,
    asking: Vec<Asking>,
    admitted: HashSet<(Token, EndpointId)>,
    refused: HashSet<(Token, EndpointId)>,
    /// Stand for the code of somebody who is already in.
    passes: VecDeque<(Token, Token)>,
}

/// The door of one stream. Its answers are forgotten when the stream ends.
#[derive(Default)]
pub struct Door {
    state: Mutex<State>,
}

impl Door {
    pub fn unattended(&self) {
        self.state.lock().unwrap().unattended = true;
    }

    /// Returns once it is clear whether the device may watch.
    pub async fn enter(&self, visitor: Visitor, repaint: impl Fn()) -> bool {
        let (serial, answer) = {
            let state = &mut *self.state.lock().unwrap();
            let key = visitor.key();
            if state.ended {
                return false;
            }
            if !visitor.guest.is_new(visitor.id) || state.admitted.contains(&key) {
                // Stays in for this stream, also if the host wants to be asked later.
                state.refused.remove(&key);
                state.admitted.insert(key);
                return true;
            }
            if state.refused.contains(&key) || state.unattended || state.asking.len() >= MAX_ASKING {
                return false;
            }
            let (tx, rx) = oneshot::channel();
            state.serial += 1;
            state.asking.push(Asking { serial: state.serial, visitor, answer: tx });
            (state.serial, rx)
        };
        // Also takes the question back when the viewer gives up.
        let _waiting = Waiting { door: self, serial, repaint: &repaint };
        repaint();
        answer.await.unwrap_or(false)
    }

    /// Everybody who waits for an answer, each device once.
    pub fn asking(&self) -> Vec<Visitor> {
        let mut list: Vec<Visitor> = Vec::new();
        for a in &self.state.lock().unwrap().asking {
            if !list.iter().any(|v| v.key() == a.visitor.key()) {
                list.push(a.visitor.clone());
            }
        }
        list
    }

    /// Holds for the rest of the stream.
    pub fn answer(&self, visitor: &Visitor, admit: bool) {
        let state = &mut *self.state.lock().unwrap();
        let list = if admit { &mut state.admitted } else { &mut state.refused };
        list.insert(visitor.key());
        settle(state, |v| (v.key() == visitor.key()).then_some(admit));
    }

    /// Has to be called after a change in the list of friends.
    pub fn recheck(&self) {
        settle(&mut self.state.lock().unwrap(), |v| match v.guest.refusal() {
            Some(_) => Some(false),
            None => (!v.guest.is_new(v.id)).then_some(true),
        });
    }

    /// Lets somebody who is in come back once from another address, where they look
    /// like a different device.
    pub fn issue_pass(&self, token: Token) -> Token {
        let pass: Token = SecretKey::generate().to_bytes()[..16].try_into().unwrap();
        let passes = &mut self.state.lock().unwrap().passes;
        passes.push_back((pass, token));
        if passes.len() > MAX_PASSES {
            passes.pop_front();
        }
        pass
    }

    /// Returns the code a pass stands for, and lets the device in.
    pub fn redeem(&self, pass: &Token, id: EndpointId) -> Option<Token> {
        let state = &mut *self.state.lock().unwrap();
        let place = state.passes.iter().position(|(p, _)| p == pass)?;
        let (_, token) = state.passes.remove(place)?;
        state.admitted.insert((token, id));
        Some(token)
    }

    pub fn end(&self) {
        let state = &mut *self.state.lock().unwrap();
        state.ended = true;
        state.passes.clear();
        settle(state, |_| Some(false));
    }

    /// Shows a question without a network.
    #[cfg(test)]
    pub fn pretend(&self, visitor: Visitor) -> oneshot::Receiver<bool> {
        let (answer, rx) = oneshot::channel();
        self.state.lock().unwrap().asking.push(Asking { serial: 0, visitor, answer });
        rx
    }
}

fn settle(state: &mut State, answer: impl Fn(&Visitor) -> Option<bool>) {
    for a in state.asking.extract_if(.., |a| answer(&a.visitor).is_some()) {
        let _ = a.answer.send(answer(&a.visitor).unwrap_or(false));
    }
}

struct Waiting<'a, F: Fn()> {
    door: &'a Door,
    serial: u32,
    repaint: &'a F,
}

impl<F: Fn()> Drop for Waiting<'_, F> {
    fn drop(&mut self) {
        self.door.state.lock().unwrap().asking.retain(|a| a.serial != self.serial);
        (self.repaint)();
    }
}

/// Remembers a device, so that it never has to ask again.
pub fn remember(friends: &Friends, visitor: &Visitor) {
    let mut list = friends.list();
    if let Some(f) = list.iter_mut().find(|f| f.token == visitor.guest.token)
        && !f.devices.contains(&visitor.id)
    {
        f.devices.push(visitor.id);
    }
    friends.set(list);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::friends::Friend;
    use std::{sync::Arc, task::Poll};

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    #[test]
    fn only_new_devices_have_to_ask() {
        let rt = crate::runtime();
        let mut anna = Friend::new("Anna".into());
        let token = anna.token;
        let friends = Friends::new(vec![anna.clone()]);
        let visitor = |id| Visitor { guest: friends.guest(token, "Anna".into()).unwrap(), id, browser: false };
        let [pc, laptop, stranger] = [id(), id(), id()];
        rt.block_on(async {
            let door = Door::default();
            // Nobody has to, unless the host wants it.
            assert!(door.enter(visitor(pc), || {}).await);
            anna.ask = true;
            friends.set(vec![anna.clone()]);
            // Whoever was in may come back.
            assert!(door.enter(visitor(pc), || {}).await && door.asking().is_empty());

            for (device, admit) in [(laptop, true), (stranger, false)] {
                let mut first = std::pin::pin!(door.enter(visitor(device), || {}));
                let mut second = std::pin::pin!(door.enter(visitor(device), || {}));
                assert!(futures_poll(first.as_mut()).await.is_pending());
                assert!(futures_poll(second.as_mut()).await.is_pending());
                assert_eq!(door.asking().len(), 1, "one question per device");
                door.answer(&door.asking()[0], admit);
                assert!(first.await == admit && second.await == admit);
                assert!(door.enter(visitor(device), || {}).await == admit && door.asking().is_empty());
            }

            // The next stream only knows those who were remembered.
            remember(&friends, &visitor(laptop));
            let door = Door::default();
            assert!(door.enter(visitor(laptop), || {}).await);
            {
                let mut asking = std::pin::pin!(door.enter(visitor(pc), || {}));
                assert!(futures_poll(asking.as_mut()).await.is_pending());
            }
            assert!(door.asking().is_empty(), "gave up");

            // Changes in the list answer questions as well.
            let mut asking = std::pin::pin!(door.enter(visitor(pc), || {}));
            assert!(futures_poll(asking.as_mut()).await.is_pending());
            friends.set(vec![]);
            door.recheck();
            assert!(!asking.await);

            friends.set(vec![anna.clone()]);
            let mut asking = std::pin::pin!(door.enter(visitor(pc), || {}));
            assert!(futures_poll(asking.as_mut()).await.is_pending());
            door.end();
            assert!(!asking.await && !door.enter(visitor(laptop), || {}).await);

            let door = Door::default();
            door.unattended();
            assert!(!door.enter(visitor(pc), || {}).await);
        });
    }

    #[test]
    fn a_pass_works_once() {
        let friends = Friends::new(vec![Friend { ask: true, ..Friend::new("Anna".into()) }]);
        let token = friends.list()[0].token;
        let (door, device) = (Door::default(), id());
        let pass = door.issue_pass(token);
        assert_eq!(door.redeem(&token, device), None);
        assert_eq!(door.redeem(&pass, device), Some(token));
        assert_eq!(door.redeem(&pass, id()), None);
        let guest = friends.guest(token, String::new()).unwrap();
        let rt = crate::runtime();
        assert!(rt.block_on(door.enter(Visitor { guest, id: device, browser: false }, || {})));
        let _: Arc<Friends> = friends;
    }

    async fn futures_poll<T>(mut f: std::pin::Pin<&mut impl Future<Output = T>>) -> Poll<T> {
        std::future::poll_fn(|cx| Poll::Ready(f.as_mut().poll(cx))).await
    }
}
