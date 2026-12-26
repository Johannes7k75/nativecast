#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod clock;
mod config;
mod media;
mod net;
mod platform;
mod proto;
mod render;
mod share;
mod sync;
mod ui;
mod watch;

use anyhow::{Context, Result, bail};
use platform::AudioSource;
use std::time::{Duration, Instant};

const HELP: &str = "\
nativecast – Desktop-Streaming in nativer Auflösung

  nativecast                       Fenster öffnen
  nativecast CODE                  Fenster öffnen und gleich zuschauen
  nativecast sources               Bildquellen anzeigen
  nativecast share [Optionen]      ohne Fenster streamen
      --source N    Quelle aus der Liste (Standard: 0)
      --fps N       Bilder pro Sekunde (Standard: 60)
      --mbit N      Bitrate (Standard: 15)
      --no-audio    ohne Ton
  nativecast watch CODE [Optionen] ohne Fenster empfangen, zeigt Messwerte
      --mute        ohne Ton
      --snapshot F  letztes Bild als PPM speichern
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
            for a in platform::list_audio_apps() {
                if let AudioSource::App { pid, name } = a {
                    println!("Ton: {name} ({pid})");
                }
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
    let (secret, token) = net::load_identity(&mut cfg);
    let name = cfg.get("name").map(str::to_owned).unwrap_or_else(default_name);
    rt.block_on(net::Node::start(secret, token, name))
}

fn cli_share(mut args: Args) -> Result<()> {
    let index = args.number("--source", 0)? as usize;
    let source = platform::list_sources().get(index).context("Quelle nicht gefunden")?.clone();
    #[cfg(target_os = "linux")]
    let source = if args.flag("--test-pattern") {
        platform::Source { id: platform::SourceId::TestPattern, label: "Testbild".into() }
    } else {
        source
    };
    let cfg = share::ShareConfig {
        source: source.id,
        fps: args.number("--fps", 60)?.clamp(5, 240),
        bitrate: args.number("--mbit", 15)?.clamp(1, 200) * 1_000_000,
        audio: if args.flag("--no-audio") { AudioSource::Off } else { AudioSource::System },
    };
    let seconds = args.number("--seconds", u32::MAX)?;
    args.finish()?;

    let rt = runtime();
    let node = start_node(&rt)?;
    let share = share::Share::start(rt.handle(), cfg, || {});
    node.set_share(Some(share.clone()));
    println!("Quelle: {}\nCode: {}", source.label, node.code);
    let start = Instant::now();
    while start.elapsed().as_secs() < seconds as u64 {
        std::thread::sleep(Duration::from_secs(1));
        let s = share.status();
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
    let seconds = args.number("--seconds", u32::MAX)?;
    let code = args.0.first().and_then(|a| a.parse::<proto::ShareCode>().ok());
    if args.0.is_empty() || code.is_some() {
        bail!("Code fehlt");
    }
    let code = args.0.remove(0).parse()?;
    args.finish()?;

    let rt = runtime();
    let node = start_node(&rt)?;
    let watch = watch::Watch::start(rt.handle(), node.clone(), code, || {});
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
