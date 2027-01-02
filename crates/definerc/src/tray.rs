//! The notification-area ("tray") icon: what the app lives in between uses.
//!
//! `Shell_NotifyIconW` needs a window to receive its messages, so a message-only
//! window (never shown anywhere) is created on the UI thread. Twenty left clicks
//! in a row and the menu items hand over to the app through the closure given to
//! [`Tray::new`]; the closure runs on the UI thread, since the window does.

use std::cell::RefCell;
use std::thread;
use std::time::{Duration, Instant};

use definerc_core::sys::wide;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW, HKEY_CURRENT_USER,
    KEY_READ, REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NONE, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, GetCursorPos, GetSystemMetrics, LoadCursorW,
    MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, TrackPopupMenu, HICON, HWND_MESSAGE, IDC_ARROW, LR_DEFAULTCOLOR,
    SM_CXSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DESTROY,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_USER, WNDCLASSEXW,
};

/// The message the shell sends for clicks on the icon.
const TRAY_MESSAGE: u32 = WM_USER + 1;
const ICON_ID: u32 = 1;

const CMD_PAUSE: usize = 2;
const CMD_QUIT: usize = 3;

/// Left clicks on the icon needed to show the main window. No single click or
/// double click opens it, so a passer-by cannot stumble into the settings.
const CLICKS_TO_OPEN: u32 = 20;
/// Scattered clicks longer than this apart do not add up.
const CLICK_RESET: Duration = Duration::from_secs(10);

/// What the user asked for through the icon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Open (or bring back) the main window.
    Open,
    /// Switch the pause: frames pass through untouched while it is on.
    Pause(bool),
    /// End the app.
    Quit,
}

/// The one image of an `.ico` that fits `size` best: the one of that size, else
/// the smallest larger one, else the largest. `CreateIconFromResourceEx` takes
/// a single image, not the file's directory.
fn icon_image(ico: &[u8], size: u32) -> Option<&[u8]> {
    fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    }
    let count = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?) as usize;
    let mut best: Option<(u32, usize, usize)> = None;
    for index in 0..count {
        let entry = 6 + 16 * index;
        // A width of 0 means 256, which is larger than any tray icon needs.
        let width = match *ico.get(entry)? {
            0 => 256,
            width => u32::from(width),
        };
        let (Ok(length), Ok(offset)) = (
            usize::try_from(u32_at(ico, entry + 8)?),
            usize::try_from(u32_at(ico, entry + 12)?),
        ) else {
            continue;
        };
        let end = offset.checked_add(length)?;
        if !ico.get(offset..end).is_some() {
            continue;
        }
        // Smaller is worse than larger: it would be scaled up and look blurry.
        let rank = match width.cmp(&size) {
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1_000 + width,
            std::cmp::Ordering::Less => 2_000 + (size - width),
        };
        if best.is_none_or(|(best_rank, _, _)| rank < best_rank) {
            best = Some((rank, offset, end));
        }
    }
    best.map(|(_, start, end)| &ico[start..end])
}

/// Where Windows 11 keeps, per program, whether its notification-area icon is
/// on the taskbar or only in the hidden overflow.
const ICON_SETTINGS: &str = r"Control Panel\NotifyIconSettings";

/// A new icon goes into the hidden overflow (`^` / "show hidden icons") by
/// default; `IsPromoted = 1` is what pulls it out onto the taskbar. Earlier
/// versions set that to 1, so clear it for our exe once Explorer has made the
/// key (it does that a moment after the icon is first added). Explorer watches
/// the value and moves the icon into the overflow without a restart.
fn hide_in_overflow() {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = exe.to_string_lossy().to_lowercase();
    let root_path = wide(ICON_SETTINGS);
    for attempt in 0..40 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(250));
        }
        let mut root = Default::default();
        // SAFETY: a predefined key, only queried; the subkey is closed below.
        let opened = unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(root_path.as_ptr()), None, KEY_READ, &mut root)
        };
        if opened != ERROR_SUCCESS {
            continue;
        }
        let mut found = None;
        for index in 0..10_000u32 {
            let mut name = [0u16; 256];
            let mut length = name.len() as u32;
            // SAFETY: the buffers are as long as told.
            let listed = unsafe {
                RegEnumKeyExW(
                    root,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut length,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if listed != ERROR_SUCCESS {
                break;
            }
            let name = String::from_utf16_lossy(&name[..length as usize]);
            let path = setting_string(&format!(r"{ICON_SETTINGS}\{name}"));
            if path.is_some_and(|path| path.to_lowercase() == exe) {
                found = Some(name);
                break;
            }
        }
        // SAFETY: the key opened above.
        unsafe { let _ = RegCloseKey(root); }
        if let Some(name) = found {
            let subkey = wide(&format!(r"{ICON_SETTINGS}\{name}"));
            let value = 0u32.to_le_bytes();
            // SAFETY: the value is four bytes, as told.
            unsafe {
                let _ = RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey.as_ptr()),
                    PCWSTR(wide("IsPromoted").as_ptr()),
                    REG_DWORD.0,
                    Some(value.as_ptr() as *const _),
                    value.len() as u32,
                );
            }
            return;
        }
    }
}

