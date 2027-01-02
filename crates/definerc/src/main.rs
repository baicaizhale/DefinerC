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
//! * The app starts with Windows, hidden in the notification area. Twenty
//!   clicks on its icon open the main window.
//!
//! The interface is WinUI 3, through naui.
//!
//! Command line: `--hidden` starts without showing the window (the autostart
//! entry does), `--demo` keeps cycling the indicator for a look at it.

mod alerts;
mod autostart;
mod hud;
mod pipe;
mod preview;
mod protection;
mod status;
mod tray;
mod updater;
mod winui_extra;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use naui::{
    Align, Bitmap, Breakpoint, ButtonRole, CloseResponse, Gradient, Length, Orientation, Padding,
    Painter, Path as CanvasPath, Point, Rect, ScrollPolicy, Sizing, TextColor, TextStyle,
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
/// Minimum touch target height (roughly 9 mm on a 96 DPI screen).
const TOUCH_HEIGHT: f64 = 44.0;
/// Default content size of the main window (clamped to the monitor's work area).
const WINDOW_WIDTH: f64 = 840.0;
const WINDOW_HEIGHT: f64 = 720.0;
/// Smallest content size the layout is designed for.
const MIN_WIDTH: f64 = 400.0;
const MIN_HEIGHT: f64 = 520.0;

/// A control that stretches across its card and keeps a comfortable touch height.
fn field_sizing() -> Sizing {
    Sizing::new().width(Length::Fill).min_height(TOUCH_HEIGHT)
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

/// Fits the window shown for the first time into the work area of its monitor.
///
/// `ui.window` sizes the content area in DIP, so on a small or scaled screen the
/// 760x660 default can extend below the taskbar. Clamp the content size to the
/// work area (the content still scrolls) and centre the window inside it.
fn fit_initial_window(window: &naui::Window, hwnd: Option<HWND>) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};

    // WinUI adds the caption area on top of the requested content height, so
    // keep a slightly wider margin than the visual frame to stay off the taskbar.
    const MARGIN: f64 = 20.0;
    let Some(hwnd) = hwnd else { return };
    // SAFETY: read-only queries on the window owned by this UI thread.
    unsafe {
        let mut outer = RECT::default();
        let mut client = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() || GetClientRect(hwnd, &mut client).is_err() {
            return;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let scale = (GetDpiForWindow(hwnd) as f64 / 96.0).max(1.0);
        let work_w = (info.rcWork.right - info.rcWork.left) as f64 / scale;
        let work_h = (info.rcWork.bottom - info.rcWork.top) as f64 / scale;
        let work_x = info.rcWork.left as f64 / scale;
        let work_y = info.rcWork.top as f64 / scale;
        // The frame (title bar and borders) is what stays outside the content
        // area. Before the first show the rects may still be empty, so fall
        // back to a typical frame instead of trusting a zero difference.
        let mut frame_w =
            ((outer.right - outer.left) - (client.right - client.left)) as f64 / scale;
        let mut frame_h =
            ((outer.bottom - outer.top) - (client.bottom - client.top)) as f64 / scale;
        if !(0.0..=120.0).contains(&frame_w) {
            frame_w = 16.0;
        }
        if !(0.0..=120.0).contains(&frame_h) {
            frame_h = 40.0;
        }
        let width = WINDOW_WIDTH.min(work_w - frame_w - 2.0 * MARGIN).max(MIN_WIDTH);
        let height = WINDOW_HEIGHT.min(work_h - frame_h - 2.0 * MARGIN).max(MIN_HEIGHT);
        window.set_size(width, height);
        let x = work_x + ((work_w - (width + frame_w)) / 2.0).max(MARGIN);
        let y = work_y + ((work_h - (height + frame_h)) / 2.0).max(MARGIN);
        window.set_position(x, y);
    }
}

fn main() {
    // There is no console, so a panic would otherwise leave no trace.
    std::panic::set_hook(Box::new(|info| report_failure(&format!("panic: {info}"))));
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--wait-update") {
        let parent = args
            .iter()
            .skip_while(|arg| *arg != "--wait-update")
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if let Err(error) = updater::wait_and_relaunch(parent) {
            updater::log(&format!("wait_and_relaunch failed: {error}"));
        }
        return;
    }
    if args.iter().any(|arg| arg == "--install-protection") {
        match protection::install() {
            Ok(()) => return,
            Err(error) => {
                updater::log(&format!("install failed: {error}"));
                std::process::exit(1);
            }
        }
    }
    if args.iter().any(|arg| arg == "--uninstall-protection") {
        match protection::uninstall() {
            Ok(()) => return,
            Err(error) => {
                updater::log(&format!("uninstall failed: {error}"));
                std::process::exit(1);
            }
        }
    }
    for (flag, elevated) in [("--apply-update-elevated", true), ("--apply-update", false)] {
        if let Some(pos) = args.iter().position(|arg| arg == flag) {
            let zip = args.get(pos + 1).map(String::as_str).unwrap_or("");
            let parent = args
                .get(pos + 2)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if zip.is_empty() {
                std::process::exit(1);
            }
            if let Err(error) = updater::apply_update(Path::new(zip), parent, elevated) {
                updater::log(&format!("apply_update failed: {error}"));
                std::process::exit(1);
            }
            return;
        }
    }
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

/// Everything the callbacks share. It lives on the UI thread.
struct App {
    ui: naui::Ui,
    window: naui::Window,
    hwnd: Option<HWND>,
    tray: Option<tray::Tray>,
    hud: hud::Hud,
    /// Notified when an installer script has ended: whether it succeeded.
    done: Option<naui::Sender<Result<(), String>>>,
    /// Notified when the preview thread produced a frame (tagged with the
    /// preview session so stale frames from a stopped thread are dropped).
    preview_sender: Option<naui::Sender<(u64, preview::Frame)>>,
    /// Run once a script succeeded (leaving the app after an uninstall).
    after_script: Option<Box<dyn FnOnce(&mut Self)>>,
    /// Whether the main window is on screen.
    visible: bool,

