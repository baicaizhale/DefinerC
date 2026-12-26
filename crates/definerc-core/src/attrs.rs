//! Forwards `IMFAttributes` to an inner attribute store.
//!
//! The device MFT exposes pin attribute objects that are both `IMFAttributes`
//! and `IKsControl`. Rather than duplicating the MF attribute store, the object
//! keeps an `IMFAttributes` created by `MFCreateAttributes` in a field named
//! `attrs` and forwards every call to it through its vtable.
//!
//! Usage: `impl_attrs_forward!(MyType_Impl);` — requires `MyType` to have a
//! field `attrs: IMFAttributes`.

use std::ffi::c_void;

use windows::Win32::Media::MediaFoundation::{IMFAttributes, IMFAttributes_Vtbl};

pub fn vt_raw(attrs: &IMFAttributes) -> (&IMFAttributes_Vtbl, *mut c_void) {
    (
            windows_core::Interface::vtable(attrs),
        windows_core::Interface::as_raw(attrs),
    )
}

#[macro_export]
macro_rules! impl_attrs_forward {
    ($ty:ty) => {
        impl windows::Win32::Media::MediaFoundation::IMFAttributes_Impl for $ty {
            fn GetItem(
                &self,
                guidkey: *const windows_core::GUID,
                pvalue: *mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT,
            ) -> windows_core::Result<()> {
                if pvalue.is_null() {
                    return Err(windows_core::Error::from_hresult(
                        windows::Win32::Foundation::E_POINTER,
                    ));
                }
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetItem)(raw, guidkey, pvalue) }.ok()
            }
            fn GetItemType(
                &self,
                guidkey: *const windows_core::GUID,
            ) -> windows_core::Result<windows::Win32::Media::MediaFoundation::MF_ATTRIBUTE_TYPE> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = unsafe { std::mem::zeroed() };
                unsafe { (vt.GetItemType)(raw, guidkey, &mut v) }
                    .ok()
                    .map(|_| v)
            }
            fn CompareItem(
                &self,
                guidkey: *const windows_core::GUID,
                value: *const windows::Win32::System::Com::StructuredStorage::PROPVARIANT,
            ) -> windows_core::Result<windows_core::BOOL> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut r = windows_core::BOOL(0);
                unsafe { (vt.CompareItem)(raw, guidkey, value, &mut r) }
                    .ok()
                    .map(|_| r)
            }
            fn Compare(
                &self,
                ptheirs: windows_core::Ref<windows::Win32::Media::MediaFoundation::IMFAttributes>,
                matchtype: windows::Win32::Media::MediaFoundation::MF_ATTRIBUTES_MATCH_TYPE,
            ) -> windows_core::Result<windows_core::BOOL> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let theirs = ptheirs
                    .as_ref()
                    .map(|p| windows_core::Interface::as_raw(p) as *mut c_void)
                    .unwrap_or(std::ptr::null_mut());
                let mut r = windows_core::BOOL(0);
                unsafe { (vt.Compare)(raw, theirs, matchtype, &mut r) }
                    .ok()
                    .map(|_| r)
            }
            fn GetUINT32(&self, guidkey: *const windows_core::GUID) -> windows_core::Result<u32> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = 0u32;
                unsafe { (vt.GetUINT32)(raw, guidkey, &mut v) }.ok().map(|_| v)
            }
            fn GetUINT64(&self, guidkey: *const windows_core::GUID) -> windows_core::Result<u64> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = 0u64;
                unsafe { (vt.GetUINT64)(raw, guidkey, &mut v) }.ok().map(|_| v)
            }
            fn GetDouble(&self, guidkey: *const windows_core::GUID) -> windows_core::Result<f64> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = 0f64;
                unsafe { (vt.GetDouble)(raw, guidkey, &mut v) }.ok().map(|_| v)
            }
            fn GetGUID(
                &self,
                guidkey: *const windows_core::GUID,
            ) -> windows_core::Result<windows_core::GUID> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = unsafe { std::mem::zeroed() };
                unsafe { (vt.GetGUID)(raw, guidkey, &mut v) }.ok().map(|_| v)
            }
            fn GetStringLength(&self, guidkey: *const windows_core::GUID) -> windows_core::Result<u32> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = 0u32;
                unsafe { (vt.GetStringLength)(raw, guidkey, &mut v) }
                    .ok()
                    .map(|_| v)
            }
            fn GetString(
                &self,
                guidkey: *const windows_core::GUID,
                pwszvalue: windows_core::PWSTR,
                cchbufsize: u32,
                pcchlength: *mut u32,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetString)(raw, guidkey, pwszvalue, cchbufsize, pcchlength) }.ok()
            }
            fn GetAllocatedString(
                &self,
                guidkey: *const windows_core::GUID,
                ppwszvalue: *mut windows_core::PWSTR,
                pcchlength: *mut u32,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetAllocatedString)(raw, guidkey, ppwszvalue, pcchlength) }.ok()
            }
            fn GetBlobSize(&self, guidkey: *const windows_core::GUID) -> windows_core::Result<u32> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = 0u32;
                unsafe { (vt.GetBlobSize)(raw, guidkey, &mut v) }.ok().map(|_| v)
            }
            fn GetBlob(
                &self,
                guidkey: *const windows_core::GUID,
                pbuf: *mut u8,
                cbbufsize: u32,
                pcbblobsize: *mut u32,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetBlob)(raw, guidkey, pbuf, cbbufsize, pcbblobsize) }.ok()
            }
            fn GetAllocatedBlob(
                &self,
                guidkey: *const windows_core::GUID,
                ppbuf: *mut *mut u8,
                pcbsize: *mut u32,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetAllocatedBlob)(raw, guidkey, ppbuf, pcbsize) }.ok()
            }
            fn GetUnknown(
                &self,
                guidkey: *const windows_core::GUID,
                riid: *const windows_core::GUID,
                ppv: *mut *mut c_void,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetUnknown)(raw, guidkey, riid, ppv) }.ok()
            }
            fn SetItem(
                &self,
                guidkey: *const windows_core::GUID,
                value: *const windows::Win32::System::Com::StructuredStorage::PROPVARIANT,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetItem)(raw, guidkey, value) }.ok()
            }
            fn DeleteItem(&self, guidkey: *const windows_core::GUID) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.DeleteItem)(raw, guidkey) }.ok()
            }
            fn DeleteAllItems(&self) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.DeleteAllItems)(raw) }.ok()
            }
            fn SetUINT32(&self, guidkey: *const windows_core::GUID, unvalue: u32) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetUINT32)(raw, guidkey, unvalue) }.ok()
            }
            fn SetUINT64(&self, guidkey: *const windows_core::GUID, unvalue: u64) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetUINT64)(raw, guidkey, unvalue) }.ok()
            }
            fn SetDouble(&self, guidkey: *const windows_core::GUID, fvalue: f64) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetDouble)(raw, guidkey, fvalue) }.ok()
            }
            fn SetGUID(
                &self,
                guidkey: *const windows_core::GUID,
                guidvalue: *const windows_core::GUID,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetGUID)(raw, guidkey, guidvalue) }.ok()
            }
            fn SetString(
                &self,
                guidkey: *const windows_core::GUID,
                wszvalue: &windows_core::PCWSTR,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetString)(raw, guidkey, *wszvalue) }.ok()
            }
            fn SetBlob(
                &self,
                guidkey: *const windows_core::GUID,
                pbuf: *const u8,
                cbbufsize: u32,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.SetBlob)(raw, guidkey, pbuf, cbbufsize) }.ok()
            }
            fn SetUnknown(
                &self,
                guidkey: *const windows_core::GUID,
                punknown: windows_core::Ref<windows_core::IUnknown>,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let p = punknown
                    .as_ref()
                    .map(|p| windows_core::Interface::as_raw(p))
                    .unwrap_or(std::ptr::null_mut());
                unsafe { (vt.SetUnknown)(raw, guidkey, p) }.ok()
            }
            fn LockStore(&self) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.LockStore)(raw) }.ok()
            }
            fn UnlockStore(&self) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.UnlockStore)(raw) }.ok()
            }
            fn GetCount(&self) -> windows_core::Result<u32> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let mut v = 0u32;
                unsafe { (vt.GetCount)(raw, &mut v) }.ok().map(|_| v)
            }
            fn GetItemByIndex(
                &self,
                unindex: u32,
                pguidkey: *mut windows_core::GUID,
                pvalue: *mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT,
            ) -> windows_core::Result<()> {
                if pguidkey.is_null() || pvalue.is_null() {
                    return Err(windows_core::Error::from_hresult(
                        windows::Win32::Foundation::E_POINTER,
                    ));
                }
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                unsafe { (vt.GetItemByIndex)(raw, unindex, pguidkey, pvalue) }.ok()
            }
            fn CopyAllItems(
                &self,
                pdest: windows_core::Ref<windows::Win32::Media::MediaFoundation::IMFAttributes>,
            ) -> windows_core::Result<()> {
                let (vt, raw) = $crate::attrs::vt_raw(&self.attrs);
                let dest = pdest
                    .as_ref()
                    .map(|p| windows_core::Interface::as_raw(p) as *mut c_void)
                    .unwrap_or(std::ptr::null_mut());
                unsafe { (vt.CopyAllItems)(raw, dest) }.ok()
            }
        }
    };
}
