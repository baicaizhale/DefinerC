//! Live camera preview for the main window.
//!
//! The preview opens the selected camera directly through Media Foundation,
//! i.e. through the same Windows Frame Server / device MFT pipeline every
//! other application uses. That means the picture shown here is exactly what
//! an application sees: black during the configured delay, blurred and
//! freeze-limited afterwards when the camera is protected, and untouched for
//! cameras that are not in the MFT chain.
//!
//! Frames arrive on the UI thread through a `naui::Sender` so that no COM or
//! Media Foundation call ever happens on the UI thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use naui::Sender;
use definerc_core::sys::wide;
use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// What the capture thread reports to the UI thread.
#[derive(Clone, Debug)]
pub enum Frame {
    /// The camera source and reader were created.
    Started,
    /// One RGBA frame (top-down, tightly packed), downscaled for the UI.
    Image { width: u32, height: u32, rgba: Vec<u8> },
    /// Could not open or read this camera.
    Error(String),
    /// The capture thread ended (also sent after [`Frame::Error`]).
    Stopped,
}

/// A running preview capture. Dropping it stops the worker thread.
pub struct Preview {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Preview {
    pub fn start(link: &str, sender: Sender<(u64, Frame)>, id: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let link = link.to_string();
        let stop_flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("DefinerC-Preview".into())
            .spawn(move || {
                let result = capture(&link, &stop_flag, &sender, id);
                if let Err(error) = result {
                    let _ = sender.send((id, Frame::Error(error)));
                }
                let _ = sender.send((id, Frame::Stopped));
            });
        Self { stop, thread: thread.ok() }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// Signals the worker to stop without waiting for it.
    ///
    /// On app exit there is no reason to block the UI thread on a camera read
    /// or Media Foundation shutdown: the process is about to end and Windows
    /// reclaims the detached thread. Dropping the `JoinHandle` detaches it, so
    /// `Drop` will not join either.
    pub fn signal_stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take();
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture(
    link: &str,
    stop: &AtomicBool,
    sender: &Sender<(u64, Frame)>,
    id: u64,
) -> Result<(), String> {
    // SAFETY: COM and Media Foundation are initialized and shut down on this
    // worker thread only.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            let _ = CoUninitialize();
            return Err(format!("无法启动媒体基础：{e}"));
        }
    }
    let result = capture_inner(link, stop, sender, id);
    unsafe {
        let _ = MFShutdown();
        let _ = CoUninitialize();
    }
    result
}

fn plog(message: &str) {
    use std::io::Write as _;
    let path = std::env::temp_dir().join("DefinerC-preview.log");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{message}");
    }
}

