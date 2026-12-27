use rayon::prelude::*;

/// Converts BGRA32 (with arbitrary row stride `src_pitch`) into tightly packed NV12.
pub fn bgra_to_nv12(
    src: &[u8],
    src_pitch: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    dst_nv12: &mut Vec<u8>,
) {
    let y_size = dst_w * dst_h;
    let uv_size = dst_w * (dst_h / 2);
    let total = y_size + uv_size;
    if dst_nv12.len() != total {
        dst_nv12.resize(total, 0);
    }

    let (y_plane, uv_plane) = dst_nv12.split_at_mut(y_size);

    if src_w == dst_w && src_h == dst_h {
        let pairs_y = dst_h / 2;
        y_plane
            .par_chunks_exact_mut(dst_w * 2)
            .zip(uv_plane.par_chunks_exact_mut(dst_w))
            .enumerate()
            .for_each(|(py, (y_pair, uv_row))| {
                let sy0 = py * 2;
                let s0 = &src[sy0 * src_pitch..sy0 * src_pitch + src_w * 4];
                let s1 = &src[(sy0 + 1) * src_pitch..(sy0 + 1) * src_pitch + src_w * 4];
                let (y0, y1) = y_pair.split_at_mut(dst_w);

                let mut x = 0;
                while x + 1 < dst_w {
                    let i0 = x * 4;
                    let i1 = i0 + 4;

                    let (b00, g00, r00) = (s0[i0] as i32, s0[i0 + 1] as i32, s0[i0 + 2] as i32);
                    let (b01, g01, r01) = (s0[i1] as i32, s0[i1 + 1] as i32, s0[i1 + 2] as i32);
                    let (b10, g10, r10) = (s1[i0] as i32, s1[i0 + 1] as i32, s1[i0 + 2] as i32);
                    let (b11, g11, r11) = (s1[i1] as i32, s1[i1 + 1] as i32, s1[i1 + 2] as i32);

                    y0[x] = rgb_to_y(r00, g00, b00);
                    y0[x + 1] = rgb_to_y(r01, g01, b01);
                    y1[x] = rgb_to_y(r10, g10, b10);
                    y1[x + 1] = rgb_to_y(r11, g11, b11);

                    let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                    let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                    let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

                    uv_row[x] = rgb_to_u(r_avg, g_avg, b_avg);
                    uv_row[x + 1] = rgb_to_v(r_avg, g_avg, b_avg);

                    x += 2;
                }
            });
        let _ = pairs_y;
        return;
    }

    let exact_2x = src_w == dst_w * 2 && src_h == dst_h * 2;
    if !exact_2x {
        return shrink_to_nv12(src, src_pitch, src_w, src_h, dst_w, dst_h, y_plane, uv_plane);
    }

    y_plane
        .par_chunks_exact_mut(dst_w * 2)
        .zip(uv_plane.par_chunks_exact_mut(dst_w))
        .enumerate()
        .for_each(|(py, (y_pair, uv_row))| {
            let dy0 = py * 2;
            let dy1 = dy0 + 1;
            let (y0, y1) = y_pair.split_at_mut(dst_w);

            let r0 = &src[(dy0 * 2) * src_pitch..];
            let r1 = &src[(dy0 * 2 + 1) * src_pitch..];
            let r2 = &src[(dy1 * 2) * src_pitch..];
            let r3 = &src[(dy1 * 2 + 1) * src_pitch..];

            let mut x = 0;
            while x + 1 < dst_w {
                let (ra0, ga0, ba0) = sample_2x2(r0, r1, x * 2);
                let (ra1, ga1, ba1) = sample_2x2(r0, r1, (x + 1) * 2);
                let (rb0, gb0, bb0) = sample_2x2(r2, r3, x * 2);
                let (rb1, gb1, bb1) = sample_2x2(r2, r3, (x + 1) * 2);

                y0[x] = rgb_to_y(ra0, ga0, ba0);
                y0[x + 1] = rgb_to_y(ra1, ga1, ba1);
                y1[x] = rgb_to_y(rb0, gb0, bb0);
                y1[x + 1] = rgb_to_y(rb1, gb1, bb1);

                let r_avg = (ra0 + ra1 + rb0 + rb1 + 2) >> 2;
                let g_avg = (ga0 + ga1 + gb0 + gb1 + 2) >> 2;
                let b_avg = (ba0 + ba1 + bb0 + bb1 + 2) >> 2;
                uv_row[x] = rgb_to_u(r_avg, g_avg, b_avg);
                uv_row[x + 1] = rgb_to_v(r_avg, g_avg, b_avg);
                x += 2;
            }
        });
}

