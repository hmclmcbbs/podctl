//! Host-side 7.1 → binaural virtual surround.
//!
//! Builds a `PipeWire` filter-chain that turns an 8-channel virtual sink into a
//! stereo HRTF-rendered signal, using the `sofa` spatializer and a `.sofa`
//! HRTF dataset. Each surround channel is convolved against head-related
//! impulse responses at its speaker angle, so the result has real
//! directionality over headphones instead of a plain gain downmix.
//!
//! `podctl surround on` starts the chain detached, points the default sink at
//! the virtual sink and targets the `AirPods` for its output; `off` reverses it.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const SINK_NAME: &str = "podctl_surround";
const OUT_NAME: &str = "podctl_surround_out";

/// Where the runtime chain config and the state file live.
fn runtime_dir() -> PathBuf {
    crate::xdg::runtime_home()
        .unwrap_or_else(std::env::temp_dir)
        .join("podctl")
}

fn conf_path() -> PathBuf {
    runtime_dir().join("surround-chain.conf")
}

fn log_path() -> PathBuf {
    runtime_dir().join("surround-chain.log")
}

/// Under `state_dir` (not `state_home`): that is the directory the tray unit
/// is allowed to write, and the CLI reads the same path.
fn state_path() -> PathBuf {
    crate::xdg::state_dir().join("surround.json")
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, Default)]
struct State {
    pid: i32,
    previous_default: String,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub running: bool,
    pub sink: String,
    pub sofa: String,
    pub previous_default: String,
}

