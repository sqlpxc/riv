//! Optional scale + translation prediction for raster zooms. The fit uses
//! sampled derivatives on the encoder only. Decoder-side interpolation, sign
//! prediction and context selection are all integer and use the prior RGB.
use crate::{
    ans,
    wire::{bad, var, Cursor},
    Result, Size, STRIP,
};

const BUCKETS: usize = 10;
const ONE: i32 = 65536;

#[derive(Clone, Copy, Debug)]
pub struct Warp {
    step: i16,
    tx: i32,
    ty: i32,
}

// Eliminate a small normal system with a positive diagonal regularizer.
fn solve(mut h: [[f64; 4]; 3]) -> [f64; 3] {
    for i in 0..3 {
        h[i][i] += 0.01;
        let pivot = h[i][i];
        for v in &mut h[i] {
            *v /= pivot;
        }
        let row = h[i];
        for (j, r) in h.iter_mut().enumerate() {
            if j != i {
                let f = r[i];
                for (v, u) in r.iter_mut().zip(row) {
                    *v -= f * u;
                }
            }
        }
    }
    [h[0][3], h[1][3], h[2][3]]
}

fn luma(rgb: &[u8], w: usize, x: usize, y: usize) -> f64 {
    let p = (x + w * y) * 3;
    (rgb[p] as f64 + 2. * rgb[p + 1] as f64 + rgb[p + 2] as f64) * 0.25
}

pub fn fit(s: Size, current: &[u8], prev: &[u8]) -> Option<Warp> {
    let Size { w, h } = s;
    if w < 64 || h < 64 {
        return None;
    }
    // This is only a proposal: encode() checks the residual cost separately
    // on each strip. Bound the serial solver to ~40 samples per axis.
    let stride = w.max(h).div_ceil(40).max(4);
    let mut total = 0;
    let mut changed = 0;
    let mut error = 0.;
    for y in (8..h - 8).step_by(stride) {
        for x in (8..w - 8).step_by(stride) {
            let diff = (luma(current, w, x, y) - luma(prev, w, x, y)).abs();
            total += 1;
            changed += usize::from(diff > 0.);
            error += diff;
        }
    }
    if changed * 5 < total || error > total as f64 * 28. {
        return None;
    }
    let mut m = [0.; 3];
    for step in [6usize, 4, 3, 2, 1, 1, 1, 1] {
        let mut normal = [[0.; 4]; 3];
        for y in (8..h - 8).step_by(stride) {
            for x in (8..w - 8).step_by(stride) {
                let nx = (x as f64 - 0.5 * w as f64) / w as f64;
                let ny = (y as f64 - 0.5 * h as f64) / w as f64;
                let u = x as f64 + m[0] + nx * m[2];
                let v = y as f64 + m[1] + ny * m[2];
                let r = (step + 1) as f64;
                if u < r || v < r || u >= w as f64 - r || v >= h as f64 - r {
                    continue;
                }
                let (i, j) = (u as usize, v as usize);
                let (a, b) = (u - i as f64, v - j as f64);
                let top = (1. - a) * luma(prev, w, i, j) + a * luma(prev, w, i + 1, j);
                let bottom = (1. - a) * luma(prev, w, i, j + 1) + a * luma(prev, w, i + 1, j + 1);
                let residual = luma(current, w, x, y) - ((1. - b) * top + b * bottom);
                let (i, j) = (u.round() as usize, v.round() as usize);
                let gx =
                    (luma(prev, w, i + step, j) - luma(prev, w, i - step, j)) / (2 * step) as f64;
                let gy =
                    (luma(prev, w, i, j + step) - luma(prev, w, i, j - step)) / (2 * step) as f64;
                let row = [gx, gy, gx * nx + gy * ny, residual];
                let z = residual / (5 * step) as f64;
                let weight = 1. / (1. + z * z);
                for (k, acc) in normal.iter_mut().enumerate() {
                    let f = weight * row[k];
                    for (dst, v) in acc.iter_mut().zip(row) {
                        *dst += f * v;
                    }
                }
            }
        }
        for (p, d) in m.iter_mut().zip(solve(normal)) {
            if !d.is_finite() || d.abs() > 48. {
                return None;
            }
            *p += d;
        }
    }
    let scale = m[2] / w as f64;
    if !(0.0005..=0.125).contains(&scale.abs()) {
        return None;
    }
    let model = Warp {
        step: (scale * ONE as f64).round() as i16,
        tx: ((m[0] - 0.5 * m[2]) * ONE as f64).round() as i32,
        ty: ((m[1] - 0.5 * h as f64 * scale) * ONE as f64).round() as i32,
    };
    model.valid().then_some(model)
}

