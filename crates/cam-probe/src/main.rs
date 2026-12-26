//! cam-probe — opens a real camera the way an ordinary Media Foundation
//! application does and reports whether the frames are black.
//!
//! It needs no administrator rights and is the reference client used to verify
//! the DefinerC device MFT: the first five seconds of every session must be
//! black, afterwards the real picture must come through.
//!
//! Usage:
//!   cam-probe [--list] [--mode reader|direct|raw] [--index N] [--name TEXT]
//!             [--subtype native|nv12|yuy2|rgb32] [--size WxH] [--fps N]
//!             [--seconds S] [--out DIR] [--attrs none|vp|advanced]

use std::env;
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::core::{GUID, Interface, PCWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED};

type AnyError = Box<dyn std::error::Error>;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sub {
    Nv12,
    Yuy2,
    Rgb32,
    Other,
}

impl Sub {
    fn name(self) -> &'static str {
        match self {
            Sub::Nv12 => "NV12",
            Sub::Yuy2 => "YUY2",
            Sub::Rgb32 => "RGB32",
            Sub::Other => "other",
        }
    }
}

fn describe(mt: &IMFMediaType) -> windows::core::Result<(Sub, u32, u32)> {
    let sub = unsafe { mt.GetGUID(&MF_MT_SUBTYPE)? };
    let sub = if sub == MFVideoFormat_NV12 {
        Sub::Nv12
    } else if sub == MFVideoFormat_YUY2 {
        Sub::Yuy2
    } else if sub == MFVideoFormat_RGB32 {
        Sub::Rgb32
    } else {
        Sub::Other
    };
    let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE)? };
    Ok((sub, (size >> 32) as u32, size as u32))
}

struct Stats {
    y_min: u8,
    y_max: u8,
    mean10: u32,
    black: bool,
}

/// Luma statistics over the image area. Rows are assumed to be tightly packed;
/// a padded stride would only skew the mean slightly, never the min/max.
fn luma_stats(data: &[u8], sub: Sub, w: usize, h: usize) -> Option<Stats> {
    let mut y_min = u8::MAX;
    let mut y_max = 0u8;
    let mut sum = 0u128;
    let mut n = 0u128;
    let mut feed = |y: u8| {
        y_min = y_min.min(y);
        y_max = y_max.max(y);
        sum += y as u128;
        n += 1;
    };
    match sub {
        Sub::Nv12 if data.len() >= w * h => {
            for &y in &data[..w * h] {
                feed(y);
            }
        }
        Sub::Yuy2 if data.len() >= w * h * 2 => {
            for row in 0..h {
                let base = row * w * 2;
                for x in 0..w {
                    feed(data[base + x * 2]);
                }
            }
        }
        Sub::Rgb32 if data.len() >= w * h * 4 => {
            for px in data[..w * h * 4].chunks_exact(4) {
                feed(px[0].max(px[1]).max(px[2]));
            }
        }
        _ => return None,
    }
    let mean10 = ((sum * 10) / n.max(1)) as u32;
    Some(Stats {
        y_min,
        y_max,
        mean10,
        black: y_max <= 24,
    })
}

fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len))? };
    let data = if ptr.is_null() {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len as usize).to_vec() }
    };
    unsafe {
        let _ = buffer.Unlock();
    }
    Ok(data)
}

