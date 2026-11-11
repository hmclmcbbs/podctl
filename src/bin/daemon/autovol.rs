//! Host-side adaptive / personalized volume: watch the room, nudge the sink.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::task::JoinHandle;
use tracing::{debug, info};

use super::Daemon;

/// How often the decision is re-made.
const TICK: Duration = Duration::from_secs(4);
/// After a manual change, leave the user alone for a while.
const PAUSE: Duration = Duration::from_secs(25);
/// Readings kept for the quiet baseline (about three minutes).
const HISTORY: usize = 45;
/// A reading older than this means the capturer died.
const STALE: Duration = Duration::from_secs(12);
/// Samples per RMS block (~1 s at the capture rate).
const BLOCK: usize = 16_000;

/// Latest room level and when it was measured.
type Ambient = Arc<Mutex<(f32, Instant)>>;

pub fn spawn(daemon: Arc<Daemon>) -> JoinHandle<()> {
    tokio::spawn(run(daemon))
}

async fn run(daemon: Arc<Daemon>) {
    let mut model = podctl::auto_volume::load();
    let mut last_set: Option<u8> = None;
    let mut paused_until: Option<Instant> = None;
    let mut history: VecDeque<f32> = VecDeque::with_capacity(HISTORY);
    let mut reader: Option<(JoinHandle<()>, Ambient)> = None;

    loop {
        tokio::time::sleep(TICK).await;
        let cfg = podctl::config::load();
        let mode = cfg.auto_volume;
        let snap = daemon.snapshot().await;
        if mode == podctl::auto_volume::Mode::Off || !snap.connected {
            if let Some((handle, _)) = reader.take() {
                handle.abort();
            }
            history.clear();
            last_set = None;
            daemon
                .set_auto_volume_status(mode.as_str(), None, None)
                .await;
            continue;
        }

        // One long-lived capture: starting the buds' mic every tick would
        // make it click on and off.
        if reader.is_none()
            && let Some(source) = ambient_source()
        {
            let shared: Ambient = Arc::new(Mutex::new((f32::NAN, Instant::now())));
            let handle = tokio::spawn(read_loop(source, Arc::clone(&shared)));
            reader = Some((handle, shared));
        }
        let Some((_, shared)) = &reader else {
            debug!("auto-volume: no usable microphone to measure the room");
            daemon
                .set_auto_volume_status(mode.as_str(), None, None)
                .await;
            continue;
        };
        let (ambient, at) = *shared.lock().unwrap_or_else(|e| e.into_inner());
        if !ambient.is_finite() || at.elapsed() > STALE {
            daemon
                .set_auto_volume_status(mode.as_str(), None, None)
                .await;
            continue;
        }

        let Some(current) = snap.audio.volume_percent else {
            continue;
        };

        history.push_back(ambient);
        if history.len() > HISTORY {
            history.pop_front();
        }
        // Everything is relative to this microphone's own quiet floor, so
        // its gain does not matter.
        let floor = podctl::auto_volume::baseline(&history);
        let delta = floor.map(|f| ambient - f);
        daemon
            .set_auto_volume_status(
                mode.as_str(),
                Some(ambient.round() as i16),
                delta.map(|d| d.round() as i16),
            )
            .await;

        // A volume that is not the one we set came from a person (or a key):
        // learn from it, then stop steering for a while.
        if let Some(prev) = last_set
            && current != prev
        {
            if let Some(d) = delta {
                model.record(d, current);
                let _ = podctl::auto_volume::save(&model);
                info!(
                    delta_db = d,
                    volume = current,
                    samples = model.samples.len(),
                    "auto-volume: learned a manual choice"
                );
            }
            paused_until = Some(Instant::now() + PAUSE);
            last_set = None;
            continue;
        }
        if paused_until.is_some_and(|t| Instant::now() < t) {
            continue;
        }
        let Some(delta) = delta else {
            continue; // still learning what quiet sounds like
        };

        let ceiling = if cfg.volume_limit > 0 {
            cfg.volume_limit
        } else {
            100
        };
        let Some(decision) = podctl::auto_volume::decide(
            mode,
            &model,
            delta,
            current,
            cfg.auto_volume_min,
            cfg.auto_volume_max,
            ceiling,
        ) else {
            continue;
        };
        let next = if decision.target > current {
            current.saturating_add(decision.step)
        } else {
            current.saturating_sub(decision.step)
        };
        let Some(addr) = super::audio_address(&daemon).await else {
            continue;
        };
        let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let sink = podctl::audio::sink_for(&addr)
                .ok_or_else(|| anyhow::anyhow!(podctl::audio::nothing_to_act_on("audio sink")))?;
            podctl::audio::set_volume(&sink, next)
        })
        .await;
        match res {
            Ok(Ok(())) => {
                info!(
                    delta_db = delta,
                    target = decision.target,
                    volume = next,
                    "auto-volume: adjusted"
                );
                last_set = Some(next);
            }
            Ok(Err(e)) => debug!(error = %e, "auto-volume: volume change failed"),
            Err(e) => debug!(error = %e, "auto-volume: task failed"),
        }
    }
}

/// Keep one recorder running and publish a smoothed room level.
async fn read_loop(source: String, shared: Ambient) {
    loop {
        let mut child = match Command::new("pw-record")
            .args([
                "--target",
                &source,
                "--format",
                "s16",
                "--rate",
                "16000",
                "--channels",
                "1",
                "-",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                debug!(error = %e, "auto-volume: cannot start the recorder");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        let Some(mut out) = child.stdout.take() else {
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        };
        let mut buf = [0u8; 4096];
        let (mut sum, mut n) = (0f64, 0usize);
        loop {
            match out.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    for i in 0..read / 2 {
                        let v = i16::from_le_bytes([buf[2 * i], buf[2 * i + 1]]) as f64;
                        sum += v * v;
                        n += 1;
                    }
                    if n >= BLOCK {
                        let rms = (sum / n as f64).sqrt();
                        let db = 20.0 * (rms / 32768.0).max(1e-6).log10();
                        if let Ok(mut g) = shared.lock() {
                            *g = (db as f32, Instant::now());
                        }
                        sum = 0.0;
                        n = 0;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The buds' own microphone (AAC-ELD over AAP: no profile switch, sane
/// levels). The built-in one is a fallback, but it often clips.
fn ambient_source() -> Option<String> {
    let out = std::process::Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
        .ok()?;
    let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split('\t').nth(1).map(|s| s.to_string()))
        .collect();
    if names.iter().any(|n| n == super::mic::SOURCE_NAME) {
        return Some(super::mic::SOURCE_NAME.to_string());
    }
    names
        .into_iter()
        .find(|n| n.starts_with("alsa_input.") && !n.ends_with(".monitor"))
}
