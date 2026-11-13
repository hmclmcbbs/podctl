//! Parametric EQ for the `AirPods` output.
//!
//! Ported from airpods-helper. The EQ is applied to the `AirPods`' sink only:
//! on `PipeWire` with `WirePlumber` >= 0.5 it is a smart filter (default output
//! untouched, survives profile switches); on older `WirePlumber` it is a
//! filter-chain linked to the sink with a default-sink redirect; on plain
//! `PulseAudio` it is a null sink plus the daemon's own biquads.

pub mod dsp;
mod pipewire;
pub mod preset;
mod pulse;

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::config::EqBackendChoice;
pub use pipewire::chain_target;
pub use preset::{EqBand, EqPreset, FilterType, PresetError, Source};

/// Cross-channel output effects applied after the EQ.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Effects {
    pub crossfeed: bool,
    /// 1..80 percent of the opposite channel mixed in.
    pub crossfeed_strength: u8,
    /// -100 (all right) .. 100 (all left).
    pub balance: i8,
    pub mono: bool,
}

impl Effects {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.crossfeed && self.balance == 0 && !self.mono
    }
}

/// Bluetooth MAC, e.g. `AA:BB:CC:DD:EE:FF`. airpods-helper used `bluer`'s
/// `Address`; podctl keeps the address as a plain string, so the EQ code
/// takes the same shape.
pub type Address = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// `PipeWire` + `WirePlumber` ≥ 0.5 smart filter.
    PipeWire,
    /// `PipeWire` with older `WirePlumber`: default-sink redirection.
    PipeWireLegacy,
    PulseAudio,
    None,
}

impl Backend {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PipeWire => "pipewire",
            Self::PipeWireLegacy => "pipewire-legacy",
            Self::PulseAudio => "pulseaudio",
            Self::None => "none",
        }
    }
}

/// Live EQ state, published through the daemon so `podctl eq` / `status`
/// can show it. Shared with the EQ supervisor task.
#[derive(Clone, Debug, Default)]
pub struct EqStatus {
    pub preset: String,
    pub status: String,
    pub backend: String,
    pub error: String,
}

/// Run a helper binary and return stdout, or an error including stderr.
/// Bounded by a timeout, and the child is killed if the caller is cancelled.
pub(crate) async fn run_cmd(bin: &str, args: &[&str]) -> anyhow::Result<String> {
    let child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("{bin}: {e}"))?;
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("{bin} {}: timed out", args.join(" ")))??;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{bin} {}: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Make a helper process exit if the daemon dies without cleaning up
/// (crash, SIGKILL), instead of lingering and holding audio routing.
pub(crate) fn die_with_parent(cmd: &mut Command) -> &mut Command {
    // SAFETY: prctl is async-signal-safe; nothing else runs in the hook.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    }
}

/// Handle backends use to publish their status.
#[derive(Clone)]
pub struct StatusSink {
    status: Arc<std::sync::RwLock<EqStatus>>,
}

impl StatusSink {
    pub fn new(status: Arc<std::sync::RwLock<EqStatus>>) -> Self {
        Self { status }
    }

    fn set(&self, status: &str, error: String) {
        if let Ok(mut s) = self.status.write() {
            s.status = status.to_string();
            s.error = error;
        }
    }

    pub fn active(&self) {
        self.set("active", String::new());
    }
    pub fn waiting(&self) {
        self.set("waiting", String::new());
    }
    pub fn error(&self, msg: String) {
        self.set("error", msg);
    }
    pub fn off(&self) {
        self.set("off", String::new());
    }
    pub fn preset(&self, id: &str) {
        if let Ok(mut s) = self.status.write() {
            s.preset = id.to_string();
        }
    }
    fn backend(&self, backend: Backend) {
        if let Ok(mut s) = self.status.write() {
            s.backend = backend.as_str().to_string();
        }
    }
}

/// Routing changes a running backend has made, undone when EQ stops.
#[derive(Clone, Default)]
struct Restore {
    pipewire: Arc<Mutex<pipewire::Restore>>,
    pulse: Arc<Mutex<pulse::Restore>>,
}

