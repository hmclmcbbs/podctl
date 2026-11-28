use std::process::{Command, Stdio};

use crate::model::{AudioState, Profile};

#[derive(Clone, Debug)]
pub struct SinkInfo {
    pub name: String,
    pub address: String,
    pub id: u32,
    pub is_default: bool,
}

#[derive(Clone, Debug)]
pub struct CardInfo {
    pub name: String,
    pub address: String,
    pub active_profile: String,
    pub profiles: Vec<String>,
    pub codec: Option<String>,
}

/// `PipeWire` and `PulseAudio` name a device's sink and card after its
/// address: `bluez_output.AA_BB_CC_DD_EE_01.1` (the suffix differs
/// between `WirePlumber` versions), `bluez_card.AA_BB_CC_DD_EE_01`.
fn bluez_prefix(kind: &str, addr: &str) -> String {
    format!("{kind}.{}.", addr.replace(':', "_"))
}

/// The sink of the device at `addr`, or `None` when it has none — it is
/// disconnected, or its card sits in the `off` profile.
#[must_use]
pub fn sink_for(addr: &str) -> Option<SinkInfo> {
    let (out, default) = short_sinks(true)?;
    pick_sink(&out, addr, default.as_deref())
}

/// `pactl list sinks short`, plus (optionally) the configured default sink.
/// Every lookup below goes through this so one operation never pays for the
/// same listing twice.
fn short_sinks(with_default: bool) -> Option<(String, Option<String>)> {
    let out = pactl(&["list", "sinks", "short"]).ok()?;
    let default = with_default.then(|| default_sink_name().ok()).flatten();
    Some((out, default))
}

/// The EQ chain's capture sink (see `eq::pipewire`), which is what streams
/// play into while the chain runs.
const EQ_CHAIN_SINK: &str = "airpods_eq_sink";

/// Sinks podctl puts in front of the buds. While one of these is the default
/// sink, what the user hears still comes out of the `AirPods`, so anything that
/// asks "is the `AirPods` the output" has to say yes.
#[must_use]
pub fn is_chain_sink(name: &str) -> bool {
    name.starts_with(EQ_CHAIN_SINK) || name == "podctl_surround"
}

/// The volume a sink is at, in percent.
#[must_use]
pub fn volume_percent(name: &str) -> Option<u8> {
    parse_sink_volume_percent(name)
}

/// A sink by its node name.
#[must_use]
/// The `AirPods`' own sink (`bluez_output.*`), which the effects chains play
/// into. Its name carries a connection counter, so it changes on every
/// reconnect — anything that pins it must be refreshed afterwards.
pub fn buds_sink_name() -> Option<String> {
    let (out, _) = short_sinks(false)?;
    out.lines().find_map(|line| {
        let mut cols = line.split('\t');
        cols.next()?;
        let name = cols.next()?;
        name.starts_with("bluez_output.").then(|| name.to_string())
    })
}

pub fn sink_by_name(name: &str) -> Option<SinkInfo> {
    let (out, default) = short_sinks(true)?;
    out.lines().find_map(|line| {
        let mut cols = line.split('\t');
        let id = cols.next()?.parse::<u32>().ok()?;
        let n = cols.next()?;
        (n == name).then(|| SinkInfo {
            name: n.to_string(),
            address: String::new(),
            id,
            is_default: default.as_deref() == Some(n),
        })
    })
}

/// Whether a sink with this node name exists right now.
#[must_use]
pub fn has_sink(name: &str) -> bool {
    sink_by_name(name).is_some()
}

/// The EQ chain's current sink. Chains are named `<prefix>.<generation>` so a
/// replacement can run beside the old one; the default one wins, otherwise
/// the newest generation does.
#[must_use]
pub fn chain_sink(addr: &str) -> Option<SinkInfo> {
    let (out, default) = short_sinks(true)?;
    parse_chain_sink(&out, default.as_deref(), addr)
}

