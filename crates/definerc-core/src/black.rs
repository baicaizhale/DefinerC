//! Black-frame synthesis and Gaussian-like blur for media samples.
//!
//! Both work by overwriting the sample's pixel data in place, so the sample
//! keeps its buffer type, timestamps and metadata and the pipeline sees
//! exactly the same object it would have received anyway. Only system-memory
//! buffers with a single, lockable surface are touched; anything else (GPU
//! surfaces, compressed formats, unknown layouts) is left untouched and the
//! function reports `false`.

use windows::Win32::Media::MediaFoundation::*;
use windows_core::{Interface, Result};

use crate::{blur, downscale};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PixelFormat {
    Nv12,
    I420,
    Iyuv,
    Yv12,
    Yuy2,
    Uyvy,
    Rgb32,
    Rgb24,
}

impl PixelFormat {
    pub fn name(self) -> &'static str {
        match self {
            PixelFormat::Nv12 => "NV12",
            PixelFormat::I420 => "I420",
            PixelFormat::Iyuv => "IYUV",
            PixelFormat::Yv12 => "YV12",
            PixelFormat::Yuy2 => "YUY2",
            PixelFormat::Uyvy => "UYVY",
            PixelFormat::Rgb32 => "RGB32",
            PixelFormat::Rgb24 => "RGB24",
        }
    }

    fn planar420(self) -> bool {
        matches!(self, PixelFormat::Nv12 | PixelFormat::I420 | PixelFormat::Iyuv | PixelFormat::Yv12)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrameLayout {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    /// `MF_MT_DEFAULT_STRIDE` when the media type declares one.
    pub default_stride: Option<i32>,
}

impl FrameLayout {
    /// Smallest valid stride (tightly packed rows).
    pub fn min_stride(&self) -> usize {
        match self.format {
            PixelFormat::Nv12 | PixelFormat::I420 | PixelFormat::Iyuv | PixelFormat::Yv12 => {
                self.width as usize
            }
            PixelFormat::Yuy2 | PixelFormat::Uyvy => self.width as usize * 2,
            PixelFormat::Rgb32 => self.width as usize * 4,
            PixelFormat::Rgb24 => self.width as usize * 3,
        }
    }

    /// Bytes occupied by the picture for the given stride.
    fn picture_bytes(&self, stride: usize) -> usize {
        let h = self.height as usize;
        if self.format.planar420() {
            stride * h * 3 / 2
        } else {
            stride * h
        }
    }
}

/// Inspect a media type; `None` for anything that cannot be edited.
pub fn layout_of(mt: &IMFMediaType) -> Option<FrameLayout> {
    let major = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }.ok()?;
    if major != MFMediaType_Video {
        return None;
    }
    let sub = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    let format = if sub == MFVideoFormat_NV12 {
        PixelFormat::Nv12
    } else if sub == MFVideoFormat_I420 {
        PixelFormat::I420
    } else if sub == MFVideoFormat_IYUV {
        PixelFormat::Iyuv
    } else if sub == MFVideoFormat_YV12 {
        PixelFormat::Yv12
    } else if sub == MFVideoFormat_YUY2 {
        PixelFormat::Yuy2
    } else if sub == MFVideoFormat_UYVY {
        PixelFormat::Uyvy
    } else if sub == MFVideoFormat_RGB32 {
        PixelFormat::Rgb32
    } else if sub == MFVideoFormat_RGB24 {
        PixelFormat::Rgb24
    } else {
        return None;
    };
    let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let width = (size >> 32) as u32;
    let height = size as u32;
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    // Packed 4:2:2 needs an even width, 4:2:0 additionally an even height.
    if width % 2 != 0 || (format.planar420() && height % 2 != 0) {
        return None;
    }
    if unsafe { mt.GetUINT32(&MF_MT_COMPRESSED) }.map(|v| v != 0).unwrap_or(false) {
        return None;
    }
    let default_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .ok()
        .map(|v| v as i32);
    Some(FrameLayout {
        format,
        width,
        height,
        default_stride,
    })
}

