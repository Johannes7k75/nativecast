//! Looks for a newer release on GitHub and puts it in the place of this program.
//!
//! Every release has a small list with its version and the checksums of its
//! files. A download only replaces the program if its checksum is right and it
//! runs on this system.

use crate::config::from_hex;
use anyhow::{Context, Result, anyhow, bail, ensure};
use iroh::tls::{CaTlsConfig, default_provider};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

/// People find the files and what is new here.
pub const PAGE: &str = "https://github.com/gingerthighs/nativecast/releases";
/// Written by the job `release` in `.github/workflows/build.yml`.
const LIST: &str = "latest.txt";
const FILE: &str = if cfg!(windows) { "nativecast.exe" } else { "nativecast" };
/// How often a window that stays open looks again.
const INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
/// Several times of what the files need.
const MAX_LIST: usize = 64 * 1024;
const MAX_FILE: usize = 300 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    pub fn current() -> Self {
        env!("CARGO_PKG_VERSION").parse().expect("version")
    }
}

impl FromStr for Version {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let parts = s.split('.').map(|p| p.parse().map_err(|_| anyhow!("Keine Version: {s}")));
        let parts: Vec<u32> = parts.collect::<Result<_>>()?;
        Ok(Self(parts.try_into().map_err(|_| anyhow!("Keine Version: {s}"))?))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    sha256: [u8; 32],
}

impl Release {
    /// Finds the file for this system in the list of a release.
    fn parse(list: &str) -> Option<Self> {
        let version = list.lines().find_map(|l| l.strip_prefix("version "))?.trim().parse().ok()?;
        let sums = list.lines().filter_map(|l| l.split_once(' '));
        // `sha256sum` marks files that it has read as binary with a star.
        let (sum, _) = sums.into_iter().find(|(_, name)| name.trim_start_matches([' ', '*']) == FILE)?;
        Some(Self { version, sha256: from_hex(sum)?.try_into().ok()? })
    }

    #[cfg(test)]
    pub fn example(version: &str) -> Self {
        Self { version: version.parse().unwrap(), sha256: [0; 32] }
    }

    pub fn page(&self) -> String {
        format!("{PAGE}/tag/v{}", self.version)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    Unknown,
    Checking,
    /// There is nothing newer.
    Current,
    Available(Release),
    /// With the part that has arrived, from 0 to 1.
    Loading(Release, f32),
    /// The new program is in place and only has to be started.
    Ready(PathBuf),
    Failed(String),
}

#[derive(Clone)]
pub struct Updater {
    state: Arc<Mutex<State>>,
    /// Looks by itself.
    auto: Arc<AtomicBool>,
}

impl Updater {
    pub fn new(auto: bool) -> Self {
        Self { state: Default::default(), auto: Arc::new(AtomicBool::new(auto)) }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn is_auto(&self) -> bool {
        self.auto.load(Relaxed)
    }

    pub fn set_auto(&self, on: bool) {
        self.auto.store(on, Relaxed);
    }

    #[cfg(test)]
    pub fn pretend(&self, state: State) {
        *self.state.lock().unwrap() = state;
    }

    /// Looks now and from time to time, unless the user does not want that.
    pub fn watch(&self, rt: &tokio::runtime::Handle, repaint: impl Fn() + Send + Sync + 'static) {
        let updater = self.clone();
        rt.spawn(async move {
            loop {
                if updater.is_auto() {
                    // Nobody has asked, so nobody needs to know that it failed.
                    updater.look(false).await;
                    repaint();
                }
                tokio::time::sleep(INTERVAL).await;
            }
        });
    }

    /// The user wants to know.
    pub fn check(&self, rt: &tokio::runtime::Handle, repaint: impl Fn() + Send + Sync + 'static) {
        let updater = self.clone();
        rt.spawn(async move {
            updater.look(true).await;
            repaint();
        });
    }

    async fn look(&self, asked: bool) {
        let before = {
            let mut state = self.state.lock().unwrap();
            if matches!(*state, State::Checking | State::Loading(..) | State::Ready(_)) {
                return;
            }
            std::mem::replace(&mut *state, State::Checking)
        };
        let result = latest(&base()).await;
        *self.state.lock().unwrap() = match result {
            Ok(new) if new.version > Version::current() => State::Available(new),
            Ok(_) => State::Current,
            Err(e) if asked => State::Failed(format!("Suche nach Updates: {e:#}")),
            Err(e) => {
                eprintln!("Suche nach Updates: {e:#}");
                before
            }
        };
    }

    /// Loads the new version and replaces this program with it.
    pub fn install(&self, rt: &tokio::runtime::Handle, repaint: impl Fn() + Send + Sync + 'static) {
        let updater = self.clone();
        let release = {
            let mut state = self.state.lock().unwrap();
            let State::Available(release) = state.clone() else { return };
            *state = State::Loading(release.clone(), 0.0);
            release
        };
        rt.spawn(async move {
            let progress = |part| {
                *updater.state.lock().unwrap() = State::Loading(release.clone(), part);
                repaint();
            };
            let result = async {
                let program = std::env::current_exe().context("Eigener Pfad unbekannt")?;
                replace(&base(), &release, &program, progress).await?;
                anyhow::Ok(program)
            };
            let state = match result.await {
                Ok(program) => State::Ready(program),
                Err(e) => State::Failed(format!("Update: {e:#}")),
            };
            *updater.state.lock().unwrap() = state;
            repaint();
        });
    }
}

/// Lets tests use a release of their own.
fn base() -> String {
    std::env::var("NATIVECAST_RELEASES").unwrap_or_else(|_| PAGE.to_owned())
}

fn client(base: &str) -> Result<reqwest::Client> {
    // The same certificates that iroh trusts for its relays.
    let tls = CaTlsConfig::default().client_config(default_provider())?;
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(base == PAGE)
        .user_agent("nativecast")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30));
    Ok(client.build()?)
}

