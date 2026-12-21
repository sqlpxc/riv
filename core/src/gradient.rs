//! Lossless spatial fallback for strips with few exact matches.
//! First a rectangular mixed derivative, then a reversible channel shear.
//! All arithmetic is in Z/256Z; no RGB matrix conversion or clipping.
use crate::{ans, wire::Cursor, Result};

fn differences(input: &[u8], stride: usize, planes: &mut [u8]) {
    let n = input.len() / 3;
    let (green, rest) = planes.split_at_mut(n);
    let (red, blue) = rest.split_at_mut(n);
    for (y, row) in input.chunks_exact(stride).enumerate() {
        let mut last = [0; 3];
        let start = y * (stride / 3);
        let prev = &input[y.saturating_sub(1) * stride..];
        for (x, &p) in row.as_chunks::<3>().0.iter().enumerate() {
            let mut v = p;
            if y != 0 {
                for c in 0..3 {
                    v[c] = v[c].wrapping_sub(prev[3 * x + c]);
                }
            }
            let g = v[1].wrapping_sub(last[1]);
            green[start + x] = g;
            red[start + x] = v[0].wrapping_sub(last[0]).wrapping_sub(g);
            blue[start + x] = v[2].wrapping_sub(last[2]).wrapping_sub(g);
            last = v;
        }
    }
}

fn integrate(planes: &[u8], stride: usize, dst: &mut [u8]) {
    let n = dst.len() / 3;
    let (green, rest) = planes.split_at(n);
    let (red, blue) = rest.split_at(n);
    // Integrate horizontally, then add the preceding row as a contiguous
    // byte vector rather than looking up its three components per pixel.
    let mut above: &[u8] = &[];
    for (y, row) in dst.chunks_exact_mut(stride).enumerate() {
        let mut last = [0u8; 3];
        let start = y * (stride / 3);
        for (x, pixel) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let i = start + x;
            let g = green[i];
            last[0] = last[0].wrapping_add(red[i]).wrapping_add(g);
            last[1] = last[1].wrapping_add(g);
            last[2] = last[2].wrapping_add(blue[i]).wrapping_add(g);
            *pixel = last;
        }
        for (v, &p) in row.iter_mut().zip(above) {
            *v = v.wrapping_add(p);
        }
        above = row;
    }
}

// Predict the signed temporal difference from the left and upper differences.
// The forward and inverse paths share the same sign extension and rounding.
fn temporal(input: &[u8], prev: &[u8], stride: usize, out: &mut [u8], inverse: bool) {
    let n = input.len() / 3;
    let mut upper = vec![0i16; stride];
    for y in 0..input.len() / stride {
        let mut left = [0i16; 3];
        for x in (0..stride).step_by(3) {
            let p = y * stride + x;
            for c in 0..3 {
                let k = p / 3 + c * n;
                let pred = ((left[c] + upper[x + c]) >> 1) as u8;
                let value = if inverse {
                    let diff = pred.wrapping_add(input[k]);
                    out[p + c] = prev[p + c].wrapping_add(diff);
                    diff
                } else {
                    let diff = input[p + c].wrapping_sub(prev[p + c]);
                    out[k] = diff.wrapping_sub(pred);
                    diff
                };
                left[c] = value as i8 as i16;
                upper[x + c] = left[c];
            }
        }
    }
}

pub fn encode(input: &[u8], stride: usize, prev: Option<&[u8]>, planes: &mut Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 3);
    planes.resize(input.len(), 0);
    if let Some(prev) = prev {
        temporal(input, prev, stride, planes, false);
    } else {
        differences(input, stride, planes);
    }
    for plane in planes.chunks_exact(input.len() / 3) {
        ans::encode(plane, &mut out);
    }
    out
}

pub fn decode_planes(data: &[u8], planes: &mut [u8]) -> Result<()> {
    let mut src = Cursor::new(data);
    for plane in planes.chunks_exact_mut(planes.len() / 3) {
        ans::decode(&mut src, plane)?;
    }
    src.finish()
}

pub fn decode(
    data: &[u8],
    stride: usize,
    dst: &mut [u8],
    prev: Option<&[u8]>,
    planes: &mut [u8],
) -> Result<()> {
    decode_planes(data, planes)?;
    if let Some(prev) = prev {
        temporal(planes, prev, stride, dst, true);
    } else {
        integrate(planes, stride, dst);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradient_is_reversible_and_bounded() {
        for w in [1, 13, 256, 513] {
            let data: Vec<_> = (0..3 * w * 12)
                .map(|i| ((i * 71) ^ (i >> 4)) as u8)
                .collect();
            let mut planes = Vec::new();
            let payload = encode(&data, w * 3, None, &mut planes);
            let mut out = vec![0; data.len()];
            decode(&payload, w * 3, &mut out, None, &mut planes).unwrap();
            assert_eq!(data, out);
            for end in [0, 1, 5, payload.len() - 1] {
                assert!(decode(&payload[..end], w * 3, &mut out, None, &mut planes).is_err());
            }
            let prev: Vec<_> = data.iter().rev().copied().collect();
            let payload = encode(&data, w * 3, Some(&prev), &mut planes);
            decode(&payload, w * 3, &mut out, Some(&prev), &mut planes).unwrap();
            assert_eq!(data, out);
        }
    }
}