fn write_bmp(path: &PathBuf, data: &[u8], sub: Sub, w: usize, h: usize) -> std::io::Result<()> {
    let row_bytes = w * 3;
    let padded = (row_bytes + 3) & !3;
    let image_size = padded * h;
    let mut f = File::create(path)?;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&((54 + image_size) as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&(w as i32).to_le_bytes());
    header.extend_from_slice(&(-(h as i32)).to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&24u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(image_size as u32).to_le_bytes());
    header.extend_from_slice(&2835i32.to_le_bytes());
    header.extend_from_slice(&2835i32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    f.write_all(&header)?;
    let pad = vec![0u8; padded - row_bytes];
    let mut row_out = vec![0u8; row_bytes];
    for row in 0..h {
        for x in 0..w {
            let (b, g, r) = match sub {
                Sub::Nv12 if data.len() >= w * h * 3 / 2 => {
                    let y = data[row * w + x];
                    let uv = w * h + (row / 2) * w + (x & !1);
                    let u = data[uv] as i32 - 128;
                    let v = data[uv + 1] as i32 - 128;
                    let c = 298 * (y as i32 - 16) + 128;
                    let cl = |q: i32| q.clamp(0, 255) as u8;
                    (cl((c + 518 * u) >> 8), cl((c - 100 * u - 208 * v) >> 8), cl((c + 409 * v) >> 8))
                }
                Sub::Yuy2 if data.len() >= w * h * 2 => {
                    let y = data[(row * w + x) * 2];
                    (y, y, y)
                }
                Sub::Rgb32 if data.len() >= w * h * 4 => {
                    let px = (row * w + x) * 4;
                    (data[px], data[px + 1], data[px + 2])
                }
                _ => (128, 128, 128),
            };
            row_out[x * 3] = b;
            row_out[x * 3 + 1] = g;
            row_out[x * 3 + 2] = r;
        }
        f.write_all(&row_out)?;
        f.write_all(&pad)?;
    }
    Ok(())
}

fn allocated_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut ptr = windows_core::PWSTR::null();
    let mut len = 0u32;
    unsafe { attrs.GetAllocatedString(key, &mut ptr, &mut len) }.ok()?;
    if ptr.is_null() {
        return None;
    }
    let mut n = 0usize;
    unsafe {
        while *ptr.0.add(n) != 0 {
            n += 1;
        }
    }
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr.0, n) });
    unsafe { CoTaskMemFree(Some(ptr.0 as *const c_void)) };
    Some(s)
}

struct Device {
    name: String,
    link: String,
    activate: IMFActivate,
}

fn enumerate_cameras() -> Result<Vec<Device>, AnyError> {
    let mut attr_opt: Option<IMFAttributes> = None;
    let mut out = Vec::new();
    unsafe {
        MFCreateAttributes(&mut attr_opt, 2)?;
        let attrs = attr_opt.ok_or("MFCreateAttributes")?;
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attrs, &mut raw, &mut count)?;
        if raw.is_null() || count == 0 {
            CoTaskMemFree(Some(raw as *const c_void));
            return Ok(out);
        }
        for slot in std::slice::from_raw_parts(raw, count as usize) {
            if let Some(act) = slot {
                out.push(Device {
                    name: allocated_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_default(),
                    link: allocated_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                        .unwrap_or_default(),
                    activate: act.clone(),
                });
            }
        }
        CoTaskMemFree(Some(raw as *const c_void));
    }
    Ok(out)
}

fn build_type(sub: Sub, w: u32, h: u32, fps: u32) -> windows::core::Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    let guid = match sub {
        Sub::Nv12 => MFVideoFormat_NV12,
        Sub::Yuy2 => MFVideoFormat_YUY2,
        Sub::Rgb32 => MFVideoFormat_RGB32,
        Sub::Other => return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG)),
    };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &guid)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    }
    Ok(mt)
}

struct Options {
    list: bool,
    mode: String,
    index: Option<usize>,
    name: Option<String>,
    subtype: String,
    size: Option<(u32, u32)>,
    fps: u32,
    seconds: f32,
    out: Option<PathBuf>,
    attrs: String,
}

fn parse_args() -> Options {
    let mut o = Options {
        list: false,
        mode: "reader".into(),
        index: None,
        name: None,
        subtype: "nv12".into(),
        size: None,
        fps: 30,
        seconds: 8.0,
        out: None,
        attrs: "none".into(),
    };
    let args: Vec<String> = env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        let mut next = |what: &str| -> String {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| panic!("missing value for {what}"))
        };
        match a {
            "--list" => o.list = true,
            "--mode" => o.mode = next(a),
            "--index" => o.index = next(a).parse().ok(),
            "--name" => o.name = Some(next(a)),
            "--subtype" => o.subtype = next(a),
            "--size" => {
                let v = next(a);
                if let Some((w, h)) = v.split_once('x') {
                    o.size = Some((w.parse().unwrap_or(0), h.parse().unwrap_or(0)));
                }
            }
            "--fps" => o.fps = next(a).parse().unwrap_or(30),
            "--seconds" => o.seconds = next(a).parse().unwrap_or(8.0),
            "--out" => o.out = Some(PathBuf::from(next(a))),
            "--attrs" => o.attrs = next(a),
            other => panic!("unknown argument {other}"),
        }
        i += 1;
    }
    o
}

