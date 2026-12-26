//! DefinerC virtual camera — Media Foundation in-proc COM server.
//!
//! Windows loads `definerc_cam.dll` inside Frame Server when an application
//! opens the "DefinerC Windows Virtual Camera" device. The media source
//! emits 5 seconds of pure black, then passes frames from the physical camera
//! through, and reports its phase to the tray application over a named pipe.

mod attributes;
mod convert;
mod report;
mod source;
mod stream;
mod sys;

use std::ffi::c_void;
use std::sync::Mutex;

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_POINTER, S_FALSE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows_core::{implement, GUID, HRESULT, Result};

use crate::attributes::impl_attrs_forward;
use crate::source::create_media_source;
use crate::sys::mf_err;

/// {6D3F1E2A-7B4C-4F8E-9A61-2C5D8E0B7F34}
pub const CLSID_DefinerC_CAM: GUID =
    GUID::from_u128(0x6d3f1e2a_7b4c_4f8e_9a61_2c5d8e0b7f34);
pub const CLSID_DefinerC_CAM_STR: &str = "{6D3F1E2A-7B4C-4F8E-9A61-2C5D8E0B7F34}";
pub const FRIENDLY_NAME: &str = "DefinerC";

fn make_activation_attributes() -> Result<IMFAttributes> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 4)? };
    let attrs = attrs_opt.ok_or_else(|| mf_err(windows::Win32::Foundation::E_FAIL))?;
    unsafe {
        attrs.SetUINT32(&MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, 1)?;
        attrs.SetGUID(&MFT_TRANSFORM_CLSID_Attribute, &CLSID_DefinerC_CAM)?;
    }
    Ok(attrs)
}

/// The object Frame Server activates for our virtual camera. It implements
/// `IMFActivate`; `ActivateObject` hands out the actual media source.
#[implement(IMFActivate)]
struct Activator {
    attrs: IMFAttributes,
    source: Mutex<Option<IMFMediaSource>>,
}

impl_attrs_forward!(Activator_Impl);

impl IMFActivate_Impl for Activator_Impl {
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = std::ptr::null_mut() };

        let source = create_media_source(&self.attrs)?;
        *self.source.lock().unwrap() = Some(source.clone());

        let unknown: windows_core::IUnknown = source.into();
        let hr = unsafe { windows_core::Interface::query(&unknown, riid, ppv) };
        hr.ok()
    }

    fn ShutdownObject(&self) -> Result<()> {
        Ok(())
    }

    fn DetachObject(&self) -> Result<()> {
        self.source.lock().unwrap().take();
        Ok(())
    }
}

fn new_activator() -> Result<IMFActivate> {
    let attrs = make_activation_attributes()?;
    let activator: IMFActivate = Activator {
        attrs,
        source: Mutex::new(None),
    }
    .into();
    Ok(activator)
}

#[implement(IClassFactory)]
struct ClassFactory;

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: windows_core::Ref<windows_core::IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if !punkouter.is_null() {
            return Err(windows::Win32::Foundation::CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() || ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppvobject = std::ptr::null_mut() };

        let activator = new_activator()?;
        let unknown: windows_core::IUnknown = activator.into();
        let hr = unsafe { windows_core::Interface::query(&unknown, riid, ppvobject) };
        hr.ok()
    }

    fn LockServer(&self, _flock: windows_core::BOOL) -> Result<()> {
        Ok(())
    }
}

#[no_mangle]
pub extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() {
        return E_POINTER;
    }
    unsafe { *ppv = std::ptr::null_mut() };
    if rclsid.is_null() || riid.is_null() {
        return E_POINTER;
    }
    if unsafe { *rclsid } != CLSID_DefinerC_CAM {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = ClassFactory.into();
    let unknown: windows_core::IUnknown = factory.into();
    unsafe { windows_core::Interface::query(&unknown, riid, ppv) }
}

/// We keep the DLL resident while Frame Server has it loaded; there is no
/// benefit in tearing it down and reloading it between camera sessions.
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[no_mangle]
pub extern "system" fn DefinerCCamPing() -> u32 {
    0x5045_4550 // "PEEP"
}