fn capture_inner(
    link: &str,
    stop: &AtomicBool,
    sender: &Sender<(u64, Frame)>,
    id: u64,
) -> Result<(), String> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs, 2)
            .map_err(|e| format!("MFCreateAttributes: {e}"))?;
        let attrs = attrs.ok_or("MFCreateAttributes 返回空")?;
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|e| format!("设置摄像头类型失败：{e}"))?;
        let wide_link = wide(link);
        attrs
            .SetString(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                PCWSTR(wide_link.as_ptr()),
            )
            .map_err(|e| format!("设置摄像头路径失败：{e}"))?;
        let source = MFCreateDeviceSource(&attrs)
            .map_err(|e| format!("无法打开摄像头（可能被其他程序占用）：{e}"))?;

        let mut reader_attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut reader_attrs, 1)
            .map_err(|e| format!("MFCreateAttributes: {e}"))?;
        let reader_attrs = reader_attrs.ok_or("MFCreateAttributes 返回空")?;
        reader_attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|e| format!("启用视频转换失败：{e}"))?;
        let reader = MFCreateSourceReaderFromMediaSource(&source, Some(&reader_attrs))
            .map_err(|e| format!("无法创建预览读取器：{e}"))?;

        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        reader
            .SetStreamSelection(stream, true)
            .map_err(|e| format!("选择视频流失败：{e}"))?;

        // Ask for a small RGB32 frame: the Source Reader's video processor
        // converts NV12 / YUY2 / MJPG to RGB32 for us when available.
        let req = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
        req.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("设置主类型失败：{e}"))?;
        req.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("设置 RGB32 失败：{e}"))?;
        req.SetUINT64(&MF_MT_FRAME_SIZE, ((320u64) << 32) | 180)
            .map_err(|e| format!("设置预览尺寸失败：{e}"))?;
        // Ask for a small RGB32 frame: the Source Reader's video processor
        // converts NV12 / YUY2 / MJPG for us when the camera supports it. Not
        // every camera does, so the actual format is read back below and
        // decoded as-is when the request is refused.
        let _ = reader.SetCurrentMediaType(stream, None, &req);

        let current = reader
            .GetCurrentMediaType(stream)
            .map_err(|e| format!("无法读取当前视频格式：{e}"))?;
        let subtype = current
            .GetGUID(&MF_MT_SUBTYPE)
            .map_err(|e| format!("无法读取视频子类型：{e}"))?;
        let size = current
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| format!("无法读取视频尺寸：{e}"))?;
        let width = (size >> 32) as u32;
        let height = size as u32;
        // Do not trust MF_MT_DEFAULT_STRIDE here: after the RGB32 request it
        // can still hold width * 4 for an NV12 frame (5120 instead of 1280),
        // which made every frame fail to decode and left the preview empty.
        // to_rgba derives the real stride from the buffer length; the
        // attribute is only consulted for a negative (bottom-up) RGB32 stride.
        let stride_hint = current
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(0);
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(format!("摄像头返回了无效尺寸 {width}x{height}"));
        }
        let _ = sender.send((id, Frame::Started));

        let mut buffer = vec![0u8; width as usize * height as usize * 4];
        let mut logged = false;
        while !stop.load(Ordering::Relaxed) {
            let mut sample: Option<IMFSample> = None;
            let mut flags = 0u32;
            if let Err(e) = reader.ReadSample(
                stream,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            ) {
                return Err(format!("读取预览帧失败：{e}"));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            if flags & MF_SOURCE_READERF_STREAMTICK.0 as u32 != 0 {
                continue;
            }
            let Some(sample) = sample else {
                thread::sleep(Duration::from_millis(20));
                continue;
            };
            if let Some((out_w, out_h, rgba)) =
                to_rgba(&sample, &subtype, width, height, stride_hint, &mut buffer)
            {
                if !logged {
                    logged = true;
                    plog(&format!(
                        "first frame decoded: {out_w}x{out_h} from {width}x{height}"
                    ));
                }
                let _ = sender.send((id, Frame::Image { width: out_w, height: out_h, rgba }));
            } else if !logged {
                logged = true;
                plog(&format!("cannot decode sample for subtype {subtype:?}"));
            }
            // The preview is for human eyes: cap it at roughly 12 fps so the
            // UI thread is never flooded with frame redraws.
            thread::sleep(Duration::from_millis(80));
        }
    }
    Ok(())
}

/// Copies one sample into tightly packed RGBA, scaled down to at most 320 x 180
/// for the preview widget. `scratch` is unused for now but kept to let the
/// caller reuse allocations later.
fn to_rgba(
    sample: &IMFSample,
    subtype: &windows_core::GUID,
    width: u32,
    height: u32,
    stride_hint: i32,
    _scratch: &mut Vec<u8>,
) -> Option<(u32, u32, Vec<u8>)> {
    let count = unsafe { sample.GetBufferCount().ok()? };
    if count != 1 {
        return None;
    }
    let buffer = unsafe { sample.GetBufferByIndex(0).ok()? };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut max_len = 0u32;
    let mut cur_len = 0u32;
    unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len)).ok()? };
    let result = if ptr.is_null() || cur_len == 0 || cur_len > max_len {
        None
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(ptr, cur_len as usize) };
        match effective_stride(bytes.len(), subtype, width, height, stride_hint) {
            Some(stride) => {
                let out = decode_frame(bytes, subtype, width, height, stride);
                if out.is_none() {
                    plog(&format!(
                        "decode_frame failed: len={} stride={stride} {width}x{height} subtype={subtype:?}",
                        bytes.len()
                    ));
                }
                out
            }
            None => {
                plog(&format!(
                    "no stride: len={} hint={stride_hint} {width}x{height} subtype={subtype:?}",
                    bytes.len()
                ));
                None
            }
        }
    };
    let _ = unsafe { buffer.Unlock() };
    result.map(|(w, h, rgba)| downscale(w, h, rgba))
}

