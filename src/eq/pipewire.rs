//! `PipeWire` EQ backend.
//!
//! The filter chain runs in a child `pipewire -c <conf>` process owned by the
//! daemon (the same way `PipeWire`'s own `filter-chain.conf` is meant to be run),
//! so it lives exactly as long as we want it and dies with the daemon.
//!
//! * **Smart filter** (`WirePlumber` ≥ 0.5): the EQ sink is declared as a
//!   `WirePlumber` smart filter targeting the `AirPods` by Bluetooth address.
//!   `WirePlumber` transparently inserts it in front of the `AirPods` for any
//!   stream headed there; the user's default sink is never touched, and it
//!   survives A2DP ⇄ HFP profile switches.
//! * **Legacy** (older WirePlumber): the EQ output is pinned to the `AirPods`
//!   sink by node name and the EQ sink is made the default output while
//!   active; the previous default is restored when EQ stops.

use super::Address;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::preset::{EqPreset, FilterType};
use super::{StatusSink, run_cmd};

/// The surround chain's sink (see `crate::surround`).
const SURROUND_SINK: &str = "podctl_surround";

/// Every chain generation gets its own node names (`<prefix>.<n>`) so a new
/// chain can be brought up before the old one is torn down: streams are then
/// moved across, and players never see their sink disappear (mpv pauses when
/// it does). Prefix, not a fixed name, is what the rest of podctl looks for.
pub const SINK_PREFIX: &str = "airpods_eq_sink";
pub const OUT_PREFIX: &str = "airpods_eq_output";

/// Probe for a usable `PipeWire`. Returns `Some(smart_filters_supported)`.
pub async fn detect() -> Option<bool> {
    // The server must be up and we must be able to spawn our own instance.
    run_cmd("pw-cli", &["info", "0"]).await.ok()?;
    which("pipewire")?;
    // WirePlumber 0.5.x advertises smart filters, but on 0.5.18 + PipeWire
    // 1.6.10 the chain loads and links yet never processes audio: a +20 dB
    // band is measured as a no-op. The explicit loopback (legacy) routing
    // does apply the graph, so it is the default; PODCTL_EQ_SMART=1 opts
    // back into the smart filter for the systems where it works.
    let smart = std::env::var_os("PODCTL_EQ_SMART").is_some()
        && match run_cmd("wireplumber", &["--version"]).await {
            Ok(out) => wireplumber_supports_smart_filters(&out),
            Err(_) => false,
        };
    Some(smart)
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|dir| PathBuf::from(dir).join(bin))
        .find(|p| p.is_file())
}

/// `wireplumber --version` prints e.g. "Compiled with libwireplumber 0.5.14".
fn wireplumber_supports_smart_filters(version_output: &str) -> bool {
    version_output
        .split_whitespace()
        .filter_map(|tok| {
            let mut parts = tok.split('.').map(|p| p.parse::<u32>().ok());
            Some((parts.next()??, parts.next()??))
        })
        .any(|(major, minor)| (major, minor) >= (0, 5))
}

