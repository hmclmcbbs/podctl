use std::process::ExitCode;
use std::str::FromStr;

use podctl::{
    Capabilities, PressSide, Response, WatchRole, client, commands, exitcode,
    ipc::ErrorCode,
    ipc::Request,
    model::{ConvAwareness, DeviceState, MicSelection, Mode, PressAction, Profile, SpatialAudio},
};

mod completion;
mod debug;
mod doctor;
mod fmt;
mod help;
mod install;
mod meter;
mod standalone;
mod tray_cli;

const PROG: &str = "podctl";

/// How to print an answer: for a machine or for a person, and in the
/// machine case on one line or indented.
#[derive(Clone, Copy)]
struct Output {
    json: bool,
    pretty: bool,
}

fn main() -> ExitCode {
    install_default_sigpipe();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = Output {
        json: args.iter().any(|a| a == "--json"),
        pretty: args.iter().any(|a| a == "--pretty"),
    };
    let code = run(args).unwrap_or_else(|e| {
        if out.json {
            // An error is an envelope too, so one reader handles both.
            match &e.hint {
                Some(hint) => podctl::json::error_with_hint(&e.msg, hint).print(out.pretty),
                None => podctl::json::error(&e.msg).print(out.pretty),
            }
        } else {
            eprintln!("{PROG}: {e}");
            if let Some(hint) = &e.hint {
                eprintln!("hint: {hint}");
            }
        }
        e.exit_code()
    });
    ExitCode::from(code as u8)
}

#[derive(Debug)]
struct CliError {
    msg: String,
    /// Printed as `hint: …` on the next line. One form for all of them;
    /// there used to be three.
    hint: Option<String>,
    code: i32,
}