/// `ExecutablePath` of one of those settings keys.
fn setting_string(subkey: &str) -> Option<String> {
    let wide_subkey = wide(subkey);
    let value = wide("ExecutablePath");
    let mut size = 0u32;
    // SAFETY: the size is asked first, then the buffer is filled.
    unsafe {
        if RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide_subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        ) != ERROR_SUCCESS
            || size < 2
        {
            return None;
        }
        let mut bytes = vec![0u8; size as usize];
        if RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide_subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(bytes.as_mut_ptr() as *mut _),
            Some(&mut size),
        ) != ERROR_SUCCESS
        {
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
}

struct State {
    nid: NOTIFYICONDATAW,
    icon: HICON,
    taskbar_created: u32,
    /// Consecutive left clicks within `CLICK_RESET`.
    clicks: u32,
    last_click: Option<Instant>,
    /// Taken out while it runs, so that it may touch the tray again.
    handler: Option<Box<dyn FnMut(Action)>>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Calls the app's closure without holding the borrow, so that it may change the
/// tooltip or remove the icon from inside.
fn fire(action: Action) {
    let handler = STATE
        .try_with(|slot| {
            slot.try_borrow_mut()
                .ok()
                .and_then(|mut slot| slot.as_mut().and_then(|state| state.handler.take()))
        })
        .ok()
        .flatten();
    let Some(mut handler) = handler else { return };
    handler(action);
    let _ = STATE.try_with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            if let Some(state) = slot.as_mut() {
                // Only if nothing else was put there in the meantime.
                if state.handler.is_none() {
                    state.handler = Some(handler);
                }
            }
        }
    });
}