/// First existing SOFA dataset. `default.sofa` is a symlink to KEMAR on Arch.
fn find_sofa() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/usr/share/libmysofa/default.sofa"),
        PathBuf::from("/usr/share/libmysofa/MIT_KEMAR_normal_pinna.sofa"),
        PathBuf::from("/usr/share/pipewire/sofa/dtf.sofa"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join(".local/share/pipewire/hrir/default.sofa"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// The `AirPods`' `PipeWire` sink node name, from `pactl`.
fn airpods_sink() -> Option<String> {
    let out = Command::new("pactl")
        .args(["list", "short", "sinks"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .find(|c| c.len() >= 2 && c[1].starts_with("bluez_output."))
        .map(|c| c[1].to_string())
}

fn default_sink() -> Option<String> {
    let out = Command::new("pactl")
        .arg("get-default-sink")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

fn sink_exists(name: &str) -> bool {
    let Ok(out) = Command::new("pactl")
        .args(["list", "short", "sinks"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.split('\t').nth(1) == Some(name))
}

fn define(sofa: &str) -> String {
    // Bass management: below the crossover the ears cannot localise, and the
    // measured HRIRs roll the low end off hard (-37 dB at 40 Hz vs a plain
    // pass-through), which is what made the effect thin. Those frequencies
    // take a low-passed path straight to both ears; everything above goes
    // through the HRTF for direction.
    const XOVER: f32 = 120.0;
    // The HRIR convolution costs level (about -26 dB with the KEMAR set);
    // this brings the chain back to roughly parity.
    const GAIN: f32 = 9.0;
    // Bass arrives at both ears, slightly under the HRTF sum so it sits in.
    const BASS: f32 = 0.7;

    let speakers: [(&str, f32, f32); 8] = [
        ("FL", 30.0, 0.0),
        ("FR", 330.0, 0.0),
        ("FC", 0.0, 0.0),
        ("LFE", 0.0, -30.0),
        ("RL", 150.0, 0.0),
        ("RR", 210.0, 0.0),
        ("SL", 90.0, 0.0),
        ("SR", 270.0, 0.0),
    ];

    let mut nodes: Vec<String> = Vec::new();
    let mut links: Vec<String> = Vec::new();

    // Front pair is fanned out so its low end can bypass the HRTF.
    for spk in ["FL", "FR"] {
        nodes.push(format!(
            "                    {{ type = builtin label = copy name = c{spk} }}"
        ));
    }
    for (spk, az, el) in speakers {
        nodes.push(format!(
            "                    {{ type = builtin label = bq_highpass name = hp{spk} control = {{ \"Freq\" = {XOVER} \"Q\" = 0.707 }} }}"
        ));
        nodes.push(format!(
            "                    {{ type = sofa label = spatializer name = sp{spk} config = {{ filename = \"{sofa}\" normalize = true gain = {GAIN} }} control = {{ \"Azimuth\" = {az:.1} \"Elevation\" = {el:.1} \"Radius\" = 3.0 }} }}"
        ));
        if spk == "FL" || spk == "FR" {
            links.push(format!(
                "                    {{ output = \"c{spk}:Out\" input = \"hp{spk}:In\" }}"
            ));
        }
        // The high-pass feeds the HRTF; without this link the spatializer
        // has no input and the channel is silent (only bass would survive).
        links.push(format!(
            "                    {{ output = \"hp{spk}:Out\" input = \"sp{spk}:In\" }}"
        ));
    }
    // Bass paths.
    nodes.push(format!(
        "                    {{ type = builtin label = bq_lowpass name = lpL control = {{ \"Freq\" = {XOVER} \"Q\" = 0.707 }} }}"
    ));
    nodes.push(format!(
        "                    {{ type = builtin label = bq_lowpass name = lpR control = {{ \"Freq\" = {XOVER} \"Q\" = 0.707 }} }}"
    ));
    nodes.push(format!(
        "                    {{ type = builtin label = mixer name = bass control = {{ \"Gain 1\" = {BASS} \"Gain 2\" = {BASS} }} }}"
    ));
    links.push("                    { output = \"cFL:Out\" input = \"lpL:In\" }".into());
    links.push("                    { output = \"cFR:Out\" input = \"lpR:In\" }".into());
    links.push("                    { output = \"lpL:Out\" input = \"bass:In 1\" }".into());
    links.push("                    { output = \"lpR:Out\" input = \"bass:In 2\" }".into());

    // Per-ear summing in two halves (the mixer takes at most eight inputs).
    for (ear, suffix) in [("L", "Out L"), ("R", "Out R")] {
        nodes.push(format!(
            "                    {{ type = builtin label = mixer name = mix{ear}a control = {{ \"Gain 1\" = 1.0 \"Gain 2\" = 1.0 \"Gain 3\" = 1.0 \"Gain 4\" = 1.0 }} }}"
        ));
        nodes.push(format!(
            "                    {{ type = builtin label = mixer name = mix{ear}b control = {{ \"Gain 1\" = 1.0 \"Gain 2\" = 1.0 \"Gain 3\" = 1.0 \"Gain 4\" = 1.0 }} }}"
        ));
        nodes.push(format!(
            "                    {{ type = builtin label = mixer name = out{ear} control = {{ \"Gain 1\" = 1.0 \"Gain 2\" = 1.0 \"Gain 3\" = 1.0 }} }}"
        ));
        for (n, spk) in ["FL", "FR", "FC", "LFE"].iter().enumerate() {
            links.push(format!(
                "                    {{ output = \"sp{spk}:{suffix}\" input = \"mix{ear}a:In {}\" }}",
                n + 1
            ));
        }
        for (n, spk) in ["RL", "RR", "SL", "SR"].iter().enumerate() {
            links.push(format!(
                "                    {{ output = \"sp{spk}:{suffix}\" input = \"mix{ear}b:In {}\" }}",
                n + 1
            ));
        }
        links.push(format!(
            "                    {{ output = \"mix{ear}a:Out\" input = \"out{ear}:In 1\" }}"
        ));
        links.push(format!(
            "                    {{ output = \"mix{ear}b:Out\" input = \"out{ear}:In 2\" }}"
        ));
        links.push(format!(
            "                    {{ output = \"bass:Out\" input = \"out{ear}:In 3\" }}"
        ));
    }

    let inputs = vec![
        "cFL:In".to_string(),
        "cFR:In".to_string(),
        "hpFC:In".to_string(),
        "hpLFE:In".to_string(),
        "hpRL:In".to_string(),
        "hpRR:In".to_string(),
        "hpSL:In".to_string(),
        "hpSR:In".to_string(),
    ]
    .into_iter()
    .map(|p| format!("\"{p}\""))
    .collect::<Vec<_>>()
    .join(" ");

    format!(
        r#"# Generated by podctl — 7.1 virtual surround (HRTF + bass management)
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
            node.description = "AirPods 7.1 Virtual Surround"
            media.name       = "AirPods 7.1 Virtual Surround"
            filter.graph = {{
                nodes = [
{nodes}
                ]
                links = [
{links}
                ]
                inputs  = [ {inputs} ]
                outputs = [ "outL:Out" "outR:Out" ]
            }}
            capture.props = {{
                node.name      = "{SINK_NAME}"
                media.class    = "Audio/Sink"
                audio.channels = 8
                audio.position = [ FL FR FC LFE RL RR SL SR ]
            }}
            playback.props = {{
                node.name      = "{OUT_NAME}"
                node.passive   = true
                audio.channels = 2
                audio.position = [ FL FR ]
            }}
        }}
    }}
]
"#,
        nodes = nodes.join("\n"),
        links = links.join("\n"),
    )
}

fn stop_pid(pid: i32) {
    if pid > 1 {
        // SAFETY: plain kill(2) on a pid we spawned and recorded ourselves.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

fn load_state() -> Option<State> {
    let text = std::fs::read_to_string(state_path()).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_state(state: &State) -> std::io::Result<()> {
    let p = state_path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(p, serde_json::to_string(state).unwrap_or_default())
}

fn remove_state() {
    let _ = std::fs::remove_file(state_path());
}

/// Is the recorded process still alive?
fn alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes for the process.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Cheap liveness check (state file + pid), no subprocess.
#[must_use]
pub fn is_running() -> bool {
    alive(load_state().unwrap_or_default().pid) || sink_exists(SINK_NAME)
}

#[must_use]
pub fn status() -> Status {
    let state = load_state().unwrap_or_default();
    let running = alive(state.pid) || sink_exists(SINK_NAME);
    Status {
        running,
        sink: SINK_NAME.to_string(),
        sofa: find_sofa()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        previous_default: state.previous_default,
    }
}

/// Start the virtual surround sink and route the default output through it.
pub fn enable() -> Result<String, String> {
    if status().running {
        return Err("virtual surround is already running".into());
    }
    let sofa = find_sofa().ok_or_else(|| {
        "no HRTF dataset found (install libmysofa: /usr/share/libmysofa/default.sofa)".to_string()
    })?;
    let target = target_sink()?;
    let previous_default = default_sink().unwrap_or_default();
    let pid = spawn_chain(&sofa.display().to_string(), &target)?;
    if let Err(e) = save_state(&State {
        pid,
        previous_default,
    }) {
        // Losing the bookkeeping must not leave the chain running but the
        // default sink pointed nowhere; warn and carry on.
        eprintln!(
            "podctl: surround: state: {e} (the chain is up; 'off' may not restore the default)"
        );
    }
    route_into_sink();
    Ok(format!(
        "virtual surround on · HRTF {} · sink {SINK_NAME} · output {target}",
        sofa.display()
    ))
}

/// Re-point a running chain after the EQ sink was rebuilt under a new
/// generation. Without this the surround chain keeps feeding the sink that is
/// about to be retired and dies with it, which is what made switching the EQ
/// preset look like it broke virtual surround. Returns the new target when the
/// chain had to be restarted.
pub fn retarget() -> Result<Option<String>, String> {
    if !status().running {
        return Ok(None);
    }
    let Ok(target) = target_sink() else {
        return Ok(None);
    };
    let conf = std::fs::read_to_string(conf_path()).unwrap_or_default();
    if conf.contains(&format!("target.object  = \"{target}\"")) {
        return Ok(None);
    }
    let sofa = find_sofa().ok_or_else(|| "no HRTF dataset found".to_string())?;
    let state = load_state().unwrap_or_default();
    stop_pid(state.pid);
    let pid = spawn_chain(&sofa.display().to_string(), &target)?;
    let _ = save_state(&State {
        pid,
        previous_default: state.previous_default,
    });
    route_into_sink();
    Ok(Some(target))
}

/// Where the chain should play to: the EQ chain when it is running, so the
/// HRTF and the equaliser compose, otherwise the buds themselves.
fn target_sink() -> Result<String, String> {
    if let Some(chain) = crate::audio::chain_sink_name() {
        return Ok(chain);
    }
    airpods_sink()
        .ok_or_else(|| "no AirPods sink found — connect them first (podctl connect)".to_string())
}

/// Write the filter-chain config pinned to `target`, start it detached and wait
/// for the virtual sink to appear.
fn spawn_chain(sofa: &str, target: &str) -> Result<i32, String> {
    let dir = runtime_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // Pin the output so the passive stream does not loop back into the virtual
    // sink once it becomes the default.
    let conf = define(sofa).replace(
        "                audio.position = [ FL FR ]",
        &format!(
            "                audio.position = [ FL FR ]\n                target.object  = \"{target}\""
        ),
    );
    let conf_path = conf_path();
    std::fs::write(&conf_path, conf).map_err(|e| format!("{}: {e}", conf_path.display()))?;

    let log = std::fs::File::create(log_path()).map_err(|e| format!("log: {e}"))?;
    let mut cmd = Command::new("pipewire");
    cmd.arg("-c")
        .arg(&conf_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    // SAFETY: setsid has no memory safety implications; fork/exec only.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("starting the surround filter chain: {e}"))?;
    let pid = child.id() as i32;
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if sink_exists(SINK_NAME) {
            return Ok(pid);
        }
    }
    stop_pid(pid);
    let log = std::fs::read_to_string(log_path()).unwrap_or_default();
    Err(format!(
        "the surround sink did not appear; pipewire said: {}",
        log.trim()
    ))
}

/// Make the virtual sink the default and bring what is already playing along —
/// but never our own filter-chain streams: moving `podctl_surround_out` into
/// its own sink is a feedback loop, and moving `airpods_eq_output` breaks the
/// EQ chain.
fn route_into_sink() {
    // Unity gain: the buds' sink carries the volume, and a second level here
    // would attenuate the signal twice.
    let _ = Command::new("pactl")
        .args(["set-sink-volume", SINK_NAME, "100%"])
        .status();
    let _ = Command::new("pactl")
        .args(["set-sink-mute", SINK_NAME, "0"])
        .status();
    let _ = Command::new("pactl")
        .args(["set-default-sink", SINK_NAME])
        .status();
    let Ok(out) = Command::new("pactl").args(["list", "sink-inputs"]).output() else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Sink Input #") {
            current = Some(rest.to_string());
            continue;
        }
        let Some(name) = line.strip_prefix("node.name = ") else {
            continue;
        };
        let name = name.trim().trim_matches('"');
        if name.starts_with("airpods_eq_") || name.starts_with("podctl_") {
            continue;
        }
        if let Some(id) = &current {
            let _ = Command::new("pactl")
                .args(["move-sink-input", id, SINK_NAME])
                .status();
        }
    }
}

/// Stop the chain and hand the default sink back.
pub fn disable() -> Result<String, String> {
    let state = load_state().unwrap_or_default();
    stop_pid(state.pid);
    let _ = std::fs::remove_file(conf_path());
    if !state.previous_default.is_empty() && sink_exists(&state.previous_default) {
        let _ = Command::new("pactl")
            .args(["set-default-sink", &state.previous_default])
            .status();
    }
    remove_state();
    Ok("virtual surround off".to_string())
}
