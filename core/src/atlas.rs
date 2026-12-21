//! Lossless scroll prediction. Match newly exposed bands against
//! the immutable first picture; the decoder needs no index or font support.
use crate::{
    wire::{bad, var, Cursor},
    Result, Size, STRIP,
};

const HEIGHT: usize = 24;
const SLOTS: usize = 1 << 16;
const WIDTH: usize = 4;

pub(crate) struct Atlas {
    slots: Vec<[u32; 2]>,
}

// A nomination only. Flat runs have little location information.
fn key(p: &[u8]) -> Option<usize> {
    let a = u64::from_le_bytes(p[..8].try_into().unwrap());
    if a == u64::from_le_bytes(p[3..11].try_into().unwrap()) && p[8] == p[11] {
        return None;
    }
    let b = u32::from_le_bytes(p[8..12].try_into().unwrap());
    Some(((a ^ u64::from(b).rotate_left(17)).wrapping_mul(0x9e3779b185ebca87) >> 48) as usize)
}

impl Atlas {
    pub fn new(size: Size, anchor: &[u8]) -> Self {
        let mut slots = vec![[u32::MAX; 2]; SLOTS];
        let w = size.width();
        // Bound indexing work even for 4K. Sample entire lines so that a
        // match can start at any x, not just on a character grid.
        let step = (w * size.height()).div_ceil(512 * 1024);
        for y in (0..size.height()).step_by(step) {
            for x in 0..(w + 1).saturating_sub(WIDTH) {
                let pos = y * w + x;
                if let Some(k) = key(&anchor[pos * 3..]) {
                    slots[k] = [pos as u32, slots[k][0]];
                }
            }
        }
        Self { slots }
    }

    fn find(
        &self,
        x: usize,
        w: usize,
        band: &[u8],
        anchor: &[u8],
        remaining: &mut usize,
    ) -> (usize, usize) {
        let stride = w * 3;
        let mut best = (0, 0);
        if x + WIDTH > w {
            return best;
        }
        for (row, line) in band.chunks_exact(stride).enumerate() {
            let Some(k) = key(&line[x * 3..]) else {
                continue;
            };
            for candidate in self.slots[k] {
                if candidate == u32::MAX {
                    continue;
                }
                let Some(pos) = (candidate as usize).checked_sub(row * w) else {
                    continue;
                };
                if pos * 3 + band.len() - stride + WIDTH * 3 > anchor.len() {
                    continue;
                }
                let mut n = w - x.max(pos % w);
                if n <= best.0 {
                    continue;
                }
                // Require exact equality on *all* rows. Check the
                // discriminating row first to reject hash collisions.
                for r in std::iter::once(row).chain((0..band.len() / stride).filter(|&v| v != row))
                {
                    let a = r * stride + x * 3;
                    let b = r * stride + pos * 3;
                    n = crate::strip::prefix(&band[a..a + n * 3], &anchor[b..b + n * 3]);
                    *remaining = remaining.saturating_sub(n + 1);
                    if *remaining == 0 {
                        return (0, 0);
                    }
                    if n <= best.0 || n < WIDTH {
                        break;
                    }
                }
                if n > best.0 && n >= WIDTH {
                    best = (n, pos);
                    if n >= 24 || x + n == w {
                        return best;
                    }
                }
            }
        }
        best
    }

    fn spans(&self, out: &mut Vec<u8>, band: &[u8], w: usize, anchor: &[u8]) -> bool {
        let literal = |out: &mut Vec<u8>, start: usize, end: usize| {
            if end > start {
                var(out, (end - start - 1) << 1);
                for row in band.chunks_exact(w * 3) {
                    out.extend_from_slice(&row[start * 3..end * 3]);
                }
            }
        };
        let (mut x, mut start) = (0, 0);
        // A near-match on every row except the last could otherwise
        // rescan a whole suffix at every x. Charge matched pixels plus
        // one per comparison, and fall back to the already encoded PULL.
        let mut remaining = band.len() * 8;
        while x < w {
            let (n, pos) = self.find(x, w, band, anchor, &mut remaining);
            if remaining == 0 {
                return false;
            }
            if n == 0 {
                x += 1;
                continue;
            }
            literal(out, start, x);
            var(out, ((n - 1) << 1) | 1);
            var(out, pos);
            x += n;
            start = x;
        }
        literal(out, start, x);
        true
    }
}

/// Retain the first cluster of fragmented PULL rows. Fixed UI
/// (toolbars, footers, scrollbars) can put the exposed band anywhere.
#[derive(Default)]
pub(crate) struct Band {
    top: usize,
    end: usize,
    start_byte: usize,
    end_byte: usize,
}

