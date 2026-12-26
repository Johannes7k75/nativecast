//! The window: share controls, viewer list and video tiles.

use crate::{
    config::Config,
    net::{self, Node},
    platform::{self, AudioSource, Source},
    proto::ShareCode,
    render::VideoRenderer,
    share::{Share, ShareConfig},
    watch::{Watch, WatchStatus},
};
use eframe::{
    egui::{self, Align2, Color32, Key, Rect, RichText, Sense, Vec2, ViewportCommand},
    egui_glow,
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const ACCENT: Color32 = Color32::from_rgb(88, 134, 255);
const WARN: Color32 = Color32::from_rgb(240, 170, 60);
const BAD: Color32 = Color32::from_rgb(240, 96, 96);
const GOOD: Color32 = Color32::from_rgb(90, 200, 130);
const RECENT: usize = 5;
const HOME_SIZE: Vec2 = Vec2::new(460.0, 640.0);

struct Tile {
    watch: Arc<Watch>,
    renderer: Arc<Mutex<VideoRenderer>>,
    remembered: bool,
}

type SharedNode = Arc<Mutex<Option<Result<Arc<Node>, String>>>>;

pub struct App {
    rt: tokio::runtime::Runtime,
    cfg: Config,
    node: SharedNode,
    /// Code from the command line, opened once the network is up.
    autostart: Option<ShareCode>,
    name: String,
    sources: Vec<Source>,
    source: usize,
    audio_apps: Vec<AudioSource>,
    audio: AudioSource,
    fps: u32,
    mbit: u32,
    share: Option<Arc<Share>>,
    share_error: Option<String>,
    copied: Option<Instant>,
    code_input: String,
    code_error: Option<String>,
    tiles: Vec<Tile>,
    zoomed: Option<usize>,
    menu: bool,
    fullscreen: bool,
    last_motion: Instant,
    awake: bool,
    position: Option<egui::Pos2>,
}

pub fn run(autostart: Option<ShareCode>) -> eframe::Result {
    let cfg = Config::load();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("nativecast")
        .with_app_id("nativecast")
        .with_inner_size(HOME_SIZE)
        .with_min_inner_size([380.0, 320.0])
        // Lets automated tests open the window without stealing focus.
        .with_active(std::env::var_os("NATIVECAST_INACTIVE").is_none());
    if let Some(pos) = cfg.get("pos").and_then(parse_pos).filter(|p| platform::is_on_screen(p.x as i32, p.y as i32)) {
        viewport = viewport.with_position(pos);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("nativecast", options, Box::new(|cc| Ok(Box::new(App::new(cc, cfg, autostart)))))
}

fn parse_pos(s: &str) -> Option<egui::Pos2> {
    let (x, y) = s.split_once(',')?;
    Some(egui::pos2(x.parse().ok()?, y.parse().ok()?))
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, mut cfg: Config, autostart: Option<ShareCode>) -> Self {
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        cc.egui_ctx.all_styles_mut(|s| {
            s.spacing.item_spacing = Vec2::new(8.0, 8.0);
            s.spacing.button_padding = Vec2::new(12.0, 6.0);
            s.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.6);
        });
        let (secret, token) = net::load_identity(&mut cfg);
        let mut app = Self::offline(cfg, autostart);
        platform::set_parent_window(app.rt.handle(), cc);
        app.sources = platform::list_sources();
        app.audio_apps = platform::list_audio_apps();
        let (node, ctx, name) = (app.node.clone(), cc.egui_ctx.clone(), app.name.clone());
        app.rt.spawn(async move {
            let result = Node::start(secret, token, name).await.map_err(|e| format!("{e:#}"));
            *node.lock().unwrap() = Some(result);
            ctx.request_repaint();
        });
        app
    }

    fn offline(cfg: Config, autostart: Option<ShareCode>) -> Self {
        Self {
            rt: crate::runtime(),
            node: Default::default(),
            autostart,
            name: cfg.get("name").map(str::to_owned).unwrap_or_else(crate::default_name),
            sources: Vec::new(),
            source: 0,
            audio_apps: Vec::new(),
            audio: AudioSource::System,
            fps: cfg.get_num("fps").unwrap_or(60),
            mbit: cfg.get_num("mbit").unwrap_or(15).clamp(3, 60),
            cfg,
            share: None,
            share_error: None,
            copied: None,
            code_input: String::new(),
            code_error: None,
            tiles: Vec::new(),
            zoomed: None,
            menu: false,
            fullscreen: false,
            last_motion: Instant::now(),
            awake: false,
            position: None,
        }
    }

    fn node(&self) -> Option<Arc<Node>> {
        self.node.lock().unwrap().as_ref()?.as_ref().ok().cloned()
    }

    fn start_share(&mut self, ctx: &egui::Context) {
        let (Some(node), Some(source)) = (self.node(), self.sources.get(self.source)) else { return };
        let cfg = ShareConfig {
            source: source.id,
            fps: self.fps,
            bitrate: self.mbit * 1_000_000,
            audio: self.audio.clone(),
            remember: None,
        };
        self.share_error = None;
        let ctx = ctx.clone();
        let share = Share::start(self.rt.handle(), cfg, move || ctx.request_repaint());
        node.set_share(Some(share.clone()));
        self.share = Some(share);
    }

    fn start_watch(&mut self, ctx: &egui::Context, code: ShareCode) {
        let Some(node) = self.node() else { return };
        if code.id == node.code.id {
            self.code_error = Some("Das ist dein eigener Code".into());
            return;
        }
        if self.tiles.iter().any(|t| t.watch.code == code) {
            return;
        }
        if self.tiles.is_empty() && !self.fullscreen {
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(1120.0, 630.0)));
        }
        let repaint = ctx.clone();
        let watch = Watch::start(self.rt.handle(), node, code, move || {
            // An immediate request would draw every picture twice.
            repaint.request_repaint_after(Duration::from_nanos(1))
        });
        self.tiles.push(Tile { watch, renderer: Default::default(), remembered: false });
        self.code_input.clear();
        self.code_error = None;
        self.menu = false;
    }

    fn recent(&self) -> Vec<(ShareCode, String)> {
        (0..RECENT)
            .filter_map(|i| {
                let (code, name) = self.cfg.get(&format!("recent{i}"))?.split_once(' ')?;
                Some((code.parse().ok()?, name.to_owned()))
            })
            .collect()
    }

    fn remember(&mut self, code: ShareCode, name: String) {
        let mut list = self.recent();
        list.retain(|(c, _)| *c != code);
        list.insert(0, (code, name));
        for (i, (code, name)) in list.into_iter().take(RECENT).enumerate() {
            self.cfg.set(&format!("recent{i}"), format!("{code} {name}"));
        }
    }

    fn home(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(4.0);
            match self.node.lock().unwrap().as_ref() {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("Netzwerk startet…");
                    });
                }
                Some(Err(e)) => {
                    ui.colored_label(BAD, e);
                }
                Some(Ok(_)) => {}
            }
            card(ui, "Streamen", |ui| match self.share.clone() {
                Some(share) => self.sharing(ui, &share),
                None => self.share_setup(ui),
            });
            card(ui, "Zuschauen", |ui| self.join(ui));
            card(ui, "Dein Name", |ui| {
                let edit = egui::TextEdit::singleline(&mut self.name).char_limit(30).desired_width(f32::INFINITY);
                if ui.add(edit).lost_focus() {
                    self.cfg.set("name", &self.name);
                    if let Some(n) = self.node() {
                        *n.name.lock().unwrap() = self.name.clone();
                    }
                }
            });
        });
    }

    fn share_setup(&mut self, ui: &mut egui::Ui) {
        let width = ui.available_width() - 90.0;
        egui::Grid::new("setup").num_columns(2).min_col_width(70.0).show(ui, |ui| {
            ui.label("Bild");
            let label = |s: &Source| shorten(&s.label, 42);
            let selected = self.sources.get(self.source).map(label).unwrap_or_default();
            let combo = egui::ComboBox::from_id_salt("source").width(width).selected_text(selected);
            let response = combo.show_ui(ui, |ui| {
                for (i, s) in self.sources.iter().enumerate() {
                    ui.selectable_value(&mut self.source, i, label(s));
                }
            });
            if response.response.clicked() {
                let current = self.sources.get(self.source).map(|s| s.id);
                self.sources = platform::list_sources();
                self.source = self.sources.iter().position(|s| Some(s.id) == current).unwrap_or(0);
            }
            ui.end_row();

            ui.label("Ton");
            let combo = egui::ComboBox::from_id_salt("audio").width(width).selected_text(audio_label(&self.audio));
            let response = combo.show_ui(ui, |ui| {
                for a in [AudioSource::System, AudioSource::Off].iter().chain(&self.audio_apps) {
                    ui.selectable_value(&mut self.audio, a.clone(), audio_label(a));
                }
            });
            if response.response.clicked() {
                self.audio_apps = platform::list_audio_apps();
            }
            ui.end_row();

            ui.label("Bilder/s");
            ui.horizontal(|ui| {
                for fps in [30, 60] {
                    if ui.selectable_value(&mut self.fps, fps, fps.to_string()).clicked() {
                        self.cfg.set("fps", fps);
                    }
                }
            });
            ui.end_row();

            ui.label("Qualität");
            let slider = egui::Slider::new(&mut self.mbit, 3..=60).suffix(" Mbit/s").logarithmic(true);
            if ui.add(slider).changed() {
                self.cfg.set("mbit", self.mbit);
            }
            ui.end_row();
        });
        ui.weak("Upload-Bedarf: Qualität × Zuschauer. Bei Engpässen wird automatisch reduziert.");
        if self.audio == AudioSource::System && !self.tiles.is_empty() {
            ui.colored_label(
                WARN,
                "Du schaust gerade selbst zu: Wähle beim Ton eine einzelne App, sonst hören andere ein Echo.",
            );
        }
        if let Some(e) = &self.share_error {
            ui.colored_label(BAD, e);
        }
        let ready = self.node().is_some() && !self.sources.is_empty();
        let button = egui::Button::new(RichText::new("Stream starten").strong().color(Color32::WHITE)).fill(ACCENT);
        let clicked =
            ui.vertical_centered_justified(|ui| ui.add_enabled(ready, button.min_size(Vec2::new(0.0, 34.0))).clicked());
        if clicked.inner {
            self.start_share(&ui.ctx().clone());
        }
    }

    fn sharing(&mut self, ui: &mut egui::Ui, share: &Arc<Share>) {
        let status = share.status();
        if share.is_closed() {
            self.share_error = status.error;
            self.share = None;
            return;
        }
        let Some(node) = self.node() else { return };
        if !status.ready {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Warte auf die Auswahl im Systemdialog…");
            });
            if ui.button("Abbrechen").clicked() {
                node.set_share(None);
                self.share = None;
            }
            return;
        }
        ui.label("Diesen Code verschicken (er bleibt immer gleich):");
        let code = node.code.to_string();
        ui.add(egui::Label::new(RichText::new(&code).monospace().small()).wrap());
        let just_copied = self.copied.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
        ui.horizontal(|ui| {
            let text = if just_copied { "Kopiert" } else { "Code kopieren" };
            if ui.add(egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(ACCENT)).clicked() {
                ui.ctx().copy_text(code);
                self.copied = Some(Instant::now());
                ui.ctx().request_repaint_after(Duration::from_secs(2));
            }
            if ui.button("Stream beenden").clicked() {
                node.set_share(None);
                self.share = None;
            }
        });
        ui.separator();
        match (&status.error, &status.format) {
            (Some(e), _) => {
                ui.colored_label(BAD, e);
            }
            (None, Some((w, h, encoder))) => {
                ui.colored_label(GOOD, format!("Live: {w}×{h}, {:.0} fps, {:.1} Mbit/s", status.fps, status.mbps));
                ui.weak(encoder);
            }
            _ => {
                ui.weak("Bereit. Encoder läuft erst, wenn jemand zuschaut.");
            }
        }
        if let Some(e) = &status.audio_error {
            ui.colored_label(WARN, format!("Ton: {e}"));
        }
        for v in share.viewers() {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&v.name).strong());
                ui.label(path_label(v.relay, v.rtt_ms));
            });
        }
    }

    fn join(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut open = None;
        ui.horizontal(|ui| {
            let edit = egui::TextEdit::singleline(&mut self.code_input)
                .hint_text("Code einfügen")
                .desired_width(ui.available_width() - 110.0);
            let entered = ui.add(edit).lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let ready = self.node().is_some() && !self.code_input.trim().is_empty();
            if ui.add_enabled(ready, egui::Button::new("Verbinden")).clicked() || (entered && ready) {
                match self.code_input.parse() {
                    Ok(code) => open = Some(code),
                    Err(e) => self.code_error = Some(format!("{e:#}")),
                }
            }
        });
        if let Some(e) = &self.code_error {
            ui.colored_label(BAD, e);
        }
        let recent = self.recent();
        if !recent.is_empty() {
            ui.weak("Zuletzt:");
            ui.horizontal_wrapped(|ui| {
                for (code, name) in recent {
                    if ui.add_enabled(self.node().is_some(), egui::Button::new(name)).clicked() {
                        open = Some(code);
                    }
                }
            });
        }
        if let Some(code) = open {
            self.start_watch(&ctx, code);
        }
    }

    fn videos(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let area = ui.max_rect();
        ui.painter().rect_filled(area, 0.0, Color32::BLACK);
        let shown: Vec<usize> = match self.zoomed {
            Some(i) if i < self.tiles.len() => vec![i],
            _ => (0..self.tiles.len()).collect(),
        };
        let columns = (shown.len() as f32).sqrt().ceil() as usize;
        let rows = shown.len().div_ceil(columns.max(1));
        let cell = Vec2::new(area.width() / columns as f32, area.height() / rows as f32);

        let moved = |e: &egui::Event| matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. });
        if ui.input(|i| i.events.iter().any(moved) || i.pointer.any_down()) {
            self.last_motion = Instant::now();
        }
        let idle = self.last_motion.elapsed();
        let controls = idle < Duration::from_millis(2500) || self.menu;
        if controls {
            ui.ctx().request_repaint_after(Duration::from_millis(2600).saturating_sub(idle));
        } else if self.fullscreen {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }

        let mut close = None;
        for (n, &i) in shown.iter().enumerate() {
            let min = area.min + Vec2::new((n % columns) as f32 * cell.x, (n / columns) as f32 * cell.y);
            let rect = Rect::from_min_size(min, cell);
            let response = ui.interact(rect, ui.scope_id().with(("tile", i)), Sense::click());
            if response.double_clicked() {
                self.set_fullscreen(ui.ctx(), !self.fullscreen);
            } else if response.clicked() && self.tiles.len() > 1 {
                self.zoomed = if self.zoomed.is_some() { None } else { Some(i) };
            }
            paint_tile(ui, rect, &self.tiles[i]);
            if controls && self.tile_controls(ui, rect, i) {
                close = Some(i);
            }
        }
        if let Some(i) = close {
            self.close_tile(ui.ctx(), frame, i);
        }
    }

    /// Overlay bar of one video. Returns true if it should be closed.
    fn tile_controls(&mut self, ui: &mut egui::Ui, rect: Rect, index: usize) -> bool {
        let mut close = false;
        let mut toggle_fullscreen = false;
        let bar = Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 44.0), rect.max);
        ui.painter().rect_filled(bar, 0.0, Color32::from_black_alpha(170));
        let mut bar_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(bar.shrink2(Vec2::new(10.0, 8.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let watch = self.tiles[index].watch.clone();
        if bar_ui.button("Menü").clicked() {
            self.menu = !self.menu;
        }
        let mut volume = watch.volume() * 100.0;
        bar_ui.label("Ton");
        bar_ui.spacing_mut().slider_width = 90.0;
        if bar_ui.add(egui::Slider::new(&mut volume, 0.0..=150.0).show_value(false)).changed() {
            watch.set_volume(volume / 100.0);
        }
        let s = watch.stats();
        if s.width > 0 {
            let text = format!("{}×{}  {:.0} fps  {:.1} Mbit/s", s.width, s.height, s.fps, s.mbps);
            bar_ui.label(text).on_hover_text(format!("Puffer {} ms, {} Bilder ausgelassen", s.delay_ms, s.skipped));
            bar_ui.label(path_label(s.relay, s.rtt_ms));
        }
        bar_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            close = ui.button("Trennen").clicked();
            toggle_fullscreen = ui.button("Vollbild").on_hover_text("F11 oder Doppelklick").clicked();
        });
        if toggle_fullscreen {
            self.set_fullscreen(ui.ctx(), !self.fullscreen);
        }
        close
    }

    fn close_tile(&mut self, ctx: &egui::Context, frame: &eframe::Frame, index: usize) {
        let tile = self.tiles.remove(index);
        tile.watch.stop();
        if let Some(gl) = frame.gl() {
            tile.renderer.lock().unwrap().destroy(gl);
        }
        self.zoomed = None;
        if self.tiles.is_empty() {
            self.menu = false;
            self.set_fullscreen(ctx, false);
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(HOME_SIZE));
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(on));
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.node().is_some()
            && let Some(code) = self.autostart.take()
        {
            self.start_watch(&ctx, code);
        }
        let mut remember = Vec::new();
        for t in &mut self.tiles {
            if !t.remembered && t.watch.status() == WatchStatus::Playing {
                t.remembered = true;
                let name = t.watch.host_name.lock().unwrap().clone();
                remember.push((t.watch.code, if name.is_empty() { "Unbenannt".into() } else { name }));
            }
        }
        for (code, name) in remember {
            self.remember(code, name);
        }
        if !self.fullscreen {
            self.position = ctx.input(|i| i.viewport().outer_rect).map(|r| r.min).or(self.position);
        }
        let busy = !self.tiles.is_empty() || self.share.is_some();
        if busy != self.awake {
            self.awake = busy;
            platform::keep_awake(self.rt.handle(), busy);
        }

        if self.tiles.is_empty() {
            egui::CentralPanel::default().show(ui, |ui| self.home(ui));
            return;
        }
        if ctx.input(|i| i.key_pressed(Key::F11)) {
            self.set_fullscreen(&ctx, !self.fullscreen);
        }
        if self.fullscreen && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.set_fullscreen(&ctx, false);
        }
        if self.menu {
            egui::Panel::left("menu").exact_size(420.0).show(ui, |ui| self.home(ui));
        }
        egui::CentralPanel::no_frame().show(ui, |ui| self.videos(ui, frame));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(p) = self.position {
            self.cfg.set("pos", format!("{},{}", p.x.round(), p.y.round()));
        }
        for t in &self.tiles {
            t.watch.stop();
        }
        if let Some(node) = self.node() {
            net::close(&self.rt, &node);
        }
    }
}