impl CliError {
    fn new(code: i32, msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            hint: None,
            code,
        }
    }

    fn usage(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            hint: None,
            code: exitcode::USAGE,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
    fn unavailable(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            hint: None,
            code: exitcode::UNAVAILABLE,
        }
    }
    fn oserr(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            hint: None,
            code: exitcode::OSERR,
        }
    }
    fn dataerr(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            hint: None,
            code: exitcode::DATAERR,
        }
    }
    fn exit_code(&self) -> i32 {
        self.code
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for CliError {}

fn run(mut args: Vec<String>) -> Result<i32, CliError> {
    let out = Output {
        json: pop_flag(&mut args, "--json"),
        pretty: pop_flag(&mut args, "--pretty"),
    };
    // The CLI says nothing about its own work unless asked, so a `-v`
    // turns the library's own lines on: which socket, which answer,
    // which pactl call.
    if pop_flag(&mut args, "--verbose") | pop_flag(&mut args, "-v") {
        podctl::logging::init("debug");
    }

    // Asked for before anything is dispatched: `debug --help` used to
    // print a whole diagnostic report, `meter --help` went looking for
    // a sink, and `completion --help` complained about an unknown shell.
    if let Some(verb) = args.first().map(String::as_str)
        && !matches!(verb, "help" | "-h" | "--help")
        && args[1..].iter().any(|a| a == "--help" || a == "-h")
    {
        return Ok(help::print_verb(verb));
    }

    let verb = match args.first().map(String::as_str) {
        None | Some("help") | Some("-h") | Some("--help") => {
            return Ok(help::print_top(args.get(1).map(String::as_str)));
        }
        Some("version") | Some("--version") | Some("-V") => {
            print_version(out);
            return Ok(exitcode::OK);
        }
        Some("completion") => {
            completion::emit(args.get(1).map(String::as_str))
                .map_err(|e| CliError::usage(e.to_string()))?;
            return Ok(exitcode::OK);
        }
        Some("debug") => {
            if args.get(1).map(String::as_str) == Some("emit-case-lid") {
                let open = match args.get(2).map(String::as_str) {
                    Some("open") => true,
                    Some("close") => false,
                    _ => {
                        return Err(CliError::usage(
                            "debug emit-case-lid: expected `open` or `close`",
                        ));
                    }
                };
                let req = Request::DebugEmitCaseLid { open };
                let resp = try_daemon("debug", &req)?.ok_or_else(|| {
                    CliError::unavailable(
                        "debug emit-case-lid needs the daemon (podctld not running)",
                    )
                })?;
                return handle_response("debug", resp, out);
            }
            let no_redact = args.iter().any(|a| a == "--no-redact");
            let report = debug::run(no_redact);
            if out.json {
                // The report is one text block by design — it is meant
                // to be pasted into an issue. `--json` wraps it so a
                // script can collect it alongside everything else.
                podctl::json::Envelope::ok(
                    "debug",
                    serde_json::json!({ "report": report, "redacted": !no_redact }),
                )
                .print(out.pretty);
            } else {
                print!("{report}");
            }
            return Ok(exitcode::OK);
        }
        Some("meter") => {
            return Ok(meter::run(&args[1..], out.json, out.pretty));
        }
        Some("ble") => {
            return ble_switch(args.get(1).map(String::as_str), out);
        }
        Some("icloud") => {
            return icloud_cmd(&args[1..], out);
        }
        Some("mic-source") => {
            return mic_source_cmd(args.get(1).map(String::as_str), out);
        }
        Some("mic-gain") => {
            return mic_gain_cmd(args.get(1).map(String::as_str), out);
        }
        Some("mic-noise") => {
            return mic_noise_cmd(args.get(1).map(String::as_str), out);
        }
        Some("limit") => {
            return limit_cmd(args.get(1).map(String::as_str), out);
        }
        Some("auto-volume") | Some("autovol") => {
            return auto_volume_cmd(&args[1..], out);
        }
        Some("eq") if args.get(1).map(String::as_str) == Some("curve") => {
            return eq_curve_cmd(&args[2..], out);
        }
        Some("eq") if args.get(1).map(String::as_str) == Some("edit") => {
            return eq_edit_cmd(args.get(2).map(String::as_str), out);
        }
        Some("eq") if args.get(1).map(String::as_str) == Some("autoeq") => {
            return eq_autoeq_cmd(out);
        }
        Some("surround") => {
            return surround_cmd(args.get(1).map(String::as_str), out);
        }
        Some("doctor") => {
            return Ok(doctor::run(out.json, out.pretty));
        }
        Some("config") => {
            return config_cmd(args.get(1).map(String::as_str), out);
        }
        Some("prompt") => {
            return prompt_cmd(out);
        }
        Some("history") => {
            return history_cmd(out);
        }
        Some("stats") => {
            return stats_cmd(out);
        }
        Some("install") => {
            return Ok(install::install(&args[1..]));
        }
        Some("tray") => {
            return Ok(tray_cli::run(&args[1..]));
        }
        Some("popup") => {
            let resp = try_daemon("popup", &Request::ShowPopup)?.ok_or_else(|| {
                CliError::unavailable("popup needs the daemon (podctld not running)")
            })?;
            return handle_response("popup", resp, out);
        }
        Some("reboot") => {
            return Ok(reboot());
        }
        Some("uninstall") => {
            return Ok(install::uninstall(&args[1..]));
        }
        Some(v) => v.to_string(),
    };

    if matches!(verb.as_str(), "watch" | "w") {
        return stream_events(out);
    }

    let request = match relative_arg(&verb, &args[1..]) {
        Some(step) => {
            check_args(&verb, &args[1..])?;
            step_request(step, &current_state(&verb)?)?
        }
        None => parse_verb(&verb, &args[1..])?,
    };
    if let Request::SetAutoAncLevel { .. } = request {
        adaptive_first(&verb)?;
    }
    // Twenty seconds of silence otherwise, with nothing to say whether
    // anything is happening.
    if let Request::Pair { address: None, .. } = &request {
        eprintln!("{PROG}: looking for AirPods in pairing mode (about 20s)…");
    }
    let response = match try_daemon(&verb, &request)? {
        Some(resp) => resp,
        None => standalone::dispatch(&request),
    };
    handle_response(&verb, response, out)
}

/// `podctl ble [on|off]` — the daemon reads the file itself, so this
/// works without it running.
fn ble_switch(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    let on = match arg {
        None => {
            print_ble(podctl::config::load().ble, out);
            return Ok(exitcode::OK);
        }
        Some(raw) => on_off("ble", raw)?,
    };
    podctl::config::set_ble(on)
        .map_err(|e| CliError::unavailable(format!("could not write the settings file: {e}")))?;
    print_ble(on, out);
    Ok(exitcode::OK)
}

fn print_ble(on: bool, out: Output) {
    if out.json {
        podctl::json::Envelope::ok("ble", serde_json::json!({ "enabled": on })).print(out.pretty);
    } else {
        println!("ble  {}", if on { "on" } else { "off" });
    }
}

fn reboot() -> i32 {
    use std::process::{Command, Stdio};

    let units = ["podctld", "podctl-tray", "podctl-popup"];
    let mut restarted = 0;
    let mut stopped = 0;
    let mut failed = false;
    for u in units {
        let unit = format!("{u}.service");
        let installed = Command::new("systemctl")
            .args(["--user", "cat", &unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !installed {
            continue;
        }
        let state = Command::new("systemctl")
            .args(["--user", "is-active", &unit])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !wants_restart(&state) {
            println!("{PROG}: {u} is not running, left alone (systemctl --user start {u})");
            stopped += 1;
            continue;
        }
        match Command::new("systemctl")
            .args(["--user", "restart", &unit])
            .status()
        {
            Ok(s) if s.success() => {
                println!("{PROG}: restarted {u}");
                restarted += 1;
            }
            _ => {
                eprintln!("{PROG}: reboot: failed to restart {u}");
                failed = true;
            }
        }
    }

    if restarted == 0 && stopped > 0 && !failed {
        eprintln!("{PROG}: reboot: none of podctl's services is running.");
        return exitcode::UNAVAILABLE;
    }
    if restarted == 0 && !failed {
        eprintln!("{PROG}: reboot: no podctl systemd user services found.");
        eprintln!(
            "hint: install them with 'podctl install' (optionally --with-tray --with-popup)."
        );
        return exitcode::UNAVAILABLE;
    }
    if failed {
        exitcode::SOFTWARE
    } else {
        exitcode::OK
    }
}

/// A unit someone stopped stays stopped: starting it could put a second
/// daemon next to one run some other way. A failed one is what `reboot`
/// is for.
fn wants_restart(state: &str) -> bool {
    matches!(
        state,
        "active" | "activating" | "reloading" | "deactivating" | "failed"
    )
}

fn pop_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let mut found = false;
    args.retain(|a| {
        if a == flag {
            found = true;
            false
        } else {
            true
        }
    });
    found
}

/// Catch a typo, too many arguments and an option the verb does not
/// take before the request goes anywhere. Every one of these used to
/// pass silently: `podctl rename Test AirPods` renamed to "Test".
fn check_args(verb: &str, rest: &[String]) -> Result<(), CliError> {
    let Some(cmd) = commands::find(verb) else {
        let mut err = CliError::usage(format!("unknown command '{verb}'"));
        err = match commands::suggest(verb) {
            Some(near) => err.with_hint(format!("did you mean '{near}'? see 'podctl help'")),
            None => err.with_hint("'podctl help' lists every command"),
        };
        return Err(err);
    };
    for arg in rest.iter().filter(|a| a.starts_with('-')) {
        let known = cmd.flags.contains(&arg.as_str())
            || commands::GLOBAL_FLAGS.contains(&arg.as_str())
            // A negative latency offset is a value, not an option.
            || arg[1..].chars().all(|c| c.is_ascii_digit());
        if !known {
            return Err(CliError::usage(format!("{verb}: unknown option '{arg}'"))
                .with_hint(format!("see 'podctl help {}'", cmd.name)));
        }
    }
    let positional = rest.iter().filter(|a| !a.starts_with('-')).count();
    if positional > cmd.max_args() {
        let what = match cmd.max_args() {
            0 => format!("{verb} takes no arguments, got {positional}"),
            1 => format!("{verb} takes one argument, got {positional}"),
            n => format!("{verb} takes {n} arguments, got {positional}"),
        };
        let mut err = CliError::usage(what);
        if cmd.name == "rename" {
            err = err.with_hint("quote names with spaces: podctl rename \"Test AirPods\"");
        }
        return Err(err);
    }
    Ok(())
}

/// A value that depends on where the AirPods are now, for hotkeys that
/// cannot know it: `mode next`, `volume +5`.
#[derive(Debug, PartialEq)]
enum Step {
    NextMode,
    Volume(i16),
}

fn relative_arg(verb: &str, rest: &[String]) -> Option<Step> {
    let raw = rest.first()?;
    match commands::find(verb)?.name {
        "mode" if raw == "next" => Some(Step::NextMode),
        "volume" if raw.starts_with(['+', '-']) => raw
            .parse::<i16>()
            .ok()
            .filter(|d| d.abs() <= 100)
            .map(Step::Volume),
        _ => None,
    }
}

/// Asked the same way as `status`, so it works with or without the
/// daemon and the fallback gains nothing new.
fn current_state(verb: &str) -> Result<DeviceState, CliError> {
    let resp = match try_daemon(verb, &Request::Status)? {
        Some(resp) => resp,
        None => standalone::dispatch(&Request::Status),
    };
    match resp {
        Response::State(s) => Ok(s),
        Response::Err(info) => Err(CliError::new(
            exit_code_for(info.code),
            with_verb(verb, &info.message),
        )),
        _ => Err(CliError::new(
            exitcode::SOFTWARE,
            with_verb(verb, "status gave no state"),
        )),
    }
}

fn step_request(step: Step, s: &DeviceState) -> Result<Request, CliError> {
    match step {
        Step::NextMode => {
            if !s.aap_linked {
                return Err(CliError::unavailable(
                    "mode: the AirPods are not connected.",
                ));
            }
            let mode = next_mode(&s.capabilities, s.settings.mode).ok_or_else(|| {
                CliError::new(
                    exitcode::ERR,
                    "mode: these AirPods have no modes to switch between.",
                )
            })?;
            Ok(Request::SetMode { mode })
        }
        Step::Volume(delta) => {
            let now = s.audio.volume_percent.ok_or_else(|| {
                CliError::unavailable("volume: no AirPods audio output to turn up or down.")
            })?;
            let percent = (i16::from(now) + delta).clamp(0, 100) as u8;
            Ok(Request::SetVolume { percent })
        }
    }
}

/// The cycle a press on the stem goes through by default: off is left
/// out, as it is there.
fn next_mode(caps: &Capabilities, now: Option<Mode>) -> Option<Mode> {
    let cycle: Vec<Mode> = [
        (caps.has_anc, Mode::NoiseCancellation),
        (caps.has_transparency, Mode::Transparency),
        (caps.has_adaptive, Mode::Adaptive),
    ]
    .into_iter()
    .filter_map(|(has, mode)| has.then_some(mode))
    .collect();
    match now.and_then(|m| cycle.iter().position(|c| *c == m)) {
        Some(i) => cycle.get((i + 1) % cycle.len()).copied(),
        None => cycle.first().copied(),
    }
}

fn parse_verb(verb: &str, rest: &[String]) -> Result<Request, CliError> {
    check_args(verb, rest)?;
    Ok(match verb {
        "status" | "s" => Request::Status,
        "battery" | "bat" | "b" => Request::Battery,
        "ping" => Request::Ping,

        "mode" | "m" => Request::SetMode {
            mode: parse_arg::<Mode>(rest, verb)?,
        },
        "conv" | "c" => Request::SetConv {
            conv: parse_arg::<ConvAwareness>(rest, verb)?,
        },
        "spatial" => Request::SetSpatial {
            mode: parse_arg::<SpatialAudio>(rest, verb)?,
        },

        "ear" | "ear-detection" => Request::SetEarDetection {
            on: parse_on_off(rest, verb)?,
        },
        "mic" => Request::SetMic {
            mic: parse_arg::<MicSelection>(rest, verb)?,
        },
        "loud-reduction" | "loud" => Request::SetLoudReduction {
            on: parse_on_off(rest, verb)?,
        },
        "press" => {
            let side = parse_press_side(rest.first().map(String::as_str))?;
            let action = parse_arg_at::<PressAction>(rest, 1, verb)?;
            Request::SetPressAction { side, action }
        }
        "tone-on-press" | "tone" => Request::SetToneOnPress {
            on: parse_on_off(rest, verb)?,
        },
        "rename" => Request::Rename {
            name: require_arg(rest, verb)?.to_string(),
        },

        "connect" => Request::Connect,
        "disconnect" | "dc" => Request::Disconnect,
        "pair" => Request::Pair {
            address: rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(|a| a.to_uppercase()),
            yes: rest.iter().any(|a| a == "--yes" || a == "-y"),
        },
        "unpair" | "forget" => Request::Unpair,
        "list" | "ls" => Request::List,
        "auto-connect" | "auto" => Request::SetAutoConnect {
            on: parse_on_off(rest, verb)?,
        },

        "volume" | "vol" | "v" => Request::SetVolume {
            percent: parse_percent(rest, verb)?,
        },
        "mute" => Request::SetMuted {
            muted: parse_on_off(rest, verb)?,
        },
        "profile" | "p" => Request::SetProfile {
            profile: parse_arg::<Profile>(rest, verb)?,
        },
        "codec" => Request::SetCodec {
            codec: require_arg(rest, verb)?.to_string(),
        },
        "default" | "default-sink" => Request::MakeDefaultSink,
        "latency" => {
            let arg = require_arg(rest, verb)?;
            let ms: i32 = arg.parse().map_err(|_| bad_value(verb, 0, arg))?;
            Request::SetLatencyOffset { ms }
        }

        "one-bud-anc" | "obanc" => Request::SetOneBudAnc {
            on: parse_on_off(rest, verb)?,
        },
        "chime" | "chime-volume" => Request::SetChimeVolume {
            level: parse_percent(rest, verb)?,
        },
        "auto-anc" | "anc-strength" => Request::SetAutoAncLevel {
            level: parse_auto_anc(rest, verb)?,
        },
        "volume-swipe" | "swipe" => Request::SetVolumeSwipe {
            on: parse_on_off(rest, verb)?,
        },
        "adaptive-volume" | "vol-adaptive" => Request::SetAdaptiveVolume {
            on: parse_on_off(rest, verb)?,
        },

        "crossfeed" | "xf" => {
            let cfg = podctl::config::load();
            let (mut on, mut strength) = (cfg.crossfeed, cfg.crossfeed_strength);
            match rest.first().map(String::as_str) {
                Some("on") => on = true,
                Some("off") => on = false,
                Some(raw) => match raw.parse::<u8>() {
                    Ok(n) => {
                        on = true;
                        strength = n.min(80);
                    }
                    Err(_) => return Err(bad_value(verb, 0, raw)),
                },
                None => {}
            }
            Request::SetEffects {
                crossfeed: on,
                crossfeed_strength: strength,
                balance: cfg.balance,
                mono: cfg.mono,
            }
        }
        "balance" | "bal" => {
            let raw = require_arg(rest, verb)?;
            let n: i8 = raw
                .parse()
                .ok()
                .filter(|n| (-100..=100).contains(n))
                .ok_or_else(|| bad_value(verb, 0, raw))?;
            let cfg = podctl::config::load();
            Request::SetEffects {
                crossfeed: cfg.crossfeed,
                crossfeed_strength: cfg.crossfeed_strength,
                balance: n,
                mono: cfg.mono,
            }
        }
        "mono" => {
            let on = parse_on_off(rest, verb)?;
            let cfg = podctl::config::load();
            Request::SetEffects {
                crossfeed: cfg.crossfeed,
                crossfeed_strength: cfg.crossfeed_strength,
                balance: cfg.balance,
                mono: on,
            }
        }

        "eq" => {
            let pos: Vec<&str> = rest
                .iter()
                .filter(|a| !a.starts_with('-'))
                .map(String::as_str)
                .collect();
            match pos.first().copied().unwrap_or("") {
                "" => Request::EqGet,
                "list" | "ls" => Request::EqList,
                "import" => {
                    let path = pos
                        .get(1)
                        .ok_or_else(|| CliError::usage("eq import <file>"))?
                        .to_string();
                    let name = std::path::Path::new(&path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned());
                    Request::EqImport {
                        path,
                        name,
                        apply: rest.iter().any(|a| a == "--apply"),
                    }
                }
                other => Request::EqSet {
                    preset: other.to_string(),
                },
            }
        }

        "watch" | "w" => Request::Watch {
            role: WatchRole::Observer,
        },

        // check_args has already rejected anything not in the table.
        other => return Err(CliError::usage(format!("unknown command '{other}'"))),
    })
}

/// One shape for every value error: `podctl: <verb>: <problem>`, the
/// accepted values named, and the help page as the hint. There used to
/// be three hint styles and two quoting styles.
fn bad_value(verb: &str, index: usize, raw: &str) -> CliError {
    let cmd = commands::find(verb);
    let name = cmd.map(|c| c.name).unwrap_or(verb);
    let expected = expected_label(verb, index)
        .map(|e| format!(" (expected {e})"))
        .unwrap_or_default();
    CliError::usage(format!("{name}: unknown value '{raw}'{expected}"))
        .with_hint(format!("see 'podctl help {name}'"))
}

fn missing_value(verb: &str, index: usize) -> CliError {
    let cmd = commands::find(verb);
    let name = cmd.map(|c| c.name).unwrap_or(verb);
    let what = expected_label(verb, index).unwrap_or_else(|| "a value".into());
    CliError::usage(format!("{name}: needs an argument ({what})"))
        .with_hint(format!("see 'podctl help {name}'"))
}

/// The accepted values of an argument, or its label when it is free
/// text (`0..100`, `ms`).
fn expected_label(verb: &str, index: usize) -> Option<String> {
    let cmd = commands::find(verb)?;
    let values = cmd.values_at(index);
    if !values.is_empty() {
        return Some(values.join(", "));
    }
    cmd.args.get(index).map(|a| a.label.to_string())
}

fn parse_arg<T: FromStr<Err = String>>(rest: &[String], verb: &str) -> Result<T, CliError> {
    parse_arg_at(rest, 0, verb)
}

fn parse_arg_at<T: FromStr<Err = String>>(
    rest: &[String],
    idx: usize,
    verb: &str,
) -> Result<T, CliError> {
    let raw = rest
        .get(idx)
        .map(String::as_str)
        .ok_or_else(|| missing_value(verb, idx))?;
    T::from_str(raw).map_err(|_| bad_value(verb, idx, raw))
}

fn parse_on_off(rest: &[String], verb: &str) -> Result<bool, CliError> {
    let raw = require_arg(rest, verb)?;
    on_off(verb, raw)
}

fn on_off(verb: &str, raw: &str) -> Result<bool, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Ok(true),
        "off" | "0" | "false" | "no" => Ok(false),
        _ => Err(bad_value(verb, 0, raw)),
    }
}

