//! A fast, Gaussian-like blur for raw video frames.
//!
//! Horizontal and vertical sliding-window box passes approximate a Gaussian
//! kernel while staying O(width * height) independent of the radius, which
//! matters when a 720p frame is processed inside the camera frame server.
//!
//! The percentage from the settings is mapped to a radius proportional to the
//! smaller frame dimension, so 100% is a strong blur on any resolution and 0%
//! never touches the frame.

/// Radius in pixels for `pct` (0..=100) on a frame of `width` x `height`.
pub fn radius_for(pct: u32, width: u32, height: u32) -> usize {
    if pct == 0 || width == 0 || height == 0 {
        return 0;
    }
    let min = width.min(height) as f64;
    let r = (pct as f64 / 100.0 * min / 14.0).round() as usize;
    // Two O(n) box passes make large radii nearly free, so keep the whole
    // 0..=100% slider range meaningful instead of saturating around 50%.
    r.clamp(1, 64)
}

/// One sliding-window average pass over `len` samples. The window at index `i`
/// covers `[i - r, i + r]` clamped to `0..len`.
fn pass<F: Fn(usize) -> u8, G: FnMut(usize, u8)>(len: usize, r: usize, get: F, mut set: G) {
    if len == 0 {
        return;
    }
    let r = r.min(len - 1);
    let mut sum = 0u32;
    for i in 0..=r {
        sum += get(i) as u32;
    }
    for i in 0..len {
        let start = i.saturating_sub(r);
        let end = (i + r).min(len - 1);
        let count = (end - start + 1) as u32;
        set(i, (sum / count) as u8);
        if i + 1 < len {
            let start = i.saturating_sub(r);
            let next_start = (i + 1).saturating_sub(r);
            let end = (i + r).min(len - 1);
            let next_end = (i + 1 + r).min(len - 1);
            if next_start > start {
                sum -= get(start) as u32;
            }
            if next_end > end {
                sum += get(next_end) as u32;
            }
        }
    }
}

/// Blurs a tightly packed single-channel plane of `width` x `height` bytes in
/// place, using `radius` (clamped to the plane size). Does nothing when
/// `radius == 0` or the plane is too small.
pub fn blur_plane(data: &mut [u8], width: usize, height: usize, radius: usize) {
    let r = radius.min(width.saturating_sub(1)).min(height.saturating_sub(1));
    if r == 0 || width == 0 || height == 0 || data.len() < width * height {
        return;
    }
    let mut tmp = vec![0u8; width * height];
    for y in 0..height {
        let base = y * width;
        pass(width, r, |x| data[base + x], |x, v| tmp[base + x] = v);
    }
    for x in 0..width {
        pass(height, r, |y| tmp[y * width + x], |y, v| data[y * width + x] = v);
    }
}

/// Blurs interleaved channels (e.g. B,G,R in RGB24) in place. `bpp` is 3 or 4.
pub fn blur_interleaved(data: &mut [u8], width: usize, height: usize, bpp: usize, radius: usize) {
    let r = radius.min(width.saturating_sub(1)).min(height.saturating_sub(1));
    if r == 0 || bpp == 0 || width == 0 || height == 0 || data.len() < width * height * bpp {
        return;
    }
    let row_len = width * bpp;
    let mut tmp = vec![0u8; row_len * height];
    for y in 0..height {
        let base = y * row_len;
        for c in 0..bpp {
            pass(
                width,
                r,
                |x| data[base + x * bpp + c],
                |x, v| tmp[base + x * bpp + c] = v,
            );
        }
    }
    for x in 0..width {
        for c in 0..bpp {
            pass(
                height,
                r,
                |y| tmp[y * row_len + x * bpp + c],
                |y, v| data[y * row_len + x * bpp + c] = v,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radius_scales_with_percent() {
        assert_eq!(radius_for(0, 1280, 720), 0);
        assert_eq!(radius_for(100, 1280, 720), 51);
        assert!(radius_for(50, 1280, 720) > radius_for(25, 1280, 720));
        assert!(radius_for(10, 1280, 720) >= 1);
    }

    #[test]
    fn flat_stays_flat_and_spot_gets_smoothed() {
        let mut flat = vec![77u8; 32 * 16];
        blur_plane(&mut flat, 32, 16, 4);
        assert!(flat.iter().all(|&v| v == 77));

        let mut spot = vec![0u8; 32 * 16];
        spot[8 * 32 + 16] = 255;
        blur_plane(&mut spot, 32, 16, 3);
        assert!(spot[8 * 32 + 16] > 0 && spot[8 * 32 + 16] < 255);
        assert_eq!(spot[0], 0);
    }

    #[test]
    fn interleaved_flat_stays_flat() {
        let mut rgb = vec![10u8, 20, 30, 255].repeat(16 * 8);
        blur_interleaved(&mut rgb, 16, 8, 4, 2);
        assert!(rgb.chunks_exact(4).all(|c| c == [10, 20, 30, 255]));
    }
}
