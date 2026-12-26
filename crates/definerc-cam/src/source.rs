//! `IMFMediaSource` implementation for the DefinerC virtual camera.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER, S_OK};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows_core::{implement, Interface, Ref, Result, BOOL, GUID, HRESULT, IUnknown};

use crate::attributes::impl_attrs_forward;
use crate::stream::{
    build_media_types, build_stream_attributes, MediaStream, StreamCtl,
};
use crate::sys::{ks_not_found, mf_err, propvariant_i64, GUID_NULL};

// Undocumented Frame Server attribute carrying the requesting client's PID.
const MF_FRAMESERVER_CLIENTCONTEXT_CLIENTPID: GUID =
    GUID::from_u128(0x5f8d322e_0fe4_43e4_9e50_d83ecd9fc2b8);

struct SourceShared {
    stream_ctl: Arc<StreamCtl>,
    stream: Mutex<Option<IUnknown>>,
    descriptor: Mutex<Option<IMFPresentationDescriptor>>,
    queue: Mutex<Option<IMFMediaEventQueue>>,
    shutdown: AtomicBool,
}

impl SourceShared {
    fn queue(&self) -> Result<IMFMediaEventQueue> {
        self.queue
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| mf_err(MF_E_SHUTDOWN))
    }
}

/// If Frame Server associated a physical camera with our virtual camera, it
/// hands us an IMFCollection of IMFActivate objects under this attribute.
fn extract_associated_camera(attrs: &IMFAttributes) -> Option<IMFMediaSource> {
    unsafe {
        let unk = attrs
            .GetUnknown::<IUnknown>(&MF_VIRTUALCAMERA_ASSOCIATED_CAMERA_SOURCES)
            .ok()?;
        let collection = unk.cast::<IMFCollection>().ok()?;
        let count = collection.GetElementCount().ok()?;
        if count == 0 {
            return None;
        }
        let element = collection.GetElement(0).ok()?;
        let activate = element.cast::<IMFActivate>().ok()?;
        activate.ActivateObject::<IMFMediaSource>().ok()
    }
}

fn source_client_pid(attrs: &IMFAttributes) -> u32 {
    unsafe { attrs.GetUINT32(&MF_FRAMESERVER_CLIENTCONTEXT_CLIENTPID).unwrap_or(0) }
}

/// Create the media source + stream object graph.
pub fn create_media_source(activate_attrs: &IMFAttributes) -> Result<IMFMediaSource> {
    let client_pid = source_client_pid(activate_attrs);
    let physical = extract_associated_camera(activate_attrs);

    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 4)? };
    let source_attrs = attrs_opt.ok_or_else(|| mf_err(E_FAIL))?;
    let _ = unsafe { activate_attrs.CopyAllItems(&source_attrs) };

    let (nv12, rgb32) = build_media_types()?;
    let types = [Some(nv12.clone()), Some(rgb32.clone())];
    let descriptor = unsafe { MFCreateStreamDescriptor(0, &types)? };
    {
        let handler = unsafe { descriptor.GetMediaTypeHandler()? };
        unsafe { handler.SetCurrentMediaType(&nv12)? };
    }

    let presentation = unsafe {
        let descs = [Some(descriptor.clone())];
        MFCreatePresentationDescriptor(Some(&descs))?
    };

    let stream_attrs = build_stream_attributes()?;
    let ctl = StreamCtl::new(stream_attrs, descriptor, physical, client_pid)?;
    let stream = MediaStream::new_unk(ctl.clone());
    let queue = unsafe { MFCreateEventQueue()? };

    let shared = Arc::new(SourceShared {
        stream_ctl: ctl.clone(),
        stream: Mutex::new(Some(stream)),
        descriptor: Mutex::new(Some(presentation)),
        queue: Mutex::new(Some(queue)),
        shutdown: AtomicBool::new(false),
    });

    let source_unknown: IUnknown = MediaSource {
        attrs: source_attrs,
        shared: shared.clone(),
    }
    .into();
    let source: IMFMediaSource = source_unknown.cast()?;
    *ctl.parent.lock().unwrap() = Some(source.clone());
    Ok(source)
}