fn paint_tile(ui: &egui::Ui, rect: Rect, tile: &Tile) {
    if let Some(frame) = tile.watch.frame() {
        let picture = Vec2::new(frame.width as f32, frame.height as f32);
        let scale = (rect.width() / picture.x).min(rect.height() / picture.y);
        let target = Rect::from_center_size(rect.center(), picture * scale);
        let renderer = tile.renderer.clone();
        let callback = egui_glow::CallbackFn::new(move |_, painter| {
            renderer.lock().unwrap().paint(painter.gl(), &frame);
        });
        ui.painter().add(egui::PaintCallback { rect: target, callback: Arc::new(callback) });
        return;
    }
    let text = match tile.watch.status() {
        WatchStatus::Connecting => "Verbinde…".to_owned(),
        WatchStatus::Playing => "Warte auf Bild…".to_owned(),
        WatchStatus::Waiting(reason) => format!("{reason}\nVersuche es weiter…"),
        WatchStatus::Failed(reason) => reason,
    };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, egui::FontId::proportional(18.0), Color32::GRAY);
}

fn card(ui: &mut egui::Ui, title: &str, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).inner_margin(14.0).corner_radius(8.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).strong().size(17.0));
        content(ui);
    });
    ui.add_space(4.0);
}

fn path_label(relay: bool, rtt_ms: u32) -> RichText {
    if relay {
        RichText::new(format!("über Relay, {rtt_ms} ms")).color(WARN)
    } else {
        RichText::new(format!("direkt, {rtt_ms} ms")).color(GOOD)
    }
}

