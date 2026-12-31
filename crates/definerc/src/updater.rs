//! Background update check and self-replacement.
//!
//! The running app downloads the verified release zip described by
//! `manifest.json` and checks its SHA256, with no window or notification.
//! Replacement runs in a detached copy of the same executable
//! (`--apply-update`), so no PowerShell window or extra binary is involved.
//! When the DMFT DLL changed, the worker is launched elevated via a single UAC
//! prompt and deploys the DLL natively through Win32 (no PowerShell at all).

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Parts published by make-release.ps1. Small parts let several connections
/// fetch one package in parallel and keep completed parts on failure.
const PART_SIZE: usize = 3 * 1024 * 1024;
const PART_RETRIES: usize = 3;
const MAX_CONCURRENT_PARTS: usize = 6;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
    SERVICE_CONTROL_STOP, SERVICE_STOP,
};
use windows::Win32::UI::Shell::{SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_CONNECT_TIMEOUT,
    WINHTTP_OPTION_RECEIVE_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS;
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR, w};

pub const DEFAULT_MANIFEST_URL: &str = "https://update.definerc.baicaizhale.cn/manifest.json";

#[derive(Clone, Debug)]
pub struct ReadyUpdate {
    pub version: String,
    pub zip_path: PathBuf,
    pub sha256: String,
    pub dmft_sha256: String,
}

pub fn manifest_url() -> String {
    std::env::var("DEFINERC_UPDATE_URL").unwrap_or_else(|_| DEFAULT_MANIFEST_URL.into())
}

pub fn enabled() -> bool {
    std::env::var("DEFINERC_NO_UPDATE").as_deref() != Ok("1")
}

fn update_dir() -> PathBuf {
    std::env::temp_dir().join("DefinerC-update")
}

pub fn log(message: &str) {
    let path = std::env::temp_dir().join("DefinerC-update.log");
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 128 * 1024 {
        let _ = fs::write(&path, b"");
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{secs}] {}", message.replace('\n', " | "));
    }
}

type HttpHandle = *mut std::ffi::c_void;

struct HttpSession(HttpHandle);

impl Drop for HttpSession {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn parse_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (secure, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err(format!("unsupported update URL: {url}"));
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = if let Some((host, port)) = authority.rsplit_once(':') {
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("invalid port in {url}"))?;
        (host, port)
    } else {
        (authority, if secure { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err(format!("missing host in {url}"));
    }
    let path = if path.is_empty() {
        "/".to_string()
    } else {
        format!("/{path}")
    };
    Ok((secure, host.to_string(), port, path))
}

fn http_get(url: &str, sink: &mut dyn Write) -> Result<(), String> {
    let (secure, host, port, path) = parse_url(url)?;
    unsafe {
        let access = if host == "127.0.0.1" || host == "localhost" {
            WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY
        };
        let session = WinHttpOpen(w!("DefinerC-Updater/0.1"), access, None, None, 0);
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let _session = HttpSession(session);
        let host_w = HSTRING::from(&host);
        let connect = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), port, 0);
        if connect.is_null() {
            return Err("WinHttpConnect failed".into());
        }
        let _connect = HttpSession(connect);
        let path_w = HSTRING::from(&path);
        let request = WinHttpOpenRequest(
            connect,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            None,
            None,
            std::ptr::null(),
            if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) },
        );
        if request.is_null() {
            return Err("WinHttpOpenRequest failed".into());
        }
        let _request = HttpSession(request);
        for option in [WINHTTP_OPTION_CONNECT_TIMEOUT, WINHTTP_OPTION_RECEIVE_TIMEOUT] {
            let timeout = 12_000u32.to_le_bytes();
            let _ = WinHttpSetOption(Some(request as *const std::ffi::c_void), option, Some(&timeout));
        }
        let headers: Vec<u16> = "Cache-Control: no-cache\r\n".encode_utf16().collect();
        WinHttpSendRequest(request, Some(&headers), None, 0, 0, 0)
            .map_err(|e| format!("WinHttpSendRequest: {e}"))?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .map_err(|e| format!("WinHttpReceiveResponse: {e}"))?;
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request, &mut available)
                .map_err(|e| format!("WinHttpQueryDataAvailable: {e}"))?;
            if available == 0 {
                break;
            }
            let mut buffer = vec![0u8; available as usize];
            let mut read = 0u32;
            WinHttpReadData(
                request,
                buffer.as_mut_ptr() as *mut std::ffi::c_void,
                available,
                &mut read,
            )
            .map_err(|e| format!("WinHttpReadData: {e}"))?;
            if read == 0 {
                break;
            }
            sink.write_all(&buffer[..read as usize])
                .map_err(|e| format!("write download: {e}"))?;
        }
    }
    Ok(())
}