impl Restore {
    async fn run(&self) {
        std::mem::take(&mut *self.pipewire.lock().await).run().await;
        std::mem::take(&mut *self.pulse.lock().await).run().await;
    }
}

async fn detect(choice: EqBackendChoice) -> Backend {
    let pw = || async {
        match pipewire::detect().await {
            Some(true) => Backend::PipeWire,
            Some(false) => Backend::PipeWireLegacy,
            None => Backend::None,
        }
    };
    let pa = || async {
        if pulse::detect().await {
            Backend::PulseAudio
        } else {
            Backend::None
        }
    };
    match choice {
        EqBackendChoice::Pipewire => pw().await,
        EqBackendChoice::Pulseaudio => pa().await,
        EqBackendChoice::Auto => match pw().await {
            Backend::None => pa().await,
            found => found,
        },
    }
}

/// The EQ task: find a backend, then hand over to that backend's supervisor.
async fn run(
    preset: EqPreset,
    address: Address,
    choice: EqBackendChoice,
    effects: Effects,
    status: StatusSink,
    restore: Restore,
    generation: std::sync::Arc<std::sync::atomic::AtomicU32>,
) {
    let backend = loop {
        match detect(choice).await {
            Backend::None => {
                status.backend(Backend::None);
                status.set("unsupported", unsupported_reason(choice));
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            found => break found,
        }
    };
    status.backend(backend);
    info!(
        "starting EQ '{}' for {address} via {}",
        preset.id,
        backend.as_str()
    );
    match backend {
        Backend::PipeWire | Backend::PipeWireLegacy => {
            pipewire::supervise(
                preset,
                address,
                backend == Backend::PipeWire,
                effects,
                status,
                restore.pipewire,
                generation,
            )
            .await;
        }
        Backend::PulseAudio => {
            if !effects.is_empty() {
                warn!("crossfeed/balance/mono are only implemented on the PipeWire backend");
            }
            pulse::supervise(preset, address, status, restore.pulse).await;
        }
        Backend::None => unreachable!(),
    }
}

pub struct EqManager {
    status: StatusSink,
    choice: EqBackendChoice,
    preset: Option<EqPreset>,
    effects: Effects,
    device: Option<Address>,
    /// One per chain start: each generation gets its own node names so a
    /// replacement can run beside the old chain during the handover.
    generation: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// Shared across generations so the default sink the user had before any
    /// chain existed is remembered until EQ is actually turned off.
    restore: Restore,
    task: Option<(JoinHandle<()>, Restore)>,
}

impl EqManager {
    pub async fn new(
        status: Arc<std::sync::RwLock<EqStatus>>,
        choice: EqBackendChoice,
        effects: Effects,
    ) -> Self {
        pipewire::remove_legacy_dropin().await;
        pipewire::cleanup_stale().await;
        if pulse::detect().await {
            pulse::cleanup_stale().await;
        }
        let mgr = Self {
            status: StatusSink::new(status),
            choice,
            preset: None,
            effects,
            device: None,
            generation: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
            restore: Restore::default(),
            task: None,
        };
        mgr.status.backend(detect(choice).await);
        mgr.publish_idle();
        mgr
    }

    fn publish_idle(&self) {
        if self.preset.is_some() {
            self.status.waiting();
        } else {
            self.status.off();
        }
    }

    /// Select a preset (or `None` to turn EQ off) and apply it if the `AirPods`
    /// are connected.
    pub async fn select(&mut self, preset: Option<EqPreset>) {
        self.preset = preset;
        self.status
            .preset(self.preset.as_ref().map_or("", |p| p.id.as_str()));
        self.restart().await;
    }

    /// Change the cross-channel effects and rebuild the chain.
    pub async fn set_effects(&mut self, effects: Effects) {
        self.effects = effects;
        self.restart().await;
    }

    /// The `AirPods`' audio connection came up (`Some`) or went away (`None`).
    pub async fn set_device(&mut self, device: Option<Address>) {
        if self.device == device {
            return;
        }
        self.device = device;
        self.restart().await;
    }

    #[must_use]
    pub fn preset_id(&self) -> Option<&str> {
        self.preset.as_ref().map(|p| p.id.as_str())
    }

    async fn restart(&mut self) {
        self.restart_inner().await;
        self.resync_surround().await;
    }

    /// The chain sink carries a generation suffix, so a rebuilt chain leaves
    /// the surround chain feeding a sink that is about to be retired. Point it
    /// at the new one, otherwise virtual surround dies with the old chain.
    async fn resync_surround(&self) {
        // A chain that was off has no sink yet, and a replacement announces
        // its own asynchronously: wait for it, otherwise the surround chain
        // would be pointed at the buds and stay there.
        let wants_chain = self
            .preset
            .as_ref()
            .is_some_and(|p| !(p.is_flat() && self.effects.is_empty()));
        if wants_chain {
            for _ in 0..30 {
                if crate::audio::chain_sink_name().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        match tokio::task::spawn_blocking(crate::surround::retarget).await {
            Ok(Ok(Some(target))) => {
                info!("virtual surround re-pointed at {target}");
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => warn!("virtual surround retarget: {e}"),
            Err(e) => warn!("virtual surround retarget task: {e}"),
        }
    }

    async fn restart_inner(&mut self) {
        // The old chain keeps running until the replacement has moved the
        // streams across: yanking the sink out from under a player makes it
        // pause (mpv does), moving a stream does not.
        let previous = self.task.take();
        let (Some(preset), Some(address)) = (self.preset.clone(), self.device.clone()) else {
            retire(previous).await;
            self.publish_idle();
            return;
        };
        if preset.is_flat() && self.effects.is_empty() {
            info!("EQ preset '{}' is flat; no filter needed", preset.id);
            retire(previous).await;
            self.status.active();
            return;
        }
        let peak = dsp::peak_gain_db(&preset, 48_000.0);
        if peak > 0.5 {
            warn!(
                "EQ preset '{}' boosts up to {peak:+.1} dB; loud tracks may clip. \
                 Lower its preamp to about {:.1} dB to avoid that.",
                preset.id,
                preset.preamp - peak
            );
        }
        let restore = self.restore.clone();
        let handle = tokio::spawn(run(
            preset,
            address,
            self.choice,
            self.effects,
            self.status.clone(),
            restore.clone(),
            std::sync::Arc::clone(&self.generation),
        ));
        self.task = Some((handle, restore));
        retire(previous).await;
    }

    async fn stop_task(&mut self) {
        if let Some((handle, _)) = self.task.take() {
            handle.abort();
            let _ = handle.await;
        }
        self.restore.run().await;
    }

    /// Stop everything and undo routing changes (daemon shutdown).
    pub async fn shutdown(&mut self) {
        self.stop_task().await;
    }
}

/// Let a replaced chain finish the handover before its process goes away.
/// Its routing bookkeeping is not run: the replacement already owns the
/// default sink.
async fn retire(previous: Option<(JoinHandle<()>, Restore)>) {
    let Some((handle, _)) = previous else {
        return;
    };
    // The new chain moves the streams ~300ms after it starts; give it room.
    tokio::time::sleep(Duration::from_secs(3)).await;
    handle.abort();
    let _ = handle.await;
}

fn unsupported_reason(choice: EqBackendChoice) -> String {
    match choice {
        EqBackendChoice::Pipewire => "PipeWire isn't running (or the `pipewire` binary is missing), and eq.backend is set to \"pipewire\"".into(),
        EqBackendChoice::Pulseaudio => "PulseAudio isn't reachable, or pactl/pacat/parec are missing (install pulseaudio-utils)".into(),
        EqBackendChoice::Auto => "No supported audio server found: EQ needs PipeWire, or PulseAudio with pactl/pacat/parec".into(),
    }
}
