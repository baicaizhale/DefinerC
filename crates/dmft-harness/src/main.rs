//! dmft-harness — loads `definerc_dmft.dll` into this process and plays the
//! Device Transform Manager: it drives the exact call sequence Windows' camera
//! pipeline uses, feeds frames through the transform and checks what comes out.
//!
//! No registry access and no administrator rights are needed. What it verifies:
//!   * every required interface can be queried
//!   * the initialization / stream negotiation handshake completes
//!   * frames are black for the first five seconds, then pass through
//!   * exactly one reference per sample leaves the transform (no leaks, no
//!     over-releases)
//!   * KS controls are forwarded upstream
//!   * the state pipe receives blackout / live / idle messages
//!
//! Usage: dmft-harness [dll] [--seconds S] [--source synthetic|camera]
//!                      [--subtype nv12|yuy2] [--rounds N]

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{GUID, Interface, PCSTR, PCWSTR};
use windows_core::implement;
use windows::Win32::Foundation::{CloseHandle, HMODULE};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::{ReadFile, PIPE_ACCESS_INBOUND};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IClassFactory, COINIT_MULTITHREADED,
};
use windows::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

type DllGetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> windows_core::HRESULT;

const CLSID: GUID = GUID::from_u128(0x20195221_d3e8_4105_9aab_877abfef000e);
const W: u32 = 640;
const H: u32 = 360;
const PIPE_NAME: &str = r"\\.\pipe\DefinerCCameraState";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// COM pointers are not `Send`; the transform is free-threaded, so moving a
/// clone to the DTM thread is sound.
struct SendWrap<T>(T);
unsafe impl<T> Send for SendWrap<T> {}

/// Current reference count of a COM pointer (AddRef + Release round trip).
fn refcount<T: Interface>(ptr: &T) -> u32 {
    // The cast takes one temporary reference; subtract it again.
    let unk: windows_core::IUnknown = ptr.cast().expect("cast to windows_core::IUnknown");
    let n = unsafe {
        let vt = Interface::vtable(&unk);
        let raw = Interface::as_raw(&unk);
        (vt.AddRef)(raw);
        (vt.Release)(raw)
    };
    drop(unk);
    n - 1
}

fn hr(hr: windows_core::HRESULT) -> String {
    format!("0x{:08x}", hr.0 as u32)
}

unsafe extern "system" fn veh(info: *mut EXCEPTION_POINTERS) -> i32 {
    if info.is_null() {
        return 0;
    }
    let rec = unsafe { &*(*info).ExceptionRecord };
    eprintln!(
        "[harness] EXCEPTION code={:#x} addr={:p} info=[{:#x}, {:#x}]",
        rec.ExceptionCode.0 as u32,
        rec.ExceptionAddress,
        rec.ExceptionInformation[0],
        rec.ExceptionInformation[1]
    );
    0 // EXCEPTION_CONTINUE_SEARCH
}

// ---------------------------------------------------------------------------
// Mock of the upstream component (driver proxy / previous DMFT): one output
// stream carrying a given media type list, filter-level and pin-level KS.
// ---------------------------------------------------------------------------

#[implement(IMFDeviceTransform, IKsControl)]
struct MockUpstream {
    types: Vec<IMFMediaType>,
    attrs: Mutex<Option<IMFAttributes>>,
    ks_hits: Arc<AtomicU32>,
}