fn parse_press_side(raw: Option<&str>) -> Result<PressSide, CliError> {
    let Some(raw) = raw else {
        return Err(missing_value("press", 0));
    };
    match raw.to_ascii_lowercase().as_str() {
        "left" | "l" => Ok(PressSide::Left),
        "right" | "r" => Ok(PressSide::Right),
        other => Err(bad_value("press", 0, other)),
    }
}

/// A stop by name, or a number as before, rounded to the stop the buds
/// would round it to so the state says what they hold.
fn parse_auto_anc(rest: &[String], verb: &str) -> Result<u8, CliError> {
    use podctl::aap::wire::{AUTO_ANC_STOPS, auto_anc_stop};
    let raw = require_arg(rest, verb)?;
    if let Some((_, level)) = AUTO_ANC_STOPS.iter().find(|(name, _)| *name == raw) {
        return Ok(*level);
    }
    match raw.parse::<u8>() {
        Ok(v) if v <= 100 => Ok(auto_anc_stop(v)),
        _ => Err(bad_value(verb, 0, raw)),
    }
}

/// The slider only does anything in Adaptive, so setting it switches
/// there first, as iOS shows it only under Adaptive.
fn adaptive_first(verb: &str) -> Result<(), CliError> {
    let s = current_state(verb)?;
    if !s.aap_linked || !s.capabilities.has_adaptive || s.settings.mode == Some(Mode::Adaptive) {
        return Ok(());
    }
    match try_daemon(
        verb,
        &Request::SetMode {
            mode: Mode::Adaptive,
        },
    )? {
        Some(Response::Err(info)) => Err(CliError::new(
            exit_code_for(info.code),
            with_verb(verb, &info.message),
        )),
        Some(_) => {
            eprintln!("{PROG}: {}", with_verb(verb, "switched to adaptive"));
            Ok(())
        }
        // The setting needs the daemon too and will say so.
        None => Ok(()),
    }
}

