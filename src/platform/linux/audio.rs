//! Audio capture with PipeWire.
//!
//! Applications are linked one by one into a private, silent mixing node, so
//! Discord and our own playback can be left out. The regular playback links
//! of the applications stay untouched.

use crate::{
    clock::now_us,
    platform::{AudioSource, CHAT_APPS},
};
use anyhow::{Context, Result, anyhow};
use pipewire::{
    self as pw,
    context::ContextRc,
    core::CoreRc,
    keys,
    link::Link,
    main_loop::MainLoopRc,
    node::{Node, NodeChangeMask, NodeListener},
    properties::properties,
    registry::RegistryRc,
    spa::{
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
        },
        pod::{Object, Pod, Value, serialize::PodSerializer},
        sys::{SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR},
        utils::{Direction, SpaTypes, dict::DictRef},
    },
    stream::{StreamBox, StreamFlags},
    types::ObjectType,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

const RATE: u32 = 48_000;

/// One application's playback stream.
struct Playback {
    name: String,
    pid: u32,
    /// Everything that may identify the application, in lower case.
    identity: String,
}

struct Port {
    node: u32,
    output: bool,
    channel: String,
}

#[derive(Default)]
struct Graph {
    playback: HashMap<u32, Playback>,
    ports: HashMap<u32, Port>,
    /// Keeps the node proxies alive that deliver application details.
    bound: HashMap<u32, (Node, NodeListener)>,
    links: HashMap<(u32, u32), Link>,
    mixer: Option<u32>,
    capture: Option<u32>,
}

fn is_chat(p: &Playback) -> bool {
    CHAT_APPS.iter().any(|a| p.identity.contains(a)) || p.identity.contains("webrtc voiceengine")
}

fn is_self(p: &Playback) -> bool {
    p.pid == std::process::id() || p.identity.contains("nativecast")
}

fn wanted(source: &AudioSource, p: &Playback) -> bool {
    match source {
        AudioSource::Off => false,
        // Without a name nobody can tell whether it is Discord.
        AudioSource::System => !p.name.is_empty() && !is_chat(p) && !is_self(p),
        AudioSource::App { name, .. } => p.name.eq_ignore_ascii_case(name),
    }
}

fn describe(props: &DictRef) -> Playback {
    let get = |key: &str| props.get(key).unwrap_or_default().to_owned();
    let (binary, app, node) = (get("application.process.binary"), get("application.name"), get("node.name"));
    let name = [&binary, &app, &node].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
    Playback {
        name,
        pid: get("application.process.id").parse().unwrap_or(0),
        identity: format!("{binary}\n{app}\n{node}").to_lowercase(),
    }
}

struct Session {
    main_loop: MainLoopRc,
    core: CoreRc,
    registry: RegistryRc,
    graph: Rc<RefCell<Graph>>,
}

impl Session {
    fn connect() -> Result<Self> {
        pw::init();
        let main_loop = MainLoopRc::new(None)?;
        let context = ContextRc::new(&main_loop, None)?;
        let core = context.connect_rc(None).map_err(|_| anyhow!("PipeWire nicht erreichbar"))?;
        let registry = core.get_registry_rc()?;
        Ok(Self { main_loop, core, registry, graph: Default::default() })
    }

