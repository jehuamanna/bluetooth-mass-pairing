//! Background worker: runs all system commands off the UI thread, owns the desired
//! configuration and keeps PipeWire in sync with it (re-attaching devices that reconnect).

use crate::audio::{self, AudioState, COMBINED_SINK};
use crate::bt::{self, Adapter, BtAction, BtDevice};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Extra delay added to a device's loopback (raise it on devices that play ahead).
pub const DEFAULT_LATENCY_MS: u32 = 0;
const FULL_REFRESH: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
    pub latency_ms: u32,
    /// Last known human-readable name, shown while the device is disconnected.
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub combined_enabled: bool,
    /// Sink name -> member settings.
    pub members: BTreeMap<String, Member>,
    /// Add Bluetooth outputs to the combined output as soon as they appear.
    pub auto_add_bt: bool,
    /// Outputs the user unticked; auto-add leaves these alone.
    pub excluded: BTreeSet<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self { combined_enabled: false, members: BTreeMap::new(), auto_add_bt: true, excluded: BTreeSet::new() }
    }
}

impl Config {
    fn path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("bt-audio-hub").join("config.json")
    }

    fn load() -> Option<Self> {
        let text = std::fs::read_to_string(Self::path()).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn save(&self) -> Result<(), String> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| format!("saving {}: {e}", path.display()))
    }
}

pub enum Cmd {
    Refresh,
    /// Action on a device, addressed by its D-Bus path.
    Bt(BtAction, String),
    ConnectAllPaired,
    DisconnectAll,
    Scan,
    /// Adapter path, on/off.
    SetPower(String, bool),
    SetCombined(bool),
    /// Add every connected Bluetooth output, enable the combined output and move apps onto it.
    PlayOnAllConnected,
    SetAutoAdd(bool),
    /// Reconnect a device whose link is up but whose audio profile never came up.
    FixAudio(String),
    SetMember { sink: String, label: String, on: bool },
    SetLatency(String, u32),
    SetVolume(String, u32),
    SetMute(String, bool),
    SetDefault(String),
    MoveStream(u64, String),
    MoveAllTo(String),
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub adapters: Vec<Adapter>,
    pub devices: Vec<BtDevice>,
    pub audio: AudioState,
    pub config: Config,
    pub scanning: bool,
    /// Device paths with a Bluetooth operation in flight.
    pub busy: HashSet<String>,
}

pub enum Msg {
    Snapshot(Box<Snapshot>),
    Log { text: String, error: bool },
}

struct Shared {
    tx: Sender<Msg>,
    self_tx: Sender<Cmd>,
    ctx: eframe::egui::Context,
    busy: Mutex<HashSet<String>>,
    scanning: AtomicBool,
}

impl Shared {
    fn log(&self, text: impl Into<String>, error: bool) {
        let _ = self.tx.send(Msg::Log { text: text.into(), error });
        self.ctx.request_repaint();
    }
    fn report(&self, what: &str, r: Result<(), String>) {
        match r {
            Ok(()) => self.log(format!("{what}: ok"), false),
            Err(e) => self.log(format!("{what}: {e}"), true),
        }
    }
}

pub fn spawn(ctx: eframe::egui::Context, tx: Sender<Msg>, self_tx: Sender<Cmd>, rx: Receiver<Cmd>) {
    std::thread::spawn(move || {
        let shared = Arc::new(Shared {
            tx,
            self_tx,
            ctx,
            busy: Mutex::new(HashSet::new()),
            scanning: AtomicBool::new(false),
        });
        let mut w = Worker::new(shared);
        w.run(rx);
    });
}

struct Worker {
    shared: Arc<Shared>,
    config: Config,
    adapters: Vec<Adapter>,
    devices: Vec<BtDevice>,
    audio: AudioState,
    last_full: Instant,
    /// When we last started a loopback per sink; its node takes a moment to appear.
    spawned: HashMap<String, Instant>,
    /// Streams the user routed by hand; the combined output leaves them alone.
    user_routed: HashSet<u64>,
    /// Default output the user picked by hand while the combined output is on.
    user_default: Option<String>,
}

