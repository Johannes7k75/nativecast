//! An entry in the application menu, only written when the user asks for it. It
//! also makes links to streams open here.
//! On Wayland it is also where the window gets its icon from: the desktop looks
//! for a file with the name of our app ID.

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const ICON: &str = include_str!("../../../assets/icon.svg");
/// Tells our file from one that somebody wrote.
const MARK: &str = "X-Nativecast-Generated=true";

/// What the application menu starts.
#[derive(Debug, PartialEq)]
pub enum Installed {
    /// This copy.
    This,
    /// Another copy, which may be gone.
    Other,
    /// Something that is not from us, for example a package.
    Foreign,
    No,
}

pub fn installed() -> Installed {
    let (Ok(data), Ok(program)) = (data_dir(), std::env::current_exe()) else { return Installed::Foreign };
    match state(&data, &program) {
        Installed::No if in_system_menu() => Installed::Foreign,
        state => state,
    }
}

fn in_system_menu() -> bool {
    let dirs = std::env::var_os("XDG_DATA_DIRS").filter(|d| !d.is_empty());
    let dirs = dirs.unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::env::split_paths(&dirs).any(|d| paths(&d)[0].exists())
}

fn state(data: &Path, program: &Path) -> Installed {
    let [entry, icon] = paths(data);
    let same = || Some(exec(&fs::read_to_string(&entry).ok()?)? == exec(&entry_text(program, &icon).ok()?)?);
    match is_ours(&entry) {
        Ok(true) if same() == Some(true) => Installed::This,
        Ok(true) => Installed::Other,
        Ok(false) => Installed::No,
        Err(_) => Installed::Foreign,
    }
}

/// What an entry starts. Version 0.5.0 did not hand over links yet.
fn exec(text: &str) -> Option<&str> {
    let line = text.lines().find_map(|l| l.strip_prefix("Exec="))?;
    Some(line.strip_suffix(" %u").unwrap_or(line))
}

/// Brings the entry for this copy up to date, for example after an update. Never
/// adds one.
pub fn renew_registration() {
    let (Ok(data), Ok(program)) = (data_dir(), std::env::current_exe()) else { return };
    match renew(&data, &program) {
        Ok(true) => refresh(&data),
        Ok(false) => {}
        Err(e) => eprintln!("Eintrag im Startmenü: {e:#}"),
    }
}

fn renew(data: &Path, program: &Path) -> Result<bool> {
    let [entry, icon] = paths(data);
    if state(data, program) != Installed::This {
        return Ok(false);
    }
    let current = |path: &Path, content: &str| fs::read_to_string(path).is_ok_and(|text| text == content);
    if current(&entry, &entry_text(program, &icon)?) && current(&icon, ICON) {
        return Ok(false);
    }
    add(data, program)?;
    Ok(true)
}

/// Adds this copy to the application menu and returns where it is. Unlike on
/// Windows it stays there, because packages and updates expect it in its place.
pub fn install() -> Result<PathBuf> {
    let program = std::env::current_exe().context("Eigener Pfad unbekannt")?;
    let data = data_dir()?;
    add(&data, &program)?;
    refresh(&data);
    Ok(program)
}

pub fn uninstall(quiet: bool) -> Result<()> {
    let data = data_dir()?;
    let removed = remove(&data)?;
    refresh(&data);
    if !quiet {
        println!("{}", if removed { "Eintrag und Icon entfernt" } else { "Es gibt keinen Eintrag" });
    }
    Ok(())
}

/// Many programs look in a cache for what opens a link. KDE does not need this.
fn refresh(data: &Path) {
    let _ = std::process::Command::new("update-desktop-database").arg(data.join("applications")).output();
}

fn data_dir() -> Result<PathBuf> {
    // Relative paths are invalid there and have to be ignored.
    let dir = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|d| d.is_absolute());
    dir.or_else(|| std::env::home_dir().map(|h| h.join(".local/share"))).context("Kein Benutzerordner")
}

fn paths(data: &Path) -> [PathBuf; 2] {
    // The name has to match the app ID exactly, see `ui::run`.
    [data.join("applications/nativecast.desktop"), data.join("icons/hicolor/scalable/apps/nativecast.svg")]
}

fn add(data: &Path, program: &Path) -> Result<[PathBuf; 2]> {
    let [entry, icon] = paths(data);
    // Before writing anything.
    is_ours(&entry)?;
    let text = entry_text(program, &icon)?;
    for (path, content) in [(&icon, ICON), (&entry, &text)] {
        let write = || {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, content)
        };
        write().with_context(|| format!("{} lässt sich nicht schreiben", path.display()))?;
    }
    Ok([entry, icon])
}