impl Warp {
    fn valid(self) -> bool {
        self.step.unsigned_abs() <= 8192
            && self.tx.unsigned_abs() <= 1024 * ONE as u32
            && self.ty.unsigned_abs() <= 1024 * ONE as u32
    }
    fn axis(self, p: usize, offset: i32, n: usize) -> (usize, usize, u32) {
        let q = ((p as i32 * (ONE + self.step as i32) + offset + 128) >> 8)
            .clamp(0, ((n - 1) * 256) as i32) as usize;
        (q / 256, (q / 256 + 1).min(n - 1), (q % 256) as u32)
    }

    fn support(self, s: Size, i: usize) -> u32 {
        let (start, _, _) = self.axis(i * STRIP, self.ty, s.h);
        let (_, end, _) = self.axis(((i + 1) * STRIP).min(s.h) - 1, self.ty, s.h);
        ((1 << (end / STRIP + 1)) - 1) ^ ((1 << (start / STRIP)) - 1)
    }
}

// Fractional phase gives a sign prior: if the real-valued prediction is
// just below its rounded integer, negate the residual before coding. Group
// samples by the range of the four taps and distance to a rounding boundary.
#[inline]
fn predict(src: &[u8], p: [usize; 4], a: u32, b: u32) -> (u8, bool, usize) {
    let [v0, v1, v2, v3] = p.map(|i| src[i] as u32);
    let top = v0 * (256 - a) + v1 * a;
    let bottom = v2 * (256 - a) + v3 * a;
    let z = top * (256 - b) + bottom * b;
    let phase = z & 65535;
    let range = v0.max(v1).max(v2).max(v3) - v0.min(v1).min(v2).min(v3);
    let class = match range {
        0 => 0,
        1 => 1,
        2..=3 => 3,
        4..=7 => 5,
        8..=15 => 7,
        _ => 9,
    };
    let near = usize::from(class != 0 && class != 9 && (16384..49152).contains(&phase));
    (((z + 32768) >> 16) as u8, phase >= 32768, class + near)
}

fn scan(
    s: Size,
    i: usize,
    model: Warp,
    prev: &[u8],
    mut f: impl FnMut(usize, u8, bool, usize) -> Result<()>,
) -> Result<()> {
    let columns: Vec<_> = (0..s.w).map(|x| model.axis(x, model.tx, s.w)).collect();
    let mut k = 0;
    for y in i * STRIP..((i + 1) * STRIP).min(s.h) {
        let (t, u, b) = model.axis(y, model.ty, s.h);
        for &(x, r, a) in &columns {
            let tap = [t * s.w + x, t * s.w + r, u * s.w + x, u * s.w + r];
            for c in 0..3 {
                let (value, neg, bucket) = predict(prev, tap.map(|p| 3 * p + c), a, b);
                f(k, value, neg, bucket)?;
                k += 1;
            }
        }
    }
    Ok(())
}

pub fn encode(s: Size, i: usize, model: Warp, prev: &[u8], rgb: &[u8]) -> Result<Option<Vec<u8>>> {
    // Reject a poor fit independently per strip. In particular, unrelated
    // overlays or a scene cut should never force the entire picture to warp.
    let (mut cost, mut stationary, mut count) = (0usize, 0usize, 0usize);
    for y in (i * STRIP..((i + 1) * STRIP).min(s.h)).step_by(7) {
        let (t, u, b) = model.axis(y, model.ty, s.h);
        for x in (0..s.w).step_by(13) {
            let (l, r, a) = model.axis(x, model.tx, s.w);
            let taps = [t * s.w + l, t * s.w + r, u * s.w + l, u * s.w + r];
            for c in 0..3 {
                let value = predict(prev, taps.map(|p| p * 3 + c), a, b).0;
                let truth = rgb[((y - i * STRIP) * s.w + x) * 3 + c];
                cost += value.abs_diff(truth).min(16) as usize;
                count += 1;
                stationary += prev[(y * s.w + x) * 3 + c].abs_diff(truth).min(16) as usize;
            }
        }
    }
    if cost * 5 >= stationary * 4 || cost * 2 > count * 3 {
        return Ok(None);
    }
    let mut bins: [Vec<u8>; BUCKETS] = std::array::from_fn(|_| Vec::new());
    scan(s, i, model, prev, |k, value, neg, bucket| {
        let d = rgb[k].wrapping_sub(value);
        bins[bucket].push(if neg { d.wrapping_neg() } else { d });
        Ok(())
    })?;
    let mut out = model.step.to_be_bytes().to_vec();
    out.extend(model.tx.to_be_bytes());
    out.extend(model.ty.to_be_bytes());
    for bin in bins {
        var(&mut out, bin.len());
        if !bin.is_empty() {
            ans::encode(&bin, &mut out);
        }
    }
    Ok((out.len() < rgb.len()).then_some(out))
}