fn http_get_retry(url: &str, sink: &mut dyn Write, attempts: usize) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..attempts {
        match http_get(url, sink) {
            Ok(()) => return Ok(()),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn part_cached(path: &Path, index: usize, count: usize, part_size: usize) -> bool {
    let Ok(len) = fs::metadata(path).map(|m| m.len() as usize) else {
        return false;
    };
    if index + 1 == count {
        len > 0 && len <= part_size
    } else {
        len == part_size
    }
}

/// Fetches `count` parts named `00.bin`, `01.bin`, ... from `base_url` with up
/// to six connections, retrying individual parts and keeping successful ones
/// on disk so a later hourly check only downloads what is missing.
fn download_parts(
    base_url: &str,
    parts_dir: &Path,
    zip_path: &Path,
    count: usize,
    part_size: usize,
) -> Result<(), String> {
    if count == 0 {
        return Err("partCount is zero".into());
    }
    fs::create_dir_all(parts_dir).map_err(|e| format!("create parts dir: {e}"))?;
    let next = AtomicUsize::new(0);
    let failures = Mutex::new(Vec::<(usize, String)>::new());
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..MAX_CONCURRENT_PARTS.min(count) {
            workers.push(scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    break;
                }
                let path = parts_dir.join(format!("{index:02}.bin"));
                if part_cached(&path, index, count, part_size) {
                    continue;
                }
                let url = format!("{base_url}/{index:02}.bin");
                let mut buf = Vec::new();
                let result = match http_get_retry(&url, &mut buf, PART_RETRIES) {
                    Ok(()) => {
                        let valid = if index + 1 == count {
                            !buf.is_empty() && buf.len() <= part_size
                        } else {
                            buf.len() == part_size
                        };
                        if valid {
                            fs::write(&path, &buf).map_err(|e| e.to_string())
                        } else {
                            Err(format!("unexpected part size {}", buf.len()))
                        }
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    failures.lock().unwrap().push((index, error));
                }
            }));
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    let errors = failures.into_inner().unwrap();
    if let Some((index, error)) = errors.first() {
        return Err(format!("part {index:02} failed: {error}"));
    }
    let mut out = File::create(zip_path).map_err(|e| format!("create zip: {e}"))?;
    for index in 0..count {
        let data = fs::read(parts_dir.join(format!("{index:02}.bin")))
            .map_err(|e| format!("read part {index:02}: {e}"))?;
        out.write_all(&data)
            .map_err(|e| format!("assemble part {index:02}: {e}"))?;
    }
    out.flush().map_err(|e| format!("flush zip: {e}"))?;
    Ok(())
}

/// Extracts the string value of a top-level JSON key. Manifest files are flat
/// and produced by our own release script, so this avoids extra dependencies.
fn json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let from = json.find(&needle)? + needle.len();
    let rest = json[from..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => return None,
            },
            _ => out.push(c),
        }
    }
    None
}

pub fn version_newer(candidate: &str, current: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse().ok())
            .collect()
    };
    let a = parts(candidate);
    let b = parts(current);
    for i in 0..a.len().max(b.len()) {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        if av != bv {
            return av > bv;
        }
    }
    false
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

fn resolve_zip_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let base = base.trim_end_matches('/');
    let dir = base.rsplit_once('/').map(|(d, _)| d).unwrap_or(base);
    format!("{dir}/{}", rel.trim_start_matches('/'))
}