/// Don't start another loopback for the same sink within this window.
const SPAWN_GRACE: Duration = Duration::from_secs(5);

impl Worker {
    fn new(shared: Arc<Shared>) -> Self {
        let audio = audio::snapshot().unwrap_or_default();
        // No saved config but a combined sink already running (e.g. app restarted): adopt it.
        let config = Config::load().unwrap_or_else(|| Config {
            combined_enabled: audio.null_module.is_some(),
            members: audio
                .loopbacks
                .iter()
                .map(|l| {
                    let label = audio.sink(&l.sink).map_or(l.sink.clone(), |s| s.description.clone());
                    (l.sink.clone(), Member { latency_ms: l.delay_ms.unwrap_or(DEFAULT_LATENCY_MS), label })
                })
                .collect(),
            ..Config::default()
        });
        Self {
            shared,
            config,
            adapters: Vec::new(),
            devices: Vec::new(),
            audio,
            last_full: Instant::now() - FULL_REFRESH,
            spawned: HashMap::new(),
            user_routed: HashSet::new(),
            user_default: None,
        }
    }

    fn run(&mut self, rx: Receiver<Cmd>) {
        loop {
            let wait = FULL_REFRESH.saturating_sub(self.last_full.elapsed());
            let mut cmds = match rx.recv_timeout(wait) {
                Ok(c) => vec![c],
                Err(RecvTimeoutError::Timeout) => Vec::new(),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            cmds.extend(rx.try_iter());
            coalesce(&mut cmds);

            for cmd in cmds {
                self.handle(cmd);
            }

            if self.last_full.elapsed() >= FULL_REFRESH {
                self.refresh_bt();
            }
            self.refresh_audio();
            self.reconcile();
            self.publish();
        }
    }

    fn refresh_bt(&mut self) {
        self.last_full = Instant::now();
        match bt::list() {
            Ok((a, d)) => {
                self.adapters = a;
                self.devices = d;
            }
            Err(e) => self.shared.log(e, true),
        }
    }

    fn refresh_audio(&mut self) {
        match audio::snapshot() {
            Ok(a) => self.audio = a,
            Err(e) => self.shared.log(e, true),
        }
    }

    fn publish(&self) {
        // Dual-mode headsets (e.g. Rockerz 301) can show "Connected: no" on their audio address
        // while BlueZ lists only their LE address as connected. If PipeWire has an output for
        // the address, it is connected.
        let mut devices = self.devices.clone();
        for d in &mut devices {
            if !d.connected && self.audio.sinks.iter().any(|s| s.bt_path.as_deref() == Some(d.path.as_str())) {
                d.connected = true;
                d.is_audio = true;
            }
        }
        let snap = Snapshot {
            adapters: self.adapters.clone(),
            devices,
            audio: self.audio.clone(),
            config: self.config.clone(),
            scanning: self.shared.scanning.load(Ordering::Relaxed),
            busy: self.shared.busy.lock().unwrap().clone(),
        };
        let _ = self.shared.tx.send(Msg::Snapshot(Box::new(snap)));
        self.shared.ctx.request_repaint();
    }

    fn save(&self) {
        if let Err(e) = self.config.save() {
            self.shared.log(e, true);
        }
    }

    /// Run a slow Bluetooth job on its own thread so audio controls stay responsive.
    fn bt_job(&self, macs: Vec<String>, job: impl FnOnce(&Shared) + Send + 'static) {
        let shared = self.shared.clone();
        shared.busy.lock().unwrap().extend(macs.iter().cloned());
        std::thread::spawn(move || {
            job(&shared);
            let mut busy = shared.busy.lock().unwrap();
            for m in &macs {
                busy.remove(m);
            }
            drop(busy);
            let _ = shared.self_tx.send(Cmd::Refresh);
        });
        // The busy set changed; push it to the UI right away.
        self.publish();
    }

    fn name_of(&self, path: &str) -> String {
        self.devices
            .iter()
            .find(|d| d.path == path)
            .map_or(path.to_string(), |d| d.name.clone())
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Refresh => self.last_full = Instant::now() - FULL_REFRESH,

            Cmd::Bt(action, path) => {
                let what = format!("{} {}", action.label(), self.name_of(&path));
                let p = path.clone();
                self.bt_job(vec![path], move |s| {
                    let log = |m: String| s.log(m, false);
                    s.report(&what, bt::perform(&action, &p, &log));
                });
            }

            Cmd::ConnectAllPaired => {
                let targets: Vec<(String, String)> = self
                    .devices
                    .iter()
                    .filter(|d| d.paired && d.is_audio && !d.connected)
                    .map(|d| (d.path.clone(), d.name.clone()))
                    .collect();
                if targets.is_empty() {
                    self.shared.log("No disconnected paired audio devices", false);
                    return;
                }
                let macs = targets.iter().map(|(m, _)| m.clone()).collect();
                // Sequential: parallel connects on a single adapter tend to fail.
                self.bt_job(macs, move |s| {
                    for (mac, name) in targets {
                        s.report(&format!("connect {name}"), bt::perform(&BtAction::Connect, &mac, &|_| {}));
                    }
                });
            }

            Cmd::DisconnectAll => {
                let targets: Vec<(String, String)> = self
                    .devices
                    .iter()
                    .filter(|d| d.connected && d.is_audio)
                    .map(|d| (d.path.clone(), d.name.clone()))
                    .collect();
                let macs = targets.iter().map(|(m, _)| m.clone()).collect();
                self.bt_job(macs, move |s| {
                    for (mac, name) in targets {
                        s.report(&format!("disconnect {name}"), bt::perform(&BtAction::Disconnect, &mac, &|_| {}));
                    }
                });
            }

            Cmd::Scan => {
                if self.shared.scanning.swap(true, Ordering::Relaxed) {
                    return;
                }
                let shared = self.shared.clone();
                let addrs: Vec<String> =
                    self.adapters.iter().filter(|a| a.powered).map(|a| a.address.clone()).collect();
                std::thread::spawn(move || {
                    shared.log("Scanning for 20 s on all adapters… put your devices in pairing mode", false);
                    let scans: Vec<_> = addrs
                        .into_iter()
                        .map(|a| std::thread::spawn(move || bt::scan(&a, 20)))
                        .collect();
                    for h in scans {
                        if let Ok(Err(e)) = h.join() {
                            shared.log(e, true);
                        }
                    }
                    shared.scanning.store(false, Ordering::Relaxed);
                    let _ = shared.self_tx.send(Cmd::Refresh);
                });
            }

            Cmd::SetPower(adapter, on) => {
                let r = bt::set_power(&adapter, on);
                self.shared.report(if on { "power on" } else { "power off" }, r);
                self.last_full = Instant::now() - FULL_REFRESH;
            }

            Cmd::PlayOnAllConnected => {
                let bt_sinks: Vec<(String, String)> = self
                    .audio
                    .sinks
                    .iter()
                    .filter(|s| s.bt_mac.is_some())
                    .map(|s| (s.name.clone(), s.description.clone()))
                    .collect();
                if bt_sinks.is_empty() {
                    self.shared.log("No connected Bluetooth audio outputs", true);
                    return;
                }
                for (sink, label) in bt_sinks {
                    self.config.excluded.remove(&sink);
                    self.config
                        .members
                        .entry(sink)
                        .or_insert(Member { latency_ms: DEFAULT_LATENCY_MS, label });
                }
                self.enable_combined();
            }

            Cmd::SetAutoAdd(on) => {
                self.config.auto_add_bt = on;
                self.save();
            }

            Cmd::FixAudio(path) => {
                let what = format!("fix audio {}", self.name_of(&path));
                let m = path.clone();
                self.bt_job(vec![path], move |s| {
                    let _ = bt::perform(&BtAction::Disconnect, &m, &|_| {});
                    std::thread::sleep(Duration::from_secs(2));
                    s.report(&what, bt::perform(&BtAction::Connect, &m, &|_| {}));
                });
            }

            Cmd::SetCombined(on) => {
                if on == self.config.combined_enabled {
                    return;
                }
                if on {
                    self.enable_combined();
                } else {
                    // Hand apps to a real device before tearing the virtual sink down.
                    let fallback = self
                        .config
                        .members
                        .keys()
                        .find(|k| self.audio.sink(k).is_some())
                        .cloned()
                        .or_else(|| {
                            self.audio.sinks.iter().find(|s| s.name != COMBINED_SINK).map(|s| s.name.clone())
                        });
                    if let (Some(fb), Some(comb)) = (fallback, self.audio.combined()) {
                        if self.audio.default_sink == COMBINED_SINK {
                            let _ = audio::set_default(&fb);
                        }
                        for s in self.audio.streams.iter().filter(|s| s.sink == comb.index) {
                            let _ = audio::move_stream(s.index, &fb);
                        }
                    }
                    self.config.combined_enabled = false;
                    self.save();
                    self.shared.log("combined output disabled", false);
                }
            }

            Cmd::SetMember { sink, label, on } => {
                if on {
                    self.config.excluded.remove(&sink);
                    self.config
                        .members
                        .entry(sink)
                        .or_insert(Member { latency_ms: DEFAULT_LATENCY_MS, label });
                } else {
                    self.config.members.remove(&sink);
                    self.config.excluded.insert(sink);
                }
                self.save();
            }

            Cmd::SetLatency(sink, ms) => {
                if let Some(m) = self.config.members.get_mut(&sink) {
                    m.latency_ms = ms;
                    self.save();
                }
            }

            Cmd::SetVolume(sink, v) => {
                if let Err(e) = audio::set_volume(&sink, v) {
                    self.shared.log(e, true);
                }
            }
            Cmd::SetMute(sink, m) => {
                if let Err(e) = audio::set_mute(&sink, m) {
                    self.shared.log(e, true);
                }
            }
            Cmd::SetDefault(sink) => {
                let r = audio::set_default(&sink);
                self.shared.report("set default output", r);
                self.user_default = (sink != COMBINED_SINK).then_some(sink);
            }
            Cmd::MoveStream(idx, sink) => {
                if sink == COMBINED_SINK {
                    self.user_routed.remove(&idx);
                } else {
                    self.user_routed.insert(idx);
                }
                if let Err(e) = audio::move_stream(idx, &sink) {
                    self.shared.log(e, true);
                }
            }
            Cmd::MoveAllTo(sink) => {
                for s in &self.audio.streams {
                    if sink == COMBINED_SINK {
                        self.user_routed.remove(&s.index);
                    } else {
                        self.user_routed.insert(s.index);
                    }
                    if let Err(e) = audio::move_stream(s.index, &sink) {
                        self.shared.log(e, true);
                    }
                }
            }
        }
    }