#[implement(
    IMFMediaSourceEx,
    IMFGetService,
    IKsControl,
    IMFSampleAllocatorControl,
    IMFAttributes
)]
pub struct MediaSource {
    attrs: IMFAttributes,
    shared: Arc<SourceShared>,
}

impl_attrs_forward!(MediaSource_Impl);

impl IMFMediaEventGenerator_Impl for MediaSource_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        let q = self.shared.queue()?;
        unsafe { q.GetEvent(dwflags.0 as u32) }
    }
    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        let q = self.shared.queue()?;
        unsafe {
            let vt = windows_core::Interface::vtable(&q);
            let raw = windows_core::Interface::as_raw(&q);
            let cb = pcallback
                .as_ref()
                .map(|p| windows_core::Interface::as_raw(p))
                .unwrap_or(std::ptr::null_mut());
            let state = punkstate
                .as_ref()
                .map(|p| windows_core::Interface::as_raw(p))
                .unwrap_or(std::ptr::null_mut());
            (vt.BeginGetEvent)(raw, cb, state).ok()
        }
    }
    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> Result<IMFMediaEvent> {
        let q = self.shared.queue()?;
        unsafe { q.EndGetEvent(presult.ok()?) }
    }
    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        let q = self.shared.queue()?;
        let ext = if guidextendedtype.is_null() {
            GUID_NULL
        } else {
            unsafe { *guidextendedtype }
        };
        unsafe { q.QueueEventParamVar(met, &ext, hrstatus, pvvalue) }
    }
}