    hero_state: Rc<RefCell<HeroState>>,
    hero_canvas: naui::Canvas,
    scroll: naui::Scroll,
    detail_label: naui::Label,
    log_label: naui::Label,
    message_label: naui::Label,
    install_button: naui::Button,
    uninstall_button: naui::Button,
    autostart_toggle: naui::Toggle,
    pause_toggle: naui::Toggle,
    /// The channels that tell the user a camera was opened.
    alerts: alerts::Alerts,
    warning_check: naui::Checkbox,
    pixel_check: naui::Checkbox,
    sound_check: naui::Checkbox,
    toast_check: naui::Checkbox,
    osd_check: naui::Checkbox,
    sound_combo: naui::ComboBox,
    sound_file_input: naui::TextInput,
    /// When a sound was last played, so that a camera opening and closing in a
    /// loop does not turn into a machine gun.
    last_sound: Option<Instant>,

    delay_random_toggle: naui::Toggle,
    fixed_delay_stack: naui::Stack,
    range_delay_stack: naui::Stack,
    delay_slider: naui::Slider,
    delay_min_slider: naui::Slider,
    delay_max_slider: naui::Slider,
    blur_slider: naui::Slider,
    fps_slider: naui::Slider,
    downscale_slider: naui::Slider,
    delay_label: naui::Label,
    delay_min_label: naui::Label,
    delay_max_label: naui::Label,
    blur_label: naui::Label,
    fps_label: naui::Label,
    downscale_label: naui::Label,
    suppress_sliders: Rc<Cell<bool>>,
    delay_picker: definerc_core::config::DelayPicker,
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
    preview_id: u64,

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
        let previous = self.phase;
        self.phase = self.aggregate();
        let look = hud::Look {
            warning: self.alerts.warning && self.phase == PHASE_BLACKOUT && self.blink_on,
            dot: self.alerts.warning && self.phase == PHASE_LIVE,
            pixel: self.alerts.pixel && self.phase != PHASE_IDLE,
        };
        if let Err(error) = self.hud.show(Some(look)) {
            self.show_message(Some(error.to_string()));
        }
        self.fire_alerts(previous);
        let (text, activity) = match self.phase {
            PHASE_BLACKOUT => ("有程序刚刚打开了摄像头：画面暂时是黑的", Activity::Blackout),
            PHASE_LIVE => ("有程序正在使用摄像头", Activity::Live),
            _ => ("没有程序在使用摄像头", Activity::Idle),
        };
        {
            let mut hero = self.hero_state.borrow_mut();
            hero.activity_text = text.to_string();
            hero.activity = activity;
        }
        self.hero_canvas.redraw();
        self.refresh_camera_states();
    }

