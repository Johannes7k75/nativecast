//! Everybody who may watch has a code of their own. What it allows is up to the
//! host, who can change that at any time, also while the code is in use.

use crate::{
    config::{Config, from_hex, to_hex},
    net::{CLOSE_DENIED, CLOSE_PAUSED},
    profile::unique_name,
    proto::Token,
    remote::{Asker, Policy},
};
use iroh::{EndpointId, SecretKey, endpoint::VarInt};
use std::sync::{Arc, Mutex};

/// The code that everybody had in common up to version 0.3.
pub const SHARED: &str = "Alter gemeinsamer Code";
const GUESTS: &str = "Gäste";

#[derive(Clone, PartialEq, Debug)]
pub struct Friend {
    pub name: String,
    /// The secret part of the code.
    pub token: Token,
    /// May watch. Otherwise their program waits until they may again.
    pub watch: bool,
    /// Gets only the first one of several pictures.
    pub first_only: bool,
    /// What happens when they ask for control.
    pub control: Policy,
    /// Asks the host before a new device may watch with this code.
    pub ask: bool,
    /// Those that may always watch.
    pub devices: Vec<EndpointId>,
    /// Never saved, so the code ends with the program. For several people at once.
    pub temporary: bool,
}

impl Friend {
    pub fn new(name: String) -> Self {
        Self {
            name,
            token: new_token(),
            watch: true,
            first_only: false,
            control: Policy::Ask,
            ask: false,
            devices: Vec::new(),
            temporary: false,
        }
    }

    /// A code for everybody it is sent to, until the program ends.
    pub fn temporary(friends: &[Friend]) -> Self {
        let names = (1..).map(|i| if i == 1 { GUESTS.to_owned() } else { format!("{GUESTS} {i}") });
        let name = names.map(|n| check_name(friends, &n, None)).find_map(Result::ok).unwrap();
        Self { temporary: true, ..Self::new(name) }
    }

    /// Makes the code that is known so far worthless.
    pub fn renew(&mut self) {
        self.token = new_token();
    }
}

fn new_token() -> Token {
    SecretKey::generate().to_bytes()[..16].try_into().unwrap()
}

const PREFIX: &str = "friend";
/// Shares the prefix, so that both are always replaced together.
const COUNT: &str = "friends";

/// Returns nothing if there has never been a list.
pub fn load(cfg: &Config) -> Option<Vec<Friend>> {
    let read = |i: u32| {
        let get = |field: &str| cfg.get(&format!("{PREFIX}{i}.{field}"));
        Some(Friend {
            name: get("name")?.to_owned(),
            token: from_hex(get("token")?)?.try_into().ok()?,
            watch: get("watch") != Some("0"),
            first_only: get("pictures") == Some("first"),
            control: match get("control") {
                Some("always") => Policy::Accept,
                Some("never") => Policy::Refuse,
                _ => Policy::Ask,
            },
            ask: get("ask") == Some("1"),
            devices: get("devices").unwrap_or_default().split(' ').filter_map(|id| id.parse().ok()).collect(),
            temporary: false,
        })
    };
    Some((0..cfg.get_num(COUNT)?.min(1000)).filter_map(read).collect())
}

pub fn save(cfg: &mut Config, friends: &[Friend]) {
    let friends: Vec<_> = friends.iter().filter(|f| !f.temporary).collect();
    let fields = friends.iter().enumerate().flat_map(|(i, f)| {
        let control = match f.control {
            Policy::Accept => "always",
            Policy::Refuse => "never",
            Policy::Ask => "ask",
        };
        [
            ("name", f.name.clone()),
            ("token", to_hex(&f.token)),
            ("watch", (f.watch as u8).to_string()),
            ("pictures", if f.first_only { "first" } else { "all" }.to_owned()),
            ("control", control.to_owned()),
            ("ask", (f.ask as u8).to_string()),
            ("devices", f.devices.iter().map(EndpointId::to_string).collect::<Vec<_>>().join(" ")),
        ]
        .map(|(field, value)| (format!("{PREFIX}{i}.{field}"), value))
    });
    cfg.replace(PREFIX, fields.chain([(COUNT.to_owned(), friends.len().to_string())]));
}