/// A number in `0..=100`, the only numeric range the CLI takes.
fn parse_percent(rest: &[String], verb: &str) -> Result<u8, CliError> {
    let raw = require_arg(rest, verb)?;
    match raw.parse::<u8>() {
        Ok(v) if v <= 100 => Ok(v),
        _ => Err(bad_value(verb, 0, raw)),
    }
}

fn require_arg<'a>(rest: &'a [String], verb: &str) -> Result<&'a str, CliError> {
    rest.first()
        .map(String::as_str)
        .ok_or_else(|| missing_value(verb, 0))
}

fn try_daemon(verb: &str, req: &Request) -> Result<Option<Response>, CliError> {
    let Some(mut client) = client::Client::connect() else {
        return Ok(None);
    };
    match client.request(req, client::timeout_for(req)) {
        Ok(Response::Err(info)) if info.code == ErrorCode::Usage => {
            // The daemon could not read what we sent: almost always a
            // daemon of another version, not a bug in the request.
            let mut err = CliError::new(exit_code_for(info.code), with_verb(verb, &info.message));
            if let Some(note) = client::version_mismatch() {
                err = err.with_hint(note);
            }
            Err(err)
        }
        Ok(resp) => Ok(Some(resp)),
        Err(e @ (client::Error::Timeout(_) | client::Error::Closed)) => {
            Err(CliError::unavailable(with_verb(verb, &e.to_string())))
        }
        Err(client::Error::Malformed(detail)) => {
            let mut err =
                CliError::dataerr(with_verb(verb, &format!("malformed answer: {detail}")));
            if let Some(note) = client::version_mismatch() {
                err = err.with_hint(note);
            }
            Err(err)
        }
        Err(client::Error::Io(e)) => Err(CliError::oserr(with_verb(
            verb,
            &format!("talking to the daemon: {e}"),
        ))),
    }
}

fn handle_response(verb: &str, resp: Response, out: Output) -> Result<i32, CliError> {
    if out.json {
        print_json(verb, &resp, out.pretty);
        // The same code as without --json: a script should not have to
        // ask for text to tell a usage error from a busy daemon.
        return Ok(match &resp {
            Response::Err(info) => exit_code_for(info.code),
            _ => exitcode::OK,
        });
    }
    match resp {
        Response::State(s) => {
            fmt::print_state(verb, &s);
            Ok(exitcode::OK)
        }
        Response::List(items) => {
            fmt::print_list(&items);
            Ok(exitcode::OK)
        }
        Response::Event(_) => {
            eprintln!("{PROG}: unexpected event payload on single-shot call");
            Ok(exitcode::SOFTWARE)
        }
        Response::Pong => {
            println!("pong");
            Ok(exitcode::OK)
        }
        Response::Hello(hello) => {
            println!("podctld {} (protocol {})", hello.version, hello.proto);
            Ok(exitcode::OK)
        }
        Response::Done => {
            println!("ok");
            Ok(exitcode::OK)
        }
        Response::Pending(reason) => {
            // Not "ok": the thing has not happened yet.
            println!("pending: {reason}");
            Ok(exitcode::OK)
        }
        Response::Eq(info) => {
            fmt::print_eq(&info);
            Ok(exitcode::OK)
        }
        Response::EqPresets(ids) => {
            for id in ids {
                println!("{id}");
            }
            Ok(exitcode::OK)
        }
        Response::Err(info) => {
            eprintln!("{PROG}: {}", with_verb(verb, &info.message));
            Ok(exit_code_for(info.code))
        }
    }
}

/// A daemon error in the shape of every other error, `<verb>: <problem>`,
/// under the command's own name when it was typed as an alias.
fn with_verb(verb: &str, message: &str) -> String {
    let name = commands::find(verb).map(|c| c.name).unwrap_or(verb);
    format!("{name}: {message}")
}

/// What the shell sees. Every daemon error used to be 69, so a script
/// could not tell "try again later" from "this model will never do it".
fn exit_code_for(code: ErrorCode) -> i32 {
    match code {
        ErrorCode::Unavailable => exitcode::UNAVAILABLE,
        // Not a service problem and not worth retrying: plain failure.
        ErrorCode::Unsupported | ErrorCode::NotImplemented => exitcode::ERR,
        ErrorCode::Backend => exitcode::OSERR,
        ErrorCode::Internal => exitcode::SOFTWARE,
        ErrorCode::Usage => exitcode::USAGE,
    }
}

/// `--json` for one answer: the same envelope for every command, on one
/// line unless `--pretty` is asked for. There used to be three shapes
/// and a mix of pretty and compact.
fn print_json(verb: &str, resp: &Response, pretty: bool) {
    use podctl::json::Envelope;
    match resp {
        Response::State(state) => {
            if commands::find(verb).map(|c| c.name) == Some("battery") {
                Envelope::ok("battery", &state.battery).print(pretty);
            } else {
                Envelope::ok("state", state).print(pretty);
            }
        }
        Response::List(items) => Envelope::ok("list", items).print(pretty),
        Response::Event(e) => Envelope::ok("event", e).print(pretty),
        Response::Pong => Envelope::ok("pong", serde_json::json!({})).print(pretty),
        Response::Hello(hello) => Envelope::ok("hello", hello).print(pretty),
        Response::Done => Envelope::ok("done", serde_json::json!({})).print(pretty),
        Response::Pending(reason) => {
            Envelope::ok("pending", serde_json::json!({ "reason": reason })).print(pretty)
        }
        Response::Err(info) => podctl::json::daemon_error(info.code, &info.message).print(pretty),
        Response::Eq(info) => Envelope::ok("eq", info).print(pretty),
        Response::EqPresets(ids) => Envelope::ok("eq_presets", ids).print(pretty),
    }
}

fn print_version(out: Output) {
    // The daemon's own version, not ours: running a new CLI against an
    // old daemon is the first thing to check when a setter fails.
    let daemon = client::hello();
    let (state, version) = match &daemon {
        None => ("not-running", None),
        Some(None) => ("running", None),
        Some(Some(h)) => ("running", Some(h)),
    };
    if out.json {
        podctl::json::Envelope::ok(
            "version",
            serde_json::json!({
                "name":           env!("CARGO_PKG_NAME"),
                "version":        env!("CARGO_PKG_VERSION"),
                "license":        "MIT OR Apache-2.0",
                "daemon":         state,
                "daemon_version": version.map(|h| h.version.clone()),
                "daemon_proto":   version.map(|h| h.proto),
                "proto":          podctl::ipc::PROTO,
            }),
        )
        .print(out.pretty);
        return;
    }
    println!(
        "podctl {} (protocol {})",
        env!("CARGO_PKG_VERSION"),
        podctl::ipc::PROTO
    );
    println!("  license  MIT OR Apache-2.0");
    match version {
        Some(h) => println!("  daemon   {} (protocol {})", h.version, h.proto),
        None if daemon.is_some() => {
            println!("  daemon   running, version unknown (older than the handshake)")
        }
        None => println!("  daemon   not running (standalone mode)"),
    }
    if let Some(note) = client::version_mismatch() {
        eprintln!("{PROG}: {note}");
    }
}

