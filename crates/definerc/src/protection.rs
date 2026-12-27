//! Native, PowerShell-free installation and removal of the device MFT.
//!
//! The UI's install/uninstall buttons elevate this executable once (UAC) and
//! call `install()` / `uninstall()` directly through Win32. No script host is
//! started, so third-party security software that blocks hidden PowerShell
//! cannot break the buttons. The PowerShell scripts in `scripts/` remain for
//! manual use from an administrator terminal.

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, MAX_PATH};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW,
    SetNamedSecurityInfoW, TRUSTEE_IS_GROUP, TRUSTEE_IS_SID, TRUSTEE_W,
};
use windows::Win32::Security::{
    ACE_FLAGS, CreateWellKnownSid, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    WinBuiltinUsersSid, WinLocalServiceSid,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE,
    KEY_SET_VALUE, KEY_WOW64_64KEY, REG_MULTI_SZ, REG_OPEN_CREATE_OPTIONS, REG_SZ, REG_VALUE_TYPE,
    RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

use crate::updater;

const CLSID: &str = "{20195221-D3E8-4105-9AAB-877ABFEF000E}";
const IFACE_CLASS: &str = "{e5323777-f976-4f5b-9b55-b94699c46e44}";
const FRIENDLY: &str = "DefinerC Camera Guard";
const CHAIN: &str = "CameraDeviceMftCLSIDChain";
const LEGACY: &str = "CameraDeviceMftClsid";
const THREADING: &str = "ThreadingModel";

fn log(message: &str) {
    updater::log(&format!("[protection] {message}"));
}

fn err(message: impl Into<String>) -> String {
    message.into()
}

fn data_dir() -> PathBuf {
    PathBuf::from(r"C:\ProgramData\DefinerC")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

impl RegKey {
    fn open(root: HKEY, path: &str, write: bool) -> Option<Self> {
        let mut access = KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS;
        if write {
            access |= KEY_SET_VALUE | KEY_CREATE_SUB_KEY;
        }
        let name = wide(path);
        let mut out = HKEY::default();
        unsafe {
            let result = RegOpenKeyExW(
                root,
                PCWSTR(name.as_ptr()),
                Some(0),
                access | KEY_WOW64_64KEY,
                &mut out,
            );
            (result == ERROR_SUCCESS).then_some(Self(out))
        }
    }

    fn create(root: HKEY, path: &str) -> Option<Self> {
        let name = wide(path);
        let mut out = HKEY::default();
        unsafe {
            let result = RegCreateKeyExW(
                root,
                PCWSTR(name.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPEN_CREATE_OPTIONS(0),
                KEY_SET_VALUE | KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS | KEY_WOW64_64KEY,
                None,
                &mut out,
                None,
            );
            (result == ERROR_SUCCESS).then_some(Self(out))
        }
    }

    fn subkeys(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut index = 0u32;
        loop {
            let mut buf = [0u16; MAX_PATH as usize];
            let mut len = buf.len() as u32;
            unsafe {
                let result = RegEnumKeyExW(
                    self.0,
                    index,
                    Some(windows::core::PWSTR(buf.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                );
                if result != ERROR_SUCCESS {
                    break;
                }
                out.push(String::from_utf16_lossy(&buf[..len as usize]));
            }
            index += 1;
        }
        out
    }

    fn raw(&self, name: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
        let key_name = wide(name);
        let mut kind = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        unsafe {
            if RegQueryValueExW(
                self.0,
                PCWSTR(key_name.as_ptr()),
                None,
                Some(&mut kind),
                None,
                Some(&mut len),
            ) != ERROR_SUCCESS
                || len == 0
            {
                return None;
            }
            let mut buf = vec![0u8; len as usize];
            if RegQueryValueExW(
                self.0,
                PCWSTR(key_name.as_ptr()),
                None,
                Some(&mut kind),
                Some(buf.as_mut_ptr()),
                Some(&mut len),
            ) == ERROR_SUCCESS
            {
                buf.truncate(len as usize);
                return Some((kind, buf));
            }
        }
        None
    }

    fn string(&self, name: &str) -> Option<String> {
        let (kind, buf) = self.raw(name)?;
        if kind != REG_SZ && kind != REG_MULTI_SZ {
            return None;
        }
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Some(String::from_utf16_lossy(&units).trim_end_matches('\0').to_string())
    }

    fn multi_string(&self, name: &str) -> Option<(REG_VALUE_TYPE, Vec<String>)> {
        let (kind, buf) = self.raw(name)?;
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let values = units
            .split(|&u| u == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        Some((kind, values))
    }

    fn set_string(&self, name: &str, value: &str) -> Result<(), String> {
        let key_name = wide(name);
        let bytes: Vec<u8> = wide(value)
            .iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        unsafe {
            let result = RegSetValueExW(
                self.0,
                PCWSTR(key_name.as_ptr()),
                None,
                REG_SZ,
                Some(bytes.as_slice()),
            );
            (result == ERROR_SUCCESS).then_some(()).ok_or_else(|| err("RegSetValueExW failed"))
        }
    }

    fn set_multi_string(&self, name: &str, values: &[String]) -> Result<(), String> {
        let key_name = wide(name);
        let mut units: Vec<u16> = Vec::new();
        for value in values {
            units.extend(value.encode_utf16());
            units.push(0);
        }
        units.push(0);
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        unsafe {
            let result = RegSetValueExW(
                self.0,
                PCWSTR(key_name.as_ptr()),
                None,
                REG_MULTI_SZ,
                Some(bytes.as_slice()),
            );
            (result == ERROR_SUCCESS).then_some(()).ok_or_else(|| err("RegSetValueExW failed"))
        }
    }

    fn delete_value(&self, name: &str) {
        let key_name = wide(name);
        unsafe {
            let _ = RegDeleteValueW(self.0, PCWSTR(key_name.as_ptr()));
        }
    }

    fn delete_tree(&self, name: &str) {
        let key_name = wide(name);
        unsafe {
            let _ = RegDeleteTreeW(self.0, PCWSTR(key_name.as_ptr()));
        }
    }
}

fn class_root() -> String {
    format!(r"SYSTEM\CurrentControlSet\Control\DeviceClasses\{IFACE_CLASS}")
}

/// Reads the current chain from a device's Device Parameters key.
fn read_chain(key: &RegKey) -> (REG_VALUE_TYPE, Vec<String>) {
    // (type, values)
    if let Some((kind, values)) = key.multi_string(CHAIN) {
        return (kind, values);
    }
    if let Some(value) = key.string(CHAIN) {
        return (REG_SZ, vec![value]);
    }
    if let Some(value) = key.string(LEGACY) {
        return (REG_SZ, vec![value]);
    }
    (REG_MULTI_SZ, Vec::new())
}

/// Derives the device instance ID from a device-interface name such as
/// `##?#USB#VID_1BCF&PID_2087&MI_00#...#{e5323777-...}`.
fn instance_from_interface(interface: &str) -> Option<String> {
    let body = interface.strip_prefix("##?#")?;
    let end = body.find("#{")?;
    let parts: Vec<&str> = body[..end].split('#').collect();
    if parts.len() < 2 {
        return None;
    }
    Some(parts.join("\\"))
}

fn software_key_for_instance(instance: &str) -> String {
    let sub = format!(r"SYSTEM\CurrentControlSet\Enum\{instance}");
    let driver = RegKey::open(HKEY_LOCAL_MACHINE, &sub, false)
        .and_then(|k| k.string("Driver"))
        .unwrap_or_default();
    if driver.is_empty() {
        String::new()
    } else {
        format!(r"SYSTEM\CurrentControlSet\Control\Class\{driver}")
    }
}

fn all_software_keys() -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(root) = RegKey::open(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Class", false) {
        for sub in root.subkeys() {
            if sub.len() > 2
                && sub.starts_with('{')
                && sub.contains("\\")
                && sub[sub.find('\\').unwrap() + 1..]
                    .chars()
                    .all(|c| c.is_ascii_digit())
            {
                keys.push(format!(r"SYSTEM\CurrentControlSet\Control\Class\{sub}"));
            }
        }
    }
    keys
}

fn register_com(dll: &Path, software_keys: &[String]) -> Result<(), String> {
    let dll_str = dll.to_string_lossy().to_string();
    let global = format!(r"SOFTWARE\Classes\CLSID\{CLSID}");
    let class = RegKey::create(HKEY_LOCAL_MACHINE, &global).ok_or("create global CLSID key")?;
    class.set_string("", FRIENDLY)?;
    drop(class);
    let inproc = RegKey::create(HKEY_LOCAL_MACHINE, &format!(r"{global}\InprocServer32"))
        .ok_or("create global InprocServer32")?;
    inproc.set_string("", &dll_str)?;
    inproc.set_string(THREADING, "Both")?;
    drop(inproc);
    for software in software_keys {
        let path = format!(r"{software}\Classes\CLSID\{CLSID}\InprocServer32");
        if let Some(key) = RegKey::create(HKEY_LOCAL_MACHINE, &path) {
            let _ = key.set_string("", &dll_str);
            let _ = key.set_string(THREADING, "Both");
        }
    }
    Ok(())
}

fn grant_data_acl(dir: &Path) -> Result<(), String> {
    use windows::Win32::Security::ACL;
    let string = dir.to_string_lossy().to_string();
    let name = wide(&string);
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR(std::ptr::null_mut());
        let mut dacl: *mut ACL = std::ptr::null_mut();
        if GetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            &mut sd,
        ) != ERROR_SUCCESS
        {
            return Err("GetNamedSecurityInfoW failed".into());
        }
        let free_sd = HLOCAL(sd.0);
        let make_sid = |kind: windows::Win32::Security::WELL_KNOWN_SID_TYPE| -> Vec<u8> {
            let mut bytes = vec![0u8; 128];
            let mut len = bytes.len() as u32;
            if CreateWellKnownSid(kind, None, Some(PSID(bytes.as_mut_ptr().cast())), &mut len).is_ok() {
                bytes.truncate(len as usize);
                bytes
            } else {
                Vec::new()
            }
        };
        let mut users = make_sid(WinBuiltinUsersSid);
        let mut local_service = make_sid(WinLocalServiceSid);
        if users.is_empty() || local_service.is_empty() {
            let _ = windows::Win32::Foundation::LocalFree(Some(free_sd));
            return Err("CreateWellKnownSid failed".into());
        }
        let inheritance = ACE_FLAGS(0x0001_0003); // CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
        let entries = [
            EXPLICIT_ACCESS_W {
                grfAccessPermissions: 0x001F_01FF,
                grfAccessMode: SET_ACCESS,
                grfInheritance: inheritance,
                Trustee: TRUSTEE_W {
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_GROUP,
                    ptstrName: windows::core::PWSTR(users.as_mut_ptr().cast()),
                    ..Default::default()
                },
            },
            EXPLICIT_ACCESS_W {
                grfAccessPermissions: 0x0012_0089,
                grfAccessMode: SET_ACCESS,
                grfInheritance: inheritance,
                Trustee: TRUSTEE_W {
                    TrusteeForm: TRUSTEE_IS_SID,
                    TrusteeType: TRUSTEE_IS_GROUP,
                    ptstrName: windows::core::PWSTR(local_service.as_mut_ptr().cast()),
                    ..Default::default()
                },
            },
        ];
        let mut new_dacl: *mut ACL = std::ptr::null_mut();
        let rc = SetEntriesInAclW(Some(&entries), Some(dacl as *const _), &mut new_dacl);
        if rc != ERROR_SUCCESS {
            let _ = windows::Win32::Foundation::LocalFree(Some(free_sd));
            return Err("SetEntriesInAclW failed".into());
        }
        let rc = SetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            Some(new_dacl as *const _),
        );
        let _ = windows::Win32::Foundation::LocalFree(Some(HLOCAL(new_dacl as *mut c_void)));
        let _ = windows::Win32::Foundation::LocalFree(Some(free_sd));
        (rc == ERROR_SUCCESS).then_some(()).ok_or_else(|| err("SetNamedSecurityInfoW failed"))
    }
}

fn verify_dll(dll: &Path) -> Result<(), String> {
    use windows::Win32::Foundation::FreeLibrary;
    if !dll.is_file() {
        return Err(format!("DLL not found: {}", dll.display()));
    }
    let path = HSTRING::from(dll);
    unsafe {
        let module = LoadLibraryW(PCWSTR(path.as_ptr())).map_err(|e| e.to_string())?;
        let ping = GetProcAddress(module, windows::core::PCSTR(b"DefinerCDmftPing\0".as_ptr()));
        let ok = ping
            .map(|fn_ptr| {
                let f: extern "system" fn() -> u32 = std::mem::transmute(fn_ptr);
                (f() & 0xFFFF_0000) == 0x5045_0000
            })
            .unwrap_or(false);
        let _ = FreeLibrary(module);
        if !ok {
            return Err("DLL does not export DefinerCDmftPing".into());
        }
    }
    Ok(())
}

fn write_backup(records: &[(String, String, String, bool, REG_VALUE_TYPE, Vec<String>)], dll: &Path) {
    let backup = data_dir().join("dmft-install.json");
    if backup.exists() {
        return;
    }
    let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut devices = String::new();
    for (i, (device, instance, interface, had_chain, kind, values)) in records.iter().enumerate() {
        if i > 0 {
            devices.push(',');
        }
        let chain = values
            .iter()
            .map(|v| format!("\"{}\"", escape(v)))
            .collect::<Vec<_>>()
            .join(", ");
        devices.push_str(&format!(
            "{{\"device\": \"{}\", \"instance\": \"{}\", \"service\": \"\", \"softwareKey\": \"\", \"interface\": \"{}\", \"hadChain\": {}, \"chainKind\": \"{}\", \"chainValue\": [{}]}}",
            escape(device),
            escape(instance),
            escape(interface),
            had_chain,
            if *kind == REG_SZ { "String" } else { "MultiString" },
            chain
        ));
    }
    let text = format!(
        "{{\n  \"version\": 1,\n  \"clsid\": \"{CLSID}\",\n  \"dll\": \"{}\",\n  \"devices\": [{devices}]\n}}\n",
        escape(&dll.to_string_lossy())
    );
    let _ = fs::write(backup, text);
}

/// Elevates this executable and installs the device MFT. No PowerShell.
pub fn install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let install_dir = exe.parent().ok_or("no install dir")?;
    let src = install_dir.join("dist").join("dmft").join("definerc_dmft.dll");
    verify_dll(&src)?;

    let data = data_dir();
    fs::create_dir_all(&data).map_err(|e| e.to_string())?;
    let dest = data.join("definerc_dmft.dll");
    updater::copy_with_fallback(&src, &dest)?;
    let _ = grant_data_acl(&data);

    let mut records: Vec<(String, String, String, bool, REG_VALUE_TYPE, Vec<String>)> = Vec::new();
    let mut software_keys: Vec<String> = Vec::new();
    let class = format!(r"{}\{}", class_root(), "");
    if let Some(root) = RegKey::open(HKEY_LOCAL_MACHINE, class.trim_end_matches('\\'), false) {
        for interface in root.subkeys() {
            let params_path = format!(r"{}\{}\#GLOBAL\Device Parameters", class_root(), interface);
            let Some(params) = RegKey::create(HKEY_LOCAL_MACHINE, &params_path) else {
                continue;
            };
            let (kind, chain) = read_chain(&params);
            let restore: Vec<String> = chain.iter().filter(|c| *c != CLSID).cloned().collect();
            let had_chain = !restore.is_empty();
            if let Some(instance) = instance_from_interface(&interface) {
                let sw = software_key_for_instance(&instance);
                if !sw.is_empty() && !software_keys.contains(&sw) {
                    software_keys.push(sw);
                }
                records.push((instance.clone(), instance, interface.clone(), had_chain, kind, restore.clone()));
            } else {
                records.push((interface.clone(), String::new(), interface.clone(), had_chain, kind, restore.clone()));
            }
            if chain.iter().any(|c| c == CLSID) {
                log(&format!("keep {interface}"));
                continue;
            }
            let mut updated = restore;
            updated.push(CLSID.to_string());
            if updated.len() > 4 {
                log(&format!("skip {interface}: chain full"));
                continue;
            }
            params.set_multi_string(CHAIN, &updated)?;
            params.delete_value(LEGACY);
            log(&format!("chain {interface} -> {}", updated.join(" -> ")));
        }
    } else {
        return Err(format!("device class {} not found", class_root()));
    }
    if records.is_empty() {
        return Err("no camera device interface found".into());
    }
    register_com(&dest, &software_keys)?;
    write_backup(&records, &dest);
    updater::stop_frame_server();
    log("protection installed");
    Ok(())
}

fn remove_clsid_from_chain(key: &RegKey, value_name: &str) -> bool {
    let Some((_kind, chain)) = key.multi_string(value_name) else {
        return false;
    };
    if !chain.iter().any(|c| c == CLSID) {
        return false;
    }
    let rest: Vec<String> = chain
        .into_iter()
        .filter(|c| c != CLSID && !c.trim().is_empty())
        .collect();
    if rest.is_empty() {
        key.delete_value(CHAIN);
        key.delete_value(LEGACY);
    } else {
        let _ = key.set_multi_string(CHAIN, &rest);
        if value_name != CHAIN {
            key.delete_value(value_name);
        }
    }
    true
}

/// Elevates this executable and removes the device MFT. No PowerShell.
pub fn uninstall() -> Result<(), String> {
    let mut software_keys = Vec::new();
    let mut restored = 0usize;

    if let Some(root) = RegKey::open(HKEY_LOCAL_MACHINE, &class_root(), false) {
        for interface in root.subkeys() {
            let path = format!(r"{}\{}\#GLOBAL\Device Parameters", class_root(), interface);
            let Some(params) = RegKey::open(HKEY_LOCAL_MACHINE, &path, true) else {
                continue;
            };
            let a = remove_clsid_from_chain(&params, CHAIN);
            let b = remove_clsid_from_chain(&params, LEGACY);
            if a || b {
                restored += 1;
                if let Some(instance) = instance_from_interface(&interface) {
                    let sw = software_key_for_instance(&instance);
                    if !sw.is_empty() && !software_keys.contains(&sw) {
                        software_keys.push(sw);
                    }
                }
            }
        }
    }
    for sw in all_software_keys() {
        if !software_keys.contains(&sw) {
            software_keys.push(sw);
        }
    }
    for sw in &software_keys {
        let parent = format!(r"{sw}\Classes\CLSID");
        if let Some(key) = RegKey::open(HKEY_LOCAL_MACHINE, &parent, true) {
            key.delete_tree(CLSID);
        }
    }
    let global = format!(r"SOFTWARE\Classes\CLSID");
    let deployed = data_dir().join("definerc_dmft.dll");
    let registered = RegKey::open(
        HKEY_LOCAL_MACHINE,
        &format!(r"{global}\{CLSID}\InprocServer32"),
        false,
    )
    .and_then(|k| k.string(""))
    .unwrap_or_default();
    if let Some(key) = RegKey::open(HKEY_LOCAL_MACHINE, &global, true) {
        key.delete_tree(CLSID);
    }
    if deployed.is_file() && (registered.is_empty() || registered.eq_ignore_ascii_case(&deployed.to_string_lossy())) {
        let aside = deployed.with_extension(format!(
            "dll.removed-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ));
        let _ = fs::rename(&deployed, &aside);
    }
    let backup = data_dir().join("dmft-install.json");
    if backup.is_file() {
        let aside = backup.with_extension(format!(
            "json.removed-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        ));
        let _ = fs::rename(&backup, &aside);
    }
    updater::stop_frame_server();
    log(&format!("protection removed ({restored} camera(s) restored)"));
    Ok(())
}
