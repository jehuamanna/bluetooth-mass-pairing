use crate::audio::COMBINED_SINK;
use crate::bt::BtAction;
use crate::worker::{self, Cmd, Msg, Snapshot, DEFAULT_LATENCY_MS};
use eframe::egui::{self, Color32, RichText};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const GREEN: Color32 = Color32::from_rgb(90, 200, 120);
const AMBER: Color32 = Color32::from_rgb(230, 170, 60);
const RED: Color32 = Color32::from_rgb(230, 90, 90);
/// How long a locally edited slider value wins over the polled value.
const EDIT_HOLD: Duration = Duration::from_millis(1500);
/// Several A2DP streams on one adapter share its radio; above this, warn the user.
const BT_AUDIO_WARN: usize = 4;

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Devices,
    Combined,
    Routing,
}

pub struct HubApp {
    tx: Sender<Cmd>,
    rx: Receiver<Msg>,
    snap: Snapshot,
    has_snapshot: bool,
    logs: VecDeque<(String, bool)>,
    tab: Tab,
    show_all_bt: bool,
    confirm_remove: Option<String>,
    /// (device path, target adapter path) awaiting confirmation.
    confirm_move: Option<(String, String)>,
    /// Locally edited slider values (volume / latency) keyed by "vol:<sink>" or "lat:<sink>".
    edits: HashMap<String, (f32, Instant)>,
}