fn stream_events(out: Output) -> Result<i32, CliError> {
    let path = podctl::socket_path();
    let mut client = client::Client::connect().ok_or_else(|| {
        CliError::unavailable(format!(
            "watch needs the daemon (no socket at {}). install it with 'podctl install'.",
            path.display()
        ))
    })?;
    // The subscription is a normal request; everything after it is the
    // stream, which this reads line by line without a deadline.
    let req = Request::Watch {
        role: WatchRole::Observer,
    };
    match client.request(&req, client::timeout_for(&req)) {
        Ok(Response::Err(info)) => {
            return Err(CliError::new(
                exit_code_for(info.code),
                with_verb("watch", &info.message),
            ));
        }
        Ok(_) => {}
        Err(e) => return Err(CliError::unavailable(e.to_string())),
    }
    if !out.json {
        eprintln!("{PROG}: watching for events (Ctrl-C to stop)…");
    }
    loop {
        // No deadline: a stream may be quiet for hours.
        let resp = match client.next_line(None) {
            Ok(resp) => resp,
            // The daemon went away, which ends the stream rather than
            // being an error of its own.
            Err(client::Error::Closed) => return Ok(exitcode::OK),
            Err(client::Error::Malformed(detail)) => {
                eprintln!("{PROG}: malformed event: {detail}");
                continue;
            }
            Err(e) => return Err(CliError::oserr(e.to_string())),
        };
        if out.json {
            print_json("watch", &resp, out.pretty);
            continue;
        }
        match resp {
            Response::Event(e) => fmt::print_event(&e),
            Response::Err(info) => {
                eprintln!("{PROG}: {}", with_verb("watch", &info.message));
                return Ok(exit_code_for(info.code));
            }
            _ => {}
        }
    }
}

// Restore default SIGPIPE so `podctl watch | head` exits cleanly.
fn install_default_sigpipe() {
    unsafe {
        let _ = libc_signal(SIGPIPE, SIG_DFL);
    }
}

const SIGPIPE: i32 = 13;
const SIG_DFL: usize = 0;
unsafe extern "C" {
    #[link_name = "signal"]
    fn libc_signal(sig: i32, handler: usize) -> usize;
}

/// `podctl auto-volume [off|adaptive|personalized|reset|range min max]`.
fn auto_volume_cmd(args: &[String], out: Output) -> Result<i32, CliError> {
    use podctl::auto_volume::{self, Mode};
    use podctl::json::Envelope;

    let pos: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    let cfg = podctl::config::load();
    match pos.first().copied() {
        None | Some("status") => {
            let model = auto_volume::load();
            let (ambient, delta) = match try_daemon("auto-volume", &Request::Status)? {
                Some(Response::State(s)) => (s.auto_volume_ambient, s.auto_volume_delta),
                _ => (None, None),
            };
            let fit = model.fit();
            if out.json {
                Envelope::ok(
                    "auto_volume",
                    serde_json::json!({
                        "mode": cfg.auto_volume.as_str(),
                        "min": cfg.auto_volume_min,
                        "max": cfg.auto_volume_max,
                        "samples": model.samples.len(),
                        "slope": fit.map(|f| f.0),
                        "intercept": fit.map(|f| f.1),
                        "ambient_db": ambient,
                        "delta_db": delta,
                    }),
                )
                .print(out.pretty);
                return Ok(exitcode::OK);
            }
            println!("auto volume: {}", cfg.auto_volume.as_str());
            println!(
                "  range:     {}% .. {}%",
                cfg.auto_volume_min, cfg.auto_volume_max
            );
            match fit {
                Some((slope, intercept)) => println!(
                    "  model:     {slope:.2} %/dB, {intercept:+.1} ({} samples)",
                    model.samples.len()
                ),
                None => println!(
                    "  model:     adaptive curve ({} samples, {} needed to learn)",
                    model.samples.len(),
                    auto_volume::Model::MIN_FIT
                ),
            }
            if let Some(a) = ambient {
                match delta {
                    Some(d) => println!("  room:      {a} dBFS ({d:+} above its quiet floor)"),
                    None => println!("  room:      {a} dBFS (learning the floor)"),
                }
            }
            Ok(exitcode::OK)
        }
        Some(word @ ("off" | "adaptive" | "personalized")) => {
            let mode: Mode = word
                .parse()
                .map_err(|()| CliError::usage(format!("auto-volume: unknown mode '{word}'")))?;
            podctl::config::set_auto_volume(mode)
                .map_err(|e| CliError::new(exitcode::OSERR, format!("auto-volume: {e}")))?;
            if out.json {
                Envelope::ok("auto_volume", serde_json::json!({ "mode": mode.as_str() }))
                    .print(out.pretty);
            } else {
                println!("auto volume: {}", mode.as_str());
            }
            Ok(exitcode::OK)
        }
        Some("reset") => {
            auto_volume::save(&auto_volume::Model::default())
                .map_err(|e| CliError::new(exitcode::OSERR, format!("auto-volume: {e}")))?;
            if out.json {
                Envelope::ok("auto_volume", serde_json::json!({ "reset": true })).print(out.pretty);
            } else {
                println!("auto volume: learned model cleared");
            }
            Ok(exitcode::OK)
        }
        Some("range") => {
            let parse = |i: usize| -> Result<u8, CliError> {
                pos.get(i)
                    .and_then(|v| v.parse::<u8>().ok())
                    .filter(|v| *v <= 100)
                    .ok_or_else(|| CliError::usage("auto-volume: range needs two numbers, 0..100"))
            };
            let (min, max) = (parse(1)?, parse(2)?);
            if min > max {
                return Err(CliError::usage(
                    "auto-volume: the minimum must be below the maximum",
                ));
            }
            podctl::config::set_auto_volume_bounds(min, max)
                .map_err(|e| CliError::new(exitcode::OSERR, format!("auto-volume: {e}")))?;
            if out.json {
                Envelope::ok("auto_volume", serde_json::json!({ "min": min, "max": max }))
                    .print(out.pretty);
            } else {
                println!("auto volume range: {min}% .. {max}%");
            }
            Ok(exitcode::OK)
        }
        Some(other) => Err(CliError::usage(format!(
            "auto-volume: expected off, adaptive, personalized, status, reset or range, got '{other}'"
        ))),
    }
}

/// `podctl limit [0..100|off]` — hearing-protection volume cap.
fn limit_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let percent = match arg {
        None => {
            let v = podctl::config::load().volume_limit;
            if out.json {
                Envelope::ok("limit", serde_json::json!({ "limit": v })).print(out.pretty);
            } else if v == 0 {
                println!("volume limit: off");
            } else {
                println!("volume limit: {v}%");
            }
            return Ok(exitcode::OK);
        }
        Some("off") | Some("0") => 0,
        Some(raw) => raw
            .parse::<u8>()
            .ok()
            .filter(|n| *n <= 100)
            .ok_or_else(|| {
                CliError::usage(format!("limit: expected 0..100 or off, got '{raw}'"))
            })?,
    };
    podctl::config::set_volume_limit(percent)
        .map_err(|e| CliError::new(exitcode::OSERR, format!("limit: {e}")))?;
    if out.json {
        Envelope::ok("limit", serde_json::json!({ "limit": percent })).print(out.pretty);
    } else if percent == 0 {
        println!("volume limit: off");
    } else {
        println!("volume limit: {percent}%");
    }
    Ok(exitcode::OK)
}

/// `podctl mic-gain [0..200]` — software gain on the decoded mic audio.
fn mic_gain_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let Some(arg) = arg else {
        let gain = podctl::config::load().mic_gain;
        if out.json {
            Envelope::ok("mic_gain", serde_json::json!({ "gain": gain })).print(out.pretty);
        } else {
            println!("microphone gain: {gain}%");
        }
        return Ok(exitcode::OK);
    };
    let gain: u8 = arg
        .parse()
        .ok()
        .filter(|n| *n <= 200)
        .ok_or_else(|| CliError::usage(format!("mic-gain: expected 0..200, got '{arg}'")))?;
    podctl::config::set_mic_gain(gain)
        .map_err(|e| CliError::new(exitcode::OSERR, format!("mic-gain: {e}")))?;
    if out.json {
        Envelope::ok("mic_gain", serde_json::json!({ "gain": gain })).print(out.pretty);
    } else {
        println!("microphone gain: {gain}%");
    }
    Ok(exitcode::OK)
}

