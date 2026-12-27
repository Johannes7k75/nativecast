#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(any(windows, test))]
mod audio_mix;
mod audio_select;
mod clock;
mod config;
mod friends;
mod grab;
mod instance;
mod media;
mod net;
mod platform;
mod profile;
mod proto;
mod remote;
mod render;
mod share;
mod sync;
mod ui;
mod watch;
mod web;

use anyhow::{Context, Result, bail};
use audio_select::{AudioSelection, Mode};
use friends::{Friend, Friends};
use platform::Limit;
use std::time::{Duration, Instant};

const HELP: &str = "\
nativecast – Desktop-Streaming in nativer Auflösung

  nativecast                       Fenster öffnen, oder das schon offene nach vorne holen
  nativecast CODE                  Fenster öffnen und gleich zuschauen
  nativecast sources               Bild- und Tonquellen anzeigen
  nativecast friends               Freunde und ihre Codes anzeigen
  nativecast share [Optionen]      ohne Fenster streamen
      --friend F    nur den Code von F anzeigen, legt F bei Bedarf an
      --profile P   Einstellungen eines gespeicherten Profils verwenden
      --source N    Quelle aus der Liste (Standard: 0)
      --fps N       Bilder pro Sekunde, 5 bis 240 (Standard: 60)
      --mbit N      Bitrate (Standard: 15)
      --max-height N  höchste Auflösung, z. B. 1080 (Standard: 0, also Original)
      --audio-include A,B  nur diese Tonquellen übertragen, siehe „sources“
      --audio-exclude A,B  diese Tonquellen auslassen (Standard: Discord)
      --no-audio    ohne Ton
  nativecast watch CODE [Optionen] ohne Fenster empfangen, zeigt Messwerte
      --mute        ohne Ton
      --snapshot F  letztes Bild als PPM speichern
      --max-height N  höchste Auflösung, die gebraucht wird, z. B. 1080
  Beide:
      --seconds N   nach N Sekunden beenden
";

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime")
}

pub fn default_name() -> String {
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "Unbekannt".into())
}

struct Args(Vec<String>);

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        let found = self.0.iter().position(|a| a == name);
        found.map(|i| self.0.remove(i)).is_some()
    }

    fn value(&mut self, name: &str) -> Result<Option<String>> {
        let Some(i) = self.0.iter().position(|a| a == name) else { return Ok(None) };
        self.0.remove(i);
        if i >= self.0.len() {
            bail!("{name} braucht einen Wert");
        }
        Ok(Some(self.0.remove(i)))
    }

    fn number(&mut self, name: &str, default: u32) -> Result<u32> {
        match self.value(name)? {
            Some(v) => v.parse().with_context(|| format!("{name}: keine Zahl")),
            None => Ok(default),
        }
    }

    fn finish(self) -> Result<()> {
        match self.0.first() {
            Some(a) => bail!("Unbekannte Option: {a}"),
            None => Ok(()),
        }
    }
}

fn main() -> Result<()> {
    let result = run();
    // NVIDIA's libraries may wait forever in their exit handlers if a stream
    // has just ended, so those are skipped once everything is saved.
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        unsafe extern "C" {
            fn _exit(code: i32) -> !;
        }
        if let Err(e) = &result {
            eprintln!("Error: {e:?}");
        }
        let _ = std::io::stdout().flush();
        unsafe { _exit(result.is_err() as i32) }
    }
    #[cfg(not(target_os = "linux"))]
    result
}

