//! The single video stream exposed by the virtual camera.
//!
//! While the first five seconds elapse the stream emits pure black frames and
//! reports phase 1. A helper thread opens the real camera through
//! `IMFSourceReader`; as soon as the blackout is over its most recent frame is
//! converted to the negotiated output format and emitted instead. Phase 2 is
//! reported at the same moment.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER, S_OK};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows_core::{implement, Interface, Ref, Result, BOOL, GUID, HRESULT, IUnknown, PCWSTR};

use crate::attributes::impl_attrs_forward;
use crate::convert::{
    convert_frame, fill_black, FrameFormat, FRAME_DURATION_HNS, HEIGHT, NV12_SIZE, RGB32_SIZE,
    WIDTH,
};
use crate::report;
use crate::sys::{cam_log, ks_not_found, mf_err, propvariant_i64, SendWrap, GUID_NULL};

/// How long the virtual camera shows black before passing real frames through.
pub const BLACKOUT: Duration = Duration::from_secs(5);

static NEXT_OWNER: AtomicU64 = AtomicU64::new(0x1000);

fn next_owner() -> u64 {
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Attribute / media type construction helpers
// ---------------------------------------------------------------------------

pub fn set_attribute_size(attrs: &IMFAttributes, key: &GUID, w: u32, h: u32) -> Result<()> {
    let v = ((w as u64) << 32) | h as u64;
    unsafe { attrs.SetUINT64(key, v) }
}

pub fn set_attribute_ratio(attrs: &IMFAttributes, key: &GUID, num: u32, den: u32) -> Result<()> {
    let v = ((num as u64) << 32) | den as u64;
    unsafe { attrs.SetUINT64(key, v) }
}

/// Builds the two media types we expose: NV12 and RGB32, 1280x720 @ 30 fps.
pub fn build_media_types() -> Result<(IMFMediaType, IMFMediaType)> {
    let make = |subtype: GUID, stride: i32| -> Result<IMFMediaType> {
        let mt = unsafe { MFCreateMediaType()? };
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        }
        set_attribute_size(&mt, &MF_MT_FRAME_SIZE, WIDTH as u32, HEIGHT as u32)?;
        set_attribute_ratio(&mt, &MF_MT_FRAME_RATE, 30, 1)?;
        set_attribute_ratio(&mt, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
        unsafe {
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride as u32)?;
        }
        Ok(mt)
    };
    let nv12 = make(MFVideoFormat_NV12, WIDTH as i32)?;
    let rgb32 = make(MFVideoFormat_RGB32, (WIDTH * 4) as i32)?;
    Ok((nv12, rgb32))
}

/// Builds the stream attribute store expected by the Frame Server.
pub fn build_stream_attributes() -> Result<IMFAttributes> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 5)? };
    let attrs = attrs_opt.ok_or_else(|| mf_err(E_FAIL))?;
    unsafe {
        attrs.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
        attrs.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, 0)?;
        attrs.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
        attrs.SetUINT32(
            &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
            MFFrameSourceTypes_Color.0 as u32,
        )?;
    }
    Ok(attrs)
}

// ---------------------------------------------------------------------------
// Real camera capture
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Frame {
    format: FrameFormat,
    data: Vec<u8>,
}

struct CaptureShared {
    latest: Mutex<Option<Frame>>,
    stop: AtomicBool,
    ready: AtomicBool,
    error: Mutex<Option<String>>,
}

impl CaptureShared {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            stop: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }
}

fn read_allocated_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut ptr = windows_core::PWSTR::null();
    let mut len = 0u32;
    unsafe {
        attrs.GetAllocatedString(key, &mut ptr, &mut len).ok()?;
    }
    if ptr.is_null() {
        return None;
    }
    let s = if len == 0 {
        // Length is in characters including the terminating NUL.
        let mut n = 0usize;
        unsafe {
            while *ptr.0.add(n) != 0 {
                n += 1;
            }
        }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr.0, n) })
    } else {
        let mut n = len as usize;
        while n > 0 && unsafe { *ptr.0.add(n - 1) } == 0 {
            n -= 1;
        }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr.0, n) })
    };
    unsafe { CoTaskMemFree(Some(ptr.0 as *const c_void)) };
    Some(s)
}