async fn get(base: &str, path: &str) -> Result<reqwest::Response> {
    let response = client(base)?.get(format!("{base}/{path}")).send().await.context("GitHub ist nicht erreichbar")?;
    ensure!(response.status().is_success(), "GitHub antwortet mit {}", response.status());
    Ok(response)
}

async fn latest(base: &str) -> Result<Release> {
    let mut response = get(base, &format!("latest/download/{LIST}")).await?;
    let mut list = Vec::new();
    while let Some(part) = response.chunk().await? {
        list.extend_from_slice(&part);
        ensure!(list.len() <= MAX_LIST, "Die Liste ist zu lang");
    }
    Release::parse(&String::from_utf8_lossy(&list)).context("Die Liste ist unlesbar")
}

async fn replace(base: &str, release: &Release, program: &Path, progress: impl Fn(f32)) -> Result<()> {
    let new = beside(program, "new");
    let result = async {
        load(base, release, &new, progress).await?;
        let (new, program, version) = (new.clone(), program.to_owned(), release.version);
        let swap = move || {
            try_out(&new, version)?;
            put_in_place(&new, &program)
        };
        tokio::task::spawn_blocking(swap).await?
    };
    let result = result.await;
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result
}

async fn load(base: &str, release: &Release, to: &Path, progress: impl Fn(f32)) -> Result<()> {
    let folder = to.parent().unwrap_or(to).display();
    // First, because then nothing has to be loaded if this is not allowed.
    let mut file = fs::File::create(to).with_context(|| format!("Kein Schreibrecht in {folder}"))?;
    let mut response = get(base, &format!("download/v{}/{FILE}", release.version)).await?;
    let total = response.content_length().unwrap_or(0) as usize;
    ensure!(total <= MAX_FILE, "Die Datei ist zu groß");
    let (mut hash, mut len, mut shown) = (Sha256::new(), 0, Instant::now());
    while let Some(part) = response.chunk().await.context("Der Download ist abgebrochen")? {
        len += part.len();
        ensure!(len <= MAX_FILE, "Die Datei ist zu groß");
        hash.update(&part);
        file.write_all(&part).with_context(|| format!("{folder} ist nicht beschreibbar"))?;
        if shown.elapsed() > Duration::from_millis(100) {
            shown = Instant::now();
            progress(if total > 0 { len as f32 / total as f32 } else { 0.0 });
        }
    }
    ensure!(hash.finalize()[..] == release.sha256, "Die Prüfsumme stimmt nicht, die Datei wurde verworfen");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    file.sync_all()?;
    Ok(())
}