fn audio_label(a: &AudioSource) -> String {
    match a {
        AudioSource::Off => "Kein Ton".into(),
        AudioSource::System => "Alles außer Discord".into(),
        AudioSource::App { name, .. } => format!("Nur {name}"),
    }
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_owned() } else { s.chars().take(max - 1).chain(['…']).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, Pos2, RawInput, pos2};

    const SIZE: Vec2 = Vec2::new(1000.0, 600.0);

    struct Harness {
        app: App,
        ctx: egui::Context,
        time: f64,
    }

    impl Harness {
        fn new(tiles: u8) -> Self {
            let mut app = App::offline(Config::in_memory(), None);
            for i in 0..tiles {
                let code = ShareCode { id: iroh::SecretKey::from_bytes(&[i + 1; 32]).public(), token: [i; 16] };
                app.tiles.push(Tile {
                    watch: Watch::new(code, || {}),
                    renderer: Default::default(),
                    remembered: false,
                });
            }
            let mut h = Self { app, ctx: egui::Context::default(), time: 0.0 };
            h.frame(vec![]);
            h
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 0.05;
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, SIZE));
            let input = RawInput { screen_rect, time: Some(self.time), events, ..Default::default() };
            let mut frame = eframe::Frame::_new_kittest();
            let app = &mut self.app;
            let mut output = self.ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame));
            output.textures_delta.clear();
        }

        fn click(&mut self, pos: Pos2) {
            self.frame(vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let modifiers = Default::default();
                self.frame(vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers }]);
            }
            self.frame(vec![]);
        }
    }

    #[test]
    fn menu_button_opens_the_side_panel_and_closes_it_again() {
        let mut h = Harness::new(1);
        h.click(pos2(30.0, SIZE.y - 22.0));
        assert!(h.app.menu);
        // The bar has moved to the right of the 420 pt wide panel.
        h.click(pos2(460.0, SIZE.y - 22.0));
        assert!(!h.app.menu);
    }

    #[test]
    fn disconnect_button_closes_the_stream() {
        let mut h = Harness::new(1);
        h.click(pos2(SIZE.x - 40.0, SIZE.y - 22.0));
        assert!(h.app.tiles.is_empty());
        h.frame(vec![]);
    }

    #[test]
    fn double_click_toggles_fullscreen_and_escape_leaves_it() {
        let mut h = Harness::new(1);
        h.click(pos2(500.0, 200.0));
        h.click(pos2(500.0, 200.0));
        assert!(h.app.fullscreen);
        let key = Key::Escape;
        h.frame(vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }]);
        assert!(!h.app.fullscreen);
    }

    #[test]
    fn click_zooms_one_of_several_streams() {
        let mut h = Harness::new(2);
        h.click(pos2(750.0, 200.0));
        assert_eq!(h.app.zoomed, Some(1));
        h.time += 1.0;
        h.click(pos2(750.0, 200.0));
        assert_eq!(h.app.zoomed, None);
    }
}
