#![windows_subsystem = "windows"]

//! DefinerC: a tray application for Windows.
//!
//! * The camera hook (a device MFT) makes every protected camera show black for
//!   a configurable delay at the start of each capture, then optionally blurs
//!   and freeze-limits the live picture. It is installed with a script in
//!   `scripts\` on the first run (one Windows confirmation), and removed when
//!   the user asks for it.
//! * While a program has a camera open, the hook reports over a pipe and the
//!   indicator in the corner of the screen follows it.
//! * The main window lists protected and unprotected cameras, offers a live
//!   preview of the selected one, and exposes the delay / blur / max-FPS
//!   sliders. Settings are shared with the hook through
//!   `%ProgramData%\DefinerC\settings.json`.
//! * The app starts with Windows, hidden in the notification area. A click on
//!   its icon opens the main window.
//!
//! The interface is WinUI 3, through naui.
//!
//! Command line: `--hidden` starts without showing the window (the autostart
//! entry does), `--demo` keeps cycling the indicator for a look at it.

mod autostart;
mod hud;
mod pipe;
mod preview;
mod status;
mod tray;
mod winui_extra;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use naui::{
    Bitmap, Breakpoint, CloseResponse, Length, Orientation, Padding, Painter, Rect, ScrollPolicy,
    Sizing, TextColor, TextStyle,
};
use definerc_core::config::Settings;
use definerc_core::report::{PHASE_BLACKOUT, PHASE_IDLE, PHASE_LIVE};
use definerc_core::sys::wide;
use naui_winui3::IWindowNative;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWNORMAL};

const TRAY_ICON: &[u8] = include_bytes!("../assets/tray.ico");
/// How fast the exclamation mark blinks.
const BLINK: Duration = Duration::from_millis(450);
const PREVIEW_WIDTH: f64 = 280.0;
const PREVIEW_HEIGHT: f64 = 158.0;
/// Minimum touch target height (roughly 9 mm on a 96 DPI screen).
const TOUCH_HEIGHT: f64 = 44.0;

fn touch_sizing() -> Sizing {
    Sizing::new().min_height(TOUCH_HEIGHT)
}

/// Keeps the ScrollViewer exactly at the window's client area in DIP.
///
/// WinUI 3's ScrollViewer has no bounded height when it is placed directly in a
/// window; sizing it from the real client rect (converted from physical pixels
/// with the window's DPI) makes the content scroll instead of resizing the
/// window or clipping off-screen.
fn fit_scroll(scroll: &naui::Scroll, hwnd: Option<HWND>) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

    let Some(hwnd) = hwnd else { return };
    // SAFETY: read-only queries on the window owned by this UI thread.
    unsafe {
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_ok() {
            let dpi = GetDpiForWindow(hwnd);
            let scale = (dpi as f64 / 96.0).max(1.0);
            let width = (rect.right - rect.left) as f64 / scale;
            let height = (rect.bottom - rect.top) as f64 / scale;
            scroll.set_sizing(Sizing::fixed(width, height));
        }
    }
}

fn main() {
    // There is no console, so a panic would otherwise leave no trace.
    std::panic::set_hook(Box::new(|info| report_failure(&format!("panic: {info}"))));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let hidden = args.iter().any(|arg| arg == "--hidden");
    let demo = args.iter().any(|arg| arg == "--demo");
    // DEFINERC_NO_AUTOSTART=1 leaves the Run key alone (for trying a build out).
    if std::env::var_os("DEFINERC_NO_AUTOSTART").is_none() {
        autostart::ensure();
    }

    let settings = naui::Settings::new("DefinerC")
        .app_id("DefinerC.CameraGuard")
        .open_targets(Vec::<naui::OpenTarget>::new());
    if let Err(error) = naui::run(settings, move |ui| build(ui, hidden, demo)) {
        report_failure(&format!("无法启动界面: {error}"));
        std::process::exit(1);
    }
}

/// Appends one line to a hidden background log under `%TEMP%`.
///
/// Nothing here ever shows a window, steals focus, or panics: it is also called
/// from the panic hook and from UI callbacks while a game is in the foreground.
fn log_event(message: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("DefinerC-ui.log");
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Bound the file so long sessions never grow it without limit.
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size > 256 * 1024 {
        let _ = std::fs::write(&path, b"");
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{secs}] {}", message.replace('\n', " | "));
    }
}