/// The new program has to run here, for example with the libraries that are
/// installed, and be the version it is said to be.
fn try_out(program: &Path, version: Version) -> Result<()> {
    let hint = "Die neue Version läuft auf diesem System nicht";
    let mut start = Command::new(program);
    start.arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = patiently(|| start.spawn()).context(hint)?;
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            bail!(hint);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output()?;
    let found = String::from_utf8_lossy(&output.stdout);
    ensure!(output.status.success(), "{hint}");
    ensure!(found.trim() == format!("nativecast {version}"), "Die geladene Datei ist nicht Version {version}");
    Ok(())
}

/// Moves `new` to where `program` is, which may be running and need not exist.
pub fn put_in_place(new: &Path, program: &Path) -> Result<()> {
    let place = || format!("{} lässt sich nicht ersetzen", program.display());
    if cfg!(windows) && program.exists() {
        // A program that is running can be renamed, but not overwritten.
        let old = beside(program, "old");
        match fs::remove_file(&old) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(e).context("Eine ältere Version läuft noch. Bitte schließe sie");
            }
            _ => {}
        }
        patiently(|| fs::rename(program, &old)).with_context(place)?;
        if let Err(e) = patiently(|| fs::rename(new, program)) {
            let _ = fs::rename(&old, program);
            return Err(e).with_context(place);
        }
        return Ok(());
    }
    patiently(|| fs::rename(new, program)).with_context(place)
}

/// Virus scanners keep new files open for a moment.
fn patiently<T>(mut action: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..20 {
        match action() {
            Err(e) if e.kind() != ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(150)),
            result => return result,
        }
    }
    action()
}

/// `nativecast.exe` becomes `nativecast-old.exe`, in the same folder.
pub fn beside(program: &Path, what: &str) -> PathBuf {
    let mut name = program.file_stem().unwrap_or_default().to_owned();
    name.push(format!("-{what}"));
    if let Some(ext) = program.extension() {
        name.push(".");
        name.push(ext);
    }
    program.with_file_name(name)
}

/// Removes what the last update has left behind.
pub fn clean_up() {
    let Ok(program) = std::env::current_exe() else { return };
    let old = beside(&program, "old");
    if cfg!(windows) && old.exists() {
        // The version before may still be about to end.
        std::thread::spawn(move || patiently(|| fs::remove_file(&old)));
    }
}

