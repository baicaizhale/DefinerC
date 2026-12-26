//! Local test harness for definerc_cam.dll — loads the COM server the same
//! way Frame Server would (DllGetClassObject -> IMFActivate -> IMFMediaSource)
//! and pulls samples for a few seconds, dumping frames to BMP for inspection.
//! It does not require administrator rights or virtual-camera registration.

use std::env;
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::core::{GUID, Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE, S_OK};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, IClassFactory, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Variant::{VT_UNKNOWN};

type DllGetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> windows::core::HRESULT;

const CLSID: GUID = GUID::from_u128(0x6d3f1e2a_7b4c_4f8e_9a61_2c5d8e0b7f34);
const W: usize = 1280;
const H: usize = 720;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn pv_unknown(pv: &PROPVARIANT) -> Option<windows::core::IUnknown> {
    if pv.Anonymous.Anonymous.vt != VT_UNKNOWN {
        return None;
    }
    // The PROPVARIANT returned by GetValue owns an interface reference and
    // is released later by PropVariantClear. Take one extra reference of
    // our own for the returned wrapper. `from_raw_borrowed` wraps the
    // pointer itself; a cast of the address to `&IUnknown` would instead
    // reinterpret the pointee's first word (its vtable pointer) as the
    // object address.
    let raw = unsafe {
        *(std::ptr::addr_of!(pv.Anonymous.Anonymous.Anonymous.punkVal) as *const *mut c_void)
    };
    if raw.is_null() {
        return None;
    }
    let borrowed = unsafe { windows::core::IUnknown::from_raw_borrowed(&raw)? };
    Some(borrowed.clone())
}

fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

fn nv12_to_rgb(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; W * H * 3];
    let y_plane = &src[..W * H];
    let uv = &src[W * H..];
    for row in 0..H {
        for x in 0..W {
            let yy = y_plane[row * W + x] as i32 - 16;
            let uv_i = (row / 2) * W + (x & !1);
            let u = uv[uv_i] as i32 - 128;
            let v = uv[uv_i + 1] as i32 - 128;
            let c = 298 * yy + 128;
            let r = clamp_u8((c + 459 * v) >> 8);
            let g = clamp_u8((c - 55 * u - 136 * v) >> 8);
            let b = clamp_u8((c + 541 * u) >> 8);
            let o = (row * W + x) * 3;
            out[o] = b;
            out[o + 1] = g;
            out[o + 2] = r;
        }
    }
    out
}

fn rgb32_to_bgr(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; W * H * 3];
    for i in 0..W * H {
        out[i * 3] = src[i * 4];
        out[i * 3 + 1] = src[i * 4 + 1];
        out[i * 3 + 2] = src[i * 4 + 2];
    }
    out
}

fn write_bmp(path: &PathBuf, bgr_top_down: &[u8]) -> std::io::Result<()> {
    let row_bytes = W * 3;
    let padded = (row_bytes + 3) & !3;
    let pad = vec![0u8; padded - row_bytes];
    let image_size = padded * H;
    let file_size = 54 + image_size;
    let mut f = File::create(path)?;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&(file_size as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&(W as i32).to_le_bytes());
    header.extend_from_slice(&(-(H as i32)).to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&24u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(image_size as u32).to_le_bytes());
    header.extend_from_slice(&2835i32.to_le_bytes());
    header.extend_from_slice(&2835i32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    f.write_all(&header)?;
    for row in 0..H {
        f.write_all(&bgr_top_down[row * row_bytes..(row + 1) * row_bytes])?;
        f.write_all(&pad)?;
    }
    Ok(())
}

struct SampleData {
    nv12: bool,
    bytes: Vec<u8>,
}

fn read_sample(sample: &IMFSample) -> Result<SampleData, String> {
    let count = unsafe { sample.GetBufferCount() }.map_err(|e| format!("GetBufferCount: {e:?}"))?;
    let total = unsafe { sample.GetTotalLength() }.map_err(|e| format!("GetTotalLength: {e:?}"))?;
    let time = unsafe { sample.GetSampleTime() }.map_err(|e| {
        eprintln!("[harness] sample buffers={count} total={total} (no time: {e:?})");
        format!("GetSampleTime: {e:?}")
    })?;
    eprintln!("[harness] sample buffers={count} total={total} time={time}");
    let buf = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| format!("ConvertToContiguousBuffer: {e:?}"))?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.map_err(|e| format!("buffer.Lock: {e:?}"))?;
    let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec();
    unsafe {
        let _ = buf.Unlock();
    }
    let size = data.len();
    Ok(SampleData {
        nv12: size == W * H * 3 / 2,
        bytes: data,
    })
}

