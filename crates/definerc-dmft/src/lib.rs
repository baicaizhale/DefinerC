//! DefinerC device MFT (DMFT).
//!
//! Windows' camera pipeline (the Device Transform Manager inside the device
//! source) inserts this transform between the camera's driver proxy and every
//! application that opens the camera. It is a pure pass-through except during
//! the first seconds of a capture session, when the frames are replaced by
//! black ones. Because it sits in the pipeline itself, no application needs to
//! know about it or select anything: every camera, every program.
//!
//! Protocol reference: Microsoft's "Device MFT Design Guide" and the
//! `sampledevicemft` sample the DTM was built against:
//!
//! * input streams mirror the output streams of the upstream component (one
//!   per stream, same ids, same media types); each gets one output stream
//! * the DTM pushes samples with `ProcessInput` and pulls them with
//!   `ProcessOutput` after we raise `METransformHaveOutput`
//! * the input sample reference is handed to us unreleased and exactly one
//!   reference per sample must leave through `ProcessOutput`
//! * output state changes (`SetOutputStreamState`) are completed asynchronously:
//!   we ask the DTM to change our input (`METransformInputStreamStateChanged`)
//!   and wait for its `SetInputStreamState` call
//!
//! This code runs inside a Windows camera process: a crash would take the
//! camera down for every program, so every entry point is panic-guarded and
//! nothing here may block the streaming path.

pub mod pin;
pub mod transform;

use std::ffi::c_void;

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, S_FALSE};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows_core::{implement, Interface, Result, GUID, HRESULT, IUnknown, Ref};

pub use transform::DeviceMft;

/// {20195221-D3E8-4105-9AAB-877ABFEF000E}
pub const CLSID_DEFINERC_DMFT: GUID = GUID::from_u128(0x20195221_d3e8_4105_9aab_877abfef000e);
pub const CLSID_DEFINERC_DMFT_STR: &str = "{20195221-D3E8-4105-9AAB-877ABFEF000E}";
pub const DMFT_FRIENDLY_NAME: &str = "DefinerC Camera Guard";

/// Magic + version returned by `DefinerCDmftPing`, lets the installer
/// verify it is talking to our DLL: high 16 bits 0x5045, then major.minor.
pub const PING_MAGIC: u32 = 0x5045_0000;
pub const PING_VERSION: u32 = 0x0000_0100;

#[implement(IClassFactory)]
struct ClassFactory;

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<IUnknown>,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> Result<()> {
        if !punkouter.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = std::ptr::null_mut() };
        transform::guarded("CreateInstance", || {
            let unknown = transform::create()?;
            let hr = unsafe { Interface::query(&unknown, riid, ppv) };
            hr.ok()
        })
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
    if unsafe { *rclsid } != CLSID_DEFINERC_DMFT {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    transform::guarded("DllGetClassObject", || {
        definerc_core::log::log("DllGetClassObject: creating class factory");
        let factory: IClassFactory = ClassFactory.into();
        let unknown: IUnknown = factory.into();
        Ok(unsafe { Interface::query(&unknown, riid, ppv) })
    })
    .unwrap_or(windows::Win32::Foundation::E_FAIL)
}

/// The transform lives as long as the camera pipeline; unloading the DLL
/// underneath Frame Server has no benefit and some risk, so it stays resident.
#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[no_mangle]
pub extern "system" fn DefinerCDmftPing() -> u32 {
    PING_MAGIC | PING_VERSION
}