/// Overwrite every pixel of the sample with pure black. Returns whether the
/// sample was modified.
pub fn blacken_sample(sample: &IMFSample, layout: &FrameLayout) -> Result<bool> {
    edit_sample(sample, layout, |pixels| pixels.blacken())
}

pub fn blacken_buffer(buffer: &IMFMediaBuffer, layout: &FrameLayout) -> Result<bool> {
    edit_buffer(buffer, layout, |pixels| pixels.blacken())
}

/// Applies a Gaussian-like blur to the sample's live picture. Returns whether
/// the sample was modified.
pub fn blur_sample(sample: &IMFSample, layout: &FrameLayout, pct: u32) -> Result<bool> {
    edit_sample(sample, layout, |pixels| pixels.blur(pct))
}

/// Reduces the effective resolution of the live picture by `factor` (every
/// `factor` x `factor` source pixels become one). Returns whether the sample
/// was modified.
pub fn downscale_sample(sample: &IMFSample, layout: &FrameLayout, factor: u32) -> Result<bool> {
    edit_sample(sample, layout, |pixels| pixels.downscale(factor))
}

/// Locks a single-buffer, system-memory sample and runs `f` on its pixels.
pub fn edit_sample(
    sample: &IMFSample,
    layout: &FrameLayout,
    f: impl Fn(&mut FramePixels) -> bool,
) -> Result<bool> {
    let count = unsafe { sample.GetBufferCount()? };
    if count != 1 {
        return Ok(false);
    }
    let buffer = unsafe { sample.GetBufferByIndex(0)? };
    edit_buffer(&buffer, layout, f)
}

/// A locked, bounds-checked system-memory picture.
pub struct FramePixels {
    pub layout: FrameLayout,
    scan0: *mut u8,
    pitch: isize,
    lower: isize,
    upper: isize,
}

impl FramePixels {
    /// Fills every scanline with black (Y=0 or 16, UV=128, RGB=0).
    pub fn blacken(&mut self) -> bool {
        let h = self.layout.height as usize;
        let row_bytes = self.layout.min_stride();
        let write_row = |base: *mut u8, chroma: bool| unsafe {
            let row = std::slice::from_raw_parts_mut(base, row_bytes);
            match self.layout.format {
                PixelFormat::Nv12 => {
                    std::ptr::write_bytes(row.as_mut_ptr(), if chroma { 128 } else { 0 }, row.len());
                }
                PixelFormat::I420 | PixelFormat::Iyuv | PixelFormat::Yv12 => {
                    std::ptr::write_bytes(row.as_mut_ptr(), if chroma { 128 } else { 0 }, row.len());
                }
                PixelFormat::Yuy2 => {
                    for c in row.chunks_exact_mut(4) {
                        c.copy_from_slice(&[0, 128, 0, 128]);
                    }
                }
                PixelFormat::Uyvy => {
                    for c in row.chunks_exact_mut(4) {
                        c.copy_from_slice(&[128, 0, 128, 0]);
                    }
                }
                PixelFormat::Rgb32 | PixelFormat::Rgb24 => {
                    std::ptr::write_bytes(row.as_mut_ptr(), 0, row.len());
                }
            }
        };
        unsafe {
            for r in 0..h {
                write_row(self.scan0.offset(self.pitch * r as isize), false);
            }
            match self.layout.format {
                PixelFormat::Nv12 => {
                    let chroma_base = self.scan0.offset(self.pitch * h as isize);
                    for r in 0..h / 2 {
                        write_row(chroma_base.offset(self.pitch * r as isize), true);
                    }
                }
                PixelFormat::I420 | PixelFormat::Iyuv | PixelFormat::Yv12 => {
                    let half_pitch = self.pitch / 2;
                    let first = self.scan0.offset(self.pitch * h as isize);
                    let second = first.offset(half_pitch * (h / 2) as isize);
                    for r in 0..h / 2 {
                        write_row(first.offset(half_pitch * r as isize), true);
                        write_row(second.offset(half_pitch * r as isize), true);
                    }
                }
                _ => {}
            }
        }
        true
    }

