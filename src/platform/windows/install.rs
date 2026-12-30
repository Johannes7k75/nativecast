//! Makes the program an installed app for the current user, without administrator
//! rights: a copy in the folder for programs, an entry in the start menu, which
//! is also what the Windows search finds, and one in the list of installed apps.

use super::init_thread;
use crate::update::{self, Version};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::ErrorKind,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND},
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IPersistFile},
            Diagnostics::ToolHelp::*,
            Threading::{
                CREATE_NO_WINDOW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{
                FOLDERID_Programs, FOLDERID_UserProgramFiles, IShellLinkW, KF_FLAG_CREATE, SHGetKnownFolderPath,
                ShellLink,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{GUID, HSTRING, Interface, PWSTR},
};
use windows_registry::CURRENT_USER;

/// Where everything belongs. Tests use places of their own.
struct Places {
    program: PathBuf,
    menu: PathBuf,
    /// In the registry, below the current user.
    key: String,
    /// Same, for what opens links to streams.
    links: String,
}

impl Places {
    fn real() -> Result<Self> {
        Ok(Self {
            program: folder(&FOLDERID_UserProgramFiles)?.join("nativecast").join("nativecast.exe"),
            menu: folder(&FOLDERID_Programs)?.join("nativecast.lnk"),
            key: r"Software\Microsoft\Windows\CurrentVersion\Uninstall\nativecast".into(),
            links: r"Software\Classes\nativecast".into(),
        })
    }

    fn version(&self) -> Option<Version> {
        let version = CURRENT_USER.open(&self.key).ok()?.get_string("DisplayVersion").ok()?;
        self.program.exists().then(|| version.parse().ok())?
    }

    fn install(&self, source: &Path) -> Result<()> {
        if source != self.program {
            fs::create_dir_all(self.program.parent().unwrap())?;
            let new = update::beside(&self.program, "new");
            let copy = || fs::write(&new, fs::read(source)?);
            copy().with_context(|| format!("{} lässt sich nicht schreiben", new.display()))?;
            update::put_in_place(&new, &self.program)?;
        }
        self.register().context("Eintrag bei den installierten Apps")?;
        shortcut(&self.program, &self.menu).context("Eintrag im Startmenü")
    }

    fn register(&self) -> Result<()> {
        let program = self.program.to_str().context("Der Pfad enthält ungültige Zeichen")?;
        let key = CURRENT_USER.create(&self.key)?;
        key.set_string("DisplayName", "nativecast")?;
        key.set_string("DisplayVersion", Version::current().to_string())?;
        key.set_string("DisplayIcon", program)?;
        key.set_string("Publisher", "gingerthighs")?;
        key.set_string("URLInfoAbout", env!("CARGO_PKG_REPOSITORY"))?;
        key.set_string("InstallLocation", self.program.parent().and_then(Path::to_str).unwrap_or_default())?;
        key.set_string("UninstallString", format!("\"{program}\" uninstall"))?;
        key.set_string("QuietUninstallString", format!("\"{program}\" uninstall --quiet"))?;
        key.set_u32("EstimatedSize", (fs::metadata(&self.program)?.len() / 1024) as u32)?;
        key.set_u32("NoModify", 1)?;
        key.set_u32("NoRepair", 1)?;
        let links = CURRENT_USER.create(&self.links)?;
        links.set_string("", "URL:nativecast")?;
        links.set_string("URL Protocol", "")?;
        links.create(r"shell\open\command")?.set_string("", format!("\"{program}\" \"%1\""))?;
        Ok(())
    }

    /// Removes everything but the program itself, which is still running, and
    /// the settings.
    fn unregister(&self) -> Result<()> {
        for path in [&self.menu, &update::beside(&self.program, "old"), &update::beside(&self.program, "new")] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("{} lässt sich nicht löschen", path.display()));
                }
                _ => {}
            }
        }
        // Last, so that another attempt is possible if something fails.
        for key in [&self.links, &self.key] {
            if CURRENT_USER.open(key).is_ok() {
                CURRENT_USER.remove_tree(key)?;
            }
        }
        Ok(())
    }

    /// Whether this program is the installed one.
    fn is_source(&self, program: &Path) -> bool {
        let same = |a: &Path, b: &Path| Some(fs::canonicalize(a).ok()? == fs::canonicalize(b).ok()?);
        same(program, &self.program).unwrap_or(false)
    }
}

/// The installed version, if it is a different copy than this one.
pub enum Installed {
    /// This copy is the installed one.
    This,
    Other(Version),
    No,
}

pub fn installed() -> Installed {
    let (Ok(places), Ok(program)) = (Places::real(), std::env::current_exe()) else { return Installed::No };
    match places.version() {
        Some(_) if places.is_source(&program) => Installed::This,
        Some(version) => Installed::Other(version),
        None => Installed::No,
    }
}

/// Installs this copy and returns where it is now.
pub fn install() -> Result<PathBuf> {
    init_thread()?;
    let places = Places::real()?;
    places.install(&std::env::current_exe()?)?;
    Ok(places.program)
}

/// Windows shows the version, which is a new one after an update.
pub fn renew_registration() {
    let Ok(places) = Places::real() else { return };
    if matches!(installed(), Installed::This)
        && places.version() != Some(Version::current())
        && let Err(e) = places.register()
    {
        eprintln!("Eintrag bei den installierten Apps: {e:#}");
    }
}

