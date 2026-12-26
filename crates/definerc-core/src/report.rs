//! Tells the DefinerC tray application what the camera pipeline is doing.
//!
//! The pipeline components run inside Windows' camera processes, so a named
//! pipe is used. Protocol (one ASCII line per message, written by the
//! component when the aggregated state changes):
//!
//! ```text
//!   STATE <phase> <pid> <seq>\n
//! ```
//!
//! * phase 0 = idle: no camera session is active
//! * phase 1 = blackout: a session started less than five seconds ago
//! * phase 2 = live: a session is passing the real picture through
//! * pid = process id of the most recently changed session (0 when unknown)
//! * seq = monotonically increasing counter, lets the reader detect restarts
//!
//! Several components (one per camera) can be active in one process, so the
//! reported phase is an aggregate: 1 wins over 2 wins over 0.

use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows_core::PCWSTR;

use crate::sys::wide;

pub const PIPE_NAME: &str = r"\\.\pipe\DefinerCCameraState";

pub const PHASE_IDLE: u8 = 0;
pub const PHASE_BLACKOUT: u8 = 1;
pub const PHASE_LIVE: u8 = 2;

#[derive(Default)]
struct Agg {
    /// (session key, phase) of every active session.
    sessions: Vec<(u64, u8)>,
    last_pid: u32,
    seq: u64,
}

struct Reporter {
    agg: Mutex<Agg>,
    cv: Condvar,
}

static REPORTER: OnceLock<Arc<Reporter>> = OnceLock::new();

fn reporter() -> &'static Arc<Reporter> {
    REPORTER.get_or_init(|| {
        let r = Arc::new(Reporter {
            agg: Mutex::new(Agg::default()),
            cv: Condvar::new(),
        });
        let r2 = r.clone();
        let _ = thread::Builder::new()
            .name("DefinerC-Notify".into())
            .spawn(move || notify_thread(r2));
        r
    })
}

fn aggregate(sessions: &[(u64, u8)]) -> u8 {
    if sessions.iter().any(|&(_, p)| p == PHASE_BLACKOUT) {
        PHASE_BLACKOUT
    } else if sessions.iter().any(|&(_, p)| p == PHASE_LIVE) {
        PHASE_LIVE
    } else {
        PHASE_IDLE
    }
}

fn update<F: FnOnce(&mut Agg)>(f: F) {
    let r = reporter();
    let mut agg = r.agg.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut agg);
    agg.sessions.retain(|&(_, p)| p != PHASE_IDLE);
    agg.seq = agg.seq.wrapping_add(1);
    r.cv.notify_all();
}

/// A camera session started: blackout phase.
pub fn session_start(key: u64) {
    update(|agg| {
        set(&mut agg.sessions, key, PHASE_BLACKOUT);
    });
}

/// The blackout is over for this session, real frames are flowing.
pub fn session_live(key: u64, pid: u32) {
    update(|agg| {
        set(&mut agg.sessions, key, PHASE_LIVE);
        agg.last_pid = pid;
    });
}

/// The session ended (camera released, stream stopped or component shutdown).
pub fn session_end(key: u64) {
    update(|agg| {
        set(&mut agg.sessions, key, PHASE_IDLE);
    });
}

fn set(sessions: &mut Vec<(u64, u8)>, key: u64, phase: u8) {
    if let Some(entry) = sessions.iter_mut().find(|entry| entry.0 == key) {
        entry.1 = phase;
    } else if phase != PHASE_IDLE {
        sessions.push((key, phase));
    }
}

fn open_pipe() -> Option<File> {
    let name = wide(PIPE_NAME);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    match handle {
        Ok(h) => {
            // SAFETY: the handle is owned by the returned File and closed on drop.
            Some(unsafe { File::from_raw_handle(h.0 as _) })
        }
        Err(_) => None,
    }
}

fn write_line(file: &mut File, phase: u8, pid: u32, seq: u64) -> bool {
    let line = format!("STATE {phase} {pid} {seq}\n");
    file.write_all(line.as_bytes()).is_ok() && file.flush().is_ok()
}

fn notify_thread(r: Arc<Reporter>) {
    let mut conn: Option<File> = None;
    let mut last_seq = u64::MAX;

    loop {
        let (phase, pid, seq) = {
            let agg = r.agg.lock().unwrap_or_else(|e| e.into_inner());
            (aggregate(&agg.sessions), agg.last_pid, agg.seq)
        };

        if phase == PHASE_IDLE {
            if let Some(mut f) = conn.take() {
                let _ = write_line(&mut f, PHASE_IDLE, 0, seq);
            }
            last_seq = seq;
            // Sleep until a session starts.
            let mut agg = r.agg.lock().unwrap_or_else(|e| e.into_inner());
            while aggregate(&agg.sessions) == PHASE_IDLE {
                agg = r.cv.wait(agg).unwrap_or_else(|e| e.into_inner());
            }
            continue;
        }

        if conn.is_none() {
            match open_pipe() {
                Some(f) => {
                    conn = Some(f);
                    last_seq = u64::MAX; // force sending the current state
                }
                None => {
                    // No tray application listening (yet): retry periodically.
                    let agg = r.agg.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = r.cv.wait_timeout(agg, Duration::from_millis(250));
                    continue;
                }
            }
        }

        if seq != last_seq {
            let ok = conn
                .as_mut()
                .map(|f| write_line(f, phase, pid, seq))
                .unwrap_or(false);
            if ok {
                last_seq = seq;
            } else {
                conn = None;
                last_seq = u64::MAX;
                let agg = r.agg.lock().unwrap_or_else(|e| e.into_inner());
                let _ = r.cv.wait_timeout(agg, Duration::from_millis(200));
            }
        } else {
            let agg = r.agg.lock().unwrap_or_else(|e| e.into_inner());
            let _ = r.cv.wait_timeout(agg, Duration::from_millis(500));
        }
    }
}