    /// Blurs the picture according to `pct` (0..=100). Planar 4:2:0 blurs luma
    /// and chroma separately; packed 4:2:2 blurs luma and chroma separately;
    /// RGB blurs the three interleaved channels. Bottom-up buffers are skipped.
    pub fn blur(&mut self, pct: u32) -> bool {
        if pct == 0 || self.pitch <= 0 {
            return false;
        }
        let w = self.layout.width as usize;
        let h = self.layout.height as usize;
        let r = blur::radius_for(pct, self.layout.width, self.layout.height);
        if r == 0 {
            return true;
        }
        let chroma_r = (r / 2).max(1);
        let stride = self.pitch as usize;

        match self.layout.format {
            PixelFormat::Nv12 | PixelFormat::I420 | PixelFormat::Iyuv | PixelFormat::Yv12 => {
                let Some(y) = self.read_rows(0, w, h, stride) else { return false };
                let chroma_start = stride * h;
                if self.layout.format == PixelFormat::Nv12 {
                    let Some(uv) = self.read_rows(chroma_start, w, h / 2, stride) else { return false };
                    let mut y = y;
                    let mut uv = uv;
                    blur::blur_plane(&mut y, w, h, r);
                    blur::blur_plane(&mut uv, w, h / 2, chroma_r);
                    self.write_rows(0, w, h, stride, &y)
                        && self.write_rows(chroma_start, w, h / 2, stride, &uv)
                } else {
                    let half = stride / 2;
                    let chroma_h = h / 2;
                    let Some(first) = self.read_rows(chroma_start, w / 2, chroma_h, half) else { return false };
                    let Some(second) = self.read_rows(chroma_start + half * chroma_h, w / 2, chroma_h, half) else { return false };
                    let mut first = first;
                    let mut second = second;
                    blur::blur_plane(&mut first, w / 2, chroma_h, chroma_r);
                    blur::blur_plane(&mut second, w / 2, chroma_h, chroma_r);
                    let mut y = y;
                    blur::blur_plane(&mut y, w, h, r);
                    self.write_rows(0, w, h, stride, &y)
                        && self.write_rows(chroma_start, w / 2, chroma_h, half, &first)
                        && self.write_rows(chroma_start + half * chroma_h, w / 2, chroma_h, half, &second)
                }
            }
            PixelFormat::Yuy2 | PixelFormat::Uyvy => {
                let Some(mut raw) = self.read_rows(0, stride, h, stride) else { return false };
                let mut y = vec![0u8; w * h];
                let mut u = vec![0u8; (w / 2) * h];
                let mut v = vec![0u8; (w / 2) * h];
                let uyvy = self.layout.format == PixelFormat::Uyvy;
                for row in 0..h {
                    for pair in 0..w / 2 {
                        let at = row * stride + pair * 4;
                        let (u0, v0, y0, y1) = if uyvy {
                            (raw[at], raw[at + 2], raw[at + 1], raw[at + 3])
                        } else {
                            (raw[at + 1], raw[at + 3], raw[at], raw[at + 2])
                        };
                        y[row * w + pair * 2] = y0;
                        y[row * w + pair * 2 + 1] = y1;
                        u[row * (w / 2) + pair] = u0;
                        v[row * (w / 2) + pair] = v0;
                    }
                }
                blur::blur_plane(&mut y, w, h, r);
                blur::blur_plane(&mut u, w / 2, h, chroma_r);
                blur::blur_plane(&mut v, w / 2, h, chroma_r);
                for row in 0..h {
                    for pair in 0..w / 2 {
                        let at = row * stride + pair * 4;
                        let y0 = y[row * w + pair * 2];
                        let y1 = y[row * w + pair * 2 + 1];
                        let u0 = u[row * (w / 2) + pair];
                        let v0 = v[row * (w / 2) + pair];
                        if uyvy {
                            raw[at] = u0;
                            raw[at + 1] = y0;
                            raw[at + 2] = v0;
                            raw[at + 3] = y1;
                        } else {
                            raw[at] = y0;
                            raw[at + 1] = u0;
                            raw[at + 2] = y1;
                            raw[at + 3] = v0;
                        }
                    }
                }
                self.write_rows(0, stride, h, stride, &raw)
            }
            PixelFormat::Rgb32 | PixelFormat::Rgb24 => {
                let bpp = if self.layout.format == PixelFormat::Rgb32 { 4 } else { 3 };
                let Some(mut raw) = self.read_rows(0, stride, h, stride) else { return false };
                blur::blur_interleaved(&mut raw, w, h, bpp, r);
                self.write_rows(0, stride, h, stride, &raw)
            }
        }
    }