/// `podctl mic-noise [on|off]` — RNNoise denoising of the mic source.
fn mic_noise_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let on = match arg {
        Some("on") | Some("true") | Some("1") => true,
        Some("off") | Some("false") | Some("0") => false,
        None => {
            let on = podctl::config::load().mic_denoise;
            if out.json {
                Envelope::ok("mic_noise", serde_json::json!({ "on": on })).print(out.pretty);
            } else {
                println!("microphone denoise: {}", if on { "on" } else { "off" });
            }
            return Ok(exitcode::OK);
        }
        Some(other) => {
            return Err(CliError::usage(format!(
                "mic-noise: expected on or off, got '{other}'"
            )));
        }
    };
    podctl::config::set_mic_denoise(on)
        .map_err(|e| CliError::new(exitcode::OSERR, format!("mic-noise: {e}")))?;
    if out.json {
        Envelope::ok("mic_noise", serde_json::json!({ "on": on })).print(out.pretty);
    } else {
        println!("microphone denoise: {}", if on { "on" } else { "off" });
    }
    Ok(exitcode::OK)
}

/// `podctl mic-source on|off` — the AAC-ELD "AirPods Microphone" source.
fn mic_source_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let on = match arg {
        Some("on") | Some("true") | Some("1") => true,
        Some("off") | Some("false") | Some("0") => false,
        None => {
            let on = podctl::config::load().mic_source;
            if out.json {
                Envelope::ok("mic_source", serde_json::json!({ "on": on })).print(out.pretty);
            } else {
                println!("microphone source: {}", if on { "on" } else { "off" });
            }
            return Ok(exitcode::OK);
        }
        Some(other) => {
            return Err(CliError::usage(format!(
                "mic-source: expected on or off, got '{other}'"
            )));
        }
    };
    podctl::config::set_mic_source(on)
        .map_err(|e| CliError::new(exitcode::OSERR, format!("mic-source: {e}")))?;
    if out.json {
        Envelope::ok("mic_source", serde_json::json!({ "on": on })).print(out.pretty);
    } else {
        println!("microphone source: {}", if on { "on" } else { "off" });
    }
    Ok(exitcode::OK)
}

/// `podctl icloud` — Apple pairing keys and auto-connect.
///
/// The magic IRK/enc from an iCloud pairing record are exactly the
/// proximity keys the buds hand out over AAP, so importing them lets a
/// fresh install resolve the buds' rotating BLE address and reconnect on
/// a case-open advertisement.
fn icloud_cmd(args: &[String], out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let pos: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    match pos.first().copied().unwrap_or("status") {
        "status" => {
            let cfg = podctl::config::load();
            let devices = podctl::bluez::paired_airpods().unwrap_or_default();
            if out.json {
                let rows: Vec<serde_json::Value> = devices
                    .iter()
                    .map(|d| {
                        serde_json::json!({
                            "address": d.address,
                            "name": d.name,
                            "keys": podctl::keys::load(&d.address).is_some(),
                        })
                    })
                    .collect();
                Envelope::ok(
                    "icloud",
                    serde_json::json!({ "devices": rows, "autoconnect": cfg.autoconnect }),
                )
                .print(out.pretty);
                return Ok(exitcode::OK);
            }
            if devices.is_empty() {
                println!("no paired AirPods");
            }
            for d in &devices {
                match podctl::keys::load(&d.address) {
                    Some(k) => println!(
                        "{}  {}  keys stored (irk {}… / enc {}…)",
                        d.address,
                        d.name,
                        hex4(&k.irk),
                        hex4(&k.enc)
                    ),
                    None => println!(
                        "{}  {}  no keys — run 'podctl icloud import'",
                        d.address, d.name
                    ),
                }
            }
            println!(
                "auto-connect on case open: {}",
                if cfg.autoconnect { "on" } else { "off" }
            );
            Ok(exitcode::OK)
        }
        "on" | "off" => {
            let on = pos.first() == Some(&"on");
            podctl::config::set_autoconnect(on)
                .map_err(|e| CliError::new(exitcode::OSERR, format!("icloud: {e}")))?;
            if out.json {
                Envelope::ok("icloud", serde_json::json!({ "autoconnect": on })).print(out.pretty);
            } else {
                println!("iCloud auto-connect: {}", if on { "on" } else { "off" });
            }
            Ok(exitcode::OK)
        }
        "import" => {
            let path = pos
                .get(1)
                .map(|s| s.to_string())
                .unwrap_or_else(default_trayapp_conf);
            let bytes = std::fs::read(&path).map_err(|e| {
                CliError::new(exitcode::OSERR, format!("icloud import: {path}: {e}"))
            })?;
            let (irk, enc) = parse_magic_keys(&bytes).map_err(|e| {
                CliError::new(exitcode::USAGE, format!("icloud import: {path}: {e}"))
            })?;
            let devices = podctl::bluez::paired_airpods().unwrap_or_default();
            let Some(d) = devices.first() else {
                return Err(CliError::unavailable(
                    "icloud import: no paired AirPods found",
                ));
            };
            podctl::keys::save(&d.address, &podctl::keys::Keys { irk, enc })
                .map_err(|e| CliError::new(exitcode::OSERR, format!("icloud import: {e}")))?;
            if out.json {
                Envelope::ok("icloud", serde_json::json!({ "imported": d.address }))
                    .print(out.pretty);
            } else {
                println!("imported iCloud keys for {} ({})", d.address, d.name);
            }
            Ok(exitcode::OK)
        }
        other => Err(CliError::usage(format!("unknown icloud action '{other}'"))),
    }
}

fn default_trayapp_conf() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/.config/AirPodsTrayApp/AirPodsTrayApp.conf")
}

fn hex4(bytes: &[u8; 16]) -> String {
    bytes.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// The magic IRK + enc key from an AirPodsTrayApp config (`@ByteArray(...)`).
fn parse_magic_keys(data: &[u8]) -> Result<([u8; 16], [u8; 16]), String> {
    let text = String::from_utf8_lossy(data);
    let enc = find_bytearray(&text, "magicAccEncKey").ok_or("magicAccEncKey not found")?;
    let irk = find_bytearray(&text, "magicAccIRK").ok_or("magicAccIRK not found")?;
    Ok((to_key(&irk)?, to_key(&enc)?))
}

fn find_bytearray(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    let line = text.lines().find(|l| l.trim_start().starts_with(&prefix))?;
    let start = line.find("@ByteArray(")? + "@ByteArray(".len();
    let end = line[start..].find(')')? + start;
    Some(line[start..end].to_string())
}

/// Qt's byte-array escapes → little-endian key bytes, reversed to the
/// canonical big-endian form podctl stores.
fn to_key(escaped: &str) -> Result<[u8; 16], String> {
    let raw = qt_unescape(escaped);
    if raw.len() != 16 {
        return Err(format!("expected 16 bytes, got {}", raw.len()));
    }
    let mut k = [0u8; 16];
    for (i, b) in raw.iter().rev().enumerate() {
        k[i] = *b;
    }
    Ok(k)
}

fn qt_unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        match b[i + 1] {
            b't' => {
                out.push(0x09);
                i += 2;
            }
            b'n' => {
                out.push(0x0a);
                i += 2;
            }
            b'r' => {
                out.push(0x0d);
                i += 2;
            }
            b'\\' => {
                out.push(b'\\');
                i += 2;
            }
            b'"' => {
                out.push(b'"');
                i += 2;
            }
            b'\'' => {
                out.push(b'\'');
                i += 2;
            }
            b'x' => {
                let mut j = i + 2;
                let mut v: u32 = 0;
                let mut n = 0;
                while j < b.len() && n < 2 {
                    match (b[j] as char).to_digit(16) {
                        Some(d) => {
                            v = v * 16 + d;
                            j += 1;
                            n += 1;
                        }
                        None => break,
                    }
                }
                if n == 0 {
                    out.push(b'x');
                } else {
                    out.push(v as u8);
                }
                i = j;
            }
            b'0'..=b'7' => {
                let mut j = i + 1;
                let mut v: u32 = 0;
                let mut n = 0;
                while j < b.len() && n < 3 && (b'0'..=b'7').contains(&b[j]) {
                    v = v * 8 + (b[j] - b'0') as u32;
                    j += 1;
                    n += 1;
                }
                out.push(v as u8);
                i = j;
            }
            c => {
                out.push(c);
                i += 2;
            }
        }
    }
    out
}

