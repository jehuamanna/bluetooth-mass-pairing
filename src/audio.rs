//! PipeWire audio control through `pactl` (pipewire-pulse) plus small `pipewire -c` loopback hosts.
//!
//! The "combined output" is a virtual null sink. Every member device gets its own loopback
//! (null sink monitor -> device), hosted in a separate `pipewire -c <conf>` process.
//!
//! Why not `pactl load-module module-loopback`? pipewire-pulse (and `pw-loopback`) force both
//! halves of a loopback into one `node.group`, which merges every device into a single graph
//! driven by one of them. Bluetooth sinks that are *followers* in another device's graph stay
//! silent, so only one headset would play. Here each loopback's halves get their own
//! `node.group` / `node.link-group`, so every Bluetooth sink drives its own graph and the
//! loopback resamples between the clocks.

use crate::cmd::run;
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const COMBINED_SINK: &str = "bt_audio_hub_combined";
const COMBINED_DESC: &str = "Combined Output (BT Audio Hub)";
/// Node-name prefixes of our loopback halves.
const OUT_PREFIX: &str = "bthub-out.";
const OUR_PREFIX: &str = "bthub-";
/// Bump when the loopback config changes, so running loopbacks get replaced.
const CONF_VERSION: &str = "3";
/// Fixed buffer every loopback keeps between the combined clock and the device clock, on top of
/// the user's per-device delay. With 0 ms the buffer runs dry as the clocks drift and the loopback
/// inserts ~11 ms of silence about once a minute. Same for every device, so sync is unchanged.
const BASE_BUFFER_MS: u32 = 100;
/// Both loopback halves use the same chunk size. If the combined graph and a device graph run
/// different quanta (e.g. 256 vs 1024), the loopback drops/repeats chunks: choppy, noisy audio.
const QUANTUM: &str = "1024/48000";

#[derive(Clone, Debug)]
pub struct Sink {
    pub name: String,
    pub index: u64,
    pub description: String,
    pub volume: u32,
    pub mute: bool,
    pub bt_mac: Option<String>,
    /// BlueZ device path (`/org/bluez/hciN/dev_..`), which also says which adapter it is on.
    pub bt_path: Option<String>,
    pub state: String,
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub index: u64,
    pub sink: u64,
    pub app: String,
    pub media: String,
}

/// A running loopback host process feeding one device.
#[derive(Clone, Debug)]
pub struct Loopback {
    pub pid: u32,
    pub sink: String,
    pub delay_ms: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct AudioState {
    pub sinks: Vec<Sink>,
    /// App playback streams (our own loopbacks are excluded).
    pub streams: Vec<Stream>,
    pub default_sink: String,
    pub null_module: Option<u64>,
    pub loopbacks: Vec<Loopback>,
    /// pipewire-pulse loopbacks from older versions of this app; removed on sight.
    pub legacy_modules: Vec<u64>,
    /// Every running loopback host process (pid, sink), including ones whose stream is gone.
    pub hosts: Vec<(u32, String)>,
}

impl AudioState {
    pub fn sink(&self, name: &str) -> Option<&Sink> {
        self.sinks.iter().find(|s| s.name == name)
    }
    pub fn combined(&self) -> Option<&Sink> {
        self.sink(COMBINED_SINK)
    }
}

fn arg<'a>(args: &'a str, key: &str) -> Option<&'a str> {
    args.split_whitespace().find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

fn volume_percent(v: &Value) -> u32 {
    v.get("volume")
        .and_then(|vol| vol.as_object())
        .and_then(|chans| chans.values().next())
        .and_then(|c| c.get("value_percent"))
        .and_then(|p| p.as_str())
        .and_then(|p| p.trim_end_matches('%').parse().ok())
        .unwrap_or(0)
}

fn prop<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get("properties")?.get(key)?.as_str()
}

fn json_list(what: &str) -> Result<Vec<Value>, String> {
    let out = run("pactl", &["-f", "json", "list", what])?;
    serde_json::from_str::<Vec<Value>>(&out).map_err(|e| format!("parsing pactl {what}: {e}"))
}

