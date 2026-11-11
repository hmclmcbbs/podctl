//! The daemon's settings file, `~/.config/podctl/daemon.toml`.

use std::io::Write;
use std::path::PathBuf;

use crate::model::{MicSelection, PodSettings};

/// Which audio backend the EQ should use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EqBackendChoice {
    #[default]
    Auto,
    Pipewire,
    Pulseaudio,
}

impl EqBackendChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pipewire => "pipewire",
            Self::Pulseaudio => "pulseaudio",
        }
    }
}

impl std::str::FromStr for EqBackendChoice {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "pipewire" | "pw" => Ok(Self::Pipewire),
            "pulseaudio" | "pulse" | "pa" => Ok(Self::Pulseaudio),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Listen for the case's Bluetooth LE advertisement while the buds
    /// are disconnected.
    pub ble: bool,
    /// Pause on a bud leaving the ear. The buds have a switch for this
    /// too, but the Pro 2 leave it out of their settings dump, so this
    /// file is what podctl goes by.
    pub ear_detection: bool,
    /// Which bud's microphone to use. Also absent from the dump.
    pub mic: MicSelection,
    /// Active EQ preset id ("" = EQ off).
    pub eq_preset: String,
    /// Which audio backend the EQ should use.
    pub eq_backend: EqBackendChoice,
    /// Offer the "AirPods Microphone" source (AAC-ELD over AAP, A2DP keeps
    /// playing in stereo).
    pub mic_source: bool,
    /// Microphone gain in percent (0..=300) applied to the decoded AAC-ELD.
    pub mic_gain: u8,
    /// Denoise the microphone with RNNoise.
    pub mic_denoise: bool,
    /// Hearing-protection cap on the sink volume (0 = off, 1..100 = max %).
    pub volume_limit: u8,
    /// Host-side adaptive / personalized volume.
    pub auto_volume: crate::auto_volume::Mode,
    pub auto_volume_min: u8,
    pub auto_volume_max: u8,
    /// Crossfeed (speaker-like stereo) for the output effects.
    pub crossfeed: bool,
    pub crossfeed_strength: u8,
    /// -100..100, positive toward the left ear.
    pub balance: i8,
    pub mono: bool,
    /// Connect automatically when the buds' case announces itself ("iCloud
    /// auto-pair"): opening the case brings the link up without a keystroke.
    pub autoconnect: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ble: true,
            ear_detection: true,
            mic: MicSelection::Auto,
            eq_preset: String::new(),
            eq_backend: EqBackendChoice::Auto,
            mic_source: true,
            mic_gain: 100,
            mic_denoise: false,
            volume_limit: 0,
            auto_volume: crate::auto_volume::Mode::Off,
            auto_volume_min: 20,
            auto_volume_max: 80,
            crossfeed: false,
            crossfeed_strength: 30,
            balance: 0,
            mono: false,
            autoconnect: true,
        }
    }
}

impl Config {
    /// The cross-channel output effects, as the EQ manager wants them.
    pub fn effects(&self) -> crate::eq::Effects {
        crate::eq::Effects {
            crossfeed: self.crossfeed,
            crossfeed_strength: self.crossfeed_strength,
            balance: self.balance,
            mono: self.mono,
        }
    }

    /// The settings podctl answers for itself. The rest of `PodSettings`
    /// stays unknown until the device reports it.
    pub fn pod_settings(&self) -> PodSettings {
        PodSettings {
            ear_detection: Some(self.ear_detection),
            mic_selection: Some(self.mic),
            ..PodSettings::default()
        }
    }
}

pub fn path() -> PathBuf {
    crate::xdg::config_dir().join("daemon.toml")
}

/// Read fresh every time it is needed: the file is small, and a change
/// then takes effect without restarting the daemon.
pub fn load() -> Config {
    let mut cfg = Config::default();
    if let Ok(text) = std::fs::read_to_string(path()) {
        apply_text(&mut cfg, &text);
    }
    // A per-device file overrides the base for the last connected pair.
    if let Some(mac) = active_mac()
        && let Ok(text) = std::fs::read_to_string(device_path(&mac))
    {
        apply_text(&mut cfg, &text);
    }
    cfg
}

fn active_path() -> PathBuf {
    crate::xdg::state_dir().join("active")
}