/// `podctl history` — the recorded battery samples.
fn history_cmd(out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let samples = podctl::history::read();
    if out.json {
        let rows: Vec<serde_json::Value> = samples
            .iter()
            .map(|(t, l, r, c)| serde_json::json!({ "time": t, "left": l, "right": r, "case": c }))
            .collect();
        Envelope::ok("history", rows).print(out.pretty);
        return Ok(exitcode::OK);
    }
    if samples.is_empty() {
        println!("no battery history yet (the daemon records a sample per change)");
        return Ok(exitcode::OK);
    }
    let hhmm = |t: i64| {
        let s = t.rem_euclid(86400);
        format!("{:02}:{:02}", s / 3600, (s % 3600) / 60)
    };
    let cell = |v: Option<u8>| v.map(|v| format!("{v}%")).unwrap_or_else(|| "—".into());
    for (t, l, r, c) in samples.iter().rev().take(24).rev() {
        println!(
            "{}  L {:>4}  R {:>4}  C {:>4}",
            hhmm(*t),
            cell(*l),
            cell(*r),
            cell(*c)
        );
    }
    let lows: Vec<u8> = samples
        .iter()
        .flat_map(|(_, l, r, _)| [*l, *r])
        .flatten()
        .collect();
    if let (Some(min), Some(max)) = (lows.iter().min(), lows.iter().max()) {
        println!("min {min}% · max {max}% · {} samples", samples.len());
    }
    Ok(exitcode::OK)
}

/// `podctl stats` — connection statistics.
fn stats_cmd(out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let st = podctl::stats::load();
    let hours = st.total_secs / 3600;
    let mins = (st.total_secs % 3600) / 60;
    if out.json {
        Envelope::ok(
            "stats",
            serde_json::json!({
                "sessions": st.sessions,
                "total_secs": st.total_secs,
                "last_connected_at": st.last_connected_at,
                "connected_now": st.connected_since.is_some(),
            }),
        )
        .print(out.pretty);
        return Ok(exitcode::OK);
    }
    println!("sessions:      {}", st.sessions);
    println!("total time:    {hours}h {mins}m");
    if let Some(t) = st.last_connected_at {
        println!("last connect:  {t} (epoch)");
    }
    println!(
        "connected now: {}",
        if st.connected_since.is_some() {
            "yes"
        } else {
            "no"
        }
    );
    Ok(exitcode::OK)
}

/// `podctl config [check|show]`.
fn config_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    match arg.unwrap_or("show") {
        "check" => {
            let issues = podctl::config::check();
            if out.json {
                Envelope::ok("config_check", serde_json::json!({ "issues": issues }))
                    .print(out.pretty);
            } else if issues.is_empty() {
                println!("{}: ok", podctl::config::path().display());
            } else {
                for issue in &issues {
                    println!("{issue}");
                }
            }
            Ok(if issues.is_empty() {
                exitcode::OK
            } else {
                exitcode::DATAERR
            })
        }
        "show" | "" => {
            let p = podctl::config::path();
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            if out.json {
                Envelope::ok("config", serde_json::json!({ "path": p, "text": text }))
                    .print(out.pretty);
            } else {
                println!("# {}", p.display());
                print!("{text}");
            }
            Ok(exitcode::OK)
        }
        other => Err(CliError::usage(format!(
            "config: expected check or show, got '{other}'"
        ))),
    }
}

/// `podctl prompt` — a compact battery chip for `PS1`.
fn prompt_cmd(out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let state = match try_daemon("prompt", &Request::Status)? {
        Some(Response::State(s)) => s,
        _ => {
            if out.json {
                Envelope::ok("prompt", serde_json::json!({ "connected": false })).print(out.pretty);
            }
            return Ok(exitcode::OK);
        }
    };
    let pct = [state.battery.left, state.battery.right]
        .into_iter()
        .flatten()
        .min();
    if out.json {
        Envelope::ok(
            "prompt",
            serde_json::json!({ "connected": state.connected, "battery": pct }),
        )
        .print(out.pretty);
    } else if state.connected {
        match pct {
            Some(p) => print!("🎧{p}%"),
            None => print!("🎧"),
        }
    }
    Ok(exitcode::OK)
}

/// `podctl surround [on|off]` — host-side 7.1 virtual surround.
fn surround_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    match arg.unwrap_or("status") {
        "on" => {
            let msg = podctl::surround::enable()
                .map_err(|e| CliError::new(exitcode::OSERR, format!("surround: {e}")))?;
            if out.json {
                Envelope::ok(
                    "surround",
                    serde_json::json!({ "on": true, "message": msg }),
                )
                .print(out.pretty);
            } else {
                println!("{msg}");
            }
            Ok(exitcode::OK)
        }
        "off" => {
            let msg = podctl::surround::disable()
                .map_err(|e| CliError::new(exitcode::OSERR, format!("surround: {e}")))?;
            if out.json {
                Envelope::ok(
                    "surround",
                    serde_json::json!({ "on": false, "message": msg }),
                )
                .print(out.pretty);
            } else {
                println!("{msg}");
            }
            Ok(exitcode::OK)
        }
        "status" => {
            let st = podctl::surround::status();
            if out.json {
                Envelope::ok(
                    "surround",
                    serde_json::json!({
                        "on": st.running,
                        "sink": st.sink,
                        "sofa": st.sofa,
                        "previous_default": st.previous_default,
                    }),
                )
                .print(out.pretty);
                return Ok(exitcode::OK);
            }
            println!(
                "virtual surround: {}",
                if st.running { "on" } else { "off" }
            );
            if !st.sofa.is_empty() {
                println!("  HRTF: {}", st.sofa);
            }
            if !st.sink.is_empty() {
                println!("  sink: {}", st.sink);
            }
            Ok(exitcode::OK)
        }
        other => Err(CliError::usage(format!(
            "surround: expected on, off or status, got '{other}'"
        ))),
    }
}

/// `podctl eq edit [preset]` — open a preset in $EDITOR.
fn eq_edit_cmd(arg: Option<&str>, out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let id = match arg {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => {
            let id = podctl::config::load().eq_preset;
            if id.is_empty() {
                return Err(CliError::usage(
                    "eq edit: name a preset (no EQ preset is active)",
                ));
            }
            id
        }
    };
    let (preset, _) =
        podctl::eq::EqPreset::load(&id).map_err(|e| CliError::usage(format!("eq edit: {e}")))?;
    let path = preset
        .save()
        .map_err(|e| CliError::new(exitcode::OSERR, format!("eq edit: {e}")))?;
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let status = std::process::Command::new(&editor).arg(&path).status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            return Err(CliError::new(
                exitcode::OSERR,
                format!("eq edit: {editor} exited with {s}"),
            ));
        }
        Err(e) => {
            return Err(CliError::new(
                exitcode::OSERR,
                format!("eq edit: {editor}: {e}"),
            ));
        }
    }
    // Apply the edited preset.
    if let Some(mut client) = podctl::client::Client::connect() {
        let _ = client.request(
            &Request::EqSet { preset: id.clone() },
            podctl::client::timeout_for(&Request::EqSet { preset: id.clone() }),
        );
    }
    if out.json {
        Envelope::ok("eq_edit", serde_json::json!({ "preset": id, "path": path }))
            .print(out.pretty);
    } else {
        println!("edited {}", path.display());
        println!("EQ: {id}");
    }
    Ok(exitcode::OK)
}

/// `podctl eq autoeq` — apply the AutoEQ curve matching the connected model.
fn eq_autoeq_cmd(out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    let state = match try_daemon("eq", &Request::Status)? {
        Some(Response::State(s)) => s,
        _ => {
            return Err(CliError::unavailable(
                "eq autoeq: the daemon is not running",
            ));
        }
    };
    let model = state.capabilities.model;
    // Only the Pro 2 curve is shipped; add more when AutoEQ data is embedded.
    let preset = match model {
        podctl::caps::Model::Pro2 | podctl::caps::Model::Pro2UsbC => Some("airpods-pro-crinacle"),
        _ => None,
    };
    match preset {
        Some(id) => {
            if let Some(mut client) = podctl::client::Client::connect() {
                let req = Request::EqSet {
                    preset: id.to_string(),
                };
                let resp = client.request(&req, podctl::client::timeout_for(&req));
                if let Ok(Response::Err(info)) = resp {
                    return Err(CliError::new(exit_code_for(info.code), info.message));
                }
            }
            if out.json {
                Envelope::ok("eq_autoeq", serde_json::json!({ "preset": id })).print(out.pretty);
            } else {
                println!("EQ: {id} (AutoEQ for {})", model.label());
            }
            Ok(exitcode::OK)
        }
        None => {
            let msg = format!("no AutoEQ curve shipped for {}", model.label());
            if out.json {
                Envelope::ok(
                    "eq_autoeq",
                    serde_json::json!({ "preset": null, "message": msg }),
                )
                .print(out.pretty);
            } else {
                println!("{msg}");
            }
            Ok(exitcode::OK)
        }
    }
}