    /// Lowers the effective resolution by `factor`: every `factor` x `factor`
    /// block of source pixels is replaced by its average. Chroma planes get
    /// half that factor, since they already cover two by two luma samples.
    /// Bottom-up buffers are skipped, as with `blur`.
    pub fn downscale(&mut self, factor: u32) -> bool {
        if factor <= 1 || self.pitch <= 0 {
            return false;
        }
        let f = factor as usize;
        let cf = (f / 2).max(1);
        let w = self.layout.width as usize;
        let h = self.layout.height as usize;
        let stride = self.pitch as usize;

        match self.layout.format {
            PixelFormat::Nv12 | PixelFormat::I420 | PixelFormat::Iyuv | PixelFormat::Yv12 => {
                let Some(y) = self.read_rows(0, w, h, stride) else { return false };
                let chroma_start = stride * h;
                if self.layout.format == PixelFormat::Nv12 {
                    let Some(uv) = self.read_rows(chroma_start, w, h / 2, stride) else { return false };
                    let mut y = y;
                    let mut uv = uv;
                    downscale::pixelate_plane(&mut y, w, h, f);
                    downscale::pixelate_plane(&mut uv, w, h / 2, cf);
                    self.write_rows(0, w, h, stride, &y)
                        && self.write_rows(chroma_start, w, h / 2, stride, &uv)
                } else {
                    let half = stride / 2;
                    let chroma_h = h / 2;
                    let Some(first) = self.read_rows(chroma_start, w / 2, chroma_h, half) else { return false };
                    let Some(second) = self.read_rows(chroma_start + half * chroma_h, w / 2, chroma_h, half) else { return false };
                    let mut first = first;
                    let mut second = second;
                    downscale::pixelate_plane(&mut first, w / 2, chroma_h, cf);
                    downscale::pixelate_plane(&mut second, w / 2, chroma_h, cf);
                    let mut y = y;
                    downscale::pixelate_plane(&mut y, w, h, f);
                    self.write_rows(0, w, h, stride, &y)
                        && self.write_rows(chroma_start, w / 2, chroma_h, half, &first)
                        && self.write_rows(chroma_start + half * chroma_h, w / 2, chroma_h, half, &second)
                }
            }
            PixelFormat::Yuy2 | PixelFormat::Uyvy => {
                let Some(mut raw) = self.read_rows(0, stride, h, stride) else { return false };
                let mut y = vec![0u8; w * h];
                let mut u = vec![0u8; (w / 2) * h];
                let mut v = vec![0u8; (w / 2) * h];
                let uyvy = self.layout.format == PixelFormat::Uyvy;
                for row in 0..h {
                    for pair in 0..w / 2 {
                        let at = row * stride + pair * 4;
                        let (u0, v0, y0, y1) = if uyvy {
                            (raw[at], raw[at + 2], raw[at + 1], raw[at + 3])
                        } else {
                            (raw[at + 1], raw[at + 3], raw[at], raw[at + 2])
                        };
                        y[row * w + pair * 2] = y0;
                        y[row * w + pair * 2 + 1] = y1;
                        u[row * (w / 2) + pair] = u0;
                        v[row * (w / 2) + pair] = v0;
                    }
                }
                downscale::pixelate_plane(&mut y, w, h, f);
                downscale::pixelate_plane(&mut u, w / 2, h, cf);
                downscale::pixelate_plane(&mut v, w / 2, h, cf);
                for row in 0..h {
                    for pair in 0..w / 2 {
                        let at = row * stride + pair * 4;
                        let y0 = y[row * w + pair * 2];
                        let y1 = y[row * w + pair * 2 + 1];
                        let u0 = u[row * (w / 2) + pair];
                        let v0 = v[row * (w / 2) + pair];
                        if uyvy {
                            raw[at] = u0;
                            raw[at + 1] = y0;
                            raw[at + 2] = v0;
                            raw[at + 3] = y1;
                        } else {
                            raw[at] = y0;
                            raw[at + 1] = u0;
                            raw[at + 2] = y1;
                            raw[at + 3] = v0;
                        }
                    }
                }
                self.write_rows(0, stride, h, stride, &raw)
            }
            PixelFormat::Rgb32 | PixelFormat::Rgb24 => {
                let bpp = if self.layout.format == PixelFormat::Rgb32 { 4 } else { 3 };
                let Some(mut raw) = self.read_rows(0, stride, h, stride) else { return false };
                downscale::pixelate_interleaved(&mut raw, w, h, bpp, f);
                self.write_rows(0, stride, h, stride, &raw)
            }
        }
    }