/// For every output pixel: first source pixel and the share (of 256) of each source pixel it covers.
fn coverage(src: usize, dst: usize) -> Vec<(usize, Vec<u32>)> {
    let ratio = src as f64 / dst as f64;
    (0..dst)
        .map(|i| {
            let (from, to) = (i as f64 * ratio, ((i + 1) as f64 * ratio).min(src as f64));
            let first = (from as usize).min(src - 1);
            let last = ((to - 1e-9).ceil() as usize).clamp(first + 1, src);
            let mut w: Vec<u32> = (first..last)
                .map(|p| (((p + 1) as f64).min(to) - (p as f64).max(from)).max(0.0) / ratio * 256.0)
                .map(|w| w.round() as u32)
                .collect();
            let off = 256i64 - w.iter().map(|v| *v as i64).sum::<i64>();
            let big = (0..w.len()).max_by_key(|k| w[*k]).unwrap_or(0);
            w[big] = (w[big] as i64 + off).max(0) as u32;
            (first, w)
        })
        .collect()
}

/// Any other size: every source pixel counts by how much of it is covered. Skipping pixels, as a
/// plain 2x2 sampler does at 4K -> 2K, makes the strokes of small text uneven.
#[allow(clippy::too_many_arguments)]
fn shrink_to_nv12(src: &[u8], src_pitch: usize, src_w: usize, src_h: usize, dst_w: usize, dst_h: usize, y_plane: &mut [u8], uv_plane: &mut [u8]) {
    let cols = coverage(src_w, dst_w);
    let rows = coverage(src_h, dst_h);
    y_plane.par_chunks_exact_mut(dst_w * 2).zip(uv_plane.par_chunks_exact_mut(dst_w)).enumerate().for_each_init(
        || (vec![0u32; src_w * 4], vec![[0i32; 3]; dst_w * 2]),
        |(acc, rgb), (py, (y_pair, uv_row))| {
            for half in 0..2 {
                acc.fill(0);
                let (first, weights) = &rows[py * 2 + half];
                for (k, w) in weights.iter().enumerate() {
                    let line = &src[(first + k) * src_pitch..][..src_w * 4];
                    for (a, s) in acc.iter_mut().zip(line) {
                        *a += *s as u32 * w;
                    }
                }
                let out = &mut rgb[half * dst_w..(half + 1) * dst_w];
                let y_row = &mut y_pair[half * dst_w..(half + 1) * dst_w];
                for ((o, y), (first, weights)) in out.iter_mut().zip(y_row).zip(&cols) {
                    let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                    for (p, w) in acc[first * 4..].chunks_exact(4).zip(weights) {
                        b += p[0] * w;
                        g += p[1] * w;
                        r += p[2] * w;
                    }
                    *o = [((r + 32768) >> 16) as i32, ((g + 32768) >> 16) as i32, ((b + 32768) >> 16) as i32];
                    *y = rgb_to_y(o[0], o[1], o[2]);
                }
            }
            let (top, bottom) = rgb.split_at(dst_w);
            for (uv, (t, b)) in uv_row.chunks_exact_mut(2).zip(top.chunks_exact(2).zip(bottom.chunks_exact(2))) {
                let avg = |c: usize| (t[0][c] + t[1][c] + b[0][c] + b[1][c] + 2) >> 2;
                let (r, g, b) = (avg(0), avg(1), avg(2));
                uv[0] = rgb_to_u(r, g, b);
                uv[1] = rgb_to_v(r, g, b);
            }
        },
    );
}

