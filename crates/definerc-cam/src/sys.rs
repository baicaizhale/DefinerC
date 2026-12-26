//! Small helpers shared by the virtual-camera COM server.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

use windows::Win32::Foundation::ERROR_SET_NOT_FOUND;
use windows_core::{Error, Result, HRESULT};

pub const GUID_NULL: windows_core::GUID = windows_core::GUID::from_u128(0);

pub fn mf_err(hr: HRESULT) -> Error {
    Error::from_hresult(hr)
}

pub fn hresult_from_win32(code: u32) -> HRESULT {
    HRESULT::from_win32(code)
}

/// The standard answer of a KS miniport that does not implement a control.
pub fn ks_not_found() -> Error {
    Error::from_hresult(HRESULT::from_win32(ERROR_SET_NOT_FOUND.0))
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

/// Optional file log for diagnostics while developing / running the harness.
/// Frame Server runs as a service, so by default this only goes to the debugger.
pub fn cam_log(msg: impl AsRef<str>) {
    let msg = msg.as_ref();
    #[cfg(debug_assertions)]
    {
        let wide: Vec<u16> = format!("[DefinerCCam] {msg}\0").encode_utf16().collect();
        unsafe {
            windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(
                windows_core::PCWSTR(wide.as_ptr()),
            );
        }
    }
    if let Ok(path) = std::env::var("DEFINERC_CAM_LOG") {
        if path.trim().is_empty() {
            return;
        }
        let _guard = LOG_LOCK.lock();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = writeln!(f, "[{ts}] {msg}");
        }
    }
}

/// Lets COM interfaces created on one thread be moved to a worker thread.
/// The Media Foundation objects touched here are free-threaded (our media
/// source/stream synchronize all shared state internally).
pub struct SendWrap<T>(pub T);

unsafe impl<T> Send for SendWrap<T> {}

impl<T> SendWrap<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

/// Minimal owned HANDLE wrapper.
pub struct OwnedHandle(pub windows::Win32::Foundation::HANDLE);

unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn result_unit(hr: HRESULT) -> Result<()> {
    hr.ok()
}

/// Build a VT_I8 PROPVARIANT without tripping over the ManuallyDrop union field.
/// Layout on Windows: vt (u16) at offset 0, padding, value union at offset 8.
pub fn propvariant_i64(v: i64) -> windows::Win32::System::Com::StructuredStorage::PROPVARIANT {
    let mut pv: windows::Win32::System::Com::StructuredStorage::PROPVARIANT =
        unsafe { std::mem::zeroed() };
    unsafe {
        let p = (&mut pv as *mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT)
            .cast::<u8>();
        *(p as *mut u16) = windows::Win32::System::Variant::VT_I8.0;
        *(p.add(8) as *mut i64) = v;
    }
    pv
}
