//! Starting with Windows, hidden in the tray.
//!
//! The Run key of the current user starts the app with `--hidden` after sign-in.
//! It needs no administrator rights, and the value is written on the first start
//! unless the user switched autostart off in the main window.

use std::path::Path;

use definerc_core::sys::wide;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW, HKEY_CURRENT_USER, KEY_SET_VALUE,
    REG_SZ, RRF_RT_REG_SZ,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "DefinerC";
/// Where the user's own choice is kept, so that a later start does not undo it.
const SETTINGS_KEY: &str = r"Software\DefinerC";
const AUTOSTART_OFF: &str = "AutostartOff";
/// Set when the user answered the automatic installation with "No", or
/// removed the protection: a later start must not ask again by itself.
const AUTO_INSTALL_OFF: &str = "AutoInstallOff";

/// What the Run key should start: this exe, hidden in the tray.
pub fn command() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "DefinerC.exe".into());
    format!("\"{exe}\" --hidden")
}

fn run_command() -> Option<String> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut size = 0u32;
    let key = wide(RUN_KEY);
    let name = wide(VALUE_NAME);
    let probe = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if probe != ERROR_SUCCESS || size < 2 {
        return None;
    }
    bytes.resize(size as usize, 0);
    let got = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(bytes.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if got != ERROR_SUCCESS {
        return None;
    }
    let units: Vec<u16> = bytes[..size as usize]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let text = units.split(|&c| c == 0).next().unwrap_or(&[]);
    let text = String::from_utf16_lossy(text);
    (!text.is_empty()).then_some(text)
}

/// Whether Windows starts the app at sign-in.
pub fn enabled() -> bool {
    run_command().is_some()
}

/// The program part of a command line: what is inside the quotes, or up to the
/// first space.
fn program_of(command: &str) -> &str {
    let command = command.trim();
    match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => command.split(' ').next().unwrap_or(command),
    }
}

/// Whether the Run value names this exe (false after the app was moved).
pub fn points_here() -> bool {
    run_command().is_some_and(|command| {
        let path = Path::new(program_of(&command));
        path.is_file()
            && std::env::current_exe().is_ok_and(|exe| same_path(&exe, path))
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

fn user_opt_out(setting: &str) -> bool {
    let mut size = 0u32;
    let key = wide(SETTINGS_KEY);
    let name = wide(setting);
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        ) == ERROR_SUCCESS
    }
}

fn set_opt_out(setting: &str, off: bool) -> Result<(), String> {
    let key = wide(SETTINGS_KEY);
    let name = wide(setting);
    // REG_SZ is UTF-16LE; writing ASCII bytes here would make `user_opt_out`
    // (RRF_RT_REG_SZ) fail to read the value back.
    let value = wide(if off { "yes" } else { "no" });
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            REG_SZ.0,
            Some(value.as_ptr() as *const _),
            (value.len() * 2) as u32,
        )
    };
    if result == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("写入注册表失败 (错误 {})", result.0))
    }
}

/// Registers (or removes) the Run value, remembering the choice.
pub fn set(on: bool) -> Result<(), String> {
    let result = if on {
        let command = command();
        let units: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(wide(RUN_KEY).as_ptr()),
                PCWSTR(wide(VALUE_NAME).as_ptr()),
                REG_SZ.0,
                Some(units.as_ptr() as *const _),
                (units.len() * 2) as u32,
            )
        }
    } else {
        let mut key = Default::default();
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide(RUN_KEY).as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut key,
            )
        };
        if opened != ERROR_SUCCESS {
            ERROR_SUCCESS
        } else {
            let deleted = unsafe { RegDeleteValueW(key, PCWSTR(wide(VALUE_NAME).as_ptr())) };
            unsafe { let _ = windows::Win32::System::Registry::RegCloseKey(key); }
            if deleted == ERROR_FILE_NOT_FOUND { ERROR_SUCCESS } else { deleted }
        }
    };
    if result != ERROR_SUCCESS {
        return Err(format!("写入注册表失败 (错误 {})", result.0));
    }
    set_opt_out(AUTOSTART_OFF, !on)
}

/// Whether a start must not install the protection by itself.
pub fn auto_install_off() -> bool {
    user_opt_out(AUTO_INSTALL_OFF)
}

pub fn set_auto_install_off(off: bool) -> Result<(), String> {
    set_opt_out(AUTO_INSTALL_OFF, off)
}

/// Called at startup: makes sure the app starts with Windows unless the user
/// switched that off, and keeps the Run value pointing at this exe.
pub fn ensure() {
    if user_opt_out(AUTOSTART_OFF) {
        return;
    }
    if !points_here() {
        let _ = set(true);
    }
}
