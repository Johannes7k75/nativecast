//! Named sets of share settings that the user creates.

use crate::{
    audio_select::{AudioSelection, Mode},
    config::Config,
    share::{FPS, MBIT, check_height},
};

#[derive(Clone, PartialEq, Debug)]
pub struct Profile {
    pub name: String,
    /// What to show. Windows: a `Source::key`. Linux: the portal's restore
    /// token, which changes with every use. Empty if nothing is remembered.
    pub source: String,
    pub audio: AudioSelection,
    pub fps: u32,
    pub mbit: u32,
    /// Largest height that is transmitted, 0 for the original size.
    pub height: u32,
}

const PREFIX: &str = "profile";
/// Cannot be typed into a name.
const SEPARATOR: char = '\t';

pub fn load(cfg: &Config) -> Vec<Profile> {
    let list = |s: &str| s.split(SEPARATOR).filter(|n| !n.is_empty()).map(str::to_owned).collect();
    let read = |i: usize| {
        let get = |field: &str| cfg.get(&format!("{PREFIX}{i}.{field}"));
        let number = |field, default| get(field).and_then(|v| v.parse().ok()).unwrap_or(default);
        Some(Profile {
            name: get("name")?.to_owned(),
            source: get("source").unwrap_or_default().to_owned(),
            audio: AudioSelection {
                mode: match get("audio") {
                    Some("off") => Mode::Off,
                    Some("only") => Mode::Only,
                    _ => Mode::System,
                },
                include: list(get("include").unwrap_or_default()),
                exclude: list(get("exclude").unwrap_or_default()),
            },
            fps: number("fps", 60).clamp(*FPS.start(), *FPS.end()),
            mbit: number("mbit", 15).clamp(*MBIT.start(), *MBIT.end()),
            height: check_height(number("height", 0)),
        })
    };
    (0..).map_while(read).collect()
}

pub fn save(cfg: &mut Config, profiles: &[Profile]) {
    let entries = profiles.iter().enumerate().flat_map(|(i, p)| {
        let list = |names: &[String]| names.join(&SEPARATOR.to_string());
        [
            ("name", p.name.clone()),
            ("source", p.source.clone()),
            (
                "audio",
                match p.audio.mode {
                    Mode::System => "system".into(),
                    Mode::Only => "only".into(),
                    Mode::Off => "off".into(),
                },
            ),
            ("include", list(&p.audio.include)),
            ("exclude", list(&p.audio.exclude)),
            ("fps", p.fps.to_string()),
            ("mbit", p.mbit.to_string()),
            ("height", p.height.to_string()),
        ]
        .map(|(field, value)| (format!("{PREFIX}{i}.{field}"), value))
    });
    cfg.replace(PREFIX, entries);
}

/// Remembers a new source for one profile, if it still exists.
#[cfg_attr(windows, allow(dead_code))]
pub fn set_source(cfg: &mut Config, name: &str, source: String) {
    let mut profiles = load(cfg);
    if let Some(i) = find(&profiles, name) {
        profiles[i].source = source;
        save(cfg, &profiles);
    }
}

pub fn find(profiles: &[Profile], name: &str) -> Option<usize> {
    profiles.iter().position(|p| p.name.to_lowercase() == name.trim().to_lowercase())
}

/// The name as it will be stored, or why it cannot be used. `current` is the
/// profile that is being renamed.
pub fn check_name(profiles: &[Profile], name: &str, current: Option<usize>) -> Result<String, &'static str> {
    unique_name(profiles.iter().map(|p| p.name.as_str()), name, current)
}

/// The same for any list of names. `current` is the place of the one that may stay.
pub fn unique_name<'a>(
    mut taken: impl Iterator<Item = &'a str>,
    name: &str,
    current: Option<usize>,
) -> Result<String, &'static str> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    match taken.position(|n| n.to_lowercase() == name.to_lowercase()) {
        _ if name.is_empty() => Err("Bitte einen Namen eingeben"),
        Some(i) if Some(i) != current => Err("Diesen Namen gibt es schon"),
        _ => Ok(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str) -> Profile {
        Profile {
            name: name.into(),
            source: "a=b".into(),
            audio: AudioSelection::default(),
            fps: 60,
            mbit: 15,
            height: 0,
        }
    }

    #[test]
    fn profiles_survive_saving_and_deleted_ones_are_gone() {
        let mut cfg = Config::in_memory();
        cfg.set("fps", 30);
        assert!(load(&cfg).is_empty());
        let mut custom = profile("Mit = Zeichen");
        custom.audio.include = vec!["firefox".into(), "Mein Spiel, Teil 2".into()];
        custom.audio.mode = Mode::Only;
        custom.fps = 144;
        custom.height = 1080;
        let mut all = vec![profile("Eins"), custom];
        save(&mut cfg, &all);
        assert_eq!(load(&cfg), all);
        all.remove(0);
        save(&mut cfg, &all);
        assert_eq!(load(&cfg), all);
        assert_eq!(cfg.get("fps"), Some("30"));
    }

    #[test]
    fn broken_numbers_are_corrected() {
        let mut cfg = Config::in_memory();
        cfg.set("profile0.name", "x");
        cfg.set("profile0.fps", 0);
        cfg.set("profile0.mbit", "viel");
        assert_eq!((load(&cfg)[0].fps, load(&cfg)[0].mbit), (*FPS.start(), 15));
    }

    #[test]
    fn names_are_unique_and_not_empty() {
        let all = [profile("Eins"), profile("Zwei")];
        assert_eq!(check_name(&all, "  Drei  mal ", None).unwrap(), "Drei mal");
        assert!(check_name(&all, " ", None).is_err());
        assert!(check_name(&all, "eins", None).is_err());
        assert!(check_name(&all, "eins", Some(0)).is_ok());
    }
}
