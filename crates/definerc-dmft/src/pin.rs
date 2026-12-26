//! Attribute objects the transform exposes for its output streams.
//!
//! The pipeline reads `MF_DEVICESTREAM_*` attributes from them and sends pin
//! level KS controls (focus, exposure, ...) through their `IKsControl`, which
//! is forwarded to the matching upstream (driver proxy) pin.

use std::ffi::c_void;

use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::*;
use windows_core::{implement, GUID, Interface, Result};

use definerc_core::sys::wide;

#[implement(IMFAttributes, IKsControl)]
pub struct PinAttributes {
    pub attrs: IMFAttributes,
    /// Pin level control of the upstream stream this output is connected to.
    pub ks: Option<IKsControl>,
}

impl PinAttributes {
    /// Create the attribute store of an output stream.
    pub fn create(
        ks: Option<IKsControl>,
        stream_id: u32,
        category: GUID,
        frame_source_types: Option<u32>,
    ) -> Result<IMFAttributes> {
        let mut store: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut store, 8)? };
        let store = store.ok_or(windows::Win32::Foundation::E_OUTOFMEMORY)?;
        unsafe {
            store.SetUINT32(&MFT_SUPPORT_DYNAMIC_FORMAT_CHANGE, 1)?;
            let url = wide("DefinerC_Dmft");
            store.SetString(&MFT_ENUM_HARDWARE_URL_Attribute, windows_core::PCWSTR(url.as_ptr()))?;
            store.SetUINT32(&MF_TRANSFORM_ASYNC, 1)?;
            store.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &category)?;
            store.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, stream_id)?;
            if let Some(types) = frame_source_types {
                store.SetUINT32(&MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES, types)?;
            }
        }
        let unknown: windows_core::IUnknown = PinAttributes { attrs: store, ks }.into();
        unknown.cast::<IMFAttributes>()
    }
}

definerc_core::impl_attrs_forward!(PinAttributes_Impl);

impl IKsControl_Impl for PinAttributes_Impl {
    fn KsProperty(
        &self,
        property: *const KSIDENTIFIER,
        propertylength: u32,
        propertydata: *mut c_void,
        datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        let ks = self.ks.clone().ok_or(E_NOTIMPL)?;
        unsafe { ks.KsProperty(property, propertylength, propertydata, datalength, bytesreturned) }
    }

    fn KsMethod(
        &self,
        method: *const KSIDENTIFIER,
        methodlength: u32,
        methoddata: *mut c_void,
        datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        let ks = self.ks.clone().ok_or(E_NOTIMPL)?;
        unsafe { ks.KsMethod(method, methodlength, methoddata, datalength, bytesreturned) }
    }

    fn KsEvent(
        &self,
        event: *const KSIDENTIFIER,
        eventlength: u32,
        eventdata: *mut c_void,
        datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        let ks = self.ks.clone().ok_or(E_NOTIMPL)?;
        unsafe { ks.KsEvent(event, eventlength, eventdata, datalength, bytesreturned) }
    }
}
