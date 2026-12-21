//! Four interleaved rANS states share a histogram and a stream of 16-bit
//! words. Each symbol needs at most one word and one decoder table lookup.
use crate::{
    wire::{bad, var, Cursor},
    Result,
};

const SCALE: u32 = 12;
const TOTAL: u32 = 1 << SCALE;
const BASE: u32 = 1 << 15;
const LANES: usize = 4;

#[derive(Clone, Copy, Default)]
struct Interval {
    start: u32,
    freq: u32,
    multiplier: u32,
    shift: u32,
}

impl Interval {
    fn new(start: u32, freq: u32) -> Self {
        // States are < 2^31. Rounding this reciprocal up adds strictly
        // less than 1/freq to the quotient, so truncation is exact.
        let shift = 31 + freq.next_power_of_two().ilog2();
        let multiplier = (1u64 << shift).div_ceil(u64::from(freq)) as u32;
        Self {
            start,
            freq,
            multiplier,
            shift,
        }
    }

    #[inline]
    fn put(self, mut x: u32, out: &mut Vec<u8>) -> u32 {
        if x >= ((BASE >> SCALE) << 16) * self.freq {
            out.extend((x as u16).to_le_bytes());
            x >>= 16;
        }
        let q = ((u64::from(x) * u64::from(self.multiplier)) >> self.shift) as u32;
        x + self.start + q * (TOTAL - self.freq)
    }
}

pub fn encode(input: &[u8], out: &mut Vec<u8>) {
    let (blocks, tail) = input.as_chunks::<LANES>();
    // Independent counters avoid a dependency chain on near-constant planes.
    let mut hist = [[0u32; 256]; LANES];
    for block in blocks {
        for (counts, &b) in hist.iter_mut().zip(block) {
            counts[b as usize] += 1;
        }
    }
    let [mut counts, b, c, d] = hist;
    for i in 0..256 {
        counts[i] += b[i] + c[i] + d[i];
    }
    for &v in tail {
        counts[v as usize] += 1;
    }
    let used = counts.iter().filter(|&&f| f != 0).count();
    let largest = counts
        .iter()
        .enumerate()
        .max_by_key(|(_, f)| **f)
        .unwrap()
        .0;
    let mut remain = TOTAL;
    for f in &mut counts {
        if *f > 0 {
            *f = 1 + (*f as u64 * (TOTAL - used as u32) as u64 / input.len() as u64) as u32;
            remain -= *f;
        }
    }
    counts[largest] += remain;
    out.push((used - 1) as u8);
    let mut table = [Interval::default(); 256];
    let mut start = 0;
    for (b, freq) in counts.into_iter().enumerate() {
        if freq == 0 {
            continue;
        }
        out.push(b as u8);
        var(out, freq as usize);
        if used == 1 {
            return;
        }
        table[b] = Interval::new(start, freq);
        start += freq;
    }
    let mut states = [BASE; LANES];
    let offset = out.len();
    for (x, &v) in states.iter_mut().zip(tail).rev() {
        *x = table[v as usize].put(*x, out);
    }
    for block in blocks.iter().rev() {
        for (x, &v) in states.iter_mut().zip(block).rev() {
            *x = table[v as usize].put(*x, out);
        }
    }
    for x in states.into_iter().rev() {
        out.extend(x.to_le_bytes());
    }
    out[offset..].reverse();
}