struct Session {
    start: Instant,
    frames: u32,
    black_frames: u32,
    first_live: Option<Duration>,
    last_black: Option<Duration>,
    sub: Sub,
    w: u32,
    h: u32,
    saved: Vec<Duration>,
    out: Option<PathBuf>,
}

impl Session {
    fn note(&mut self, data: &[u8], mt: Option<&IMFMediaType>) {
        if let Some(mt) = mt {
            if let Ok((sub, w, h)) = describe(mt) {
                self.sub = sub;
                self.w = w;
                self.h = h;
            }
        }
        let t = self.start.elapsed();
        let Some(stats) = luma_stats(data, self.sub, self.w as usize, self.h as usize) else {
            println!("frame {:4} t={:6.2}s {} {}x{} (unsupported layout, {} bytes)", self.frames, t.as_secs_f32(), self.sub.name(), self.w, self.h, data.len());
            self.frames += 1;
            return;
        };
        if stats.black {
            self.black_frames += 1;
            self.last_black = Some(t);
        } else if self.first_live.is_none() {
            self.first_live = Some(t);
        }
        if self.frames < 5 || self.frames % 30 == 0 {
            println!(
                "frame {:4} t={:6.2}s {} {}x{} y_min={} y_max={} mean={:.1} black={}",
                self.frames,
                t.as_secs_f32(),
                self.sub.name(),
                self.w,
                self.h,
                stats.y_min,
                stats.y_max,
                stats.mean10 as f32 / 10.0,
                stats.black
            );
        }
        if let Some(dir) = &self.out {
            for &mark in &[0.5f32, 3.0, 6.0, 7.5, 9.0] {
                if t.as_secs_f32() >= mark && !self.saved.iter().any(|s| (s.as_secs_f32() - mark).abs() < 0.001) {
                    self.saved.push(Duration::from_secs_f32(mark));
                    let path = dir.join(format!("frame_{:04}ms.bmp", (mark * 1000.0) as u32));
                    match write_bmp(&path, data, self.sub, self.w as usize, self.h as usize) {
                        Ok(()) => println!("      wrote {}", path.display()),
                        Err(e) => println!("      failed to write {}: {e}", path.display()),
                    }
                }
            }
        }
        self.frames += 1;
    }

    fn finish(&self) {
        println!(
            "SUMMARY frames={} black_frames={} last_black={:?}s first_live={:?}s subtype={} size={}x{}",
            self.frames,
            self.black_frames,
            self.last_black.map(|d| d.as_secs_f32()),
            self.first_live.map(|d| d.as_secs_f32()),
            self.sub.name(),
            self.w,
            self.h
        );
    }
}