/// The name as it will be stored, or why it cannot be used. `current` belongs to
/// the friend who is being renamed.
pub fn check_name(friends: &[Friend], name: &str, current: Option<Token>) -> Result<String, &'static str> {
    let current = current.and_then(|t| friends.iter().position(|f| f.token == t));
    unique_name(friends.iter().map(|f| f.name.as_str()), name, current)
}

/// The list, shared between the window and the network.
#[derive(Default)]
pub struct Friends(Mutex<Vec<Friend>>);

impl Friends {
    pub fn new(list: Vec<Friend>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(list)))
    }

    pub fn list(&self) -> Vec<Friend> {
        self.0.lock().unwrap().clone()
    }

    /// Those who are connected have to be checked again afterwards, see `Node::recheck`.
    pub fn set(&self, list: Vec<Friend>) {
        *self.0.lock().unwrap() = list;
    }

    fn find(&self, token: &Token) -> Option<Friend> {
        self.0.lock().unwrap().iter().find(|f| f.token == *token).cloned()
    }

    /// Lets somebody in who has shown a code. `name` is how they call themselves.
    pub fn guest(self: &Arc<Self>, token: Token, name: String) -> Option<Guest> {
        self.find(&token)?;
        Some(Guest { friends: self.clone(), token, name: Arc::new(Mutex::new(name)) })
    }
}

/// Somebody who uses a code.
#[derive(Clone)]
pub struct Guest {
    friends: Arc<Friends>,
    pub token: Token,
    name: Arc<Mutex<String>>,
}

impl Guest {
    /// Changes how they call themselves.
    pub fn rename(&self, name: String) {
        *self.name.lock().unwrap() = name;
    }

    /// Why they have to leave, if they do.
    pub fn refusal(&self) -> Option<VarInt> {
        match self.friends.find(&self.token) {
            None => Some(CLOSE_DENIED),
            Some(f) => (!f.watch).then_some(CLOSE_PAUSED),
        }
    }

    /// Whether the host wants to be asked about this device.
    pub fn is_new(&self, device: EndpointId) -> bool {
        self.friends.find(&self.token).is_none_or(|f| f.ask && !f.devices.contains(&device))
    }

    /// Whether nothing about this code is remembered.
    pub fn is_temporary(&self) -> bool {
        self.friends.find(&self.token).is_none_or(|f| f.temporary)
    }

    /// Whether they get only the first one of several pictures.
    pub fn first_only(&self) -> bool {
        self.friends.find(&self.token).is_none_or(|f| f.first_only)
    }
}

impl Asker for Guest {
    /// Everybody can call themselves anything, so the name in the list comes first.
    fn name(&self) -> String {
        let own = self.name.lock().unwrap().trim().to_owned();
        match self.friends.find(&self.token) {
            Some(f) if f.name == SHARED && own.is_empty() => "Gast (alter Code)".into(),
            Some(f) if f.name == SHARED => format!("{own} (alter Code)"),
            Some(f) if f.temporary && own.is_empty() => "Gast".into(),
            Some(f) if f.temporary => format!("{own} (Gast)"),
            Some(f) if own.is_empty() || own.to_lowercase() == f.name.to_lowercase() => f.name,
            Some(f) => format!("{} („{own}“)", f.name),
            None => own,
        }
    }