/// Shows the menu at the pointer and returns the chosen command.
fn choose(hwnd: HWND) -> usize {
    let menu = match unsafe { CreatePopupMenu() } {
        Ok(menu) if !menu.is_invalid() => menu,
        _ => return 0,
    };
    let paused = crate::status::is_paused();
    let pause = wide(if paused { "恢复保护" } else { "暂停保护" });
    let quit = wide("退出");
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, CMD_PAUSE, PCWSTR(pause.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(quit.as_ptr()));
        // The menu closes when the user clicks elsewhere only if the window is
        // in the foreground while the menu is open.
        let _ = SetForegroundWindow(hwnd);
        let mut point = Default::default();
        let _ = GetCursorPos(&mut point);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        chosen.0.max(0) as usize
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // A panic crossing an `extern "system"` boundary aborts the whole process.
    // Catch any unexpected one here and fall back to the default window proc.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let taskbar_created = STATE
            .try_with(|slot| {
                slot.try_borrow()
                    .ok()
                    .and_then(|slot| slot.as_ref().map(|state| state.taskbar_created))
            })
            .ok()
            .flatten();
        if Some(msg) == taskbar_created {
            // Explorer restarted: every icon was dropped, so add ours again.
            // Take the data out before calling Shell_NotifyIconW: it can send
            // messages back into this window proc synchronously.
            let nid = STATE
                .try_with(|slot| {
                    slot.try_borrow()
                        .ok()
                        .and_then(|slot| slot.as_ref().map(|state| state.nid))
                })
                .ok()
                .flatten();
            if let Some(nid) = nid {
                unsafe { let _ = Shell_NotifyIconW(NIM_ADD, &nid); }
            }
            return LRESULT(0);
        }
        match msg {
            TRAY_MESSAGE => {
                match lparam.0 as u32 {
                    // Double clicks send WM_LBUTTONDBLCLK on top of the second
                    // WM_LBUTTONUP on some shells; ignore them so one physical
                    // click never counts twice.
                    WM_LBUTTONUP => {
                        let now = Instant::now();
                        let reached = STATE
                            .try_with(|slot| {
                                let Ok(mut slot) = slot.try_borrow_mut() else { return false };
                                let Some(state) = slot.as_mut() else { return false };
                                if state
                                    .last_click
                                    .is_some_and(|at| now.duration_since(at) > CLICK_RESET)
                                {
                                    state.clicks = 0;
                                }
                                state.last_click = Some(now);
                                state.clicks += 1;
                                if state.clicks >= CLICKS_TO_OPEN {
                                    state.clicks = 0;
                                    state.last_click = None;
                                    true
                                } else {
                                    false
                                }
                            })
                            .ok()
                            .unwrap_or(false);
                        if reached {
                            fire(Action::Open);
                        }
                    }
                    WM_RBUTTONUP => {
                        // A menu interaction is intentional, not part of the
                        // click sequence.
                        let _ = STATE.try_with(|slot| {
                            if let Ok(mut slot) = slot.try_borrow_mut() {
                                if let Some(state) = slot.as_mut() {
                                    state.clicks = 0;
                                    state.last_click = None;
                                }
                            }
                        });
                        match choose(hwnd) {
                            CMD_PAUSE => fire(Action::Pause(!crate::status::is_paused())),
                            CMD_QUIT => fire(Action::Quit),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                let nid = STATE
                    .try_with(|slot| {
                        slot.try_borrow()
                            .ok()
                            .and_then(|slot| slot.as_ref().map(|state| state.nid))
                    })
                    .ok()
                    .flatten();
                if let Some(nid) = nid {
                    unsafe { let _ = Shell_NotifyIconW(NIM_DELETE, &nid); }
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }))
    .unwrap_or_else(|_| LRESULT(0))
}

/// The handle of the one tray icon. It does nothing when dropped: call `remove`.
pub struct Tray {
    _private: (),
}

impl Tray {
    /// Adds the icon. `icon_bytes` is an `.ico` file; `on_action` runs on the UI
    /// thread.
    pub fn new(
        icon_bytes: &[u8],
        tooltip: &str,
        on_action: Box<dyn FnMut(Action)>,
    ) -> Result<Tray, String> {
        if STATE.with(|slot| slot.borrow().is_some()) {
            return Err("the tray icon already exists".into());
        }
        // Must be created on the thread that pumps messages (the UI thread).
        unsafe {
            let instance = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandle: {e}"))?;
            let class_name = wide("DefinerCTrayWindow");
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            if RegisterClassExW(&class) == 0 {
                return Err(format!("RegisterClassEx: {}", windows::core::Error::from_thread()));
            }
            let title = wide("DefinerC");
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            )
            .map_err(|e| format!("CreateWindowEx: {e}"))?;

            // 0x00030000: the icon format version CreateIconFromResourceEx expects.
            let mut size = GetSystemMetrics(SM_CXSMICON);
            if size <= 0 {
                size = 16;
            }
            let icon = CreateIconFromResourceEx(icon_image(icon_bytes, size as u32).unwrap_or(icon_bytes), true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
                .map_err(|e| format!("the tray icon cannot be read: {e}"))?;

            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: ICON_ID,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: TRAY_MESSAGE,
                hIcon: icon,
                ..Default::default()
            };
            let units: Vec<u16> = tooltip.encode_utf16().take(127).collect();
            nid.szTip[..units.len()].copy_from_slice(&units);

            let taskbar_created = RegisterWindowMessageW(PCWSTR(wide("TaskbarCreated").as_ptr()));
            STATE.with(|slot| {
                *slot.borrow_mut() = Some(State {
                    nid,
                    icon,
                    taskbar_created,
                    clicks: 0,
                    last_click: None,
                    handler: Some(on_action),
                });
            });

            // Right after sign-in Explorer may not be ready to take the icon yet.
            let mut added = false;
            for _ in 0..10 {
                if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                    added = true;
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
            if !added {
                let _ = DestroyWindow(hwnd);
                let _ = DestroyIcon(icon);
                STATE.with(|slot| *slot.borrow_mut() = None);
                return Err("Explorer 没有接受托盘图标".into());
            }
        }
        // This polls the registry until Explorer publishes the icon key; do
        // it off the UI thread so a slow Explorer never freezes the window.
        let _ = thread::Builder::new()
            .name("DefinerC-TrayHide".into())
            .spawn(hide_in_overflow);
        Ok(Tray { _private: () })
    }

    /// Shows a notification next to the icon. Windows draws it in the corner
    /// and never gives it the focus, so nothing the user is doing is disturbed.
    pub fn balloon(&self, title: &str, text: &str) {
        let nid = STATE
            .try_with(|slot| {
                let Ok(mut slot) = slot.try_borrow_mut() else { return None };
                let state = slot.as_mut()?;
                let title: Vec<u16> = title.encode_utf16().take(63).collect();
                let text: Vec<u16> = text.encode_utf16().take(255).collect();
                state.nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_INFO;
                state.nid.szInfoTitle = [0; 64];
                state.nid.szInfoTitle[..title.len()].copy_from_slice(&title);
                state.nid.szInfo = [0; 256];
                state.nid.szInfo[..text.len()].copy_from_slice(&text);
                state.nid.dwInfoFlags = NIIF_NONE;
                Some(state.nid)
            })
            .ok()
            .flatten();
        if let Some(nid) = nid {
            unsafe { let _ = Shell_NotifyIconW(NIM_MODIFY, &nid); }
        }
    }

    /// Removes the icon and its window.
    pub fn remove(&self) {
        // Take the state out first: DestroyWindow sends WM_DESTROY back into
        // window_proc on this same thread, so no RefCell borrow may be held.
        let state = STATE
            .try_with(|slot| slot.try_borrow_mut().ok().and_then(|mut s| s.take()))
            .ok()
            .flatten();
        if let Some(state) = state {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &state.nid);
                let _ = DestroyWindow(state.nid.hWnd);
                let _ = DestroyIcon(state.icon);
            }
        }
    }
}
