//! The indicator in the top-left corner of the screen.
//!
//! A WinUI 3 window without frame: always on top, letting mouse clicks through
//! to what is under it, never taking the focus and without a taskbar button.
//! naui draws on it (a `Canvas`), so the look is the same code as everywhere
//! else in the app.
//!
//! The window is made by hand rather than with `Ui::window` because naui's
//! windows come with a title bar and an opaque backdrop, both of which this one
//! must not have.

use std::cell::Cell;
use std::rc::Rc;

use naui::{AsWidget, Canvas, Color, Painter, Point, Rect, Sizing, Ui};
use naui_winui3::Microsoft::UI::Windowing::{AppWindow, OverlappedPresenter};
use naui_winui3::{IWindowNative, Microsoft::UI::Xaml::Window as XamlWindow};
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateEllipticRgn, CreateRectRgn, DeleteObject, GetMonitorInfoW, MonitorFromPoint,
    MonitorFromWindow, SetWindowRgn, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, RGN_OR, HRGN,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowLongPtrW, IsWindow, SetWindowLongPtrW, SetWindowPos,
    GWL_EXSTYLE, HTTRANSPARENT, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, WM_NCHITTEST,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

use crate::winui_extra;

/// The window's side, in logical pixels.
const SIZE: f64 = 44.0;
/// Distance from the screen's corner.
const MARGIN: f64 = 6.0;

/// The red of the warning.
const RED: Color = Color::rgb(0xe5, 0x39, 0x35);
/// The light red of the dot.
const LIGHT_RED: Color = Color::rgb(0xf2, 0x8b, 0x82);
const WHITE: Color = Color::rgb(0xff, 0xff, 0xff);
/// The grey of the disguised pixel: visible on a white board and on a dark
/// desktop alike, and unremarkable in both.
const GREY: Color = Color::rgb(0x80, 0x80, 0x80);
/// Where the disguised pixel sits inside the window, and how big it is.
const PIXEL_X: f64 = 33.0;
const PIXEL_Y: f64 = 33.0;
const PIXEL_SIZE: f64 = 2.0;
/// Where on the screen the window goes when only the pixel is shown: somewhere
/// in the middle of the panel, where a stuck pixel would plausibly be.
const PIXEL_SCREEN_X: f64 = 0.63;
const PIXEL_SCREEN_Y: f64 = 0.41;

/// What the indicator shows. The parts are independent: any of them can be on
/// while the others are off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    /// A camera was just opened: its picture is still black.
    pub warning: bool,
    /// A camera is in use and its picture is flowing.
    pub dot: bool,
    /// A few pixels that pass for a defect of the panel.
    pub pixel: bool,
}

impl Look {
    pub fn is_empty(&self) -> bool {
        !self.warning && !self.dot && !self.pixel
    }
}

pub struct Hud {
    window: XamlWindow,
    app_window: AppWindow,
    hwnd: HWND,
    canvas: Canvas,
    look: Rc<Cell<Option<Look>>>,
    /// The transparent backdrop. It must live as long as the window.
    backdrop: Option<naui_winui3::Microsoft::UI::Composition::CompositionBrush>,
    /// `Window::Activate` was called once: XAML only renders after it.
    activated: bool,
    shown: bool,
}

fn draw(painter: &mut Painter, look: Option<Look>) {
    let Some(look) = look else { return };
    if look.warning {
        let center = Point::new(SIZE / 2.0, SIZE / 2.0);
        painter.fill_circle(center, SIZE * 0.40, RED);
        // A thin light ring keeps the badge apart from dark backgrounds.
        painter.stroke_circle(center, SIZE * 0.40 - 0.75, WHITE, 1.5);
        // The exclamation mark, drawn as shapes so that it is bold.
        let top = center.y - SIZE * 0.23;
        let bottom = center.y + SIZE * 0.10;
        let bar = [
            Point::new(center.x - SIZE * 0.060, top),
            Point::new(center.x + SIZE * 0.060, top),
            Point::new(center.x + SIZE * 0.030, bottom),
            Point::new(center.x - SIZE * 0.030, bottom),
        ];
        painter.fill_polygon(&bar, WHITE);
        painter.fill_circle(
            Point::new(center.x, center.y + SIZE * 0.21),
            SIZE * 0.058,
            WHITE,
        );
    }
    if look.dot {
        painter.fill_circle(Point::new(14.0, 14.0), 6.0, LIGHT_RED);
    }
    if look.pixel {
        painter.fill_rect(
            Rect::new(PIXEL_X, PIXEL_Y, PIXEL_SIZE, PIXEL_SIZE),
            GREY,
        );
    }
}