/// The last AirPods MAC the daemon saw, if any.
pub fn active_mac() -> Option<String> {
    std::fs::read_to_string(active_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Record the active pair, so per-device settings apply to it.
pub fn set_active_mac(mac: Option<&str>) -> std::io::Result<()> {
    let p = active_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match mac {
        Some(m) => std::fs::write(p, m),
        None => {
            let _ = std::fs::remove_file(p);
            Ok(())
        }
    }
}

/// Per-device settings file for one MAC.
pub fn device_path(mac: &str) -> PathBuf {
    let base = path();
    let dir = base.parent().unwrap_or_else(|| std::path::Path::new("."));
    dir.join("devices")
        .join(format!("{}.toml", mac.replace(':', "")))
}

#[cfg(test)]
fn from_text(text: &str) -> Config {
    let mut cfg = Config::default();
    apply_text(&mut cfg, text);
    cfg
}

fn apply_text(cfg: &mut Config, text: &str) {
    for raw in text.lines() {
        let trimmed = raw.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "ble" => {
                if let Some(on) = parse_bool(v) {
                    cfg.ble = on;
                }
            }
            "ear_detection" => {
                if let Some(on) = parse_bool(v) {
                    cfg.ear_detection = on;
                }
            }
            "mic" => {
                if let Ok(mic) = v.parse() {
                    cfg.mic = mic;
                }
            }
            "eq_preset" => {
                cfg.eq_preset = v.to_string();
            }
            "eq_backend" => {
                if let Ok(b) = v.parse() {
                    cfg.eq_backend = b;
                }
            }
            "mic_gain" => {
                if let Ok(n) = v.parse::<u8>() {
                    cfg.mic_gain = n.min(200);
                }
            }
            "mic_source" => {
                if let Some(on) = parse_bool(v) {
                    cfg.mic_source = on;
                }
            }
            "auto_volume" => {
                if let Ok(m) = v.parse() {
                    cfg.auto_volume = m;
                }
            }
            "auto_volume_min" => {
                if let Ok(n) = v.parse::<u8>() {
                    cfg.auto_volume_min = n.min(100);
                }
            }
            "auto_volume_max" => {
                if let Ok(n) = v.parse::<u8>() {
                    cfg.auto_volume_max = n.min(100);
                }
            }
            "volume_limit" => {
                if let Ok(n) = v.parse::<u8>() {
                    cfg.volume_limit = n.min(100);
                }
            }
            "mic_denoise" => {
                if let Some(on) = parse_bool(v) {
                    cfg.mic_denoise = on;
                }
            }
            "crossfeed" => {
                if let Some(on) = parse_bool(v) {
                    cfg.crossfeed = on;
                }
            }
            "crossfeed_strength" => {
                if let Ok(n) = v.parse::<u8>() {
                    cfg.crossfeed_strength = n;
                }
            }
            "balance" => {
                if let Ok(n) = v.parse::<i8>() {
                    cfg.balance = n;
                }
            }
            "mono" => {
                if let Some(on) = parse_bool(v) {
                    cfg.mono = on;
                }
            }
            "autoconnect" => {
                if let Some(on) = parse_bool(v) {
                    cfg.autoconnect = on;
                }
            }
            _ => {}
        }
    }
}

pub fn set_ble(on: bool) -> std::io::Result<()> {
    set("ble", &on.to_string())
}

pub fn set_ear_detection(on: bool) -> std::io::Result<()> {
    set("ear_detection", &on.to_string())
}

pub fn set_mic(mic: MicSelection) -> std::io::Result<()> {
    set("mic", mic.as_str())
}

pub fn set_eq_preset(preset: &str) -> std::io::Result<()> {
    set("eq_preset", &format!("\"{}\"", preset.replace('"', "")))
}

pub fn set_eq_backend(choice: EqBackendChoice) -> std::io::Result<()> {
    set("eq_backend", &format!("\"{}\"", choice.as_str()))
}

pub fn set_mic_gain(gain: u8) -> std::io::Result<()> {
    set("mic_gain", &gain.min(200).to_string())
}

pub fn set_auto_volume(mode: crate::auto_volume::Mode) -> std::io::Result<()> {
    set("auto_volume", mode.as_str())
}

pub fn set_auto_volume_bounds(min: u8, max: u8) -> std::io::Result<()> {
    set("auto_volume_min", &min.min(100).to_string())?;
    set("auto_volume_max", &max.min(100).to_string())
}

pub fn set_volume_limit(percent: u8) -> std::io::Result<()> {
    set("volume_limit", &percent.min(100).to_string())
}

pub fn set_mic_denoise(on: bool) -> std::io::Result<()> {
    set("mic_denoise", &on.to_string())
}

pub fn set_crossfeed(on: bool) -> std::io::Result<()> {
    set("crossfeed", &on.to_string())
}

pub fn set_crossfeed_strength(n: u8) -> std::io::Result<()> {
    set("crossfeed_strength", &n.to_string())
}

pub fn set_balance(n: i8) -> std::io::Result<()> {
    set("balance", &n.to_string())
}

pub fn set_mono(on: bool) -> std::io::Result<()> {
    set("mono", &on.to_string())
}

pub fn set_autoconnect(on: bool) -> std::io::Result<()> {
    set("autoconnect", &on.to_string())
}

pub fn set_mic_source(on: bool) -> std::io::Result<()> {
    set("mic_source", &on.to_string())
}

/// Write one key, keeping whatever else the file holds.
fn set(key: &str, value: &str) -> std::io::Result<()> {
    // With a known pair, settings go to its own file; without one, the base.
    let p = active_mac()
        .map(|mac| device_path(&mac))
        .unwrap_or_else(path);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in old.lines() {
        let line_key = line
            .split('#')
            .next()
            .unwrap_or("")
            .split('=')
            .next()
            .unwrap_or("")
            .trim();
        if line_key == key {
            lines.push(format!("{key} = {value}"));
            replaced = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !replaced {
        lines.push(format!("{key} = {value}"));
    }
    let mut f = std::fs::File::create(&p)?;
    for line in lines {
        writeln!(f, "{line}")?;
    }
    Ok(())
}

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "yes" | "1" | "on" => Some(true),
        "false" | "no" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// Validate the settings file; returns human-readable issues.
pub fn check() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Vec::new();
    };
    let mut issues = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            issues.push(format!("line {}: expected key = value", n + 1));
            continue;
        };
        let k = k.trim();
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k {
            "ble" | "ear_detection" | "mic_source" | "autoconnect" => {
                if parse_bool(v).is_none() {
                    issues.push(format!("line {}: {k} expects true/false", n + 1));
                }
            }
            "mic" => {
                if v.parse::<MicSelection>().is_err() {
                    issues.push(format!("line {}: mic expects auto|left|right", n + 1));
                }
            }
            "auto_volume" => {
                if v.parse::<crate::auto_volume::Mode>().is_err() {
                    issues.push(format!(
                        "line {}: auto_volume expects off|adaptive|personalized",
                        n + 1
                    ));
                }
            }
            "auto_volume_min" | "auto_volume_max" => {
                if v.parse::<u8>().map(|x| x > 100).unwrap_or(true) {
                    issues.push(format!("line {}: {k} expects 0..100", n + 1));
                }
            }
            "volume_limit" | "mic_gain" | "crossfeed_strength" => {
                if v.parse::<u8>().is_err() {
                    issues.push(format!("line {}: {k} expects 0..255", n + 1));
                }
            }
            "balance" => {
                if v.parse::<i8>().is_err() {
                    issues.push(format!("line {}: balance expects -100..100", n + 1));
                }
            }
            "mic_denoise" | "crossfeed" | "mono" => {
                if parse_bool(v).is_none() {
                    issues.push(format!("line {}: {k} expects true/false", n + 1));
                }
            }
            "eq_backend" => {
                if v.parse::<EqBackendChoice>().is_err() {
                    issues.push(format!(
                        "line {}: eq_backend expects auto|pipewire|pulseaudio",
                        n + 1
                    ));
                }
            }
            "eq_preset" => {}
            other => issues.push(format!("line {}: unknown key '{other}'", n + 1)),
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::{Config, from_text};
    use crate::model::MicSelection;

    #[test]
    fn listens_unless_told_otherwise() {
        assert!(Config::default().ble);
        assert!(from_text("").ble);
        assert!(from_text("ble = maybe").ble);
        assert!(from_text("other = false").ble);
    }

    #[test]
    fn reads_the_switch() {
        assert!(!from_text("ble = false").ble);
        assert!(!from_text("  ble=off  # no scanning").ble);
        assert!(!from_text("ble = \"no\"").ble);
        assert!(from_text("ble = on").ble);
    }

    /// The buds don't report these two, so the file has to answer — and
    /// an answer the file doesn't give is "on" and "auto", never unknown.
    #[test]
    fn ear_detection_and_mic_default_to_on_and_auto() {
        let cfg = from_text("");
        assert!(cfg.ear_detection);
        assert_eq!(cfg.mic, MicSelection::Auto);
        let s = cfg.pod_settings();
        assert_eq!(s.ear_detection, Some(true));
        assert_eq!(s.mic_selection, Some(MicSelection::Auto));
    }

    #[test]
    fn reads_ear_detection_and_mic() {
        let cfg = from_text("ear_detection = false\nmic = left\nble = false\n");
        assert!(!cfg.ear_detection);
        assert_eq!(cfg.mic, MicSelection::AlwaysLeft);
        assert!(!cfg.ble);
        assert_eq!(from_text("mic = nonsense").mic, MicSelection::Auto);
        assert!(from_text("ear_detection = nonsense").ear_detection);
    }
}