/// SPA-JSON string literal.
fn spa_str(s: &str) -> String {
    let escaped: String = s
        .chars()
        .filter(|c| !c.is_control())
        .flat_map(|c| match c {
            '"' | '\\' => vec!['\\', c],
            _ => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

fn label(t: FilterType) -> &'static str {
    match t {
        FilterType::Peaking => "bq_peaking",
        FilterType::Lowshelf => "bq_lowshelf",
        FilterType::Highshelf => "bq_highshelf",
        FilterType::Lowpass => "bq_lowpass",
        FilterType::Highpass => "bq_highpass",
        FilterType::Notch => "bq_notch",
    }
}

pub enum Routing<'a> {
    /// `WirePlumber` smart filter matched on the `AirPods`' BT address.
    Smart { address: Address },
    /// Explicit link to a sink node by name.
    Target { node_name: &'a str },
}

/// Build a standalone `PipeWire` client config that hosts the filter chain.
pub fn generate_config(
    preset: &EqPreset,
    effects: &super::Effects,
    routing: &Routing,
    sink_node: &str,
    out_node: &str,
) -> String {
    // Gain staging: the stored preamp only avoids clipping, which makes an EQ
    // that boosts anything noticeably quieter than no EQ at all. Normalise it
    // to the loudness of the flat signal instead, still capped by the headroom
    // the preset's own peaks need.
    let cfg = crate::config::load();
    let normalised = super::dsp::auto_preamp_with_guard(preset, 48_000.0, cfg.eq_clip_guard);
    let preset = if cfg.eq_auto_gain && normalised.is_finite() {
        &EqPreset {
            preamp: normalised,
            ..preset.clone()
        }
    } else {
        preset
    };
    let description = spa_str(&format!("AirPods EQ ({})", preset.name));
    let (capture_extra, playback_extra) = match routing {
        Routing::Smart { address } => (
            format!(
                "\n        filter.smart = true\
                 \n        filter.smart.name = \"airpods-helper-eq\"\
                 \n        filter.smart.target = {{ api.bluez5.address = {} media.class = \"Audio/Sink\" }}",
                spa_str(&address.clone())
            ),
            String::new(),
        ),
        Routing::Target { node_name } => (
            String::new(),
            format!(
                "\n        target.object = {}\n        node.dont-fallback = true",
                spa_str(node_name)
            ),
        ),
    };

    if effects.is_empty() {
        // Simple per-channel chain: PipeWire applies it to each channel.
        let mut lines: Vec<String> = Vec::new();
        if preset.preamp.abs() > 0.001 {
            lines.push(format!(
                "          {{ type = builtin name = preamp label = bq_highshelf \
                 control = {{ \"Freq\" = 0.00 \"Q\" = 1.000 \"Gain\" = {:.2} }} }}",
                preset.preamp
            ));
        }
        for (i, b) in preset.bands.iter().enumerate() {
            lines.push(format!(
                "          {{ type = builtin name = band{i} label = {} \
                 control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}",
                label(b.filter_type),
                b.freq,
                b.q,
                b.gain
            ));
        }
        if lines.is_empty() {
            lines.push(
                "          { type = builtin name = preamp label = bq_highshelf \
                 control = { \"Freq\" = 0.00 \"Q\" = 1.000 \"Gain\" = 0.00 } }"
                    .into(),
            );
        }
        let names: Vec<String> = lines
            .iter()
            .filter_map(|l| {
                let n = l.split("name = ").nth(1)?.split(' ').next()?;
                Some(n.to_string())
            })
            .collect();
        let links: Vec<String> = names
            .windows(2)
            .map(|w| {
                format!(
                    "          {{ output = \"{}:Out\" input = \"{}:In\" }}",
                    w[0], w[1]
                )
            })
            .collect();
        return format!(
            r#"# Generated by podctl — do not edit; rewritten on every EQ change.
# Preset: {id}
context.properties = {{
  log.level = 0
}}
context.spa-libs = {{
  audio.convert.* = audioconvert/libspa-audioconvert
  support.*       = support/libspa-support
}}
context.modules = [
  {{ name = libpipewire-module-rt args = {{ nice.level = -11 }} flags = [ ifexists nofail ] }}
  {{ name = libpipewire-module-protocol-native }}
  {{ name = libpipewire-module-client-node }}
  {{ name = libpipewire-module-adapter }}
  {{ name = libpipewire-module-filter-chain
    args = {{
      node.description = {description}
      media.name       = {description}
      audio.channels   = 2
      audio.position   = [ FL FR ]
      filter.graph = {{
        nodes = [
{nodes}
        ]
        links = [
{links}
        ]
      }}
      capture.props = {{
        node.name   = "{sink_node}"
        media.class = "Audio/Sink"
        node.suspend-on-idle = false{capture_extra}
      }}
      playback.props = {{
        node.name    = "{out_node}"
        node.passive = true
        node.suspend-on-idle = false{playback_extra}
      }}
    }}
  }}
]
"#,
            id = preset.id,
            nodes = lines.join("\n"),
            links = links.join("\n"),
            sink_node = sink_node,
            out_node = out_node,
        );
    }

    // Explicit stereo graph so cross-channel effects (crossfeed, balance,
    // mono) can be expressed. The EQ chain is built per channel.
    let mut nodes: Vec<String> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    let mut cur: [String; 2] = [String::new(), String::new()];
    for (ch, prefix) in ["eqL", "eqR"].iter().enumerate() {
        let preamp = format!("{prefix}_preamp");
        nodes.push(format!(
            "          {{ type = builtin name = {preamp} label = bq_highshelf \
             control = {{ \"Freq\" = 0.00 \"Q\" = 1.000 \"Gain\" = {:.2} }} }}",
            preset.preamp
        ));
        let mut prev = preamp;
        for (i, b) in preset.bands.iter().enumerate() {
            let name = format!("{prefix}_band{i}");
            nodes.push(format!(
                "          {{ type = builtin name = {name} label = {} \
                 control = {{ \"Freq\" = {:.2} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}",
                label(b.filter_type),
                b.freq,
                b.q,
                b.gain
            ));
            links.push(format!(
                "          {{ output = \"{prev}:Out\" input = \"{name}:In\" }}"
            ));
            prev = name;
        }
        cur[ch] = prev;
    }
    let inputs = ["eqL_preamp:In".to_string(), "eqR_preamp:In".to_string()];

    if effects.crossfeed {
        let cross = (f64::from(effects.crossfeed_strength.clamp(1, 80)) / 100.0).clamp(0.01, 0.8);
        let main = 1.0 - cross;
        nodes.push(format!(
            "          {{ type = builtin name = xfL label = mixer \
             control = {{ \"Gain 1\" = {main:.3} \"Gain 2\" = {cross:.3} }} }}"
        ));
        nodes.push(format!(
            "          {{ type = builtin name = xfR label = mixer \
             control = {{ \"Gain 1\" = {main:.3} \"Gain 2\" = {cross:.3} }} }}"
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"xfL:In 1\" }}",
            cur[0]
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"xfL:In 2\" }}",
            cur[1]
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"xfR:In 1\" }}",
            cur[1]
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"xfR:In 2\" }}",
            cur[0]
        ));
        cur = ["xfL".into(), "xfR".into()];
    }

    if effects.balance != 0 {
        let b = f64::from(effects.balance.clamp(-100, 100)) / 100.0;
        let gl = if b > 0.0 { 1.0 - b } else { 1.0 };
        let gr = if b < 0.0 { 1.0 + b } else { 1.0 };
        // There is no `gain` builtin label here; a high shelf at 0 Hz is
        // PipeWire's idiom for a flat gain stage (the preamp uses it too).
        // Never emit -inf: a hard mute is -60 dB, which PipeWire accepts.
        let db = |linear: f64| (20.0 * linear.log10()).max(-60.0);
        let gl_db = db(gl);
        let gr_db = db(gr);
        nodes.push(format!(
            "          {{ type = builtin name = balL label = bq_highshelf \
             control = {{ \"Freq\" = 0.00 \"Q\" = 1.000 \"Gain\" = {gl_db:.2} }} }}"
        ));
        nodes.push(format!(
            "          {{ type = builtin name = balR label = bq_highshelf \
             control = {{ \"Freq\" = 0.00 \"Q\" = 1.000 \"Gain\" = {gr_db:.2} }} }}"
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"balL:In\" }}",
            cur[0]
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"balR:In\" }}",
            cur[1]
        ));
        cur = ["balL".into(), "balR".into()];
    }

    if effects.mono {
        nodes.push(
            "          { type = builtin name = monoMix label = mixer control = { \"Gain 1\" = 0.500 \"Gain 2\" = 0.500 } }"
                .into(),
        );
        nodes.push("          { type = builtin name = monoL label = copy }".into());
        nodes.push("          { type = builtin name = monoR label = copy }".into());
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"monoMix:In 1\" }}",
            cur[0]
        ));
        links.push(format!(
            "          {{ output = \"{}:Out\" input = \"monoMix:In 2\" }}",
            cur[1]
        ));
        links.push("          { output = \"monoMix:Out\" input = \"monoL:In\" }".into());
        links.push("          { output = \"monoMix:Out\" input = \"monoR:In\" }".into());
        cur = ["monoL".into(), "monoR".into()];
    }

    let outputs = [format!("{}:Out", cur[0]), format!("{}:Out", cur[1])];

    format!(
        r#"# Generated by podctl — do not edit; rewritten on every EQ/effects change.
# Preset: {id}
context.properties = {{
  log.level = 0
}}
context.spa-libs = {{
  audio.convert.* = audioconvert/libspa-audioconvert
  support.*       = support/libspa-support
}}
context.modules = [
  {{ name = libpipewire-module-rt args = {{ nice.level = -11 }} flags = [ ifexists nofail ] }}
  {{ name = libpipewire-module-protocol-native }}
  {{ name = libpipewire-module-client-node }}
  {{ name = libpipewire-module-adapter }}
  {{ name = libpipewire-module-filter-chain
    args = {{
      node.description = {description}
      media.name       = {description}
      filter.graph = {{
        nodes = [
{nodes}
        ]
        links = [
{links}
        ]
        inputs  = [ {inputs} ]
        outputs = [ {outputs} ]
      }}
      capture.props = {{
        node.name      = "{sink_node}"
        media.class    = "Audio/Sink"
        audio.channels = 2
        audio.position = [ FL FR ]
        node.suspend-on-idle = false{capture_extra}
      }}
      playback.props = {{
        node.name      = "{out_node}"
        node.passive   = true
        audio.channels = 2
        audio.position = [ FL FR ]
        node.suspend-on-idle = false{playback_extra}
      }}
    }}
  }}
]
"#,
        id = preset.id,
        nodes = nodes.join("\n"),
        links = links.join("\n"),
        sink_node = sink_node,
        out_node = out_node,
        inputs = inputs
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect::<Vec<_>>()
            .join(" "),
        outputs = outputs
            .iter()
            .map(|i| format!("\"{i}\""))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("airpods-helper")
}

fn conf_path() -> PathBuf {
    runtime_dir().join("eq-filter-chain.conf")
}

/// The sink the live chain plays into, read back from its config. The target
/// is baked in when the chain starts, so an `AirPods` reconnect (which renames
/// the bluez node) leaves it pointing at a node that no longer exists, and
/// `node.dont-fallback` keeps the chain silent instead of rerouting.
pub fn chain_target() -> Option<String> {
    let conf = std::fs::read_to_string(conf_path()).ok()?;
    conf.lines().find_map(|line| {
        line.trim()
            .split_once("target.object")
            .and_then(|(_, rest)| rest.split_once('='))
            .map(|(_, v)| v.trim().trim_matches('"').to_string())
    })
}

fn pid_path() -> PathBuf {
    runtime_dir().join("eq-filter-chain.pid")
}

/// Start the filter-chain process. Its stderr is drained into `last_line`
/// continuously (an undrained pipe would eventually block it), and it gets
/// SIGTERM if the daemon dies without cleaning up.
async fn spawn(config: &str, last_line: Arc<std::sync::Mutex<String>>) -> std::io::Result<Child> {
    tokio::fs::create_dir_all(runtime_dir()).await?;
    let path = conf_path();
    tokio::fs::write(&path, config).await?;
    let mut cmd = Command::new("pipewire");
    cmd.arg("-c")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    super::die_with_parent(&mut cmd);
    let mut child = cmd.spawn()?;
    if let Some(pid) = child.id() {
        let _ = tokio::fs::write(pid_path(), pid.to_string()).await;
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    *last_line
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = line;
                }
            }
        });
    }
    Ok(child)
}