fn run_reader(source: IMFMediaSource, o: &Options) -> Result<(), AnyError> {
    let reader_attrs: Option<IMFAttributes> = if o.attrs == "none" {
        None
    } else {
        let mut attr_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attr_opt, 2)? };
        let attrs = attr_opt.ok_or("MFCreateAttributes")?;
        unsafe {
            if o.attrs == "advanced" || o.attrs == "vp" {
                attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            }
            if o.attrs == "advanced" {
                attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            }
        }
        Some(attrs)
    };
    let started = Instant::now();
    let reader = match unsafe { MFCreateSourceReaderFromMediaSource(&source, reader_attrs.as_ref()) } {
        Ok(r) => r,
        Err(e) => {
            println!("MFCreateSourceReaderFromMediaSource failed: {e:?}");
            return Err(e.into());
        }
    };
    println!("source reader created in {} ms", started.elapsed().as_millis());

    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    unsafe { reader.SetStreamSelection(stream, true)? };

    let want = match o.subtype.as_str() {
        "nv12" => Some(Sub::Nv12),
        "yuy2" => Some(Sub::Yuy2),
        "rgb32" => Some(Sub::Rgb32),
        _ => None,
    };
    let mut initial: Option<(Sub, u32, u32)> = None;
    if let (Some(sub), Some((w, h))) = (want, o.size) {
        match build_type(sub, w, h, o.fps) {
            Ok(mt) => match unsafe { reader.SetCurrentMediaType(stream, None, &mt) } {
                Ok(()) => println!("requested {} {}x{}@{}", sub.name(), w, h, o.fps),
                Err(e) => println!("request {} {}x{} rejected: {e:?}", sub.name(), w, h),
            },
            Err(e) => println!("build type failed: {e}"),
        }
    }
    if let Ok(cur) = unsafe { reader.GetCurrentMediaType(stream) } {
        if let Ok(info) = describe(&cur) {
            initial = Some(info);
        }
    }
    let (sub0, w0, h0) = initial.unwrap_or((Sub::Other, 0, 0));
    println!("current media type: {} {}x{}", sub0.name(), w0, h0);

    let mut session = Session {
        start: Instant::now(),
        frames: 0,
        black_frames: 0,
        first_live: None,
        last_black: None,
        sub: sub0,
        w: w0,
        h: h0,
        saved: Vec::new(),
        out: o.out.clone(),
    };
    while session.start.elapsed().as_secs_f32() < o.seconds {
        let mut sample: Option<IMFSample> = None;
        let mut flags = 0u32;
        let mt: Option<IMFMediaType> = None;
        if let Err(e) = unsafe {
            reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
        } {
            println!("ReadSample failed: {e:?}");
            break;
        }
        if flags & MF_SOURCE_READERF_STREAMTICK.0 as u32 != 0 {
            continue;
        }
        if let Some(mt) = mt.as_ref() {
            if let Ok(info) = describe(mt) {
                println!("media type changed: {} {}x{}", info.0.name(), info.1, info.2);
            }
        }
        let Some(sample) = sample else { continue };
        match sample_bytes(&sample) {
            Ok(data) => session.note(&data, None),
            Err(e) => println!("sample read failed: {e:?}"),
        }
    }
    session.finish();
    Ok(())
}