/// Open the first physical (non-virtual) camera as an `IMFMediaSource`.
fn open_default_physical_source() -> Result<IMFMediaSource> {
    unsafe {
        let mut enum_attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut enum_attrs, 1)?;
        let enum_attrs = enum_attrs.ok_or_else(|| mf_err(E_FAIL))?;
        enum_attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;

        let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&enum_attrs, &mut raw, &mut count)?;
        if raw.is_null() {
            return Err(mf_err(MF_E_NOT_FOUND));
        }
        let activations = std::slice::from_raw_parts(raw, count as usize);

        let mut chosen: Option<String> = None;
        let mut chosen_name = String::new();
        for maybe in activations {
            let Some(act) = maybe else { continue };
            let name = read_allocated_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                .unwrap_or_default();
            let lower = name.to_lowercase();
            if lower.contains("virtual camera") || lower.contains("definerc") {
                continue; // never wrap another virtual camera (or ourselves)
            }
            if let Some(link) =
                read_allocated_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
            {
                chosen = Some(link);
                chosen_name = name;
                break;
            }
        }
        CoTaskMemFree(Some(raw as *const c_void));
        let link = chosen.ok_or_else(|| mf_err(MF_E_NOT_FOUND))?;
        cam_log(format!("capture: using physical camera '{chosen_name}' ({link})"));

        let mut dev_attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut dev_attrs, 2)?;
        let dev_attrs = dev_attrs.ok_or_else(|| mf_err(E_FAIL))?;
        dev_attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let wide_link: Vec<u16> = link.encode_utf16().chain(std::iter::once(0)).collect();
        dev_attrs.SetString(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            PCWSTR(wide_link.as_ptr()),
        )?;
        cam_log("capture: calling MFCreateDeviceSource");
        let source = MFCreateDeviceSource(&dev_attrs)?;
        cam_log("capture: MFCreateDeviceSource ok");
        Ok(source)
    }
}

fn configure_reader(reader: &IMFSourceReader) -> Result<FrameFormat> {
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let candidates = [
        (MFVideoFormat_NV12, FrameFormat::Nv12),
        (MFVideoFormat_RGB32, FrameFormat::Rgb32),
    ];
    for (subtype, fmt) in candidates {
        let mt = unsafe { MFCreateMediaType()? };
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        }
        set_attribute_size(&mt, &MF_MT_FRAME_SIZE, WIDTH as u32, HEIGHT as u32)?;
        set_attribute_ratio(&mt, &MF_MT_FRAME_RATE, 30, 1)?;
        set_attribute_ratio(&mt, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
        unsafe {
            let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        }
        match unsafe { reader.SetCurrentMediaType(stream_index, None, &mt) } {
            Ok(()) => {
                // Confirm what the pipeline actually settled on.
                if let Ok(current) = unsafe { reader.GetCurrentMediaType(stream_index) } {
                    if let Ok(got) = unsafe { current.GetGUID(&MF_MT_SUBTYPE) } {
                        if got == MFVideoFormat_NV12 {
                            return Ok(FrameFormat::Nv12);
                        }
                        if got == MFVideoFormat_RGB32 {
                            return Ok(FrameFormat::Rgb32);
                        }
                    }
                }
                return Ok(fmt);
            }
            Err(e) => {
                cam_log(format!("capture: output type {:?} rejected: {e:?}", fmt));
            }
        }
    }
    Err(mf_err(MF_E_INVALIDMEDIATYPE))
}

/// Copy a decoded RGB32 frame, making sure it is stored top-down.
fn normalize_rgb32(data: &mut [u8]) {
    // IMFSourceReader delivers RGB32 top-down with positive stride in practice.
    // Keep this hook so the layout can be fixed in one place if a camera driver
    // ever returns bottom-up rows.
    let _ = data;
}