/// Returns whether there was something to remove.
fn remove(data: &Path) -> Result<bool> {
    let [entry, icon] = paths(data);
    if !is_ours(&entry)? {
        return Ok(false);
    }
    // The entry goes last. If something fails, another attempt still finds it.
    for path in [icon, entry] {
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("{} lässt sich nicht löschen", path.display()));
            }
            _ => {}
        }
    }
    Ok(true)
}

/// Whether there is an entry. Fails if it is not from us.
fn is_ours(entry: &Path) -> Result<bool> {
    let text = match fs::read(entry) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("{} lässt sich nicht lesen", entry.display())),
    };
    let ours = String::from_utf8_lossy(&text).lines().any(|l| l == MARK);
    ensure!(ours, "{} stammt nicht von diesem Befehl und bleibt unverändert", entry.display());
    Ok(true)
}

fn entry_text(program: &Path, icon: &Path) -> Result<String> {
    // The whole path, because running desktops do not notice new icon folders.
    let icon = value(icon)?;
    let program = value(&PathBuf::from(argument(program)?))?;
    Ok(format!(
        "[Desktop Entry]
Type=Application
Name=nativecast
Comment=Bildschirm mit Freunden teilen
Exec={program} %u
Icon={icon}
Categories=Network;
MimeType=x-scheme-handler/nativecast;
StartupNotify=true
StartupWMClass=nativecast
{MARK}
"
    ))
}

/// Quotes a program for `Exec`.
fn argument(path: &Path) -> Result<String> {
    let mut quoted = String::from("\"");
    for c in path.to_str().context("Der Pfad enthält ungültige Zeichen")?.chars() {
        match c {
            '"' | '`' | '$' | '\\' => quoted.extend(['\\', c]),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    Ok(quoted + "\"")
}

/// Escapes a value, which happens on top of the quotes.
fn value(path: &Path) -> Result<String> {
    let text = path.to_str().context("Der Pfad enthält ungültige Zeichen")?;
    ensure!(!text.contains(char::is_control), "Der Pfad enthält ungültige Zeichen");
    Ok(text.replace('\\', r"\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nativecast-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_entry_can_be_renewed_and_removed() {
        let dir = Dir::new("entry");
        assert!(!remove(&dir.0).unwrap());
        add(&dir.0, Path::new("/old/nativecast")).unwrap();
        let [entry, icon] = add(&dir.0, Path::new("/new/nativecast")).unwrap();
        let text = fs::read_to_string(&entry).unwrap();
        assert!(text.contains("\nExec=\"/new/nativecast\" %u\n") && !text.contains("/old/"));
        assert!(text.contains(&format!("\nIcon={}\n", icon.display())));
        assert_eq!(fs::read_to_string(&icon).unwrap(), ICON);
        assert!(remove(&dir.0).unwrap());
        assert!(!entry.exists() && !icon.exists());
    }

    #[test]
    fn an_old_entry_for_this_program_is_renewed() {
        let dir = Dir::new("old-entry");
        let [here, there] = ["/here/nativecast", "/there/nativecast"].map(Path::new);
        assert!(state(&dir.0, here) == Installed::No && !renew(&dir.0, here).unwrap());
        let [entry, _] = add(&dir.0, here).unwrap();
        assert!(state(&dir.0, here) == Installed::This && !renew(&dir.0, here).unwrap());
        assert!(state(&dir.0, there) == Installed::Other && !renew(&dir.0, there).unwrap());
        // Like version 0.5.0 wrote it.
        let new = fs::read_to_string(&entry).unwrap();
        let old = new.replace(" %u", "").replace("MimeType=x-scheme-handler/nativecast;\n", "");
        assert_ne!(old, new);
        fs::write(&entry, old).unwrap();
        assert!(!renew(&dir.0, there).unwrap() && renew(&dir.0, here).unwrap());
        assert_eq!(fs::read_to_string(&entry).unwrap(), new);
        fs::write(&entry, "mine").unwrap();
        assert!(state(&dir.0, here) == Installed::Foreign && !renew(&dir.0, here).unwrap());
    }

    #[test]
    fn an_entry_of_somebody_else_stays() {
        let dir = Dir::new("foreign-entry");
        let [entry, icon] = paths(&dir.0);
        for path in [&entry, &icon] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "mine").unwrap();
        }
        assert!(add(&dir.0, Path::new("/bin/nativecast")).is_err());
        assert!(remove(&dir.0).is_err());
        assert!([entry, icon].iter().all(|p| fs::read_to_string(p).unwrap() == "mine"));
    }

    #[test]
    fn unusual_paths_are_escaped() {
        let exec = |path: &str| value(Path::new(&argument(Path::new(path)).unwrap()));
        assert_eq!(exec("/my apps/100%/nativecast").unwrap(), r#""/my apps/100%%/nativecast""#);
        assert_eq!(exec(r#"/a$b"c\d"#).unwrap(), r#""/a\\$b\\"c\\\\d""#);
        assert!(exec("/a\nb").is_err());
    }
}