    fn read_rows(&self, offset: usize, width: usize, height: usize, stride: usize) -> Option<Vec<u8>> {
        let byte_len = width.checked_add(stride.checked_mul(height.saturating_sub(1))?)?;
        let start = isize::try_from(offset).ok()?;
        if start < self.lower || start.checked_add(byte_len as isize)? > self.upper {
            return None;
        }
        let mut out = vec![0u8; byte_len];
        for row in 0..height {
            let at = start + (row * stride) as isize;
            unsafe {
                let src = std::slice::from_raw_parts(self.scan0.offset(at), width);
                let dst = &mut out[row * stride..row * stride + width];
                dst.copy_from_slice(src);
            }
        }
        Some(out)
    }

    fn write_rows(&mut self, offset: usize, width: usize, height: usize, stride: usize, data: &[u8]) -> bool {
        let byte_len = match stride
            .checked_mul(height.saturating_sub(1))
            .and_then(|v| width.checked_add(v))
        {
            Some(v) => v,
            None => return false,
        };
        let start = match isize::try_from(offset) {
            Ok(v) => v,
            Err(_) => return false,
        };
        if data.len() < byte_len || start < self.lower || start.checked_add(byte_len as isize).is_none_or(|end| end > self.upper) {
            return false;
        }
        for row in 0..height {
            let at = start + (row * stride) as isize;
            unsafe {
                let src = &data[row * stride..row * stride + width];
                let dst = std::slice::from_raw_parts_mut(self.scan0.offset(at), width);
                dst.copy_from_slice(src);
            }
        }
        true
    }
}

