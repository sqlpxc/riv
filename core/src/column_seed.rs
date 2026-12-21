//! Hybrid's independent exact RGB seed. Align horizontal bands to ink or line pitch,
//! not to strip boundaries, then intern *whole vertical pixel strings*.
//! A sidebar can change the layout but no pixel is dropped at a separator.
//! This is a Hybrid record, not a standalone strip or packet type.
use crate::{bad, palette, Size};
use flate2::{write::DeflateEncoder, Compression, Decompress, FlushDecompress, Status};
use std::io::{Result, Write};

const HEIGHT: usize = 24;
const BOOK: usize = 8192;
const SLOTS: usize = 32768;

fn bound(size: Size) -> usize {
    // At most H/4 bands, W 16-bit IDs each, and at most BOOK literals.
    let groups = size.height() / 4;
    (groups * (1 + 2 * size.width()) + 4 + BOOK * 3 * HEIGHT).min(size.bytes())
}

fn layout(rgb: &[u8], w: usize) -> Vec<u8> {
    let mut lengths = Vec::new();
    let mut quiet_bands = Vec::new();
    let mut prev = None;
    for row in rgb.chunks_exact(3 * w) {
        let mut edges = 0;
        for pair in row.as_chunks::<3>().0.windows(2) {
            if pair[0] != pair[1] {
                edges += 1;
                if edges > w / 80 {
                    break;
                }
            }
        }
        let quiet = edges <= w / 80;
        if prev != Some(quiet) || lengths.last() == Some(&(HEIGHT as u8)) {
            lengths.push(0);
            quiet_bands.push(quiet);
        }
        *lengths.last_mut().unwrap() += 1;
        prev = Some(quiet);
    }
    // Equal line spacing often survives varying glyph heights. Merge
    // ink with its quiet trailing gap when they fit as a single column.
    let mut joined = Vec::with_capacity(lengths.len());
    let mut heights = [0usize; HEIGHT + 1];
    let mut i = 0;
    while i < lengths.len() {
        let mut h = lengths[i];
        if !quiet_bands[i]
            && i + 1 < lengths.len()
            && quiet_bands[i + 1]
            && h + lengths[i + 1] <= HEIGHT as u8
        {
            h += lengths[i + 1];
            heights[h as usize] += 1;
            i += 1;
        }
        joined.push(h);
        i += 1;
    }
    if heights.into_iter().max().unwrap() >= lengths.len().div_ceil(4).max(4) {
        return joined;
    }
    lengths
}

pub fn encode(size: Size, rgb: &[u8], limit: usize) -> Result<Option<Vec<u8>>> {
    if rgb.len() != size.bytes() {
        return Err(bad("seed RGB size"));
    }
    let w = size.width();
    let groups = layout(rgb, w);
    if groups.len() > size.height() / 4 {
        return Ok(None);
    }
    let mut plain = Vec::with_capacity(groups.len() * (1 + 2 * w));
    plain.extend_from_slice(&groups);
    let mut slots = vec![u16::MAX; SLOTS];
    let mut book = Vec::<(usize, usize)>::new();
    let mut literals = Vec::new();
    let mut intern = |hash: u32, bytes: &[u8]| -> Option<u16> {
        let key = (hash >> 17) as usize;
        for step in 0..32 {
            let slot = &mut slots[(key + step) & (SLOTS - 1)];
            if *slot == u16::MAX {
                if book.len() == BOOK {
                    return None;
                }
                *slot = book.len() as u16;
                book.push((literals.len(), bytes.len()));
                literals.extend_from_slice(bytes);
                return Some(0); // define the next column
            }
            let (off, len) = book[usize::from(*slot)];
            if &literals[off..off + len] == bytes {
                return Some(*slot + 1);
            }
        }
        None
    };
    // Transpose a small tile at a time so the column strings and independent
    // hash chains stay hot even on a wide desktop. A hash never proves a match.
    const TILE: usize = 128;
    let mut columns = [[0u8; HEIGHT * 3]; TILE];
    let mut hashes = [0u32; TILE];
    let mut rows = rgb;
    for h in groups {
        let h = usize::from(h);
        let (band, rest) = rows.split_at(3 * w * h);
        rows = rest;
        for x in (0..w).step_by(TILE) {
            let n = (w - x).min(TILE);
            hashes[..n].fill(h as u32);
            for (i, row) in band.chunks_exact(3 * w).enumerate() {
                let pixels = &row.as_chunks::<3>().0[x..x + n];
                for ((column, hash), &[r, g, b]) in columns.iter_mut().zip(&mut hashes).zip(pixels)
                {
                    column[3 * i..3 * i + 3].copy_from_slice(&[r, g, b]);
                    let value = u32::from_le_bytes([r, g, b, 0]);
                    *hash = (*hash ^ value).wrapping_mul(0x9e3779b1);
                }
            }
            for (column, &hash) in columns.iter().zip(&hashes[..n]) {
                let Some(id) = intern(hash, &column[..h * 3]) else {
                    return Ok(None);
                };
                plain.extend_from_slice(&id.to_le_bytes());
            }
        }
    }
    if let Some((_, colors)) = palette::encode(&literals, 1, false) {
        plain.extend((literals.len() as u32).to_be_bytes());
        plain.extend(colors);
    } else {
        plain.extend([0; 4]);
        plain.extend(literals);
    }
    if plain.len() > bound(size) {
        return Ok(None);
    }
    let mut out = Vec::from((plain.len() as u32).to_be_bytes());
    out.extend(crc32fast::hash(rgb).to_be_bytes());
    // Link credit is an admission limit, not a compression preset.
    let mut codec = DeflateEncoder::new(out, Compression::new(5));
    codec.write_all(&plain)?;
    let out = codec.finish()?;
    Ok((out.len() <= limit).then_some(out))
}

