//! What is installed on this PC, read from the registry and the file system.
//!
//! Nothing here changes anything, so it needs no administrator rights and can
//! run on a worker thread.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use definerc_core::config::Settings;
use definerc_core::sys::wide;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
    CM_Get_Device_Interface_PropertyW, CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_FriendlyName, DEVPKEY_NAME, DEVPROP_TYPE_STRING, DEVPROPTYPE,
};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ,
};

/// The device MFT's class. The same value as in `definerc-dmft` and in the
/// installer scripts.
pub const DMFT_CLSID: &str = "{20195221-D3E8-4105-9AAB-877ABFEF000E}";

/// KSCATEGORY_VIDEO_CAMERA: the device interface class every camera registers.
const VIDEO_CAMERA_CLASS: GUID = GUID::from_u128(0xe5323777_f976_4f5b_9b55_b94699c46e44);

const CLASS_KEY: &str = r"SYSTEM\CurrentControlSet\Control\DeviceClasses\{e5323777-f976-4f5b-9b55-b94699c46e44}";

/// CR_SUCCESS from cfgmgr32.
const CR_SUCCESS: u32 = 0;
/// CR_BUFFER_SMALL from cfgmgr32.
const CR_BUFFER_SMALL: u32 = 0x1a;

pub struct Camera {
    pub name: String,
    /// Device interface symbolic link, used to open the live preview.
    pub link: String,
    /// Whether the device MFT is in this camera's chain.
    pub protected: bool,
    /// The chain as registered, for the detail line.
    pub chain: Vec<String>,
}

pub struct Snapshot {
    pub cameras: Vec<Camera>,
    /// Where the COM class of the device MFT is registered from, if it is.
    pub registered_dll: Option<String>,
    /// The pause switch is on: frames pass through untouched.
    pub paused: bool,
    /// The installer scripts were found.
    pub scripts_found: bool,
}

impl Snapshot {
    pub fn protected_count(&self) -> usize {
        self.cameras.iter().filter(|camera| camera.protected).count()
    }

    /// The hook is registered, but not for every camera that is present now (one
    /// was plugged in after installing, or it uses a vendor driver).
    pub fn is_partial(&self) -> bool {
        self.registered_dll.is_some() && !self.cameras.is_empty() && self.protected_count() != self.cameras.len()
    }
}

/// Symbolic links of the cameras present now, in the form
/// `\\?\usb#vid_...&pid_...#{e5323777-...}`.
fn camera_links() -> Vec<String> {
    let mut length = 0u32;
    let size = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut length,
            &VIDEO_CAMERA_CLASS,
            PCWSTR::null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if size.0 != CR_SUCCESS || length == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; length as usize];
    let got = unsafe {
        CM_Get_Device_Interface_ListW(
            &VIDEO_CAMERA_CLASS,
            PCWSTR::null(),
            &mut buffer,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if got.0 != CR_SUCCESS {
        return Vec::new();
    }
    buffer
        .split(|&c| c == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf16_lossy(part))
        .collect()
}

/// The name the camera shows under in Settings, or a short form of its link.
fn camera_name(link: &str) -> String {
    let wide_link = wide(link);
    for key in [&DEVPKEY_Device_FriendlyName, &DEVPKEY_NAME] {
        let mut kind = DEVPROPTYPE(0);
        let mut size = 0u32;
        let probe = unsafe {
            CM_Get_Device_Interface_PropertyW(
                PCWSTR(wide_link.as_ptr()),
                key,
                &mut kind,
                None,
                &mut size,
                0,
            )
        };
        if probe.0 != CR_BUFFER_SMALL || size < 2 {
            continue;
        }
        let mut buffer = vec![0u8; size as usize];
        let got = unsafe {
            CM_Get_Device_Interface_PropertyW(
                PCWSTR(wide_link.as_ptr()),
                key,
                &mut kind,
                Some(buffer.as_mut_ptr()),
                &mut size,
                0,
            )
        };
        if got.0 == CR_SUCCESS && kind == DEVPROP_TYPE_STRING {
            let units: Vec<u16> = buffer
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let text = units.split(|&c| c == 0).next().unwrap_or(&[]);
            if !text.is_empty() {
                return String::from_utf16_lossy(text);
            }
        }
    }
    link.rsplit('#').next().unwrap_or(link).to_string()
}

/// Reads a REG_MULTI_SZ into its strings (the empty ones left out).
fn multi_string(subkey: &str, value: &str) -> Option<Vec<String>> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut size = 0u32;
    let wide_subkey = wide(subkey);
    let wide_value = wide(value);
    let probe = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_subkey.as_ptr()),
            PCWSTR(wide_value.as_ptr()),
            RRF_RT_REG_MULTI_SZ,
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
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_subkey.as_ptr()),
            PCWSTR(wide_value.as_ptr()),
            RRF_RT_REG_MULTI_SZ,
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
    let strings = units
        .split(|&c| c == 0)
        .map(String::from_utf16_lossy)
        .filter(|s| !s.trim().is_empty())
        .collect();
    Some(strings)
}