    /// Follows the PipeWire graph and calls `changed` after every update.
    fn watch(&self, mixer: String, capture: String, changed: impl Fn() + 'static) -> pw::registry::Listener {
        let changed = Rc::new(changed);
        let (graph, registry) = (self.graph.clone(), self.registry.downgrade());
        let removed = (self.graph.clone(), changed.clone());
        self.registry
            .add_listener_local()
            .global(move |global| {
                let Some(props) = global.props else { return };
                match global.type_ {
                    ObjectType::Node if props.get("node.name") == Some(&mixer) => {
                        graph.borrow_mut().mixer = Some(global.id);
                    }
                    ObjectType::Node if props.get("node.name") == Some(&capture) => {
                        graph.borrow_mut().capture = Some(global.id);
                    }
                    ObjectType::Node if props.get("media.class") == Some("Stream/Output/Audio") => {
                        // The registry only knows part of the properties.
                        let Some(node) = registry.upgrade().and_then(|r| r.bind::<Node, _>(global).ok()) else {
                            return;
                        };
                        let (id, graph2, changed) = (global.id, graph.clone(), changed.clone());
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                // Other changes arrive with an empty set of properties.
                                if info.change_mask().contains(NodeChangeMask::PROPS)
                                    && let Some(props) = info.props()
                                {
                                    graph2.borrow_mut().playback.insert(id, describe(props));
                                    changed();
                                }
                            })
                            .register();
                        graph.borrow_mut().bound.insert(global.id, (node, listener));
                    }
                    ObjectType::Port => {
                        let port = Port {
                            node: props.get("node.id").and_then(|v| v.parse().ok()).unwrap_or(0),
                            output: props.get("port.direction") == Some("out"),
                            channel: props.get("audio.channel").unwrap_or("MONO").to_owned(),
                        };
                        graph.borrow_mut().ports.insert(global.id, port);
                    }
                    _ => return,
                }
                changed();
            })
            .global_remove(move |id| {
                let (graph, changed) = &removed;
                let mut g = graph.borrow_mut();
                g.playback.remove(&id);
                g.ports.remove(&id);
                g.links.retain(|(output, input), _| *output != id && *input != id);
                let gone = g.bound.remove(&id);
                drop(g);
                drop(gone);
                changed();
            })
            .register()
    }
}

/// Creates the links that are missing from wanted streams to the mixer and from
/// there to our capture stream. The session manager is not asked to attach the
/// capture, because it may choose the speakers, where Discord plays as well.
fn relink(core: &CoreRc, graph: &RefCell<Graph>, source: &AudioSource) {
    {
        // An application may tell its name only after it was linked.
        let Graph { links, ports, playback, .. } = &mut *graph.borrow_mut();
        links.retain(|(output, _), _| {
            let app = ports.get(output).and_then(|port| playback.get(&port.node));
            app.is_none_or(|p| wanted(source, p))
        });
    }
    let mut missing = Vec::new();
    {
        let g = graph.borrow();
        let Some(mixer) = g.mixer else { return };
        let inputs: Vec<_> = g.ports.iter().filter(|(_, p)| p.node == mixer && !p.output).collect();
        for (&output, port) in g.ports.iter().filter(|(_, p)| p.output && p.node == mixer) {
            for (&input, target) in g.ports.iter().filter(|(_, p)| !p.output && Some(p.node) == g.capture) {
                if port.channel == target.channel && !g.links.contains_key(&(output, input)) {
                    missing.push((mixer, output, target.node, input));
                }
            }
        }
        for (&output, port) in g.ports.iter().filter(|(_, p)| p.output) {
            if !g.playback.get(&port.node).is_some_and(|p| wanted(source, p)) {
                continue;
            }
            for &(&input, target) in &inputs {
                let left_or_right = ["FL", "FR"].contains(&port.channel.as_str());
                let matches = port.channel == target.channel || !left_or_right;
                if matches && !g.links.contains_key(&(output, input)) {
                    missing.push((port.node, output, mixer, input));
                }
            }
        }
    }
    for (from_node, output, to_node, input) in missing {
        let props = properties! {
            "link.output.node" => from_node.to_string(),
            "link.output.port" => output.to_string(),
            "link.input.node" => to_node.to_string(),
            "link.input.port" => input.to_string(),
            "object.linger" => "false",
        };
        match core.create_object::<Link>("link-factory", &props) {
            Ok(link) => {
                graph.borrow_mut().links.insert((output, input), link);
            }
            Err(e) => eprintln!("PipeWire-Link: {e}"),
        }
    }
}

