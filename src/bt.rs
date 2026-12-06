//! Bluetooth control through BlueZ's `bluetoothctl`.

use crate::cmd::run;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default)]
pub struct Adapter {
    pub name: String,
    pub address: String,
    pub powered: bool,
}

#[derive(Clone, Debug)]
pub struct BtDevice {
    pub mac: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
    pub battery: Option<u8>,
    pub is_audio: bool,
}

/// Slow-changing per-device details, cached so we don't call `info` for every device every tick.
#[derive(Clone, Debug, Default)]
pub struct DevInfo {
    pub is_audio: bool,
    pub battery: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtAction {
    Connect,
    Disconnect,
    PairAndConnect,
    Trust,
    Untrust,
    Remove,
}

impl BtAction {
    pub fn label(self) -> &'static str {
        match self {
            BtAction::Connect => "connect",
            BtAction::Disconnect => "disconnect",
            BtAction::PairAndConnect => "pair",
            BtAction::Trust => "trust",
            BtAction::Untrust => "untrust",
            BtAction::Remove => "remove",
        }
    }
}

fn parse_device_list(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("Device ")?;
            let (mac, name) = rest.split_once(' ').unwrap_or((rest, ""));
            if mac.len() != 17 {
                return None;
            }
            Some((mac.to_string(), name.trim().to_string()))
        })
        .collect()
}

fn mac_set(filter: &str) -> HashSet<String> {
    run("bluetoothctl", &["devices", filter])
        .map(|o| parse_device_list(&o).into_iter().map(|(m, _)| m).collect())
        .unwrap_or_default()
}

pub fn adapter() -> Option<Adapter> {
    let out = run("bluetoothctl", &["show"]).ok()?;
    let mut a = Adapter::default();
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Controller ") {
            a.address = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(v) = line.strip_prefix("Alias: ") {
            a.name = v.to_string();
        } else if let Some(v) = line.strip_prefix("Powered: ") {
            a.powered = v == "yes";
        }
    }
    (!a.address.is_empty()).then_some(a)
}

fn info(mac: &str) -> DevInfo {
    let Ok(out) = run("bluetoothctl", &["info", mac]) else {
        return DevInfo::default();
    };
    let mut d = DevInfo::default();
    for line in out.lines() {
        let line = line.trim();
        if let Some(icon) = line.strip_prefix("Icon: ") {
            d.is_audio |= icon.starts_with("audio");
        } else if line.starts_with("UUID: ")
            && (line.contains("Audio Sink") || line.contains("Headset") || line.contains("Handsfree"))
        {
            d.is_audio = true;
        } else if let Some(v) = line.strip_prefix("Battery Percentage: ") {
            // "0x46 (70)"
            d.battery = v
                .split('(')
                .nth(1)
                .and_then(|s| s.trim_end_matches(')').parse().ok());
        }
    }
    d
}

/// List all known devices. `cache` keeps per-device info between calls.
pub fn list(cache: &mut HashMap<String, DevInfo>) -> Result<Vec<BtDevice>, String> {
    let all = parse_device_list(&run("bluetoothctl", &["devices"])?);
    let paired = mac_set("Paired");
    let connected = mac_set("Connected");
    let trusted = mac_set("Trusted");

    let mut devices: Vec<BtDevice> = all
        .into_iter()
        .map(|(mac, name)| {
            let is_connected = connected.contains(&mac);
            // Refresh info for connected devices (battery changes); fetch once for others.
            if is_connected || !cache.contains_key(&mac) {
                cache.insert(mac.clone(), info(&mac));
            }
            let i = cache.get(&mac).cloned().unwrap_or_default();
            BtDevice {
                paired: paired.contains(&mac),
                trusted: trusted.contains(&mac),
                connected: is_connected,
                battery: if is_connected { i.battery } else { None },
                is_audio: i.is_audio,
                name: if name.is_empty() { mac.clone() } else { name },
                mac,
            }
        })
        .collect();

    devices.sort_by(|a, b| {
        (b.connected, b.paired, b.is_audio, &a.name).cmp(&(a.connected, a.paired, a.is_audio, &b.name))
    });
    Ok(devices)
}

fn check(out: Result<String, String>) -> Result<(), String> {
    let out = out?;
    // bluetoothctl sometimes reports failures on stdout with exit status 0.
    if let Some(line) = out
        .lines()
        .find(|l| l.contains("Failed") || l.contains("not available") || l.contains("org.bluez.Error"))
    {
        return Err(line.trim().to_string());
    }
    Ok(())
}

pub fn perform(action: BtAction, mac: &str) -> Result<(), String> {
    let bt = |args: &[&str]| check(run("bluetoothctl", args));
    match action {
        BtAction::Connect => bt(&["--timeout", "20", "connect", mac]),
        BtAction::Disconnect => bt(&["disconnect", mac]),
        BtAction::Trust => bt(&["trust", mac]),
        BtAction::Untrust => bt(&["untrust", mac]),
        BtAction::Remove => bt(&["remove", mac]),
        BtAction::PairAndConnect => {
            bt(&["--agent", "NoInputNoOutput", "--timeout", "30", "pair", mac])?;
            bt(&["trust", mac])?;
            bt(&["--timeout", "20", "connect", mac])
        }
    }
}

pub fn set_power(on: bool) -> Result<(), String> {
    check(run("bluetoothctl", &["power", if on { "on" } else { "off" }]))
}

/// Blocks for `secs` while BlueZ discovers nearby devices.
pub fn scan(secs: u32) -> Result<(), String> {
    run("bluetoothctl", &["--timeout", &secs.to_string(), "scan", "on"]).map(|_| ())
}
