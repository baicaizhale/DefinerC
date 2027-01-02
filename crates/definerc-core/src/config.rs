//! User-tunable protection settings, shared between the tray app and the device
//! MFT.
//!
//! The tray app writes a small JSON file in `%ProgramData%\DefinerC`; the
//! MFT runs inside Windows' camera processes (often as LocalSystem or
//! LocalService) and reads it. No external JSON crate is used, because the
//! format is fixed and this code must not panic inside a camera host.
//!
//! ```text
//! {"version":1,"delay_ms":5000,"delay_random":false,"delay_min_ms":2000,"delay_max_ms":8000,"blur_pct":0,"max_fps":0,"downscale":0}
//! ```
//!
//! * `delay_ms`: 0..=10000 — fixed blackout duration at the start of a capture
//!   session, used when `delay_random` is false (the slider is 0..10 seconds).
//! * `delay_random`: when true, one delay is drawn uniformly from
//!   `delay_min_ms..=delay_max_ms` at the start of every capture session.
//! * `delay_min_ms` / `delay_max_ms`: 0..=10000 — bounds of the random interval.
//!   Old files without these fields fall back to `delay_ms`, so existing
//!   installations keep their exact behaviour.
//! * `blur_pct`: 0..=100 — Gaussian-like blur applied to the live picture after
//!   the delay; 0 means no blur.
//! * `max_fps`: 0..=30 — visual update limit; 0 means unlimited. Above the
//!   limit the last frame is repeated (frozen) instead of dropping samples.
//! * `downscale`: 0..=8 — resolution reduction factor; 0 or 1 means no
//!   reduction, N means every N x N source pixels become one pixel.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_DELAY_MS: u32 = 5_000;
pub const MAX_DELAY_MS: u32 = 10_000;
pub const DEFAULT_DELAY_MIN_MS: u32 = 2_000;
pub const DEFAULT_DELAY_MAX_MS: u32 = 8_000;
pub const DEFAULT_BLUR_PCT: u32 = 0;
pub const MAX_BLUR_PCT: u32 = 100;
pub const DEFAULT_MAX_FPS: u32 = 0;
pub const MAX_FPS_LIMIT: u32 = 30;
pub const DEFAULT_DOWNSCALE: u32 = 0;
pub const MAX_DOWNSCALE: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub delay_ms: u32,
    pub delay_random: bool,
    pub delay_min_ms: u32,
    pub delay_max_ms: u32,
    pub blur_pct: u32,
    pub max_fps: u32,
    pub downscale: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            delay_ms: DEFAULT_DELAY_MS,
            delay_random: false,
            delay_min_ms: DEFAULT_DELAY_MIN_MS,
            delay_max_ms: DEFAULT_DELAY_MAX_MS,
            blur_pct: DEFAULT_BLUR_PCT,
            max_fps: DEFAULT_MAX_FPS,
            downscale: DEFAULT_DOWNSCALE,
        }
    }
}

impl Settings {
    pub fn clamp(self) -> Self {
        let mut min = self.delay_min_ms.min(MAX_DELAY_MS);
        let mut max = self.delay_max_ms.min(MAX_DELAY_MS);
        if min > max {
            std::mem::swap(&mut min, &mut max);
        }
        Self {
            delay_ms: self.delay_ms.min(MAX_DELAY_MS),
            delay_random: self.delay_random,
            delay_min_ms: min,
            delay_max_ms: max,
            blur_pct: self.blur_pct.min(MAX_BLUR_PCT),
            max_fps: self.max_fps.min(MAX_FPS_LIMIT),
            downscale: self.downscale.min(MAX_DOWNSCALE),
        }
    }
}

/// Uniform picker for the random delay interval. SplitMix64 needs no crate or
/// OS entropy call inside a camera host, and is seeded differently per process
/// and per call so separate sessions do not repeat the same number.
#[derive(Clone, Copy, Debug)]
pub struct DelayPicker(u64);

impl DelayPicker {
    pub fn from_now() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        Self(nanos ^ seq.rotate_left(29) ^ 0xbf58_476d_1ce4_e5b9)
    }

    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// The delay for one capture session: fixed `delay_ms`, or one draw from
    /// `delay_min_ms..=delay_max_ms` when random mode is enabled.
    pub fn delay_ms(&mut self, settings: &Settings) -> u32 {
        let s = settings.clamp();
        if !s.delay_random {
            return s.delay_ms;
        }
        let span = (s.delay_max_ms - s.delay_min_ms) as u64 + 1;
        s.delay_min_ms + (self.next_u64() % span) as u32
    }
}

/// Where the settings live. `DEFINERC_DMFT_LOG` redirects the directory for
/// tests and harnesses, just as it does for the log and the kill switch.
pub fn path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DEFINERC_DMFT_LOG")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        return Some(dir.join("settings.json"));
    }
    std::env::var_os("ProgramData")
        .map(|base| PathBuf::from(base).join("DefinerC").join("settings.json"))
}