/// Drive the media source directly (Start / RequestSample / GetEvent), without
/// a source reader. Mirrors what a minimal Media Foundation application does.
fn run_raw(activate: IMFActivate, o: &Options) -> Result<(), AnyError> {
    let source: IMFMediaSource = unsafe { activate.ActivateObject()? };
    let pd = unsafe { source.CreatePresentationDescriptor()? };
    let count = unsafe { pd.GetStreamDescriptorCount()? };
    let mut video_index = None;
    let mut sub0 = (Sub::Other, 0u32, 0u32);
    for i in 0..count {
        let mut selected = windows_core::BOOL(0);
        let mut sdesc: Option<IMFStreamDescriptor> = None;
        unsafe { pd.GetStreamDescriptorByIndex(i, &mut selected, &mut sdesc)? };
        let Some(sdesc) = sdesc else { continue };
        let handler = unsafe { sdesc.GetMediaTypeHandler()? };
        if unsafe { handler.GetMajorType()? } == MFMediaType_Video {
            video_index = Some(i);
            if let Ok(cur) = unsafe { handler.GetCurrentMediaType() } {
                if let Ok(info) = describe(&cur) {
                    sub0 = info;
                }
            }
            if let (Some(sub), Some((w, h))) = (match o.subtype.as_str() {
                "nv12" => Some(Sub::Nv12),
                "yuy2" => Some(Sub::Yuy2),
                "rgb32" => Some(Sub::Rgb32),
                _ => None,
            }, o.size)
            {
                if let Ok(mt) = build_type(sub, w, h, o.fps) {
                    match unsafe { handler.SetCurrentMediaType(&mt) } {
                        Ok(()) => println!("requested {} {}x{}", sub.name(), w, h),
                        Err(e) => println!("request rejected: {e:?}"),
                    }
                }
            }
            break;
        }
    }
    let index = video_index.ok_or("no video stream")?;
    unsafe { pd.SelectStream(index)? };
    let start_pv = PROPVARIANT::default();
    let started = Instant::now();
    unsafe { source.Start(&pd, std::ptr::null(), &start_pv)? };

    let mut stream: Option<IMFMediaStream> = None;
    let mut session = Session {
        start: started,
        frames: 0,
        black_frames: 0,
        first_live: None,
        last_black: None,
        sub: sub0.0,
        w: sub0.1,
        h: sub0.2,
        saved: Vec::new(),
        out: o.out.clone(),
    };
    let mut source_started = false;
    while session.start.elapsed().as_secs_f32() < o.seconds {
        if !source_started {
            let ev = unsafe { source.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
            let ty = unsafe { ev.GetType()? };
            if ty == MENewStream.0 as u32 {
                let mut pv = unsafe { ev.GetValue()? };
                let raw = unsafe {
                    *(std::ptr::addr_of!(pv.Anonymous.Anonymous.Anonymous.punkVal) as *const *mut c_void)
                };
                if !raw.is_null() {
                    stream = borrow_unknown(&raw).and_then(|u| u.cast::<IMFMediaStream>().ok());
                }
                unsafe {
                    let _ = PropVariantClear(&mut pv);
                }
            } else if ty == MESourceStarted.0 as u32 {
                source_started = true;
            }
            continue;
        }
        let stream = stream.clone().ok_or("stream never delivered")?;
        unsafe { stream.RequestSample(None)? };
        let ev = unsafe { stream.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        let ty = unsafe { ev.GetType()? };
        if ty != MEMediaSample.0 as u32 {
            continue;
        }
        let mut pv = unsafe { ev.GetValue()? };
        let raw = unsafe {
            *(std::ptr::addr_of!(pv.Anonymous.Anonymous.Anonymous.punkVal) as *const *mut c_void)
        };
        let sample = if raw.is_null() {
            None
        } else {
            borrow_unknown(&raw).and_then(|u| u.cast::<IMFSample>().ok())
        };
        unsafe {
            let _ = PropVariantClear(&mut pv);
        }
        if let Some(sample) = sample {
            if let Ok(data) = sample_bytes(&sample) {
                session.note(&data, None);
            }
        }
    }
    let _ = unsafe { source.Stop() };
    let _ = unsafe { source.Shutdown() };
    session.finish();
    Ok(())
}

/// Wrap an interface pointer owned by a PROPVARIANT without taking ownership:
/// returns an independently referenced `IUnknown` (the variant keeps its own).
fn borrow_unknown(raw: &*mut c_void) -> Option<windows::core::IUnknown> {
    if raw.is_null() {
        return None;
    }
    let borrowed = unsafe { windows::core::IUnknown::from_raw_borrowed(raw)? };
    Some(borrowed.clone())
}

fn run() -> Result<(), AnyError> {
    let o = parse_args();
    let devices = enumerate_cameras()?;
    for (i, d) in devices.iter().enumerate() {
        println!("camera[{i}] {}  {}", d.name, d.link);
    }
    if o.list {
        return Ok(());
    }
    let chosen = if let Some(i) = o.index {
        devices.get(i)
    } else if let Some(name) = &o.name {
        devices.iter().find(|d| d.name.to_lowercase().contains(&name.to_lowercase()))
    } else {
        devices
            .iter()
            .find(|d| {
                let lower = d.name.to_lowercase();
                !lower.contains("virtual camera") && !lower.contains("definerc")
            })
            .or_else(|| devices.first())
    };
    let device = chosen.ok_or("no camera found")?;
    println!("using camera: {}", device.name);

    if let Some(dir) = &o.out {
        std::fs::create_dir_all(dir)?;
    }
    if o.mode == "raw" {
        return run_raw(device.activate.clone(), &o);
    }
    let started = Instant::now();
    let source = if o.mode == "direct" {
        let mut attr_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attr_opt, 2)? };
        let attrs = attr_opt.ok_or("MFCreateAttributes")?;
        unsafe {
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )?;
            let link: Vec<u16> = device.link.encode_utf16().chain(std::iter::once(0)).collect();
            attrs.SetString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                PCWSTR(link.as_ptr()),
            )?;
            MFCreateDeviceSource(&attrs)?
        }
    } else {
        unsafe { device.activate.ActivateObject()? }
    };
    println!("source created in {} ms", started.elapsed().as_millis());
    let result = run_reader(source, &o);
    result
}

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            eprintln!("MFStartup failed: {e:?}");
            std::process::exit(2);
        }
    }
    let code = match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cam-probe ERROR: {e}");
            1
        }
    };
    unsafe {
        let _ = MFShutdown();
        let _ = CoUninitialize();
    }
    std::process::exit(code);
}