impl Hud {
    /// Creates the indicator, hidden. Call it on the UI thread.
    pub fn new(ui: &Ui) -> naui::Result<Hud> {
        let window = XamlWindow::new().map_err(|e| naui::Error::new("create the indicator window", e.message()))?;
        let _ = window.SetTitle(&windows_core::HSTRING::from("DefinerC"));
        let app_window = window
            .AppWindow()
            .map_err(|e| naui::Error::new("get the indicator's AppWindow", e.message()))?;
        // A WinUI window is visible the moment it is created, at the runtime's
        // default size (about 1280x744 DIP). Hide it at once so the empty frame
        // never sits on top of the user's screen before the first indicator is
        // shown.
        let _ = app_window.Hide();
        let _ = app_window.MoveAndResize(windows::Graphics::RectInt32 {
            X: 0,
            Y: 0,
            Width: 1,
            Height: 1,
        });
        // A presenter without frame, title bar or caption buttons (the kind a
        // context menu gets).
        let presenter = OverlappedPresenter::CreateForContextMenu()
            .map_err(|e| naui::Error::new("create the indicator's presenter", e.message()))?;
        app_window
            .SetPresenter(&presenter)
            .map_err(|e| naui::Error::new("remove the indicator's frame", e.message()))?;
        // Not in Alt+Tab and the task switcher.
        let _ = app_window.SetIsShownInSwitchers(false);
        let _ = presenter.SetBorderAndTitleBar(false, false);
        let _ = presenter.SetIsAlwaysOnTop(true);
        let _ = presenter.SetIsResizable(false);
        let _ = presenter.SetIsMinimizable(false);
        let _ = presenter.SetIsMaximizable(false);

        let canvas = ui.canvas()?;
        canvas.set_sizing(Sizing::fixed(SIZE, SIZE));
        let look = Rc::new(Cell::new(None));
        let drawn = Rc::clone(&look);
        canvas.on_draw(move |painter| draw(painter, drawn.get()));
        window
            .SetContent(&canvas.as_widget().as_backend().native_element())
            .map_err(|e| naui::Error::new("fill the indicator window", e.message()))?;

        let native = window
            .cast::<IWindowNative>()
            .map_err(|e| naui::Error::new("get the indicator's window handle", e.message()))?;
        // SAFETY: the handle is read on the UI thread that owns the window.
        let hwnd = unsafe { native.WindowHandle() }
            .map_err(|e| naui::Error::new("get the indicator's window handle", e.message()))?;
        // SAFETY: all calls take the handle of a window alive on this thread.
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let wanted = WS_EX_TOPMOST.0
                | WS_EX_TOOLWINDOW.0
                | WS_EX_NOACTIVATE.0;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ((style | wanted) & !WS_EX_APPWINDOW.0) as isize);
            // Let every click through to what is under the indicator.
            SetWindowSubclass(hwnd, Some(pass_clicks_through), SUBCLASS_ID, 0);
        }
        let backdrop = winui_extra::clear_background(&window);

        Ok(Hud {
            window,
            app_window,
            hwnd,
            canvas,
            look,
            backdrop,
            activated: false,
            shown: false,
        })
    }

    /// Where the window goes: the top-left of the screen the user is working on
    /// (the one with the foreground window), the primary screen otherwise. With
    /// only the disguised pixel on, it goes to the middle of that screen
    /// instead, where a stuck pixel would plausibly be.
    /// Returns (x, y, size) in physical pixels.
    fn place(&self, look: Look) -> (i32, i32, i32) {
        // SAFETY: queries and one move of this window, on its own thread.
        unsafe {
            let foreground = GetForegroundWindow();
            let monitor = if IsWindow(Some(foreground)).as_bool() {
                MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST)
            } else {
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
            };
            let monitor = if monitor.is_invalid() {
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
            } else {
                monitor
            };
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(monitor, &mut info);
            // Move first: the window's DPI is that of the screen it is on.
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                info.rcMonitor.left,
                info.rcMonitor.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let scale = GetDpiForWindow(self.hwnd).max(96) as f64 / 96.0;
            let size = (SIZE * scale).round() as i32;
            let margin = (MARGIN * scale).round() as i32;
            if look.warning || look.dot {
                return (info.rcMonitor.left + margin, info.rcMonitor.top + margin, size);
            }
            let width = (info.rcMonitor.right - info.rcMonitor.left) as f64;
            let height = (info.rcMonitor.bottom - info.rcMonitor.top) as f64;
            let x = info.rcMonitor.left + (width * PIXEL_SCREEN_X).round() as i32
                - (PIXEL_X * scale).round() as i32;
            let y = info.rcMonitor.top + (height * PIXEL_SCREEN_Y).round() as i32
                - (PIXEL_Y * scale).round() as i32;
            (x, y, size)
        }
    }

    /// Shows `look`, or hides the indicator with `None`.
    pub fn show(&mut self, look: Option<Look>) -> naui::Result<()> {
        let look = look.filter(|look| !look.is_empty());
        let Some(look) = look else {
            self.hide();
            return Ok(());
        };
        let was_shown = self.shown;
        let changed = self.look.replace(Some(look)) != Some(look);
        if changed {
            self.canvas.redraw();
        }
        if !self.shown || changed {
            let (x, y, size) = self.place(look);
            if !self.activated {
                // XAML starts rendering at the first Activate; the window cannot
                // take the focus (WS_EX_NOACTIVATE).
                self.window
                    .Activate()
                    .map_err(|e| naui::Error::new("show the indicator", e.message()))?;
                self.activated = true;
            }
            self.app_window
                .MoveAndResize(windows::Graphics::RectInt32 { X: x, Y: y, Width: size, Height: size })
                .map_err(|e| naui::Error::new("place the indicator", e.message()))?;
            self.app_window
                .Show()
                .map_err(|e| naui::Error::new("show the indicator", e.message()))?;
            self.shown = true;
        }
        // The runtime paints an opaque background behind the content, so what
        // is not part of the picture is cut away with a window region. Only
        // re-apply it when the look changes: doing it on every blink makes the
        // indicator flicker.
        if changed || !was_shown {
            // SAFETY: the handle is this window's, on its own thread.
            unsafe {
                let scale = GetDpiForWindow(self.hwnd).max(96) as f64 / 96.0;
                let region = region_for(look, scale);
                if !region.is_invalid() {
                    let _ = SetWindowRgn(self.hwnd, Some(region), true);
                }
            }
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.shown {
            let _ = self.app_window.Hide();
            self.shown = false;
        }
        self.look.set(None);
    }

    /// Closes the window for good (when the app ends).
    pub fn close(&mut self) {
        // SAFETY: the handle is this window's, on its own thread.
        unsafe {
            let _ = RemoveWindowSubclass(self.hwnd, Some(pass_clicks_through), SUBCLASS_ID);
        }
        // XAML must not destroy a window while its content is still attached.
        let _ = self.window.SetContent(None);
        let _ = self.window.Close();
        self.shown = false;
    }
}