fn download_single(url: &str, zip_path: &Path) -> Result<(), String> {
    log(&format!("downloading {url}"));
    let mut file = File::create(zip_path).map_err(|e| format!("create zip: {e}"))?;
    if let Err(error) = http_get(url, &mut file) {
        return Err(error);
    }
    file.flush().map_err(|e| format!("flush zip: {e}"))?;
    Ok(())
}

fn save_ready(ready: &ReadyUpdate, path: &Path) -> Result<(), String> {
    let text = format!(
        "{{\n  \"version\": \"{}\",\n  \"zip_path\": \"{}\",\n  \"sha256\": \"{}\",\n  \"dmft_sha256\": \"{}\"\n}}\n",
        ready.version.replace('\\', "\\\\").replace('"', "\\\""),
        ready.zip_path.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""),
        ready.sha256,
        ready.dmft_sha256,
    );
    fs::write(path, text).map_err(|e| format!("write ready marker: {e}"))
}

pub fn load_ready() -> Option<ReadyUpdate> {
    let text = fs::read_to_string(update_dir().join("ready.json")).ok()?;
    let unescape = |s: String| s.replace("\\\\", "\\").replace("\\\"", "\"");
    let zip_path = PathBuf::from(unescape(json_string(&text, "zip_path")?));
    if !zip_path.is_file() {
        return None;
    }
    Some(ReadyUpdate {
        version: json_string(&text, "version").unwrap_or_default(),
        zip_path,
        sha256: json_string(&text, "sha256").unwrap_or_default(),
        dmft_sha256: json_string(&text, "dmft_sha256").unwrap_or_default(),
    })
}

pub fn clear_ready() {
    let _ = fs::remove_file(update_dir().join("ready.json"));
}

/// Downloads the manifest and, when a newer version exists, the zip. All
/// failures stay in `%TEMP%\DefinerC-update.log`. Never shows a window.
pub fn check_and_prepare() -> Result<Option<ReadyUpdate>, String> {
    let base = manifest_url();
    let manifest_url = if base.ends_with("/manifest.json") {
        base.clone()
    } else {
        format!("{}/manifest.json", base.trim_end_matches('/'))
    };
    log(&format!("checking {manifest_url}"));
    let mut manifest_bytes = Vec::new();
    http_get(&manifest_url, &mut manifest_bytes)?;
    let manifest = String::from_utf8_lossy(&manifest_bytes);
    let version = json_string(&manifest, "version").ok_or("manifest has no version")?;
    if !version_newer(&version, env!("CARGO_PKG_VERSION")) {
        log(&format!("up to date (local {}, remote {version})", env!("CARGO_PKG_VERSION")));
        return Ok(None);
    }
    let rel = json_string(&manifest, "zipUrl").ok_or("manifest has no zipUrl")?;
    let sha256 = json_string(&manifest, "sha256").ok_or("manifest has no sha256")?;
    let dmft_sha256 = json_string(&manifest, "dmftSha256").unwrap_or_default();
    if !sha256.is_empty() {
        if let Some(ready) = existing_ready(&version) {
            if ready.sha256.eq_ignore_ascii_case(&sha256) {
                log(&format!("reusing verified update {version}"));
                return Ok(Some(ready));
            }
        }
    }
    let zip_url = resolve_zip_url(&manifest_url, &rel);
    let dir = update_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("create update dir: {e}"))?;
    let zip_path = dir.join(format!("DefinerC-{version}.zip"));
    let parts_dir = dir.join(format!("parts-{version}"));

    let part_dir = json_string(&manifest, "partDir");
    let part_count = json_string(&manifest, "partCount")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let mut part_bases = Vec::new();
    if let Some(primary) = json_string(&manifest, "partBaseUrl") {
        for mirror in primary.split('|') {
            let mirror = mirror.trim().trim_end_matches('/');
            if !mirror.is_empty() {
                part_bases.push(mirror.to_string());
            }
        }
    }
    if let Some(dir_rel) = part_dir {
        part_bases.push(resolve_zip_url(&manifest_url, dir_rel.trim_end_matches('/')));
    }
    let download = if part_count > 0 && !part_bases.is_empty() {
        let mut result = Err("no part source".to_string());
        for base in &part_bases {
            let _ = fs::remove_dir_all(&parts_dir);
            log(&format!("downloading {part_count} parts in parallel from {base}"));
            result = download_parts(base, &parts_dir, &zip_path, part_count, PART_SIZE);
            if result.is_ok() {
                break;
            }
            log(&format!("part source failed: {}", result.as_ref().unwrap_err()));
        }
        if result.is_ok() {
            result
        } else {
            download_single(&zip_url, &zip_path)
        }
    } else {
        download_single(&zip_url, &zip_path)
    };
    if let Err(error) = download {
        let _ = fs::remove_file(&zip_path);
        log(&format!("download failed: {error}"));
        return Err(error);
    }
    let actual = sha256_file(&zip_path)?;
    if !actual.eq_ignore_ascii_case(&sha256) {
        let _ = fs::remove_file(&zip_path);
        let _ = fs::remove_dir_all(&parts_dir);
        return Err(format!("SHA256 mismatch: expected {sha256}, got {actual}"));
    }
    let _ = fs::remove_dir_all(&parts_dir);
    let ready = ReadyUpdate {
        version: version.clone(),
        zip_path,
        sha256,
        dmft_sha256,
    };
    save_ready(&ready, &dir.join("ready.json"))?;
    log(&format!("ready: version {version}, sha256 {actual}"));
    Ok(Some(ready))
}