/// Reads a REG_SZ (or a key's default string).
fn string_value(subkey: &str, value: Option<&str>) -> Option<String> {
    let wide_subkey = wide(subkey);
    let wide_value = value.map(wide);
    let value_ptr = wide_value.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let mut size = 0u32;
    let probe = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_subkey.as_ptr()),
            value_ptr,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if probe != ERROR_SUCCESS || size < 2 {
        return None;
    }
    let mut bytes = vec![0u8; size as usize];
    let got = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_subkey.as_ptr()),
            value_ptr,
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

/// The registry key of a camera link's device parameters.
fn parameter_key(link: &str) -> String {
    // `\\?\usb#vid_...#{guid}\GLOBAL` becomes `##?#usb#vid_...#{guid}`: the
    // name of the interface's reference key.
    let bare = link.strip_prefix(r"\\?\").unwrap_or(link);
    let bare = match bare.rsplit_once('\\') {
        Some((head, tail)) if tail.eq_ignore_ascii_case("GLOBAL") => head,
        _ => bare,
    };
    format!("{CLASS_KEY}\\##?#{bare}\\#GLOBAL\\Device Parameters")
}

pub fn snapshot() -> Snapshot {
    let mut cameras = Vec::new();
    for link in camera_links() {
        let key = parameter_key(&link);
        let chain = multi_string(&key, "CameraDeviceMftCLSIDChain").unwrap_or_default();
        let protected = chain
            .iter()
            .any(|clsid| clsid.trim().eq_ignore_ascii_case(DMFT_CLSID));
        cameras.push(Camera {
            name: camera_name(&link),
            link,
            protected,
            chain,
        });
    }
    cameras.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Snapshot {
        cameras,
        registered_dll: string_value(
            &format!(r"SOFTWARE\Classes\CLSID\{DMFT_CLSID}\InprocServer32"),
            None,
        ),
        paused: is_paused(),
        scripts_found: script("dmft-install.ps1").is_file(),
    }
}

// ---------------------------------------------------------------------------
// Places
// ---------------------------------------------------------------------------

/// Where the hook keeps its log and switch: `%ProgramData%\DefinerC`.
pub fn data_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(|base| PathBuf::from(base).join("DefinerC"))
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\DefinerC"))
}

/// The pause switch: while this file exists, every frame passes through untouched.
pub fn pause_file() -> PathBuf {
    data_dir().join("dmft.off")
}

pub fn is_paused() -> bool {
    pause_file().exists()
}

/// Turns the pause switch on or off. Needs no administrator rights.
pub fn set_paused(paused: bool) -> Result<(), String> {
    let file = pause_file();
    if paused {
        if file.exists() {
            return Ok(());
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("无法创建 {}: {e}", dir.display()))?;
        }
        std::fs::write(&file, b"paused by the DefinerC app\n")
            .map_err(|e| format!("无法写入 {}: {e}", file.display()))
    } else {
        match std::fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("无法删除 {}: {e}", file.display())),
        }
    }
}

/// The last lines of the hook's log, oldest first.
pub fn log_tail(lines: usize) -> Vec<String> {
    let path = data_dir().join("dmft.log");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].iter().map(|s| s.to_string()).collect()
}

/// The folder holding `scripts\` and `dist\dmft\`: set with
/// `DEFINERC_HOME`, otherwise the first folder from the exe upwards that
/// has the installer script.
pub fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        if let Some(set) = std::env::var_os("DEFINERC_HOME") {
            let set = PathBuf::from(set);
            if set.is_dir() {
                return set;
            }
        }
        let exe = std::env::current_exe().ok();
        let mut dir = exe.as_deref().and_then(Path::parent).map(Path::to_path_buf);
        while let Some(dir_here) = dir {
            if dir_here.join("scripts").join("dmft-install.ps1").is_file() {
                return dir_here;
            }
            dir = dir_here.parent().map(Path::to_path_buf);
        }
        PathBuf::from(".")
    })
}

/// The path of one of the installer scripts in `scripts\`.
pub fn script(name: &str) -> PathBuf {
    home().join("scripts").join(name)
}

/// The device MFT shipped with the app (used for the install pre-check).
pub fn dll_path() -> PathBuf {
    home().join("dist").join("dmft").join("definerc_dmft.dll")
}

/// The copy the installer places in ProgramData (safe for LocalSystem to load
/// even if the app package lives in a long user path).
pub fn installed_dll_path() -> PathBuf {
    data_dir().join("definerc_dmft.dll")
}

/// Loads / saves the shared protection settings.
pub fn load_settings() -> Settings {
    definerc_core::config::load()
}

pub fn save_settings(settings: &Settings) -> Result<(), String> {
    definerc_core::config::save(settings)
}
