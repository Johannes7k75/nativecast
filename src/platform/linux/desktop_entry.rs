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

pub fn install_desktop_entry() -> Result<()> {
    let program = std::env::current_exe().context("Eigener Pfad unbekannt")?;
    let data = data_dir()?;
    let [entry, icon] = install(&data, &program)?;
    refresh(&data);
    println!("Angelegt:\n  {}\n  {}", entry.display(), icon.display());
    println!(
        "Gestartet wird {}. Liegt das Programm später woanders, den Befehl dort noch einmal ausführen.",
        program.display()
    );
    println!("Ein offenes Fenster zeigt das Icon erst nach einem Neustart von nativecast.");
    Ok(())
}

pub fn uninstall_desktop_entry() -> Result<()> {
    let data = data_dir()?;
    let removed = uninstall(&data)?;
    refresh(&data);
    println!("{}", if removed { "Eintrag und Icon entfernt" } else { "Es gibt keinen Eintrag" });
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

fn install(data: &Path, program: &Path) -> Result<[PathBuf; 2]> {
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
fn uninstall(data: &Path) -> Result<bool> {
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
        assert!(!uninstall(&dir.0).unwrap());
        install(&dir.0, Path::new("/old/nativecast")).unwrap();
        let [entry, icon] = install(&dir.0, Path::new("/new/nativecast")).unwrap();
        let text = fs::read_to_string(&entry).unwrap();
        assert!(text.contains("\nExec=\"/new/nativecast\" %u\n") && !text.contains("/old/"));
        assert!(text.contains(&format!("\nIcon={}\n", icon.display())));
        assert_eq!(fs::read_to_string(&icon).unwrap(), ICON);
        assert!(uninstall(&dir.0).unwrap());
        assert!(!entry.exists() && !icon.exists());
    }

    #[test]
    fn an_entry_of_somebody_else_stays() {
        let dir = Dir::new("foreign-entry");
        let [entry, icon] = paths(&dir.0);
        for path in [&entry, &icon] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "mine").unwrap();
        }
        assert!(install(&dir.0, Path::new("/bin/nativecast")).is_err());
        assert!(uninstall(&dir.0).is_err());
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