impl HubApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        worker::spawn(cc.egui_ctx.clone(), msg_tx, cmd_tx.clone(), cmd_rx);
        // `--play-all`: same as pressing "Play on all connected" at startup (handy for a hotkey).
        if std::env::args().any(|a| a == "--play-all") {
            let _ = cmd_tx.send(Cmd::PlayOnAllConnected);
        }
        Self {
            tx: cmd_tx,
            rx: msg_rx,
            snap: Snapshot::default(),
            has_snapshot: false,
            logs: VecDeque::new(),
            // `--tab devices|combined|routing` picks the starting tab.
            tab: match std::env::args().skip_while(|a| a != "--tab").nth(1).as_deref() {
                Some("combined") => Tab::Combined,
                Some("routing") => Tab::Routing,
                _ => Tab::Devices,
            },
            show_all_bt: false,
            confirm_remove: None,
            confirm_move: None,
            edits: HashMap::new(),
        }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// A slider whose value comes from the system but is held locally while the user edits it.
    /// Returns `Some(value)` when it should be applied.
    fn held_slider(
        &mut self,
        ui: &mut egui::Ui,
        key: String,
        system_value: f32,
        range: std::ops::RangeInclusive<f32>,
        suffix: &str,
        apply_while_dragging: bool,
    ) -> Option<f32> {
        let mut v = match self.edits.get(&key) {
            Some((v, t)) if t.elapsed() < EDIT_HOLD => *v,
            _ => system_value,
        };
        let r = ui.add(egui::Slider::new(&mut v, range).suffix(suffix).integer());
        if r.changed() || r.dragged() {
            self.edits.insert(key.clone(), (v, Instant::now()));
            ui.ctx().request_repaint_after(EDIT_HOLD);
        }
        let commit = if apply_while_dragging {
            r.changed()
        } else {
            r.drag_stopped() || (r.changed() && !r.dragged())
        };
        commit.then_some(v)
    }

    // ------------------------------------------------------------------ devices

    fn devices_tab(&mut self, ui: &mut egui::Ui) {
        let snap = self.snap.clone();

        let bt_outputs = snap.audio.sinks.iter().filter(|s| s.bt_mac.is_some()).count();
        ui.horizontal_wrapped(|ui| {
            let play = egui::Button::new(RichText::new(format!("▶ Play on all connected ({bt_outputs})")).strong())
                .fill(Color32::from_rgb(40, 110, 70));
            if ui
                .add_enabled(bt_outputs > 0, play)
                .on_hover_text("Add every connected headset to the combined output, turn it on, and move playing apps onto it")
                .clicked()
            {
                self.send(Cmd::PlayOnAllConnected);
            }
            ui.separator();
            if snap.scanning {
                ui.add_enabled(false, egui::Button::new("Scanning…"));
                ui.spinner();
            } else if ui.button("🔍 Scan for devices").clicked() {
                self.send(Cmd::Scan);
            }
            if ui.button("Connect all paired").on_hover_text("Connect every paired audio device, one after another").clicked() {
                self.send(Cmd::ConnectAllPaired);
            }
            if ui.button("Disconnect all").clicked() {
                self.send(Cmd::DisconnectAll);
            }
            ui.separator();
            ui.checkbox(&mut self.show_all_bt, "Show non-audio devices");
        });

        for a in &snap.adapters {
            let on_adapter = snap.devices.iter().filter(|d| d.adapter == a.path && d.connected && d.is_audio).count();
            if on_adapter >= BT_AUDIO_WARN {
                ui.add_space(4.0);
                let advice = if snap.adapters.len() > 1 {
                    "Use “Move to …” to put some headsets on another adapter."
                } else {
                    "Prefer lower-bitrate codecs (SBC/AAC), or add a second USB Bluetooth adapter."
                };
                egui::Frame::group(ui.style()).fill(ui.visuals().faint_bg_color).show(ui, |ui| {
                    ui.label(RichText::new(format!(
                        "⚠ {on_adapter} Bluetooth audio devices share adapter {}. Expect dropouts or stutter. {advice}",
                        a.id()
                    )).color(AMBER));
                });
            }
        }
        ui.add_space(6.0);

        let devices: Vec<_> = snap.devices.iter().filter(|d| self.show_all_bt || d.is_audio).collect();
        if devices.is_empty() {
            ui.label("No devices yet. Press “Scan for devices” and put your headsets in pairing mode.");
            return;
        }

        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            let multi = snap.adapters.len() > 1;
            egui::Grid::new("devices").striped(true).num_columns(5).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.strong("Device");
                ui.strong("Adapter");
                ui.strong("Status");
                ui.strong("Battery");
                ui.strong("Actions");
                ui.end_row();

                for d in devices {
                    ui.vertical(|ui| {
                        ui.set_min_width(200.0);
                        ui.add(egui::Label::new(RichText::new(&d.name).strong()).extend());
                        ui.label(RichText::new(&d.mac).small().weak());
                    });
                    let adapter_id = d.adapter.rsplit('/').next().unwrap_or("");
                    ui.label(adapter_id);

                    // Link up but no PipeWire output: the audio profile (A2DP) never connected.
                    let no_audio = d.connected
                        && d.is_audio
                        && !snap.audio.sinks.iter().any(|s| s.bt_path.as_deref() == Some(d.path.as_str()));
                    let (status, color) = if no_audio {
                        ("Connected, no audio", AMBER)
                    } else if d.connected {
                        ("Connected", GREEN)
                    } else if d.paired {
                        ("Paired", ui.visuals().text_color())
                    } else {
                        ("New", AMBER)
                    };
                    ui.horizontal(|ui| {
                        let l = ui.label(RichText::new(status).color(color));
                        if no_audio {
                            l.on_hover_text(
                                "The Bluetooth link is up but the audio profile isn't. Usually the adapter is \
                                 crowded or the battery is low. Try “Fix audio”.",
                            );
                        }
                        if d.trusted {
                            ui.label(RichText::new("trusted").small().weak());
                        }
                    });

                    match d.battery {
                        Some(b) => ui.label(RichText::new(format!("{b}%")).color(if b <= 20 { RED } else { ui.visuals().text_color() })),
                        None => ui.label("—"),
                    };

                    ui.horizontal(|ui| {
                        if snap.busy.contains(&d.path) {
                            ui.spinner();
                            ui.label("working…");
                            return;
                        }
                        let mac = d.path.clone();
                        if no_audio && ui.button(RichText::new("Fix audio").color(AMBER)).on_hover_text("Disconnect and reconnect").clicked() {
                            self.send(Cmd::FixAudio(mac.clone()));
                        }
                        if d.connected {
                            if ui.button("Disconnect").clicked() {
                                self.send(Cmd::Bt(BtAction::Disconnect, mac.clone()));
                            }
                        } else if d.paired {
                            if ui.button("Connect").clicked() {
                                self.send(Cmd::Bt(BtAction::Connect, mac.clone()));
                            }
                        } else if ui.button("Pair & connect").clicked() {
                            self.send(Cmd::Bt(BtAction::PairAndConnect, mac.clone()));
                        }
                        if d.paired {
                            let (label, action) = if d.trusted { ("Untrust", BtAction::Untrust) } else { ("Trust", BtAction::Trust) };
                            if ui.button(label).on_hover_text("Trusted devices may reconnect automatically").clicked() {
                                self.send(Cmd::Bt(action, mac.clone()));
                            }
                        }
                        if multi && d.paired && d.is_audio {
                            for a in snap.adapters.iter().filter(|a| a.path != d.adapter && a.powered) {
                                let key = (mac.clone(), a.path.clone());
                                if self.confirm_move.as_ref() == Some(&key) {
                                    if ui.button(RichText::new(format!("Confirm move to {}", a.id())).color(AMBER)).clicked() {
                                        self.send(Cmd::Bt(BtAction::MoveTo(a.path.clone()), mac.clone()));
                                        self.confirm_move = None;
                                    }
                                    if ui.button("Cancel").clicked() {
                                        self.confirm_move = None;
                                    }
                                } else if ui
                                    .button(format!("Move to {}", a.id()))
                                    .on_hover_text(format!(
                                        "Unpair from {adapter_id} and pair through {} ({}). You'll need to put the headset in pairing mode.",
                                        a.id(), a.address
                                    ))
                                    .clicked()
                                {
                                    self.confirm_move = Some(key);
                                }
                            }
                        }
                        if self.confirm_remove.as_deref() == Some(mac.as_str()) {
                            if ui.button(RichText::new("Confirm remove").color(RED)).clicked() {
                                self.send(Cmd::Bt(BtAction::Remove, mac.clone()));
                                self.confirm_remove = None;
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_remove = None;
                            }
                        } else if ui.button("Remove").on_hover_text("Forget this device (you will need to pair again)").clicked() {
                            self.confirm_remove = Some(mac);
                        }
                    });
                    ui.end_row();
                }
            });
        });
    }

    // ------------------------------------------------------------------ combined

    fn combined_tab(&mut self, ui: &mut egui::Ui) {
        let snap = self.snap.clone();
        let cfg = &snap.config;
        let combined = snap.audio.combined();

        ui.horizontal_wrapped(|ui| {
            let mut on = cfg.combined_enabled;
            let label = if on { "🔊 Combined output: ON" } else { "🔇 Combined output: OFF" };
            if ui.toggle_value(&mut on, label).changed() {
                self.send(Cmd::SetCombined(on));
            }
            if let Some(c) = combined {
                if snap.audio.default_sink == COMBINED_SINK {
                    ui.label(RichText::new("Default output").color(GREEN));
                } else if ui.button("Make default").clicked() {
                    self.send(Cmd::SetDefault(c.name.clone()));
                }
                ui.separator();
                ui.label("Master volume");
                if let Some(v) = self.held_slider(ui, format!("vol:{COMBINED_SINK}"), c.volume as f32, 0.0..=150.0, "%", true) {
                    self.send(Cmd::SetVolume(COMBINED_SINK.into(), v as u32));
                }
            }
        });
        let mut auto = cfg.auto_add_bt;
        if ui
            .checkbox(&mut auto, "Auto-add headsets when they connect")
            .on_hover_text("While the combined output is on, newly connected Bluetooth outputs join it (unless you unticked them)")
            .changed()
        {
            self.send(Cmd::SetAutoAdd(auto));
        }
        ui.label(
            RichText::new(
                "Tick the outputs to play on together. If one device plays ahead of the others, \
                 raise its delay until they line up. Bluetooth devices usually need less delay than wired ones.",
            )
            .weak(),
        );
        ui.add_space(6.0);

        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("outputs").striped(true).num_columns(6).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.strong("Use");
                ui.strong("Output");
                ui.strong("Volume");
                ui.strong("Mute");
                ui.strong("Delay");
                ui.strong("");
                ui.end_row();

                for s in snap.audio.sinks.iter().filter(|s| s.name != COMBINED_SINK) {
                    let member = cfg.members.get(&s.name);
                    let mut on = member.is_some();
                    if ui.checkbox(&mut on, "").changed() {
                        self.send(Cmd::SetMember { sink: s.name.clone(), label: s.description.clone(), on });
                    }

                    ui.vertical(|ui| {
                        ui.set_min_width(220.0);
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(RichText::new(&s.description).strong()).truncate())
                                .on_hover_text(&s.name);
                            if s.bt_mac.is_some() {
                                ui.label(RichText::new("BT").small().color(Color32::from_rgb(100, 150, 240)));
                            }
                        });
                        let attached = snap.audio.loopbacks.iter().any(|l| l.sink == s.name);
                        let status = match (member.is_some(), cfg.combined_enabled, attached) {
                            (true, true, true) => RichText::new("in combined output").small().color(GREEN),
                            (true, true, false) => RichText::new("attaching…").small().color(AMBER),
                            (true, false, _) => RichText::new("selected (combined is off)").small().weak(),
                            _ if snap.audio.default_sink == s.name => RichText::new("default output").small().weak(),
                            _ => RichText::new(s.state.to_lowercase()).small().weak(),
                        };
                        ui.label(status);
                    });

                    if let Some(v) = self.held_slider(ui, format!("vol:{}", s.name), s.volume as f32, 0.0..=150.0, "%", true) {
                        self.send(Cmd::SetVolume(s.name.clone(), v as u32));
                    }

                    let mut mute = s.mute;
                    if ui.checkbox(&mut mute, "").changed() {
                        self.send(Cmd::SetMute(s.name.clone(), mute));
                    }

                    if let Some(m) = member {
                        if let Some(v) = self.held_slider(ui, format!("lat:{}", s.name), m.latency_ms as f32, 0.0..=1000.0, " ms", false) {
                            self.send(Cmd::SetLatency(s.name.clone(), v as u32));
                        }
                    } else {
                        ui.label(RichText::new(format!("{DEFAULT_LATENCY_MS} ms")).weak());
                    }

                    if snap.audio.default_sink != s.name && ui.small_button("Set default").clicked() {
                        self.send(Cmd::SetDefault(s.name.clone()));
                    } else {
                        ui.label("");
                    }
                    ui.end_row();
                }

                // Members whose device is currently disconnected.
                for (sink, m) in cfg.members.iter().filter(|(k, _)| snap.audio.sink(k).is_none()) {
                    let mut on = true;
                    if ui.checkbox(&mut on, "").changed() {
                        self.send(Cmd::SetMember { sink: sink.clone(), label: m.label.clone(), on: false });
                    }
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&m.label).strong().weak());
                        ui.label(RichText::new("disconnected: rejoins automatically when it reconnects").small().color(AMBER));
                    });
                    ui.label("—");
                    ui.label("");
                    ui.label(format!("{} ms", m.latency_ms));
                    ui.label("");
                    ui.end_row();
                }
            });
        });
    }

    // ------------------------------------------------------------------ routing

    fn routing_tab(&mut self, ui: &mut egui::Ui) {
        let snap = self.snap.clone();
        let sinks = &snap.audio.sinks;

        ui.horizontal_wrapped(|ui| {
            if snap.audio.combined().is_some() && ui.button("Move all apps → Combined").clicked() {
                self.send(Cmd::MoveAllTo(COMBINED_SINK.into()));
            }
            if !snap.audio.default_sink.is_empty() && ui.button("Move all apps → Default output").clicked() {
                self.send(Cmd::MoveAllTo(snap.audio.default_sink.clone()));
            }
        });
        ui.label(RichText::new("Choose which output each playing app uses. Pick “Combined Output” to play on all selected devices.").weak());
        ui.add_space(6.0);

        if snap.audio.streams.is_empty() {
            ui.label("No apps are playing audio right now.");
            return;
        }

        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("streams").striped(true).num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.strong("App");
                ui.strong("Output");
                ui.end_row();
                for st in &snap.audio.streams {
                    ui.vertical(|ui| {
                        ui.set_min_width(180.0);
                        ui.add(egui::Label::new(RichText::new(&st.app).strong()).extend());
                        if !st.media.is_empty() {
                            ui.label(RichText::new(&st.media).small().weak());
                        }
                    });
                    let current = sinks
                        .iter()
                        .find(|s| s.index == st.sink)
                        .map_or("(unknown)".to_string(), |s| s.description.clone());
                    egui::ComboBox::from_id_salt(("stream", st.index))
                        .selected_text(current)
                        .width(320.0)
                        .show_ui(ui, |ui| {
                            for s in sinks {
                                if ui.selectable_label(s.index == st.sink, &s.description).clicked() && s.index != st.sink {
                                    self.send(Cmd::MoveStream(st.index, s.name.clone()));
                                }
                            }
                        });
                    ui.end_row();
                }
            });
        });
    }
}

