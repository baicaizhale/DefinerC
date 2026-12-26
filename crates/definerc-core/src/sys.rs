//! Small helpers shared by the camera pipeline components.

use std::ffi::c_void;

use windows::Win32::Media::MediaFoundation::IMFAttributes;
use windows::Win32::System::Com::CoTaskMemFree;
use windows_core::{Error, GUID, HRESULT, PWSTR};

/// Build a `windows_core::Error` from an HRESULT.
pub const GUID_NULL: GUID = GUID::from_u128(0);

/// Build a `windows_core::Error` from an HRESULT.
pub fn mf_err(hr: HRESULT) -> Error {
    Error::from_hresult(hr)
}

/// NUL-terminated UTF-16 copy of a string, for `PCWSTR` parameters.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `{XXXX-XXXX-...}` formatting, handy for logs and registry values.
pub fn guid_string(g: &GUID) -> String {
    let v = g.to_u128();
    let tail = v & 0xFFFF_FFFF_FFFF;
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:04X}-{:012X}}}",
        (v >> 96) as u32,
        (v >> 80) as u16,
        (v >> 64) as u16,
        (tail >> 48) as u16,
        tail
    )
}

/// Read a string attribute, returning an owned copy and freeing MF's buffer.
pub fn allocated_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut ptr = PWSTR::null();
    let mut len = 0u32;
    unsafe { attrs.GetAllocatedString(key, &mut ptr, &mut len) }.ok()?;
    if ptr.is_null() {
        return None;
    }
    // Length is in characters including the terminating NUL.
    let mut n = len as usize;
    while n > 0 && unsafe { *ptr.0.add(n - 1) } == 0 {
        n -= 1;
    }
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr.0, n) });
    unsafe { CoTaskMemFree(Some(ptr.0 as *const c_void)) };
    Some(s)
}

/// Format an HRESULT for logs (`0x80070057`).
pub fn hr_hex(hr: HRESULT) -> String {
    format!("0x{:08x}", hr.0 as u32)
}