fn parse_chain_sink(out: &str, default: Option<&str>, addr: &str) -> Option<SinkInfo> {
    let mut best: Option<(u32, SinkInfo)> = None;
    for line in out.lines() {
        let mut cols = line.split('\t');
        let Some(id) = cols.next().and_then(|c| c.parse::<u32>().ok()) else {
            continue;
        };
        let Some(name) = cols.next() else {
            continue;
        };
        if !name.starts_with(EQ_CHAIN_SINK) {
            continue;
        }
        let generation = name
            .strip_prefix(EQ_CHAIN_SINK)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.parse::<u32>().ok())
            .unwrap_or(0);
        let is_default = default == Some(name);
        let info = SinkInfo {
            name: name.to_string(),
            address: addr.to_string(),
            id,
            is_default,
        };
        let better = match &best {
            None => true,
            Some((best_gen, existing)) => {
                (is_default && !existing.is_default)
                    || (is_default == existing.is_default && generation > *best_gen)
            }
        };
        if better {
            best = Some((generation, info));
        }
    }
    best.map(|(_, info)| info)
}

/// The current chain sink's node name, for anything that has to point at it.
#[must_use]
pub fn chain_sink_name() -> Option<String> {
    chain_sink("").map(|s| s.name)
}

/// Set the volume where it belongs: on the buds' sink. The EQ chain sits in
/// front of it, so putting the same level on the chain sink as well applied
/// the attenuation twice and made every EQ preset far quieter than the same
/// music with the EQ off. A suspended sink drops the change, so this is
/// best-effort.
pub fn set_volume_pair(addr: &str, percent: u8) -> anyhow::Result<()> {
    let (buds, chain) = both_sinks(addr);
    let Some(buds) = buds else {
        return Err(anyhow::anyhow!("no AirPods audio sink"));
    };
    // `percent` is what the user should hear. The chain's volume can only be
    // lowered, so make up the difference on the buds' side instead of trying
    // to put the chain back to unity.
    let target = match chain {
        Some(chain) => {
            let chain_pct = u16::from(volume_percent(&chain.name).unwrap_or(100).max(1));
            ((u16::from(percent) * 100) / chain_pct).min(100) as u8
        }
        None => percent,
    };
    set_volume(&buds, target)
}

/// The buds' sink and the EQ chain sink from a single `pactl` listing: the
/// pair is set together often enough that two listings would be waste.
fn both_sinks(addr: &str) -> (Option<SinkInfo>, Option<SinkInfo>) {
    let Some((out, _)) = short_sinks(false) else {
        return (None, None);
    };
    let buds = pick_sink(&out, addr, None);
    let chain = parse_chain_sink(&out, None, addr);
    (buds, chain)
}

/// Volume the chain sink was last seen at, so a change made from outside
/// podctl (the desktop's volume keys act on the default sink, which is the
/// chain) can be told apart from our own bookkeeping.
static LAST_CHAIN_PCT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// A fresh chain sink gets its volume assigned a moment after it appears.
/// Until this deadline passes, a change there is `PipeWire` settling, not the
/// user reaching for the volume keys.
static CHAIN_SETTLING: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Call right after a chain sink was created.
pub fn mark_chain_rebuilt() {
    if let Ok(mut g) = CHAIN_SETTLING.lock() {
        *g = Some(std::time::Instant::now() + std::time::Duration::from_secs(8));
    }
}

fn chain_settling() -> bool {
    CHAIN_SETTLING
        .lock()
        .ok()
        .and_then(|g| *g)
        .is_some_and(|deadline| std::time::Instant::now() < deadline)
}

/// Put the chain back to unity and give the buds the level the user wants.
/// The chain carries no gain, otherwise the volume applies twice.
pub fn settle_chain_volume(addr: &str, wanted: u8) {
    use std::sync::atomic::Ordering;
    let (buds, chain) = both_sinks(addr);
    if let Some(chain) = &chain {
        let _ = set_volume(chain, 100);
        LAST_CHAIN_PCT.store(100, Ordering::Relaxed);
    }
    if let Some(buds) = &buds {
        let _ = set_volume(buds, if wanted == 0 { 100 } else { wanted });
    }
}