    /// Turn the combined output on (if needed), make it the default and move running apps onto it.
    fn enable_combined(&mut self) {
        self.config.combined_enabled = true;
        self.save();
        self.user_routed.clear();
        self.user_default = None;
        self.reconcile();
        let r = audio::set_default(COMBINED_SINK);
        let present = self.config.members.keys().filter(|k| self.audio.sink(k).is_some()).count();
        self.shared.report(&format!("playing on {present} outputs"), r);
        for s in &self.audio.streams {
            let _ = audio::move_stream(s.index, COMBINED_SINK);
        }
    }

    /// Make the actual PipeWire modules match `self.config`.
    fn reconcile(&mut self) {
        // Newly connected headsets join automatically (unless the user unticked them before).
        if self.config.combined_enabled && self.config.auto_add_bt {
            let mut added = false;
            for s in self.audio.sinks.iter().filter(|s| s.bt_mac.is_some()) {
                if !self.config.members.contains_key(&s.name) && !self.config.excluded.contains(&s.name) {
                    self.config.members.insert(
                        s.name.clone(),
                        Member { latency_ms: DEFAULT_LATENCY_MS, label: s.description.clone() },
                    );
                    self.shared.log(format!("{} joined the combined output", s.description), false);
                    added = true;
                }
            }
            if added {
                self.save();
            }
        }

        let mut changed = false;
        let shared = self.shared.clone();
        let log_err = |r: Result<(), String>| {
            if let Err(e) = r {
                shared.log(e, true);
            }
        };

        // Loopbacks from older versions of this app (single shared clock) are always removed.
        for &m in &self.audio.legacy_modules {
            log_err(audio::unload(m));
            changed = true;
        }

        if self.config.combined_enabled {
            if self.audio.null_module.is_none() {
                log_err(audio::load_combined_sink());
                changed = true;
            }
            let mut attached = HashSet::new();
            for lb in &self.audio.loopbacks {
                let wanted = self.config.members.get(&lb.sink);
                let keep = wanted.is_some_and(|m| Some(m.latency_ms) == lb.delay_ms)
                    && self.audio.sink(&lb.sink).is_some() // device gone -> drop, re-add on reconnect
                    && attached.insert(lb.sink.clone()); // drop duplicates
                if !keep {
                    log_err(audio::kill_loopback(lb.pid));
                    changed = true;
                }
            }
            // Hosts without a live stream (their device output was recreated) are leftovers.
            for (pid, sink) in &self.audio.hosts {
                let live = self.audio.loopbacks.iter().any(|l| l.pid == *pid);
                let recently = self.spawned.get(sink).is_some_and(|t| t.elapsed() < SPAWN_GRACE);
                if !live && !recently {
                    log_err(audio::kill_loopback(*pid));
                    changed = true;
                }
            }
            for (sink, m) in &self.config.members {
                let recently = self.spawned.get(sink).is_some_and(|t| t.elapsed() < SPAWN_GRACE);
                if !attached.contains(sink) && !recently && self.audio.sink(sink).is_some() {
                    log_err(audio::spawn_loopback(sink, &m.label, m.latency_ms));
                    self.spawned.insert(sink.clone(), Instant::now());
                    changed = true;
                }
            }
        } else {
            for (pid, _) in &self.audio.hosts {
                log_err(audio::kill_loopback(*pid));
                changed = true;
            }
            if let Some(m) = self.audio.null_module {
                log_err(audio::unload(m));
                changed = true;
            }
        }

        if changed {
            self.refresh_audio();
        }

        if self.config.combined_enabled && self.audio.combined().is_some() {
            self.keep_combined_default();
        }
    }

