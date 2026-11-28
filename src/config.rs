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
    #[must_use]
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
    /// Offer the "`AirPods` Microphone" source (AAC-ELD over AAP, A2DP keeps
    /// playing in stereo).
    pub mic_source: bool,
    /// Microphone gain in percent (0..=300) applied to the decoded AAC-ELD.
    pub mic_gain: u8,
    /// Denoise the microphone with `RNNoise`.
    pub mic_denoise: bool,
    /// Normalise the EQ's preamp so a preset sounds as loud as no EQ at all.
    pub eq_auto_gain: bool,
    /// Cap that normalisation at the preset's headroom, so it cannot clip at
    /// full scale — off by default, because it makes boosting presets quieter
    /// than the same music with the EQ off.
    pub eq_clip_guard: bool,
    /// Keep the 7.1 virtual surround chain running while the buds are up.
    pub surround: bool,
    /// Last volume the user picked (0 = never set). A freshly created
    /// Bluetooth sink starts at 100 %, so connecting the buds otherwise
    /// switched everything to full blast.
    pub volume: u8,
    /// Hearing-protection cap on the sink volume (0 = off, 1..100 = max %).
    pub volume_limit: u8,
    /// Crossfeed (speaker-like stereo) for the output effects.
    pub crossfeed: bool,
    pub crossfeed_strength: u8,
    /// -100..100, positive toward the left ear.
    pub balance: i8,
    pub mono: bool,
    /// Connect automatically when the buds' case announces itself ("iCloud
    /// auto-pair"): opening the case brings the link up without a keystroke.
    pub autoconnect: bool,
    /// 跟着音频走: 电脑开始放音就把耳机连过来, 电脑空闲一段时间就让给手机
    /// (AirPods 只会连着一边, 想让"谁在放就归谁"只能由这边主动连接/断开)。
    pub follow_audio: bool,
    /// 电脑**完全没有声音**（没有任何播放流）多久之后把耳机让出去（秒）。
    ///
    /// 这是"电脑 → 手机"唯一可行的做法：耳机一次只连一台设备，苹果又只在
    /// 自家设备间自动切换，手机没法从电脑手里抢，只能电脑主动放手。
    /// 0 = 永不放手。
    pub idle_release_secs: u64,
    /// 播放器还开着但一直暂停时，多久之后放手（秒）。
    ///
    /// 比上一条长：暂停通常意味着"还要接着看"，不该立刻断掉；但也不能太长，
    /// 否则暂停着想把耳机交给手机时要等太久。0 = 不放手。
    pub paused_release_secs: u64,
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
            eq_auto_gain: true,
            eq_clip_guard: false,
            surround: false,
            volume: 0,
            volume_limit: 0,
            crossfeed: false,
            crossfeed_strength: 30,
            balance: 0,
            mono: false,
            // 上游默认不开这个。开着等于让适配器一看到耳机就去连 ——
            // 手机那边永远抢不过它。
            autoconnect: false,
            follow_audio: true,
            idle_release_secs: 8,
            paused_release_secs: 120,
        }
    }
}

impl Config {
    /// The cross-channel output effects, as the EQ manager wants them.
    #[must_use]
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
    #[must_use]
    pub fn pod_settings(&self) -> PodSettings {
        PodSettings {
            ear_detection: Some(self.ear_detection),
            mic_selection: Some(self.mic),
            ..PodSettings::default()
        }
    }
}

#[must_use]
pub fn path() -> PathBuf {
    crate::xdg::config_dir().join("daemon.toml")
}

/// Read fresh every time it is needed: the file is small, and a change
/// then takes effect without restarting the daemon.
/// One parsed config, keyed by what the files looked like when it was read.
/// `load()` is called on every daemon tick and several times per CLI command;
/// re-reading and re-parsing two files each time is pure waste.
struct Cached {
    base: Stamp,
    device: Option<(PathBuf, Stamp)>,
    cfg: Config,
}

type Stamp = Option<(Option<std::time::SystemTime>, u64)>;

static CACHE: std::sync::Mutex<Option<Cached>> = std::sync::Mutex::new(None);

fn stamp(p: &std::path::Path) -> Stamp {
    std::fs::metadata(p)
        .ok()
        .map(|m| (m.modified().ok(), m.len()))
}

