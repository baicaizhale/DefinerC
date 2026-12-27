//! Downscaling a raw video frame in place by block averaging.
//!
//! A "2x" setting turns every 2x2 block of source pixels into one colour, a
//! "4x" setting every 4x4 block, and so on. The frame keeps its original
//! dimensions, so the camera pipeline never has to re negotiate a media type,
//! and no downstream application notices anything except that the picture has
//! lost all fine detail. That is the point: unlike a blur, which leaves edges
//! soft but still readable, block averaging destroys small text and faces
//! outright while costing O(width * height).

/// Replaces each `factor` x `factor` block of a single-channel plane with its
/// average. `factor <= 1` or a plane that is too small leaves the data alone.
pub fn pixelate_plane(data: &mut [u8], width: usize, height: usize, factor: usize) {
    if factor <= 1 || width == 0 || height == 0 || data.len() < width * height {
        return;
    }
    let block = factor.min(width).min(height);
    for by in (0..height).step_by(block) {
        let rows = block.min(height - by);
        for bx in (0..width).step_by(block) {
            let cols = block.min(width - bx);
            let mut sum = 0u32;
            for y in by..by + rows {
                let base = y * width + bx;
                for x in 0..cols {
                    sum += data[base + x] as u32;
                }
            }
            let avg = (sum / (rows * cols) as u32) as u8;
            for y in by..by + rows {
                let base = y * width + bx;
                for x in 0..cols {
                    data[base + x] = avg;
                }
            }
        }
    }
}

/// The same for interleaved channels (`bpp` is 3 or 4). Every channel of a
/// block gets the average of that channel over the block, so chroma and alpha
/// are kept consistent.
pub fn pixelate_interleaved(
    data: &mut [u8],
    width: usize,
    height: usize,
    bpp: usize,
    factor: usize,
) {
    if factor <= 1 || bpp == 0 || width == 0 || height == 0 || data.len() < width * height * bpp {
        return;
    }
    let block = factor.min(width).min(height);
    for by in (0..height).step_by(block) {
        let rows = block.min(height - by);
        for bx in (0..width).step_by(block) {
            let cols = block.min(width - bx);
            let mut sums = vec![0u32; bpp];
            for y in by..by + rows {
                let base = (y * width + bx) * bpp;
                for x in 0..cols {
                    let at = base + x * bpp;
                    for (c, sum) in sums.iter_mut().enumerate() {
                        *sum += data[at + c] as u32;
                    }
                }
            }
            let avgs: Vec<u8> = sums
                .iter()
                .map(|sum| (sum / (rows * cols) as u32) as u8)
                .collect();
            for y in by..by + rows {
                let base = (y * width + bx) * bpp;
                for x in 0..cols {
                    let at = base + x * bpp;
                    for (c, avg) in avgs.iter().enumerate() {
                        data[at + c] = *avg;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_stays_flat() {
        let mut plane = vec![93u8; 16 * 8];
        pixelate_plane(&mut plane, 16, 8, 4);
        assert!(plane.iter().all(|&v| v == 93));
    }

    #[test]
    fn blocks_become_uniform_and_result_is_average() {
        let mut plane = vec![0u8; 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                plane[y * 4 + x] = if x < 2 && y < 2 { 200 } else { 0 };
            }
        }
        pixelate_plane(&mut plane, 4, 4, 2);
        for y in 0..4 {
            for x in 0..4 {
                let expected = if x < 2 && y < 2 { 200 } else { 0 };
                assert_eq!(plane[y * 4 + x], expected);
            }
        }

        let mut edge = vec![0u8; 5 * 2];
        edge[0] = 30;
        edge[1] = 60;
        edge[4] = 90; // last column is a partial 1x2 block
        edge[5 + 4] = 90;
        pixelate_plane(&mut edge, 5, 2, 2);
        assert_eq!(&edge[..2], &[22, 22]);
        assert_eq!(edge[4], 90);
        assert_eq!(edge[5 + 4], 90);
    }

    #[test]
    fn interleaved_keeps_alpha() {
        let mut rgb = vec![0u8; 4 * 2 * 4];
        for pixel in rgb.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[10, 20, 30, 255]);
        }
        rgb[0] = 210; // first red channel only
        pixelate_interleaved(&mut rgb, 4, 2, 4, 2);
        for pixel in rgb.chunks_exact(4) {
            assert_eq!(pixel[3], 255);
        }
        assert_eq!(rgb[0], 60); // (210 + 10 + 10 + 10) / 4
    }

    #[test]
    fn factor_one_does_nothing() {
        let mut plane: Vec<u8> = (0..16).collect();
        let before = plane.clone();
        pixelate_plane(&mut plane, 4, 4, 1);
        assert_eq!(plane, before);
    }
}
