//! D-Bus control interface: `org.podctl` at `/org/podctl`.
//!
//! A thin front for the same request/response protocol the CLI uses, so a
//! shell script, a bar module or any other app can read the state and drive
//! the `AirPods` without depending on the CLI's JSON shape over a socket.

use std::sync::Arc;

use tracing::warn;

use super::Daemon;

pub struct Control {
    daemon: Arc<Daemon>,
}

#[zbus::interface(name = "org.podctl.Control")]
impl Control {
    /// The daemon version.
    #[zbus(property)]
    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// Forward one request object (same JSON as the IPC protocol) and return
    /// the response object as JSON.
    async fn call(&self, request: String) -> zbus::fdo::Result<String> {
        let req: podctl::Request = serde_json::from_str(&request)
            .map_err(|e| zbus::fdo::Error::InvalidArgs(e.to_string()))?;
        let resp = self.daemon.handle(req).await;
        serde_json::to_string(&resp).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    /// The current device state as JSON (the same object `podctl status
    /// --json` returns under `data`).
    async fn status(&self) -> zbus::fdo::Result<String> {
        let resp = self.daemon.handle(podctl::Request::Status).await;
        match resp {
            podctl::Response::State(s) => {
                serde_json::to_string(&s).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
            }
            other => {
                serde_json::to_string(&other).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
            }
        }
    }
}

pub async fn serve(daemon: Arc<Daemon>) {
    tracing::info!("D-Bus: starting control interface");
    let conn = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "D-Bus: no session bus, control interface disabled");
            return;
        }
    };
    if let Err(e) = conn
        .object_server()
        .at("/org/podctl", Control { daemon })
        .await
    {
        warn!(error = %e, "D-Bus: could not export the control object");
        return;
    }
    match conn.request_name("org.podctl").await {
        Ok(()) => tracing::info!("D-Bus: org.podctl ready at /org/podctl"),
        Err(e) => {
            warn!(error = %e, "D-Bus: could not own org.podctl");
            return;
        }
    }
    // Hold the connection (and the exported object) for the daemon's life;
    // returning would drop it and release the name.
    std::future::pending::<()>().await;
}