const SUBCLASS_ID: usize = 1;

/// Answers "nothing of mine is under the pointer" for the indicator, so that
/// the click goes on to the window beneath.
unsafe extern "system" fn pass_clicks_through(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// A circular region around a point given in logical pixels.
fn circle(center: (f64, f64), radius: f64, scale: f64) -> HRGN {
    let cx = (center.0 * scale).round() as i32;
    let cy = (center.1 * scale).round() as i32;
    let r = (radius * scale).round() as i32;
    // SAFETY: creates a region and nothing else.
    unsafe { CreateEllipticRgn(cx - r, cy - r, cx + r, cy + r) }
}

/// The part of the window that is the picture itself: the union of whatever is
/// switched on.
fn region_for(look: Look, scale: f64) -> HRGN {
    // One physical pixel inside the drawn edge: the anti-aliased fringe would
    // otherwise blend with the window's own background.
    let fringe = 1.0 / scale;
    // SAFETY: regions created here are either handed to SetWindowRgn (which
    // takes ownership) or deleted again below.
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        let add = |part: HRGN| {
            if !part.is_invalid() {
                let _ = CombineRgn(Some(region), Some(region), Some(part), RGN_OR);
                let _ = DeleteObject(part.into());
            }
        };
        if look.warning {
            add(circle((SIZE / 2.0, SIZE / 2.0), SIZE * 0.40 - fringe, scale));
        }
        if look.dot {
            add(circle((14.0, 14.0), 6.0 - fringe, scale));
        }
        if look.pixel {
            let left = (PIXEL_X * scale).floor() as i32;
            let top = (PIXEL_Y * scale).floor() as i32;
            let side = (PIXEL_SIZE * scale).round().max(2.0) as i32;
            add(CreateRectRgn(left, top, left + side, top + side));
        }
        region
    }
}