/// Works out the row stride from the size of the sample buffer.
///
/// Media Foundation's `MF_MT_DEFAULT_STRIDE` attribute is not reliable on the
/// preview reader (it kept reporting `width * 4` for an NV12 frame), so the
/// stride is derived from how many bytes the sample actually carries. Only a
/// negative RGB32 stride (a bottom-up image) is taken from the hint, because
/// it cannot be seen in the buffer length.
fn effective_stride(
    len: usize,
    subtype: &windows_core::GUID,
    width: u32,
    height: u32,
    hint: i32,
) -> Option<i32> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 {
        return None;
    }
    if *subtype == MFVideoFormat_RGB32 {
        if hint < 0 && hint.unsigned_abs() as usize >= w * 4 {
            return Some(hint);
        }
        let per_row = len / h;
        if per_row >= w * 4 {
            Some(per_row as i32)
        } else {
            None
        }
    } else if *subtype == MFVideoFormat_YUY2 || *subtype == MFVideoFormat_UYVY {
        let per_row = w * 2;
        if len >= per_row * h {
            Some(per_row as i32)
        } else {
            None
        }
    } else if *subtype == MFVideoFormat_NV12
        || *subtype == MFVideoFormat_I420
        || *subtype == MFVideoFormat_IYUV
        || *subtype == MFVideoFormat_YV12
    {
        // 4:2:0: a full-size luma plane and a half-size chroma plane, so the
        // luma stride is two thirds of the buffer divided by the height.
        let y_stride = (len * 2 / 3) / h;
        if y_stride >= w {
            Some(y_stride as i32)
        } else {
            None
        }
    } else {
        None
    }
}