/// The desktop's volume keys act on the default sink, which is the chain while
/// the EQ runs. Fold such a drop into the buds' volume and put the chain back
/// to unity, so the level keeps living in one place. Returns the buds' new
/// percentage when it moved.
pub fn fold_chain_volume(addr: &str) -> Option<u8> {
    use std::sync::atomic::Ordering;
    if chain_settling() {
        return None;
    }
    let (buds, chain) = both_sinks(addr);
    let buds = buds?;
    let chain = chain?;
    let chain_pct = volume_percent(&chain.name)?;
    let previous = LAST_CHAIN_PCT.swap(chain_pct, Ordering::Relaxed);
    if chain_pct >= 99 || previous == chain_pct {
        return None;
    }
    let buds_pct = volume_percent(&buds.name)?;
    let target = (u16::from(buds_pct) * u16::from(chain_pct) / 100).clamp(1, 100) as u8;
    let _ = set_volume(&buds, target);
    if set_volume(&chain, 100).is_ok() && volume_percent(&chain.name).is_some_and(|p| p >= 99) {
        Some(target)
    } else {
        // Could not restore the chain: undo the buds change rather than fold
        // the same drop over and over on every tick.
        let _ = set_volume(&buds, buds_pct);
        None
    }
}

/// The level actually heard: the chain sits in front of the buds, so the two
/// volumes multiply. `PipeWire` refuses to raise a filter-chain sink's volume
/// once it is lowered (volume keys land on it as the default sink), so the
/// chain is never assumed to be at unity.
#[must_use]
pub fn effective_volume(addr: &str) -> Option<u8> {
    let (buds, chain) = both_sinks(addr);
    let buds = buds?;
    let buds_pct = volume_percent(&buds.name)?;
    Some(match chain {
        Some(chain) => {
            let chain_pct = volume_percent(&chain.name).unwrap_or(100);
            (u16::from(buds_pct) * u16::from(chain_pct) / 100).clamp(1, 100) as u8
        }
        None => buds_pct,
    })
}

/// Mute the buds only; the chain stays open (see `set_volume_pair`).
pub fn set_mute_pair(addr: &str, muted: bool) -> anyhow::Result<()> {
    let (buds, chain) = both_sinks(addr);
    let mut first = None;
    if let Some(sink) = buds {
        first = Some(set_muted(&sink, muted));
    }
    if let Some(chain) = chain {
        let _ = set_muted(&chain, false);
    }
    first.unwrap_or_else(|| Err(anyhow::anyhow!("no AirPods audio sink")))
}

fn pick_sink(out: &str, addr: &str, default: Option<&str>) -> Option<SinkInfo> {
    let want = bluez_prefix("bluez_output", addr);
    for line in out.lines() {
        let mut cols = line.split('\t');
        let Some(id) = cols.next().and_then(|c| c.parse::<u32>().ok()) else {
            continue;
        };
        let name = cols.next()?.to_string();
        if !name.starts_with(&want) {
            continue;
        }
        let is_default = default == Some(name.as_str());
        return Some(SinkInfo {
            name,
            address: addr.to_string(),
            id,
            is_default,
        });
    }
    None
}

/// Whether that device's sink is actually playing something right now
/// (`PipeWire` reports `RUNNING`; idle and suspended sinks carry no audio).
#[must_use]
pub fn sink_running_for(addr: &str) -> bool {
    sink_state_for(addr) == Some(true)
}

/// 电脑上有没有**用户的**播放流（哪怕暂停着）。
///
/// 用来区分"播放器还开着、只是暂停了"和"什么都没开"：后者可以立刻把耳机
/// 让出去，前者要宽容得多。podctl 自己的 EQ 链路流不算 —— 它一直挂在那儿。
#[must_use]
pub fn has_any_streams() -> bool {
    let Ok(out) = pactl(&["list", "sink-inputs"]) else {
        return false;
    };
    // 每条流是一个 "Sink Input #<id>" 段。我们自己的 EQ 链路（
    // "AirPods EQ (预设名)"）不算用户的播放。
    out.split("Sink Input #")
        .skip(1)
        .any(|block| !block.contains("AirPods EQ"))
}

