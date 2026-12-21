pub(crate) use riv_hybrid::Region as Rect;
use riv_hybrid::Size;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shift {
    pub dx: i32,
    pub dy: i32,
}

/// Bit 0 is relative to the last source, bit 1 to the CPU shadow. If a
/// nonzero displacement was checked, bit 2 reports any failed pixel.
pub(crate) fn plan(
    size: Size,
    tiles: &[u32],
    out: &mut Vec<Rect>,
    shift: Shift,
    moves: &mut Vec<Rect>,
) {
    out.clear();
    moves.clear();
    let (w, h) = (size.width(), size.height());
    let cols = w.div_ceil(32);
    assert_eq!(tiles.len(), cols * h.div_ceil(16));
    let mut pixels = 0;
    // An uncovered window has two edges per tile row. Keep both runs
    // alive across adjacent rows instead of issuing dozens of copy calls.
    let mut prior = [usize::MAX; 4096 / 32];
    for (row, flags) in tiles.chunks_exact(cols).enumerate() {
        let top = row * 16;
        let bottom = (top + 16).min(h);
        let within = top as i32 + shift.dy >= 0 && bottom as i32 + shift.dy <= h as i32;
        let copied = |x: usize| {
            shift != Shift::default()
                && within
                && flags[x] & 4 == 0
                && (32 * x) as i32 + shift.dx >= 0
                && (32 * (x + 1)).min(w) as i32 + shift.dx <= w as i32
        };
        let mut x = 0;
        while x < cols {
            if flags[x] & 2 == 0 {
                x += 1;
                continue;
            }
            let left = x * 32;
            let reuse = copied(x);
            while x < cols && flags[x] & 2 != 0 && copied(x) == reuse {
                x += 1;
            }
            let r = Rect {
                left,
                right: (x * 32).min(w),
                top,
                bottom,
            };
            if reuse {
                moves.push(r);
                continue;
            }
            pixels += r.pixels();
            let slot = &mut prior[left / 32];
            if pixels * 3 <= w * h {
                if let Some(last) = out.get_mut(*slot) {
                    if last.right == r.right && last.bottom == r.top {
                        last.bottom = r.bottom;
                        continue;
                    }
                }
            }
            if pixels * 3 > w * h || out.len() >= 96 {
                out.clear();
                moves.clear();
                out.push(Rect::full(size));
                return;
            }
            *slot = out.len();
            out.push(r);
        }
    }
}

