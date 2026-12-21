//! Lossless rank-coded strip palette. Common antialiasing shades cost one
//! symbol, and up to 4096 uncommon colors need one extra byte.
use crate::{
    wire::{bad, Cursor},
    Result,
};

const SHORT: usize = 240;
const LIMIT: usize = SHORT + 4096;
const HEIGHT: usize = 24;
const MAX_COLUMNS: usize = 8192;

fn put_rank(out: &mut Vec<u8>, k: usize) {
    if k < SHORT {
        out.push(k as u8);
    } else {
        out.extend([(SHORT + ((k - SHORT) >> 8)) as u8, (k - SHORT) as u8]);
    }
}

fn color(src: &mut Cursor<'_>, table: &[[u8; 3]]) -> Result<[u8; 3]> {
    let mut k = src.byte()? as usize;
    if k >= SHORT {
        k = SHORT + ((k - SHORT) << 8) + src.byte()? as usize;
    }
    table.get(k).copied().ok_or_else(|| bad("palette index"))
}

// Let blank scanlines delimit groups of short vertical strokes. Dictionary
// keys are right-padded with the most common color, so a clipped last group
// can share a column with an earlier group. No character recognition or
// dependency on a client font. Limit work and memory on unsuitable images.
fn columns(ranks: &[u16], width: usize) -> Option<Vec<u8>> {
    let blank: Vec<_> = ranks
        .chunks_exact(width)
        .map(|r| r.iter().all(|&v| v == 0))
        .collect();
    if blank.iter().filter(|&&b| b).count() * 10 < blank.len() {
        return None;
    }
    let mut layout = vec![];
    let mut keys = vec![];
    let mut y = 0;
    while y < blank.len() {
        if blank[y] {
            layout.push(0);
            y += 1;
            continue;
        }
        let h = blank[y..].iter().take(HEIGHT).take_while(|&&b| !b).count();
        if keys.len() + width > ranks.len() / 5 {
            return None;
        }
        layout.push(h as u8);
        for x in 0..width {
            let mut key = [0u16; HEIGHT];
            for j in 0..h {
                key[j] = ranks[(y + j) * width + x];
            }
            keys.push((key, keys.len()));
        }
        y += h;
    }
    keys.sort_unstable_by_key(|v| v.0);
    let mut ids = vec![0u16; keys.len()];
    let mut book = vec![];
    let mut last = None;
    let mut count = 0;
    for (key, position) in keys {
        if last != Some(key) {
            if count == MAX_COLUMNS {
                return None;
            }
            let end = key.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
            book.push(end as u8);
            for &v in &key[..end] {
                put_rank(&mut book, v as usize);
            }
            last = Some(key);
            count += 1;
        }
        ids[position] = (count - 1) as u16;
    }
    layout.extend((count as u16).to_be_bytes());
    layout.extend(book);
    for id in ids {
        layout.extend(id.to_be_bytes());
    }
    Some(layout)
}

pub fn encode(input: &[u8], width: usize, allow_columns: bool) -> Option<(bool, Vec<u8>)> {
    let mut slots = [u16::MAX; 16384];
    let mut palette: Vec<([u8; 3], u32)> = vec![];
    let mut indices = Vec::with_capacity(input.len() / 3);
    for run in input.as_chunks::<3>().0.chunk_by(|a, b| a == b) {
        let pixel = run[0];
        let id = u32::from_be_bytes([0, pixel[0], pixel[1], pixel[2]]);
        let key = (id.wrapping_mul(0x9e3779b1) >> 18) as usize;
        // Cap work even on a colliding input; a failed search switches modes.
        let index = (0..32).find_map(|step| {
            let cell = &mut slots[(key + step) & 16383];
            if *cell == u16::MAX {
                if palette.len() == LIMIT {
                    return None;
                }
                *cell = palette.len() as u16;
                palette.push((pixel, 0));
            }
            (palette[*cell as usize].0 == pixel).then_some(*cell)
        })?;
        palette[index as usize].1 += run.len() as u32;
        indices.resize(indices.len() + run.len(), index);
    }
    let mut order: Vec<_> = (0..palette.len()).collect();
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(palette[i].1), i));
    let mut remap = vec![0; order.len()];
    let mut out = (order.len() as u16).to_be_bytes().to_vec();
    for (rank, i) in order.into_iter().enumerate() {
        remap[i] = rank;
        out.extend(palette[i].0);
    }
    for index in &mut indices {
        *index = remap[*index as usize] as u16;
    }
    if allow_columns {
        if let Some(bytes) = columns(&indices, width) {
            if out.len() + bytes.len() <= input.len() && bytes.len() < indices.len() {
                out.extend(bytes);
                return Some((true, out));
            }
        }
    }
    for index in indices {
        put_rank(&mut out, index as usize);
    }
    (out.len() <= input.len()).then_some((false, out))
}

