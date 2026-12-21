use crate::{Size, STRIP};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Vector {
    pub dx: i16,
    pub dy: i16,
    pub anchor: bool,
}

#[derive(Default)]
pub struct Search {
    table: Vec<u32>,
    last: Vec<Vector>,
    scrolling: bool,
}

#[derive(Default)]
struct Coverage {
    changed: u32,
    hits: u32,
    quadrants: u8,
}

impl Coverage {
    fn reliable(&self) -> bool {
        // A pre-existing global translation is still useful behind a moving
        // overlay. This does not relax the separate atlas/scroll gate.
        (self.hits >= 8 && self.hits * 4 >= self.changed * 3)
            || (self.quadrants == 15 && self.hits >= 64 && self.hits * 2 >= self.changed)
    }
    fn dominant(&self, continuing: bool) -> bool {
        // A fixed toolbar can expose a few more unmatched samples at the
        // boundary. Use the lower gate only for the same established vector.
        let threshold = if continuing { 90 } else { 95 };
        self.quadrants == 15 && self.hits >= 32 && self.hits * 100 >= self.changed * threshold
    }
}

// Index every row on a sparse column lattice, then probe every column on a
// sparse row lattice. Translations need not be multiples of either stride.
// Flat samples carry no displacement information. Hashes only nominate
// candidates; every transmitted copy is verified byte for byte.
fn signature(p: &[u8]) -> Option<usize> {
    let a = u64::from_le_bytes(p[..8].try_into().unwrap());
    let b = u64::from_le_bytes(p[16..24].try_into().unwrap());
    if a == u64::from_le_bytes(p[3..11].try_into().unwrap())
        && a == u64::from_le_bytes(p[15..23].try_into().unwrap())
    {
        return None;
    }
    Some(((a ^ b.rotate_left(23)).wrapping_mul(0x9e3779b185ebca87) >> 48) as usize)
}

impl Search {
    // estimate() only writes scratch. Transfer the published dictionary
    // after admission, so rejected trials need no checkpoint or rollback.
    pub fn commit(&mut self, mut vectors: Vec<Vector>, scrolling: bool) {
        vectors.retain(|v| !v.anchor);
        self.last = vectors;
        self.scrolling = scrolling;
    }

    pub fn hint(&self) -> Option<(i16, i16)> {
        self.last.first().map(|v| (v.dx, v.dy))
    }

    // Confirm coverage on changed samples. A cached hypothesis is never an
    // implicit decoder state: it is explicitly serialized and then every
    // chosen source interval is still compared by the strip encoder.
    fn coverage(size: Size, current: &[u8], old: &[u8], candidates: &[Vector]) -> Coverage {
        let Size { w, h } = size;
        let mut score = Coverage::default();
        for y in (0..h).step_by(23) {
            for x in ((y % 31)..=w - 8).step_by(41) {
                let p = (y * w + x) * 3;
                let sample = &current[p..p + 24];
                // Flat table cells can change background shade on scroll.
                // Counting their matching fill as evidence for a cached
                // displacement can conceal a one-line change in velocity.
                if old[p..p + 24] == *sample || signature(sample).is_none() {
                    continue;
                }
                score.changed += 1;
                for v in candidates {
                    let sx = x as isize + v.dx as isize;
                    let sy = y as isize + v.dy as isize;
                    if sx < 0 || sy < 0 || sx + 8 > w as isize || sy >= h as isize {
                        continue;
                    }
                    let q = (sy as usize * w + sx as usize) * 3;
                    if old[q..q + 24] == *sample {
                        score.hits += 1;
                        score.quadrants |=
                            1 << (usize::from(x >= w / 2) + 2 * usize::from(y >= h / 2));
                        break;
                    }
                }
            }
        }
        score
    }

    // A changing scroll speed invalidates the previous vector, not the
    // direction of motion. Vote on a bounded number of non-flat changed
    // runs before constructing the full 2-D index. Require independent
    // coverage below; neither a vote nor a hash authorizes a copy.
    fn vertical_vote(size: Size, current: &[u8], old: &[u8]) -> Option<Vector> {
        const RADIUS: usize = 48;
        let Size { w, h } = size;
        let mut votes = [0u8; 2 * RADIUS + 1];
        let mut samples = 0;
        for y in (0..h).step_by(h.div_ceil(32)) {
            for x in ((y % 37)..=w - 8).step_by(73) {
                let p = (y * w + x) * 3;
                let run = &current[p..p + 24];
                if *run == old[p..p + 24] || signature(run).is_none() {
                    continue;
                }
                samples += 1;
                for r in y.saturating_sub(RADIUS)..=(y + RADIUS).min(h - 1) {
                    let q = (r * w + x) * 3;
                    if old[q..q + 24] == *run {
                        let count = &mut votes[r + RADIUS - y];
                        *count += 1;
                        if *count == 8 {
                            return Some(Vector {
                                dx: 0,
                                dy: r as i16 - y as i16,
                                anchor: false,
                            });
                        }
                    }
                }
                if samples == 24 {
                    return None;
                }
                break;
            }
        }
        None
    }