    fn policy(&self) -> Policy {
        self.friends.find(&self.token).map_or(Policy::Refuse, |f| f.control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_survives_saving() {
        let mut cfg = Config::in_memory();
        assert_eq!(load(&cfg), None);
        save(&mut cfg, &[]);
        assert_eq!(load(&cfg), Some(vec![]));

        let mut all = vec![Friend::new("Anna".into()), Friend::new("Ben = 2".into())];
        (all[1].watch, all[1].control) = (false, Policy::Accept);
        (all[1].ask, all[1].devices) = (true, vec![SecretKey::generate().public(), SecretKey::generate().public()]);
        save(&mut cfg, &all);
        assert_eq!(load(&cfg).unwrap(), all);
        assert_ne!(all[0].token, all[1].token);
        let removed = all.remove(0);
        all[0].control = Policy::Refuse;
        save(&mut cfg, &all);
        assert_eq!(load(&cfg).unwrap(), all);
        assert!(!cfg.get("friend0.token").unwrap().contains(&to_hex(&removed.token)));
        assert_eq!(cfg.get("friend1.name"), None);

        // Somebody has edited the file.
        cfg.set("friend0.token", "abc");
        assert_eq!(load(&cfg), Some(vec![]));
    }

    #[test]
    fn a_code_says_who_it_is_and_what_they_may_do() {
        let friends = Friends::new(vec![Friend::new("Anna".into())]);
        let token = friends.list()[0].token;
        assert!(friends.guest([0; 16], "Eve".into()).is_none());
        let guest = friends.guest(token, "anna".into()).unwrap();
        assert_eq!((guest.name().as_str(), guest.policy(), guest.refusal()), ("Anna", Policy::Ask, None));
        // Nobody can pass as somebody else.
        guest.rename("Ben".into());
        assert_eq!(guest.name(), "Anna („Ben“)");
        guest.rename(" ".into());
        assert_eq!(guest.name(), "Anna");

        let change = |f: &dyn Fn(&mut Friend)| {
            let mut list = friends.list();
            f(&mut list[0]);
            friends.set(list);
        };
        change(&|f| (f.watch, f.control) = (false, Policy::Accept));
        assert_eq!((guest.policy(), guest.refusal()), (Policy::Accept, Some(CLOSE_PAUSED)));
        change(&|f| (f.name, f.watch) = (SHARED.into(), true));
        guest.rename("Kim".into());
        assert_eq!((guest.name().as_str(), guest.refusal()), ("Kim (alter Code)", None));
        guest.rename(String::new());
        assert_eq!(guest.name(), "Gast (alter Code)");
        change(&Friend::renew);
        assert_eq!((guest.policy(), guest.refusal()), (Policy::Refuse, Some(CLOSE_DENIED)));
        assert!(friends.guest(token, String::new()).is_none());
    }

    #[test]
    fn temporary_codes_are_never_saved() {
        let mut all = vec![Friend::new("gäste".into())];
        all.insert(0, Friend::temporary(&all));
        all.push(Friend::new("Anna".into()));
        assert_eq!(all[0].name, "Gäste 2");
        let mut cfg = Config::in_memory();
        save(&mut cfg, &all);
        assert_eq!(load(&cfg).unwrap(), all[1..]);
        let friends = Friends::new(all.clone());
        // Several people have it, so everyone goes by their own name.
        let guest = friends.guest(all[0].token, "Kim".into()).unwrap();
        assert_eq!((guest.name().as_str(), guest.refusal(), guest.policy()), ("Kim (Gast)", None, Policy::Ask));
        guest.rename(String::new());
        assert_eq!(guest.name(), "Gast");
        friends.set(all[1..].to_vec());
        assert_eq!(guest.refusal(), Some(CLOSE_DENIED));
    }

    #[test]
    fn names_are_unique() {
        let all = [Friend::new("Anna".into()), Friend::new("Ben".into())];
        assert_eq!(check_name(&all, " Kim  K. ", None).unwrap(), "Kim K.");
        assert!(check_name(&all, "ben", None).is_err() && check_name(&all, "", None).is_err());
        assert!(check_name(&all, "ANNA", Some(all[0].token)).is_ok());
    }
}