fn stats(data: &SampleData) -> (u8, u8, bool) {
    if data.nv12 {
        let y = &data.bytes[..W * H];
        let uv = &data.bytes[W * H..];
        let min = *y.iter().min().unwrap();
        let max = *y.iter().max().unwrap();
        let black = y.iter().all(|&b| b == 16) && uv.iter().all(|&b| b == 128);
        (min, max, black)
    } else {
        let mut min = 255u8;
        let mut max = 0u8;
        let mut black = true;
        for px in data.bytes.chunks_exact(4) {
            let v = px[0] | px[1] | px[2];
            if v != 0 {
                black = false;
            }
            min = min.min(px[0]).min(px[1]).min(px[2]);
            max = max.max(px[0]).max(px[1]).max(px[2]);
        }
        (min, max, black)
    }
}

fn bgr_of(data: &SampleData) -> Vec<u8> {
    if data.nv12 {
        nv12_to_rgb(&data.bytes)
    } else {
        rgb32_to_bgr(&data.bytes)
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let dll = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "target/debug/definerc_cam.dll".into());
    let seconds: f32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(8.0);
    let out_dir = PathBuf::from(args.get(3).cloned().unwrap_or_else(|| "logs".into()));
    let want_format = args.get(4).cloned().unwrap_or_else(|| "nv12".into());
    let _ = std::fs::create_dir_all(&out_dir);

    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }

    let dll_w = wide(&dll);
    let hmodule: HMODULE = unsafe { LoadLibraryW(PCWSTR(dll_w.as_ptr()))? };
    let proc = unsafe { GetProcAddress(hmodule, PCSTR(b"DllGetClassObject\0".as_ptr())) }
        .ok_or("DllGetClassObject not found")?;
    let get_class_object: DllGetClassObjectFn = unsafe { std::mem::transmute(proc) };

    let mut raw_factory: *mut c_void = std::ptr::null_mut();
    let hr = unsafe { get_class_object(&CLSID, &IClassFactory::IID, &mut raw_factory) };
    if hr != S_OK {
        return Err(format!("DllGetClassObject failed: {hr:?}").into());
    }
    let factory = unsafe { IClassFactory::from_raw(raw_factory) };
    eprintln!("[harness] step: factory ok");
    let activate: IMFActivate = unsafe { factory.CreateInstance(None)? };
    println!("[harness] got IMFActivate via DLL COM server");

    let source: IMFMediaSource = unsafe { activate.ActivateObject()? };
    println!("[harness] source activated");
    eprintln!("[harness] step: source activated");

    let pd = unsafe { source.CreatePresentationDescriptor()? };
    let mut selected = windows::core::BOOL(0);
    let mut sdesc: Option<IMFStreamDescriptor> = None;
    unsafe { pd.GetStreamDescriptorByIndex(0, &mut selected, &mut sdesc)? };
    let sdesc = sdesc.ok_or("no stream descriptor")?;
    let handler = unsafe { sdesc.GetMediaTypeHandler()? };
    let ntypes = unsafe { handler.GetMediaTypeCount()? };
    println!(
        "[harness] stream 0 selected={} media types={}",
        selected.0, ntypes
    );
    for i in 0..ntypes {
        let mt = unsafe { handler.GetMediaTypeByIndex(i)? };
        let sub = unsafe { mt.GetGUID(&MF_MT_SUBTYPE)? };
        println!(
            "[harness]   type {i}: {}",
            if sub == MFVideoFormat_NV12 {
                "NV12"
            } else if sub == MFVideoFormat_RGB32 {
                "RGB32"
            } else {
                "other"
            }
        );
    }

    if want_format.eq_ignore_ascii_case("rgb32") {
        let mt = unsafe { MFCreateMediaType()? };
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        }
        let size = ((W as u64) << 32) | H as u64;
        unsafe { mt.SetUINT64(&MF_MT_FRAME_SIZE, size)? };
        let rate = (30u64 << 32) | 1u64;
        unsafe { mt.SetUINT64(&MF_MT_FRAME_RATE, rate)? };
        unsafe { handler.SetCurrentMediaType(&mt)? };
        println!("[harness] requested RGB32");
    } else {
        println!("[harness] keeping default media type");
    }

    let mut start_pv = PROPVARIANT::default();
    unsafe {
        // VT_EMPTY == 0 and PROPVARIANT is already zero-initialized.
        let p = (&mut start_pv as *mut PROPVARIANT).cast::<u16>();
        *p = windows::Win32::System::Variant::VT_EMPTY.0;
    }
    eprintln!("[harness] step: SelectStream");
    unsafe { pd.SelectStream(0)? };
    eprintln!("[harness] step: source.Start");
    let started = Instant::now();
    unsafe { source.Start(&pd, std::ptr::null(), &start_pv)? };
    eprintln!("[harness] step: source.Start returned");

    let mut stream: Option<IMFMediaStream> = None;
    let mut source_started = false;
    while !source_started {
        eprintln!("[harness] getting source event");
        let ev = unsafe { source.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        eprintln!("[harness] source event obtained");
        let met = unsafe { ev.GetType()? };
        eprintln!("[harness] source event type {met}");
        match met {
            x if x == MENewStream.0 as u32 => {
                eprintln!("[harness] MENewStream branch");
                let mut pv = unsafe { ev.GetValue()? };
                eprintln!("[harness] MENewStream got pv vt={}", unsafe { pv.Anonymous.Anonymous.vt.0 });
                if let Some(unk) = unsafe { pv_unknown(&pv) } {
                    eprintln!("[harness] MENewStream got unk");
                    let s = unk.cast::<IMFMediaStream>().map_err(|e| format!("cast IMFMediaStream: {e:?}"))?;
                    eprintln!("[harness] MENewStream cast ok");
                    stream = Some(s);
                    println!("[harness] source event MENewStream");
                }
                unsafe { let _ = PropVariantClear(&mut pv); }
            }
            x if x == MESourceStarted.0 as u32 => {
                source_started = true;
                println!(
                    "[harness] source event MESourceStarted (+{} ms)",
                    started.elapsed().as_millis()
                );
            }
            x if x == MESourceStopped.0 as u32 => println!("[harness] source event MESourceStopped"),
            other => println!("[harness] source event {other}"),
        }
    }
    let stream = stream.ok_or("MENewStream never delivered a stream")?;

    let mut frame = 0u32;
    let mut saved_early = false;
    let mut saved_mid = false;
    let mut saved_late = false;
    let mut saved_later = false;
    let mut last_black = Duration::ZERO;
    let mut first_live: Option<Duration> = None;

    while started.elapsed() < Duration::from_secs_f32(seconds) {
        let sent = Instant::now();
        unsafe { stream.RequestSample(None) }.map_err(|e| format!("RequestSample failed: {e:?}"))?;
        let sample = loop {
            let ev = unsafe { stream.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                .map_err(|e| format!("stream.GetEvent failed: {e:?}"))?;
            let met = unsafe { ev.GetType() }.map_err(|e| format!("GetType failed: {e:?}"))?;
            if met == MEMediaSample.0 as u32 {
                let mut pv = unsafe { ev.GetValue() }.map_err(|e| format!("event.GetValue failed: {e:?}"))?;
                let unk = unsafe { pv_unknown(&pv) }.ok_or("sample event without IMFSample")?;
                unsafe { let _ = PropVariantClear(&mut pv); }
                let smp = unk.cast::<IMFSample>().map_err(|e| format!("cast IMFSample failed: {e:?}"))?;
                println!("[harness] sample ok raw={:p}", Interface::as_raw(&smp));
                break smp;
            } else if met == MEStreamStarted.0 as u32 {
                println!(
                    "[harness] stream event MEStreamStarted (+{} ms)",
                    started.elapsed().as_millis()
                );
            } else if met == MEError.0 as u32 {
                let st = unsafe { ev.GetStatus()? };
                println!("[harness] stream event MEError {st:?}");
                return Err("stream error".into());
            } else {
                println!("[harness] stream event {met}");
            }
        };
        let elapsed = started.elapsed();
        let data = read_sample(&sample).map_err(|e| format!("read_sample: {e}"))?;
        let (min, max, is_black) = stats(&data);
        if frame < 4 || frame % 30 == 0 {
            println!(
                "[harness] frame {frame:4} t={:6.2}s pull={:4}ms {} min={min} max={max} black={is_black}",
                elapsed.as_secs_f32(),
                sent.elapsed().as_millis(),
                if data.nv12 { "NV12" } else { "RGB32" }
            );
        }
        if is_black {
            last_black = elapsed;
        } else if first_live.is_none() {
            first_live = Some(elapsed);
        }

        let save = |name: &str, data: &SampleData| {
            let path = out_dir.join(name);
            if let Err(e) = write_bmp(&path, &bgr_of(data)) {
                println!("[harness] failed to write {}: {e}", path.display());
            } else {
                println!("[harness] wrote {}", path.display());
            }
        };
        if !saved_early && elapsed >= Duration::from_millis(500) {
            saved_early = true;
            save("frame_0500ms.bmp", &data);
        }
        if !saved_mid && elapsed >= Duration::from_millis(3000) {
            saved_mid = true;
            save("frame_3000ms.bmp", &data);
        }
        if !saved_late && elapsed >= Duration::from_millis(6000) {
            saved_late = true;
            save("frame_6000ms.bmp", &data);
        }
        if !saved_later && elapsed >= Duration::from_millis(7500) {
            saved_later = true;
            save("frame_7500ms.bmp", &data);
        }
        frame += 1;
        if elapsed.as_secs_f32() > seconds {
            break;
        }
    }

    println!(
        "[harness] total frames={frame}, last black frame at {:.2}s, first live frame at {:?}",
        last_black.as_secs_f32(),
        first_live.map(|d| d.as_secs_f32())
    );

    eprintln!("[harness] cleanup: Stop");
    let _ = unsafe { source.Stop() };
    eprintln!("[harness] cleanup: Shutdown");
    let _ = unsafe { source.Shutdown() };
    eprintln!("[harness] cleanup: drop stream");
    drop(stream);
    eprintln!("[harness] cleanup: drop activate/source/factory");
    drop(source);
    drop(activate);
    drop(factory);
    eprintln!("[harness] cleanup: done");
    unsafe {
        let _ = MFShutdown();
        let _ = CoUninitialize();
    }
    Ok(())
}

unsafe extern "system" fn veh(info: *mut windows::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    use windows::Win32::System::Diagnostics::Debug::*;
    if info.is_null() {
        return 0;
    }
    let rec = &*(*info).ExceptionRecord;
    eprintln!(
        "[harness] EXCEPTION code={:#x} flags={:#x} addr={:p} info=[{:#x}, {:#x}]",
        rec.ExceptionCode.0 as u32, rec.ExceptionFlags, rec.ExceptionAddress,
        rec.ExceptionInformation[0], rec.ExceptionInformation[1]
    );
    0 // EXCEPTION_CONTINUE_SEARCH
}

fn main() {
    unsafe {
        windows::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(veh));
    }
    if let Err(e) = run() {
        eprintln!("[harness] ERROR: {e}");
        std::process::exit(1);
    }
}
