//! A tiny append-only file logger for code that runs inside Windows'
//! camera processes (Frame Server), where nothing may panic and there is
//! no console.
//!
//! Log file selection, in order:
//!   1. `DEFINERC_DMFT_LOG` (explicit path, used by tests)
//!   2. `%ProgramData%\DefinerC\dmft.log`
//! Per-frame ("verbose") lines are only written when `DEFINERC_DMFT_VERBOSE`
//! is set or a file named `dmft.verbose` sits next to the log file. The file is
//! truncated when it grows past [`MAX_BYTES`] so it can never fill the disk.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::System::Threading::GetCurrentThreadId;

pub const MAX_BYTES: u64 = 4 * 1024 * 1024;
const RETRY: Duration = Duration::from_secs(5);

struct Sink {
    path: Option<PathBuf>,
    file: Option<std::fs::File>,
    written: u64,
    retry_at: Option<Instant>,
    lines: u64,
}

static SINK: Mutex<Sink> = Mutex::new(Sink {
    path: None,
    file: None,
    written: 0,
    retry_at: None,
    lines: 0,
});
static VERBOSE: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();

fn resolve_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DEFINERC_DMFT_LOG") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    let base = std::env::var_os("ProgramData")?;
    Some(PathBuf::from(base).join("DefinerC").join("dmft.log"))
}

/// Lifecycle message: always written.
pub fn log(msg: impl AsRef<str>) {
    write(b'I', msg.as_ref());
}

/// Per-frame message: only written in verbose mode. Formatting is left to the
/// caller, so check [`is_verbose`] before building an expensive message.
pub fn verbose(msg: &str) {
    if VERBOSE.load(Ordering::Relaxed) {
        write(b'V', msg);
    }
}

pub fn is_verbose() -> bool {
    // Decided when the sink is first initialised (first `log` call).
    VERBOSE.load(Ordering::Relaxed)
}

fn write(level: u8, msg: &str) {
    let mut s = SINK.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if s.path.is_none() {
        s.path = resolve_path();
        if let Some(p) = &s.path {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let verbose_env = std::env::var_os("DEFINERC_DMFT_VERBOSE")
                .is_some_and(|v| !v.is_empty());
            let flag_file = p
                .parent()
                .is_some_and(|dir| dir.join("dmft.verbose").exists());
            VERBOSE.store(verbose_env || flag_file, Ordering::Relaxed);
        }
    }
    let Some(path) = s.path.clone() else {
        return;
    };
    if s.file.is_none() {
        if s.retry_at.is_some_and(|t| now < t) {
            return;
        }
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => {
                s.written = f.metadata().map(|m| m.len()).unwrap_or(0);
                s.file = Some(f);
            }
            Err(_) => {
                s.retry_at = Some(now + RETRY);
                return;
            }
        }
    }
    let too_big = s.written > MAX_BYTES
        || s.file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .is_some_and(|m| m.len() > MAX_BYTES);
    if too_big {
        // Restart the file instead of growing without bound (the real file
        // length also covers writes from other camera host processes).
        match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
        {
            Ok(f) => {
                s.file = Some(f);
                s.written = 0;
            }
            Err(_) => {
                s.file = None;
                return;
            }
        }
    }
    let start = START.get_or_init(Instant::now);
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    // SAFETY: returns the calling thread's id, always valid.
    let tid = unsafe { GetCurrentThreadId() };
    s.lines += 1;
    let line = format!(
        "[{unix_ms}] [+{:9.3}s] [tid {tid:6}] [#{:7}] [{}] {msg}\n",
        start.elapsed().as_secs_f32(),
        s.lines,
        level as char,
    );
    if let Some(f) = &mut s.file {
        match f.write_all(line.as_bytes()) {
            Ok(()) => s.written += line.len() as u64,
            Err(_) => s.file = None,
        }
    }
}
