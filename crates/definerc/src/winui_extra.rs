//! The few WinUI 3 calls that `naui-winui3`'s projection does not carry.
//!
//! The projection holds what naui uses. The interfaces here are written by
//! hand, in the order the Windows App SDK metadata (2.5.1, and the same in
//! 1.6) gives them, and each is asked for at run time: on a runtime that lacks
//! the interface nothing is made of it.

use windows::UI::Color;
use windows_core::imp::{define_interface, interface_hierarchy};
use windows_core::{Interface, HRESULT};

/// `Microsoft.UI.Xaml.Application.DispatcherShutdownMode`.
///
/// The default, `OnLastWindowClose`, ends the app when its last window is
/// closed. A tray app hides its window instead of closing it, and must go on
/// running then, so `OnExplicitShutdown` is set: only `Application::Exit` ends
/// the app. (Windows App SDK 1.5 and later.)
pub fn keep_running_after_last_window() {
    const ON_EXPLICIT_SHUTDOWN: i32 = 1;
    let Ok(app) = naui_winui3::Microsoft::UI::Xaml::Application::Current() else {
        return;
    };
    let Ok(app) = app.cast::<IApplication3>() else {
        return;
    };
    // SAFETY: `IApplication3` has the getter and the setter, in this order, in
    // the metadata; the call is made on the UI thread that owns the app.
    unsafe {
        let _ = (Interface::vtable(&app).SetDispatcherShutdownMode)(
            Interface::as_raw(&app),
            ON_EXPLICIT_SHUTDOWN,
        );
    }
}

define_interface!(IApplication3, IApplication3_Vtbl, 0xbe941595_61fe_5b36_a3d3_962a647d7c6f);
interface_hierarchy!(IApplication3, windows_core::IUnknown, windows_core::IInspectable);

#[repr(C)]
pub struct IApplication3_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    DispatcherShutdownMode: usize,
    pub SetDispatcherShutdownMode:
        unsafe extern "system" fn(*mut core::ffi::c_void, i32) -> HRESULT,
}

// `Microsoft.UI.Composition.ICompositionSupportsSystemBackdrop`: what a system
// backdrop (Mica, Acrylic) is attached to. The window itself is one: its
// backdrop is a composition brush, the theme color by default.
define_interface!(
    ISystemBackdropTarget,
    ISystemBackdropTarget_Vtbl,
    0x397dafe4_b6c2_5bb9_951d_f5707de8b7bc
);
interface_hierarchy!(ISystemBackdropTarget, windows_core::IUnknown, windows_core::IInspectable);

#[repr(C)]
pub struct ISystemBackdropTarget_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    SystemBackdrop: usize,
    pub SetSystemBackdrop:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut core::ffi::c_void) -> HRESULT,
}

// `Microsoft.UI.Composition.ICompositor`, as far as `CreateColorBrush`: after
// `Commit` come the two overloads of it, the one without a color first.
define_interface!(ICompositor, ICompositor_Vtbl, 0x95213c13_c4cb_57de_b267_d21ab901ae38);
interface_hierarchy!(ICompositor, windows_core::IUnknown, windows_core::IInspectable);

#[repr(C)]
pub struct ICompositor_Vtbl {
    pub base__: windows_core::IInspectable_Vtbl,
    Commit: usize,
    CreateColorBrush: usize,
    pub CreateColorBrushWithColor: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        Color,
        *mut *mut core::ffi::c_void,
    ) -> HRESULT,
}

/// Makes the window show what is behind it wherever its content is transparent:
/// its backdrop brush is replaced by a fully transparent one. The brush is
/// returned so that it can be kept alive with the window.
pub fn clear_background(
    window: &naui_winui3::Microsoft::UI::Xaml::Window,
) -> Option<naui_winui3::Microsoft::UI::Composition::CompositionBrush> {
    let compositor = window.Compositor().ok()?;
    let target = window.cast::<ISystemBackdropTarget>().ok()?;
    let compositor = compositor.cast::<ICompositor>().ok()?;
    let mut brush = std::ptr::null_mut();
    // SAFETY: the vtables are those of the metadata; every pointer is to a live
    // object on the UI thread, and the returned reference is adopted below.
    unsafe {
        if (Interface::vtable(&compositor).CreateColorBrushWithColor)(
            Interface::as_raw(&compositor),
            Color { A: 0, R: 0, G: 0, B: 0 },
            &mut brush,
        )
        .is_err()
            || brush.is_null()
        {
            return None;
        }
        let brush = naui_winui3::Microsoft::UI::Composition::CompositionBrush::from_raw(brush);
        (Interface::vtable(&target).SetSystemBackdrop)(
            Interface::as_raw(&target),
            Interface::as_raw(&brush),
        )
        .is_ok()
        .then_some(brush)
    }
}