/// Applications that currently play sound.
pub fn list_audio_apps() -> Vec<AudioSource> {
    let result = (|| {
        let session = Session::connect()?;
        let _listener = session.watch(String::new(), String::new(), || {});
        // First round lists the nodes, the second one delivers their details.
        let main_loop = session.main_loop.clone();
        let core = session.core.clone();
        let rounds = std::cell::Cell::new(0);
        let _done = session
            .core
            .add_listener_local()
            .done(move |_, _| {
                rounds.set(rounds.get() + 1);
                if rounds.get() == 2 || core.sync(0).is_err() {
                    main_loop.quit();
                }
            })
            .register();
        session.core.sync(0)?;
        let main_loop = session.main_loop.clone();
        let timeout = session.main_loop.loop_().add_timer(move |_| main_loop.quit());
        timeout.update_timer(Some(Duration::from_millis(500)), None);
        session.main_loop.run();
        let graph = session.graph.borrow();
        let apps = graph.playback.values().filter(|p| !is_chat(p) && !is_self(p) && !p.name.is_empty());
        let mut apps: Vec<_> = apps.map(|p| p.name.clone()).collect();
        apps.sort_by_key(|n| n.to_lowercase());
        apps.dedup();
        anyhow::Ok(apps)
    })();
    match result {
        Ok(apps) => apps.into_iter().map(|name| AudioSource::App { pid: 0, name }).collect(),
        Err(e) => {
            eprintln!("Audio-Apps: {e:#}");
            Vec::new()
        }
    }
}

/// Captures 48 kHz stereo until stopped. Blocks the calling thread.
pub fn run_audio(source: &AudioSource, stop: &AtomicBool, sink: &mut dyn FnMut(&[f32], u64)) -> Result<()> {
    if *source == AudioSource::Off {
        return Ok(());
    }
    let (data_tx, data_rx) = mpsc::channel();
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let source = source.clone();
    let thread =
        std::thread::Builder::new().name("pipewire".into()).spawn(move || pipewire_thread(source, data_tx, quit_rx))?;
    while !stop.load(Relaxed) {
        match data_rx.recv_timeout(Duration::from_millis(100)) {
            Ok((samples, pts)) => sink(&samples, pts),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = quit_tx.send(());
    thread.join().map_err(|_| anyhow!("Audioaufnahme abgestürzt"))?
}

fn pipewire_thread(
    source: AudioSource,
    data: mpsc::Sender<(Vec<f32>, u64)>,
    quit: pw::channel::Receiver<()>,
) -> Result<()> {
    let session = Session::connect()?;
    let main_loop = session.main_loop.clone();
    let _quit = quit.attach(session.main_loop.loop_(), move |_| main_loop.quit());

    let mixer_name = format!("nativecast-mixer-{}", std::process::id());
    let capture_name = format!("nativecast-capture-{}", std::process::id());
    let _mixer = session
        .core
        .create_object::<Node>(
            "adapter",
            &properties! {
                "factory.name" => "support.null-audio-sink",
                "node.name" => mixer_name.as_str(),
                "node.description" => "nativecast",
                "media.class" => "Audio/Sink/Internal",
                "audio.position" => "FL,FR",
                "monitor.channel-volumes" => "false",
                "object.linger" => "false",
            },
        )
        .context("PipeWire-Mixer nicht erstellbar")?;

    let _listener = {
        let (core, graph) = (session.core.downgrade(), session.graph.clone());
        session.watch(mixer_name, capture_name.clone(), move || {
            if let Some(core) = core.upgrade() {
                relink(&core, &graph, &source);
            }
        })
    };

    let stream = StreamBox::new(
        &session.core,
        &capture_name,
        properties! {
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_ROLE => "Production",
            "node.name" => capture_name.as_str(),
            "node.latency" => "480/48000",
        },
    )?;
    let _process = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let Some(d) = buffer.datas_mut().first_mut() else { continue };
                let (offset, size) = (d.chunk().offset() as usize, d.chunk().size() as usize);
                let Some(raw) = d.data().and_then(|raw| raw.get(offset..offset + size)) else { continue };
                let samples: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                let duration = samples.len() as u64 / 2 * 1_000_000 / RATE as u64;
                let _ = data.send((samples, now_us().saturating_sub(duration)));
            }
        })
        .register()?;

    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let mut position = info.position();
    position[..2].copy_from_slice(&[SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR]);
    info.set_position(position);
    let object = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let format = PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .map_err(|_| anyhow!("Audioformat nicht darstellbar"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&format).context("Audioformat nicht darstellbar")?];
    stream.connect(Direction::Input, None, StreamFlags::MAP_BUFFERS, &mut params)?;

    session.main_loop.run();
    // Break the reference cycle between graph, nodes and listeners.
    let graph = std::mem::take(&mut *session.graph.borrow_mut());
    drop(graph);
    Ok(())
}