/// 电脑上是否**真的**在放用户的声音。
///
/// 只看"未被暂停的、用户的"播放流：podctl 自己的 EQ 链路流不算，暂停中的
/// 播放器也不算。用 sink 的 RUNNING 状态判断会误判 —— 一接上耳机、链路一
/// 建起来，那条 sink 有时就是 RUNNING，于是"手机刚拿到又被电脑抢回去"。
#[must_use]
pub fn local_playback_running() -> bool {
    let Ok(out) = pactl(&["list", "sink-inputs"]) else {
        return false;
    };
    out.split("Sink Input #").skip(1).any(|block| {
        if block.contains("AirPods EQ") {
            return false;
        }
        // 系统提示音（"message-new-instant.oga" 这类）不算"用户要听东西":
        // 我们自己的"已断开"通知就是它, 会立刻把刚交出去的耳机再抢回来。
        if block.contains("/usr/share/sounds/") {
            return false;
        }
        !block
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("Corked: yes"))
    })
}

/// Whether the device's sink is running, or `None` without one.
#[must_use]
pub fn sink_state_for(addr: &str) -> Option<bool> {
    let out = pactl(&["list", "sinks", "short"]).ok()?;
    sink_state(&out, addr)
}

fn sink_state(out: &str, addr: &str) -> Option<bool> {
    let want = bluez_prefix("bluez_output", addr);
    out.lines().find_map(|l| {
        let cols: Vec<&str> = l.split('\t').collect();
        cols.get(1)
            .is_some_and(|n| n.starts_with(&want))
            .then(|| cols.last() == Some(&"RUNNING"))
    })
}

/// The card of the device at `addr`. Looked up by name rather than
/// through its sink: in the `off` profile there is no sink, and deriving
/// one from the other left `profile`, `codec` and `latency` with
/// "no `AirPods` card found" and no way back.
#[must_use]
pub fn card_for(addr: &str) -> Option<CardInfo> {
    let target = format!("bluez_card.{}", addr.replace(':', "_"));
    let out = pactl(&["list", "cards"]).ok()?;
    let mut card = parse_card_block(&out, &target)?;
    if card.codec.is_none() {
        // The plain `a2dp-sink` profile doesn't name its codec, and it
        // is not always AAC — without AAC built in, PipeWire runs SBC
        // in it.
        card.codec = running_codec(addr);
    }
    Some(card)
}

/// What the sink of the device at `addr` is actually encoding with.
fn running_codec(addr: &str) -> Option<String> {
    let out = pactl(&["list", "sinks"]).ok()?;
    parse_sink_codec(&out, addr)
}