pub fn decode(size: Size, data: &[u8]) -> Result<Vec<u8>> {
    if data.len() <= 8 {
        return Err(bad("short column seed"));
    }
    let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
    let checksum = u32::from_be_bytes(data[4..8].try_into().unwrap());
    if len == 0 || len > bound(size) {
        return Err(bad("invalid column seed expansion"));
    }
    let mut plain = vec![0; len + 1];
    let mut inflater = Decompress::new(false);
    let status = inflater
        .decompress(&data[8..], &mut plain, FlushDecompress::Finish)
        .map_err(|_| bad("invalid column deflate"))?;
    if status != Status::StreamEnd
        || inflater.total_in() != (data.len() - 8) as u64
        || inflater.total_out() != len as u64
    {
        return Err(bad("incomplete or trailing column data"));
    }
    expand(size, &plain[..len], checksum)
}

fn expand(size: Size, plain: &[u8], checksum: u32) -> Result<Vec<u8>> {
    let (w, height) = (size.width(), size.height());
    let (mut count, mut rows) = (0, 0);
    while rows < height {
        let h = usize::from(*plain.get(count).ok_or_else(|| bad("missing band"))?);
        count += 1;
        rows += h;
        if h == 0 || h > HEIGHT || rows > height || count > height / 4 {
            return Err(bad("invalid band layout"));
        }
    }
    let split = count * (1 + 2 * w);
    if plain.len() < split + 4 {
        return Err(bad("short column indices"));
    }
    let mut ids = plain[count..split].as_chunks::<2>().0.iter();
    let expanded = u32::from_be_bytes(plain[split..split + 4].try_into().unwrap()) as usize;
    if expanded > (BOOK * HEIGHT * 3).min(size.bytes()) || !expanded.is_multiple_of(3) {
        return Err(bad("column palette expansion"));
    }
    let mut literals = &plain[split + 4..];
    let mut colors;
    if expanded != 0 {
        colors = vec![0; expanded];
        palette::decode(literals, &mut colors, 1, false)?;
        literals = &colors;
    }
    let mut book = Vec::<&[u8]>::new();
    let mut rgb = vec![0; size.bytes()];
    let mut y = 0;
    for &h in &plain[..count] {
        let h = usize::from(h);
        for x in 0..w {
            let mut id = usize::from(u16::from_le_bytes(*ids.next().unwrap()));
            if id == 0 {
                if book.len() >= BOOK || literals.len() < 3 * h {
                    return Err(bad("invalid column literal"));
                }
                book.push(&literals[..3 * h]);
                literals = &literals[3 * h..];
                id = book.len();
            }
            let bytes = book
                .get(id - 1)
                .filter(|b| b.len() == 3 * h)
                .ok_or_else(|| bad("invalid column reference"))?;
            for (i, pixel) in bytes.as_chunks::<3>().0.iter().enumerate() {
                let p = 3 * ((y + i) * w + x);
                rgb[p..p + 3].copy_from_slice(pixel);
            }
        }
        y += h;
    }
    if !literals.is_empty() || crc32fast::hash(&rgb) != checksum {
        return Err(bad("unused columns or reconstructed CRC mismatch"));
    }
    Ok(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tight_layout_aligns_uneven_ink_to_the_repeated_line_pitch() {
        let w = 160;
        let mut rgb = vec![0; w * 20 * 6 * 3];
        for y in 0..120 {
            if y % 20 < 13 + (y / 20) % 2 {
                for x in (0..w).step_by(3) {
                    rgb[(y * w + x) * 3] = 71;
                }
            }
        }
        assert_eq!(layout(&rgb, w), [20; 6]);
    }

    #[test]
    fn clipped_bands_and_non_blank_margins() {
        let size = Size::new(641, 267).unwrap();
        let mut rgb = vec![7; size.bytes()];
        for y in 0..size.height() {
            for x in 0..size.width() {
                if x < 4 || (y % 19 >= 4 && x % 3 == 0) {
                    rgb[3 * (y * size.width() + x)] = (x % 7 + y % 19) as u8;
                }
            }
        }
        let data = encode(size, &rgb, 1800).unwrap().unwrap();
        assert_eq!(decode(size, &data).unwrap(), rgb);
        assert!(encode(size, &rgb, data.len() - 1).unwrap().is_none());
        for n in [0, 7, 8, data.len() - 1] {
            assert!(decode(size, &data[..n]).is_err());
        }
        for i in [0, 3, 4, 9] {
            let mut bad = data.clone();
            bad[i] ^= 1;
            assert!(decode(size, &bad).is_err());
        }
        let mut bad = data;
        bad.push(0);
        assert!(decode(size, &bad).is_err());
    }

    #[test]
    fn invalid_layout_id_or_height_is_rejected() {
        let s = Size::new(1, 9).unwrap();
        for data in [
            vec![0],
            vec![10],
            vec![4, 5, 0],
            vec![4, 5, 1, 0, 0, 0, 0, 0, 0, 0],
            vec![4, 5, 0, 0, 0, 0, 0, 0, 0, 0],
            vec![
                4, 5, 0, 0, 1, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
            ],
        ] {
            assert!(expand(s, &data, 0).is_err());
        }
    }
}