/// Zero-copy NV12 -> `egui::ColorImage` directly with optional fast anti-ringing
/// Contrast-Adaptive Sharpening (CAS) on the Y luminance plane.
pub fn nv12_to_color_image(
    nv12: &[u8],
    stride: usize,
    uv_offset_rows: usize,
    width: usize,
    height: usize,
    sharpen: bool,
) -> eframe::egui::ColorImage {
    use eframe::egui::Color32;

    let total_pixels = width * height;
    let uv_base = stride * uv_offset_rows;
    if uv_base + (height / 2) * stride > nv12.len()
        || width < 4
        || height < 4
        || (width & 1) != 0
        || (height & 1) != 0
    {
        return eframe::egui::ColorImage {
            size: [width, height],
            pixels: vec![Color32::BLACK; total_pixels],
        };
    }

    let mut pixels: Vec<Color32> = Vec::with_capacity(total_pixels);
    #[allow(clippy::uninit_vec)]
    unsafe {
        pixels.set_len(total_pixels);
    }

    let max_y = height - 1;
    let max_x = width - 1;

    pixels
        .par_chunks_exact_mut(width * 2)
        .enumerate()
        .for_each(|(py, out_pair)| {
            let y0_idx = py * 2;
            let y1_idx = y0_idx + 1;
            let y0_up = &nv12[y0_idx.saturating_sub(1) * stride..y0_idx.saturating_sub(1) * stride + width];
            let y0_row = &nv12[y0_idx * stride..y0_idx * stride + width];
            let y1_row = &nv12[y1_idx * stride..y1_idx * stride + width];
            let y1_dn = &nv12[(y1_idx + 1).min(max_y) * stride..(y1_idx + 1).min(max_y) * stride + width];
            let uv_row = &nv12[uv_base + py * stride..uv_base + py * stride + width];
            let (out0, out1) = out_pair.split_at_mut(width);

            let mut x = 0;
            while x + 1 < width {
                let u = uv_row[x] as i32 - 128;
                let v = uv_row[x + 1] as i32 - 128;
                let rv = 409 * v;
                let guv = -100 * u - 208 * v;
                let bu = 516 * u;

                let (yy00, yy01, yy10, yy11) = if sharpen {
                    let xl = x.saturating_sub(1);
                    let xr = (x + 2).min(max_x);
                    (
                        cas_luma(y0_row[x], y0_up[x], y1_row[x], y0_row[xl], y0_row[x + 1]),
                        cas_luma(y0_row[x + 1], y0_up[x + 1], y1_row[x + 1], y0_row[x], y0_row[xr]),
                        cas_luma(y1_row[x], y0_row[x], y1_dn[x], y1_row[xl], y1_row[x + 1]),
                        cas_luma(y1_row[x + 1], y0_row[x + 1], y1_dn[x + 1], y1_row[x], y1_row[xr]),
                    )
                } else {
                    (
                        y0_row[x] as i32,
                        y0_row[x + 1] as i32,
                        y1_row[x] as i32,
                        y1_row[x + 1] as i32,
                    )
                };

                let c00 = 298 * (yy00 - 16).max(0) + 128;
                out0[x] = Color32::from_rgb(
                    ((c00 + rv) >> 8).clamp(0, 255) as u8,
                    ((c00 + guv) >> 8).clamp(0, 255) as u8,
                    ((c00 + bu) >> 8).clamp(0, 255) as u8,
                );

                let c01 = 298 * (yy01 - 16).max(0) + 128;
                out0[x + 1] = Color32::from_rgb(
                    ((c01 + rv) >> 8).clamp(0, 255) as u8,
                    ((c01 + guv) >> 8).clamp(0, 255) as u8,
                    ((c01 + bu) >> 8).clamp(0, 255) as u8,
                );

                let c10 = 298 * (yy10 - 16).max(0) + 128;
                out1[x] = Color32::from_rgb(
                    ((c10 + rv) >> 8).clamp(0, 255) as u8,
                    ((c10 + guv) >> 8).clamp(0, 255) as u8,
                    ((c10 + bu) >> 8).clamp(0, 255) as u8,
                );

                let c11 = 298 * (yy11 - 16).max(0) + 128;
                out1[x + 1] = Color32::from_rgb(
                    ((c11 + rv) >> 8).clamp(0, 255) as u8,
                    ((c11 + guv) >> 8).clamp(0, 255) as u8,
                    ((c11 + bu) >> 8).clamp(0, 255) as u8,
                );

                x += 2;
            }
        });

    eframe::egui::ColorImage {
        size: [width, height],
        pixels,
    }
}