impl IMFMediaSource_Impl for MediaSource_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        if self.shared.shutdown.load(Ordering::SeqCst) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        let desc = self
            .shared
            .descriptor
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| mf_err(MF_E_SHUTDOWN))?;
        unsafe { desc.Clone() }
    }

    fn Start(
        &self,
        ppresentationdescriptor: Ref<IMFPresentationDescriptor>,
        pguidtimeformat: *const GUID,
        pvarstartposition: *const PROPVARIANT,
    ) -> Result<()> {
        if self.shared.shutdown.load(Ordering::SeqCst) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        let pd = ppresentationdescriptor.ok()?;
        if pvarstartposition.is_null() {
            return Err(E_POINTER.into());
        }
        if !pguidtimeformat.is_null() && unsafe { *pguidtimeformat } != GUID_NULL {
            return Err(mf_err(MF_E_UNSUPPORTED_TIME_FORMAT));
        }

        let count = unsafe { pd.GetStreamDescriptorCount()? };
        if count != 1 {
            return Err(E_INVALIDARG.into());
        }
        let mut selected = BOOL(0);
        let mut maybe_desc: Option<IMFStreamDescriptor> = None;
        unsafe { pd.GetStreamDescriptorByIndex(0, &mut selected, &mut maybe_desc)? };
        let sdesc = maybe_desc.ok_or(E_INVALIDARG)?;
        let sid = unsafe { sdesc.GetStreamIdentifier()? };
        if sid != 0 {
            return Err(E_INVALIDARG.into());
        }

        let current_desc = self
            .shared
            .descriptor
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| mf_err(MF_E_SHUTDOWN))?;
        let mut cur_selected = BOOL(0);
        let mut cur_sdesc: Option<IMFStreamDescriptor> = None;
        unsafe {
            current_desc.GetStreamDescriptorByIndex(0, &mut cur_selected, &mut cur_sdesc)?;
        }

        let state = self.shared.stream_ctl.state();
        let mut this_selected = cur_selected.0 != 0;
        if this_selected && state == MF_STREAM_STATE_STOPPED {
            this_selected = false;
        } else if !this_selected && state != MF_STREAM_STATE_STOPPED {
            this_selected = true;
        }

        let want_selected = selected.0 != 0;
        if want_selected != this_selected {
            if want_selected {
                unsafe { current_desc.SelectStream(0)? };
                let stream = self
                    .shared
                    .stream
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| mf_err(MF_E_SHUTDOWN))?;
                let q = self.shared.queue()?;
                unsafe {
                    q.QueueEventParamUnk(MENewStream.0 as u32, &GUID_NULL, S_OK, &stream)?;
                }
                let handler = unsafe { sdesc.GetMediaTypeHandler()? };
                let mt = unsafe { handler.GetCurrentMediaType()? };
                self.shared.stream_ctl.start(Some(&mt))?;
            } else {
                unsafe { current_desc.DeselectStream(0)? };
                let _ = self.shared.stream_ctl.stop();
            }
        }

        let time = propvariant_i64(unsafe { MFGetSystemTime() });
        let q = self.shared.queue()?;
        unsafe {
            q.QueueEventParamVar(MESourceStarted.0 as u32, &GUID_NULL, S_OK, &time)?;
        }
        Ok(())
    }

    fn Stop(&self) -> Result<()> {
        if self.shared.shutdown.load(Ordering::SeqCst) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        let _ = self.shared.stream_ctl.stop();
        if let Some(desc) = self.shared.descriptor.lock().unwrap().clone() {
            let _ = unsafe { desc.DeselectStream(0) };
        }
        let time = propvariant_i64(unsafe { MFGetSystemTime() });
        let q = self.shared.queue()?;
        unsafe {
            q.QueueEventParamVar(MESourceStopped.0 as u32, &GUID_NULL, S_OK, &time)?;
        }
        Ok(())
    }

    fn Pause(&self) -> Result<()> {
        Err(mf_err(MF_E_INVALID_STATE_TRANSITION))
    }

    fn Shutdown(&self) -> Result<()> {
        if self.shared.shutdown.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(q) = self.shared.queue.lock().unwrap().take() {
            let _ = unsafe { q.Shutdown() };
        }
        self.shared.stream_ctl.shutdown();
        self.shared.stream.lock().unwrap().take();
        self.shared.descriptor.lock().unwrap().take();
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for MediaSource_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        Ok(self.attrs.clone())
    }
    fn GetStreamAttributes(&self, dwstreamidentifier: u32) -> Result<IMFAttributes> {
        if self.shared.shutdown.load(Ordering::SeqCst) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        if dwstreamidentifier != 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(self.shared.stream_ctl.attrs.clone())
    }
    fn SetD3DManager(&self, _pmanager: Ref<IUnknown>) -> Result<()> {
        // CPU samples are produced; there is no GPU surface path to configure.
        Ok(())
    }
}

impl IMFGetService_Impl for MediaSource_Impl {
    fn GetService(
        &self,
        _guidservice: *const GUID,
        _riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if !ppvobject.is_null() {
            unsafe { *ppvobject = std::ptr::null_mut() };
        }
        Err(mf_err(MF_E_UNSUPPORTED_SERVICE))
    }
}

impl IKsControl_Impl for MediaSource_Impl {
    fn KsProperty(
        &self,
        _property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Err(ks_not_found())
    }
    fn KsMethod(
        &self,
        _method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Err(ks_not_found())
    }
    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Err(ks_not_found())
    }
}

impl IMFSampleAllocatorControl_Impl for MediaSource_Impl {
    fn SetDefaultAllocator(
        &self,
        dwoutputstreamid: u32,
        _pallocator: Ref<IUnknown>,
    ) -> Result<()> {
        if dwoutputstreamid != 0 {
            return Err(E_INVALIDARG.into());
        }
        // Samples are allocated by this source (CPU memory), so the provided
        // allocator is intentionally ignored.
        Ok(())
    }
    fn GetAllocatorUsage(
        &self,
        dwoutputstreamid: u32,
        pdwinputstreamid: *mut u32,
        peusage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        if pdwinputstreamid.is_null() || peusage.is_null() {
            return Err(E_POINTER.into());
        }
        if dwoutputstreamid != 0 {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            *pdwinputstreamid = 0;
            *peusage = MFSampleAllocatorUsage_UsesCustomAllocator;
        }
        Ok(())
    }
}