fn field(text: &str, key: &str) -> Option<u32> {
    let at = text.find(key)?;
    let rest = text.get(at + key.len()..)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn field_bool(text: &str, key: &str) -> Option<bool> {
    let at = text.find(key)?;
    let rest = text.get(at + key.len()..)?;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn parse(text: &str) -> Settings {
    let delay_ms = field(text, "\"delay_ms\"")
        .unwrap_or(DEFAULT_DELAY_MS)
        .min(MAX_DELAY_MS);
    // Files written by older versions have only `delay_ms`; they stay fixed.
    Settings {
        delay_ms,
        delay_random: field_bool(text, "\"delay_random\"").unwrap_or(false),
        delay_min_ms: field(text, "\"delay_min_ms\"").unwrap_or(delay_ms),
        delay_max_ms: field(text, "\"delay_max_ms\"").unwrap_or(delay_ms),
        blur_pct: field(text, "\"blur_pct\"").unwrap_or(DEFAULT_BLUR_PCT),
        max_fps: field(text, "\"max_fps\"").unwrap_or(DEFAULT_MAX_FPS),
        downscale: field(text, "\"downscale\"").unwrap_or(DEFAULT_DOWNSCALE),
    }
    .clamp()
}

/// Reads the settings; any missing or broken part falls back to its default.
pub fn load() -> Settings {
    let Some(path) = path() else {
        return Settings::default();
    };
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(_) => Settings::default(),
    }
}

/// Writes the settings so that the MFT sees them. The file is small and the
/// reader tolerates a missing/invalid file, so a plain write with a temporary
/// file is enough to avoid torn writes.
pub fn save(settings: &Settings) -> Result<(), String> {
    let settings = settings.clamp();
    let path = path().ok_or_else(|| "无法确定设置文件位置".to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("无法创建 {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = format!(
        "{{\"version\":1,\"delay_ms\":{},\"delay_random\":{},\"delay_min_ms\":{},\"delay_max_ms\":{},\"blur_pct\":{},\"max_fps\":{},\"downscale\":{}}}\n",
        settings.delay_ms,
        if settings.delay_random { "true" } else { "false" },
        settings.delay_min_ms,
        settings.delay_max_ms,
        settings.blur_pct,
        settings.max_fps,
        settings.downscale
    );
    std::fs::write(&tmp, text).map_err(|e| format!("无法写入 {}: {e}", tmp.display()))?;
    // On Windows rename cannot replace an existing file; removing first leaves
    // only a very short window in which `load` sees no file and uses defaults.
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("无法保存 {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_and_defaults() {
        let empty = parse("{}");
        assert_eq!(empty.delay_ms, DEFAULT_DELAY_MS);
        assert!(!empty.delay_random);
        assert_eq!((empty.delay_min_ms, empty.delay_max_ms), (DEFAULT_DELAY_MS, DEFAULT_DELAY_MS));
        assert_eq!(Settings::default().delay_ms, DEFAULT_DELAY_MS);
        assert_eq!(field(r#"{"delay_ms":2500,"blur_pct":42,"max_fps":10}"#, "\"blur_pct\""), Some(42));
        assert_eq!(field(r#"{"max_fps":0}"#, "\"max_fps\""), Some(0));
        assert_eq!(field("broken", "\"delay_ms\""), None);
    }

    #[test]
    fn old_files_stay_fixed() {
        let s = parse(r#"{"version":1,"delay_ms":3500,"blur_pct":0,"max_fps":0,"downscale":0}"#);
        assert!(!s.delay_random);
        assert_eq!(s.delay_min_ms, 3500);
        assert_eq!(s.delay_max_ms, 3500);
        assert_eq!(DelayPicker::new(1).delay_ms(&s), 3500);
    }

    #[test]
    fn parses_random_interval() {
        let s = parse(
            r#"{"delay_ms":5000,"delay_random":true,"delay_min_ms":1500,"delay_max_ms":6500}"#,
        );
        assert!(s.delay_random);
        assert_eq!((s.delay_min_ms, s.delay_max_ms), (1500, 6500));
        let mut picker = DelayPicker::new(7);
        let mut seen_lo = false;
        let mut seen_hi = false;
        for _ in 0..500 {
            let v = picker.delay_ms(&s);
            assert!((1500..=6500).contains(&v));
            seen_lo |= v < 2000;
            seen_hi |= v > 6000;
        }
        assert!(seen_lo && seen_hi, "random delay should cover the interval");
    }

    #[test]
    fn clamps() {
        let s = Settings {
            delay_ms: 99_999,
            delay_random: true,
            delay_min_ms: 99_999,
            delay_max_ms: 99_999,
            blur_pct: 200,
            max_fps: 120,
            downscale: 99,
        }
        .clamp();
        assert_eq!(
            s,
            Settings {
                delay_ms: 10_000,
                delay_random: true,
                delay_min_ms: 10_000,
                delay_max_ms: 10_000,
                blur_pct: 100,
                max_fps: 30,
                downscale: 8,
            }
        );
        // Reversed bounds are swapped rather than causing an empty interval.
        let s = parse(r#"{"delay_random":true,"delay_min_ms":8000,"delay_max_ms":2000}"#);
        assert_eq!((s.delay_min_ms, s.delay_max_ms), (2000, 8000));
        assert_eq!(parse(r#"{"downscale":4}"#).downscale, 4);
    }
}