pub fn load() -> Config {
    let base_path = path();
    let mac = active_mac();
    let device_path = mac.as_ref().map(|m| device_path(m));
    let base = stamp(&base_path);
    let device = device_path.as_ref().map(|p| (p.clone(), stamp(p)));

    {
        let guard = CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = &*guard
            && cached.base == base
            && cached.device == device
        {
            return cached.cfg.clone();
        }
    }

    let mut cfg = Config::default();
    if let Ok(text) = std::fs::read_to_string(&base_path) {
        apply_text(&mut cfg, &text);
    }
    // A per-device file overrides the base for the last connected pair.
    if let Some((p, _)) = &device
        && let Ok(text) = std::fs::read_to_string(p)
    {
        apply_text(&mut cfg, &text);
    }

    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some(Cached {
            base,
            device,
            cfg: cfg.clone(),
        });
    }
    cfg
}

/// Forget the cached parse; callers that write the file use this.
fn invalidate_cache() {
    if let Ok(mut guard) = CACHE.lock() {
        *guard = None;
    }
}

fn active_path() -> PathBuf {
    crate::xdg::state_dir().join("active")
}

/// The last `AirPods` MAC the daemon saw, if any.
#[must_use]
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
    if let Some(m) = mac {
        std::fs::write(p, m)
    } else {
        let _ = std::fs::remove_file(p);
        Ok(())
    }
}

/// Per-device settings file for one MAC.
#[must_use]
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
            "eq_clip_guard" => {
                if let Some(on) = parse_bool(v) {
                    cfg.eq_clip_guard = on;
                }
            }
            "eq_auto_gain" => {
                if let Some(on) = parse_bool(v) {
                    cfg.eq_auto_gain = on;
                }
            }
            "surround" => {
                if let Some(on) = parse_bool(v) {
                    cfg.surround = on;
                }
            }
            "volume" => {
                if let Some(n) = v.trim().parse::<u8>().ok().map(|n| n.min(100)) {
                    cfg.volume = n;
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
            "follow_audio" => {
                if let Some(on) = parse_bool(v) {
                    cfg.follow_audio = on;
                }
            }
            "idle_release_secs" => {
                if let Ok(secs) = v.trim().parse::<u64>() {
                    cfg.idle_release_secs = secs;
                }
            }
            "paused_release_secs" => {
                if let Ok(secs) = v.trim().parse::<u64>() {
                    cfg.paused_release_secs = secs;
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

pub fn set_eq_clip_guard(on: bool) -> std::io::Result<()> {
    set("eq_clip_guard", &on.to_string())
}

pub fn set_eq_auto_gain(on: bool) -> std::io::Result<()> {
    set("eq_auto_gain", &on.to_string())
}

pub fn set_surround(on: bool) -> std::io::Result<()> {
    set("surround", &on.to_string())
}

pub fn set_volume(percent: u8) -> std::io::Result<()> {
    set("volume", &percent.min(100).to_string())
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

pub fn set_follow_audio(on: bool) -> std::io::Result<()> {
    set("follow_audio", &on.to_string())
}

pub fn set_idle_release_secs(secs: u64) -> std::io::Result<()> {
    set("idle_release_secs", &secs.to_string())
}

pub fn set_paused_release_secs(secs: u64) -> std::io::Result<()> {
    set("paused_release_secs", &secs.to_string())
}

pub fn set_mic_source(on: bool) -> std::io::Result<()> {
    set("mic_source", &on.to_string())
}

/// Write one key, keeping whatever else the file holds.
fn set(key: &str, value: &str) -> std::io::Result<()> {
    // With a known pair, settings go to its own file; without one, the base.
    let p = active_mac().map_or_else(path, |mac| device_path(&mac));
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
    drop(f);
    invalidate_cache();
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
#[must_use]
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
            "ble" | "ear_detection" | "mic_source" | "autoconnect" | "follow_audio" => {
                if parse_bool(v).is_none() {
                    issues.push(format!("line {}: {k} expects true/false", n + 1));
                }
            }
            "mic" => {
                if v.parse::<MicSelection>().is_err() {
                    issues.push(format!("line {}: mic expects auto|left|right", n + 1));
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
            "mic_denoise" | "crossfeed" | "mono" | "surround" => {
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