impl IKsControl_Impl for MockUpstream_Impl {
    fn KsProperty(
        &self,
        property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> windows_core::Result<()> {
        self.ks_hits.fetch_add(1, Ordering::Relaxed);
        if !property.is_null() {
            let id = unsafe { property.read().Anonymous.Anonymous.Id };
            println!("[mock] filter KsProperty id={id}");
        }
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Ok(())
    }
    fn KsMethod(
        &self,
        _method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> windows_core::Result<()> {
        self.ks_hits.fetch_add(1, Ordering::Relaxed);
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Ok(())
    }
    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> windows_core::Result<()> {
        self.ks_hits.fetch_add(1, Ordering::Relaxed);
        if !bytesreturned.is_null() {
            unsafe { *bytesreturned = 0 };
        }
        Ok(())
    }
}

impl IMFDeviceTransform_Impl for MockUpstream_Impl {
    fn InitializeTransform(&self, _pattributes: windows_core::Ref<IMFAttributes>) -> windows_core::Result<()> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
    fn GetInputAvailableType(&self, _id: u32, _idx: u32) -> windows_core::Result<IMFMediaType> {
        Err(MF_E_INVALIDSTREAMNUMBER.into())
    }
    fn GetInputCurrentType(&self, _id: u32) -> windows_core::Result<IMFMediaType> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
    fn GetInputStreamAttributes(&self, _id: u32) -> windows_core::Result<IMFAttributes> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
    fn GetOutputAvailableType(&self, _id: u32, idx: u32) -> windows_core::Result<IMFMediaType> {
        self.types
            .get(idx as usize)
            .cloned()
            .ok_or_else(|| windows_core::Error::from_hresult(MF_E_NO_MORE_TYPES))
    }
    fn GetOutputCurrentType(&self, _id: u32) -> windows_core::Result<IMFMediaType> {
        self.types.first().cloned().ok_or_else(|| windows_core::Error::from_hresult(MF_E_TRANSFORM_TYPE_NOT_SET))
    }
    fn GetOutputStreamAttributes(&self, _id: u32) -> windows_core::Result<IMFAttributes> {
        self.attrs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| windows_core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
    }
    fn GetStreamCount(&self, inputs: *mut u32, outputs: *mut u32) -> windows_core::Result<()> {
        unsafe {
            *inputs = 0;
            *outputs = 1;
        }
        Ok(())
    }
    fn GetStreamIDs(
        &self,
        _na: u32,
        _pa: *mut u32,
        nb: u32,
        pb: *mut u32,
    ) -> windows_core::Result<()> {
        if nb > 0 && !pb.is_null() {
            unsafe { *pb = 0 };
        }
        Ok(())
    }
    fn ProcessEvent(&self, _id: u32, _ev: windows_core::Ref<IMFMediaEvent>) -> windows_core::Result<()> {
        Ok(())
    }
    fn ProcessInput(&self, _id: u32, _s: windows_core::Ref<IMFSample>, _f: u32) -> windows_core::Result<()> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
    fn ProcessMessage(&self, _m: MFT_MESSAGE_TYPE, _p: usize) -> windows_core::Result<()> {
        Ok(())
    }
    fn ProcessOutput(
        &self,
        _f: u32,
        _n: u32,
        _b: *mut MFT_OUTPUT_DATA_BUFFER,
        _s: *mut u32,
    ) -> windows_core::Result<()> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }
    fn SetInputStreamState(
        &self,
        id: u32,
        mt: windows_core::Ref<IMFMediaType>,
        value: DeviceStreamState,
        _flags: u32,
    ) -> windows_core::Result<()> {
        println!("[mock] upstream stream {id} -> state {} with a media type: {}", value.0, !mt.is_null());
        Ok(())
    }
    fn GetInputStreamState(&self, _id: u32) -> windows_core::Result<DeviceStreamState> {
        Ok(DeviceStreamState_Run)
    }
    fn SetOutputStreamState(
        &self,
        _id: u32,
        _mt: windows_core::Ref<IMFMediaType>,
        _v: DeviceStreamState,
        _f: u32,
    ) -> windows_core::Result<()> {
        Ok(())
    }
    fn GetOutputStreamState(&self, _id: u32) -> windows_core::Result<DeviceStreamState> {
        Ok(DeviceStreamState_Run)
    }
    fn GetInputStreamPreferredState(
        &self,
        _id: u32,
        value: *mut DeviceStreamState,
        mt: windows_core::OutRef<IMFMediaType>,
    ) -> windows_core::Result<()> {
        if !value.is_null() {
            unsafe { *value = DeviceStreamState_Run };
        }
        mt.write(self.types.first().cloned())
    }
    fn FlushInputStream(&self, _id: u32, _f: u32) -> windows_core::Result<()> {
        Ok(())
    }
    fn FlushOutputStream(&self, _id: u32, _f: u32) -> windows_core::Result<()> {
        Ok(())
    }
}

/// Terminal KS target used as the upstream pin's control.
#[implement(IKsControl)]
struct KsSink {
    hits: Arc<AtomicU32>,
}

impl IKsControl_Impl for KsSink_Impl {
    fn KsProperty(&self, _p: *const KSIDENTIFIER, _pl: u32, _d: *mut c_void, _dl: u32, ret: *mut u32) -> windows_core::Result<()> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        if !ret.is_null() { unsafe { *ret = 0 } }
        Ok(())
    }
    fn KsMethod(&self, _p: *const KSIDENTIFIER, _pl: u32, _d: *mut c_void, _dl: u32, ret: *mut u32) -> windows_core::Result<()> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        if !ret.is_null() { unsafe { *ret = 0 } }
        Ok(())
    }
    fn KsEvent(&self, _p: *const KSIDENTIFIER, _pl: u32, _d: *mut c_void, _dl: u32, ret: *mut u32) -> windows_core::Result<()> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        if !ret.is_null() { unsafe { *ret = 0 } }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Frame sources
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Sub {
    Nv12,
    Yuy2,
}