pub fn decode(
    s: Size,
    i: usize,
    data: &[u8],
    prev: &[u8],
    valid: u32,
    dst: &mut [u8],
) -> Result<bool> {
    let mut src = Cursor::new(data);
    let m = Warp {
        step: src.i16()?,
        tx: src.u32()? as i32,
        ty: src.u32()? as i32,
    };
    if !m.valid() {
        return Err(bad("warp parameter outside range"));
    }
    let mut bins: [Vec<u8>; BUCKETS] = std::array::from_fn(|_| Vec::new());
    let mut left = dst.len();
    for bin in &mut bins {
        let n = src.var()?;
        if n > left {
            return Err(bad("warp bucket too long"));
        }
        left -= n;
        if n != 0 {
            bin.resize(n, 0);
            ans::decode(&mut src, bin)?;
        }
    }
    src.finish()?;
    if left != 0 {
        return Err(bad("incomplete warp"));
    }
    if m.support(s, i) & !valid != 0 {
        return Ok(false);
    }
    let mut cursors = [0; BUCKETS];
    scan(s, i, m, prev, |k, value, neg, b| {
        let d = *bins[b]
            .get(cursors[b])
            .ok_or_else(|| bad("warp bucket mismatch"))?;
        cursors[b] += 1;
        dst[k] = value.wrapping_add(if neg { d.wrapping_neg() } else { d });
        Ok(())
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_clamping_and_rounding_are_explicit() {
        let m = Warp {
            step: 0,
            tx: -128,
            ty: 0,
        };
        assert_eq!(m.axis(0, m.tx, 256), (0, 1, 0));
        assert_eq!(m.axis(1, -ONE / 4, 256), (0, 1, 192));
        assert_eq!(m.axis(255, ONE / 2, 256), (255, 255, 0));
        let p = [0, 1, 2, 3];
        assert_eq!(predict(&[0, 1, 0, 1], p, 128, 0), (1, true, 2));
        assert_eq!(predict(&[255; 4], p, 255, 255), (255, false, 0));
    }

    #[test]
    fn warped_strip_cannot_read_missing_tap_or_malformed_buckets() {
        let s = Size::new(256, 260).unwrap();
        let prev: Vec<_> = (0..s.bytes())
            .map(|k| ((k * 31) ^ (k >> 5)) as u8)
            .collect();
        let m = Warp {
            step: -245,
            tx: ONE / 2,
            ty: ONE,
        };
        let mut target = vec![0; s.range(0).len()];
        scan(s, 0, m, &prev, |k, p, _, _| {
            target[k] = p.wrapping_add(u8::from(k % 113 == 0));
            Ok(())
        })
        .unwrap();
        let data = encode(s, 0, m, &prev, &target).unwrap().unwrap();
        let mut out = vec![0; target.len()];
        assert!(!decode(s, 0, &data, &prev, 1, &mut out).unwrap());
        assert!(decode(s, 0, &data, &prev, 3, &mut out).unwrap());
        assert!(out == target);
        for k in [1, 9, 11, data.len() - 1] {
            assert!(decode(s, 0, &data[..k], &prev, 0, &mut out).is_err());
        }
        let mut malformed = data;
        malformed[0] = 0x7f;
        assert!(decode(s, 0, &malformed, &prev, 3, &mut out).is_err());
    }
}