fn run() -> Result<()> {
    let mut args = Args(std::env::args().skip(1).collect());
    let code = args.0.first().and_then(|a| a.parse::<proto::ShareCode>().ok());
    if args.0.is_empty() || code.is_some() {
        return ui::run(code).map_err(|e| anyhow::anyhow!("Fenster: {e}"));
    }
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    match args.0.remove(0).as_str() {
        "sources" => {
            for (i, s) in platform::list_sources().iter().enumerate() {
                println!("{i}: {}", s.label);
            }
            for a in platform::list_audio_sources() {
                println!("Ton: {a}");
            }
            Ok(())
        }
        "friends" => {
            let (secret, friends) = net::load_identity(&mut config::Config::load());
            for f in friends {
                let watch = if f.watch { "darf zuschauen" } else { "darf nicht zuschauen" };
                let code = proto::ShareCode { id: secret.public(), token: f.token };
                println!("{} ({watch}, Steuerung {}): {code}", f.name, f.control.label());
            }
            Ok(())
        }
        "share" => cli_share(args),
        "watch" => cli_watch(args),
        "--version" => {
            println!("nativecast {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            print!("{HELP}");
            Ok(())
        }
    }
}

fn start_node(rt: &tokio::runtime::Runtime) -> Result<std::sync::Arc<net::Node>> {
    let mut cfg = config::Config::load();
    let (secret, friends) = net::load_identity(&mut cfg);
    let name = cfg.get("name").map(str::to_owned).unwrap_or_else(default_name);
    let web_url = cfg.get("web_url").unwrap_or_default().to_owned();
    rt.block_on(net::Node::start(secret, Friends::new(friends), name, web_url))
}

/// Finds a friend, or adds somebody new.
fn friend(friends: &Friends, name: &str) -> Result<Friend> {
    let mut list = friends.list();
    if let Some(known) = list.iter().find(|f| f.name.to_lowercase() == name.trim().to_lowercase()) {
        return Ok(known.clone());
    }
    let new = Friend::new(friends::check_name(&list, name, None).map_err(|e| anyhow::anyhow!("--friend: {e}"))?);
    list.push(new.clone());
    friends::save(&mut config::Config::load(), &list);
    friends.set(list);
    Ok(new)
}

fn cli_share(mut args: Args) -> Result<()> {
    let profiles = profile::load(&config::Config::load());
    let used = match args.value("--profile")? {
        Some(name) => Some(profile::find(&profiles, &name).with_context(|| format!("Kein Profil „{name}“"))?),
        None => None,
    };
    let saved = used.map(|i| profiles[i].clone());
    let sources = platform::list_sources();
    let index = match (args.value("--source")?, &saved) {
        (Some(n), _) => n.parse().context("--source: keine Zahl")?,
        // On Linux the portal finds the source again.
        (None, Some(p)) if cfg!(windows) => {
            platform::find_source(&sources, &p.source).context("Das Bild des Profils ist gerade nicht verfügbar")?
        }
        _ => 0,
    };
    let source = sources.get(index).context("Quelle nicht gefunden")?.clone();
    #[cfg(target_os = "linux")]
    let source = if args.flag("--test-pattern") {
        platform::Source { id: platform::SourceId::TestPattern(720), label: "Testbild".into(), key: String::new() }
    } else {
        source
    };
    let (fps, mbit, height) = saved.as_ref().map_or((60, 15, 0), |p| (p.fps, p.mbit, p.height));
    let mut audio = saved.as_ref().map_or_else(AudioSelection::default, |p| p.audio.clone());
    let names = |list: String| list.split(',').map(|n| n.trim().to_owned()).filter(|n| !n.is_empty()).collect();
    if let Some(list) = args.value("--audio-include")? {
        (audio.mode, audio.include) = (Mode::Only, names(list));
    }
    if let Some(list) = args.value("--audio-exclude")? {
        audio.exclude = names(list);
        let excluded = audio.exclude.clone();
        audio.include.retain(|e| !audio_select::contains(&excluded, e));
    }
    if args.flag("--no-audio") {
        audio.mode = Mode::Off;
    }
    let cfg = share::ShareConfig {
        source: source.id,
        settings: share::Settings {
            fps: args.number("--fps", fps)?.clamp(*share::FPS.start(), *share::FPS.end()),
            bitrate: args.number("--mbit", mbit)?.clamp(1, 200) * 1_000_000,
            limit: Limit::from_height(share::check_height(args.number("--max-height", height)?)),
            audio,
        },
        remember: saved.map(|p| p.source),
    };
    let seconds = args.number("--seconds", u32::MAX)?;
    let only = args.value("--friend")?;
    args.finish()?;

    let rt = runtime();
    let node = start_node(&rt)?;
    let everybody = node.friends.list();
    let shown = match only {
        Some(name) => vec![friend(&node.friends, &name)?],
        None if everybody.is_empty() => vec![friend(&node.friends, "Freund 1")?],
        None => everybody,
    };
    let share = share::Share::start(rt.handle(), cfg, || {});
    node.set_share(Some(share.clone()));
    println!("Quelle: {}", source.label);
    let page = config::Config::load().get("web_url").unwrap_or_default().to_owned();
    for f in &shown {
        let who = if shown.len() > 1 { format!(" für {}", f.name) } else { String::new() };
        let code = node.code(f);
        println!("Code{who}: {code}");
        if let Some(link) = web::link(&page, &code) {
            println!("Link{who}: {link}");
        }
    }
    let start = Instant::now();
    // A restore token works only once, so the profile needs the new one.
    #[cfg(target_os = "linux")]
    let mut renew = used.filter(|_| source.id == platform::SourceId::Portal).map(|i| profiles[i].name.clone());
    while start.elapsed().as_secs() < seconds as u64 {
        std::thread::sleep(Duration::from_secs(1));
        let s = share.status();
        #[cfg(target_os = "linux")]
        if s.ready
            && let Some(name) = renew.take()
        {
            profile::set_source(&mut config::Config::load(), &name, s.restore_token.clone().unwrap_or_default());
        }
        if share.is_closed() {
            bail!(s.error.unwrap_or_else(|| "Stream beendet".into()));
        }
        let problem = [s.error, s.audio_error].into_iter().flatten().collect::<Vec<_>>().join("; ");
        if let Some((w, h, encoder)) = s.format {
            println!("{w}x{h} {:.1} fps {:.2} Mbit/s [{encoder}] {problem}", s.fps, s.mbps);
        } else if !problem.is_empty() {
            println!("{problem}");
        }
    }
    net::close(&rt, &node);
    Ok(())
}

fn cli_watch(mut args: Args) -> Result<()> {
    let mute = args.flag("--mute");
    let snapshot = args.value("--snapshot")?;
    let limit = Limit::from_height(share::check_height(args.number("--max-height", 0)?));
    let seconds = args.number("--seconds", u32::MAX)?;
    if args.0.is_empty() {
        bail!("Code fehlt");
    }
    let code = args.0.remove(0).parse()?;
    args.finish()?;

    let rt = runtime();
    let node = start_node(&rt)?;
    let watch = watch::Watch::start(rt.handle(), node.clone(), code, || {});
    watch.set_limit(limit);
    if mute {
        watch.set_volume(0.0);
    }
    let start = Instant::now();
    let mut last = None;
    while start.elapsed().as_secs() < seconds as u64 {
        std::thread::sleep(Duration::from_secs(1));
        last = watch.frame().or(last);
        let s = watch.stats();
        println!(
            "{:?} {}x{} {:.1} fps {:.2} Mbit/s {} {} ms, Puffer {} ms, ausgelassen {}, Tonpakete {}, Pegel {:.3}",
            watch.status(),
            s.width,
            s.height,
            s.fps,
            s.mbps,
            if s.relay { "Relay" } else { "direkt" },
            s.rtt_ms,
            s.delay_ms,
            s.skipped,
            watch.audio_packets.load(std::sync::atomic::Ordering::Relaxed),
            watch.take_peak(),
        );
    }
    watch.stop();
    net::close(&rt, &node);
    let frame = last.context("Kein Bild empfangen")?;
    if let Some(path) = snapshot {
        std::fs::write(&path, to_ppm(&frame)).with_context(|| format!("{path} nicht schreibbar"))?;
    }
    Ok(())
}

fn to_ppm(f: &media::Frame) -> Vec<u8> {
    let mut out = format!("P6 {} {} 255\n", f.width, f.height).into_bytes();
    for y in 0..f.height as usize {
        for x in 0..f.width as usize {
            let luma = (f.data[y * f.stride + x] as f32 - 16.0) * 255.0 / 219.0;
            let c = f.uv_offset + y / 2 * f.stride + (x & !1);
            let cb = (f.data[c] as f32 - 128.0) * 255.0 / 224.0;
            let cr = (f.data[c + 1] as f32 - 128.0) * 255.0 / 224.0;
            for v in [luma + 1.5748 * cr, luma - 0.1873 * cb - 0.4681 * cr, luma + 1.8556 * cb] {
                out.push(v.clamp(0.0, 255.0) as u8);
            }
        }
    }
    out
}