/// All moves share a displacement. Complete *all* spans in a row before
/// the next row: a diagonal copy can cross a horizontal gap between spans.
/// The planner emits moves in row and then column order, never coalescing
/// them vertically. Apply fresh-pixel overlays only after the moves.
pub(crate) fn scroll(rgb: &mut [u8], width: usize, moves: &[Rect], shift: Shift) -> usize {
    let mut copied = 0;
    let mut band = |rects: &[Rect]| {
        let first = rects[0];
        for row in 0..first.bottom - first.top {
            let y = if shift.dy >= 0 {
                first.top + row
            } else {
                first.bottom - 1 - row
            };
            for i in 0..rects.len() {
                let r = rects[if shift.dx >= 0 {
                    i
                } else {
                    rects.len() - 1 - i
                }];
                let sx = (r.left as i32 + shift.dx) as usize;
                let sy = (y as i32 + shift.dy) as usize;
                let src = (sy * width + sx) * 3;
                rgb.copy_within(src..src + (r.right - r.left) * 3, (y * width + r.left) * 3);
                copied += r.right - r.left;
            }
        }
    };
    let bands = moves.chunk_by(|a, b| a.top == b.top);
    if shift.dy >= 0 {
        bands.for_each(&mut band);
    } else {
        bands.rev().for_each(&mut band);
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalesces_clips_and_uses_shadow_not_previous_video() {
        let size = Size::new(194, 50).unwrap();
        let mut flags = [1; 28];
        let mut out = vec![];
        let mut moves = vec![];
        plan(size, &flags, &mut out, Shift::default(), &mut moves);
        assert!(out.is_empty());
        for i in [1, 2, 8, 9, 27] {
            flags[i] = 2;
        }
        plan(size, &flags, &mut out, Shift::default(), &mut moves);
        assert_eq!(
            out,
            [
                Rect {
                    left: 32,
                    top: 0,
                    right: 96,
                    bottom: 32
                },
                Rect {
                    left: 192,
                    top: 48,
                    right: 194,
                    bottom: 50
                }
            ]
        );
        plan(size, &[3; 28], &mut out, Shift::default(), &mut moves);
        assert_eq!(out, [Rect::full(size)]);
    }

    #[test]
    fn overlap_safe_in_both_directions_with_fixed_columns() {
        let size = Size::new(98, 96).unwrap();
        let mut flags = [2; 24];
        for y in 0..6 {
            flags[y * 4 + 1] = 0;
        }
        flags[10] = 6; // veto one shifted tile
        for dy in [-9, 9] {
            let (mut out, mut moves) = (Vec::new(), Vec::new());
            let shift = Shift { dx: 0, dy };
            plan(size, &flags, &mut out, shift, &mut moves);
            let before = (0..size.bytes())
                .map(|i| (i / 294) as u8)
                .collect::<Vec<_>>();
            let mut after = before.clone();
            assert!(scroll(&mut after, 98, &moves, shift) > 0);
            for y in 0..96 {
                for x in 0..98 {
                    let shifted = y as i32 + dy;
                    let moved = flags[(y / 16) * 4 + x / 32] == 2
                        && match dy {
                            9 => y < 80,
                            _ => y >= 16,
                        };
                    assert_eq!(
                        after[(y * 98 + x) * 3],
                        if moved { shifted as u8 } else { y as u8 }
                    );
                }
            }
        }
    }

    #[test]
    fn diagonal_motion_crosses_disjoint_spans_in_every_direction() {
        let size = Size::new(674, 163).unwrap();
        let w = size.width();
        let cols = w.div_ceil(32);
        let mut flags = vec![0; cols * size.height().div_ceil(16)];
        for y in 1..9 {
            for x in 3..18 {
                if x != 8 && x != 12 {
                    flags[y * cols + x] = 2;
                }
            }
        }
        let before: Vec<_> = (0..size.bytes()).map(|p| (p * 5 + p / 721) as u8).collect();
        for dx in [-77, -7, 7, 77] {
            for dy in [-13, -2, 0, 2, 13] {
                let shift = Shift { dx, dy };
                let (mut out, mut moves) = (vec![], vec![]);
                plan(size, &flags, &mut out, shift, &mut moves);
                assert!(out.is_empty());
                let mut got = before.clone();
                let mut expected = before.clone();
                for r in &moves {
                    for y in r.top..r.bottom {
                        let p = (y * w + r.left) * 3;
                        let q = ((y as i32 + dy) as usize * w + (r.left as i32 + dx) as usize) * 3;
                        let n = (r.right - r.left) * 3;
                        expected[p..p + n].copy_from_slice(&before[q..q + n]);
                    }
                }
                assert_eq!(scroll(&mut got, w, &moves, shift), 13 * 32 * 8 * 16);
                assert!(got == expected, "dx={dx}, dy={dy}");
            }
        }
    }

    #[test]
    fn staging_rectangles_coalesce_both_window_edges() {
        let size = Size::new(640, 384).unwrap();
        let mut flags = vec![0; 20 * 24];
        for row in flags.chunks_mut(20) {
            row[2] = 2;
            row[17] = 2;
        }
        let (mut out, mut moves) = (vec![], vec![]);
        plan(size, &flags, &mut out, Shift::default(), &mut moves);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|r| r.pixels() == 32 * 384));
    }
}
