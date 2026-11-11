//! Host-side adaptive and personalized volume.
//!
//! Apple's Adaptive Volume raises the level as the room gets louder;
//! Personalized Volume learns how loud you like it in different rooms. The
//! buds have no AAP hook for the second one, so podctl keeps its own model:
//! it measures the room with the laptop microphone and, in `personalized`
//! mode, fits a line through the volumes you pick by hand while the ambient
//! level was known.

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    #[default]
    Off,
    /// Follow the room with a fixed curve.
    Adaptive,
    /// Use the slope learned from manual adjustments, falling back to the
    /// fixed curve until enough samples exist.
    Personalized,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Adaptive => "adaptive",
            Self::Personalized => "personalized",
        }
    }
}

impl std::str::FromStr for Mode {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" => Ok(Self::Off),
            "adaptive" | "auto" => Ok(Self::Adaptive),
            "personalized" | "personalised" | "personal" | "learn" => Ok(Self::Personalized),
            _ => Err(()),
        }
    }
}

/// What the learner has: `(ambient dBFS, volume %)` pairs.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Model {
    #[serde(default)]
    pub samples: Vec<(f32, u8)>,
}

impl Model {
    const MAX_SAMPLES: usize = 240;
    /// Fewer than this and the fit is noise.
    pub const MIN_FIT: usize = 5;

    pub fn record(&mut self, ambient_db: f32, volume: u8) {
        // A repeated level is not new information; replace it instead.
        if let Some(slot) = self
            .samples
            .iter_mut()
            .find(|(a, _)| (*a - ambient_db).abs() < 1.0)
        {
            slot.1 = volume;
            return;
        }
        self.samples.push((ambient_db, volume));
        if self.samples.len() > Self::MAX_SAMPLES {
            self.samples.remove(0);
        }
    }

    /// Least-squares line `volume = slope * ambient + intercept`.
    pub fn fit(&self) -> Option<(f32, f32)> {
        if self.samples.len() < Self::MIN_FIT {
            return None;
        }
        let n = self.samples.len() as f32;
        let mean_x = self.samples.iter().map(|(a, _)| a).sum::<f32>() / n;
        let mean_y = self.samples.iter().map(|(_, v)| *v as f32).sum::<f32>() / n;
        let mut num = 0.0f32;
        let mut den = 0.0f32;
        for (a, v) in &self.samples {
            let dx = a - mean_x;
            num += dx * (*v as f32 - mean_y);
            den += dx * dx;
        }
        if den.abs() < 1e-6 {
            return None;
        }
        let slope = (num / den).clamp(0.0, 4.0);
        Some((slope, mean_y - slope * mean_x))
    }

    /// The volume this model would pick for a room.
    pub fn predict(&self, ambient_db: f32) -> Option<f32> {
        self.fit()
            .map(|(slope, intercept)| slope * ambient_db + intercept)
    }
}

/// How much louder than the quiet baseline counts as loud.
pub const DELTA_RANGE: f32 = 30.0;

/// The fixed curve, relative to the room's own quiet baseline so a hot
/// microphone and a quiet one behave the same: baseline is `min`, `min` +
/// `DELTA_RANGE` dB above it is `max`.
pub fn adaptive_target(delta_db: f32, min: u8, max: u8) -> f32 {
    let t = (delta_db / DELTA_RANGE).clamp(0.0, 1.0);
    min as f32 + t * (max.saturating_sub(min) as f32)
}

/// The floor of a sliding window: what "quiet" is for this microphone.
pub fn baseline(history: &std::collections::VecDeque<f32>) -> Option<f32> {
    if history.len() < 4 {
        return None;
    }
    let mut v: Vec<f32> = history.iter().copied().collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    // The 10th percentile ignores a single cough.
    Some(v[v.len() / 10])
}

/// One decision for a tick: the volume to move toward, if any.
pub struct Decision {
    pub target: u8,
    pub step: u8,
}

/// Clamp a raw target and decide whether it is worth a step.
pub fn decide(
    mode: Mode,
    model: &Model,
    delta_db: f32,
    current: u8,
    min: u8,
    max: u8,
    ceiling: u8,
) -> Option<Decision> {
    if mode == Mode::Off {
        return None;
    }
    let max = max.min(ceiling).max(min);
    let raw = match mode {
        Mode::Personalized => model
            .predict(delta_db)
            .unwrap_or_else(|| adaptive_target(delta_db, min, max)),
        _ => adaptive_target(delta_db, min, max),
    };
    let target = raw.round().clamp(min as f32, max as f32) as u8;
    let diff = target as i16 - current as i16;
    if diff.abs() < 3 {
        return None;
    }
    // Move gently: the buds' own adaptive ramp is smooth, ours should be too.
    let step = diff.clamp(-5, 5).unsigned_abs() as u8;
    Some(Decision { target, step })
}

pub fn path() -> PathBuf {
    crate::xdg::state_dir().join("volume-model.json")
}

pub fn load() -> Model {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(model: &Model) -> std::io::Result<()> {
    let p = path();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(p, serde_json::to_string(model).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_and_loud_map_to_the_ends() {
        assert!((adaptive_target(0.0, 20, 80) - 20.0).abs() < 0.01);
        assert!((adaptive_target(40.0, 20, 80) - 80.0).abs() < 0.01);
        let mid = adaptive_target(15.0, 20, 80);
        assert!((mid - 50.0).abs() < 0.01, "{mid}");
    }

    #[test]
    fn the_baseline_is_the_quiet_edge() {
        let mut h = std::collections::VecDeque::new();
        for v in [-50.0, -49.0, -20.0, -48.0, -47.0, -46.0] {
            h.push_back(v);
        }
        let b = baseline(&h).expect("baseline");
        assert!(b < -48.0, "{b}");
    }

    #[test]
    fn a_fit_needs_enough_samples() {
        let mut m = Model::default();
        for a in [-60.0, -50.0, -40.0, -30.0] {
            m.record(a, 40);
        }
        assert!(m.fit().is_none());
        m.record(-20.0, 50);
        assert!(m.fit().is_some());
    }

    #[test]
    fn louder_rooms_fit_to_louder_volumes() {
        let mut m = Model::default();
        for (a, v) in [(0.0, 30), (7.5, 40), (15.0, 50), (22.5, 60), (30.0, 70)] {
            m.record(a, v);
        }
        // delta 0..30 with volume 30..70 is a slope of 1.33 %/dB.
        let p = m.predict(0.0).expect("fit");
        assert!((p - 30.0).abs() < 1.0, "{p}");
        let p = m.predict(30.0).expect("fit");
        assert!((p - 70.0).abs() < 1.0, "{p}");
    }

    #[test]
    fn a_repeated_room_replaces_its_sample() {
        let mut m = Model::default();
        m.record(-40.0, 40);
        m.record(-40.4, 55);
        assert_eq!(m.samples.len(), 1);
        assert_eq!(m.samples[0].1, 55);
    }

    #[test]
    fn decide_ignores_small_moves_and_honours_the_ceiling() {
        let m = Model::default();
        assert!(decide(Mode::Adaptive, &m, 0.0, 21, 20, 80, 100).is_none());
        let d = decide(Mode::Adaptive, &m, 40.0, 20, 20, 80, 50).expect("move");
        assert_eq!(d.target, 50);
        assert_eq!(d.step, 5);
        assert!(decide(Mode::Off, &m, -20.0, 20, 20, 80, 100).is_none());
    }
}