pub fn start(program: &Path) -> std::io::Result<()> {
    // The token has been used by this window.
    Command::new(program).env_remove("XDG_ACTIVATION_TOKEN").spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn version(s: &str) -> Version {
        s.parse().unwrap()
    }

    #[test]
    fn versions_are_compared_by_number() {
        assert!(version("0.10.0") > version("0.9.9") && version("1.0.0") > version("0.99.0"));
        assert_eq!(version("0.5.0").to_string(), "0.5.0");
        for wrong in ["", "1", "1.2", "1.2.3.4", "v1.2.3", "1.2.x", "1.2.-3"] {
            assert!(wrong.parse::<Version>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_list_needs_a_version_and_our_file() {
        let sum = "ab".repeat(32);
        let list = format!("version 1.2.3\n{}  other\n{sum}  {FILE}\n", "00".repeat(32));
        let release = Release { version: version("1.2.3"), sha256: [0xab; 32] };
        assert_eq!(Release::parse(&list), Some(release.clone()));
        assert_eq!(Release::parse(&list.replace("  ", " *")), Some(release));
        assert_eq!(Release::parse(&list.replace(&sum, "abab")), None);
        assert_eq!(Release::parse(&list.replace("version 1.2.3", "")), None);
        assert_eq!(Release::parse("version 1.2.3\n"), None);
        assert_eq!(Release::parse("<html>Not found</html>"), None);
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nativecast-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn files(&self) -> Vec<String> {
            let entries = fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<_> = entries.collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Answers every request with one of the files, or with 404.
    fn serve(files: Vec<(String, Vec<u8>)>) -> String {
        use std::io::{BufRead, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                lines.take_while(|l| l.as_ref().is_ok_and(|l| !l.is_empty())).for_each(drop);
                let path = first.split(' ').nth(1).unwrap().to_owned();
                let (status, body) = match files.iter().find(|(p, _)| *p == path) {
                    Some((_, body)) => ("200 OK", &body[..]),
                    None => ("404 Not Found", &b"missing"[..]),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(body));
            }
        });
        base
    }

    #[test]
    fn a_file_that_is_wrong_never_replaces_the_program() {
        let rt = crate::runtime();
        let folder = Folder::new("update");
        let program = folder.0.join(FILE);
        fs::write(&program, "old").unwrap();

        let sum = |data: &[u8]| -> String { crate::config::to_hex(&Sha256::digest(data)) };
        let list = format!("version 9.9.9\n{}  {FILE}\n", sum(b"not a program"));
        let base = serve(vec![
            (format!("/latest/download/{LIST}"), list.into_bytes()),
            (format!("/download/v9.9.9/{FILE}"), b"not a program".to_vec()),
        ]);
        let release = rt.block_on(latest(&base)).unwrap();
        assert_eq!(release.version, version("9.9.9"));

        let fails = |release: &Release, reason: &str| {
            let error = rt.block_on(replace(&base, release, &program, |_| {})).unwrap_err();
            assert!(format!("{error:#}").contains(reason), "{error:#}");
            assert_eq!(fs::read_to_string(&program).unwrap(), "old");
            assert_eq!(folder.files(), [FILE]);
        };
        fails(&Release { sha256: [0; 32], ..release.clone() }, "Prüfsumme");
        fails(&Release { version: version("9.9.8"), ..release.clone() }, "404");
        // The checksum is right, but this cannot be started.
        fails(&release, "läuft auf diesem System nicht");

        let base = serve(vec![]);
        assert!(format!("{:#}", rt.block_on(latest(&base)).unwrap_err()).contains("404"));
    }

    #[test]
    fn a_running_program_can_be_replaced() {
        let folder = Folder::new("replace");
        // Something that takes a while and can be copied.
        let source = if cfg!(windows) { r"C:\Windows\System32\ping.exe" } else { "/bin/sh" };
        let program = folder.0.join(FILE);
        fs::copy(source, &program).unwrap();
        let args: &[&str] = if cfg!(windows) { &["-n", "30", "127.0.0.1"] } else { &["-c", "read x"] };
        let mut start = Command::new(&program);
        let mut child = start.args(args).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();

        let new = beside(&program, "new");
        fs::write(&new, "new").unwrap();
        put_in_place(&new, &program).unwrap();
        assert_eq!(fs::read_to_string(&program).unwrap(), "new");
        assert!(child.try_wait().unwrap().is_none() && !new.exists());

        // On Windows the old one can only go once it has ended.
        fs::write(&new, "newer").unwrap();
        assert_eq!(put_in_place(&new, &program).is_err(), cfg!(windows));
        child.kill().unwrap();
        child.wait().unwrap();
        if cfg!(windows) {
            assert_eq!(fs::read_to_string(&program).unwrap(), "new");
            patiently(|| fs::remove_file(beside(&program, "old"))).unwrap();
            put_in_place(&new, &program).unwrap();
        }
        assert_eq!(fs::read_to_string(&program).unwrap(), "newer");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_right_version_is_accepted() {
        use std::os::unix::fs::PermissionsExt;
        let folder = Folder::new("try");
        let program = folder.0.join("nativecast");
        fs::write(&program, "#!/bin/sh\necho nativecast 1.2.3\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        try_out(&program, version("1.2.3")).unwrap();
        assert!(try_out(&program, version("1.2.4")).is_err());
    }

    #[test]
    fn names_beside_the_program_keep_the_ending() {
        let program = Path::new("some").join("nativecast.exe");
        assert_eq!(beside(&program, "old"), Path::new("some").join("nativecast-old.exe"));
        assert_eq!(beside(Path::new("nativecast"), "new"), Path::new("nativecast-new"));
    }
}