impl eframe::App for HubApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for msg in self.rx.try_iter() {
            match msg {
                Msg::Snapshot(s) => {
                    self.snap = *s;
                    self.has_snapshot = true;
                }
                Msg::Log { text, error } => {
                    self.logs.push_back((text, error));
                    while self.logs.len() > 50 {
                        self.logs.pop_front();
                    }
                }
            }
        }
        self.edits.retain(|_, (_, t)| t.elapsed() < EDIT_HOLD);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("BT Audio Hub");
                ui.separator();
                if self.snap.adapters.is_empty() {
                    if self.has_snapshot {
                        ui.label(RichText::new("No Bluetooth adapter found").color(RED));
                    } else {
                        ui.spinner();
                    }
                }
                for a in self.snap.adapters.clone() {
                    let n = self.snap.devices.iter().filter(|d| d.adapter == a.path && d.connected && d.is_audio).count();
                    let mut powered = a.powered;
                    if ui
                        .checkbox(&mut powered, format!("{} · {n} audio", a.id()))
                        .on_hover_text(format!("{} ({}). Untick to power off.", a.name, a.address))
                        .changed()
                    {
                        self.send(Cmd::SetPower(a.path.clone(), powered));
                    }
                }
            });
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let connected = self.snap.devices.iter().filter(|d| d.connected && d.is_audio).count();
                let members = self.snap.config.members.len();
                ui.selectable_value(&mut self.tab, Tab::Devices, format!("Bluetooth ({connected} connected)"));
                ui.selectable_value(&mut self.tab, Tab::Combined, format!("Combined output ({members})"));
                ui.selectable_value(&mut self.tab, Tab::Routing, format!("App routing ({})", self.snap.audio.streams.len()));
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("log").resizable(true).default_size(90.0).show(ui, |ui| {
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                if self.logs.is_empty() {
                    ui.label(RichText::new("Activity log").weak());
                }
                for (text, err) in &self.logs {
                    let t = RichText::new(text).monospace().small();
                    ui.label(if *err { t.color(RED) } else { t.weak() });
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Devices => self.devices_tab(ui),
            Tab::Combined => self.combined_tab(ui),
            Tab::Routing => self.routing_tab(ui),
        });
    }
}