pub fn snapshot() -> Result<AudioState, String> {
    let mut st = AudioState::default();

    let modules = run("pactl", &["list", "short", "modules"])?;
    let monitor = format!("{COMBINED_SINK}.monitor");
    for line in modules.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(idx), Some(name)) = (parts.next(), parts.next()) else { continue };
        let Ok(idx) = idx.trim().parse::<u64>() else { continue };
        let args = parts.next().unwrap_or("");
        if name == "module-null-sink" && arg(args, "sink_name") == Some(COMBINED_SINK) {
            st.null_module = Some(idx);
        } else if name == "module-loopback" && arg(args, "source") == Some(monitor.as_str()) {
            st.legacy_modules.push(idx);
        }
    }

    for s in json_list("sinks")? {
        st.sinks.push(Sink {
            index: s["index"].as_u64().unwrap_or(0),
            name: s["name"].as_str().unwrap_or("").to_string(),
            description: s["description"].as_str().unwrap_or("").to_string(),
            volume: volume_percent(&s),
            mute: s["mute"].as_bool().unwrap_or(false),
            bt_mac: prop(&s, "api.bluez5.address").map(str::to_string),
            bt_path: prop(&s, "api.bluez5.path").map(str::to_string),
            state: s["state"].as_str().unwrap_or("").to_string(),
        });
    }

    // Stream properties don't carry the owning process id; their client's do.
    let client_pids: std::collections::HashMap<u64, u32> = json_list("clients")?
        .iter()
        .filter_map(|c| {
            let id = prop(c, "object.id")?.parse().ok()?;
            Some((id, prop(c, "application.process.id")?.parse().ok()?))
        })
        .collect();

    for i in json_list("sink-inputs")? {
        let node = prop(&i, "node.name").unwrap_or("");
        if let Some(sink) = node.strip_prefix(OUT_PREFIX) {
            let pid = prop(&i, "application.process.id")
                .and_then(|p| p.parse().ok())
                .or_else(|| {
                    let client: u64 = prop(&i, "client.id")?.parse().ok()?;
                    client_pids.get(&client).copied()
                });
            if let Some(pid) = pid {
                st.loopbacks.push(Loopback {
                    pid,
                    sink: sink.to_string(),
                    // Treat outdated loopbacks as "wrong delay" so they get replaced.
                    delay_ms: (prop(&i, "bthub.version") == Some(CONF_VERSION))
                        .then(|| prop(&i, "bthub.delay-ms").and_then(|d| d.parse().ok()))
                        .flatten(),
                });
            }
            continue;
        }
        if node.starts_with(OUR_PREFIX) || node.starts_with("output.loopback") {
            continue;
        }
        let app = prop(&i, "application.name")
            .or_else(|| prop(&i, "application.process.binary"))
            .or(Some(node).filter(|n| !n.is_empty()))
            .unwrap_or("Unknown app");
        st.streams.push(Stream {
            index: i["index"].as_u64().unwrap_or(0),
            sink: i["sink"].as_u64().unwrap_or(0),
            app: app.to_string(),
            media: prop(&i, "media.name").unwrap_or("").to_string(),
        });
    }

    st.hosts = host_processes();

    st.default_sink = run("pactl", &["get-default-sink"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Ok(st)
}

pub fn load_combined_sink() -> Result<(), String> {
    run(
        "pactl",
        &[
            "load-module",
            "module-null-sink",
            &format!("sink_name={COMBINED_SINK}"),
            // The whole property list must be quoted, or pipewire-pulse stops at the first space.
            &format!("sink_properties='device.description=\"{COMBINED_DESC}\"'"),
        ],
    )
    .map(|_| ())
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("bt-audio-hub")
}

fn loopback_conf(sink: &str, label: &str, delay_ms: u32) -> String {
    let label = label.replace('"', "'");
    let delay = f64::from(BASE_BUFFER_MS + delay_ms) / 1000.0;
    format!(
        r#"context.properties = {{ log.level = 0 }}
context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}
context.modules = [
    {{ name = libpipewire-module-rt flags = [ ifexists nofail ] }}
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-adapter }}
    {{ name = libpipewire-module-loopback
        args = {{
            node.description = "BT Audio Hub to {label}"
            audio.position = [ FL FR ]
            target.delay.sec = {delay}
            capture.props = {{
                node.name = "bthub-in.{sink}"
                target.object = "{COMBINED_SINK}"
                stream.capture.sink = true
                node.passive = true
                node.dont-reconnect = true
                node.latency = "{QUANTUM}"
                # All capture halves follow the combined sink's clock...
                node.group = "bthub-in"
                node.link-group = "bthub-in"
            }}
            playback.props = {{
                node.name = "{OUT_PREFIX}{sink}"
                target.object = "{sink}"
                node.dont-reconnect = true
                node.dont-move = true
                bthub.delay-ms = "{delay_ms}"
                bthub.version = "{CONF_VERSION}"
                node.latency = "{QUANTUM}"
                # ...while each playback half joins its own device's graph, so the device drives.
                node.group = "{OUT_PREFIX}{sink}"
                node.link-group = "{OUT_PREFIX}{sink}"
            }}
        }}
    }}
]
"#
    )
}

/// Start a detached loopback host feeding `sink`. It keeps running after the app exits.
pub fn spawn_loopback(sink: &str, label: &str, delay_ms: u32) -> Result<(), String> {
    let dir = runtime_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let path = dir.join(format!("{sink}.conf"));
    std::fs::write(&path, loopback_conf(sink, label, delay_ms))
        .map_err(|e| format!("writing {}: {e}", path.display()))?;
    Command::new("setsid")
        .arg("-f")
        .arg("pipewire")
        .arg("-c")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("starting loopback for {sink}: {e}"))
        .and_then(|s| if s.success() { Ok(()) } else { Err(format!("loopback for {sink} failed to start")) })
}

/// Loopback hosts are `pipewire -c <runtime_dir>/<sink>.conf`. A host whose device output was
/// recreated (reconnect, profile change) keeps running with a dead stream, so list them by process.
fn host_processes() -> Vec<(u32, String)> {
    let prefix = format!("pipewire -c {}/", runtime_dir().display());
    run("pgrep", &["-a", "-f", &format!("^{prefix}")])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (pid, cmd) = l.split_once(' ')?;
            let sink = cmd.strip_prefix(&prefix)?.strip_suffix(".conf")?;
            Some((pid.parse().ok()?, sink.to_string()))
        })
        .collect()
}

pub fn kill_loopback(pid: u32) -> Result<(), String> {
    run("kill", &[&pid.to_string()]).map(|_| ())
}

pub fn unload(module: u64) -> Result<(), String> {
    run("pactl", &["unload-module", &module.to_string()]).map(|_| ())
}

pub fn set_volume(sink: &str, percent: u32) -> Result<(), String> {
    run("pactl", &["set-sink-volume", sink, &format!("{percent}%")]).map(|_| ())
}

pub fn set_mute(sink: &str, mute: bool) -> Result<(), String> {
    run("pactl", &["set-sink-mute", sink, if mute { "1" } else { "0" }]).map(|_| ())
}

pub fn set_default(sink: &str) -> Result<(), String> {
    run("pactl", &["set-default-sink", sink]).map(|_| ())
}

pub fn move_stream(index: u64, sink: &str) -> Result<(), String> {
    run("pactl", &["move-sink-input", &index.to_string(), sink]).map(|_| ())
}