fn decode_frame(
    bytes: &[u8],
    subtype: &windows_core::GUID,
    width: u32,
    height: u32,
    stride: i32,
) -> Option<(u32, u32, Vec<u8>)> {
    let w = width as usize;
    let h = height as usize;
    let row = |index: usize| -> Option<&[u8]> {
        let abs = stride.unsigned_abs() as usize;
        let src_row = if stride < 0 { h - 1 - index } else { index };
        let at = src_row.checked_mul(abs)?;
        bytes.get(at..at.checked_add(w.min(abs))?)
    };
    let mut rgba = vec![0u8; w * h * 4];
    let put = |rgba: &mut [u8], x: usize, y: usize, r: u8, g: u8, b: u8| {
        let at = (y * w + x) * 4;
        rgba[at] = r;
        rgba[at + 1] = g;
        rgba[at + 2] = b;
        rgba[at + 3] = 255;
    };

    if *subtype == MFVideoFormat_RGB32 {
        let abs = stride.unsigned_abs() as usize;
        let row_bytes = w.checked_mul(4)?;
        if abs < row_bytes || bytes.len() < abs.checked_mul(h)? {
            return None;
        }
        for y in 0..h {
            let src_row = if stride < 0 { h - 1 - y } else { y };
            let at = src_row * abs;
            let src = &bytes[at..at + row_bytes];
            for x in 0..w {
                put(&mut rgba, x, y, src[x * 4 + 2], src[x * 4 + 1], src[x * 4]);
            }
        }
        return Some((width, height, rgba));
    }

    if *subtype == MFVideoFormat_NV12
        || *subtype == MFVideoFormat_I420
        || *subtype == MFVideoFormat_IYUV
        || *subtype == MFVideoFormat_YV12
    {
        let y_stride = stride.unsigned_abs() as usize;
        if y_stride < w || w % 2 != 0 || h % 2 != 0 {
            return None;
        }
        let uv_start = y_stride * h;
        let uv_stride = if *subtype == MFVideoFormat_NV12 { y_stride } else { y_stride / 2 };
        let ch = h / 2;
        let needs = uv_start + uv_stride * ch * 2;
        if bytes.len() < needs {
            return None;
        }
        let (u_off, v_off) = if *subtype == MFVideoFormat_YV12 {
            (uv_start + uv_stride * ch, uv_start)
        } else if *subtype == MFVideoFormat_NV12 {
            (uv_start, uv_start + 1)
        } else {
            (uv_start, uv_start + uv_stride * ch)
        };
        let uv_step = if *subtype == MFVideoFormat_NV12 { 2 } else { 1 };
        for y in 0..h {
            let yrow = row(y)?;
            let cy = y / 2;
            for x in 0..w {
                let cx = x / 2;
                let yy = yrow[x] as i32;
                let u = bytes[u_off + cy * uv_stride + cx * uv_step] as i32;
                let v = bytes[v_off + cy * uv_stride + cx * uv_step] as i32;
                let (r, g, b) = yuv_to_rgb(yy, u, v);
                put(&mut rgba, x, y, r, g, b);
            }
        }
        return Some((width, height, rgba));
    }

    if *subtype == MFVideoFormat_YUY2 || *subtype == MFVideoFormat_UYVY {
        let uyvy = *subtype == MFVideoFormat_UYVY;
        for y in 0..h {
            let src = row(y)?;
            if src.len() < w * 2 {
                return None;
            }
            for pair in 0..w / 2 {
                let at = pair * 4;
                let (u0, v0, y0, y1) = if uyvy {
                    (src[at] as i32, src[at + 2] as i32, src[at + 1] as i32, src[at + 3] as i32)
                } else {
                    (src[at + 1] as i32, src[at + 3] as i32, src[at] as i32, src[at + 2] as i32)
                };
                let (r, g, b) = yuv_to_rgb(y0, u0, v0);
                put(&mut rgba, pair * 2, y, r, g, b);
                let (r, g, b) = yuv_to_rgb(y1, u0, v0);
                put(&mut rgba, pair * 2 + 1, y, r, g, b);
            }
        }
        return Some((width, height, rgba));
    }

    None
}

/// BT.601 limited-range YUV to 8-bit RGB.
fn yuv_to_rgb(y: i32, u: i32, v: i32) -> (u8, u8, u8) {
    let c = y - 16;
    let d = u - 128;
    let e = v - 128;
    let clamp = |v: i32| v.clamp(0, 255) as u8;
    (
        clamp((298 * c + 409 * e + 128) >> 8),
        clamp((298 * c - 100 * d - 208 * e + 128) >> 8),
        clamp((298 * c + 516 * d + 128) >> 8),
    )
}

/// Nearest-neighbour downscale so the preview never sends a huge bitmap to the
/// UI thread.
fn downscale(width: u32, height: u32, rgba: Vec<u8>) -> (u32, u32, Vec<u8>) {
    let max_w = 320u32;
    let max_h = 180u32;
    if width <= max_w && height <= max_h {
        return (width, height, rgba);
    }
    let step = ((width + max_w - 1) / max_w).max((height + max_h - 1) / max_h).max(1);
    let out_w = width.div_ceil(step);
    let out_h = height.div_ceil(step);
    let mut out = vec![0u8; out_w as usize * out_h as usize * 4];
    for y in 0..out_h as usize {
        let src_y = (y * step as usize).min(height as usize - 1);
        for x in 0..out_w as usize {
            let src_x = (x * step as usize).min(width as usize - 1);
            let from = (src_y * width as usize + src_x) * 4;
            let to = (y * out_w as usize + x) * 4;
            out[to..to + 4].copy_from_slice(&rgba[from..from + 4]);
        }
    }
    (out_w, out_h, out)
}
