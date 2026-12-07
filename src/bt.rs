//! Bluetooth control through BlueZ's D-Bus API (via `busctl`), with multi-adapter support.
//!
//! Everything is addressed by D-Bus object path (`/org/bluez/hci0/dev_AA_BB_..`), so the same
//! headset paired on two adapters is two separate devices, and every command goes to the right
//! adapter. Discovery uses `bluetoothctl` (a discovery session ends when its D-Bus client exits).

use crate::cmd::run;
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct Adapter {
    /// D-Bus path, e.g. `/org/bluez/hci1`.
    pub path: String,
    pub address: String,
    pub name: String,
    pub powered: bool,
}

impl Adapter {
    /// Short id like "hci1".
    pub fn id(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

#[derive(Clone, Debug)]
pub struct BtDevice {
    /// D-Bus path, unique per (adapter, device).
    pub path: String,
    pub adapter: String,
    pub mac: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
    pub battery: Option<u8>,
    pub is_audio: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BtAction {
    Connect,
    Disconnect,
    PairAndConnect,
    Trust,
    Untrust,
    Remove,
    /// Unpair from the current adapter, then pair and connect through this adapter path.
    MoveTo(String),
}

impl BtAction {
    pub fn label(&self) -> &'static str {
        match self {
            BtAction::Connect => "connect",
            BtAction::Disconnect => "disconnect",
            BtAction::PairAndConnect => "pair",
            BtAction::Trust => "trust",
            BtAction::Untrust => "untrust",
            BtAction::Remove => "remove",
            BtAction::MoveTo(_) => "move",
        }
    }
}

const AUDIO_UUIDS: [&str; 3] = [
    "0000110b-0000-1000-8000-00805f9b34fb", // Audio Sink
    "00001108-0000-1000-8000-00805f9b34fb", // Headset
    "0000111e-0000-1000-8000-00805f9b34fb", // Handsfree
];

fn val<'a>(props: &'a Value, key: &str) -> Option<&'a Value> {
    props.get(key)?.get("data")
}
fn s(props: &Value, key: &str) -> String {
    val(props, key).and_then(Value::as_str).unwrap_or("").to_string()
}
fn b(props: &Value, key: &str) -> bool {
    val(props, key).and_then(Value::as_bool).unwrap_or(false)
}

fn managed_objects() -> Result<serde_json::Map<String, Value>, String> {
    let out = run("busctl", &["--json=short", "call", "org.bluez", "/", "org.freedesktop.DBus.ObjectManager", "GetManagedObjects"])?;
    let v: Value = serde_json::from_str(&out).map_err(|e| format!("parsing BlueZ objects: {e}"))?;
    v["data"][0].as_object().cloned().ok_or_else(|| "unexpected BlueZ reply".to_string())
}

/// All adapters and devices, in one D-Bus call.
pub fn list() -> Result<(Vec<Adapter>, Vec<BtDevice>), String> {
    let objs = managed_objects()?;
    let mut adapters = Vec::new();
    let mut devices = Vec::new();
    for (path, ifs) in &objs {
        if let Some(a) = ifs.get("org.bluez.Adapter1") {
            adapters.push(Adapter {
                path: path.clone(),
                address: s(a, "Address"),
                name: s(a, "Alias"),
                powered: b(a, "Powered"),
            });
        }
        if let Some(d) = ifs.get("org.bluez.Device1") {
            let uuids: Vec<&str> = val(d, "UUIDs")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mac = s(d, "Address");
            let alias = s(d, "Alias");
            devices.push(BtDevice {
                path: path.clone(),
                adapter: s(d, "Adapter"),
                name: if alias.is_empty() { mac.clone() } else { alias },
                mac,
                paired: b(d, "Paired"),
                connected: b(d, "Connected"),
                trusted: b(d, "Trusted"),
                battery: ifs
                    .get("org.bluez.Battery1")
                    .and_then(|bt| val(bt, "Percentage"))
                    .and_then(Value::as_u64)
                    .map(|p| p as u8),
                is_audio: s(d, "Icon").starts_with("audio") || uuids.iter().any(|u| AUDIO_UUIDS.contains(u)),
            });
        }
    }
    adapters.sort_by(|a, b| a.path.cmp(&b.path));
    devices.sort_by(|a, b| {
        (b.connected, b.paired, b.is_audio, &a.name, &a.adapter).cmp(&(a.connected, a.paired, a.is_audio, &b.name, &b.adapter))
    });
    Ok((adapters, devices))
}