fn grab_frame(sample: &IMFSample, fmt: FrameFormat, out: &mut Option<Frame>) -> Result<()> {
    let need = match fmt {
        FrameFormat::Nv12 => NV12_SIZE,
        FrameFormat::Rgb32 => RGB32_SIZE,
    };
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut len = unsafe { buffer.GetCurrentLength().unwrap_or(0) } as usize;
    if len == 0 {
        len = unsafe { buffer.GetMaxLength().unwrap_or(0) } as usize;
    }
    if len < need {
        return Err(mf_err(E_FAIL));
    }

    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut max_len = 0u32;
    unsafe {
        buffer.Lock(&mut ptr, Some(&mut max_len), None)?;
    }
    if ptr.is_null() {
        let _ = unsafe { buffer.Unlock() };
        return Err(mf_err(E_FAIL));
    }

    match out {
        Some(frame) if frame.format == fmt && frame.data.len() == need => {
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, frame.data.as_mut_ptr(), need);
            }
            if fmt == FrameFormat::Rgb32 {
                normalize_rgb32(&mut frame.data);
            }
        }
        slot => {
            let mut data = vec![0u8; need];
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, data.as_mut_ptr(), need);
            }
            if fmt == FrameFormat::Rgb32 {
                normalize_rgb32(&mut data);
            }
            *slot = Some(Frame { format: fmt, data });
        }
    }
    let _ = unsafe { buffer.Unlock() };
    Ok(())
}

fn capture_with_source(source: IMFMediaSource, shared: &CaptureShared) -> Result<()> {
    unsafe {
        cam_log("capture: creating source reader attributes");
        let mut attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs_opt, 3)?;
        let attrs = attrs_opt.ok_or_else(|| mf_err(E_FAIL))?;
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);

        cam_log("capture: creating source reader");
        let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs)?;
        cam_log("capture: configuring reader media type");
        let fmt = configure_reader(&reader)?;
        cam_log(format!("capture: source reader configured for {fmt:?}"));
        shared.ready.store(true, Ordering::Relaxed);

        let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        while !shared.stop.load(Ordering::Relaxed) {
            let mut sample: Option<IMFSample> = None;
            reader.ReadSample(stream_index, 0, None, None, None, Some(&mut sample))?;
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(sample) = sample {
                let mut latest = shared.latest.lock().unwrap();
                if let Err(e) = grab_frame(&sample, fmt, &mut latest) {
                    cam_log(format!("capture: bad sample: {e:?}"));
                }
            }
        }
    }
    Ok(())
}

fn capture_loop(physical: Option<IMFMediaSource>, shared: Arc<CaptureShared>) {
    if std::env::var_os("DEFINERC_NO_CAPTURE").is_some() {
        cam_log("capture: disabled by DEFINERC_NO_CAPTURE");
        return;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let result = (|| -> Result<()> {
        if let Some(source) = physical {
            if shared.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            match capture_with_source(source, &shared) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    cam_log(format!(
                        "capture: associated camera source failed ({e:?}), trying default camera"
                    ));
                }
            }
        }
        if shared.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let source = open_default_physical_source()?;
        capture_with_source(source, &shared)
    })();

    if let Err(e) = result {
        if !shared.stop.load(Ordering::Relaxed) {
            cam_log(format!("capture: failed: {e:?}"));
            *shared.error.lock().unwrap() = Some(format!("{e:?}"));
        }
    }
    unsafe {
        windows::Win32::System::Com::CoUninitialize();
    }
}

fn start_capture(physical: Option<IMFMediaSource>) -> Arc<CaptureShared> {
    let shared = Arc::new(CaptureShared::new());
    let shared2 = shared.clone();
    let physical = SendWrap(physical);
    let _ = thread::Builder::new()
        .name("DefinerCCam-Capture".into())
        .spawn(move || capture_loop(physical.into_inner(), shared2));
    shared
}

// ---------------------------------------------------------------------------
// Frame pump
// ---------------------------------------------------------------------------

struct PumpShared {
    tokens: Mutex<VecDeque<SendWrap<Option<IUnknown>>>>,
    cv: Condvar,
    stop: AtomicBool,
}

struct PumpHandle {
    shared: Arc<PumpShared>,
    capture: Arc<CaptureShared>,
    join: Option<JoinHandle<()>>,
    owner: u64,
}