fn make_type(sub: Sub, w: u32, h: u32) -> windows_core::Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &match sub {
            Sub::Nv12 => MFVideoFormat_NV12,
            Sub::Yuy2 => MFVideoFormat_YUY2,
        })?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, (30u64 << 32) | 1)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    }
    Ok(mt)
}

trait FrameSource {
    fn next_frame(&mut self) -> Option<IMFSample>;
}

/// Bright moving gradient: nothing in it is black.
struct Synthetic {
    sub: Sub,
    frame: u32,
}

impl FrameSource for Synthetic {
    fn next_frame(&mut self) -> Option<IMFSample> {
        let (w, h) = (W as usize, H as usize);
        let size = match self.sub {
            Sub::Nv12 => w * h * 3 / 2,
            Sub::Yuy2 => w * h * 2,
        };
        let buffer = unsafe { MFCreateMemoryBuffer(size as u32) }.ok()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut ptr, None, None) }.ok()?;
        let data = unsafe { std::slice::from_raw_parts_mut(ptr, size) };
        let shift = (self.frame % 160) as usize;
        self.frame += 1;
        match self.sub {
            Sub::Nv12 => {
                for y in 0..h {
                    for x in 0..w {
                        data[y * w + x] = (40 + (x + y + shift) % 200) as u8;
                    }
                }
                data[w * h..].fill(128);
            }
            Sub::Yuy2 => {
                for i in 0..w * h / 2 {
                    data[i * 4] = (40 + (i + shift) % 200) as u8;
                    data[i * 4 + 1] = 128;
                    data[i * 4 + 2] = (60 + (i + shift) % 180) as u8;
                    data[i * 4 + 3] = 128;
                }
            }
        }
        unsafe {
            buffer.Unlock().ok()?;
            buffer.SetCurrentLength(size as u32).ok()?;
        }
        let sample = unsafe { MFCreateSample() }.ok()?;
        unsafe {
            sample.AddBuffer(&buffer).ok()?;
            sample.SetSampleTime(MFGetSystemTime()).ok()?;
        }
        Some(sample)
    }
}

/// Real frames from the first camera, in its native format.
struct Camera {
    reader: IMFSourceReader,
}

impl Camera {
    fn open() -> Option<(Box<dyn FrameSource>, IMFMediaType)> {
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 2).ok()?;
            let attrs = attrs?;
            attrs
                .SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
                .ok()?;
            let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFEnumDeviceSources(&attrs, &mut raw, &mut count).ok()?;
            let activate = if raw.is_null() || count == 0 {
                CoTaskMemFree(Some(raw as *const c_void));
                return None;
            } else {
                let a = (*raw).clone();
                CoTaskMemFree(Some(raw as *const c_void));
                a?
            };
            let source: IMFMediaSource = activate.ActivateObject().ok()?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, None).ok()?;
            reader.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true).ok()?;
            let cur = reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32).ok()?;
            let sub = cur.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let size = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            println!("[camera] native {} {}x{}", guid_string(&sub), size >> 32, size as u32);
            Some((Box::new(Camera { reader }), cur))
        }
    }
}

