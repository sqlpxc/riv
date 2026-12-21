//! Sender-only routing. Geometry is transmitted; the receiver never runs
//! this classifier. Sampling is not proof of equality or permission to copy.
use crate::{bad, Damage, Region, Session, Size, STRIP};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Partition {
    /// Find one dense rectangle of novel pixels and track it through playback.
    #[default]
    Auto,
    /// For workloads where all pixels must stay on the same coding path.
    Whole,
    /// A caller-provided visible, opaque rectangle, in desktop coordinates.
    Fixed(Region),
}

impl Session {
    /// Fraction of the current full-frame video target, in percent. Estimate
    /// this once at entry, not on every picture (which would pump the VBV).
    /// Never use samples from a masked surface for the detail estimate.
    pub fn region_percent(self, r: Region, source: Option<&[u8]>) -> std::io::Result<u32> {
        let size = self.region_size(r)?;
        let mut percent = (25 + 100 * size.bytes() / self.size().bytes()).clamp(35, 85);
        if let Some(rgb) = source {
            if rgb.len() != self.size().bytes() {
                return Err(bad("bad crop source length"));
            }
            let (mut edges, mut samples) = (0, 0);
            for y in (r.top..r.bottom).step_by(size.height().div_ceil(48)) {
                for x in (r.left..r.right - 1).step_by(size.width().div_ceil(64)) {
                    let p = 3 * (y * self.size().width() + x);
                    edges += usize::from((p..p + 3).any(|i| rgb[i].abs_diff(rgb[i + 3]) >= 24));
                    samples += 1;
                }
            }
            if edges * 100 >= 3 * samples {
                percent = percent.max(75);
            }
        }
        Ok(percent as u32)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct RegionStatus {
    /// Proven against the last published source, including every crop pixel.
    pub unchanged: bool,
    /// True only if *every* pixel outside the same rectangle is unchanged.
    pub desktop_unchanged: bool,
    /// Routing hint only: the decoded substrate must still be checked.
    pub desktop_like: bool,
}

fn row(r: Region, stride: usize, y: usize) -> std::ops::Range<usize> {
    y * stride + 3 * r.left..y * stride + 3 * r.right
}

pub(crate) fn status(size: Size, r: Region, rgb: &[u8], prev: &[u8]) -> RegionStatus {
    let stride = size.width() * 3;
    let unchanged = rgb.len() == prev.len()
        && (r.top..r.bottom).all(|y| {
            let span = row(r, stride, y);
            rgb[span.clone()] == prev[span]
        });
    let (mut flat, mut count) = (0, 0);
    for y in (r.top..r.bottom).step_by((r.bottom - r.top).div_ceil(20)) {
        for x in (r.left..r.right.saturating_sub(3)).step_by((r.right - r.left).div_ceil(32)) {
            let i = y * stride + 3 * x;
            flat += usize::from(rgb[i..i + 9] == rgb[i + 3..i + 12]);
            count += 1;
        }
    }
    RegionStatus {
        unchanged,
        desktop_unchanged: false,
        desktop_like: count != 0 && flat * 100 >= count * 55,
    }
}

/// A motion proposal, never used to synthesize *visible* pixels. Ignore
/// flat runs in the vote and sparse changes such as the caret.
fn scroll(size: Size, rgb: &[u8], prev: &[u8], hole: Option<Region>) -> isize {
    if prev.is_empty() {
        return 0;
    }
    let (w, h) = (size.width(), size.height());
    let mut votes = [0u32; 49];
    for y in (0..h).step_by(h.div_ceil(24)) {
        for x in (0..w.saturating_sub(3)).step_by(w.div_ceil(40)) {
            if hole.is_some_and(|r| y >= r.top && y < r.bottom && x + 4 > r.left && x < r.right) {
                continue;
            }
            let p = (y * w + x) * 3;
            let run = &rgb[p..p + 12];
            if run == &prev[p..p + 12] || run[..9] == run[3..] {
                continue;
            }
            for yy in y.saturating_sub(24)..=(y + 24).min(h - 1) {
                let q = (yy * w + x) * 3;
                if run == &prev[q..q + 12] {
                    votes[yy + 24 - y] += 1;
                    break;
                }
            }
        }
    }
    votes
        .iter()
        .enumerate()
        .max_by_key(|(_, n)| *n)
        .filter(|(_, n)| **n >= 8)
        .map_or(0, |(i, _)| i as isize - 24)
}

/// Build a full-size exact Core input. Skip the entire allocation/copy on
/// pure video frames. The hidden area contains only already disclosed pixels.
pub(crate) fn substrate(
    size: Size,
    r: Region,
    rgb: &[u8],
    prev: &[u8],
    out: &mut Vec<u8>,
    cached: bool,
) -> Option<Damage> {
    let stride = size.width() * 3;
    let mut strips = size.mask();
    if !prev.is_empty() {
        strips = 0;
        for y in 0..size.height() {
            let bit = 1 << (y / STRIP);
            if strips & bit != 0 {
                continue;
            }
            let same = if (r.top..r.bottom).contains(&y) {
                let span = row(r, stride, y);
                let left = y * stride..span.start;
                let right = span.end..(y + 1) * stride;
                rgb[left.clone()] == prev[left] && rgb[right.clone()] == prev[right]
            } else {
                let line = y * stride..(y + 1) * stride;
                rgb[line.clone()] == prev[line]
            };
            if !same {
                strips |= bit;
            }
        }
        if strips == 0 {
            return None;
        }
    }
    let dy = if strips.count_ones() >= 3 {
        scroll(size, rgb, prev, Some(r))
    } else {
        0
    };
    if dy != 0 {
        for i in r.top / STRIP..=(r.bottom - 1) / STRIP {
            strips |= 1 << i;
        }
    }
    out.resize(rgb.len(), 0);
    for y in 0..size.height() {
        if cached && strips & (1 << (y / STRIP)) == 0 {
            continue;
        }
        if !(r.top..r.bottom).contains(&y) {
            let line = y * stride..(y + 1) * stride;
            out[line.clone()].copy_from_slice(&rgb[line]);
            continue;
        }
        let span = row(r, stride, y);
        let left = y * stride..span.start;
        let right = span.end..(y + 1) * stride;
        out[left.clone()].copy_from_slice(&rgb[left]);
        out[right.clone()].copy_from_slice(&rgb[right]);
        if prev.is_empty() {
            out[span].fill(0);
        } else {
            let sy = y
                .checked_add_signed(dy)
                .filter(|&n| n < size.height())
                .unwrap_or(y);
            out[span].copy_from_slice(&prev[row(r, stride, sy)]);
        }
    }
    Some(Damage {
        strips,
        dy: dy as i16,
    })
}

fn dense_span(votes: &[usize]) -> Option<(usize, usize)> {
    let threshold = (*votes.iter().max()? / 2).max(6);
    // Newly exposed scroll rows and unrelated cursors may also cross
    // the threshold. Do not merge them into a screen-sized bounding box.
    let (mut start, mut end, mut best) = (0, 0, 0..0);
    for (i, &n) in votes.iter().enumerate() {
        if n >= threshold {
            if end == 0 || i > end + 1 {
                start = i;
            }
            end = i + 1;
            if end - start > best.len() {
                best = start..end;
            }
        }
    }
    (!best.is_empty()).then_some((best.start * 8, best.end * 8))
}

/// Reject a translated window, even when every pixel inside changed.
fn translated(size: Size, r: Region, rgb: &[u8], prev: &[u8]) -> bool {
    if prev.is_empty() {
        return false;
    }
    let w = size.width();
    let mut votes = [0u8; 33 * 33];
    for j in 1..=5 {
        for i in 1..=5 {
            let x = r.left + i * (r.right - r.left) / 6;
            let y = r.top + j * (r.bottom - r.top) / 6;
            let pos = (y * w + x) * 3;
            let run = &rgb[pos..pos + 12];
            if run[..9] == run[3..] {
                continue;
            }
            for yy in y - 16..=y + 16 {
                for xx in x - 16..=x + 16 {
                    let p = (yy * w + xx) * 3;
                    if run == &prev[p..p + 12] {
                        let n = &mut votes[(yy + 16 - y) * 33 + xx + 16 - x];
                        *n += 1;
                        if *n >= 12 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Sample at 8-pixel spacing, then refine all four edges at pixel precision.
/// An isolated, dense new rectangle can switch on its very first frame.
pub(crate) fn detect(size: Size, rgb: &[u8], prev: &[u8]) -> Option<Region> {
    let (w, h) = (size.width(), size.height());
    if w < 192 || h < 128 || prev.is_empty() {
        return None;
    }
    let dy = scroll(size, rgb, prev, None);
    let changed = |x: usize, y: usize, bytes: usize| {
        let sy = y.checked_add_signed(dy).filter(|&n| n < h).unwrap_or(y);
        let p = 3 * (y * w + x);
        let q = 3 * (sy * w + x);
        rgb[p..p + bytes] != prev[q..q + bytes] && rgb[p..p + bytes] != prev[p..p + bytes]
    };
    let mut rows = vec![0; h.div_ceil(8)];
    let mut cols = vec![0; w.div_ceil(8)];
    for y in (4..h).step_by(8) {
        for x in (2..w - 3).step_by(8) {
            if changed(x, y, 12) {
                rows[y / 8] += 1;
                cols[x / 8] += 1;
            }
        }
    }
    let (left, right) = dense_span(&cols)?;
    let (top, bottom) = dense_span(&rows)?;
    if right - left < 176 || bottom - top < 112 {
        return None;
    }
    // Use the central 3/4 of each edge to avoid the corners. Never round
    // outwards into text just to satisfy the chroma grid.
    let edge = |x_axis: bool, start: usize, end: usize, low: usize, high: usize| {
        let limit = if x_axis { w } else { h };
        let active = |&pos: &usize| {
            let mut hits = 0;
            for i in 4..28 {
                let at = low + (high - low) * i / 32;
                hits += usize::from(if x_axis {
                    changed(pos, at, 3)
                } else {
                    changed(at, pos, 3)
                });
            }
            hits >= 14
        };
        let a = (start.saturating_sub(12)..(start + 12).min(limit)).find(active)?;
        let b = (end.saturating_sub(12)..(end + 12).min(limit)).rfind(active)?;
        Some((a.next_multiple_of(2), (b + 1) & !1))
    };
    let (x0, x1) = edge(true, left, right, top, bottom)?;
    let (y0, y1) = edge(false, top, bottom, left, right)?;
    let r = Region {
        left: x0,
        top: y0,
        right: x1,
        bottom: y1,
    };
    if x1 < x0 + 192
        || y1 < y0 + 128
        || r.pixels() * 10 > w * h * 7
        || status(size, r, rgb, &[]).desktop_like
        || translated(size, r, rgb, prev)
    {
        return None;
    }
    Some(r)
}