    /// The one-shot channels, played when a camera has just been opened. They
    /// only fire on the edge, so a camera that stays open does not repeat them.
    fn fire_alerts(&mut self, previous: u8) {
        if self.phase != PHASE_BLACKOUT || previous == PHASE_BLACKOUT {
            return;
        }
        if self.alerts.sound {
            let now = Instant::now();
            let quiet = self
                .last_sound
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(3));
            if !quiet {
                self.last_sound = Some(now);
                alerts::play(self.alerts.sound_kind, &self.alerts.sound_file);
            }
        }
        if self.alerts.toast {
            if let Some(tray) = &self.tray {
                let (title, body) = alerts::toast_text();
                tray.balloon(title, body);
            }
        }
        if self.alerts.osd {
            alerts::pulse_osd();
        }
    }

    /// Stores the chosen channels and brings the indicator in line with them.
    fn apply_alerts(&mut self) {
        if let Err(error) = alerts::save(&self.alerts) {
            self.show_message(Some(error));
        }
        self.refresh_indicator();
    }

    /// Shows what a camera being opened looks like with the channels chosen:
    /// the sound and the notification at once, the screen parts for as long as
    /// the delay lasts.
    fn test_alerts(&mut self) {
        if self.alerts.sound {
            alerts::play(self.alerts.sound_kind, &self.alerts.sound_file);
        }
        if self.alerts.toast {
            if let Some(tray) = &self.tray {
                let (title, body) = alerts::toast_text();
                tray.balloon(title, body);
            }
        }
        if self.alerts.osd {
            alerts::pulse_osd();
        }
        self.preview_indicator();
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
        fit_scroll(&self.scroll, self.hwnd);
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
        alerts::silence();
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
        self.delay_random_toggle.set_on(self.settings.delay_random);
        self.fixed_delay_stack.set_visible(!self.settings.delay_random);
        self.range_delay_stack.set_visible(self.settings.delay_random);
        self.delay_slider.set_value(self.settings.delay_ms as f64 / 1000.0);
        self.delay_min_slider.set_value(self.settings.delay_min_ms as f64 / 1000.0);
        self.delay_max_slider.set_value(self.settings.delay_max_ms as f64 / 1000.0);
        self.blur_slider.set_value(self.settings.blur_pct as f64);
        self.fps_slider.set_value(self.settings.max_fps as f64);
        self.downscale_slider.set_value(self.settings.downscale as f64);
        self.suppress_sliders.set(false);
        self.update_setting_labels();
    }

    fn update_setting_labels(&self) {
        let s = &self.settings;
        self.delay_label.set_text(&if s.delay_random {
            format!(
                "延迟打开画面：{:.1}–{:.1} 秒（每次打开随机）",
                s.delay_min_ms as f64 / 1000.0,
                s.delay_max_ms as f64 / 1000.0
            )
        } else {
            format!("延迟打开画面：{:.1} 秒（固定，0–10 秒）", s.delay_ms as f64 / 1000.0)
        });
        self.delay_min_label.set_text(&format!(
            "最低延迟：{:.1} 秒",
            s.delay_min_ms as f64 / 1000.0
        ));
        self.delay_max_label.set_text(&format!(
            "最高延迟：{:.1} 秒",
            s.delay_max_ms as f64 / 1000.0
        ));
        self.blur_label.set_text(&format!("实时画面高斯模糊：{}%", self.settings.blur_pct));
        let fps_text = if self.settings.max_fps == 0 {
            "最大 FPS：不限（0 = 不限，1–30）".to_string()
        } else {
            format!("最大 FPS：{}（重复上一帧定格）", self.settings.max_fps)
        };
        self.fps_label.set_text(&fps_text);
        let downscale_text = if self.settings.downscale <= 1 {
            "分辨率降低：不降低（原始像素）".to_string()
        } else {
            format!("分辨率降低：{} 倍（每 {}×{} 像素合成 1 个）",
                self.settings.downscale, self.settings.downscale, self.settings.downscale)
        };
        self.downscale_label.set_text(&downscale_text);
    }

    fn apply_settings(&mut self, new: Settings) {
        let new = new.clamp();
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

    /// 0.5 second steps for every delay slider, matching the old fixed slider.
    fn snapped_ms(secs: f64) -> u32 {
        ((secs.clamp(0.0, 10.0) * 2.0).round() as u32) * 500
    }

    /// Reads what is installed and shows it.
    fn refresh_status(&mut self) {
        let snapshot = status::snapshot();
        let total = snapshot.cameras.len();
        let protected = snapshot.protected_count();
        let (title, tone, badge): (String, HeroTone, &str) = if snapshot.registered_dll.is_none() {
            ("未安装保护".into(), HeroTone::Off, "未防护")
        } else if total == 0 {
            ("已安装（现在没有接入摄像头）".into(), HeroTone::Ok, "已就绪")
        } else if protected == total {
            (format!("已保护 {total} 个摄像头"), HeroTone::Ok, "防护中")
        } else {
            (
                format!("已安装，但 {} 个摄像头未受保护", total - protected),
                HeroTone::Warn,
                "部分保护",
            )
        };
        let (tone, title, badge) = if snapshot.paused && snapshot.registered_dll.is_some() {
            (HeroTone::Paused, "保护已暂停".to_string(), "已暂停")
        } else {
            (tone, title, badge)
        };
        {
            let mut hero = self.hero_state.borrow_mut();
            hero.title = title;
            hero.tone = tone;
            hero.badge = badge.to_string();
            hero.cameras = if total == 0 {
                "未检测到摄像头".to_string()
            } else {
                format!("{total} 个摄像头 · {protected} 个受保护")
            };
        }
        self.hero_canvas.redraw();

        let mut lines = Vec::new();
        lines.push(format!("当前版本：v{}", env!("CARGO_PKG_VERSION")));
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
                    button.set_sizing(field_sizing());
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

    /// Starts the live preview of one camera; clicking the camera that is
    /// already previewed stops it again.
    fn select_camera(&mut self, link: &str) {
        if self.preview_link.as_deref() == Some(link) {
            if self.preview.is_some() {
                self.stop_preview();
            }
            return;
        }
        self.stop_preview();
        self.preview_id = self.preview_id.wrapping_add(1);
        let id = self.preview_id;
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
            self.preview = Some(preview::Preview::start(link, sender, id));
        }
        self.refresh_camera_states();
    }

    /// Stops the preview without waiting for the capture thread: the thread
    /// only checks a flag between reads, and its later frames are ignored
    /// because their session id no longer matches. This keeps the UI from
    /// freezing while a camera read is blocked.
    fn stop_preview(&mut self) {
        self.preview_id = self.preview_id.wrapping_add(1);
        if let Some(mut active) = self.preview.take() {
            active.signal_stop();
        }
        self.clear_preview_ui();
        self.refresh_camera_states();
    }

    fn stop_preview_for_quit(&mut self) {
        self.preview_id = self.preview_id.wrapping_add(1);
        if let Some(mut active) = self.preview.take() {
            active.signal_stop();
        }
        self.clear_preview_ui();
    }

    fn clear_preview_ui(&mut self) {
        self.preview_link = None;
        *self.preview_bitmap.borrow_mut() = None;
        self.preview_canvas.redraw();
        self.preview_label.set_text(if self.camera_buttons.is_empty() {
            "未接入摄像头"
        } else {
            "点击上方摄像头查看预览（再次点击可关闭）"
        });
    }

    fn on_preview_frame(&mut self, message: (u64, preview::Frame)) {
        let (id, frame) = message;
        if id != self.preview_id {
            return;
        }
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
                match Bitmap::from_pixels(width, height, &rgba) {
                    Ok(bitmap) => {
                        *self.preview_bitmap.borrow_mut() = Some(bitmap);
                        self.preview_canvas.redraw();
                    }
                    Err(error) => {
                        log_event(&format!("预览帧无法显示：{width}x{height} {error}"));
                    }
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

    /// Shows the three indicator looks in turn: the blinking warning for the
    /// configured delay, the dot for four seconds, then nothing. Scheduled
    /// through the shared handles so no borrow is held across the timer.
    fn preview_indicator(&mut self) {
        let delay = self.delay_picker.delay_ms(&self.settings).max(500);
        self.preview_phase = Some((PHASE_BLACKOUT, Instant::now() + Duration::from_millis(delay as u64)));
        self.blink_on = true;
        self.refresh_indicator();
        if let Some((app, later)) = self.ctx.clone() {
            let later = Rc::clone(&later);
            self.ui.tasks().after(Duration::from_millis(delay as u64), move || {
                with(app, later, |app| {
                    app.preview_phase = Some((PHASE_LIVE, Instant::now() + Duration::from_secs(4)));
                    app.refresh_indicator();
                });
            });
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

    /// Runs the native install/uninstall worker as administrator: this
    /// executable elevates directly with one UAC prompt, without starting any
    /// PowerShell or script host (so security software cannot block it).
    fn run_script(&mut self, name: &str, _arguments: &str) -> bool {
        let flag = if name.starts_with("dmft-install") {
            "--install-protection"
        } else {
            "--uninstall-protection"
        };
        if flag == "--install-protection" && !status::dll_path().is_file() {
            self.fail(format!("找不到 {}", status::dll_path().display()));
            return false;
        }
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                self.fail(format!("无法定位主程序：{error}"));
                return false;
            }
        };
        let log = std::env::temp_dir().join("DefinerC-update.log");
        let verb = wide("runas");
        let file = wide(&exe.to_string_lossy());
        let units: Vec<u16> = format!("{flag}").encode_utf16().chain(Some(0)).collect();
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
        log_event(&format!("script start: {name} {flag}"));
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
                let lines: Vec<&str> = output
                    .lines()
                    .filter(|line| line.contains("[protection]") || line.contains("failed"))
                    .collect();
                let tail = lines[lines.len().saturating_sub(4)..].join("\n");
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

    /// Applies a verified update in the background: no window, no focus
    /// change, no notification. A changed DMFT DLL shows one UAC prompt;
    /// anything else is completely silent. Defers while a camera is in use.
    fn on_update_available(&mut self, result: Result<Option<updater::ReadyUpdate>, String>) {
        match result {
            Ok(Some(ready)) => {
                if self.hero_state.borrow().activity != Activity::Idle {
                    updater::log(&format!(
                        "camera in use; deferring silent update {}",
                        ready.version
                    ));
                    return;
                }
                updater::log(&format!("auto-applying verified update {}", ready.version));
                if let Err(error) = updater::start_apply(&ready, std::process::id()) {
                    updater::log(&format!("start_apply failed: {error}"));
                    return;
                }
                self.quit();
            }
            Ok(None) => {}
            Err(error) => updater::log(&format!("update check failed: {error}")),
        }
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

/// Moves a slider thumb from inside another callback without starting a new
/// settings round. `set_value` fires `on_change`, and `with()` queues that
/// callback whenever we are already inside one; suppressing it makes the
/// queued job a no-op. Never call `sync_sliders()` from a callback: each call
/// moves four thumbs, which queues four more callbacks, and the queue grows
/// without bound (that froze and crashed the app on 0.1.15).
fn set_slider_quiet(slider: &naui::Slider, value: f64, suppress: &Rc<Cell<bool>>) {
    suppress.set(true);
    slider.set_value(value);
    suppress.set(false);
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

/// How the hero banner's shield and badge look.
#[derive(Clone, Copy, PartialEq)]
enum HeroTone {
    Ok,
    Warn,
    Off,
    Paused,
}

/// What the camera activity line reports.
#[derive(Clone, Copy, PartialEq)]
enum Activity {
    Idle,
    Live,
    Blackout,
}

/// Everything the hero banner draws. Updated by `refresh_status` and
/// `refresh_indicator`, then painted by `draw_hero`.
#[derive(Clone)]
struct HeroState {
    title: String,
    badge: String,
    cameras: String,
    activity_text: String,
    activity: Activity,
    tone: HeroTone,
}

impl Default for HeroState {
    fn default() -> Self {
        Self {
            title: "正在检查…".into(),
            badge: "…".into(),
            cameras: String::new(),
            activity_text: String::new(),
            activity: Activity::Idle,
            tone: HeroTone::Paused,
        }
    }
}

/// Colours for the hand-drawn hero banner and preview canvas.
#[derive(Clone, Copy)]
struct Palette {
    hero_top: naui::Color,
    hero_bottom: naui::Color,
    border: naui::Color,
    text: naui::Color,
    muted: naui::Color,
    preview_bg: naui::Color,
    ok: naui::Color,
    warn: naui::Color,
    off: naui::Color,
    paused: naui::Color,
    activity_live: naui::Color,
    activity_blackout: naui::Color,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            hero_top: naui::Color::rgb(0x27, 0x36, 0x49),
            hero_bottom: naui::Color::rgb(0x14, 0x1b, 0x25),
            border: naui::Color::rgb(0x3a, 0x49, 0x5d),
            text: naui::Color::rgb(0xf3, 0xf6, 0xfb),
            muted: naui::Color::rgb(0x9d, 0xae, 0xc2),
            preview_bg: naui::Color::rgb(0x0f, 0x15, 0x1d),
            ok: naui::Color::rgb(0x3f, 0xb9, 0x50),
            warn: naui::Color::rgb(0xe3, 0xa0, 0x08),
            off: naui::Color::rgb(0xd9, 0x53, 0x4f),
            paused: naui::Color::rgb(0x8b, 0x9c, 0xb0),
            activity_live: naui::Color::rgb(0xf2, 0xb8, 0x4b),
            activity_blackout: naui::Color::rgb(0xff, 0x7b, 0x6b),
        }
    } else {
        Palette {
            hero_top: naui::Color::rgb(0xff, 0xff, 0xff),
            hero_bottom: naui::Color::rgb(0xec, 0xf3, 0xfb),
            border: naui::Color::rgb(0xd2, 0xdc, 0xe8),
            text: naui::Color::rgb(0x1a, 0x24, 0x30),
            muted: naui::Color::rgb(0x5c, 0x6b, 0x7c),
            preview_bg: naui::Color::rgb(0xe6, 0xec, 0xf4),
            ok: naui::Color::rgb(0x1a, 0x7f, 0x37),
            warn: naui::Color::rgb(0xb2, 0x6a, 0x00),
            off: naui::Color::rgb(0xc0, 0x39, 0x2b),
            paused: naui::Color::rgb(0x6b, 0x7a, 0x8c),
            activity_live: naui::Color::rgb(0xb2, 0x6a, 0x00),
            activity_blackout: naui::Color::rgb(0xd9, 0x30, 0x25),
        }
    }
}

fn tone_color(tone: HeroTone, pal: &Palette) -> naui::Color {
    match tone {
        HeroTone::Ok => pal.ok,
        HeroTone::Warn => pal.warn,
        HeroTone::Off => pal.off,
        HeroTone::Paused => pal.paused,
    }
}

/// A rounded rectangle path (sharp corners when `radius` is zero).
fn rounded_rect_path(x: f64, y: f64, w: f64, h: f64, radius: f64) -> CanvasPath {
    use std::f64::consts::{FRAC_PI_2, PI};
    let r = radius.max(0.0).min(w / 2.0).min(h / 2.0);
    if r <= 0.0 {
        return CanvasPath::new().rect(Rect::new(x, y, w, h));
    }
    CanvasPath::new()
        .move_to(Point::new(x + r, y))
        .line_to(Point::new(x + w - r, y))
        .arc(Point::new(x + w - r, y + r), r, -FRAC_PI_2, 0.0)
        .line_to(Point::new(x + w, y + h - r))
        .arc(Point::new(x + w - r, y + h - r), r, 0.0, FRAC_PI_2)
        .line_to(Point::new(x + r, y + h))
        .arc(Point::new(x + r, y + h - r), r, FRAC_PI_2, PI)
        .line_to(Point::new(x, y + r))
        .arc(Point::new(x + r, y + r), r, PI, PI + FRAC_PI_2)
        .close()
}

/// Paints the status banner at the top of the window.
fn draw_hero(painter: &mut Painter, state: &HeroState) {
    let (w, h) = (painter.width(), painter.height());
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let pal = palette(painter.is_dark());
    let tone = tone_color(state.tone, &pal);
    let card = rounded_rect_path(0.0, 0.0, w, h, 14.0);
    painter.fill_path(
        &card,
        Gradient::linear(Point::new(0.0, 0.0), Point::new(w, h))
            .stop(0.0, pal.hero_top)
            .stop(1.0, pal.hero_bottom),
    );
    // A soft glow in the status colour on the right gives the card some depth.
    painter.fill_path(
        &card,
        Gradient::radial(Point::new(w * 0.86, h * 0.45), w * 0.55)
            .stop_with_opacity(0.0, tone, 0.26)
            .stop_with_opacity(1.0, tone, 0.0),
    );
    painter.stroke_path(&card, pal.border, 1.0);

    // Shield icon: coloured disc, white shield, coloured tick.
    let cx = 52.0;
    let cy = h / 2.0;
    painter.fill_circle(Point::new(cx, cy), 26.0, tone);
    let shield = [
        Point::new(cx - 8.5, cy - 11.0),
        Point::new(cx + 8.5, cy - 11.0),
        Point::new(cx + 8.5, cy + 1.0),
        Point::new(cx, cy + 11.0),
        Point::new(cx - 8.5, cy + 1.0),
    ];
    painter.fill_polygon(&shield, naui::Color::WHITE);
    painter.polyline(
        &[
            Point::new(cx - 4.4, cy - 0.4),
            Point::new(cx - 1.2, cy + 3.2),
            Point::new(cx + 5.0, cy - 4.4),
        ],
        tone,
        2.6,
    );

    let tx = 92.0;
    painter.text("DefinerC", Point::new(tx, 13.0), 22.0, pal.text);
    painter.text(&state.title, Point::new(tx, 41.0), 15.0, tone);
    let activity_color = match state.activity {
        Activity::Idle => pal.muted,
        Activity::Live => pal.activity_live,
        Activity::Blackout => pal.activity_blackout,
    };
    painter.text(&state.activity_text, Point::new(tx, 62.0), 12.5, activity_color);
    if w >= 560.0 && !state.cameras.is_empty() {
        painter.text(&state.cameras, Point::new(tx, 80.0), 11.5, pal.muted);
    }

    // Status pill in the top right corner, with the current version right below.
    let bw = painter.text_width(&state.badge, 12.0) + 24.0;
    let bx = (w - 18.0 - bw).max(tx + 120.0);
    let pill = rounded_rect_path(bx, 14.0, bw, 26.0, 13.0);
    painter.fill_path(&pill, tone);
    painter.text(&state.badge, Point::new(bx + 12.0, 21.0), 12.0, naui::Color::WHITE);
    let ver = format!("v{}", env!("CARGO_PKG_VERSION"));
    let vw = painter.text_width(&ver, 11.0);
    painter.text(&ver, Point::new(w - 18.0 - vw, 48.0), 11.0, pal.muted);
}

fn draw_preview(painter: &mut Painter, bitmap: &Rc<RefCell<Option<Bitmap>>>) {
    let (w, h) = (painter.width(), painter.height());
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let pal = palette(painter.is_dark());
    let frame = rounded_rect_path(0.0, 0.0, w, h, 10.0);
    painter.fill_path(&frame, pal.preview_bg);
    painter.stroke_path(&frame, pal.border, 1.0);
    if let Some(bitmap) = bitmap.borrow().as_ref() {
        let (iw, ih) = bitmap.size();
        if iw == 0 || ih == 0 {
            return;
        }
        // Letterbox the 16:9 picture inside the canvas.
        let scale = (w / iw as f64).min(h / ih as f64);
        let dw = iw as f64 * scale;
        let dh = ih as f64 * scale;
        let dx = (w - dw) / 2.0;
        let dy = (h - dh) / 2.0;
        painter.save();
        painter.clip(&frame);
        painter.draw_image(bitmap, Rect::new(dx, dy, dw, dh));
        painter.restore();
    } else {
        // A quiet camera glyph while no preview is running.
        let cx = w / 2.0;
        let cy = h / 2.0;
        let body = rounded_rect_path(cx - 24.0, cy - 14.0, 48.0, 28.0, 6.0);
        painter.stroke_path(&body, pal.muted, 1.6);
        painter.stroke_circle(Point::new(cx, cy), 7.5, pal.muted, 1.6);
    }
}

fn build(ui: &naui::Ui, hidden: bool, demo: bool) -> naui::Result<()> {
    // The main window is hidden rather than closed: the app goes on running in
    // the tray even with no window on screen.
    winui_extra::keep_running_after_last_window();

    let window = ui.window("DefinerC", WINDOW_WIDTH, WINDOW_HEIGHT)?;
    window.set_min_size(MIN_WIDTH, MIN_HEIGHT);
    // A ScrollViewer is what enables mouse-wheel and touch panning on WinUI 3;
    // without it the content simply overflows the window. It is a `Fill` child
    // of a vertical `Stack` so it gets a bounded height, and `fit_scroll` keeps
    // it at the real client size in DIP.
    let shell = ui.stack(Orientation::Vertical)?;
    let scroll = ui.scroll()?;
    scroll.set_policy(ScrollPolicy::Never, ScrollPolicy::Auto);
    scroll.set_sizing(Sizing::fill());
    let root = ui.stack(Orientation::Vertical)?;
    root.set_sizing(Sizing::fill_width());
    root.set_align(Align::Fill);
    root.set_padding(Padding::symmetric(20.0, 24.0));
    root.set_spacing(14.0);

    // Status banner, drawn by hand for a compact and consistent look.
    let hero_state: Rc<RefCell<HeroState>> = Rc::new(RefCell::new(HeroState::default()));
    let hero_canvas = ui.canvas()?;
    hero_canvas.set_sizing(Sizing::new().width(Length::Fill).height(Length::Fixed(104.0)));
    let hero_drawn = Rc::clone(&hero_state);
    hero_canvas.on_draw(move |painter| draw_hero(painter, &hero_drawn.borrow()));
    root.append(&hero_canvas);

    // Two columns on wide windows, one column on narrow ones.
    let columns = ui.stack(Orientation::Vertical)?;
    columns.set_sizing(Sizing::fill_width());
    columns.set_align(Align::Fill);
    columns.set_spacing(12.0);
    columns.set_breakpoint(Some(Breakpoint::new(700.0, Orientation::Horizontal)));

    // --- cameras and live preview
    let cameras_group = ui.group("摄像头与预览")?;
    cameras_group.set_sizing(Sizing::fill_width());
    let cameras_inner = ui.stack(Orientation::Vertical)?;
    cameras_inner.set_sizing(Sizing::fill_width());
    cameras_inner.set_align(Align::Fill);
    cameras_inner.set_spacing(10.0);
    let camera_list = ui.stack(Orientation::Vertical)?;
    camera_list.set_sizing(Sizing::fill_width());
    camera_list.set_align(Align::Fill);
    camera_list.set_spacing(6.0);
    let preview_bitmap: Rc<RefCell<Option<Bitmap>>> = Rc::new(RefCell::new(None));
    let preview_canvas = ui.canvas()?;
    preview_canvas.set_sizing(Sizing::new().width(Length::Fill).height(Length::Fixed(150.0)));
    let drawn = Rc::clone(&preview_bitmap);
    preview_canvas.on_draw(move |painter| draw_preview(painter, &drawn));
    let preview_label = ui.label("未选择预览")?;
    preview_label.set_style(TextStyle::Caption);
    preview_label.set_color(TextColor::Secondary);
    preview_label.set_wrap(true);
    cameras_inner.append(&camera_list);
    cameras_inner.append(&preview_canvas);
    cameras_inner.append(&preview_label);
    cameras_group.set_child(&cameras_inner);
    columns.append(&cameras_group);

    // --- protection settings
    let settings_group = ui.group("保护参数（实时生效）")?;
    settings_group.set_sizing(Sizing::fill_width());
    let settings_inner = ui.stack(Orientation::Vertical)?;
    settings_inner.set_sizing(Sizing::fill_width());
    settings_inner.set_align(Align::Fill);
    settings_inner.set_spacing(10.0);
    let delay_random_toggle = ui.toggle("延迟随机区间（每次打开摄像头在区间内随机取一个时间）")?;
    delay_random_toggle.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let delay_label = ui.label("延迟打开画面：5.0 秒（固定，0–10 秒）")?;
    let fixed_delay_stack = ui.stack(Orientation::Vertical)?;
    fixed_delay_stack.set_sizing(Sizing::fill_width());
    fixed_delay_stack.set_align(Align::Fill);
    fixed_delay_stack.set_spacing(10.0);
    let delay_slider = ui.slider(0.0, 10.0)?;
    delay_slider.set_sizing(field_sizing());
    fixed_delay_stack.append(&delay_slider);
    let range_delay_stack = ui.stack(Orientation::Vertical)?;
    range_delay_stack.set_sizing(Sizing::fill_width());
    range_delay_stack.set_align(Align::Fill);
    range_delay_stack.set_spacing(10.0);
    let delay_min_label = ui.label("最低延迟：2.0 秒")?;
    let delay_min_slider = ui.slider(0.0, 10.0)?;
    delay_min_slider.set_sizing(field_sizing());
    let delay_max_label = ui.label("最高延迟：8.0 秒")?;
    let delay_max_slider = ui.slider(0.0, 10.0)?;
    delay_max_slider.set_sizing(field_sizing());
    range_delay_stack.append(&delay_min_label);
    range_delay_stack.append(&delay_min_slider);
    range_delay_stack.append(&delay_max_label);
    range_delay_stack.append(&delay_max_slider);
    range_delay_stack.set_visible(false);
    let blur_label = ui.label("实时画面高斯模糊：0%")?;
    let blur_slider = ui.slider(0.0, 100.0)?;
    blur_slider.set_sizing(field_sizing());
    let fps_label = ui.label("最大 FPS：不限（0 = 不限，1–30）")?;
    let fps_slider = ui.slider(0.0, 30.0)?;
    fps_slider.set_sizing(field_sizing());
    let downscale_label = ui.label("分辨率降低：不降低（原始像素）")?;
    let downscale_slider = ui.slider(0.0, 8.0)?;
    downscale_slider.set_sizing(field_sizing());
    settings_inner.append(&delay_random_toggle);
    settings_inner.append(&delay_label);
    settings_inner.append(&fixed_delay_stack);
    settings_inner.append(&range_delay_stack);
    settings_inner.append(&blur_label);
    settings_inner.append(&blur_slider);
    settings_inner.append(&fps_label);
    settings_inner.append(&fps_slider);
    settings_inner.append(&downscale_label);
    settings_inner.append(&downscale_slider);
    settings_group.set_child(&settings_inner);
    columns.append(&settings_group);
    root.append(&columns);

    // --- general switches
    let general_group = ui.group("常规")?;
    general_group.set_sizing(Sizing::fill_width());
    let general_inner = ui.stack(Orientation::Vertical)?;
    general_inner.set_sizing(Sizing::fill_width());
    general_inner.set_align(Align::Fill);
    general_inner.set_spacing(12.0);
    general_inner.set_breakpoint(Some(Breakpoint::new(620.0, Orientation::Horizontal)));
    let autostart_toggle = ui.toggle("开机自动启动（隐藏在托盘）")?;
    autostart_toggle.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let pause_toggle = ui.toggle("暂停保护（画面直接放行）")?;
    pause_toggle.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    general_inner.append(&autostart_toggle);
    general_inner.append(&pause_toggle);
    general_group.set_child(&general_inner);
    root.append(&general_group);

    // --- how the app says that a camera was opened
    let alerts_group = ui.group("提示方式（可多选，都不抢焦点）")?;
    alerts_group.set_sizing(Sizing::fill_width());
    let alerts_inner = ui.stack(Orientation::Vertical)?;
    alerts_inner.set_sizing(Sizing::fill_width());
    alerts_inner.set_align(Align::Fill);
    alerts_inner.set_spacing(8.0);
    let warning_check = ui.checkbox("屏幕红色警示（明显：别人一眼能看出有人在看摄像头）")?;
    warning_check.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let pixel_check = ui.checkbox("伪装坏点（屏幕上多一个像坏点的小灰点，只有你知道在哪）")?;
    pixel_check.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let sound_check = ui.checkbox("提示音（钉钉 Ding 收到消息的声音）")?;
    sound_check.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let sound_combo = ui.combo_box()?;
    sound_combo.set_items(&["钉钉 Ding 提示音", "系统设备连接音", "自定义音频文件"]);
    sound_combo.set_sizing(field_sizing());
    let sound_file_input = ui.text_input("")?;
    sound_file_input.set_placeholder("自定义音频文件，例如 D:\\sounds\\ding.wav");
    sound_file_input.set_sizing(field_sizing());
    let toast_check = ui.checkbox("伪装系统通知（显卡驱动更新之类的气泡）")?;
    toast_check.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let osd_check = ui.checkbox("系统音量浮层（原生音量条闪一下，音量不变）")?;
    osd_check.set_sizing(Sizing::new().min_height(TOUCH_HEIGHT));
    let test_button = ui.button("试一下")?;
    test_button.set_tooltip(Some("把勾选的提示方式各演示一遍"));
    test_button.set_sizing(field_sizing());
    let alerts_hint = ui.label(
        "声音和通知只在摄像头刚被打开的那一下响一次，之后不再重复。\
         伪装类提示的目的就是让别人以为那是系统或聊天软件的消息，所以别指望它醒目。",
    )?;
    alerts_hint.set_wrap(true);
    alerts_hint.set_style(TextStyle::Caption);
    alerts_hint.set_color(TextColor::Secondary);
    alerts_inner.append(&warning_check);
    alerts_inner.append(&pixel_check);
    alerts_inner.append(&sound_check);
    alerts_inner.append(&sound_combo);
    alerts_inner.append(&sound_file_input);
    alerts_inner.append(&toast_check);
    alerts_inner.append(&osd_check);
    alerts_inner.append(&test_button);
    alerts_inner.append(&alerts_hint);
    alerts_group.set_child(&alerts_inner);
    root.append(&alerts_group);

    // --- actions: one row on wide windows, a column on narrow ones
    let row = ui.stack(Orientation::Vertical)?;
    row.set_sizing(Sizing::fill_width());
    row.set_align(Align::Fill);
    row.set_spacing(10.0);
    row.set_breakpoint(Some(Breakpoint::new(620.0, Orientation::Horizontal)));
    let install_button = ui.button("安装保护…")?;
    install_button.set_role(ButtonRole::Primary);
    install_button.set_tooltip(Some("给这台电脑的每个摄像头装上保护（需要管理员确认）"));
    let uninstall_button = ui.button("卸载保护并退出")?;
    uninstall_button.set_tooltip(Some("移除保护（需要管理员确认），然后关闭 DefinerC"));
    let refresh_button = ui.button("刷新")?;
    refresh_button.set_tooltip(Some("重新读取保护状态与摄像头列表"));
    let preview_button = ui.button("预览指示器")?;
    preview_button.set_tooltip(Some("在屏幕左上角演示一遍黑屏警告与红点"));
    let quit_button = ui.button("退出")?;
    quit_button.set_tooltip(Some("完全退出 DefinerC（保护继续生效）"));
    for button in [
        &install_button,
        &uninstall_button,
        &refresh_button,
        &preview_button,
        &quit_button,
    ] {
        button.set_sizing(field_sizing());
        row.append(button);
    }
    root.append(&row);

    let message_label = ui.label("")?;
    message_label.set_wrap(true);
    message_label.set_color(TextColor::Danger);
    root.append(&message_label);

    // --- details and log, collapsed by default to keep the page calm
    let explain = ui.label(
        "受保护的摄像头在每次打开时先按设定延迟显示纯黑画面，延迟结束后再按高斯模糊百分比和最大 FPS 处理实时画面；\
         屏幕左上角同时闪烁红色感叹号并显示淡红色圆点。预览使用摄像头本身的输出，因此看到的就是其他程序看到的画面。",
    )?;
    explain.set_wrap(true);
    explain.set_style(TextStyle::Caption);
    explain.set_color(TextColor::Secondary);
    let detail_label = ui.label("")?;
    detail_label.set_style(TextStyle::Caption);
    detail_label.set_wrap(true);
    detail_label.set_color(TextColor::Secondary);
    let log_title = ui.label("最近记录")?;
    log_title.set_style(TextStyle::Heading);
    let log_label = ui.label("")?;
    log_label.set_style(TextStyle::Caption);
    log_label.set_wrap(true);
    log_label.set_color(TextColor::Secondary);
    let more_inner = ui.stack(Orientation::Vertical)?;
    more_inner.set_sizing(Sizing::fill_width());
    more_inner.set_align(Align::Fill);
    more_inner.set_spacing(8.0);
    more_inner.append(&explain);
    more_inner.append(&detail_label);
    more_inner.append(&log_title);
    more_inner.append(&log_label);
    let more = ui.expander("详情与最近记录")?;
    more.set_sizing(Sizing::fill_width());
    more.set_child(&more_inner);
    root.append(&more);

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
    fit_initial_window(&window, hwnd);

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
        hero_state: Rc::clone(&hero_state),
        hero_canvas: hero_canvas.clone(),
        scroll: scroll.clone(),
        message_label: message_label.clone(),
        detail_label: detail_label.clone(),
        log_label: log_label.clone(),
        install_button: install_button.clone(),
        uninstall_button: uninstall_button.clone(),
        autostart_toggle: autostart_toggle.clone(),
        pause_toggle: pause_toggle.clone(),
        alerts: alerts::load(),
        warning_check: warning_check.clone(),
        pixel_check: pixel_check.clone(),
        sound_check: sound_check.clone(),
        toast_check: toast_check.clone(),
        osd_check: osd_check.clone(),
        sound_combo: sound_combo.clone(),
        sound_file_input: sound_file_input.clone(),
        last_sound: None,
        delay_random_toggle: delay_random_toggle.clone(),
        fixed_delay_stack: fixed_delay_stack.clone(),
        range_delay_stack: range_delay_stack.clone(),
        delay_slider: delay_slider.clone(),
        delay_min_slider: delay_min_slider.clone(),
        delay_max_slider: delay_max_slider.clone(),
        blur_slider: blur_slider.clone(),
        fps_slider: fps_slider.clone(),
        downscale_slider: downscale_slider.clone(),
        delay_label: delay_label.clone(),
        delay_min_label: delay_min_label.clone(),
        delay_max_label: delay_max_label.clone(),
        blur_label: blur_label.clone(),
        fps_label: fps_label.clone(),
        downscale_label: downscale_label.clone(),
        suppress_sliders: Rc::new(Cell::new(false)),
        delay_picker: definerc_core::config::DelayPicker::from_now(),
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
        preview_id: 0,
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
    {
        // The controls show what was stored, without telling the app again.
        let state = app.borrow_mut();
        let chosen = state.alerts.clone();
        state.warning_check.set_checked(chosen.warning);
        state.pixel_check.set_checked(chosen.pixel);
        state.sound_check.set_checked(chosen.sound);
        state.toast_check.set_checked(chosen.toast);
        state.osd_check.set_checked(chosen.osd);
        state.sound_combo.set_selected(chosen.sound_kind as usize);
        state.sound_file_input.set_text(&chosen.sound_file);
    }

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
    let frame_sender = ui.tasks().channel(move |message: (u64, preview::Frame)| {
        with(Rc::clone(&frame_app), Rc::clone(&frame_later), move |app| {
            app.on_preview_frame(message)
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
        warning_check.on_toggle(move |on| {
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.warning = on;
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        pixel_check.on_toggle(move |on| {
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.pixel = on;
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        sound_check.on_toggle(move |on| {
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.sound = on;
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        toast_check.on_toggle(move |on| {
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.toast = on;
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        osd_check.on_toggle(move |on| {
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.osd = on;
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        sound_combo.on_select(move |index| {
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.sound_kind = (index as u8).min(alerts::SOUND_CUSTOM);
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        sound_file_input.on_change(move |text| {
            let text = text.to_string();
            with(Rc::clone(&app), Rc::clone(&later), move |app| {
                app.alerts.sound_file = alerts::resolve_custom(&text);
                app.apply_alerts();
            })
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        test_button.on_click(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.test_alerts()));
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        delay_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let mut settings = state.settings;
                    settings.delay_ms = App::snapped_ms(value);
                    state.apply_settings(settings);
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        let max_slider = delay_max_slider.clone();
        delay_min_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            let max_slider = max_slider.clone();
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let mut settings = state.settings;
                    let old_max = settings.delay_max_ms;
                    settings.delay_min_ms = App::snapped_ms(value);
                    settings.delay_max_ms = settings.delay_max_ms.max(settings.delay_min_ms);
                    state.apply_settings(settings);
                    if settings.delay_max_ms != old_max {
                        set_slider_quiet(&max_slider, settings.delay_max_ms as f64 / 1000.0, &suppress);
                    }
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        let min_slider = delay_min_slider.clone();
        delay_max_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            let min_slider = min_slider.clone();
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let mut settings = state.settings;
                    let old_min = settings.delay_min_ms;
                    settings.delay_max_ms = App::snapped_ms(value);
                    settings.delay_min_ms = settings.delay_min_ms.min(settings.delay_max_ms);
                    state.apply_settings(settings);
                    if settings.delay_min_ms != old_min {
                        set_slider_quiet(&min_slider, settings.delay_min_ms as f64 / 1000.0, &suppress);
                    }
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        let min_slider = delay_min_slider.clone();
        let max_slider = delay_max_slider.clone();
        delay_random_toggle.on_toggle(move |on| {
            let suppress = Rc::clone(&suppress);
            let min_slider = min_slider.clone();
            let max_slider = max_slider.clone();
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let mut settings = state.settings;
                    if on && settings.delay_min_ms == settings.delay_max_ms {
                        // Upgrading an old fixed-delay config: open a usable
                        // interval around the current delay.
                        settings.delay_min_ms = settings.delay_ms.saturating_sub(3_000);
                        settings.delay_max_ms = (settings.delay_ms + 3_000).min(definerc_core::config::MAX_DELAY_MS);
                    }
                    settings.delay_random = on;
                    state.fixed_delay_stack.set_visible(!on);
                    state.range_delay_stack.set_visible(on);
                    state.apply_settings(settings);
                    if on {
                        set_slider_quiet(&min_slider, settings.delay_min_ms as f64 / 1000.0, &suppress);
                        set_slider_quiet(&max_slider, settings.delay_max_ms as f64 / 1000.0, &suppress);
                    }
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
                    let mut settings = state.settings;
                    settings.blur_pct = value.round().clamp(0.0, 100.0) as u32;
                    state.apply_settings(settings);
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
                    let mut settings = state.settings;
                    settings.max_fps = value.round().clamp(0.0, 30.0) as u32;
                    state.apply_settings(settings);
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        let suppress = Rc::clone(&app.borrow().suppress_sliders);
        downscale_slider.on_change(move |value| {
            let suppress = Rc::clone(&suppress);
            with(Rc::clone(&app), Rc::clone(&later), move |state| {
                if !suppress.get() {
                    let mut settings = state.settings;
                    settings.downscale = value.round().clamp(0.0, 8.0) as u32;
                    state.apply_settings(settings);
                }
            });
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        preview_button.on_click(move || {
            with(Rc::clone(&app), Rc::clone(&later), |app| app.preview_indicator())
        });
    }
    {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        quit_button.on_click(move || with(Rc::clone(&app), Rc::clone(&later), |app| app.quit()));
    }
    if updater::enabled() {
        let update_app = Rc::clone(&app);
        let update_later = Rc::clone(&later);
        let update_sender = ui.tasks().channel(move |result| {
            with(Rc::clone(&update_app), Rc::clone(&update_later), move |app| {
                app.on_update_available(result)
            })
        });
        let first = update_sender.clone();
        ui.tasks().after(Duration::from_secs(30), move || {
            let _ = std::thread::spawn(move || {
                let result = updater::check_and_prepare();
                let _ = first.send(result);
            });
        });
        ui.tasks().every(Duration::from_secs(3600), move || {
            let sender = update_sender.clone();
            let _ = std::thread::spawn(move || {
                let result = updater::check_and_prepare();
                let _ = sender.send(result);
            });
        });
    }

    // The tray icon looks like Windows 10's location-in-use indicator, and the
    // main window only opens after twenty clicks on it.
    let tray = {
        let app = Rc::clone(&app);
        let later = Rc::clone(&later);
        tray::Tray::new(
            TRAY_ICON,
            "你的位置正在使用中",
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
    // Registered even for a hidden start: opening from the tray needs the
    // ScrollViewer fitted to the real client size.
    let scroll_resize = scroll.clone();
    window.on_resize(move |_| fit_scroll(&scroll_resize, hwnd));
    if !hidden || app.borrow().tray.is_none() {
        app.borrow_mut().visible = true;
        window.show();
        fit_scroll(&scroll, hwnd);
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