use definerc_core::sys::guid_string;

impl FrameSource for Camera {
    fn next_frame(&mut self) -> Option<IMFSample> {
        // The first frames may be stream ticks while the camera warms up.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let mut sample: Option<IMFSample> = None;
            let mut flags = 0u32;
            unsafe {
                self.reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        None,
                        Some(&mut sample),
                    )
                    .ok()?;
            }
            if flags & MF_SOURCE_READERF_STREAMTICK.0 as u32 == 0 {
                return sample;
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// DTM thread: reacts to the transform's events the way Windows does.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FrameResult {
    t: Duration,
    black: bool,
    y_max: u8,
    len: usize,
    rc: u32,
}

struct Sink {
    frames: Mutex<Vec<FrameResult>>,
    events: AtomicU32,
    stop: AtomicBool,
    /// (width, height, planar) of the negotiated frame format.
    layout: (u32, u32, bool),
}

fn sample_luma_max(sample: &IMFSample, layout: (u32, u32, bool)) -> (u8, usize, usize) {
    let buffer = match unsafe { sample.ConvertToContiguousBuffer() } {
        Ok(b) => b,
        Err(_) => return (255, 0, 0),
    };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    if unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }.is_err() || ptr.is_null() {
        return (255, 0, 0);
    }
    let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    let (w, h, planar) = layout;
    let mut max = 0u8;
    // Luma max over the image area, sampling every 8th row to stay cheap.
    if planar && data.len() >= (w * h) as usize {
        for row in (0..h as usize).step_by(8) {
            for &b in &data[row * w as usize..row * w as usize + w as usize] {
                max = max.max(b);
            }
        }
    } else if !planar && data.len() >= (w * h * 2) as usize {
        for row in (0..h as usize).step_by(8) {
            for x in (0..w as usize).step_by(4) {
                max = max.max(data[(row * w as usize + x) * 2]);
            }
        }
    }
    unsafe {
        let _ = buffer.Unlock();
    }
    (max, data.len(), sample_buffer_count(sample))
}

fn sample_buffer_count(sample: &IMFSample) -> usize {
    unsafe { sample.GetBufferCount() }.unwrap_or(0) as usize
}

fn dtm_thread(
    dt: SendWrap<IMFDeviceTransform>,
    gen: SendWrap<IMFMediaEventGenerator>,
    sink: Arc<Sink>,
    started: Instant,
) {
    let dt = dt.0;
    let gen = gen.0;
    while !sink.stop.load(Ordering::Relaxed) {
        let ev = match unsafe { gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(e) => e,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(e) => {
                println!("[dtm] GetEvent failed: {} (exiting)", hr(e.code()));
                break;
            }
        };
        let ty = unsafe { ev.GetType() }.unwrap_or(0);
        sink.events.fetch_add(1, Ordering::Relaxed);
        if ty == METransformInputStreamStateChanged.0 as u32 {
            let id = unsafe { ev.GetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID) }.unwrap_or(0);
            let mut state = DeviceStreamState_Stop;
            let mut mt: Option<IMFMediaType> = None;
            match unsafe { dt.GetInputStreamPreferredState(id, &mut state, &mut mt) } {
                Ok(()) => {
                    // The DTM sets the type on the driver proxy first.
                    let _ = unsafe {
                        dt.SetInputStreamState(id, mt.as_ref(), state, 0)
                    };
                }
                Err(e) => println!("[dtm] GetInputStreamPreferredState failed: {}", hr(e.code())),
            }
        } else if ty == METransformHaveOutput.0 as u32 {
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = unsafe { dt.ProcessOutput(0, 1, bufs.as_mut_ptr(), &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut bufs[0].pSample) };
            if let Some(sample) = sample {
                let rc = refcount(&sample);
                let (y_max, len, buffers) = sample_luma_max(&sample, sink.layout);
                let black = y_max <= 4;
                sink.frames.lock().unwrap_or_else(|e| e.into_inner()).push(FrameResult {
                    t: started.elapsed(),
                    black,
                    y_max,
                    len,
                    rc,
                });
                let _ = buffers;
            } else if r.is_ok() && bufs[0].dwStatus == 0 {
                println!("[dtm] HaveOutput but no sample (status {:#x})", bufs[0].dwStatus);
            }
        } else if ty == MEUnknown.0 as u32 {
            // MEDeviceStreamCreated: stream (re)appeared.
        } else {
            println!("[dtm] event type {ty}");
        }
    }
}