/// A hidden start shows nothing, so a failure to start is also written to a file.
fn report_failure(message: &str) {
    eprintln!("DefinerC: {message}");
    log_event(message);
    let path = std::env::temp_dir().join("DefinerC-startup.log");
    let mut text = format!(
        "[{}] {message}\n",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
    if let Ok(old) = std::fs::read_to_string(&path) {
        text.push_str(&old);
    }
    let _ = std::fs::write(path, text);
}

/// Aggregates reports from several hook processes, matching
/// `definerc_core::report::aggregate`: BLACKOUT (1) wins over LIVE (2)
/// wins over IDLE (0). Using `.max()` here would let LIVE hide an active
/// blackout.
fn aggregate_phase(phases: impl Iterator<Item = u8>) -> u8 {
    let mut best = PHASE_IDLE;
    for phase in phases {
        if phase == PHASE_BLACKOUT {
            return PHASE_BLACKOUT;
        }
        best = best.max(phase);
    }
    best
}

/// A single-quoted PowerShell string literal.
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Everything the callbacks share. It lives on the UI thread.
struct App {
    ui: naui::Ui,
    window: naui::Window,
    hwnd: Option<HWND>,
    tray: Option<tray::Tray>,
    hud: hud::Hud,
    /// Notified when an installer script has ended: whether it succeeded.
    done: Option<naui::Sender<Result<(), String>>>,
    /// Notified when the preview thread produced a frame.
    preview_sender: Option<naui::Sender<preview::Frame>>,
    /// Run once a script succeeded (leaving the app after an uninstall).
    after_script: Option<Box<dyn FnOnce(&mut Self)>>,
    /// Whether the main window is on screen.
    visible: bool,

    state_label: naui::Label,
    activity_label: naui::Label,
    detail_label: naui::Label,
    log_label: naui::Label,
    message_label: naui::Label,
    install_button: naui::Button,
    uninstall_button: naui::Button,
    autostart_toggle: naui::Toggle,
    pause_toggle: naui::Toggle,

    delay_slider: naui::Slider,
    blur_slider: naui::Slider,
    fps_slider: naui::Slider,
    delay_label: naui::Label,
    blur_label: naui::Label,
    fps_label: naui::Label,
    suppress_sliders: Rc<Cell<bool>>,
    settings: Settings,

    camera_list: naui::Stack,
    camera_buttons: Vec<(String, naui::Button)>,
    camera_info: HashMap<String, (String, bool)>,
    camera_signature: String,
    /// Shared handles for widgets created on demand (camera buttons); cleared
    /// on quit so that the App is not kept alive by a reference cycle.
    ctx: Option<(Shared, Later)>,
    preview_canvas: naui::Canvas,
    preview_bitmap: Rc<RefCell<Option<Bitmap>>>,
    preview_label: naui::Label,
    preview: Option<preview::Preview>,
    preview_link: Option<String>,

    /// What each client of the pipe reports: (phase, pid).
    clients: HashMap<u64, (u8, u32)>,
    /// The phase shown now.
    phase: u8,
    /// Where the blink is.
    blink_on: bool,
    /// A phase to pretend, for "预览指示器": until when.
    preview_phase: Option<(u8, Instant)>,
    /// `--demo`: the indicator keeps cycling from this moment.
    demo_start: Option<Instant>,
    /// An installer script is running.
    busy: bool,
}

impl App {
    /// The phase to show: BLACKOUT wins over LIVE over IDLE, across all clients
    /// and the indicator preview.
    fn aggregate(&self) -> u8 {
        let mut phases: Vec<u8> = self.clients.values().map(|&(p, _)| p).collect();
        if let Some(preview) = &self.preview_phase {
            if Instant::now() < preview.1 {
                phases.push(preview.0);
            }
        }
        if let Some(start) = self.demo_start {
            // Five seconds of warning, five of the dot, two of nothing.
            match start.elapsed().as_secs() % 12 {
                0..=4 => phases.push(PHASE_BLACKOUT),
                5..=9 => phases.push(PHASE_LIVE),
                _ => {}
            }
        }
        aggregate_phase(phases.into_iter())
    }

    /// Brings the indicator and the texts in line with the current phase.
    fn refresh_indicator(&mut self) {
        self.phase = self.aggregate();
        let look = match self.phase {
            PHASE_BLACKOUT if self.blink_on => Some(hud::Look::Warning),
            PHASE_LIVE => Some(hud::Look::Dot),
            _ => None,
        };
        if let Err(error) = self.hud.show(look) {
            self.show_message(Some(error.to_string()));
        }
        let (text, color) = match self.phase {
            PHASE_BLACKOUT => ("有程序刚刚打开了摄像头：画面暂时是黑的", TextColor::Danger),
            PHASE_LIVE => ("有程序正在使用摄像头", TextColor::Warning),
            _ => ("没有程序在使用摄像头", TextColor::Secondary),
        };
        self.activity_label.set_text(text);
        self.activity_label.set_color(color);
        if let Some(tray) = &self.tray {
            tray.set_tooltip(if self.phase == PHASE_IDLE {
                "DefinerC"
            } else {
                text
            });
        }
        self.refresh_camera_states();
    }

    /// Called on every blink: turns the exclamation mark on and off.
    /// While a script runs, the status is read again now and then.
    fn refresh_if_busy(&mut self) {
        if self.busy {
            self.refresh_status();
        }
    }

    fn blink(&mut self) {
        self.blink_on = !self.blink_on;
        self.refresh_indicator();
    }

    fn on_pipe(&mut self, message: pipe::Message) {
        match message {
            pipe::Message::State { client, phase, pid } => {
                if phase == PHASE_IDLE {
                    self.clients.remove(&client);
                } else {
                    self.clients.insert(client, (phase, pid));
                }
            }
            pipe::Message::Gone(client) => {
                self.clients.remove(&client);
            }
        }
        self.refresh_indicator();
    }

    fn on_tray(&mut self, action: tray::Action) {
        match action {
            tray::Action::Open => self.show_window(),
            tray::Action::Pause(on) => self.set_paused(on),
            tray::Action::Quit => self.quit(),
        }
    }

    fn show_window(&mut self) {
        if let Some(hwnd) = self.hwnd {
            // SAFETY: the handle of a window alive on this thread.
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            }
        }
        self.window.show();
        self.visible = true;
    }

    fn hide_window(&mut self) {
        if let Some(hwnd) = self.hwnd {
            // SAFETY: the handle of a window alive on this thread.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        self.visible = false;
    }

    /// Records an error without stealing focus: the main window stays hidden
    /// unless the user opened it, so testing never interrupts a foreground game.
    fn fail(&mut self, message: String) {
        log_event(&format!("error: {message}"));
        self.show_message(Some(message));
    }

    /// The user asked to end the app.
    fn quit(&mut self) {
        self.ctx = None;
        // Never block the UI thread on a camera read / MFShutdown while exiting.
        self.stop_preview_for_quit();
        if let Some(tray) = self.tray.take() {
            tray.remove();
        }
        self.hud.hide();
        self.hud.close();
        self.ui.quit();
    }

    fn show_message(&self, message: Option<String>) {
        if let Some(text) = &message {
            if !text.is_empty() {
                log_event(text);
            }
        }
        self.message_label.set_text(&message.unwrap_or_default());
    }

    fn set_enabled(&self, enabled: bool) {
        self.install_button.set_enabled(enabled);
        self.uninstall_button.set_enabled(enabled);
    }

    /// Refreshes the sliders from `self.settings` without firing `on_change`.
    fn sync_sliders(&self) {
        self.suppress_sliders.set(true);
        self.delay_slider.set_value(self.settings.delay_ms as f64 / 1000.0);
        self.blur_slider.set_value(self.settings.blur_pct as f64);
        self.fps_slider.set_value(self.settings.max_fps as f64);
        self.suppress_sliders.set(false);
        self.update_setting_labels();
    }

    fn update_setting_labels(&self) {
        self.delay_label.set_text(&format!(
            "延迟打开画面：{:.1} 秒（0–10 秒）",
            self.settings.delay_ms as f64 / 1000.0
        ));
        self.blur_label.set_text(&format!("实时画面高斯模糊：{}%", self.settings.blur_pct));
        let fps_text = if self.settings.max_fps == 0 {
            "最大 FPS：不限（0 = 不限，1–30）".to_string()
        } else {
            format!("最大 FPS：{}（重复上一帧定格）", self.settings.max_fps)
        };
        self.fps_label.set_text(&fps_text);
    }

    fn apply_settings(&mut self, delay_secs: f64, blur_pct: f64, max_fps: f64) {
        let delay_ms = ((delay_secs.clamp(0.0, 10.0) * 2.0).round() as u32) * 500;
        let new = Settings {
            delay_ms,
            blur_pct: blur_pct.round().clamp(0.0, 100.0) as u32,
            max_fps: max_fps.round().clamp(0.0, 30.0) as u32,
        };
        if new == self.settings {
            self.update_setting_labels();
            return;
        }
        self.settings = new;
        if let Err(error) = status::save_settings(&self.settings) {
            self.show_message(Some(error));
        }
        self.update_setting_labels();
    }

    /// Reads what is installed and shows it.
    fn refresh_status(&mut self) {
        let snapshot = status::snapshot();
        let total = snapshot.cameras.len();
        let protected = snapshot.protected_count();
        let (text, color): (String, TextColor) = if snapshot.registered_dll.is_none() {
            ("未安装保护".into(), TextColor::Secondary)
        } else if total == 0 {
            ("已安装（现在没有接入摄像头）".into(), TextColor::Success)
        } else if protected == total {
            (format!("已保护 {total} 个摄像头"), TextColor::Success)
        } else {
            (
                format!("已安装，但 {} 个摄像头未受保护", total - protected),
                TextColor::Warning,
            )
        };
        self.state_label.set_text(&text);
        self.state_label.set_color(color);

        let mut lines = Vec::new();
        for camera in &snapshot.cameras {
            lines.push(format!(
                "{}  {}",
                if camera.protected { "●" } else { "○" },
                camera.name
            ));
        }
        if let Some(dll) = &snapshot.registered_dll {
            lines.push(format!("组件：{dll}"));
        }
        if !snapshot.scripts_found {
            lines.push(format!("找不到安装脚本：{}", status::script("dmft-install.ps1").display()));
        } else if snapshot.registered_dll.is_some() || snapshot.is_partial() {
            let dll = status::dll_path();
            let installed = status::installed_dll_path();
            if !dll.is_file() && !installed.is_file() {
                lines.push(format!("找不到 definerc_dmft.dll：{}", dll.display()));
            }
        }
        self.detail_label.set_text(&lines.join("\n"));

        // Rebuild the camera buttons only when the set of cameras changes.
        let signature = snapshot
            .cameras
            .iter()
            .map(|c| format!("{}|{}|{}", c.link, c.name, c.protected))
            .collect::<Vec<_>>()
            .join("\n");
        if signature != self.camera_signature {
            self.camera_signature = signature;
            self.camera_info = snapshot
                .cameras
                .iter()
                .map(|c| (c.link.clone(), (c.name.clone(), c.protected)))
                .collect();
            self.camera_list.clear();
            self.camera_buttons.clear();
            let ctx = self.ctx.clone();
            for camera in &snapshot.cameras {
                if let Ok(button) = self.ui.button("摄像头") {
                    button.set_sizing(touch_sizing());
                    if let Some((app, later)) = &ctx {
                        let app = Rc::clone(app);
                        let later = Rc::clone(later);
                        let link = camera.link.clone();
                        button.on_click(move || {
                            let link = link.clone();
                            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                                app.select_camera(&link)
                            });
                        });
                    }
                    self.camera_list.append(&button);
                    self.camera_buttons.push((camera.link.clone(), button));
                }
            }
            if self.preview_link.is_none() {
                // Do not auto-open a camera on a status refresh (especially
                // right after installing: FrameServer / DMFT is reloading then).
                self.preview_label.set_text(if self.camera_buttons.is_empty() {
                    "未接入摄像头"
                } else {
                    "点击上方摄像头查看预览"
                });
            }
        }
        self.refresh_camera_states();

        self.autostart_toggle.set_on(autostart::enabled());
        self.pause_toggle.set_on(snapshot.paused);
        self.set_enabled(!self.busy);
        self.install_button
            .set_enabled(!self.busy && (snapshot.registered_dll.is_none() || snapshot.is_partial()));
        self.uninstall_button
            .set_enabled(!self.busy && snapshot.registered_dll.is_some());

        let tail = status::log_tail(12).join("\n");
        self.log_label
            .set_text(if tail.is_empty() { "（还没有记录）" } else { &tail });
    }

    /// Updates each camera button with its protection and live state.
    fn refresh_camera_states(&mut self) {
        let phase = self.phase;
        for (link, button) in &self.camera_buttons {
            let (name, protected) = self
                .camera_info
                .get(link)
                .cloned()
                .unwrap_or_else(|| (link.clone(), false));
            let selected = self.preview_link.as_deref() == Some(link.as_str());
            let state = match phase {
                PHASE_BLACKOUT if protected => "黑屏中",
                PHASE_LIVE if protected => "实时画面",
                _ if protected => "未使用",
                _ => "未受保护",
            };
            button.set_text(&format!(
                "{}{} {} · {}",
                if selected { "▶ " } else { "" },
                if protected { "●" } else { "○" },
                name,
                state
            ));
        }
    }

    /// Starts (or restarts) the live preview of one camera.
    fn select_camera(&mut self, link: &str) {
        if self.preview_link.as_deref() == Some(link) && self.preview.is_some() {
            return;
        }
        self.stop_preview();
        self.preview_link = Some(link.to_string());
        let name = self
            .camera_info
            .get(link)
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| link.to_string());
        self.preview_label.set_text(&format!("正在打开 {name}…"));
        *self.preview_bitmap.borrow_mut() = None;
        self.preview_canvas.redraw();
        if let Some(sender) = self.preview_sender.clone() {
            self.preview = Some(preview::Preview::start(link, sender));
        }
        self.refresh_camera_states();
    }

    fn stop_preview(&mut self) {
        if let Some(mut active) = self.preview.take() {
            active.stop();
        }
        self.clear_preview_ui();
    }

    /// Same as `stop_preview`, but detaches the capture thread instead of
    /// joining it on the UI thread during exit.
    fn stop_preview_for_quit(&mut self) {
        if let Some(mut active) = self.preview.take() {
            active.signal_stop();
        }
        self.clear_preview_ui();
    }

    fn clear_preview_ui(&mut self) {
        self.preview_link = None;
        *self.preview_bitmap.borrow_mut() = None;
        self.preview_canvas.redraw();
        self.preview_label.set_text("未选择预览");
    }

    fn on_preview_frame(&mut self, frame: preview::Frame) {
        match frame {
            preview::Frame::Started => {
                if let Some(link) = &self.preview_link {
                    let (name, protected) = self
                        .camera_info
                        .get(link)
                        .cloned()
                        .unwrap_or_else(|| (link.clone(), false));
                    self.preview_label.set_text(&format!(
                        "实时预览：{}（{}）",
                        name,
                        if protected { "受保护" } else { "未受保护" }
                    ));
                }
            }
            preview::Frame::Image { width, height, rgba } => {
                if let Ok(bitmap) = Bitmap::from_pixels(width, height, &rgba) {
                    *self.preview_bitmap.borrow_mut() = Some(bitmap);
                    self.preview_canvas.redraw();
                }
            }
            preview::Frame::Error(error) => {
                self.preview = None;
                self.preview_link = None;
                *self.preview_bitmap.borrow_mut() = None;
                self.preview_canvas.redraw();
                self.preview_label.set_text(&format!("预览失败：{error}"));
                self.refresh_camera_states();
            }
            preview::Frame::Stopped => {}
        }
    }

    /// Installs the protection: the user's own choice, so a later start may ask
    /// for it again when it is missing.
    fn install(&mut self) {
        let _ = autostart::set_auto_install_off(false);
        self.run_script("dmft-install.ps1", "-Force");
    }

    /// Removes the protection and, when that succeeded, ends the app.
    fn uninstall(&mut self) {
        if self.run_script("dmft-uninstall.ps1", "") {
            self.after_script = Some(Box::new(|app| app.quit()));
        }
    }

    /// Runs one of the scripts in `scripts\` silently as administrator: the
    /// user sees one Windows confirmation and nothing else. What the script
    /// says goes to a file, read when it has ended. Whether it was started.
    fn run_script(&mut self, name: &str, arguments: &str) -> bool {
        let script = status::script(name);
        if !script.is_file() {
            self.fail(format!("找不到 {}", script.display()));
            return false;
        }
        if name.starts_with("dmft-install") && !status::dll_path().is_file() {
            self.fail(format!("找不到 {}", status::dll_path().display()));
            return false;
        }
        let log = std::env::temp_dir().join("DefinerC-script.log");
        let _ = std::fs::remove_file(&log);
        let mut parameters = format!(
            "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -Command \"& {} ",
            ps_quote(&script.display().to_string())
        );
        if !arguments.is_empty() {
            parameters.push_str(arguments);
            parameters.push(' ');
        }
        parameters.push_str(&format!("*> {}\"", ps_quote(&log.display().to_string())));
        let verb = wide("runas");
        let file = wide("powershell.exe");
        let units: Vec<u16> = parameters.encode_utf16().chain(Some(0)).collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(units.as_ptr()),
            nShow: SW_HIDE.0 as i32,
            ..Default::default()
        };
        // SAFETY: the structure is filled in completely.
        if unsafe { ShellExecuteExW(&mut info) }.is_err() {
            let error = windows::core::Error::from_thread();
            // ERROR_CANCELLED: the confirmation was answered with "No".
            let cancelled = error.code().0 as u32 & 0xffff == 1223;
            let text = if cancelled {
                "已取消。".to_string()
            } else {
                format!("无法启动 {name}：{error}")
            };
            // Only a "No" to the automatic installation suppresses future
            // prompts; an actual failure should remain visible and retryable.
            if cancelled && name.starts_with("dmft-install") {
                let _ = autostart::set_auto_install_off(true);
            }
            self.fail(text);
            self.after_script = None;
            return false;
        }
        log_event(&format!("script start: {name} {arguments}"));
        self.busy = true;
        self.set_enabled(false);
        self.show_message(Some("请留意管理员确认窗口。".into()));
        let Some(done) = self.done.clone() else {
            return false;
        };
        // The handle as a plain number: a HANDLE is not `Send`; the process
        // outlives the wait, and the thread closes the handle afterwards.
        let process = info.hProcess.0 as isize;
        let name = name.to_string();
        let _ = std::thread::spawn(move || {
            let process = HANDLE(process as *mut _);
            // SAFETY: a handle received from ShellExecuteExW, closed here.
            let code = unsafe {
                let _ = WaitForSingleObject(process, INFINITE);
                let mut code = 1;
                let _ = GetExitCodeProcess(process, &mut code);
                let _ = CloseHandle(process);
                code
            };
            let result = if code == 0 {
                Ok(())
            } else {
                let output = read_text(&log);
                let lines: Vec<&str> =
                    output.lines().filter(|line| !line.trim().is_empty()).collect();
                let tail = lines[lines.len().saturating_sub(6)..].join("\n");
                Err(format!("{name} 没有完成（退出码 {code}）。{tail}"))
            };
            let _ = done.send(result);
        });
        true
    }

    fn on_script_done(&mut self, result: Result<(), String>) {
        let line = match &result {
            Ok(()) => "script done: ok".to_string(),
            Err(error) => format!("script done: {error}"),
        };
        log_event(&line);
        self.busy = false;
        self.refresh_status();
        match result {
            Ok(()) => self.show_message(None),
            Err(error) => self.fail(error),
        }
        let after = self.after_script.take();
        if let Some(after) = after {
            after(self);
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if let Err(error) = status::set_paused(paused) {
            self.pause_toggle.set_on(!paused);
            self.show_message(Some(error));
            return;
        }
        self.show_message(if paused { Some("已暂停：从下一次打开摄像头起，画面直接放行。".into()) } else { None });
        self.refresh_status();
    }

    fn set_autostart(&mut self, on: bool) {
        if let Err(error) = autostart::set(on) {
            self.autostart_toggle.set_on(!on);
            self.show_message(Some(error));
            return;
        }
        self.show_message(if on { None } else { Some("已关闭开机自启动。".into()) });
    }
}

