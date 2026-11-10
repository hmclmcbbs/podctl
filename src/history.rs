//! Battery history: one line per change, appended by the daemon.

use std::path::PathBuf;

pub fn path() -> PathBuf {
    crate::xdg::state_home().join("battery.log")
}

/// Append a sample. `levels` is (left, right, case), `None` when unknown.
pub fn record(left: Option<u8>, right: Option<u8>, case: Option<u8>) -> std::io::Result<()> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cell = |v: Option<u8>| v.map(|v| v.to_string()).unwrap_or_else(|| "-".into());
    let line = format!("{now} {} {} {}\n", cell(left), cell(right), cell(case));
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)?;
    f.write_all(line.as_bytes())
}

/// One sample: `(timestamp, left, right, case)`.
pub type Sample = (i64, Option<u8>, Option<u8>, Option<u8>);

/// Read the samples, oldest first.
pub fn read() -> Vec<Sample> {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let ts = it.next()?.parse().ok()?;
            let mut cell = || it.next().and_then(|v| v.parse::<u8>().ok());
            Some((ts, cell(), cell(), cell()))
        })
        .collect()
}