fn make_sample(format: FrameFormat, real: Option<&Frame>) -> Result<IMFSample> {
    let size = format.buffer_size();
    let buffer = unsafe { MFCreateMemoryBuffer(size as u32)? };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut max_len = 0u32;
    unsafe {
        buffer.Lock(&mut ptr, Some(&mut max_len), None)?;
    }
    if ptr.is_null() || (max_len as usize) < size {
        let _ = unsafe { buffer.Unlock() };
        return Err(mf_err(E_FAIL));
    }
    {
        let dst = unsafe { std::slice::from_raw_parts_mut(ptr, size) };
        match real {
            Some(frame) => convert_frame(frame.format, &frame.data, format, dst),
            None => fill_black(format, dst),
        }
    }
    unsafe {
        buffer.Unlock()?;
        buffer.SetCurrentLength(size as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(MFGetSystemTime())?;
        sample.SetSampleDuration(FRAME_DURATION_HNS)?;
        Ok(sample)
    }
}

fn pump_loop(
    queue: IMFMediaEventQueue,
    format: FrameFormat,
    capture: Arc<CaptureShared>,
    ps: Arc<PumpShared>,
    owner: u64,
    client_pid: u32,
) {
    let start = Instant::now();
    let mut next_tick = start;
    let mut active_reported = false;

    'outer: loop {
        if ps.stop.load(Ordering::Relaxed) {
            break;
        }
        if !active_reported && start.elapsed() >= BLACKOUT {
            active_reported = true;
            report::report_live(owner, client_pid);
        }

        // Wait for a sample request (with a short timeout so the phase timer
        // keeps running even when the client is not asking for frames).
        let token = {
            let mut q = ps.tokens.lock().unwrap();
            loop {
                if ps.stop.load(Ordering::Relaxed) {
                    break 'outer;
                }
                if let Some(t) = q.pop_front() {
                    break t.into_inner();
                }
                let (guard, _) = ps.cv.wait_timeout(q, Duration::from_millis(20)).unwrap();
                q = guard;
            }
        };

        // Pace output at 30 fps.
        loop {
            if ps.stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            let now = Instant::now();
            if now >= next_tick {
                break;
            }
            let wait = (next_tick - now).min(Duration::from_millis(10));
            let q = ps.tokens.lock().unwrap();
            let _ = ps.cv.wait_timeout(q, wait);
        }

        if !active_reported && start.elapsed() >= BLACKOUT {
            active_reported = true;
            report::report_live(owner, client_pid);
        }

        let real = if start.elapsed() >= BLACKOUT {
            capture.latest.lock().unwrap().clone()
        } else {
            None
        };

        match make_sample(format, real.as_ref()) {
            Ok(sample) => {
                if let Some(tok) = &token {
                    let _ = unsafe { sample.SetUnknown(&MFSampleExtension_Token, tok) };
                }
                if let Err(e) =
                    unsafe { queue.QueueEventParamUnk(MEMediaSample.0 as u32, &GUID_NULL, S_OK, &sample) }
                {
                    cam_log(format!("pump: queue sample failed: {e:?}"));
                    break;
                }
            }
            Err(e) => cam_log(format!("pump: make sample failed: {e:?}")),
        }

        next_tick += Duration::from_micros(33_333);
        let now = Instant::now();
        if next_tick + Duration::from_millis(150) < now {
            next_tick = now + Duration::from_micros(33_333);
        }
    }
}

// ---------------------------------------------------------------------------
// Stream controller shared with the media source
// ---------------------------------------------------------------------------

pub struct StreamCtl {
    pub attrs: IMFAttributes,
    pub descriptor: IMFStreamDescriptor,
    pub queue: Mutex<Option<IMFMediaEventQueue>>,
    pub parent: Mutex<Option<IMFMediaSource>>,
    state: AtomicI32,
    format: Mutex<FrameFormat>,
    physical: Mutex<Option<IMFMediaSource>>,
    pump: Mutex<Option<PumpHandle>>,
    shutdown: AtomicBool,
    client_pid: u32,
}