// ---------------------------------------------------------------------------
// State pipe server: prints what the transform reports.
// ---------------------------------------------------------------------------

fn pipe_thread() {
    let name = wide(PIPE_NAME);
    loop {
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                None,
            )
        };
        if pipe.is_invalid() {
            eprintln!("[pipe] CreateNamedPipe failed");
            return;
        }
        let connected = match unsafe { ConnectNamedPipe(pipe, None) } {
            Ok(()) => true,
            Err(e) => e.code() == windows_core::HRESULT::from_win32(535), // ERROR_PIPE_CONNECTED
        };
        if connected {
            let mut buf = [0u8; 512];
            let mut pending = String::new();
            loop {
                let mut read = 0u32;
                let ok = unsafe {
                    ReadFile(pipe, Some(&mut buf), Some(&mut read), None)
                };
                if ok.is_err() || read == 0 {
                    break;
                }
                pending.push_str(&String::from_utf8_lossy(&buf[..read as usize]).into_owned());
                while let Some(pos) = pending.find('\n') {
                    let line = pending[..pos].to_string();
                    pending.drain(..=pos);
                    let rest = match line.strip_prefix("STATE ") {
                        Some(r) => r,
                        None => {
                            println!("[pipe] {line}");
                            continue;
                        }
                    };
                    let mut it = rest.split(' ');
                    let p = it.next().unwrap_or("?");
                    let pid = it.next().unwrap_or("?");
                    let seq = it.next().unwrap_or("?");
                    let name = match p {
                        "0" => "IDLE",
                        "1" => "BLACKOUT",
                        "2" => "LIVE",
                        _ => "?",
                    };
                    println!("[pipe] +{:6.2}s STATE {name} pid={pid} seq={seq}", start_time().elapsed().as_secs_f32());
                }
            }
        }
        unsafe {
            let _ = CloseHandle(pipe);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn start_time() -> Instant {
    *START.get_or_init(Instant::now)
}

// ---------------------------------------------------------------------------
// Scenario
// ---------------------------------------------------------------------------

struct Options {
    dll: String,
    seconds: f32,
    source: String,
    subtype: Sub,
    rounds: u32,
}

fn parse() -> Options {
    let args: Vec<String> = std::env::args().collect();
    let mut o = Options {
        dll: "target/debug/definerc_dmft.dll".into(),
        seconds: 7.0,
        source: "synthetic".into(),
        subtype: Sub::Nv12,
        rounds: 2,
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" => {
                o.seconds = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(7.0);
                i += 1;
            }
            "--source" => {
                o.source = args.get(i + 1).cloned().unwrap_or_default();
                i += 1;
            }
            "--subtype" => {
                o.subtype = if args.get(i + 1).map(|s| s == "yuy2").unwrap_or(false) {
                    Sub::Yuy2
                } else {
                    Sub::Nv12
                };
                i += 1;
            }
            "--rounds" => {
                o.rounds = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(2);
                i += 1;
            }
            other => o.dll = other.into(),
        }
        i += 1;
    }
    o
}

