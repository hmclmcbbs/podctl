//! `AirPods` microphone (AAC-ELD over AAP) offered as an audio source.
//!
//! Ported from airpods-helper. The buds stream the mic over the same Apple
//! channel the daemon already has open, so A2DP keeps playing in stereo while
//! the microphone is in use. The "`AirPods` Microphone" source is a
//! `module-pipe-source`; decoded PCM is written into its FIFO.
//!
//! This is a deliberately smaller supervisor than upstream's: it polls the
//! recorder count and the config on a tick instead of watching `pactl
//! subscribe`, which keeps the port small without changing what the user sees.

mod fdk;
mod rnnoise;
mod source;

pub use source::PipeSource;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::Daemon;

pub const SOURCE_NAME: &str = "airpods_mic";
pub const SOURCE_DESCRIPTION: &str = "AirPods Microphone";
pub const DEFAULT_SAMPLE_RATE: u32 = 64_000;

/// How often the recorder count and the config are re-checked.
const TICK: Duration = Duration::from_millis(700);

pub struct MicHandle {
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl MicHandle {
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.abort();
    }
}

pub fn spawn(daemon: Arc<Daemon>, audio_rx: mpsc::Receiver<Vec<u8>>) -> MicHandle {
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(supervise(daemon, audio_rx, shutdown_rx));
    MicHandle {
        shutdown: Some(shutdown_tx),
        task,
    }
}

async fn supervise(
    daemon: Arc<Daemon>,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
    mut shutdown: oneshot::Receiver<()>,
) {
    source::cleanup_stale(SOURCE_NAME).await;
    loop {
        if shutdown.try_recv().is_ok() {
            return;
        }
        if !daemon.snapshot().await.connected || !podctl::config::load().mic_source {
            daemon.set_mic_status("off", "").await;
            tokio::select! {
                _ = &mut shutdown => return,
                () = tokio::time::sleep(TICK) => {}
                Some(_) = audio_rx.recv() => {}
            }
            continue;
        }

        let lib = match fdk::Library::load() {
            Ok(lib) => lib,
            Err(e) => {
                warn!("microphone unavailable: {e}");
                daemon.set_mic_status("unavailable", e).await;
                idle(&mut shutdown, &mut audio_rx).await;
                if shutdown.try_recv().is_ok() {
                    return;
                }
                continue;
            }
        };
        if let Err(e) = source::detect().await {
            warn!("microphone unavailable: {e}");
            daemon.set_mic_status("unavailable", e).await;
            idle(&mut shutdown, &mut audio_rx).await;
            if shutdown.try_recv().is_ok() {
                return;
            }
            continue;
        }
        let mut pipe =
            match PipeSource::create(SOURCE_NAME, SOURCE_DESCRIPTION, DEFAULT_SAMPLE_RATE).await {
                Ok(p) => p,
                Err(e) => {
                    warn!("microphone source: {e}");
                    daemon.set_mic_status("error", e).await;
                    idle(&mut shutdown, &mut audio_rx).await;
                    if shutdown.try_recv().is_ok() {
                        return;
                    }
                    continue;
                }
            };
        let mut decoder = match lib.decoder(&podctl::mic::ELD_ASC) {
            Ok(d) => d,
            Err(e) => {
                pipe.remove().await;
                daemon.set_mic_status("error", e).await;
                idle(&mut shutdown, &mut audio_rx).await;
                continue;
            }
        };
        info!("microphone source '{}' ready", SOURCE_NAME);
        daemon.set_mic_status("idle", "").await;

        let stop = serve(
            &daemon,
            &mut audio_rx,
            &mut shutdown,
            &mut pipe,
            &mut decoder,
        )
        .await;
        let _ = daemon.aap_send(&podctl::mic::STOP).await;
        pipe.remove().await;
        if stop {
            return;
        }
    }
}

/// Sleep one tick, honouring shutdown and draining stale audio.
async fn idle(shutdown: &mut oneshot::Receiver<()>, audio_rx: &mut mpsc::Receiver<Vec<u8>>) {
    tokio::select! {
        _ = &mut *shutdown => {}
        () = tokio::time::sleep(TICK) => {}
        Some(_) = audio_rx.recv() => {}
    }
}

/// Offer the source while the session is up. Returns true on shutdown.
async fn serve(
    daemon: &Arc<Daemon>,
    audio_rx: &mut mpsc::Receiver<Vec<u8>>,
    shutdown: &mut oneshot::Receiver<()>,
    pipe: &mut PipeSource,
    decoder: &mut fdk::Decoder,
) -> bool {
    let mut consumers = pipe.consumers().await.unwrap_or(0);
    let mut gain = podctl::config::load().mic_gain;
    let mut denoise: Option<rnnoise::Denoiser> = if podctl::config::load().mic_denoise {
        match rnnoise::Denoiser::load() {
            Ok(d) => {
                info!("microphone denoise: RNNoise active");
                Some(d)
            }
            Err(e) => {
                warn!("microphone denoise unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    let mut streaming = false;
    loop {
        if shutdown.try_recv().is_ok() {
            return true;
        }
        if !daemon.snapshot().await.connected || !podctl::config::load().mic_source {
            return false;
        }
        if consumers > 0 && !streaming {
            match daemon.aap_send(&podctl::mic::START).await {
                Ok(()) => {
                    streaming = true;
                    daemon.set_mic_status("starting", "").await;
                }
                Err(e) => debug!("mic START: {e}"),
            }
        } else if consumers == 0 && streaming {
            let _ = daemon.aap_send(&podctl::mic::STOP).await;
            streaming = false;
            daemon.set_mic_status("idle", "").await;
        }

        tokio::select! {
            _ = &mut *shutdown => return true,
            Some(sdu) = audio_rx.recv() => {
                if !streaming {
                    continue;
                }
                let mut decoded = 0usize;
                for au in podctl::mic::access_units(&sdu) {
                    match decoder.decode(au) {
                        Ok(pcm) => {
                            if consumers > 0 {
                                let cleaned = denoise.as_mut().map(|d| d.process(pcm));
                                let source: &[i16] = cleaned.as_deref().unwrap_or(pcm);
                                if gain == 100 {
                                    pipe.write(source);
                                } else {
                                    let scaled: Vec<i16> = source
                                        .iter()
                                        .map(|s| {
                                            ((i32::from(*s) * i32::from(gain)) / 100)
                                                .clamp(i32::from(i16::MIN), i32::from(i16::MAX))
                                                as i16
                                        })
                                        .collect();
                                    pipe.write(&scaled);
                                }
                            }
                            decoded += 1;
                        }
                        Err(e) => debug!("mic decode: {e}"),
                    }
                }
                if decoded > 0 {
                    daemon.set_mic_status("streaming", "").await;
                }
            }
            () = tokio::time::sleep(TICK) => {
                consumers = pipe.consumers().await.unwrap_or(0);
                let cfg = podctl::config::load();
                gain = cfg.mic_gain;
                match (cfg.mic_denoise, denoise.is_some()) {
                    (true, false) => match rnnoise::Denoiser::load() {
                        Ok(d) => denoise = Some(d),
                        Err(e) => warn!("microphone denoise unavailable: {e}"),
                    },
                    (false, true) => denoise = None,
                    _ => {}
                }
            }
        }
    }
}