fn call(path: &str, iface: &str, method: &str, args: &[&str], timeout_s: u32) -> Result<(), String> {
    let timeout = format!("--timeout={timeout_s}");
    let mut a = vec![timeout.as_str(), "call", "org.bluez", path, iface, method];
    a.extend_from_slice(args);
    run("busctl", &a).map(|_| ()).map_err(clean_err)
}

fn set_bool(path: &str, iface: &str, prop: &str, v: bool) -> Result<(), String> {
    run("busctl", &["set-property", "org.bluez", path, iface, prop, "b", if v { "true" } else { "false" }])
        .map(|_| ())
        .map_err(clean_err)
}

/// "busctl call ...: Call failed: br-connection-page-timeout" -> "br-connection-page-timeout"
fn clean_err(e: String) -> String {
    e.rsplit("Call failed: ").next().unwrap_or(&e).trim().to_string()
}

fn adapter_of(dev_path: &str) -> &str {
    dev_path.rsplit_once('/').map_or(dev_path, |(a, _)| a)
}

pub fn perform(action: &BtAction, dev_path: &str, log: &dyn Fn(String)) -> Result<(), String> {
    const DEV: &str = "org.bluez.Device1";
    match action {
        BtAction::Connect => call(dev_path, DEV, "Connect", &[], 30),
        BtAction::Disconnect => call(dev_path, DEV, "Disconnect", &[], 15),
        BtAction::Trust => set_bool(dev_path, DEV, "Trusted", true),
        BtAction::Untrust => set_bool(dev_path, DEV, "Trusted", false),
        BtAction::Remove => call(adapter_of(dev_path), "org.bluez.Adapter1", "RemoveDevice", &["o", dev_path], 15),
        BtAction::PairAndConnect => {
            call(dev_path, DEV, "Pair", &[], 60)?;
            set_bool(dev_path, DEV, "Trusted", true)?;
            call(dev_path, DEV, "Connect", &[], 30)
        }
        BtAction::MoveTo(target) => move_to(dev_path, target, log),
    }
}

/// Move a headset to another adapter: forget it on the old one, find it from the new one
/// (the user puts it in pairing mode), then pair, trust and connect.
fn move_to(dev_path: &str, target: &str, log: &dyn Fn(String)) -> Result<(), String> {
    let mac_part = dev_path.rsplit('/').next().unwrap_or("");
    let new_path = format!("{target}/{mac_part}");
    let target_addr = list()?
        .0
        .into_iter()
        .find(|a| a.path == target)
        .map(|a| a.address)
        .ok_or("target adapter not found")?;

    let _ = call(dev_path, "org.bluez.Device1", "Disconnect", &[], 15);
    call(adapter_of(dev_path), "org.bluez.Adapter1", "RemoveDevice", &["o", dev_path], 15)?;
    log("Put the headset in PAIRING MODE now (searching for 60 s)…".into());

    // Discover from the target adapter until the headset shows up there.
    let mut ctl = Command::new("bluetoothctl")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("starting bluetoothctl: {e}"))?;
    let mut stdin = ctl.stdin.take().ok_or("bluetoothctl stdin")?;
    let _ = writeln!(stdin, "select {target_addr}\nscan on");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut found = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(2));
        if managed_objects().is_ok_and(|o| o.contains_key(&new_path)) {
            found = true;
            break;
        }
    }
    let _ = writeln!(stdin, "scan off\nquit");
    drop(stdin);
    let _ = ctl.wait();
    if !found {
        return Err("headset not found from the new adapter; was it in pairing mode?".into());
    }

    log("Found it, pairing…".into());
    perform(&BtAction::PairAndConnect, &new_path, log)
}

pub fn set_power(adapter: &str, on: bool) -> Result<(), String> {
    set_bool(adapter, "org.bluez.Adapter1", "Powered", on)
}

/// Discover on one adapter for `secs` (blocks).
pub fn scan(adapter_addr: &str, secs: u64) -> Result<(), String> {
    let mut ctl = Command::new("bluetoothctl")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("starting bluetoothctl: {e}"))?;
    let mut stdin = ctl.stdin.take().ok_or("bluetoothctl stdin")?;
    writeln!(stdin, "select {adapter_addr}\nscan on").map_err(|e| e.to_string())?;
    std::thread::sleep(Duration::from_secs(secs));
    let _ = writeln!(stdin, "scan off\nquit");
    drop(stdin);
    ctl.wait().map(|_| ()).map_err(|e| e.to_string())
}