/// True when applying this update needs one UAC prompt (changed DMFT DLL).
/// UAC is the only system dialog the updater is allowed to show.
pub fn requires_admin(ready: &ReadyUpdate) -> bool {
    dmft_needs_reinstall(&ready.dmft_sha256)
}

fn done_marker() -> PathBuf {
    update_dir().join("done")
}

/// Launches this executable with `runas`: one UAC prompt, hidden, no console
/// and no PowerShell. The elevated worker is `--apply-update-elevated`.
fn start_elevated_worker(exe: &Path, zip: &Path, parent_pid: u32) -> Result<(), String> {
    let dir = exe.parent().unwrap_or(exe);
    let arg = format!("--apply-update-elevated \"{}\" {parent_pid}", zip.display());
    let mut params: Vec<u16> = arg.encode_utf16().chain(std::iter::once(0)).collect();
    let exe_w = HSTRING::from(exe);
    let dir_w = HSTRING::from(dir);
    unsafe {
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(params.as_mut_ptr()),
            lpDirectory: PCWSTR(dir_w.as_ptr()),
            nShow: 0, // SW_HIDE
            ..Default::default()
        };
        ShellExecuteExW(&mut sei).map_err(|e| format!("UAC elevation failed: {e}"))?;
    }
    Ok(())
}

/// If a previous check already downloaded and verified this exact version,
/// reuse it without downloading the zip again.
pub fn existing_ready(version: &str) -> Option<ReadyUpdate> {
    let ready = load_ready()?;
    if ready.version != version || !ready.zip_path.is_file() {
        return None;
    }
    let actual = sha256_file(&ready.zip_path).ok()?;
    actual.eq_ignore_ascii_case(&ready.sha256).then_some(ready)
}

/// Launches a detached copy of this executable to replace the running files.
/// The parent is expected to exit right after this returns.
pub fn start_apply(ready: &ReadyUpdate, parent_pid: u32) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    use std::os::windows::process::CommandExt;
    if requires_admin(ready) {
        // The elevated worker replaces the files and deploys the new DMFT DLL.
        // A non-elevated watcher relaunches the app once the worker is done, so
        // the UI never runs elevated and no extra window is shown.
        let _ = fs::remove_file(done_marker());
        start_elevated_worker(&exe, &ready.zip_path, parent_pid)?;
        let mut watcher = Command::new(&exe);
        watcher
            .arg("--wait-update")
            .arg(parent_pid.to_string())
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        watcher
            .spawn()
            .map_err(|e| format!("spawn update watcher: {e}"))?;
        log(&format!(
            "spawned elevated DMFT updater for {} (parent {parent_pid})",
            ready.version
        ));
        return Ok(());
    }
    let mut cmd = Command::new(&exe);
    cmd.arg("--apply-update")
        .arg(&ready.zip_path)
        .arg(parent_pid.to_string())
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.spawn()
        .map_err(|e| format!("spawn updater: {e}"))?;
    log(&format!("spawned updater for {} (parent {parent_pid})", ready.version));
    Ok(())
}