fn create_transform(module: HMODULE) -> windows_core::Result<windows_core::IUnknown> {
    let proc = unsafe { GetProcAddress(module, PCSTR(b"DllGetClassObject\0".as_ptr())) }
        .ok_or_else(|| windows_core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
    let get: DllGetClassObjectFn = unsafe { std::mem::transmute(proc) };
    let mut raw: *mut c_void = std::ptr::null_mut();
    unsafe { get(&CLSID, &IClassFactory::IID, &mut raw) }.ok()?;
    let factory = unsafe { IClassFactory::from_raw(raw) };
    unsafe { factory.CreateInstance(None) }
}

fn scenario(module: HMODULE, o: &Options, round: u32) -> Result<(), String> {
    println!("\n===== round {round}: {} =====", if o.source == "camera" { "camera frames" } else { "synthetic frames" });
    let ks_hits = Arc::new(AtomicU32::new(0));

    // The frame producer exists for the whole round; with a real camera the
    // upstream advertises exactly the camera's native type.
    let (mut source, camera_type): (Box<dyn FrameSource>, Option<IMFMediaType>) = if o.source == "camera" {
        let (source, native) = Camera::open().ok_or("no camera for --source camera")?;
        (source, Some(native))
    } else {
        (Box::new(Synthetic { sub: o.subtype, frame: 0 }), None)
    };
    let types: Vec<IMFMediaType> = match camera_type {
        Some(t) => vec![t],
        None => vec![make_type(o.subtype, W, H).map_err(|e| hr(e.code()))?],
    };
    // (width, height, planar) of the frames, for the luma statistics.
    let size = unsafe { types[0].GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(((H as u64) << 32) | W as u64);
    let sub = unsafe { types[0].GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
    let layout = ((size >> 32) as u32, size as u32, sub == MFVideoFormat_NV12);
    // Pin level control of the mock: counts the calls the transform forwards.
    let ks_sink: IKsControl = KsSink { hits: ks_hits.clone() }.into();
    let stream_attrs = definerc_dmft::pin::PinAttributes::create(
        Some(ks_sink),
        0,
        PINNAME_VIDEO_CAPTURE,
        Some(1),
    )
    .map_err(|e| hr(e.code()))?;
    let mock: windows_core::IUnknown = MockUpstream {
        types: types.clone(),
        attrs: Mutex::new(Some(stream_attrs)),
        ks_hits: ks_hits.clone(),
    }
    .into();
    let mock_dt: IMFDeviceTransform = mock.cast().map_err(|e| hr(e.code()))?;

    let object = create_transform(module).map_err(|e| hr(e.code()))?;
    println!("[harness] transform created, initial refcount {}", refcount(&object));

    for (name, ok) in [
        ("IMFDeviceTransform", object.cast::<IMFDeviceTransform>().is_ok()),
        ("IMFTransform", object.cast::<IMFTransform>().is_ok()),
        ("IMFMediaEventGenerator", object.cast::<IMFMediaEventGenerator>().is_ok()),
        ("IMFShutdown", object.cast::<IMFShutdown>().is_ok()),
        ("IMFRealTimeClientEx", object.cast::<IMFRealTimeClientEx>().is_ok()),
        ("IKsControl", object.cast::<IKsControl>().is_ok()),
        ("IMFSampleAllocatorControl", object.cast::<IMFSampleAllocatorControl>().is_ok()),
    ] {
        println!("[harness] QueryInterface {name}: {}", if ok { "ok" } else { "MISSING" });
        if !ok {
            return Err(format!("interface {name} missing"));
        }
    }
    let dt: IMFDeviceTransform = object.cast().map_err(|e| hr(e.code()))?;
    let gen: IMFMediaEventGenerator = object.cast().map_err(|e| hr(e.code()))?;
    let dt_ks: IKsControl = object.cast().map_err(|e| hr(e.code()))?;
    let alloc: IMFSampleAllocatorControl = object.cast().map_err(|e| hr(e.code()))?;
    let rt: IMFRealTimeClientEx = object.cast().map_err(|e| hr(e.code()))?;
    let shutdown_if: IMFShutdown = object.cast().map_err(|e| hr(e.code()))?;

    // --- initialization, exactly in the pipeline's order
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 2) }.map_err(|e| hr(e.code()))?;
    let attrs = attrs.ok_or("attrs")?;
    unsafe {
        attrs.SetUnknown(&MF_DEVICEMFT_CONNECTED_FILTER_KSCONTROL, &mock).map_err(|e| hr(e.code()))?;
        attrs
            .SetString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                PCWSTR(wide("usb#vid_1234&pid_5678").as_ptr()),
            )
            .map_err(|e| hr(e.code()))?;
        dt.InitializeTransform(&attrs).map_err(|e| hr(e.code()))?;
    }
    println!("[harness] InitializeTransform ok");

    let (mut n_in, mut n_out) = (0u32, 0u32);
    unsafe { dt.GetStreamCount(&mut n_in, &mut n_out) }.map_err(|e| hr(e.code()))?;
    let (mut in_ids, mut out_ids) = ([0u32; 4], [0u32; 4]);
    unsafe { dt.GetStreamIDs(4, in_ids.as_mut_ptr(), 4, out_ids.as_mut_ptr()) }.map_err(|e| hr(e.code()))?;
    println!("[harness] streams: {n_in} in {n_out} out, ids {in_ids:?} / {out_ids:?}");
    let mut usage_in = 0u32;
    let mut usage = MFSampleAllocatorUsage(0);
    unsafe { alloc.GetAllocatorUsage(0, &mut usage_in, &mut usage) }.map_err(|e| hr(e.code()))?;
    println!("[harness] allocator usage: {} (input stream {usage_in})", usage.0);
    unsafe { rt.SetWorkQueueEx(MFASYNC_CALLBACK_QUEUE_MULTITHREADED, 0) }.map_err(|e| hr(e.code()))?;
    for i in 0.. {
        match unsafe { dt.GetOutputAvailableType(0, i) } {
            Ok(mt) => {
                let sub = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.map(|g| guid_string(&g)).unwrap_or_default();
                let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
                println!("[harness] output type[{i}] {sub} {}x{}", size >> 32, size as u32);
            }
            Err(_) => break,
        }
    }
    let out_attrs = unsafe { dt.GetOutputStreamAttributes(0) }.map_err(|e| hr(e.code()))?;
    let category = unsafe { out_attrs.GetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY) }.map(|g| guid_string(&g));
    println!("[harness] output attributes: category={category:?}");

    // --- DTM thread
    let t0 = Instant::now();
    let sink = Arc::new(Sink {
        frames: Mutex::new(Vec::new()),
        events: AtomicU32::new(0),
        stop: AtomicBool::new(false),
        layout,
    });
    let dtm = thread::spawn({
        let sink = sink.clone();
        let dt = SendWrap(dt.clone());
        let gen = SendWrap(gen.clone());
        move || dtm_thread(dt, gen, sink, t0)
    });

    // --- start
    let want = types[0].clone();
    unsafe { dt.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }.map_err(|e| hr(e.code()))?;
    unsafe { dt.SetOutputStreamState(0, &want, DeviceStreamState_Run, 0) }.map_err(|e| hr(e.code()))?;
    println!("[harness] output running after {} ms", t0.elapsed().as_millis());

    // --- feed at 30 fps; like the DTM we never release what we hand over
    let mut fed = 0u32;
    let mut rc_before = (u32::MAX, 0u32);
    while t0.elapsed().as_secs_f32() < o.seconds {
        let tick = t0.elapsed().as_secs_f64() * 30.0;
        if (tick as u32) <= fed {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        let Some(sample) = source.next_frame() else { break };
        let rc = refcount(&sample);
        rc_before.0 = rc_before.0.min(rc);
        rc_before.1 = rc_before.1.max(rc);
        unsafe { dt.ProcessInput(0, &sample, 0) }.map_err(|e| hr(e.code()))?;
        std::mem::forget(sample);
        fed += 1;
    }
    println!("[harness] fed {fed} frames (refcount before hand-over {rc_before:?})");

    unsafe { dt.SetOutputStreamState(0, None, DeviceStreamState_Stop, 0) }.map_err(|e| hr(e.code()))?;
    unsafe { dt.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) }.map_err(|e| hr(e.code()))?;

    // --- KS forwarding
    let prop = KSIDENTIFIER {
        Anonymous: windows::Win32::Media::KernelStreaming::KSIDENTIFIER_0 {
            Anonymous: windows::Win32::Media::KernelStreaming::KSIDENTIFIER_0_0 {
                Set: GUID::from_u128(0x1234),
                Id: 5,
                Flags: 1,
            },
        },
    };
    unsafe { dt_ks.KsProperty(&prop, 4, std::ptr::null_mut(), 0, std::ptr::null_mut()) }.map_err(|e| hr(e.code()))?;
    let pin_ks: IKsControl = out_attrs.cast().map_err(|e| hr(e.code()))?;
    unsafe { pin_ks.KsProperty(&prop, 4, std::ptr::null_mut(), 0, std::ptr::null_mut()) }.map_err(|e| hr(e.code()))?;
    let hits = ks_hits.load(Ordering::Relaxed);
    println!("[harness] KS forwarded: {hits} call(s) reached the upstream (expected 2)");

    thread::sleep(Duration::from_millis(100));
    unsafe { shutdown_if.Shutdown() }.map_err(|e| hr(e.code()))?;
    let after = unsafe { dt.GetStreamCount(&mut n_in, &mut n_out) };
    println!(
        "[harness] after Shutdown GetStreamCount -> {} (expected MF_E_SHUTDOWN {})",
        after.map(|_| "ok".to_string()).unwrap_or_else(|e| hr(e.code())),
        hr(MF_E_SHUTDOWN)
    );

    sink.stop.store(true, Ordering::Relaxed);
    let _ = dtm.join();
    thread::sleep(Duration::from_millis(600));

    // --- verdict
    let frames = sink.frames.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut problems = Vec::new();
    // Samples still queued when the stream stops are flushed by design.
    if frames.len() + 2 < fed as usize {
        problems.push(format!("got only {} of {} frames back", frames.len(), fed));
    }
    let first_live = frames.iter().find(|f| !f.black);
    let last_black = frames.iter().rev().find(|f| f.black);
    // The blackout lasts five seconds from the first frame of the session.
    let first = frames.first().map(|f| f.t.as_secs_f32()).unwrap_or(0.0);
    for f in &frames {
        let t = f.t.as_secs_f32() - first;
        if f.black && t > 5.4 {
            problems.push(format!("black frame {:.2}s after the first frame", t));
            break;
        }
        if !f.black && t < 4.9 {
            problems.push(format!("live frame {:.2}s after the first frame (during blackout)", t));
            break;
        }
        if f.rc != 1 {
            problems.push(format!("sample left ProcessOutput with refcount {}", f.rc));
            break;
        }
    }
    if hits != 2 {
        problems.push(format!("{hits} KS calls forwarded"));
    }
    println!(
        "[harness] result: {} frames, {} black, first live at {:?}, last black at {:?}",
        frames.len(),
        frames.iter().filter(|f| f.black).count(),
        first_live.map(|f| f.t.as_secs_f32()),
        last_black.map(|f| f.t.as_secs_f32())
    );
    println!("[harness] events handled by the DTM thread: {}", sink.events.load(Ordering::Relaxed));
    drop((dt, gen, dt_ks, alloc, rt, shutdown_if, out_attrs, mock_dt, object));
    if problems.is_empty() {
        println!("[harness] round {round}: PASS");
        Ok(())
    } else {
        println!("[harness] round {round}: FAIL: {}", problems.join("; "));
        Err(problems.join("; "))
    }
}

