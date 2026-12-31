//! How the app tells the user that a camera was just opened.
//!
//! Every channel is optional and independent: the user ticks the ones wanted in
//! the main window, and any combination works. None of them takes the focus,
//! opens a window or changes what the user is typing.
//!
//! The point of most channels here is to be mistaken for something else. On a
//! shared machine the person being watched is not the one who should notice
//! anything, so the sound and the notification pretend to be an ordinary chat
//! message or a driver update.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use definerc_core::sys::wide;
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IMMDeviceEnumerator, PlaySoundW, MMDeviceEnumerator, SND_ASYNC,
    SND_FILENAME, SND_FLAGS, SND_MEMORY, SND_NODEFAULT,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_TYPE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_KEYUP, VK_VOLUME_MUTE,
};

/// The default chat sound: plays the DingTalk `ding.wav` installed on this
/// machine, or a close synthetic copy when DingTalk is not installed.
pub const SOUND_BUILTIN: u8 = 0;
/// One of the sounds Windows itself plays, e.g. when a device is plugged in.
pub const SOUND_SYSTEM: u8 = 1;
/// A file of the user's own.
pub const SOUND_CUSTOM: u8 = 2;

/// What is switched on. Written to `%ProgramData%\DefinerC\alerts.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alerts {
    /// The red badge in the corner of the screen.
    pub warning: bool,
    /// A few grey pixels that look like a stuck pixel on the panel.
    pub pixel: bool,
    /// A sound when a camera is opened.
    pub sound: bool,
    /// A notification that reads like a driver or definition update.
    pub toast: bool,
    /// A brief flash of the system's own volume indicator.
    pub osd: bool,
    /// Which sound `sound` plays.
    pub sound_kind: u8,
    /// The file for `SOUND_CUSTOM`.
    pub sound_file: String,
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            warning: true,
            pixel: false,
            sound: false,
            toast: false,
            osd: false,
            sound_kind: SOUND_BUILTIN,
            sound_file: String::new(),
        }
    }
}

fn path() -> PathBuf {
    crate::status::data_dir().join("alerts.json")
}

fn flag(text: &str, key: &str) -> Option<bool> {
    let at = text.find(key)?;
    let rest = text.get(at + key.len()..)?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn number(text: &str, key: &str) -> Option<u32> {
    let at = text.find(key)?;
    let rest = text.get(at + key.len()..)?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn string(text: &str, key: &str) -> Option<String> {
    let at = text.find(key)?;
    let rest = text.get(at + key.len()..)?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

/// Reads the choice; anything missing or broken falls back to the default.
pub fn load() -> Alerts {
    let Ok(text) = std::fs::read_to_string(path()) else {
        return Alerts::default();
    };
    let default = Alerts::default();
    Alerts {
        warning: flag(&text, "\"warning\"").unwrap_or(default.warning),
        pixel: flag(&text, "\"pixel\"").unwrap_or(default.pixel),
        sound: flag(&text, "\"sound\"").unwrap_or(default.sound),
        toast: flag(&text, "\"toast\"").unwrap_or(default.toast),
        osd: flag(&text, "\"osd\"").unwrap_or(default.osd),
        sound_kind: number(&text, "\"sound_kind\"")
            .map(|kind| kind.min(SOUND_CUSTOM as u32) as u8)
            .unwrap_or(default.sound_kind),
        sound_file: string(&text, "\"sound_file\"").unwrap_or(default.sound_file),
    }
}

pub fn save(alerts: &Alerts) -> Result<(), String> {
    let path = path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("无法创建 {}: {e}", dir.display()))?;
    }
    let text = format!(
        "{{\"version\":1,\"warning\":{},\"pixel\":{},\"sound\":{},\"toast\":{},\"osd\":{},\"sound_kind\":{},\"sound_file\":\"{}\"}}\n",
        alerts.warning,
        alerts.pixel,
        alerts.sound,
        alerts.toast,
        alerts.osd,
        alerts.sound_kind,
        alerts.sound_file.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("无法写入 {}: {e}", tmp.display()))?;
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("无法保存 {}: {e}", path.display()))
}

/// The DingTalk notification sound installed on this machine, if present.
/// Reading the local copy avoids bundling a third-party audio file in the
/// public package while still playing the exact sound on machines that have it.
fn ding_sound() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = std::env::var_os("ProgramFiles(x86)") {
        roots.push(PathBuf::from(dir).join("DingDing"));
    }
    if let Some(dir) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(dir).join("DingDing"));
    }
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        let dir = PathBuf::from(dir);
        roots.push(dir.join("DingTalk"));
        roots.push(dir.join("DingDing"));
    }
    const REL: [&str; 4] = [
        "main/current/uiresources/new/common/sound/ding.wav",
        "main/current_new/uiresources/new/common/sound/ding.wav",
        "main/current/uiresources/common/sound/ding.wav",
        "main/current_new/uiresources/common/sound/ding.wav",
    ];
    for root in roots {
        for rel in REL {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// A 16 bit mono WAV in memory shaped after DingTalk's two-note `ding.wav`:
/// a 700 Hz strike at 0.12 s, a louder 1050 Hz strike at 0.38 s, each with a
/// short attack and exponential decay. Used when DingTalk is not installed.
fn chime() -> &'static [u8] {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    WAV.get_or_init(|| {
        const RATE: u32 = 44_100;
        let samples = (RATE as f64 * 1.27) as usize;
        let mut pcm = Vec::with_capacity(samples * 2);
        for index in 0..samples {
            let t = index as f64 / RATE as f64;
            let t1 = t - 0.12;
            let t2 = t - 0.38;
            let strike = |dt: f64, tau: f64| -> f64 {
                if dt < 0.0 {
                    0.0
                } else {
                    (dt / 0.004).min(1.0) * (-dt / tau).exp()
                }
            };
            let first = strike(t1, 0.17)
                * (0.70 * (std::f64::consts::TAU * 700.0 * t1).sin()
                    + 0.22 * (std::f64::consts::TAU * 1030.0 * t1).sin()
                    + 0.10 * (std::f64::consts::TAU * 1740.0 * t1).sin());
            let second = strike(t2, 0.22)
                * (0.78 * (std::f64::consts::TAU * 1050.0 * t2).sin()
                    + 0.24 * (std::f64::consts::TAU * 700.0 * t2).sin()
                    + 0.18 * (std::f64::consts::TAU * 2120.0 * t2).sin()
                    + 0.08 * (std::f64::consts::TAU * 3400.0 * t2).sin());
            let value = (first * 0.45 + second * 0.62).clamp(-1.0, 1.0);
            pcm.extend_from_slice(&((value * i16::MAX as f64) as i16).to_le_bytes());
        }
        let mut wav = Vec::with_capacity(44 + pcm.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // one channel
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        wav
    })
}