/// Called by Windows when the user removes the app.
pub fn uninstall(quiet: bool) -> Result<()> {
    let places = Places::real()?;
    let ask = |text: &str, buttons| unsafe {
        let style = buttons | MB_SETFOREGROUND;
        MessageBoxW(Some(HWND::default()), &HSTRING::from(text), &HSTRING::from("nativecast"), style)
    };
    let question = "nativecast von diesem Computer entfernen?\n\n\
        Freunde, Codes und Einstellungen bleiben erhalten, falls du es später wieder installierst.";
    if !quiet && ask(question, MB_YESNO | MB_ICONQUESTION) != IDYES {
        return Ok(());
    }
    while is_open(&places.program) {
        ensure!(!quiet, "nativecast ist noch offen");
        let text = "nativecast ist noch offen. Bitte schließ es und versuch es dann noch einmal.";
        if ask(text, MB_RETRYCANCEL | MB_ICONWARNING) != IDRETRY {
            return Ok(());
        }
    }
    let result = places.unregister().and_then(|_| remove_later(&places.program));
    if let (Err(e), false) = (&result, quiet) {
        ask(&format!("nativecast ließ sich nicht vollständig entfernen:\n\n{e:#}"), MB_OK | MB_ICONERROR);
    }
    result
}

/// Whether another process runs this program.
fn is_open(program: &Path) -> bool {
    let Ok(program) = fs::canonicalize(program) else { return false };
    let path = |pid| unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut name, mut len) = ([0; 1024], 1024);
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        result.ok()?;
        fs::canonicalize(String::from_utf16_lossy(&name[..len as usize])).ok()
    };
    let mut others = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            others.push(entry.th32ProcessID);
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    others.into_iter().filter(|pid| *pid != std::process::id()).any(|pid| path(pid).as_ref() == Some(&program))
}

/// A program cannot delete itself, so the command line does it once we are gone.
fn remove_later(program: &Path) -> Result<()> {
    let folder = program.parent().context("Kein Ordner")?;
    // Up to half a minute. The folder only goes if nothing else is in it.
    let script = r#"/d /q /c for /l %i in (1,1,30) do @if exist "%NATIVECAST_FILE%" (del /f /q "%NATIVECAST_FILE%" & ping -n 2 127.0.0.1) else (rmdir "%NATIVECAST_FOLDER%" & exit)"#;
    Command::new("cmd.exe")
        .raw_arg(script)
        // Not a part of the script, because a path may contain anything.
        .env("NATIVECAST_FILE", program)
        .env("NATIVECAST_FOLDER", folder)
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("Das Programm lässt sich nicht löschen")?;
    Ok(())
}

fn folder(id: &GUID) -> Result<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_CREATE, None)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        Ok(text?.into())
    }
}

/// Needs a thread that is prepared for COM.
fn shortcut(program: &Path, path: &Path) -> Result<()> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_ALL)?;
        link.SetPath(&HSTRING::from(program))?;
        link.SetWorkingDirectory(&HSTRING::from(program.parent().unwrap()))?;
        link.SetDescription(&HSTRING::from("Bildschirm mit Freunden teilen"))?;
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(path), true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Whether the entry in the start menu starts this program. Leaves out the
    /// folder for temporary files, which may have a short name like `RUNNER~1`.
    /// The entry always has the long one.
    fn leads_to(menu: &Path, program: &Path) -> bool {
        let path = program.strip_prefix(std::env::temp_dir()).unwrap().to_str().unwrap().as_bytes();
        fs::read(menu).unwrap().windows(path.len()).any(|part| part.eq_ignore_ascii_case(path))
    }

    #[test]
    fn the_app_is_installed_renewed_and_removed() {
        init_thread().unwrap();
        let name = format!("nativecast test & 100% {}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let places = Places {
            program: dir.join("programs").join("nativecast.exe"),
            menu: dir.join("nativecast.lnk"),
            key: format!(r"Software\{name}"),
            links: format!(r"Software\{name} links"),
        };
        let source = dir.join("download.exe");
        fs::copy(r"C:\Windows\System32\ping.exe", &source).unwrap();
        assert!(places.version().is_none() && !places.is_source(&source));

        places.install(&source).unwrap();
        assert_eq!(fs::read(&places.program).unwrap(), fs::read(&source).unwrap());
        assert!(leads_to(&places.menu, &places.program) && !leads_to(&places.menu, &source));
        assert_eq!(places.version(), Some(Version::current()));
        assert!(places.is_source(&places.program) && !places.is_source(&source));
        let key = CURRENT_USER.open(&places.key).unwrap();
        assert_eq!(key.get_string("UninstallString").unwrap(), format!("\"{}\" uninstall", places.program.display()));
        let command = CURRENT_USER.open(format!(r"{}\shell\open\command", places.links)).unwrap();
        assert_eq!(command.get_string("").unwrap(), format!("\"{}\" \"%1\"", places.program.display()));

        // Again, while it is running.
        let mut child = Command::new(&places.program).args(["-n", "30", "127.0.0.1"]).spawn().unwrap();
        assert!(is_open(&places.program) && !is_open(&source));
        places.install(&source).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();

        // Installing the installed one only writes the entries.
        fs::remove_file(&places.menu).unwrap();
        places.install(&places.program).unwrap();
        assert!(places.menu.exists());

        places.unregister().unwrap();
        assert!(places.version().is_none() && !places.menu.exists() && CURRENT_USER.open(&places.key).is_err());
        assert!(CURRENT_USER.open(&places.links).is_err());
        assert!(!update::beside(&places.program, "old").exists());
        remove_later(&places.program).unwrap();
        let started = Instant::now();
        while places.program.parent().unwrap().exists() && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!places.program.parent().unwrap().exists());
        assert!(source.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