fn parse_sink_codec(out: &str, addr: &str) -> Option<String> {
    let want = bluez_prefix("bluez_output", addr);
    let mut ours = false;
    for line in out.lines() {
        if line.starts_with("Sink #") {
            ours = false;
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(name) = trimmed.strip_prefix("Name:") {
            ours = name.trim().starts_with(&want);
            continue;
        }
        if ours
            && let Some(v) = trimmed.strip_prefix("api.bluez5.codec")
            && let Some(v) = v.trim().strip_prefix('=')
        {
            let codec = v.trim().trim_matches('"').to_ascii_lowercase();
            if !codec.is_empty() {
                return Some(codec);
            }
        }
    }
    None
}

fn parse_card_block(out: &str, target: &str) -> Option<CardInfo> {
    let mut current: Vec<String> = Vec::new();
    let mut blocks: Vec<Vec<String>> = Vec::new();
    for line in out.lines() {
        if line.starts_with("Card #") && !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
        }
        current.push(line.to_string());
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    for block in blocks {
        let name_line = block.iter().find(|l| l.trim_start().starts_with("Name:"))?;
        let name = name_line
            .trim_start()
            .trim_start_matches("Name:")
            .trim()
            .to_string();
        if name != target {
            continue;
        }
        let address = extract_address(&name)?;
        let active_profile = block
            .iter()
            .find(|l| l.trim_start().starts_with("Active Profile:"))
            .map(|l| {
                l.trim_start()
                    .trim_start_matches("Active Profile:")
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        let mut profiles = Vec::new();
        let mut in_profiles = false;
        for line in &block {
            if line.trim_start().starts_with("Profiles:") {
                in_profiles = true;
                continue;
            }
            if in_profiles {
                if !line.starts_with("\t\t") && !line.starts_with("        ") {
                    break;
                }
                if let Some(idx) = line.find(':') {
                    let n = line[..idx].trim().to_string();
                    if !n.is_empty() {
                        profiles.push(n);
                    }
                }
            }
        }
        let codec = extract_codec(&active_profile);
        return Some(CardInfo {
            name,
            address,
            active_profile,
            profiles,
            codec,
        });
    }
    None
}

fn extract_address(name: &str) -> Option<String> {
    let body = name
        .strip_prefix("bluez_output.")
        .or_else(|| name.strip_prefix("bluez_card."))?;
    let mac = body.split('.').next()?;
    let with_colons = mac.replace('_', ":");
    if with_colons.len() == 17 && with_colons.chars().filter(|c| *c == ':').count() == 5 {
        Some(with_colons)
    } else {
        None
    }
}

fn extract_codec(profile: &str) -> Option<String> {
    profile
        .strip_prefix("a2dp-sink-")
        .map(std::string::ToString::to_string)
}

pub fn default_sink_name() -> anyhow::Result<String> {
    Ok(pactl(&["get-default-sink"])?.trim().to_string())
}

pub fn set_volume(sink: &SinkInfo, percent: u8) -> anyhow::Result<()> {
    pactl(&["set-sink-volume", &sink.name, &format!("{percent}%")])?;
    Ok(())
}

/// Volume in tenths of a percent, for fades finer than whole steps.
/// Written as a raw `PulseAudio` value (65536 = 100 %) so no decimal
/// separator is involved.
pub fn set_volume_tenths(sink: &SinkInfo, tenths: u16) -> anyhow::Result<()> {
    let raw = u32::from(tenths) * 65536 / 1000;
    pactl(&["set-sink-volume", &sink.name, &raw.to_string()])?;
    Ok(())
}

pub fn set_muted(sink: &SinkInfo, muted: bool) -> anyhow::Result<()> {
    pactl(&["set-sink-mute", &sink.name, if muted { "1" } else { "0" }])?;
    Ok(())
}

pub fn set_default(sink: &SinkInfo) -> anyhow::Result<()> {
    pactl(&["set-default-sink", &sink.name])?;
    Ok(())
}

pub fn set_profile(card: &CardInfo, kind: Profile) -> anyhow::Result<()> {
    let target = pick_profile(card, kind)?;
    pactl(&["set-card-profile", &card.name, &target])?;
    Ok(())
}

fn pick_profile(card: &CardInfo, kind: Profile) -> anyhow::Result<String> {
    let prefs: &[&str] = match kind {
        Profile::HighQuality => &[
            "a2dp-sink",
            "a2dp-sink-aac",
            "a2dp-sink-sbc_xq",
            "a2dp-sink-sbc",
        ],
        Profile::Headset => &[
            "headset-head-unit",
            "headset-head-unit-msbc",
            "headset-head-unit-cvsd",
        ],
        Profile::Off => &["off"],
    };
    for pref in prefs {
        if card.profiles.iter().any(|p| p == pref) {
            return Ok((*pref).to_string());
        }
    }
    anyhow::bail!(
        "no matching profile for '{}' (available: {})",
        kind.as_str(),
        card.profiles.join(", ")
    )
}

pub fn set_codec(card: &CardInfo, codec: &str) -> anyhow::Result<()> {
    let codec = codec.trim().to_ascii_lowercase();
    let target = format!("a2dp-sink-{codec}");
    if !card.profiles.contains(&target) {
        // The codec the plain `a2dp-sink` profile runs has no profile of
        // its own to switch to — it is already the one asked for.
        if card.codec.as_deref() == Some(codec.as_str()) {
            return Ok(());
        }
        anyhow::bail!(
            "codec '{codec}' not available (try one of: {})",
            available_codecs(card).join(", ")
        );
    }
    pactl(&["set-card-profile", &card.name, &target])?;
    Ok(())
}

#[must_use]
pub fn available_codecs(card: &CardInfo) -> Vec<String> {
    let mut out: Vec<String> = card
        .profiles
        .iter()
        .filter_map(|p| {
            p.strip_prefix("a2dp-sink-")
                .map(std::string::ToString::to_string)
        })
        .collect();
    if let Some(running) = &card.codec
        && !out.iter().any(|c| c == running)
    {
        out.push(running.clone());
    }
    out.sort();
    out.dedup();
    out
}

pub fn set_latency_offset(card: &CardInfo, ms: i32) -> anyhow::Result<()> {
    let usec = i64::from(ms).saturating_mul(1_000).to_string();
    let _ = pactl(&[
        "set-port-latency-offset",
        &card.name,
        "headphone-output",
        &usec,
    ]);
    let _ = pactl(&[
        "set-port-latency-offset",
        &card.name,
        "headphone-hf-output",
        &usec,
    ]);
    Ok(())
}

#[must_use]
pub fn snapshot(addr: &str) -> AudioState {
    let Some(sink) = sink_for(addr) else {
        return AudioState::default();
    };
    let card = card_for(addr);
    let volume_percent = effective_volume(addr);
    let muted = parse_sink_mute(&sink.name);
    let (profile, codec, available) = match &card {
        Some(c) => (
            logical_profile(&c.active_profile),
            c.codec.clone(),
            available_codecs(c),
        ),
        None => (None, None, Vec::new()),
    };
    AudioState {
        volume_percent,
        muted,
        profile,
        codec,
        available_codecs: available,
        is_default_sink: sink.is_default,
        latency_offset_ms: 0,
    }
}

fn logical_profile(active: &str) -> Option<Profile> {
    if active.is_empty() || active == "off" {
        Some(Profile::Off)
    } else if active.starts_with("a2dp-sink") {
        Some(Profile::HighQuality)
    } else if active.starts_with("headset-head-unit") {
        Some(Profile::Headset)
    } else {
        None
    }
}

fn parse_sink_volume_percent(name: &str) -> Option<u8> {
    let out = pactl(&["get-sink-volume", name]).ok()?;
    let pct = out.split('%').next()?.rsplit([' ', '/']).next()?.trim();
    pct.parse::<u8>().ok().map(|v| v.min(150))
}

fn parse_sink_mute(name: &str) -> bool {
    pactl(&["get-sink-mute", name]).is_ok_and(|s| s.contains("yes"))
}

fn pactl(args: &[&str]) -> anyhow::Result<String> {
    tracing::debug!(?args, "pactl");
    // pactl's gettext-translated booleans ("Mute: yes" → "Mute: ja" on a
    // German system) and translated mute/profile labels break the parser
    // on non-C locales. Force C across the board.
    let out = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| anyhow::anyhow!("pactl not in PATH? ({e})"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("pactl {:?} failed: {}", args, err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A command that writes raw s16le samples of everything playing to
/// `sink` on stdout. `pw-record` captures the sink directly; `PipeWire`'s
/// pulse `.monitor` source hands `parec` silence for Bluetooth sinks, so
/// that route is only the fallback on a plain `PulseAudio` box.
#[must_use]
pub fn capture_cmd(sink: &str, rate: u32, channels: u32) -> Option<Command> {
    if have("pw-record") {
        let mut c = Command::new("pw-record");
        c.args(["--target", sink])
            .args(["-P", "{ stream.capture.sink=true }"])
            .args(["--format", "s16"])
            .args(["--rate", &rate.to_string()])
            .args(["--channels", &channels.to_string()])
            .arg("-");
        return Some(c);
    }
    if have("parec") {
        let mut c = Command::new("parec");
        c.arg(format!("--device={sink}.monitor"))
            .arg(format!("--rate={rate}"))
            .arg(format!("--channels={channels}"))
            .args(["--format=s16le", "--raw"]);
        return Some(c);
    }
    None
}

fn have(bin: &str) -> bool {
    Command::new(bin)
        .arg("--help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// What to say when there is no sink or card to act on: a missing
/// `pactl` (Debian's `pipewire-pulse` does not bring it along) is a
/// different problem from disconnected `AirPods`.
#[must_use]
pub fn nothing_to_act_on(what: &str) -> String {
    if have_pactl() {
        format!("no AirPods {what} found — connect them first.")
    } else {
        "pactl not found — it comes with pulseaudio-utils on Debian, Ubuntu, Fedora and openSUSE, \
         and with pipewire-pulse on Arch."
            .into()
    }
}

/// Which kind of failure an audio error is. `pactl` missing or failing
/// is a backend problem; a sink that is not there may be there once the
/// `AirPods` are connected. Every message from this module that comes
/// from `pactl` names it.
#[must_use]
pub fn error_code_for(message: &str) -> crate::ipc::ErrorCode {
    if message.contains("pactl") {
        crate::ipc::ErrorCode::Backend
    } else {
        crate::ipc::ErrorCode::Unavailable
    }
}

#[must_use]
pub fn have_pactl() -> bool {
    Command::new("pactl")
        .env("LC_ALL", "C")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::{
        CardInfo, available_codecs, error_code_for, nothing_to_act_on, parse_sink_codec, pick_sink,
        set_codec, sink_state,
    };
    use crate::ipc::ErrorCode;

    /// The error kind is read off the message, so the two shapes this
    /// module produces have to stay distinguishable.
    #[test]
    fn a_missing_tool_is_not_a_missing_sink() {
        assert_eq!(error_code_for("pactl not in PATH? (…)"), ErrorCode::Backend);
        assert_eq!(
            error_code_for("pactl [\"list\"] failed: connection refused"),
            ErrorCode::Backend
        );
        assert_eq!(
            error_code_for("no AirPods audio sink found — connect them first."),
            ErrorCode::Unavailable
        );
        // Whichever branch `nothing_to_act_on` takes, the kind follows.
        let message = nothing_to_act_on("audio sink");
        let want = if super::have_pactl() {
            ErrorCode::Unavailable
        } else {
            ErrorCode::Backend
        };
        assert_eq!(error_code_for(&message), want, "{message}");
    }

    /// A Bluetooth speaker and the AirPods, in that order — which is
    /// what made taking the first `bluez_output.*` send the volume,
    /// the profile and the ducking to the speaker.
    const SINKS: &str = "\
42\tbluez_output.FF_EE_DD_CC_BB_AA.1\tPipeWire\ts16le 2ch 44100Hz\tRUNNING
43\tbluez_output.AA_BB_CC_DD_EE_01.1\tPipeWire\ts16le 2ch 44100Hz\tIDLE
44\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED";

    #[test]
    fn picks_the_sink_of_one_device() {
        let s = pick_sink(SINKS, "AA:BB:CC:DD:EE:01", None).expect("AirPods sink");
        assert_eq!(s.name, "bluez_output.AA_BB_CC_DD_EE_01.1");
        assert_eq!(s.id, 43);
        assert!(!s.is_default);
        assert!(pick_sink(SINKS, "11:22:33:44:55:66", None).is_none());
    }

    #[test]
    fn marks_the_default_sink() {
        let default = Some("bluez_output.AA_BB_CC_DD_EE_01.1");
        let s = pick_sink(SINKS, "AA:BB:CC:DD:EE:01", default).expect("AirPods sink");
        assert!(s.is_default);
        let other = pick_sink(SINKS, "FF:EE:DD:CC:BB:AA", default).expect("speaker sink");
        assert!(!other.is_default);
    }

    /// The speaker is the one playing here; the ducking used to measure
    /// and lower whatever it found first.
    #[test]
    fn running_is_per_device() {
        assert_eq!(sink_state(SINKS, "FF:EE:DD:CC:BB:AA"), Some(true));
        assert_eq!(sink_state(SINKS, "AA:BB:CC:DD:EE:01"), Some(false));
        assert_eq!(sink_state(SINKS, "11:22:33:44:55:66"), None);
    }

    /// WirePlumber has named the sink `.a2dp-sink` and `.1` over the
    /// years; neither suffix may be matched on.
    #[test]
    fn suffix_does_not_matter() {
        let older = "7\tbluez_output.AA_BB_CC_DD_EE_01.a2dp-sink\tPipeWire\ts16le\tIDLE";
        let s = pick_sink(older, "AA:BB:CC:DD:EE:01", None).expect("AirPods sink");
        assert_eq!(s.id, 7);
    }

    const SINK_DETAIL: &str = "\
Sink #42
\tState: RUNNING
\tName: bluez_output.FF_EE_DD_CC_BB_AA.1
\tDescription: Speaker
\tProperties:
\t\tapi.bluez5.codec = \"aac\"
\t\tapi.bluez5.profile = \"a2dp-sink\"
Sink #43
\tState: IDLE
\tName: bluez_output.AA_BB_CC_DD_EE_01.1
\tDescription: AirPods
\tProperties:
\t\tapi.bluez5.codec = \"sbc\"
\t\tapi.bluez5.profile = \"a2dp-sink\"";

    /// The plain `a2dp-sink` profile was read as AAC, and a PipeWire
    /// built without AAC runs SBC in it — `status` said "aac" over an
    /// SBC stream. The sink itself says which one it is.
    #[test]
    fn the_codec_comes_from_the_sink() {
        assert_eq!(
            parse_sink_codec(SINK_DETAIL, "AA:BB:CC:DD:EE:01").as_deref(),
            Some("sbc")
        );
        assert_eq!(
            parse_sink_codec(SINK_DETAIL, "FF:EE:DD:CC:BB:AA").as_deref(),
            Some("aac")
        );
        assert!(parse_sink_codec(SINK_DETAIL, "11:22:33:44:55:66").is_none());
    }

    fn card(profiles: &[&str], codec: Option<&str>) -> CardInfo {
        CardInfo {
            name: "bluez_card.AA_BB_CC_DD_EE_01".into(),
            address: "AA:BB:CC:DD:EE:01".into(),
            active_profile: "a2dp-sink".into(),
            profiles: profiles.iter().map(|p| p.to_string()).collect(),
            codec: codec.map(|c| c.to_string()),
        }
    }

    /// `a2dp-sink` is not a codec of its own, so the list names what it
    /// runs instead of claiming AAC is on offer.
    #[test]
    fn available_codecs_are_the_real_ones() {
        let c = card(
            &["off", "a2dp-sink", "a2dp-sink-sbc_xq", "headset-head-unit"],
            Some("sbc"),
        );
        assert_eq!(available_codecs(&c), vec!["sbc", "sbc_xq"]);
        let with_aac = card(&["a2dp-sink", "a2dp-sink-aac"], Some("aac"));
        assert_eq!(available_codecs(&with_aac), vec!["aac"]);
    }

    #[test]
    fn asking_for_the_codec_already_running_is_no_error() {
        let c = card(&["off", "a2dp-sink", "a2dp-sink-sbc_xq"], Some("sbc"));
        set_codec(&c, "SBC").expect("already running sbc");
        let err = set_codec(&c, "aac").expect_err("no aac here").to_string();
        assert!(err.contains("not available"), "{err}");
    }
}
