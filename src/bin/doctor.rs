//! `podctl doctor` — check the installation and the environment.

use std::process::{Command, Stdio};

use podctl::json::Envelope;

pub struct Check {
    name: &'static str,
    ok: bool,
    critical: bool,
    detail: String,
    fix: Option<&'static str>,
}

fn cmd(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn which(bin: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

/// CAP_NET_RAW (bit 13) held by the running daemon, from /proc.
fn daemon_cap_net_raw() -> Option<bool> {
    let pid = cmd("pgrep", &["-x", "podctld"])?
        .lines()
        .next()?
        .trim()
        .to_string();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut held = false;
    for line in status.lines() {
        if (line.starts_with("CapEff:") || line.starts_with("CapAmb:"))
            && let Some(hex) = line.split_whitespace().nth(1)
            && let Ok(bits) = u64::from_str_radix(hex, 16)
            && bits & (1 << 13) != 0
        {
            held = true;
        }
    }
    Some(held)
}

pub fn checks() -> Vec<Check> {
    let mut out = Vec::new();

    // Daemon
    let hello = podctl::client::hello();
    let daemon_up = hello.is_some();
    out.push(Check {
        name: "daemon",
        ok: daemon_up,
        critical: true,
        detail: match &hello {
            Some(Some(h)) => format!("podctld {} (proto {})", h.version, h.proto),
            Some(None) => "connected, but it did not answer hello".into(),
            None => "podctld is not running".into(),
        },
        fix: Some("systemctl --user enable --now podctld"),
    });

    // BlueZ
    let bt = which("bluetoothctl");
    out.push(Check {
        name: "bluetoothctl",
        ok: bt.is_some(),
        critical: true,
        detail: bt
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".into()),
        fix: Some("install bluez-utils (provides bluetoothctl)"),
    });
    if bt.is_some() {
        let paired = podctl::bluez::paired_airpods().unwrap_or_default();
        out.push(Check {
            name: "paired AirPods",
            ok: !paired.is_empty(),
            critical: false,
            detail: if paired.is_empty() {
                "none".into()
            } else {
                paired
                    .iter()
                    .map(|d| format!("{} ({})", d.name, d.address))
                    .collect::<Vec<_>>()
                    .join(", ")
            },
            fix: Some("podctl pair"),
        });
    }

    // Audio server + AirPods sink
    let sinks = cmd("pactl", &["list", "short", "sinks"]);
    let sink_ok = sinks
        .as_deref()
        .is_some_and(|s| s.lines().any(|l| l.contains("bluez_output")));
    out.push(Check {
        name: "PipeWire/PulseAudio",
        ok: sinks.is_some(),
        critical: true,
        detail: if sinks.is_some() {
            "pactl answered".into()
        } else {
            "pactl not found or the server is down".into()
        },
        fix: Some("systemctl --user enable --now pipewire pipewire-pulse"),
    });
    out.push(Check {
        name: "AirPods audio sink",
        ok: sink_ok,
        critical: false,
        detail: if sink_ok {
            "present".into()
        } else {
            "not present (connected but no A2DP?)".into()
        },
        fix: Some("podctl connect; podctl profile high"),
    });

    // AAC-ELD decoder for the microphone
    let fdk = ["/usr/lib/libfdk-aac.so.2", "/usr/lib/libfdk-aac.so"]
        .iter()
        .any(|p| std::path::Path::new(p).is_file())
        || cmd("ldconfig", &["-p"]).is_some_and(|s| s.contains("libfdk-aac"));
    out.push(Check {
        name: "libfdk-aac (microphone)",
        ok: fdk,
        critical: false,
        detail: if fdk {
            "present".into()
        } else {
            "missing".into()
        },
        fix: Some("install libfdk-aac (AUR / non-free) — only needed for the mic source"),
    });

    // HRTF dataset for the surround sink
    let sofa = podctl::surround::status().sofa;
    out.push(Check {
        name: "SOFA HRTF (surround)",
        ok: !sofa.is_empty(),
        critical: false,
        detail: if sofa.is_empty() {
            "none found".into()
        } else {
            sofa
        },
        fix: Some("install libmysofa (provides /usr/share/libmysofa/default.sofa)"),
    });

    // L2CAP capability: what the running daemon actually holds beats what
    // the file says, because systemd can grant it as an ambient capability.
    let caps_ok = daemon_cap_net_raw();
    if caps_ok.is_some() {
        out.push(Check {
            name: "daemon capabilities",
            ok: caps_ok == Some(true),
            critical: false,
            detail: if caps_ok == Some(true) {
                "CAP_NET_RAW held".into()
            } else {
                "CAP_NET_RAW not held (L2CAP usually opens without it; set it if the AAP channel fails)".into()
            },
            fix: Some(
                "sudo setcap 'cap_net_raw,cap_net_admin+eip' \"$(command -v podctld)\"",
            ),
        });
    }

    // Config file
    let issues = podctl::config::check();
    out.push(Check {
        name: "daemon.toml",
        ok: issues.is_empty(),
        critical: false,
        detail: if issues.is_empty() {
            "valid".into()
        } else {
            issues.join("; ")
        },
        fix: Some("podctl config check"),
    });

    out
}

pub fn run(json: bool, pretty: bool) -> i32 {
    let checks = checks();
    let failed = checks.iter().filter(|c| !c.ok && c.critical).count();
    if json {
        let rows: Vec<serde_json::Value> = checks
            .iter()
            .map(|c| {
                serde_json::json!({
                    "check": c.name,
                    "ok": c.ok,
                    "critical": c.critical,
                    "detail": c.detail,
                    "fix": c.fix,
                })
            })
            .collect();
        Envelope::ok(
            "doctor",
            serde_json::json!({ "checks": rows, "failed_critical": failed }),
        )
        .print(pretty);
    } else {
        for c in &checks {
            let mark = if c.ok { "✓" } else { "✗" };
            println!("{mark} {:<24} {}", c.name, c.detail);
            if !c.ok
                && let Some(fix) = c.fix
            {
                println!("    fix: {fix}");
            }
        }
        println!();
        if failed == 0 {
            println!("no critical problems found");
        } else {
            println!("{failed} critical problem(s) — see the fixes above");
        }
    }
    if failed == 0 { 0 } else { 1 }
}