/// Waits for the elevated worker's completion marker, then relaunches the app
/// hidden from this non-elevated process.
pub fn wait_and_relaunch(parent_pid: u32) -> Result<(), String> {
    let marker = done_marker();
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    while !marker.is_file() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = fs::remove_file(&marker);
    wait_for_parent(parent_pid);
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(&exe);
    cmd.arg("--hidden")
        .creation_flags(0x0800_0000)
        .spawn()
        .map_err(|e| format!("relaunch: {e}"))?;
    log("watcher relaunched app hidden");
    Ok(())
}

pub(crate) fn copy_with_fallback(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    match fs::copy(src, dest) {
        Ok(_) => Ok(()),
        Err(_) if dest.exists() => {
            // Windows allows renaming a running exe or a loaded DLL.
            let aside = dest.with_extension(format!("old.{}", std::process::id()));
            fs::rename(dest, &aside)
                .map_err(|e| format!("rename aside {}: {e}", dest.display()))?;
            fs::copy(src, dest)
                .map_err(|e| format!("copy {}: {e}", dest.display()))
                .map(|_| ())
        }
        Err(e) => Err(format!("copy {}: {e}", dest.display())),
    }
}

fn wait_for_parent(pid: u32) {
    if pid == 0 {
        std::thread::sleep(Duration::from_millis(1500));
        return;
    }
    unsafe {
        match OpenProcess(PROCESS_ACCESS_RIGHTS(SYNCHRONIZE.0), false, pid) {
            Ok(handle) if !handle.is_invalid() => {
                let _ = WaitForSingleObject(handle, 10_000);
                let _ = CloseHandle(handle);
            }
            _ => std::thread::sleep(Duration::from_millis(1500)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn version_comparison() {
        assert!(version_newer("0.2.0", "0.1.0"));
        assert!(version_newer("1.0.0", "0.9.9"));
        assert!(!version_newer("0.1.0", "0.1.0"));
        assert!(!version_newer("0.1.0", "0.2.0"));
    }

    #[test]
    fn manifest_json_fields() {
        let text = r#"{"version":"0.2.0","zipUrl":"packages/DefinerC-0.2.0.zip","sha256":"abc123","dmftSha256":"def456"}"#;
        assert_eq!(json_string(text, "version").as_deref(), Some("0.2.0"));
        assert_eq!(
            json_string(text, "zipUrl").as_deref(),
            Some("packages/DefinerC-0.2.0.zip")
        );
        assert_eq!(json_string(text, "sha256").as_deref(), Some("abc123"));
        assert_eq!(json_string(text, "dmftSha256").as_deref(), Some("def456"));
    }

    #[test]
    fn url_splitting() {
        assert_eq!(
            parse_url("https://update.example.com/manifest.json").unwrap(),
            (true, "update.example.com".into(), 443, "/manifest.json".into())
        );
        assert_eq!(
            parse_url("http://127.0.0.1:8080/packages/a.zip").unwrap(),
            (false, "127.0.0.1".into(), 8080, "/packages/a.zip".into())
        );
    }

    /// Serves an in-memory manifest and zip over loopback, then runs the real
    /// download + SHA256 + ready-marker path without touching the update host.
    #[test]
    fn check_and_prepare_over_loopback() {
        let mut zip_bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut zip_bytes));
            writer
                .start_file("DefinerC.exe", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"fake-update-binary").unwrap();
            writer.finish().unwrap();
        }
        let zip_hash = hex(&Sha256::digest(&zip_bytes));
        let manifest = format!(
            r#"{{"version":"99.0.0","zipUrl":"packages/test.zip","sha256":"{zip_hash}","dmftSha256":""}}"#
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_server = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_server.load(Ordering::Relaxed) {
                    break;
                }
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0
                        || header == "\r\n"
                        || header == "\n"
                    {
                        break;
                    }
                }
                let body = if line.contains("packages/test.zip") {
                    zip_bytes.clone()
                } else {
                    manifest.as_bytes().to_vec()
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let mut stream = stream;
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        std::env::set_var("DEFINERC_UPDATE_URL", format!("http://{addr}/manifest.json"));
        let result = check_and_prepare();
        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();

        let ready = result.expect("check_and_prepare failed").expect("no update found");
        assert_eq!(ready.version, "99.0.0");
        assert_eq!(ready.sha256, zip_hash);
        assert!(ready.zip_path.is_file());
        assert_eq!(sha256_file(&ready.zip_path).unwrap(), zip_hash);
        let _ = fs::remove_file(&ready.zip_path);
        clear_ready();
    }

    /// Serves five parts over loopback, assembles them, then proves a second
    /// run can reuse the cached parts with no server at all.
    #[test]
    fn parallel_parts_download_and_resume() {
        let part_size = 64;
        let parts: Vec<Vec<u8>> = (0..5)
            .map(|i| {
                let len = if i == 4 { 17 } else { part_size };
                (0..len).map(|b| (i * 31 + b) as u8).collect()
            })
            .collect();
        let mut expected = Vec::new();
        for part in &parts {
            expected.extend_from_slice(part);
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_server = std::sync::Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_server.load(Ordering::Relaxed) {
                    break;
                }
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0
                        || header == "\r\n"
                        || header == "\n"
                    {
                        break;
                    }
                }
                let index: usize = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|p| p.rsplit('/').next())
                    .and_then(|name| name.trim_end_matches(".bin").parse().ok())
                    .unwrap_or(0);
                let body = parts.get(index).cloned().unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let mut stream = stream;
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        let dir = std::env::temp_dir().join(format!("DefinerC-part-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let parts_dir = dir.join("parts");
        let zip_path = dir.join("assembled.bin");
        download_parts(&format!("http://{addr}"), &parts_dir, &zip_path, 5, part_size)
            .unwrap();
        assert_eq!(fs::read(&zip_path).unwrap(), expected);

        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(addr);
        let _ = server.join();
        fs::remove_file(&zip_path).unwrap();
        download_parts("http://127.0.0.1:1", &parts_dir, &zip_path, 5, part_size).unwrap();
        assert_eq!(fs::read(&zip_path).unwrap(), expected);
        let _ = fs::remove_dir_all(&dir);
    }
}

fn dmft_needs_reinstall(dmft_sha256: &str) -> bool {
    if dmft_sha256.is_empty() {
        return false;
    }
    let installed = PathBuf::from(r"C:\ProgramData\DefinerC\definerc_dmft.dll");
    sha256_file(&installed)
        .map(|actual| !actual.eq_ignore_ascii_case(dmft_sha256))
        .unwrap_or(true)
}

/// Stops the Camera Frame Server service so it loads the new DMFT DLL on the
/// next camera session. Errors are non-fatal (the DLL takes effect on reboot).
pub(crate) fn stop_frame_server() {
    unsafe {
        if let Ok(manager) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) {
            if let Ok(service) = OpenServiceW(manager, w!("FrameServer"), SERVICE_STOP) {
                let mut status = std::mem::zeroed();
                let _ = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
                let _ = CloseServiceHandle(service);
                log("requested FrameServer stop");
            }
            let _ = CloseServiceHandle(manager);
        }
    }
}

/// Replaces the installed DMFT DLL with the one from the verified update zip.
/// Runs inside the elevated worker; uses Win32 only, so no PowerShell window
/// or security-software script prompt is involved.
fn deploy_dmft(payload: &Path, expected_dmft_sha256: &str) -> Result<(), String> {
    let data = PathBuf::from(r"C:\ProgramData\DefinerC");
    if !data.join("dmft-install.json").is_file() {
        return Err("DMFT backup missing; protection is not installed".into());
    }
    let src = payload.join("dist").join("dmft").join("definerc_dmft.dll");
    if !src.is_file() {
        return Err(format!("update zip has no DLL at {}", src.display()));
    }
    let dest = data.join("definerc_dmft.dll");
    copy_with_fallback(&src, &dest)?;
    let actual = sha256_file(&dest)?;
    if !actual.eq_ignore_ascii_case(expected_dmft_sha256) {
        return Err(format!("deployed DMFT SHA256 mismatch: {actual}"));
    }
    stop_frame_server();
    log("DMFT DLL deployed and verified");
    Ok(())
}

/// Runs inside `--apply-update` or `--apply-update-elevated`: wait for the
/// parent to exit, unpack the verified zip over the current install directory,
/// and optionally deploy the DMFT DLL with elevation.
pub fn apply_update(zip: &Path, parent_pid: u32, elevated: bool) -> Result<(), String> {
    log(&format!("apply_update started: {}", zip.display()));
    wait_for_parent(parent_pid);
    let expected = load_ready()
        .map(|r| r.sha256)
        .unwrap_or_default();
    if !expected.is_empty() {
        let actual = sha256_file(zip)?;
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!("update zip SHA256 changed: {actual}"));
        }
    }
    let dir = update_dir();
    let stage = dir.join("stage");
    if stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    fs::create_dir_all(&stage).map_err(|e| format!("create stage: {e}"))?;
    let file = File::open(zip).map_err(|e| format!("open zip: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("open archive: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("zip entry {i}: {e}"))?;
        let Some(name) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let target = stage.join(&name);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|e| format!("create {}: {e}", target.display()))?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            let mut out = File::create(&target).map_err(|e| format!("create {}: {e}", target.display()))?;
            std::io::copy(&mut entry, &mut out).map_err(|e| format!("extract {}: {e}", name.display()))?;
        }
    }
    let mut payload = stage.clone();
    if !payload.join("DefinerC.exe").is_file() {
        let mut folders = fs::read_dir(&stage).map_err(|e| format!("read stage: {e}"))?.flatten();
        if let Some(inner) = folders.find(|e| e.path().join("DefinerC.exe").is_file()) {
            payload = inner.path();
        } else {
            return Err("update zip has no DefinerC.exe".into());
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let install_dir = exe.parent().ok_or("no install dir")?;
    for entry in fs::read_dir(&payload).map_err(|e| format!("read payload: {e}"))?.flatten() {
        let src = entry.path();
        let dest = install_dir.join(entry.file_name());
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            // Nested trees (scripts\, dist\dmft\) are copied recursively.
            copy_tree(&src, &dest)?;
        } else {
            copy_with_fallback(&src, &dest)?;
        }
    }
    let ready = load_ready();
    if let Some(info) = &ready {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let meta = format!(
            "{{\n  \"version\": \"{}\",\n  \"sha256\": \"{}\",\n  \"installedAt\": \"{}\"\n}}\n",
            info.version, info.sha256, secs
        );
        let _ = fs::write(install_dir.join("version.json"), meta);
    }
    log(&format!("files replaced in {}", install_dir.display()));
    clear_ready();

    if elevated {
        if let Some(info) = &ready {
            if dmft_needs_reinstall(&info.dmft_sha256) {
                if let Err(error) = deploy_dmft(&payload, &info.dmft_sha256) {
                    log(&format!("deploy_dmft failed: {error}"));
                    return Err(error);
                }
            }
        }
        let _ = fs::write(done_marker(), "done\n");
        log("elevated apply_update done");
        return Ok(());
    }

    let new_exe = install_dir.join("DefinerC.exe");
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(&new_exe);
    cmd.arg("--hidden")
        .creation_flags(0x0800_0000)
        .spawn()
        .map_err(|e| format!("relaunch: {e}"))?;
    log("apply_update done");
    Ok(())
}

fn copy_tree(src: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("read {}: {e}", src.display()))?.flatten() {
        let target = dest.join(entry.file_name());
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_tree(&entry.path(), &target)?;
        } else {
            copy_with_fallback(&entry.path(), &target)?;
        }
    }
    Ok(())
}