pub fn decode(src: &mut Cursor<'_>, dst: &mut [u8]) -> Result<()> {
    let count = src.byte()?;
    if count == 0 {
        let b = src.byte()?;
        if src.var()? != TOTAL as usize {
            return Err(bad("invalid singleton frequency"));
        }
        dst.fill(b);
        return Ok(());
    }
    let mut slots = [0u32; TOTAL as usize];
    let mut start = 0;
    let mut last = None;
    for _ in 0..=count {
        let b = src.byte()?;
        let freq = src.var()? as u32;
        if freq == 0 || freq >= TOTAL || freq > TOTAL - start || last.is_some_and(|prev| b <= prev)
        {
            return Err(bad("invalid ANS interval"));
        }
        last = Some(b);
        // [symbol:8 | frequency:12 | slot - start:12]
        let entry = (u32::from(b) << 24) | (freq << SCALE);
        for (i, slot) in slots[start as usize..(start + freq) as usize]
            .iter_mut()
            .enumerate()
        {
            *slot = entry | i as u32;
        }
        start += freq;
    }
    if start != TOTAL {
        return Err(bad("incomplete ANS histogram"));
    }
    let mut states = [0; LANES];
    for x in &mut states {
        *x = src.u32()?;
        if !(BASE..BASE << 16).contains(x) {
            return Err(bad("invalid ANS state"));
        }
    }
    let (blocks, tail) = dst.as_chunks_mut::<LANES>();
    let mut decode = |block: &mut [u8]| -> Result<()> {
        for (x, b) in states.iter_mut().zip(&mut *block) {
            let slot = slots[(*x & (TOTAL - 1)) as usize];
            *b = (slot >> 24) as u8;
            *x = (*x >> SCALE) * ((slot >> SCALE) & (TOTAL - 1)) + (slot & (TOTAL - 1));
        }
        for x in &mut states[..block.len()] {
            if *x < BASE {
                *x = (*x << 16) | u32::from(src.u16()?);
            }
        }
        Ok(())
    };
    for block in blocks {
        decode(block)?;
    }
    decode(tail)?;
    if states != [BASE; LANES] {
        return Err(bad("bad ANS terminal state"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_words_and_partial_block() {
        let pixels: Vec<_> = (0..67)
            .map(|i| ((i * 7 + i / 3 + i / 7) % 3) as u8)
            .collect();
        let golden = [
            2, 0, 192, 10, 1, 128, 11, 2, 192, 10, 3, 95, 49, 16, 4, 31, 216, 185, 3, 121, 92, 42,
            1, 87, 231, 30, 76, 64, 252, 192, 33, 128, 83, 128,
        ];
        let mut stream = Vec::new();
        encode(&pixels, &mut stream);
        assert_eq!(stream, golden);
        let mut decoded = [0; 67];
        let mut src = Cursor::new(&golden);
        decode(&mut src, &mut decoded).unwrap();
        src.finish().unwrap();
        assert_eq!(pixels, decoded);
        for end in 0..golden.len() {
            assert!(decode(&mut Cursor::new(&golden[..end]), &mut decoded).is_err());
        }
        for lane in 0..LANES {
            let mut bad = golden;
            bad[10 + lane * 4] |= 0x80;
            assert!(decode(&mut Cursor::new(&bad), &mut decoded).is_err());
        }
    }

    #[test]
    fn reciprocal_matches_division_at_renormalization_boundaries() {
        for freq in 1..TOTAL {
            let interval = Interval::new(0, freq);
            let limit = freq << 19;
            for x in [BASE, limit - 1, limit, limit + 1, (BASE << 16) - 1] {
                let mut words = Vec::new();
                let next = interval.put(x, &mut words);
                let normalized = if x >= limit { x >> 16 } else { x };
                assert_eq!(next, (normalized / freq) * TOTAL + normalized % freq);
                assert_eq!(words.len(), 2 * usize::from(x >= limit));
            }
        }
    }

    #[test]
    fn full_alphabet_and_singleton() {
        for data in [(0..=255).collect::<Vec<_>>(), vec![81; 50000]] {
            let mut stream = vec![];
            encode(&data, &mut stream);
            let mut decoded = vec![0; data.len()];
            let mut src = Cursor::new(&stream);
            decode(&mut src, &mut decoded).unwrap();
            src.finish().unwrap();
            assert_eq!(decoded, data);
            stream[2] = 0;
            assert!(decode(&mut Cursor::new(&stream), &mut decoded).is_err());
        }
    }
}
