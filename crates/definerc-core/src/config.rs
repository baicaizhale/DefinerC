//! User-tunable protection settings, shared between the tray app and the device
//! MFT.
//!
//! The tray app writes a small JSON file in `%ProgramData%\DefinerC`; the
//! MFT runs inside Windows' camera processes (often as LocalSystem or
//! LocalService) and reads it. No external JSON crate is used, because the
//! format is fixed and this code must not panic inside a camera host.
//!
//! ```text
//! {"version":1,"delay_ms":5000,"blur_pct":0,"max_fps":0,"downscale":0}
//! ```
//!
//! * `delay_ms`: 0..=10000 — how long a color stream shows black at the start
//!   of a session (the slider is 0..10 seconds).
//! * `blur_pct`: 0..=100 — Gaussian-like blur applied to the live picture after
//!   the delay; 0 means no blur.
//! * `max_fps`: 0..=30 — visual update limit; 0 means unlimited. Above the
//!   limit the last frame is repeated (frozen) instead of dropping samples.
//! * `downscale`: 0..=8 — resolution reduction factor; 0 or 1 means no
//!   reduction, N means every N x N source pixels become one pixel.

use std::path::{Path, PathBuf};

pub const DEFAULT_DELAY_MS: u32 = 5_000;
pub const MAX_DELAY_MS: u32 = 10_000;
pub const DEFAULT_BLUR_PCT: u32 = 0;
pub const MAX_BLUR_PCT: u32 = 100;
pub const DEFAULT_MAX_FPS: u32 = 0;
pub const MAX_FPS_LIMIT: u32 = 30;
pub const DEFAULT_DOWNSCALE: u32 = 0;
pub const MAX_DOWNSCALE: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub delay_ms: u32,
    pub blur_pct: u32,
    pub max_fps: u32,
    pub downscale: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            delay_ms: DEFAULT_DELAY_MS,
            blur_pct: DEFAULT_BLUR_PCT,
            max_fps: DEFAULT_MAX_FPS,
            downscale: DEFAULT_DOWNSCALE,
        }
    }
}

impl Settings {
    pub fn clamp(self) -> Self {
        Self {
            delay_ms: self.delay_ms.min(MAX_DELAY_MS),
            blur_pct: self.blur_pct.min(MAX_BLUR_PCT),
            max_fps: self.max_fps.min(MAX_FPS_LIMIT),
            downscale: self.downscale.min(MAX_DOWNSCALE),
        }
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

fn parse(text: &str) -> Settings {
    Settings {
        delay_ms: field(text, "\"delay_ms\"").unwrap_or(DEFAULT_DELAY_MS),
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
        "{{\"version\":1,\"delay_ms\":{},\"blur_pct\":{},\"max_fps\":{},\"downscale\":{}}}\n",
        settings.delay_ms, settings.blur_pct, settings.max_fps, settings.downscale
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
        assert_eq!(parse("{}"), Settings::default());
        assert_eq!(parse("{}").delay_ms, DEFAULT_DELAY_MS);
        assert_eq!(field(r#"{"delay_ms":2500,"blur_pct":42,"max_fps":10}"#, "\"blur_pct\""), Some(42));
        assert_eq!(field(r#"{"max_fps":0}"#, "\"max_fps\""), Some(0));
        assert_eq!(field("broken", "\"delay_ms\""), None);
    }

    #[test]
    fn clamps() {
        let s = Settings { delay_ms: 99_999, blur_pct: 200, max_fps: 120, downscale: 99 }.clamp();
        assert_eq!(s, Settings { delay_ms: 10_000, blur_pct: 100, max_fps: 30, downscale: 8 });
        assert_eq!(parse(r#"{"downscale":4}"#).downscale, 4);
    }
}