#[inline(always)]
fn cas_luma(c: u8, up: u8, dn: u8, lt: u8, rt: u8) -> i32 {
    let ci = c as i32;
    let ui = up as i32;
    let di = dn as i32;
    let li = lt as i32;
    let ri = rt as i32;
    let lo = ui.min(di).min(li).min(ri).min(ci);
    let hi = ui.max(di).max(li).max(ri).max(ci);
    let diff = (ci << 2) - ui - di - li - ri;
    let sharp = ci + ((diff * 6) >> 4);
    let min = (lo - 6).max(16).min(235);
    let max = (hi + 6).min(235).max(min);
    sharp.clamp(min, max)
}

#[inline(always)]
fn sample_2x2(row0: &[u8], row1: &[u8], sx: usize) -> (i32, i32, i32) {
    let i0 = sx * 4;
    let i1 = i0 + 4;
    let b = (row0[i0] as i32 + row0[i1] as i32 + row1[i0] as i32 + row1[i1] as i32 + 2) >> 2;
    let g = (row0[i0 + 1] as i32 + row0[i1 + 1] as i32 + row1[i0 + 1] as i32 + row1[i1 + 1] as i32 + 2) >> 2;
    let r = (row0[i0 + 2] as i32 + row0[i1 + 2] as i32 + row1[i0 + 2] as i32 + row1[i1 + 2] as i32 + 2) >> 2;
    (r, g, b)
}

#[inline(always)]
fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(16, 235) as u8
}

#[inline(always)]
fn rgb_to_u(r: i32, g: i32, b: i32) -> u8 {
    (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8
}

#[inline(always)]
fn rgb_to_v(r: i32, g: i32, b: i32) -> u8 {
    (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(16, 240) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_weighs_every_pixel_and_never_overflows() {
        for (sw, sh, dw, dh) in [(3840usize, 2160usize, 2560usize, 1440usize), (3840, 2160, 1280, 720), (2560, 1600, 1920, 1200), (1366, 768, 1280, 718), (3440, 1440, 1920, 802)] {
            let white = vec![255u8; sw * sh * 4];
            let mut nv = Vec::new();
            bgra_to_nv12(&white, sw * 4, sw, sh, dw, dh, &mut nv);
            assert!(nv[..dw * dh].iter().all(|y| *y == 235), "{}x{}", dw, dh);
            // One-pixel lines: the same darkness everywhere on average, none may vanish.
            let mut lines = white.clone();
            for px in lines.chunks_exact_mut(4).enumerate().filter(|(i, _)| i % sw % 7 == 0).map(|(_, p)| p) {
                px.fill(0);
            }
            bgra_to_nv12(&lines, sw * 4, sw, sh, dw, dh, &mut nv);
            let row = &nv[..dw];
            let dark = row.iter().map(|y| 235 - *y as u32).sum::<u32>() as f32 / dw as f32;
            assert!((dark - 219.0 / 7.0).abs() < 1.5, "{}x{}: {}", dw, dh, dark);
        }
    }
}
