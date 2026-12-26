//! Audio capture with PipeWire.
//!
//! Applications are linked one by one into a private, silent mixing node, so
//! Discord and our own playback can be left out. The regular playback links
//! of the applications stay untouched.

use crate::{
    audio_select::{self, AudioSelection, is_chat},
    clock::now_us,
};
use anyhow::{Context, Result, anyhow};
use pipewire::{
    self as pw,
    client::{Client, ClientChangeMask, ClientListener},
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

/// What a node or its client tells about the application.
#[derive(Clone, Default)]
struct Identity {
    binary: String,
    app: String,
    node: String,
    pid: u32,
}

impl Identity {
    fn new(props: &DictRef) -> Self {
        let get = |key: &str| props.get(key).unwrap_or_default().to_owned();
        Self {
            binary: get("application.process.binary"),
            app: get("application.name"),
            node: get("node.name"),
            pid: get("application.process.id").parse().unwrap_or(0),
        }
    }
}

/// One application's playback stream.
struct Playback {
    identity: Identity,
    client: Option<u32>,
    /// Passes on what others play, like the channels of a virtual mixer. The
    /// applications behind it are captured themselves.
    relay: bool,
}

/// An application as far as it is known.
struct App {
    name: String,
    chat: bool,
    own: bool,
}

struct Port {
    node: u32,
    output: bool,
    channel: String,
}

#[derive(Default)]
struct Graph {
    playback: HashMap<u32, Playback>,
    clients: HashMap<u32, Identity>,
    ports: HashMap<u32, Port>,
    /// Keeps the node proxies alive that deliver application details.
    bound: HashMap<u32, (Node, NodeListener)>,
    bound_clients: HashMap<u32, (Client, ClientListener)>,
    links: HashMap<(u32, u32), Link>,
    mixer: Option<u32>,
    capture: Option<u32>,
}

impl Playback {
    fn new(props: &DictRef) -> Self {
        Self {
            identity: Identity::new(props),
            client: props.get("client.id").and_then(|v| v.parse().ok()),
            relay: props.get("node.link-group").is_some(),
        }
    }

    /// Streams through ALSA do not name their executable, but their client does.
    /// The name stays empty until the client has told it.
    fn app(&self, clients: &HashMap<u32, Identity>) -> App {
        let own = &self.identity;
        let client = self.client.and_then(|id| clients.get(&id)).cloned();
        let waiting = own.binary.is_empty() && self.client.is_some() && client.is_none();
        let mut client = client.unwrap_or_default();
        if client.binary.starts_with("pipewire") || client.binary == "wireplumber" {
            client = Identity::default();
        }
        let names = [&own.binary, &client.binary, &own.app, &client.app, &own.node];
        let name = names.into_iter().find(|s| !s.is_empty() && !waiting).cloned().unwrap_or_default();
        let all = names.map(String::as_str).join("\n");
        let pid = std::process::id();
        App { name, chat: is_chat(&all), own: own.pid == pid || client.pid == pid || all.contains("nativecast") }
    }
}

impl Graph {
    fn wanted(&self, node: u32, selection: &AudioSelection) -> bool {
        self.playback.get(&node).is_some_and(|p| {
            let app = p.app(&self.clients);
            !p.relay && !app.own && selection.wants(&app.name, app.chat)
        })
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
                                    graph2.borrow_mut().playback.insert(id, Playback::new(props));
                                    changed();
                                }
                            })
                            .register();
                        graph.borrow_mut().bound.insert(global.id, (node, listener));
                    }
                    ObjectType::Client => {
                        let Some(client) = registry.upgrade().and_then(|r| r.bind::<Client, _>(global).ok()) else {
                            return;
                        };
                        let (id, graph2, changed) = (global.id, graph.clone(), changed.clone());
                        let listener = client
                            .add_listener_local()
                            .info(move |info| {
                                if info.change_mask().contains(ClientChangeMask::PROPS)
                                    && let Some(props) = info.props()
                                {
                                    graph2.borrow_mut().clients.insert(id, Identity::new(props));
                                    changed();
                                }
                            })
                            .register();
                        graph.borrow_mut().bound_clients.insert(global.id, (client, listener));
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
                g.clients.remove(&id);
                g.ports.remove(&id);
                g.links.retain(|(output, input), _| *output != id && *input != id);
                let gone = (g.bound.remove(&id), g.bound_clients.remove(&id));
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
fn relink(core: &CoreRc, graph: &RefCell<Graph>, selection: &AudioSelection) {
    {
        // An application may tell its name only after it was linked.
        let g = &mut *graph.borrow_mut();
        let mut links = std::mem::take(&mut g.links);
        links.retain(|(output, _), _| {
            let node = g.ports.get(output).map(|port| port.node);
            node.is_none_or(|n| !g.playback.contains_key(&n) || g.wanted(n, selection))
        });
        g.links = links;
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
            if !g.wanted(port.node, selection) {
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
pub fn list_audio_apps() -> Vec<String> {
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
        let apps = graph.playback.values().filter(|p| !p.relay).map(|p| p.app(&graph.clients));
        anyhow::Ok(audio_select::menu(apps.filter(|a| !a.own).map(|a| (a.name, a.chat))))
    })();
    result.unwrap_or_else(|e| {
        eprintln!("Audio-Apps: {e:#}");
        Vec::new()
    })
}

/// Captures 48 kHz stereo until stopped. Blocks the calling thread.
pub fn run_audio(selection: &AudioSelection, stop: &AtomicBool, sink: &mut dyn FnMut(&[f32], u64)) -> Result<()> {
    if !selection.enabled {
        return Ok(());
    }
    let (data_tx, data_rx) = mpsc::channel();
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let selection = selection.clone();
    let thread = std::thread::Builder::new()
        .name("pipewire".into())
        .spawn(move || pipewire_thread(selection, data_tx, quit_rx))?;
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
    selection: AudioSelection,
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
                relink(&core, &graph, &selection);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(props: &[(&str, &str)]) -> Playback {
        let mut all = pw::properties::PropertiesBox::new();
        props.iter().for_each(|(k, v)| all.insert(*k, *v));
        Playback::new(all.dict())
    }

    #[test]
    fn channels_of_a_virtual_mixer_are_no_applications() {
        let channel =
            [("node.name", "output.OpenXLR_ch_voicechat_OpenXLR_mix_monitor"), ("node.link-group", "combine-sink-1")];
        let mut g = Graph::default();
        g.playback.insert(1, stream(&channel));
        g.playback.insert(2, stream(&[("application.process.binary", "firefox")]));
        assert!(!g.wanted(1, &AudioSelection::everything()));
        assert!(g.wanted(2, &AudioSelection::default()));
    }

    #[test]
    fn alsa_streams_are_named_after_their_client() {
        let alsa = [("application.name", "PipeWire ALSA [ytm-rs]"), ("client.id", "7")];
        let mut g = Graph::default();
        g.playback.insert(1, stream(&alsa));
        // Nobody knows yet whether this is an excluded application.
        assert!(!g.wanted(1, &AudioSelection::default()));
        g.clients.insert(7, Identity { binary: "ytm-rs".into(), ..Default::default() });
        assert_eq!(g.playback[&1].app(&g.clients).name, "ytm-rs");
        assert!(g.wanted(1, &AudioSelection::default()));
        let without = AudioSelection { exclude: vec!["ytm-rs".into()], ..AudioSelection::everything() };
        assert!(!g.wanted(1, &without));
    }
}
