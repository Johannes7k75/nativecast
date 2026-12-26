//! Which applications can be heard in the stream.

/// Entry that stands for every known Discord client.
pub const CHAT: &str = "Discord";

/// Parts of names that identify a Discord client.
const CHAT_APPS: [&str; 4] = ["discord", "vesktop", "legcord", "webrtc voiceengine"];

pub fn is_chat(identity: &str) -> bool {
    let identity = identity.to_lowercase();
    CHAT_APPS.iter().any(|a| identity.contains(a))
}

/// Applications are named like their executable, so a selection still fits
/// after they have been restarted.
#[derive(Clone, PartialEq, Debug)]
pub struct AudioSelection {
    pub enabled: bool,
    /// Only these applications, or all if empty.
    pub include: Vec<String>,
    /// Never these, even if they are included.
    pub exclude: Vec<String>,
}

impl Default for AudioSelection {
    /// Everything except Discord, so viewers do not hear themselves.
    fn default() -> Self {
        Self { exclude: vec![CHAT.into()], ..Self::everything() }
    }
}

impl AudioSelection {
    pub fn everything() -> Self {
        Self { enabled: true, include: Vec::new(), exclude: Vec::new() }
    }

    pub fn off() -> Self {
        Self { enabled: false, ..Self::everything() }
    }

    /// Whether an application belongs into the stream. `chat` marks Discord.
    pub fn wants(&self, name: &str, chat: bool) -> bool {
        let listed = |list: &[String]| list.iter().any(|entry| covers(entry, name, chat));
        if !self.enabled || listed(&self.exclude) {
            false
        } else if self.include.is_empty() {
            // Without a name nobody can tell whether it should be left out.
            !name.is_empty() || self.exclude.is_empty()
        } else {
            listed(&self.include)
        }
    }

    /// Moves an application to the included ones.
    pub fn add_include(&mut self, name: &str) {
        remove(&mut self.exclude, name);
        add(&mut self.include, name);
    }

    /// Moves an application to the excluded ones.
    pub fn add_exclude(&mut self, name: &str) {
        remove(&mut self.include, name);
        add(&mut self.exclude, name);
    }
}

fn covers(entry: &str, name: &str, chat: bool) -> bool {
    if entry.eq_ignore_ascii_case(CHAT) { chat } else { entry.eq_ignore_ascii_case(name) }
}

fn remove(list: &mut Vec<String>, name: &str) {
    list.retain(|e| !e.eq_ignore_ascii_case(name.trim()));
}

fn add(list: &mut Vec<String>, name: &str) {
    let name = name.trim();
    if !name.is_empty() && !list.iter().any(|e| e.eq_ignore_ascii_case(name)) {
        list.push(name.to_owned());
    }
}

/// Sorted names for the menu, with all Discord clients as one entry.
pub fn menu(apps: impl IntoIterator<Item = (String, bool)>) -> Vec<String> {
    let mut names: Vec<_> = apps.into_iter().map(|(name, chat)| if chat { CHAT.into() } else { name }).collect();
    names.retain(|n: &String| !n.is_empty());
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(include: &[&str], exclude: &[&str]) -> AudioSelection {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        AudioSelection { enabled: true, include: list(include), exclude: list(exclude) }
    }

    #[test]
    fn several_apps_can_be_included_or_left_out() {
        let s = selection(&["firefox", "mpv"], &[]);
        assert!(s.wants("Firefox", false) && s.wants("mpv", false));
        assert!(!s.wants("ytm-rs", false) && !s.wants("vesktop", true) && !s.wants("", false));

        let s = selection(&[], &["Discord", "ytm-rs"]);
        assert!(s.wants("Firefox", false));
        assert!(!s.wants("ytm-rs", false) && !s.wants("vesktop", true));
        assert!(!s.wants("", false), "unknown applications might be excluded ones");
        assert!(AudioSelection::everything().wants("", false));
    }

    #[test]
    fn exclusion_wins_and_off_means_silence() {
        assert!(!selection(&["firefox"], &["Firefox"]).wants("firefox", false));
        assert!(!AudioSelection { enabled: false, ..selection(&["firefox"], &[]) }.wants("firefox", false));
    }

    #[test]
    fn discord_is_one_entry_for_all_clients() {
        assert!(is_chat("Vesktop") && is_chat("discord-phoenix") && is_chat("WEBRTC VoiceEngine") && !is_chat("mpv"));
        let apps = [("mpv", false), ("vesktop", true), ("Discord", true), ("", false), ("MPV", false)];
        assert_eq!(menu(apps.map(|(n, c)| (n.to_owned(), c))), ["Discord", "mpv"]);
        assert!(selection(&["Discord"], &[]).wants("vesktop", true));
    }

    #[test]
    fn an_app_is_only_in_one_list() {
        let mut s = AudioSelection::default();
        s.add_include("discord ");
        assert_eq!((s.include.len(), s.exclude.len()), (1, 0));
        s.add_exclude("Discord");
        s.add_exclude(" ");
        assert_eq!((s.include.len(), s.exclude.len()), (0, 1));
    }
}