impl StreamCtl {
    pub fn new(
        attrs: IMFAttributes,
        descriptor: IMFStreamDescriptor,
        physical: Option<IMFMediaSource>,
        client_pid: u32,
    ) -> Result<Arc<Self>> {
        let queue = unsafe { MFCreateEventQueue()? };
        Ok(Arc::new(Self {
            attrs,
            descriptor,
            queue: Mutex::new(Some(queue)),
            parent: Mutex::new(None),
            state: AtomicI32::new(MF_STREAM_STATE_STOPPED.0),
            format: Mutex::new(FrameFormat::Nv12),
            physical: Mutex::new(physical),
            pump: Mutex::new(None),
            shutdown: AtomicBool::new(false),
            client_pid,
        }))
    }

    pub fn state(&self) -> MF_STREAM_STATE {
        MF_STREAM_STATE(self.state.load(Ordering::Relaxed))
    }

    pub fn is_running(&self) -> bool {
        self.state() == MF_STREAM_STATE_RUNNING
    }

    pub fn queue(&self) -> Result<IMFMediaEventQueue> {
        self.queue
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| mf_err(MF_E_SHUTDOWN))
    }

    pub fn push_token(&self, token: Option<IUnknown>) -> Result<()> {
        if self.shutdown.load(Ordering::Relaxed) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        let pump = self.pump.lock().unwrap();
        let Some(handle) = pump.as_ref() else {
            return Err(mf_err(MF_E_INVALID_STATE_TRANSITION));
        };
        handle
            .shared
            .tokens
            .lock()
            .unwrap()
            .push_back(SendWrap(token));
        handle.shared.cv.notify_all();
        Ok(())
    }

    /// Start (or resume) the stream using the selected media type.
    pub fn start(&self, media_type: Option<&IMFMediaType>) -> Result<()> {
        if self.shutdown.load(Ordering::Relaxed) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        if self.is_running() {
            return Ok(());
        }

        let mut format = FrameFormat::Nv12;
        if let Some(mt) = media_type {
            if let Ok(subtype) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
                if subtype == MFVideoFormat_RGB32 {
                    format = FrameFormat::Rgb32;
                } else if subtype == MFVideoFormat_NV12 {
                    format = FrameFormat::Nv12;
                }
            }
        }
        *self.format.lock().unwrap() = format;

        let queue = self.queue()?;
        let physical = self.physical.lock().unwrap().take();
        let capture = start_capture(physical);
        let owner = next_owner();
        let ps = Arc::new(PumpShared {
            tokens: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let ps2 = ps.clone();
        let capture2 = capture.clone();
        let pid = self.client_pid;
        let queue2 = SendWrap(queue.clone());
        let join = thread::Builder::new()
            .name("DefinerCCam-Pump".into())
            .spawn(move || pump_loop(queue2.into_inner(), format, capture2, ps2, owner, pid))
            .map_err(|_| mf_err(E_FAIL))?;

        *self.pump.lock().unwrap() = Some(PumpHandle {
            shared: ps,
            capture,
            join: Some(join),
            owner,
        });
        self.state
            .store(MF_STREAM_STATE_RUNNING.0, Ordering::Relaxed);

        report::report_started(owner, self.client_pid);

        let q = self.queue()?;
        unsafe {
            q.QueueEventParamVar(
                MEStreamStarted.0 as u32,
                &GUID_NULL,
                S_OK,
                std::ptr::null(),
            )?;
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<()> {
        if self.shutdown.load(Ordering::Relaxed) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        let was_running = self.is_running();
        self.state
            .store(MF_STREAM_STATE_STOPPED.0, Ordering::Relaxed);

        let handle = self.pump.lock().unwrap().take();
        if let Some(handle) = handle {
            handle.shared.stop.store(true, Ordering::Relaxed);
            handle.shared.cv.notify_all();
            handle.capture.stop.store(true, Ordering::Relaxed);
            if let Some(join) = handle.join {
                let _ = join.join();
            }
            report::report_stopped(handle.owner);
        }

        if was_running {
            let queue = self.queue()?;
            unsafe {
                queue.QueueEventParamVar(
                    MEStreamStopped.0 as u32,
                    &GUID_NULL,
                    S_OK,
                    std::ptr::null(),
                )?;
            }
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        let handle = self.pump.lock().unwrap().take();
        if let Some(handle) = handle {
            handle.shared.stop.store(true, Ordering::Relaxed);
            handle.shared.cv.notify_all();
            handle.capture.stop.store(true, Ordering::Relaxed);
            if let Some(join) = handle.join {
                let _ = join.join();
            }
            report::report_stopped(handle.owner);
        }
        self.state
            .store(MF_STREAM_STATE_STOPPED.0, Ordering::Relaxed);
        if let Some(q) = self.queue.lock().unwrap().take() {
            let _ = unsafe { q.Shutdown() };
        }
        *self.parent.lock().unwrap() = None;
    }
}

// ---------------------------------------------------------------------------
// COM object: the stream
// ---------------------------------------------------------------------------

#[implement(IMFMediaStream2, IKsControl, IMFAttributes)]
pub struct MediaStream {
    attrs: IMFAttributes,
    ctl: Arc<StreamCtl>,
}

impl MediaStream {
    pub fn new(ctl: Arc<StreamCtl>) -> IMFMediaStream {
        let attrs = ctl.attrs.clone();
        let unknown: IUnknown = MediaStream { attrs, ctl }.into();
        unknown.cast::<IMFMediaStream>().expect("IMFMediaStream cast")
    }

    pub fn new_unk(ctl: Arc<StreamCtl>) -> IUnknown {
        let attrs = ctl.attrs.clone();
        MediaStream { attrs, ctl }.into()
    }
}

impl_attrs_forward!(MediaStream_Impl);

impl IMFMediaEventGenerator_Impl for MediaStream_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> Result<IMFMediaEvent> {
        let q = self.ctl.queue()?;
        let flags = dwflags.0 as u32;
        unsafe { q.GetEvent(flags) }
    }
    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> Result<()> {
        let q = self.ctl.queue()?;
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
        let q = self.ctl.queue()?;
        unsafe { q.EndGetEvent(presult.ok()?) }
    }
    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        let q = self.ctl.queue()?;
        let ext = if guidextendedtype.is_null() {
            GUID_NULL
        } else {
            unsafe { *guidextendedtype }
        };
        unsafe { q.QueueEventParamVar(met, &ext, hrstatus, pvvalue) }
    }
}

impl IMFMediaStream_Impl for MediaStream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        self.ctl
            .parent
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| mf_err(MF_E_SHUTDOWN))
    }
    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        if self.ctl.shutdown.load(Ordering::Relaxed) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        Ok(self.ctl.descriptor.clone())
    }
    fn RequestSample(&self, ptoken: Ref<IUnknown>) -> Result<()> {
        self.ctl.push_token(ptoken.cloned())
    }
}

impl IMFMediaStream2_Impl for MediaStream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        if self.ctl.shutdown.load(Ordering::Relaxed) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        if value == MF_STREAM_STATE_RUNNING {
            let desc = self.ctl.descriptor.clone();
            let mt = unsafe {
                desc.GetMediaTypeHandler()?
                    .GetCurrentMediaType()
                    .ok()
            };
            return self.ctl.start(mt.as_ref());
        }
        if value == MF_STREAM_STATE_STOPPED {
            let _ = self.ctl.stop();
            return Ok(());
        }
        Err(mf_err(MF_E_INVALID_STATE_TRANSITION))
    }
    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        if self.ctl.shutdown.load(Ordering::Relaxed) {
            return Err(mf_err(MF_E_SHUTDOWN));
        }
        Ok(self.ctl.state())
    }
}

impl IKsControl_Impl for MediaStream_Impl {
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

// E_POINTER / E_INVALIDARG are referenced by generated code paths in other
// modules; keep imports meaningful for the compiler.
#[allow(dead_code)]
fn _unused() {
    let _ = E_POINTER;
    let _ = E_INVALIDARG;
    let _ = BOOL(0);
    let _ = propvariant_i64(0);
}