/// Clean up after a previous run that didn't exit cleanly (crash, SIGKILL):
/// stop an orphaned filter process and un-point the default sink at it.
pub async fn cleanup_stale() {
    if let Ok(pid) = tokio::fs::read_to_string(pid_path()).await
        && let Ok(pid) = pid.trim().parse::<i32>()
    {
        let cmdline = tokio::fs::read(format!("/proc/{pid}/cmdline"))
            .await
            .unwrap_or_default();
        let ours = String::from_utf8_lossy(&cmdline).contains(&*conf_path().to_string_lossy());
        if ours {
            info!("stopping EQ filter process {pid} left by a previous run");
            // SAFETY: plain kill(2) on a pid we verified runs our config.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    let _ = tokio::fs::remove_file(pid_path()).await;
    if run_cmd("pw-cli", &["info", "0"]).await.is_ok()
        && get_configured_default()
            .await
            .as_deref()
            .is_some_and(|d| d.starts_with(SINK_PREFIX))
    {
        info!("clearing a default sink that still points at the EQ from a previous run");
        set_configured_default(None).await;
    }
}

/// Minimal view of `pw-dump` output.
#[derive(serde::Deserialize)]
struct PwObject {
    #[serde(default)]
    info: Option<PwInfo>,
}
#[derive(serde::Deserialize)]
struct PwInfo {
    #[serde(default)]
    props: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Name of the `AirPods`' `PipeWire` output node, if it currently exists.
pub async fn find_bluez_sink(address: &Address) -> Option<String> {
    let dump = run_cmd("pw-dump", &[]).await.ok()?;
    let objects: Vec<PwObject> = serde_json::from_str(&dump).ok()?;
    let want = address.clone();
    objects.into_iter().find_map(|o| {
        let props = o.info?.props?;
        let get = |k: &str| props.get(k).and_then(|v| v.as_str());
        (get("media.class") == Some("Audio/Sink")
            && get("api.bluez5.address").is_some_and(|a| a.eq_ignore_ascii_case(&want)))
        .then(|| get("node.name").map(str::to_string))
        .flatten()
    })
}

async fn get_configured_default() -> Option<String> {
    let out = run_cmd(
        "pw-metadata",
        &["-n", "default", "0", "default.configured.audio.sink"],
    )
    .await
    .ok()?;
    let value = out.split("value:'").nth(1)?.split('\'').next()?;
    let json: serde_json::Value = serde_json::from_str(value).ok()?;
    json.get("name")?.as_str().map(str::to_string)
}

async fn set_configured_default(name: Option<&str>) {
    let result = match name {
        Some(name) => {
            let value = serde_json::json!({ "name": name }).to_string();
            run_cmd(
                "pw-metadata",
                &[
                    "-n",
                    "default",
                    "0",
                    "default.configured.audio.sink",
                    &value,
                    "Spa:String:JSON",
                ],
            )
            .await
        }
        None => {
            run_cmd(
                "pw-metadata",
                &["-n", "default", "-d", "0", "default.configured.audio.sink"],
            )
            .await
        }
    };
    if let Err(e) = result {
        warn!("failed to set default sink: {e}");
    }
}

/// What must be undone when a legacy-mode EQ stops.
#[derive(Debug, Default)]
pub struct Restore {
    /// `Some(prev)` once we've redirected the default sink; `prev` is what it
    /// was before (`None` = nothing configured).
    previous_default: Option<Option<String>>,
}

impl Restore {
    /// Point the default output at the EQ, remembering the current one.
    async fn redirect_default(&mut self, sink: &str) {
        if self.previous_default.is_none() {
            // Never remember ourselves as "previous" (e.g. after a crash).
            let prev = get_configured_default()
                .await
                .filter(|d| !d.starts_with(SINK_PREFIX) && d != SURROUND_SINK);
            self.previous_default = Some(prev);
        }
        // With the surround chain in front of us, streams belong on its sink;
        // the EQ chain then sits between it and the buds.
        let want = if crate::audio::has_sink(SURROUND_SINK) {
            SURROUND_SINK.to_string()
        } else {
            sink.to_string()
        };
        set_configured_default(Some(&want)).await;
    }

    pub async fn run(self) {
        let _ = tokio::fs::remove_file(pid_path()).await;
        if let Some(prev) = self.previous_default {
            // Only restore if we're still the default — the user may have
            // picked something else in the meantime.
            let ours = |d: Option<&str>| {
                d.is_some_and(|n| n.starts_with(SINK_PREFIX) || n == SURROUND_SINK)
            };
            if ours(get_configured_default().await.as_deref()) {
                debug!("restoring default sink to {prev:?}");
                set_configured_default(prev.as_deref()).await;
            }
        }
    }
}

/// Move every stream playing into `from` onto `to`.
async fn move_sink_inputs(from: &str, to: &str) {
    let Some(from_id) = crate::audio::sink_by_name(from).map(|s| s.id) else {
        return;
    };
    let Ok(out) = tokio::process::Command::new("pactl")
        .args(["list", "sink-inputs"])
        .output()
        .await
    else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut index: Option<&str> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Sink Input #") {
            index = Some(rest);
            continue;
        }
        let Some(rest) = line.strip_prefix("Sink: ") else {
            continue;
        };
        let Ok(sink_id) = rest.trim().parse::<u32>() else {
            continue;
        };
        if sink_id == from_id
            && let Some(id) = index
        {
            let _ = tokio::process::Command::new("pactl")
                .args(["move-sink-input", id, to])
                .status()
                .await;
        }
    }
}

/// Run the EQ until cancelled (the task is aborted). Restarts the filter
/// process with backoff if it dies (e.g. `PipeWire` restarted).
pub async fn supervise(
    preset: EqPreset,
    address: Address,
    smart: bool,
    effects: super::Effects,
    status: StatusSink,
    restore: Arc<Mutex<Restore>>,
    generation: Arc<AtomicU32>,
) {
    const MAX_BACKOFF: Duration = Duration::from_secs(30);
    let mut backoff = Duration::from_secs(1);
    loop {
        // Wait until the AirPods' audio sink exists (A2DP can come up a few
        // seconds after connecting, and goes away during calls).
        let sink = loop {
            if let Some(sink) = find_bluez_sink(&address).await {
                break sink;
            } else {
                status.waiting();
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };

        // One generation per attempt, so a replacement chain can exist next
        // to the running one while the streams are moved across.
        let generation_no = generation.fetch_add(1, Ordering::SeqCst) + 1;
        let sink_name = format!("{SINK_PREFIX}.{generation_no}");
        let out_name = format!("{OUT_PREFIX}.{generation_no}");
        let previous_default = get_configured_default().await;
        let routing = if smart {
            Routing::Smart {
                address: address.clone(),
            }
        } else {
            Routing::Target { node_name: &sink }
        };
        let last_line = Arc::new(std::sync::Mutex::new(String::new()));
        let mut child = match spawn(
            &generate_config(&preset, &effects, &routing, &sink_name, &out_name),
            last_line.clone(),
        )
        .await
        {
            Ok(child) => child,
            Err(e) => {
                status.error(format!("failed to start PipeWire filter chain: {e}"));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        let started = tokio::time::Instant::now();
        info!(
            "EQ filter chain started (preset '{}', {} mode)",
            preset.id,
            if smart { "smart-filter" } else { "legacy" }
        );
        if !smart {
            // Give the node a moment to register before pointing the default at it.
            tokio::time::sleep(Duration::from_millis(300)).await;
            // Seamless handover: streams still play into the previous
            // chain's sink. Move them to this one first — a stream whose
            // sink vanishes makes mpv pause, and moving is lossless.
            if let Some(prev) = previous_default.as_deref()
                && prev != sink_name
                && prev.starts_with(SINK_PREFIX)
            {
                move_sink_inputs(prev, &sink_name).await;
            }
            restore.lock().await.redirect_default(&sink_name).await;
            // Unity gain on the chain sink: the buds' own sink carries the
            // user's volume, and putting the same level here as well applied
            // it twice — everything played through the chain came out 20 dB
            // quieter than the same signal with the EQ off. A new chain sink
            // starts at 100 %, so the buds just need the saved level back.
            if crate::audio::sink_by_name(&sink_name).is_some() {
                let level = crate::config::load().volume;
                crate::audio::mark_chain_rebuilt();
                if level > 0 {
                    // The fresh sink may inherit a volume of its own, and that
                    // lands a moment after it appears: settle, then make the
                    // heard level match what was saved.
                    let a = address.clone();
                    tokio::task::spawn_blocking(move || {
                        std::thread::sleep(Duration::from_millis(1200));
                        crate::audio::settle_chain_volume(&a, level);
                        std::thread::sleep(Duration::from_millis(2000));
                        crate::audio::settle_chain_volume(&a, level);
                    });
                }
            }
        }

        // Track the AirPods sink while the filter runs. pw-dump isn't free,
        // so poll quickly only while waiting and rarely once active.
        let exit = loop {
            let current = find_bluez_sink(&address).await;
            // A legacy chain whose PipeWire connection dropped keeps the
            // process alive with no nodes: it looks active while doing
            // nothing. Give a fresh chain a grace period, then require it to
            // still own its sink.
            if !smart
                && started.elapsed() > Duration::from_secs(5)
                && !crate::audio::has_sink(&sink_name)
            {
                break None;
            }
            match &current {
                Some(name) if smart || *name == sink => status.active(),
                Some(_) => break None, // legacy: pinned node was replaced — respawn
                None if smart => status.waiting(), // WirePlumber re-links when it's back
                None => break None,    // legacy: don't leave the default pointing at a dead end
            }
            let every = Duration::from_secs(if current.is_some() { 30 } else { 3 });
            tokio::select! {
                exit = child.wait() => break Some(exit),
                () = tokio::time::sleep(every) => {}
            }
        };

        let Some(exit) = exit else {
            // Legacy target went away or changed: tear down and start over.
            drop(child);
            std::mem::take(&mut *restore.lock().await).run().await;
            status.waiting();
            continue;
        };
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1); // it ran fine for a while; this is a fresh failure
        }
        let detail = last_line
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let msg = match exit {
            Ok(code) => format!("PipeWire filter chain exited ({code}) {detail}"),
            Err(e) => format!("PipeWire filter chain failed: {e}"),
        };
        warn!("{msg}; restarting in {}s", backoff.as_secs());
        status.error(msg.trim().to_string());
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Remove the drop-in older versions wrote into `PipeWire`'s own config dir.
/// It loaded an unrouted "`AirPods` EQ" sink into the main `PipeWire` process on
/// every restart.
pub async fn remove_legacy_dropin() {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(base) = base else { return };
    let path = base.join("pipewire/pipewire.conf.d/99-airpods-eq.conf");
    if tokio::fs::remove_file(&path).await.is_ok() {
        info!(
            "removed stale {} left by an older airpods-helper; restart PipeWire \
             (systemctl --user restart pipewire) if an orphan 'AirPods EQ' device is still listed",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eq::preset::EqBand;

    fn preset() -> EqPreset {
        EqPreset {
            id: "test".into(),
            name: "Test \"quoted\"".into(),
            description: String::new(),
            preamp: -3.0,
            bands: vec![
                EqBand {
                    filter_type: FilterType::Lowshelf,
                    freq: 105.0,
                    q: 0.7,
                    gain: 4.0,
                },
                EqBand {
                    filter_type: FilterType::Peaking,
                    freq: 3000.0,
                    q: 2.0,
                    gain: -2.5,
                },
            ],
        }
    }

    #[test]
    fn wireplumber_version_detection() {
        assert!(wireplumber_supports_smart_filters(
            "wireplumber\nCompiled with libwireplumber 0.5.14\nLinked with libwireplumber 0.5.14"
        ));
        assert!(!wireplumber_supports_smart_filters(
            "Compiled with libwireplumber 0.4.17"
        ));
        assert!(!wireplumber_supports_smart_filters("garbage"));
    }

    #[test]
    fn effects_graph_has_cross_channel_nodes() {
        let fx = super::super::Effects {
            crossfeed: true,
            crossfeed_strength: 30,
            balance: -40,
            mono: true,
        };
        let conf = generate_config(
            &preset(),
            &fx,
            &Routing::Target {
                node_name: "bluez_output.AA_BB.1",
            },
            "airpods_eq_sink.1",
            "airpods_eq_output.1",
        );
        assert!(conf.contains("name = xfL label = mixer"), "{conf}");
        assert!(conf.contains("name = xfR label = mixer"), "{conf}");
        assert!(conf.contains("name = balL label = bq_highshelf"), "{conf}");
        assert!(conf.contains("name = monoMix label = mixer"), "{conf}");
        assert!(
            conf.contains("inputs  = [ \"eqL_preamp:In\" \"eqR_preamp:In\" ]"),
            "{conf}"
        );
        assert!(
            conf.contains("outputs = [ \"monoL:Out\" \"monoR:Out\" ]"),
            "{conf}"
        );
        assert!(!conf.contains("filter.smart"), "explicit graph, not smart");
    }

    #[test]
    fn smart_config_targets_address() {
        let addr: Address = "AA:BB:CC:DD:EE:FF".to_string();
        let conf = generate_config(
            &preset(),
            &Default::default(),
            &Routing::Smart { address: addr },
            "airpods_eq_sink.1",
            "airpods_eq_output.1",
        );
        assert!(conf.contains("filter.smart = true"));
        assert!(conf.contains("api.bluez5.address = \"AA:BB:CC:DD:EE:FF\""));
        assert!(conf.contains("label = bq_lowshelf"));
        assert!(conf.contains("{ output = \"preamp:Out\" input = \"band0:In\" }"));
        assert!(conf.contains("{ output = \"band0:Out\" input = \"band1:In\" }"));
        assert!(conf.contains("AirPods EQ (Test \\\"quoted\\\")"));
        assert!(!conf.contains("target.object"));
    }

    #[test]
    fn legacy_config_pins_target() {
        let conf = generate_config(
            &preset(),
            &Default::default(),
            &Routing::Target {
                node_name: "bluez_output.AA_BB.1",
            },
            "airpods_eq_sink.1",
            "airpods_eq_output.1",
        );
        assert!(conf.contains("target.object = \"bluez_output.AA_BB.1\""));
        assert!(conf.contains("node.dont-fallback = true"));
        assert!(!conf.contains("filter.smart"));
    }

    /// Spawns a real filter chain against the machine's current default sink.
    /// Run with `cargo test -- --ignored` on a desktop with PipeWire.
    #[tokio::test]
    #[ignore]
    async fn live_filter_chain_links_to_sink() {
        let sink = run_cmd("pactl", &["get-default-sink"])
            .await
            .unwrap()
            .trim()
            .to_string();
        let conf = generate_config(
            &preset(),
            &Default::default(),
            &Routing::Target { node_name: &sink },
            "airpods_eq_sink.1",
            "airpods_eq_output.1",
        );
        let mut child = spawn(&conf, Default::default()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let links = run_cmd("pw-link", &["-l"]).await.unwrap();
        child.kill().await.unwrap();
        assert!(links.contains("airpods_eq_output.1:output_FL"), "{links}");
        assert!(links.contains(&format!("{sink}:playback_FL")), "{links}");
    }
}