    // The boolean proposes scroll-specific optimizations. Neither an
    // external hint nor high coverage licenses any pixel copy.
    pub fn estimate(
        &mut self,
        size: Size,
        current: &[u8],
        old: &[u8],
        reuse: bool,
        hint: i16,
        dirty: u32,
    ) -> (Vec<Vector>, bool) {
        let Size { w, h } = size;
        if w < 8 {
            return (vec![], false);
        }
        // A cursor or one typed glyph doesn't justify full motion search.
        let mut changed = 0;
        let stride = 3 * STRIP * w;
        for i in 0..size.strips() {
            if dirty & (1 << i) == 0 {
                continue;
            }
            // Preserve the global probe lattice, even for narrow strips.
            let begin = (i * stride / 24).next_multiple_of(53);
            let end = ((i + 1) * stride).min(current.len()) / 24;
            for j in (begin..end).step_by(53) {
                let p = j * 24;
                if current[p..p + 24] != old[p..p + 24] {
                    changed += 1;
                    if changed == 16 {
                        break;
                    }
                }
            }
            if changed == 16 {
                break;
            }
        }
        if changed < 16 {
            return (vec![], false);
        }
        let vertical = |v: &[Vector]| matches!(v, [m] if m.dx == 0 && m.dy != 0);
        if reuse && !self.last.is_empty() {
            let score = Self::coverage(size, current, old, &self.last);
            if score.reliable() {
                return (
                    self.last.clone(),
                    vertical(&self.last) && score.dominant(self.scrolling),
                );
            }
        }
        if reuse {
            let reverse = if vertical(&self.last) {
                -self.last[0].dy
            } else {
                0
            };
            let dy = if hint != 0 && hint.unsigned_abs() <= 24 {
                hint
            } else {
                reverse
            };
            if dy != 0 {
                let candidate = [Vector {
                    dx: 0,
                    dy,
                    anchor: false,
                }];
                if Self::coverage(size, current, old, &candidate).dominant(false) {
                    return (candidate.to_vec(), true);
                }
            }
            if dirty.count_ones() as usize * 2 >= size.strips() {
                if let Some(v) = Self::vertical_vote(size, current, old) {
                    if Self::coverage(size, current, old, &[v]).dominant(self.scrolling) {
                        return (vec![v], true);
                    }
                }
            }
        }
        // Keep both axes dense on small captures, but don't spend a full
        // frame scan looking for coincidences in unrelated HD/4K pictures.
        let step = match w * h {
            ..=524_288 => 1,
            524_289..=2_097_152 => 2,
            _ => 4,
        };
        self.table.clear();
        self.table.resize(65536, u32::MAX);
        for y in 0..h {
            for x in (0..=w - 8).step_by(32 * step) {
                let offset = (y * w + x) * 3;
                if let Some(key) = signature(&old[offset..]) {
                    self.table[key] = (y * w + x) as u32;
                }
            }
        }
        let mut votes = HashMap::<Vector, u32>::new();
        for y in (0..h).step_by(16 * step) {
            for x in 0..=w - 8 {
                let pos = (y * w + x) * 3;
                let sample = &current[pos..pos + 24];
                let Some(key) = signature(sample) else {
                    continue;
                };
                let p = self.table[key];
                if p == u32::MAX
                    || old[p as usize * 3..][..24] != *sample
                    || old[pos..pos + 24] == *sample
                {
                    continue;
                }
                let v = Vector {
                    dx: (p as usize % w) as i16 - x as i16,
                    dy: (p as usize / w) as i16 - y as i16,
                    anchor: false,
                };
                *votes.entry(v).or_default() += 1;
            }
        }
        let mut ranked: Vec<_> = votes.into_iter().filter(|(_, c)| *c >= 3).collect();
        ranked.sort_unstable_by_key(|&(v, c)| (std::cmp::Reverse(c), v));
        let threshold = ranked.first().map_or(3, |(_, votes)| (*votes / 8).max(3));
        let result: Vec<_> = ranked
            .into_iter()
            .take(4)
            .filter(|(_, count)| *count >= threshold)
            .map(|(v, _)| v)
            .collect();
        let scrolling = reuse
            && vertical(&result)
            && Self::coverage(size, current, old, &result).dominant(false);
        (result, scrolling)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_stripes_do_not_confirm_obsolete_velocity() {
        // A six-pixel and a seven-pixel move agree over the large flat
        // regions. Only the relatively sparse textured columns distinguish them.
        let s = Size::new(984, 512).unwrap();
        let mut old = vec![0; s.bytes()];
        for y in 0..s.h {
            for x in 0..s.w {
                let v = if x < 120 {
                    (y * 71 + x * 11) as u8
                } else {
                    ((y / 13) % 2 * 220) as u8
                };
                let p = (y * s.w + x) * 3;
                old[p..p + 3].fill(v);
            }
        }
        let mut cur = old.clone();
        cur.rotate_left(3 * s.w * 7);
        let mut search = Search::default();
        search.last.push(Vector {
            dx: 0,
            dy: 6,
            anchor: false,
        });
        assert!(!Search::coverage(s, &cur, &old, &search.last).reliable());
        search.last[0].dy = 7;
        let score = Search::coverage(s, &cur, &old, &search.last);
        assert!(score.reliable());
        assert!(
            !score.dominant(true),
            "one textured column is not global motion"
        );
    }

    #[test]
    fn scroll_gate_needs_widespread_support_and_hysteresis() {
        let mut c = Coverage {
            changed: 100,
            hits: 95,
            quadrants: 15,
        };
        assert!(c.dominant(false));
        c.hits = 90;
        assert!(c.dominant(true));
        assert!(!c.dominant(false));
        c.hits = 89;
        assert!(!c.dominant(true));
        c.hits = 100;
        c.quadrants = 7;
        assert!(!c.dominant(true));
    }
}