    /// WirePlumber makes a newly connected headset the default output and moves apps onto it,
    /// which takes them off the combined output. Undo that for member devices.
    fn keep_combined_default(&mut self) {
        let is_member = |name: &str| self.config.members.contains_key(name);
        let mut moved = false;

        let default = self.audio.default_sink.clone();
        if is_member(&default)
            && self.user_default.as_deref() != Some(default.as_str())
            && audio::set_default(COMBINED_SINK).is_ok()
        {
            self.shared.log(format!("kept Combined Output as default (was {default})"), false);
            moved = true;
        }

        for st in &self.audio.streams {
            if self.user_routed.contains(&st.index) {
                continue;
            }
            let on_member = self
                .audio
                .sinks
                .iter()
                .find(|s| s.index == st.sink)
                .is_some_and(|s| is_member(&s.name));
            if on_member && audio::move_stream(st.index, COMBINED_SINK).is_ok() {
                self.shared.log(format!("moved {} back to Combined Output", st.app), false);
                moved = true;
            }
        }

        if moved {
            self.refresh_audio();
        }
    }
}

/// Drop superseded volume commands so dragging a slider doesn't queue hundreds of `pactl` calls.
fn coalesce(cmds: &mut Vec<Cmd>) {
    let mut seen = HashSet::new();
    let mut keep = vec![true; cmds.len()];
    for (i, c) in cmds.iter().enumerate().rev() {
        if let Cmd::SetVolume(sink, _) = c {
            keep[i] = seen.insert(sink.clone());
        }
    }
    let mut it = keep.into_iter();
    cmds.retain(|_| it.next().unwrap());
}
