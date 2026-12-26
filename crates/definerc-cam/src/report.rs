//! Reports the virtual camera's state to the DefinerC UI process.
//!
//! The media source runs inside Windows Camera Frame Server (a service), so a
//! named pipe is used. Protocol (one ASCII line per message):
//!   STATE <phase> <client-pid> <seq>\n
//! phase: 0 = idle, 1 = blackout (first 5 s), 2 = live passthrough.

use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows_core::PCWSTR;

use crate::sys::{cam_log, wide};

pub const PIPE_NAME: &str = r"\\.\pipe\DefinerCCameraState";

#[derive(Clone, Copy, Default)]
struct ReportState {
    phase: u8,
    pid: u32,
    owner: u64,
    seq: u64,
}

struct Reporter {
    state: Mutex<ReportState>,
    cv: Condvar,
}

static REPORTER: OnceLock<Arc<Reporter>> = OnceLock::new();

fn reporter() -> &'static Arc<Reporter> {
    REPORTER.get_or_init(|| {
        let r = Arc::new(Reporter {
            state: Mutex::new(ReportState::default()),
            cv: Condvar::new(),
        });
        let r2 = r.clone();
        let _ = thread::Builder::new()
            .name("DefinerCCam-Notify".into())
            .spawn(move || notify_thread(r2));
        r
    })
}

/// Start of a new streaming session: blackout phase.
pub fn report_started(owner: u64, client_pid: u32) {
    update(1, client_pid, owner)
}

/// Five seconds elapsed, real camera frames are now being passed through.
pub fn report_live(owner: u64, client_pid: u32) {
    let r = reporter();
    let mut st = r.state.lock().unwrap();
    if st.owner != owner || st.phase == 0 {
        return; // already stopped or superseded
    }
    if st.phase != 2 {
        st.phase = 2;
        st.pid = client_pid;
        st.seq = st.seq.wrapping_add(1);
        r.cv.notify_all();
    }
}

/// Streaming stopped. Ignored if another session has already taken over.
pub fn report_stopped(owner: u64) {
    let r = reporter();
    let mut st = r.state.lock().unwrap();
    if st.owner != owner {
        return;
    }
    st.phase = 0;
    st.pid = 0;
    st.owner = 0;
    st.seq = st.seq.wrapping_add(1);
    r.cv.notify_all();
}

fn update(phase: u8, pid: u32, owner: u64) {
    let r = reporter();
    let mut st = r.state.lock().unwrap();
    st.phase = phase;
    st.pid = pid;
    st.owner = owner;
    st.seq = st.seq.wrapping_add(1);
    r.cv.notify_all();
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
        let snap = *r.state.lock().unwrap();

        if snap.phase == 0 {
            if let Some(mut f) = conn.take() {
                let _ = write_line(&mut f, 0, 0, snap.seq);
            }
            last_seq = snap.seq;
            // Sleep until a new session starts.
            let mut st = r.state.lock().unwrap();
            while st.phase == 0 {
                st = r.cv.wait(st).unwrap();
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
                    let st = r.state.lock().unwrap();
                    let _ = r.cv.wait_timeout(st, Duration::from_millis(250)).unwrap();
                    continue;
                }
            }
        }

        if snap.seq != last_seq {
            let ok = conn
                .as_mut()
                .map(|f| write_line(f, snap.phase, snap.pid, snap.seq))
                .unwrap_or(false);
            if ok {
                last_seq = snap.seq;
            } else {
                conn = None;
                last_seq = u64::MAX;
                let st = r.state.lock().unwrap();
                let _ = r.cv.wait_timeout(st, Duration::from_millis(200)).unwrap();
            }
        } else {
            let st = r.state.lock().unwrap();
            let _ = r.cv.wait_timeout(st, Duration::from_millis(500)).unwrap();
        }
    }
}

#[allow(dead_code)]
fn _assert_handle(_: HANDLE) {
    cam_log("handle marker");
}