pub fn edit_buffer(
    buffer: &IMFMediaBuffer,
    layout: &FrameLayout,
    f: impl Fn(&mut FramePixels) -> bool,
) -> Result<bool> {
    let current = unsafe { buffer.GetCurrentLength()? } as usize;
    if current == 0 {
        return Ok(false);
    }

    // Preferred path: the buffer knows its real scanline origin and pitch.
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        if let Ok(buf2d2) = buf2d.cast::<IMF2DBuffer2>() {
            let mut scan0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            let mut start: *mut u8 = std::ptr::null_mut();
            let mut len: u32 = 0;
            let locked = unsafe {
                buf2d2.Lock2DSize(
                    MF2DBuffer_LockFlags_Write,
                    &mut scan0,
                    &mut pitch,
                    &mut start,
                    &mut len,
                )
            };
            if locked.is_ok() {
                let done = scan0.is_null()
                    || pitch == 0
                    || start.is_null()
                    || !pitch_ok(layout, pitch)
                    || !within(start, len as usize, scan0, pitch, layout);
                let mut pixels = FramePixels::new(*layout, scan0, pitch as isize);
                let filled = !done && f(&mut pixels);
                let _ = unsafe { buf2d2.Unlock2D() };
                if filled {
                    return Ok(true);
                }
            }
        } else {
            let mut scan0: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            if unsafe { buf2d.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
                let ok = !scan0.is_null() && pitch != 0 && pitch_ok(layout, pitch);
                let mut pixels = FramePixels::new(*layout, scan0, pitch as isize);
                let filled = ok && f(&mut pixels);
                let _ = unsafe { buf2d.Unlock2D() };
                if filled {
                    return Ok(true);
                }
            }
        }
    }

    // Fallback: plain memory buffer. The image starts at the buffer start; the
    // stride comes from the media type or is derived from the buffer length.
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut max_len = 0u32;
    let mut cur_len = 0u32;
    unsafe { buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))? };
    let filled = if ptr.is_null() || cur_len == 0 || cur_len > max_len {
        false
    } else {
        let min = layout.min_stride();
        let mut stride = layout
            .default_stride
            .map(|s| s.unsigned_abs() as usize)
            .unwrap_or(0);
        let h = layout.height as usize;
        if stride < min || layout.picture_bytes(stride) > cur_len as usize {
            let derived = if layout.format.planar420() {
                (cur_len as usize * 2 / 3) / h
            } else {
                cur_len as usize / h
            };
            stride = if derived >= min && layout.picture_bytes(derived) <= cur_len as usize {
                derived
            } else {
                min
            };
        }
        let needed = layout.picture_bytes(stride);
        if needed <= cur_len as usize {
            let mut pixels = FramePixels::new(*layout, ptr, stride as isize);
            f(&mut pixels)
        } else {
            false
        }
    };
    let _ = unsafe { buffer.Unlock() };
    Ok(filled)
}

impl FramePixels {
    fn new(layout: FrameLayout, scan0: *mut u8, pitch: isize) -> Self {
        let rows = if layout.format.planar420() {
            layout.height as usize * 3 / 2
        } else {
            layout.height as usize
        };
        let row_bytes = layout.min_stride();
        let span = pitch * (rows.saturating_sub(1) as isize);
        let (lower, upper) = if pitch >= 0 {
            (0, span + row_bytes as isize)
        } else {
            (span, row_bytes as isize)
        };
        Self { layout, scan0, pitch, lower, upper }
    }
}

/// NV12 chroma and 4:2:0 planes follow luma in scan order; that only holds for
/// a positive pitch, so planar formats never take a bottom-up path.
fn pitch_ok(layout: &FrameLayout, pitch: i32) -> bool {
    let abs = pitch.unsigned_abs() as usize;
    if abs < layout.min_stride() {
        return false;
    }
    pitch > 0 || !layout.format.planar420()
}

/// Check that every row we are about to write lies inside the buffer.
fn within(start: *mut u8, len: usize, scan0: *const u8, pitch: i32, layout: &FrameLayout) -> bool {
    let row_bytes = layout.min_stride();
    let rows = if layout.format.planar420() {
        layout.height as usize * 3 / 2
    } else {
        layout.height as usize
    };
    let stride = pitch as isize;
    let first = scan0 as isize;
    let last = first + stride * (rows as isize - 1);
    let lo = first.min(last);
    let hi = first.max(last) + row_bytes as isize;
    let base = start as isize;
    lo >= base && hi <= base + len as isize
}