type Shared = Rc<RefCell<App>>;
/// Callbacks that arrived while one was running.
type Later = Rc<RefCell<Vec<Box<dyn FnOnce()>>>>;

/// Runs `f` on the app. A callback that arrives while another one is running
/// (showing a window pumps messages) is kept, and the next blink runs it.
fn with(app: Shared, later: Later, f: impl FnOnce(&mut App) + 'static) {
    if let Ok(mut state) = app.try_borrow_mut() {
        f(&mut state);
        return;
    }
    later.borrow_mut().push(Box::new(move || f(&mut app.borrow_mut())));
}

/// Runs what was kept. A job must not run inside another callback (that is
/// what the keeping is for), so this stops while one is running; the next
/// blink goes on. The bound keeps a job that keeps queueing from holding the
/// thread.
fn drain(app: &Shared, later: &Later) {
    for _ in 0..500 {
        if app.try_borrow_mut().is_err() {
            break;
        }
        let Some(job) = later.borrow_mut().pop() else {
            break;
        };
        job();
    }
}

/// A script's output: Windows PowerShell writes it as UTF-16, PowerShell 7 as UTF-8.
fn read_text(path: &Path) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Shows the three looks in turn: warning for the configured delay (blinking),
/// the dot for four seconds, then nothing.
fn preview(app: &Shared) {
    let delay = app.borrow().settings.delay_ms.max(500);
    {
        let mut app = app.borrow_mut();
        app.preview_phase = Some((PHASE_BLACKOUT, Instant::now() + Duration::from_millis(delay as u64)));
        app.blink_on = true;
        app.refresh_indicator();
    }
    let tasks = app.borrow().ui.tasks();
    let later = Rc::clone(app);
    tasks.after(Duration::from_millis(delay as u64), move || {
        later.borrow_mut().preview_phase = Some((PHASE_LIVE, Instant::now() + Duration::from_secs(4)));
        later.borrow_mut().refresh_indicator();
    });
}