impl Band {
    pub fn observe(&mut self, row: usize, start: usize, end: usize, w: usize) {
        if end - start < (w / 4).max(64) {
            return;
        }
        if self.end == 0 {
            self.top = row;
            self.start_byte = start;
        }
        if row < self.top + HEIGHT {
            self.end = row + 1;
            self.end_byte = end;
        }
    }

    pub fn encode(
        &self,
        atlas: &Atlas,
        anchor: &[u8],
        w: usize,
        input: &[u8],
        pull: &[u8],
        out: &mut Vec<u8>,
    ) -> bool {
        if self.end_byte - self.start_byte < 512 {
            return false;
        }
        let rows = &input[self.top * w * 3..self.end * w * 3];
        out.clear();
        out.extend([self.top as u8, (self.end - self.top) as u8]);
        if !atlas.spans(out, rows, w, anchor) {
            return false;
        }
        out.extend_from_slice(&pull[..self.start_byte]);
        out.extend_from_slice(&pull[self.end_byte..]);
        out.len() <= input.len()
    }
}

pub(crate) fn decode(
    src: &mut Cursor<'_>,
    dst: &mut [u8],
    size: Size,
    anchor: Option<&[u8]>,
    valid: u32,
) -> Result<(std::ops::Range<usize>, bool)> {
    let w = size.width();
    let top = src.byte()? as usize;
    let rows = src.byte()? as usize;
    if !(1..=HEIGHT).contains(&rows) || top + rows > dst.len() / (3 * w) {
        return Err(bad("invalid atlas band"));
    }
    let mut x = 0;
    let mut ok = true;
    while x < w {
        let op = src.var()?;
        let n = (op >> 1) + 1;
        if n > w - x {
            return Err(bad("atlas span crosses row"));
        }
        let offset = if op & 1 != 0 {
            let pos = src.var()?;
            if pos / w + rows > size.height() || pos % w + n > w {
                return Err(bad("atlas source outside anchor"));
            }
            Some(pos)
        } else {
            None
        };
        for row in 0..rows {
            let p = ((top + row) * w + x) * 3;
            let dest = &mut dst[p..p + n * 3];
            if let Some(pos) = offset {
                let q = pos + row * w;
                if valid & (1 << (q / w / STRIP)) == 0 {
                    ok = false;
                } else {
                    let image = anchor.ok_or_else(|| bad("missing atlas anchor"))?;
                    dest.copy_from_slice(&image[q * 3..(q + n) * 3]);
                }
            } else {
                dest.copy_from_slice(src.take(n * 3)?);
            }
        }
        x += n;
    }
    Ok((top..top + rows, ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_long_near_matches_do_not_rescan_every_suffix() {
        let s = Size::new(1024, 12).unwrap();
        let mut state = 374u32;
        let anchor: Vec<_> = (0..s.bytes())
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect();
        let atlas = Atlas::new(s, &anchor);
        let mut current = anchor.clone();
        current[s.bytes() - s.width() * 3..].fill(17);
        assert!(!atlas.spans(&mut vec![], &current, s.width(), &anchor));
        assert!(atlas.spans(&mut vec![], &anchor, s.width(), &anchor));
    }

    #[test]
    fn validate_band_source_width_height_and_literal_lengths() {
        let size = Size::new(7, 132).unwrap();
        let reference = vec![3; size.bytes()];
        let mut dst = vec![0; 7 * 4 * 3];
        for invalid in [
            vec![],
            vec![0, 0],
            vec![3, 2],
            vec![0, 1, 14],          // eight pixels
            vec![0, 1, 13, 1],       // source crosses row
            vec![0, 2, 13, 0x95, 7], // starts on last row
            vec![0, 1, 13, 0xff, 0xff, 0xff, 0x7f],
            vec![0, 1, 12, 1, 2, 3],
        ] {
            let mut src = Cursor::new(&invalid);
            assert!(decode(&mut src, &mut dst, size, Some(&reference), size.mask()).is_err());
        }
        let mut data = vec![1, 2, 13];
        var(&mut data, 127 * 7);
        for valid in 0..=3 {
            let mut src = Cursor::new(&data);
            let (range, complete) =
                decode(&mut src, &mut dst, size, Some(&reference), valid).unwrap();
            assert_eq!(range, 1..3);
            assert_eq!(complete, valid == 3);
            src.finish().unwrap();
        }
        assert!(dst[21..63].iter().all(|&v| v == 3));
    }
}