fn run() -> Result<(), String> {
    let o = parse();
    let dll = wide(&o.dll);
    let module = unsafe { LoadLibraryW(PCWSTR(dll.as_ptr())) }.map_err(|e| hr(e.code()))?;
    if let Some(ping) = unsafe { GetProcAddress(module, PCSTR(b"DefinerCDmftPing\0".as_ptr())) } {
        let ping: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute(ping) };
        println!("[harness] DLL ping: {:#010x}", unsafe { ping() });
    }
    let _ = start_time();
    let _pipe = thread::spawn(pipe_thread);
    let mut failed = false;
    for round in 1..=o.rounds {
        if scenario(module, &o, round).is_err() {
            failed = true;
        }
    }
    unsafe {
        let _ = windows::Win32::Foundation::FreeLibrary(module);
    }
    if failed {
        Err("some rounds failed".into())
    } else {
        println!("\n[harness] ALL ROUNDS PASSED");
        Ok(())
    }
}

fn main() {
    unsafe {
        AddVectoredExceptionHandler(1, Some(veh));
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            eprintln!("MFStartup failed: {e:?}");
            std::process::exit(2);
        }
    }
    let code = match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[harness] ERROR: {e}");
            1
        }
    };
    unsafe {
        let _ = MFShutdown();
        let _ = CoUninitialize();
    }
    std::process::exit(code);
}
