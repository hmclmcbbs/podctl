//! Connection statistics kept across sessions.

use std::path::PathBuf;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    pub sessions: u64,
    pub total_secs: u64,
    pub last_connected_at: Option<i64>,
    pub connected_since: Option<i64>,
}

fn path() -> PathBuf {
    crate::xdg::state_home().join("stats.json")
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn load() -> Stats {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save(s: &Stats) {
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, serde_json::to_string(s).unwrap_or_default());
}

pub fn record_connect() {
    let mut s = load();
    let t = now();
    s.sessions += 1;
    s.connected_since = Some(t);
    s.last_connected_at = Some(t);
    save(&s);
}

pub fn record_disconnect() {
    let mut s = load();
    if let Some(t) = s.connected_since.take() {
        s.total_secs = s.total_secs.saturating_add((now() - t).max(0) as u64);
    }
    save(&s);
}