pub fn decode(data: &[u8], dst: &mut [u8], width: usize, use_columns: bool) -> Result<()> {
    let mut src = Cursor::new(data);
    let n = src.u16()? as usize;
    if !(1..=LIMIT).contains(&n) {
        return Err(bad("palette size"));
    }
    let table = src.take(n * 3)?.as_chunks::<3>().0;
    let pixels = dst.as_chunks_mut::<3>().0;
    if !use_columns {
        for pixel in pixels {
            *pixel = color(&mut src, table)?;
        }
        return src.finish();
    }
    let height = pixels.len() / width;
    let mut layout = vec![];
    let mut rows = 0;
    while rows < height {
        let h = src.byte()? as usize;
        if h > HEIGHT || rows + h > height {
            return Err(bad("column layout"));
        }
        layout.push(h);
        rows += h.max(1);
    }
    let count = src.u16()? as usize;
    if !(1..=MAX_COLUMNS).contains(&count) {
        return Err(bad("column count"));
    }
    let mut dict = vec![[table[0]; HEIGHT]; count];
    for column in &mut dict {
        let end = src.byte()? as usize;
        if end > HEIGHT {
            return Err(bad("column height"));
        }
        for pixel in &mut column[..end] {
            *pixel = color(&mut src, table)?;
        }
    }
    let mut y = 0;
    for h in layout {
        if h == 0 {
            pixels[y * width..(y + 1) * width].fill(table[0]);
            y += 1;
            continue;
        }
        for x in 0..width {
            let id = src.u16()? as usize;
            let column = dict.get(id).ok_or_else(|| bad("bad column id"))?;
            for r in 0..h {
                pixels[(y + r) * width + x] = column[r];
            }
        }
        y += h;
    }
    src.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extended_indices_and_fallback() {
        let data: Vec<_> = (0u32..1200)
            .cycle()
            .take(8000)
            .flat_map(|n| n.to_be_bytes()[1..].to_vec())
            .collect();
        let (_, p) = encode(&data, 100, false).unwrap();
        let mut out = vec![0; data.len()];
        decode(&p, &mut out, 100, false).unwrap();
        assert_eq!(out, data);
        assert!(decode(&[0, 1, 1, 2, 3, 240, 0], &mut [0; 3], 1, false).is_err());
        assert!(encode(&data[..1200 * 3], 100, false).is_none());
    }

    #[test]
    fn dictionary_crosses_groups_without_reading_outside_the_strip() {
        let mut data = vec![0; 320 * 65 * 3];
        for y in 0..65 {
            if y % 18 < 4 {
                continue;
            }
            for x in (0..320).step_by(3) {
                data[(y * 320 + x) * 3] = (y % 18 + x % 4) as u8;
            }
        }
        let (vertical, mut p) = encode(&data, 320, true).unwrap();
        assert!(vertical);
        let mut out = vec![99; data.len()];
        decode(&p, &mut out, 320, true).unwrap();
        assert_eq!(data, out);
        *p.last_mut().unwrap() = 255;
        assert!(decode(&p, &mut out, 320, true).is_err());
    }
}
