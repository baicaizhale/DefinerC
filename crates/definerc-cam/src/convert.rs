//! Fixed output format and pixel conversions.
//!
//! The virtual camera always exposes 1280x720 @ 30 fps in NV12 and RGB32, so
//! every consumer sees a stable media type no matter which physical camera is
//! attached. Frames coming from the real camera are converted when necessary.

pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
pub const FPS: u32 = 30;
pub const FRAME_DURATION_HNS: i64 = 333_333; // 100ns units (~33.33 ms)

pub const NV12_SIZE: usize = WIDTH * HEIGHT * 3 / 2;
pub const RGB32_SIZE: usize = WIDTH * HEIGHT * 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameFormat {
    Nv12,
    Rgb32,
}

impl FrameFormat {
    pub fn buffer_size(self) -> usize {
        match self {
            FrameFormat::Nv12 => NV12_SIZE,
            FrameFormat::Rgb32 => RGB32_SIZE,
        }
    }
}

/// Fill a frame with pure black in the requested format.
pub fn fill_black(format: FrameFormat, dst: &mut [u8]) {
    match format {
        FrameFormat::Nv12 => {
            // Studio-range black: Y = 16, Cb = Cr = 128.
            let (y, uv) = dst.split_at_mut(WIDTH * HEIGHT);
            y.fill(16);
            uv.fill(128);
        }
        FrameFormat::Rgb32 => dst.fill(0),
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}

/// RGB32 (B,G,R,X, top-down, stride = W*4) -> NV12 (BT.709, limited range).
pub fn rgb32_to_nv12(src: &[u8], dst: &mut [u8]) {
    debug_assert!(src.len() >= RGB32_SIZE && dst.len() >= NV12_SIZE);
    let (y_plane, uv_plane) = dst.split_at_mut(WIDTH * HEIGHT);

    let mut y = 0usize;
    while y < HEIGHT {
        let mut x = 0usize;
        while x < WIDTH {
            let mut cb_sum = 0i32;
            let mut cr_sum = 0i32;

            for dy in 0..2 {
                for dx in 0..2 {
                    let px = x + dx;
                    let py = y + dy;
                    let i = (py * WIDTH + px) * 4;
                    let b = src[i] as i32;
                    let g = src[i + 1] as i32;
                    let r = src[i + 2] as i32;

                    // BT.709 limited range luma: 16 + 0.1826 R + 0.6142 G + 0.0620 B
                    let luma = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
                    y_plane[py * WIDTH + px] = clamp_u8(luma);

                    // Cb = 128 - 0.1006 R - 0.3386 G + 0.4392 B
                    // Cr = 128 + 0.4392 R - 0.3989 G - 0.0403 B
                    cb_sum += ((128 << 8) - 26 * r - 87 * g + 112 * b) >> 8;
                    cr_sum += ((128 << 8) + 112 * r - 102 * g - 10 * b) >> 8;
                }
            }

            let uv_i = WIDTH * HEIGHT + (y / 2) * WIDTH + x;
            uv_plane[(y / 2) * WIDTH + x] = clamp_u8((cb_sum + 2) / 4);
            uv_plane[(y / 2) * WIDTH + x + 1] = clamp_u8((cr_sum + 2) / 4);
            let _ = uv_i;
            x += 2;
        }
        y += 2;
    }
}

/// NV12 (BT.709, limited range) -> RGB32 (B,G,R,255, top-down, stride = W*4).
pub fn nv12_to_rgb32(src: &[u8], dst: &mut [u8]) {
    debug_assert!(src.len() >= NV12_SIZE && dst.len() >= RGB32_SIZE);
    let (y_plane, uv_plane) = src.split_at(WIDTH * HEIGHT);

    for row in 0..HEIGHT {
        let uv_row = (row / 2) * WIDTH;
        let dst_row = row * WIDTH * 4;
        let y_row = row * WIDTH;
        for x in 0..WIDTH {
            let yy = (y_plane[y_row + x] as i32) - 16;
            let uv_x = uv_row + (x & !1);
            let u = (uv_plane[uv_x] as i32) - 128;
            let v = (uv_plane[uv_x + 1] as i32) - 128;

            let c = 298 * yy + 128;
            let r = (c + 459 * v) >> 8;
            let g = (c - 55 * u - 136 * v) >> 8;
            let b = (c + 541 * u) >> 8;

            let o = dst_row + x * 4;
            dst[o] = clamp_u8(b);
            dst[o + 1] = clamp_u8(g);
            dst[o + 2] = clamp_u8(r);
            dst[o + 3] = 255;
        }
    }
}

pub fn convert_frame(
    src_format: FrameFormat,
    src: &[u8],
    dst_format: FrameFormat,
    dst: &mut [u8],
) {
    match (src_format, dst_format) {
        (FrameFormat::Nv12, FrameFormat::Nv12) | (FrameFormat::Rgb32, FrameFormat::Rgb32) => {
            let n = dst.len().min(src.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
        (FrameFormat::Rgb32, FrameFormat::Nv12) => rgb32_to_nv12(src, dst),
        (FrameFormat::Nv12, FrameFormat::Rgb32) => nv12_to_rgb32(src, dst),
    }
}