/// `podctl eq curve [preset]` — the preset's magnitude response, drawn.
fn eq_curve_cmd(args: &[String], out: Output) -> Result<i32, CliError> {
    use podctl::json::Envelope;
    const SR: f64 = 48_000.0;
    const N: usize = 72;

    let pos: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    let requested = pos.first().copied().unwrap_or("");
    let preset = if requested.is_empty() {
        let id = podctl::config::load().eq_preset;
        if id.is_empty() {
            None
        } else {
            podctl::eq::EqPreset::load(&id).ok().map(|(p, _)| p)
        }
    } else if requested == "off" || requested == "flat" {
        None
    } else {
        Some(
            podctl::eq::EqPreset::load(requested)
                .map_err(|e| CliError::usage(format!("eq curve: {e}")))?
                .0,
        )
    };

    let fmin = 20.0f64;
    let fmax = 20_000.0f64;
    let mut points: Vec<(f64, f64)> = Vec::with_capacity(N);
    for i in 0..N {
        let t = i as f64 / (N - 1) as f64;
        let f = fmin * (fmax / fmin).powf(t);
        let db = preset
            .as_ref()
            .map(|p| podctl::eq::dsp::response_db(p, f, SR))
            .unwrap_or(0.0);
        points.push((f, db));
    }

    if out.json {
        let arr: Vec<serde_json::Value> = points
            .iter()
            .map(|(f, db)| serde_json::json!({ "freq": f.round(), "db": (db * 100.0).round() / 100.0 }))
            .collect();
        Envelope::ok("eq_curve", arr).print(out.pretty);
        return Ok(exitcode::OK);
    }

    let title = preset
        .as_ref()
        .map(|p| p.id.clone())
        .unwrap_or_else(|| "off".into());
    println!("EQ response · {title}");

    let mut lo = points.iter().map(|(_, d)| *d).fold(f64::INFINITY, f64::min);
    let mut hi = points
        .iter()
        .map(|(_, d)| *d)
        .fold(f64::NEG_INFINITY, f64::max);
    lo = lo.min(-6.0).floor().max(-30.0);
    hi = hi.max(6.0).ceil().min(18.0);
    if hi - lo < 2.0 {
        hi = lo + 2.0;
    }

    const H: usize = 16;
    let mut grid = vec![vec![' '; N]; H];
    // 0 dB line
    let zero_row = (((hi - 0.0) / (hi - lo)) * (H - 1) as f64).round() as isize;
    if zero_row >= 0 && (zero_row as usize) < H {
        for c in grid[zero_row as usize].iter_mut() {
            *c = '─';
        }
    }
    for (i, (_, db)) in points.iter().enumerate() {
        let d = db.clamp(lo, hi);
        let row = (((hi - d) / (hi - lo)) * (H - 1) as f64).round() as usize;
        let row = row.min(H - 1);
        grid[row][i] = '•';
    }
    for (r, row) in grid.iter().enumerate() {
        let db = hi - (r as f64 / (H - 1) as f64) * (hi - lo);
        let label = if r == 0 || r == H - 1 || (r as isize) == zero_row {
            format!("{db:+5.0}")
        } else {
            "     ".to_string()
        };
        let line: String = row.iter().collect();
        println!("{label} ┤{line}");
    }
    println!("      └{}", "─".repeat(N));
    println!(
        "       20Hz{}200{}2k{}20kHz",
        " ".repeat(8),
        " ".repeat(10),
        " ".repeat(11)
    );
    if let Some(p) = &preset
        && !p.description.is_empty()
    {
        println!("  {}", p.description);
    }
    Ok(exitcode::OK)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_daemon_error_names_the_command() {
        assert_eq!(
            super::with_verb("connect", "the AirPods did not answer."),
            "connect: the AirPods did not answer."
        );
        let alias = podctl::commands::COMMANDS
            .iter()
            .find_map(|c| c.aliases.first().map(|a| (*a, c.name)))
            .expect("some command has an alias");
        assert_eq!(super::with_verb(alias.0, "x"), format!("{}: x", alias.1));
    }

    #[test]
    fn next_mode_goes_round_without_off() {
        use super::{Mode::*, next_mode};
        let mut caps = podctl::Model::Pro2UsbC.capabilities();
        assert_eq!(
            next_mode(&caps, Some(NoiseCancellation)),
            Some(Transparency)
        );
        assert_eq!(next_mode(&caps, Some(Transparency)), Some(Adaptive));
        assert_eq!(next_mode(&caps, Some(Adaptive)), Some(NoiseCancellation));
        assert_eq!(next_mode(&caps, Some(Off)), Some(NoiseCancellation));
        assert_eq!(next_mode(&caps, None), Some(NoiseCancellation));
        caps.has_adaptive = false;
        assert_eq!(
            next_mode(&caps, Some(Transparency)),
            Some(NoiseCancellation)
        );
        caps.has_anc = false;
        caps.has_transparency = false;
        assert_eq!(next_mode(&caps, Some(Off)), None);
    }

    #[test]
    fn relative_values_are_told_from_plain_ones() {
        use super::{Step, relative_arg};
        let args = |a: &str| vec![a.to_string()];
        assert_eq!(relative_arg("volume", &args("+5")), Some(Step::Volume(5)));
        assert_eq!(relative_arg("v", &args("-10")), Some(Step::Volume(-10)));
        assert_eq!(relative_arg("volume", &args("50")), None);
        assert_eq!(relative_arg("volume", &args("+x")), None);
        assert_eq!(relative_arg("volume", &args("+500")), None);
        assert_eq!(relative_arg("m", &args("next")), Some(Step::NextMode));
        assert_eq!(relative_arg("mode", &args("anc")), None);
        assert_eq!(relative_arg("conv", &args("next")), None);
    }

    #[test]
    fn a_volume_step_stops_at_the_ends() {
        use super::{Step, step_request};
        let mut s = podctl::model::DeviceState::default();
        s.audio.volume_percent = Some(98);
        let req = step_request(Step::Volume(5), &s).expect("a volume");
        assert!(
            matches!(req, podctl::Request::SetVolume { percent: 100 }),
            "{req:?}"
        );
        s.audio.volume_percent = Some(3);
        let req = step_request(Step::Volume(-5), &s).expect("a volume");
        assert!(
            matches!(req, podctl::Request::SetVolume { percent: 0 }),
            "{req:?}"
        );
        s.audio.volume_percent = None;
        assert!(step_request(Step::Volume(5), &s).is_err());
    }

    #[test]
    fn auto_anc_takes_names_and_rounds_numbers() {
        let parse = |a: &str| super::parse_auto_anc(&[a.to_string()], "auto-anc").ok();
        assert_eq!(parse("less-noise"), Some(100));
        assert_eq!(parse("default"), Some(50));
        assert_eq!(parse("more-noise"), Some(0));
        assert_eq!(parse("10"), Some(0));
        assert_eq!(parse("25"), Some(50));
        assert_eq!(parse("74"), Some(50));
        assert_eq!(parse("75"), Some(100));
        assert_eq!(parse("101"), None);
        assert_eq!(parse("more"), None);
        assert_eq!(podctl::aap::wire::auto_anc_name(100), "less-noise");
        assert_eq!(podctl::aap::wire::auto_anc_name(0), "more-noise");
    }

    #[test]
    fn reboot_leaves_a_stopped_service_alone() {
        for state in ["active", "activating", "failed"] {
            assert!(super::wants_restart(state), "{state}");
        }
        for state in ["inactive", "unknown", ""] {
            assert!(!super::wants_restart(state), "{state:?}");
        }
    }
}