/// A sound Windows plays itself, so that the chime can pass for a device
/// being plugged in. The first one that exists is used.
fn system_sound() -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from)?;
    [
        "Media\\DeviceConnect.wav",
        "Media\\Windows Notify System Generic.wav",
        "Media\\notify.wav",
    ]
    .iter()
    .map(|name| root.join(name))
    .find(|path| path.is_file())
}

/// Plays the chosen sound. Returns whether anything was started.
pub fn play(kind: u8, custom: &str) -> bool {
    let file = match kind {
        SOUND_CUSTOM => {
            let path = PathBuf::from(custom.trim());
            if !custom.trim().is_empty() && path.is_file() {
                Some(path)
            } else {
                None
            }
        }
        SOUND_SYSTEM => system_sound(),
        _ => ding_sound(),
    };
    match file {
        Some(path) => {
            let name = wide(&path.to_string_lossy());
            // SAFETY: a NUL-terminated path; the call returns at once.
            unsafe { PlaySoundW(PCWSTR(name.as_ptr()), None, SND_FILENAME | SND_ASYNC | SND_NODEFAULT).as_bool() }
        }
        None => {
            let wav = chime();
            // SAFETY: the buffer lives in a static for the rest of the process,
            // which is what an asynchronous play from memory needs.
            unsafe {
                PlaySoundW(
                    PCWSTR(wav.as_ptr().cast()),
                    None,
                    SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
                )
                .as_bool()
            }
        }
    }
}

/// Stops whatever this process started playing.
pub fn silence() {
    // SAFETY: a null sound with the purge flag stops the current playback.
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0x0040 | SND_ASYNC.0));
    }
}

/// Flashes the native Windows volume indicator without changing the volume.
///
/// There is no public API to show the volume overlay alone, so this sends the
/// same system volume-mute key twice with a short gap. Windows draws its own
/// overlay (top-left on Win10, bottom-centre on Win11) and the level ends up
/// exactly where it started. Already-muted machines are skipped so a silent
/// shared PC never suddenly makes a sound.
pub fn pulse_osd() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
            &MMDeviceEnumerator,
            None,
            CLSCTX_ALL,
        ) else {
            return false;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
            return false;
        };
        let Ok(volume) = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) else {
            return false;
        };
        if volume.GetMute().map(|m| m.as_bool()).unwrap_or(true) {
            return false;
        }
        let event = |flags: KEYBD_EVENT_FLAGS| INPUT {
            r#type: INPUT_TYPE(INPUT_KEYBOARD.0),
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_VOLUME_MUTE,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let down = event(KEYBD_EVENT_FLAGS(0));
        let up = event(KEYEVENTF_KEYUP);
        let first = SendInput(&[down, up], std::mem::size_of::<INPUT>() as i32) == 2;
        std::thread::sleep(Duration::from_millis(80));
        let second = SendInput(&[down, up], std::mem::size_of::<INPUT>() as i32) == 2;
        first && second
    }
}

/// The notification shown when a camera is opened: an ordinary looking system
/// message. Nothing in it may alarm anybody ("your PC restarts in 10 minutes"
/// would be a bad joke on a shared machine), so these only report small
/// updates and clean-ups.
pub fn toast_text() -> (&'static str, &'static str) {
    const ITEMS: [(&str, &str); 6] = [
        ("Intel(R) 显卡驱动程序", "检测到新版本，已加入下次更新队列。"),
        ("Windows Defender 安全中心", "病毒和间谍软件定义已更新。"),
        ("Microsoft 输入法", "词库同步完成。"),
        ("存储感知", "已自动清理临时文件。"),
        ("Windows 更新", "有 1 个可选更新可用。"),
        ("Intel(R) 无线 Bluetooth(R)", "驱动已更新到最新版本。"),
    ];
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 5)
        .unwrap_or(0) as usize;
    ITEMS[tick % ITEMS.len()]
}

/// The custom sound path, made absolute next to the app when it is relative.
pub fn resolve_custom(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || Path::new(trimmed).is_absolute() {
        return trimmed.to_string();
    }
    crate::status::home()
        .join(trimmed)
        .to_string_lossy()
        .into_owned()
}
