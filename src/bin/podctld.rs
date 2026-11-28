mod daemon;

use std::sync::Arc;

use tokio::signal::unix::{SignalKind, signal};
use tracing::info;

use daemon::Daemon;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    podctl::logging::init("info");

    info!("podctld starting");

    // A session left open by a daemon that was killed has no knowable end;
    // drop it so the next disconnect does not count hours of downtime.
    podctl::stats::close_stale_session();
    let daemon = Arc::new(Daemon::new());

    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.eq_init().await });
    }

    // Microphone: the AAP reader feeds SDUs into this channel, the
    // supervisor decodes them into the "AirPods Microphone" source.
    let (mic_tx, mic_rx) = tokio::sync::mpsc::channel(64);
    daemon.set_mic_tx(mic_tx);
    let mic = daemon::mic::spawn(Arc::clone(&daemon), mic_rx);

    // Keep the effects chains up and aimed at the buds that exist now.
    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.audio_keeper().await });
    }

    // 谁在放音就把耳机连给谁（让手机那边也能无缝接手）。
    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.audio_follow_keeper().await });
    }

    // D-Bus control interface (org.podctl).
    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { daemon::dbus::serve(d).await });
    }

    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move {
            d.link_loop().await;
        });
    }

    let serve = {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.serve().await })
    };

    // A volume left ducked by a session that was killed, before
    // anything else happens.
    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.recover_duck().await });
    }

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = sigterm.recv() => info!("SIGTERM — shutting down"),
        _ = sigint.recv()  => info!("SIGINT — shutting down"),
        r = serve => return r.unwrap_or_else(|e| Err(anyhow::anyhow!(e))),
    }

    // Stop the EQ and undo its routing before we go.
    // Close the open session so `podctl stats` counts this time too.
    if daemon.snapshot().await.connected {
        podctl::stats::record_disconnect();
    }
    daemon.eq_shutdown().await;
    mic.shutdown();
    // Asked for politely, so the duck does not outlive us.
    daemon.undo_duck().await;
    let _ = std::fs::remove_file(podctl::socket_path());
    info!("podctld stopped");
    Ok(())
}