fn draw_preview(painter: &mut Painter, bitmap: &Rc<RefCell<Option<Bitmap>>>) {
    let (w, h) = (painter.width(), painter.height());
    painter.fill_rect(Rect::new(0.0, 0.0, w, h), naui::Color::rgb(0x20, 0x22, 0x28));
    if let Some(bitmap) = bitmap.borrow().as_ref() {
        painter.draw_image(bitmap, Rect::new(0.0, 0.0, w, h));
    }
}

fn build(ui: &naui::Ui, hidden: bool, demo: bool) -> naui::Result<()> {
    // The main window is hidden rather than closed: the app goes on running in
    // the tray even with no window on screen.
    winui_extra::keep_running_after_last_window();

    let window = ui.window("DefinerC", 760.0, 660.0)?;
    window.set_min_size(360.0, 480.0);
    // A ScrollViewer is what enables mouse-wheel and touch panning on WinUI 3;
    // without it the content simply overflows the window.
    // A `Fill` child of a vertical `Stack` gets a `Star` row, which bounds the
    // ScrollViewer to the window's viewport height; a ScrollViewer placed
    // directly as the window's child instead grows to its content's height and
    // never shows a scrollbar.
    let shell = ui.stack(Orientation::Vertical)?;
    let scroll = ui.scroll()?;
    scroll.set_policy(ScrollPolicy::Never, ScrollPolicy::Auto);
    scroll.set_sizing(Sizing::fill());
    let root = ui.stack(Orientation::Vertical)?;
    root.set_sizing(Sizing::new().width(Length::Fill));
    root.set_padding(Padding::symmetric(16.0, 20.0));
    root.set_spacing(8.0);

    let title = ui.label("DefinerC")?;
    title.set_style(TextStyle::Title);
    let subtitle = ui.label("摄像头防偷拍提醒")?;
    subtitle.set_style(TextStyle::Subtitle);
    subtitle.set_color(TextColor::Secondary);
    let state_label = ui.label("正在检查…")?;
    state_label.set_style(TextStyle::Heading);
    let activity_label = ui.label("")?;
    let detail_label = ui.label("")?;
    detail_label.set_style(TextStyle::Caption);
    detail_label.set_wrap(true);
    detail_label.set_color(TextColor::Secondary);

    // Camera list + live preview.
    let cameras_title = ui.label("摄像头状态与预览")?;
    cameras_title.set_style(TextStyle::Heading);
    let cameras_row = ui.stack(Orientation::Vertical)?;
    cameras_row.set_spacing(12.0);
    // On narrow / portrait touch screens the list and preview stack; on wide
    // screens they sit side by side.
    cameras_row.set_breakpoint(Some(Breakpoint::new(700.0, Orientation::Horizontal)));
    let camera_list = ui.stack(Orientation::Vertical)?;
    camera_list.set_spacing(6.0);
    camera_list.set_sizing(Sizing::new().width(Length::Fill).min_height(160.0).max_width(340.0));
    let preview_column = ui.stack(Orientation::Vertical)?;
    preview_column.set_spacing(4.0);
    let preview_bitmap: Rc<RefCell<Option<Bitmap>>> = Rc::new(RefCell::new(None));
    let preview_canvas = ui.canvas()?;
    preview_canvas.set_sizing(Sizing::fixed(PREVIEW_WIDTH, PREVIEW_HEIGHT));
    let drawn = Rc::clone(&preview_bitmap);
    preview_canvas.on_draw(move |painter| draw_preview(painter, &drawn));
    let preview_label = ui.label("未选择预览")?;
    preview_label.set_style(TextStyle::Caption);
    preview_label.set_color(TextColor::Secondary);
    preview_label.set_wrap(true);
    preview_column.append(&preview_canvas);
    preview_column.append(&preview_label);
    cameras_row.append(&camera_list);
    cameras_row.append(&preview_column);

    // Protection settings.
    let settings_title = ui.label("保护参数（实时生效）")?;
    settings_title.set_style(TextStyle::Heading);
    let delay_label = ui.label("延迟打开画面：5.0 秒（0–10 秒）")?;
    let delay_slider = ui.slider(0.0, 10.0)?;
    delay_slider.set_sizing(touch_sizing());
    let blur_label = ui.label("实时画面高斯模糊：0%")?;
    let blur_slider = ui.slider(0.0, 100.0)?;
    blur_slider.set_sizing(touch_sizing());
    let fps_label = ui.label("最大 FPS：不限（0 = 不限，1–30）")?;
    let fps_slider = ui.slider(0.0, 30.0)?;
    fps_slider.set_sizing(touch_sizing());

    let row = ui.stack(Orientation::Vertical)?;
    row.set_spacing(8.0);
    row.set_breakpoint(Some(Breakpoint::new(520.0, Orientation::Horizontal)));
    let install_button = ui.button("安装保护…")?;
    install_button.set_tooltip(Some("给这台电脑的每个摄像头装上保护（需要管理员确认）"));
    install_button.set_sizing(touch_sizing());
    let uninstall_button = ui.button("卸载保护并退出")?;
    uninstall_button.set_tooltip(Some("移除保护（需要管理员确认），然后关闭 DefinerC"));
    uninstall_button.set_sizing(touch_sizing());
    let refresh_button = ui.button("刷新")?;
    refresh_button.set_sizing(touch_sizing());
    row.append(&install_button);
    row.append(&uninstall_button);
    row.append(&refresh_button);

    let autostart_toggle = ui.toggle("开机自动启动（隐藏在托盘）")?;
    autostart_toggle.set_sizing(touch_sizing());
    let pause_toggle = ui.toggle("暂停保护（画面直接放行）")?;
    pause_toggle.set_sizing(touch_sizing());

    let explain = ui.label(
        "受保护的摄像头在每次打开时先按设定延迟显示纯黑画面，延迟结束后再按高斯模糊百分比和最大 FPS 处理实时画面；\
         屏幕左上角同时闪烁红色感叹号并显示淡红色圆点。预览使用摄像头本身的输出，因此看到的就是其他程序看到的画面。",
    )?;
    explain.set_wrap(true);
    explain.set_style(TextStyle::Caption);
    explain.set_color(TextColor::Secondary);

    let bottom = ui.stack(Orientation::Vertical)?;
    bottom.set_spacing(8.0);
    bottom.set_breakpoint(Some(Breakpoint::new(520.0, Orientation::Horizontal)));
    let preview_button = ui.button("预览指示器")?;
    preview_button.set_sizing(touch_sizing());
    let quit_button = ui.button("退出")?;
    quit_button.set_sizing(touch_sizing());
    bottom.append(&preview_button);
    bottom.append(&quit_button);

    let message_label = ui.label("")?;
    message_label.set_wrap(true);
    message_label.set_color(TextColor::Danger);

    let log_title = ui.label("最近记录")?;
    log_title.set_style(TextStyle::Caption);
    log_title.set_color(TextColor::Secondary);
    let log_label = ui.label("")?;
    log_label.set_style(TextStyle::Caption);
    log_label.set_wrap(true);
    log_label.set_color(TextColor::Secondary);

    root.append(&title);
    root.append(&subtitle);
    root.append(&state_label);
    root.append(&activity_label);
    root.append(&detail_label);
    root.append(&cameras_title);
    root.append(&cameras_row);
    root.append(&settings_title);
    root.append(&delay_label);
    root.append(&delay_slider);
    root.append(&blur_label);
    root.append(&blur_slider);
    root.append(&fps_label);
    root.append(&fps_slider);
    root.append(&row);
    root.append(&autostart_toggle);
    root.append(&pause_toggle);
    root.append(&explain);
    root.append(&message_label);
    root.append(&log_title);
    root.append(&log_label);
    root.append(&bottom);
    scroll.set_child(&root);
    shell.append(&scroll);
    window.set_child(&shell);

    let hud = hud::Hud::new(ui)?;
    let hwnd = window
        .backend()
        .native_window()
        .cast::<IWindowNative>()
        .ok()
        .and_then(|native| {
            // SAFETY: read on the UI thread that owns the window.
            unsafe { native.WindowHandle() }.ok()
        });

    let app = Rc::new(RefCell::new(App {
        ui: ui.clone(),
        window: window.clone(),
        hwnd,
        tray: None,
        hud,
        done: None,
        preview_sender: None,
        after_script: None,
        visible: false,
        state_label: state_label.clone(),
        activity_label: activity_label.clone(),
        message_label: message_label.clone(),
        detail_label: detail_label.clone(),
        log_label: log_label.clone(),
        install_button: install_button.clone(),
        uninstall_button: uninstall_button.clone(),
        autostart_toggle: autostart_toggle.clone(),
        pause_toggle: pause_toggle.clone(),
        delay_slider: delay_slider.clone(),
        blur_slider: blur_slider.clone(),
        fps_slider: fps_slider.clone(),
        delay_label: delay_label.clone(),
        blur_label: blur_label.clone(),
        fps_label: fps_label.clone(),
        suppress_sliders: Rc::new(Cell::new(false)),
        settings: status::load_settings(),
        camera_list: camera_list.clone(),
        camera_buttons: Vec::new(),
        camera_info: HashMap::new(),
        camera_signature: String::new(),
        ctx: None,
        preview_canvas: preview_canvas.clone(),
        preview_bitmap: Rc::clone(&preview_bitmap),
        preview_label: preview_label.clone(),
        preview: None,
        preview_link: None,
        clients: HashMap::new(),
        phase: PHASE_IDLE,
        blink_on: false,
        preview_phase: None,
        demo_start: demo.then(Instant::now),
        busy: false,
    }));

    // A callback that arrives while another one runs is kept here, until the
    // next blink runs it.
    let later: Later = Rc::new(RefCell::new(Vec::new()));
    app.borrow_mut().ctx = Some((Rc::clone(&app), Rc::clone(&later)));

    // The hook's reports cross to the UI thread through a channel.
    let pipe_app = Rc::clone(&app);
    let pipe_later = Rc::clone(&later);
    let sender = ui.tasks().channel(move |message| {
        with(Rc::clone(&pipe_app), Rc::clone(&pipe_later), move |app| app.on_pipe(message))
    });
    pipe::spawn(sender);
    // Same for "the script has ended".
    let done_app = Rc::clone(&app);
    let done_later = Rc::clone(&later);
    let done = ui.tasks().channel(move |result| {
        with(Rc::clone(&done_app), Rc::clone(&done_later), move |app| {
            app.on_script_done(result)
        })
    });
    app.borrow_mut().done = Some(done);
    // Preview frames from the capture thread.
    let frame_app = Rc::clone(&app);
    let frame_later = Rc::clone(&later);
    let frame_sender = ui.tasks().channel(move |frame| {
        with(Rc::clone(&frame_app), Rc::clone(&frame_later), move |app| {
            app.on_preview_frame(frame)
        })
    });
    app.borrow_mut().preview_sender = Some(frame_sender);

    // The blink.
    let blink_app = Rc::clone(&app);
    let blink_later = Rc::clone(&later);
    ui.tasks().every(BLINK, move || {
        drain(&blink_app, &blink_later);
        with(Rc::clone(&blink_app), Rc::clone(&blink_later), |app| app.blink());
    });

    // While a script runs, the status is read again now and then.
    let poll_app = Rc::clone(&app);
    let poll_later = Rc::clone(&later);
    ui.tasks().every(Duration::from_secs(2), move || {
        with(Rc::clone(&poll_app), Rc::clone(&poll_later), |app| app.refresh_if_busy());
    });

    window.on_close_request({
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        move || {
            with(Rc::clone(&app), Rc::clone(&later), |app| app.hide_window());
            CloseResponse::KeepOpen
        }
    });
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        ui.on_reopen(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.show_window()));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        ui.on_open(move |_targets| with(Rc::clone(&app), Rc::clone(&later), |app| app.show_window()));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        install_button.on_click(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.install()));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        uninstall_button.on_click(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.uninstall()));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        refresh_button.on_click(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.refresh_status()));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        autostart_toggle.on_toggle(move |on| with(Rc::clone(&app), Rc::clone(&later), move |app| app.set_autostart(on)));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        pause_toggle.on_toggle(move |on| with(Rc::clone(&app), Rc::clone(&later), move |app| app.set_paused(on)));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        delay_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let settings = state.settings;
                    state.apply_settings(value, settings.blur_pct as f64, settings.max_fps as f64);
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        blur_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let settings = state.settings;
                    state.apply_settings(settings.delay_ms as f64 / 1000.0, value, settings.max_fps as f64);
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        fps_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let settings = state.settings;
                    state.apply_settings(settings.delay_ms as f64 / 1000.0, settings.blur_pct as f64, value);
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let preview_app = Rc::clone(&app);
        preview_button.on_click(move || {
            let target = Rc::clone(&preview_app);
            with(Rc::clone(&app), Rc::clone(&later), move |_| preview(&target))
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        quit_button.on_click(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.quit()));
    }

    // The tray icon. Without it a hidden start would be invisible, so the
    // window is shown in that case.
    let tray = {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        tray::Tray::new(
            TRAY_ICON,
            "DefinerC",
            Box::new(move |action| with(Rc::clone(&app), Rc::clone(&later), move |app| app.on_tray(action))),
        )
    };
    {
        let mut app = app.borrow_mut();
        match tray {
            Ok(tray) => app.tray = Some(tray),
            Err(error) => {
                app.show_message(Some(format!("托盘图标不可用：{error}")));
            }
        }
        app.sync_sliders();
        app.refresh_status();
        app.refresh_indicator();
    }
    if !hidden || app.borrow().tray.is_none() {
        app.borrow_mut().visible = true;
        window.show();
        fit_scroll(&scroll, hwnd);
        let scroll_resize = scroll.clone();
        window.on_resize(move |_| fit_scroll(&scroll_resize, hwnd));
    }
    // The first run installs the protection by itself: one Windows
    // confirmation, nothing else on screen. (A camera that shows up without
    // protection later is left to "安装保护…": repairing by itself would mean
    // a confirmation at every start for a camera the script cannot handle.)
    let snapshot = status::snapshot();
    if snapshot.registered_dll.is_none()
        && !autostart::auto_install_off()
        && std::env::var_os("DEFINERC_NO_AUTOSTART").is_none()
    {
        ui.tasks().after(Duration::from_secs(1), move || {
            with(Rc::clone(&app), Rc::clone(&later), |app| {
                app.run_script("dmft-install.ps1", "-Force");
            });
        });
    }
    Ok(())
}
