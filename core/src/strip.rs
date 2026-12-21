use crate::{
    atlas, gradient,
    motion::Vector,
    palette, warp,
    wire::{bad, var, Cursor},
    Options, Region, Result, Size, STRIP,
};
use flate2::{write::DeflateEncoder, Compression, Decompress, FlushDecompress, Status};
use std::borrow::Cow;
use std::io::Write;

#[derive(Clone, Copy)]
pub struct Refs<'a> {
    pub size: Size,
    pub vectors: &'a [Vector],
    pub prev: Option<&'a [u8]>,
    pub anchor: Option<&'a [u8]>,
    pub avoid: u32,
    pub warp: Option<warp::Warp>,
}

const RAW: u8 = 0;
const SOLID: u8 = 1;
const PULL: u8 = 2;
const SAME_ANCHOR: u8 = 3;
const GRADIENT: u8 = 4;
const PALETTE: u8 = 5;
const TEMPORAL: u8 = 6;
const COLUMNS: u8 = 7;
const WARP: u8 = 8;
const ATLAS: u8 = 9;
const SCROLL: u8 = 10;
const DEFLATE: u8 = 0x80;

fn stable(refs: Refs<'_>, code: usize) -> bool {
    code == 2 || (code >= 3 && refs.vectors.get(code - 3).is_some_and(|v| v.anchor))
}

// Locate a same-row interval in one of the immutable source pictures.
// Codes 1 and 2 are stationary; 3..6 use the packet motion dictionary.
fn source(refs: Refs<'_>, code: usize, x: usize, y: usize) -> Option<(usize, usize, usize)> {
    let (sx, sy) = if code < 3 {
        (x, y)
    } else {
        let v = refs.vectors.get(code - 3)?;
        (
            x.checked_add_signed(v.dx as isize)?,
            y.checked_add_signed(v.dy as isize)?,
        )
    };
    let Size { w, h } = refs.size;
    if sx >= w || sy >= h {
        return None;
    }
    Some(((sy * w + sx) * 3, (w - sx).min(w - x), sy / STRIP))
}

pub(crate) fn prefix(a: &[u8], b: &[u8]) -> usize {
    let mut i = 0;
    // Most losing candidates differ in the first pixel or two. Use
    // little-endian XOR to find the exact first different RGB triplet.
    let diff = |a: &[u8], b: &[u8]| {
        u64::from_le_bytes(a[..8].try_into().unwrap())
            ^ u64::from_le_bytes(b[..8].try_into().unwrap())
    };
    if a.len() >= 8 {
        let d = diff(a, b);
        if d != 0 {
            return d.trailing_zeros() as usize / 24;
        }
    }
    while i + 32 <= a.len() && a[i..i + 32] == b[i..i + 32] {
        i += 32;
    }
    while i + 8 <= a.len() {
        let d = diff(&a[i..], &b[i..]);
        if d != 0 {
            return (i + d.trailing_zeros() as usize / 8) / 3;
        }
        i += 8;
    }
    while i < a.len() && a[i] == b[i] {
        i += 1;
    }
    i / 3
}

fn emit_literal(program: &mut Vec<u8>, bytes: &[u8]) {
    if !bytes.is_empty() {
        var(program, (bytes.len() / 3 - 1) << 3);
        program.extend(bytes);
    }
}

impl<'a> Refs<'a> {
    // A translated strip spans at most two source strips. Use the same
    // clipping and dependency mask for matching, repair and reconstruction.
    fn scroll(self, index: usize) -> Option<(&'a [u8], u32)> {
        let v = self.vectors.first()?;
        if v.anchor || v.dx != 0 || v.dy == 0 {
            return None;
        }
        let y = (index * STRIP).checked_add_signed(isize::from(v.dy))?;
        let p = y * self.size.w * 3;
        let bytes = self.prev?.get(p..p + self.size.range(index).len())?;
        let last = y + bytes.len() / (self.size.w * 3) - 1;
        Some((bytes, (1 << (y / STRIP)) | (1 << (last / STRIP))))
    }

    #[inline]
    fn candidate(self, code: usize, x: usize, y: usize) -> Option<&'a [u8]> {
        let anchor = stable(self, code);
        let image = if anchor { self.anchor? } else { self.prev? };
        let (p, width, strip) = source(self, code, x, y)?;
        if !anchor && self.avoid & (1 << strip) != 0 {
            return None;
        }
        Some(&image[p..p + width * 3])
    }
}

fn pull(input: &[u8], index: usize, refs: Refs<'_>, program: &mut Vec<u8>) -> atlas::Band {
    let w = refs.size.w;
    let mut band = atlas::Band::default();
    program.clear();
    for (row, line) in input.chunks_exact(w * 3).enumerate() {
        let row_start = program.len();
        let y = STRIP * index + row;
        // Most rows in a pointer or glyph update have not moved. A single
        // whole-line comparison is cheaper than the general prefix search.
        let p = y * w * 3;
        if refs.avoid & (1 << index) == 0
            && refs
                .prev
                .is_some_and(|prev| line == &prev[p..p + line.len()])
        {
            var(program, ((w - 1) << 3) | 1);
            continue;
        }
        let (mut start, mut x) = (0, 0);
        while x < w {
            let mut best = (0, 0);
            for code in 1..=2 + refs.vectors.len() {
                let Some(bytes) = refs.candidate(code, x, y) else {
                    continue;
                };
                if bytes.len() <= 3 * best.0 {
                    continue;
                }
                let target = &line[3 * x..][..bytes.len()];
                let n = if code == 3 && x == 0 && target == bytes {
                    bytes.len() / 3
                } else {
                    prefix(target, bytes)
                };
                if n > best.0 {
                    best = (n, code);
                }
                if n == w - x {
                    break;
                }
            }
            if best.0 >= 3 || (x == start && best.0 == w - x) {
                emit_literal(program, &line[3 * start..3 * x]);
                var(program, ((best.0 - 1) << 3) | best.1);
                x += best.0;
                start = x;
            } else {
                x += 1;
            }
        }
        emit_literal(program, &line[3 * start..]);
        band.observe(row, row_start, program.len(), w);
        if program.len() > input.len() {
            break;
        }
    }
    band
}

// A fixed stride of N/128 would sample the *same column* in every
// 128-row strip. Jitter within strata without depending on a random seed.
fn probe(i: usize, count: usize) -> usize {
    let frac = (i * 157 + 73) & 255;
    ((256 * i + frac) as u64 * count as u64 / (256 * 128)) as usize
}

fn useful(input: &[u8], index: usize, refs: Refs<'_>) -> bool {
    if refs.prev.is_none() && refs.anchor.is_none() {
        return false;
    }
    let w = refs.size.w;
    let mut matches = 0;
    for sample in 0..128 {
        let a = probe(sample, input.len() / 3);
        let x = a % w;
        let y = index * STRIP + a / w;
        for code in 1..=2 + refs.vectors.len() {
            if let Some(bytes) = refs.candidate(code, x, y) {
                let len = bytes.len().min(9);
                if bytes[..len] == input[a * 3..a * 3 + len] {
                    matches += 1;
                    if matches >= 8 {
                        return true;
                    }
                    break;
                }
            }
        }
    }
    false
}

#[derive(Default)]
pub(crate) struct Pack {
    program: Vec<u8>,
    atlas: Vec<u8>,
    deflate: Option<DeflateEncoder<Vec<u8>>>,
}

/// Keep the mode separate so raw pixels can be borrowed right up to the
/// final packet write, and compressed streams need no prefix allocation.
pub struct Body<'a> {
    tag: u8,
    data: Cow<'a, [u8]>,
}

impl<'a> Body<'a> {
    fn new(tag: u8, data: impl Into<Cow<'a, [u8]>>) -> Self {
        Self {
            tag,
            data: data.into(),
        }
    }

    fn len(&self) -> usize {
        1 + self.data.len()
    }

    pub fn record_len(&self) -> usize {
        self.len() + 4 + self.len().ilog2() as usize / 7 + 1
    }

    pub fn write(&self, packet: &mut Vec<u8>, crc: u32) {
        var(packet, self.len());
        packet.extend(crc.to_be_bytes());
        packet.push(self.tag);
        packet.extend_from_slice(&self.data);
    }
}

fn packed<'a>(
    mode: u8,
    data: impl Into<Cow<'a, [u8]>>,
    level: u32,
    cache: &mut Option<DeflateEncoder<Vec<u8>>>,
) -> Result<Body<'a>> {
    let data = data.into();
    if level != 0 && data.len() >= 32 {
        // Level is fixed for the lifetime of the encoder. Finish each
        // independent member before recycling the allocation, never a dictionary.
        let mut encoder = cache
            .take()
            .unwrap_or_else(|| DeflateEncoder::new(Vec::new(), Compression::new(level)));
        encoder.write_all(&data)?;
        let compressed = encoder.reset(Vec::new())?;
        *cache = Some(encoder);
        if compressed.len() < data.len() {
            return Ok(Body::new(mode | DEFLATE, compressed));
        }
    }
    Ok(Body::new(mode, data))
}

pub fn encode<'a>(
    input: &'a [u8],
    i: usize,
    refs: Refs<'_>,
    opts: Options,
    lane: &mut Pack,
    atlas: Option<&atlas::Atlas>,
) -> Result<Body<'a>> {
    if refs.anchor.is_some_and(|a| a[refs.size.range(i)] == *input) {
        return Ok(Body::new(SAME_ANCHOR, &[]));
    }
    if input[3..] == input[..input.len() - 3] {
        return Ok(Body::new(SOLID, &input[..3]));
    }
    if let Some((pixels, mask)) = refs.scroll(i) {
        if refs.avoid & mask == 0 && pixels == input {
            return Ok(Body::new(SCROLL, &[]));
        }
    }
    if let (Some(m), Some(prev)) = (refs.warp, refs.prev) {
        if let Some(data) = warp::encode(refs.size, i, m, prev, input)? {
            return Ok(Body::new(WARP, data));
        }
    }
    let mut candidate = None;
    if useful(input, i, refs) {
        let band = pull(input, i, refs, &mut lane.program);
        if lane.program.len() <= input.len() {
            let mut body = packed(PULL, &lane.program, opts.level, &mut lane.deflate)?;
            if let (Some(index), Some(anchor)) = (atlas, refs.anchor) {
                if band.encode(
                    index,
                    anchor,
                    refs.size.w,
                    input,
                    &lane.program,
                    &mut lane.atlas,
                ) {
                    let alt = packed(ATLAS, &lane.atlas, opts.level, &mut lane.deflate)?;
                    if alt.len() < body.len() {
                        body = alt;
                    }
                }
            }
            // A plain program still borrows reusable worker scratch.
            let body = Body::new(body.tag, body.data.into_owned());
            if !opts.gradient || body.len() < input.len() / 6 {
                return Ok(body);
            }
            candidate = Some(body);
        }
    }
    // Sparse exact-pixel changes favour the pull program. Otherwise estimate
    // whether this is a flat, continuous-tone or high-entropy region.
    if (opts.gradient || opts.palette) && input.len() >= 2048 {
        let mut flat = 0;
        let mut smooth = 0;
        let mut close = 0;
        let previous = refs.prev.map(|a| &a[refs.size.range(i)]);
        for i in 0..128 {
            let p = probe(i, input.len() / 3 - 1) * 3;
            let delta: u16 = (0..3)
                .map(|c| input[p + c].abs_diff(input[p + c + 3]) as u16)
                .sum();
            flat += usize::from(delta == 0);
            smooth += usize::from(delta <= 64);
            if previous.is_some_and(|a| (0..3).all(|c| a[p + c].abs_diff(input[p + c]) <= 2)) {
                close += 1;
            }
        }
        if opts.gradient && close >= 48 && flat < 100 {
            let data = gradient::encode(input, refs.size.w * 3, previous, &mut lane.program);
            if data.len() < input.len()
                && candidate.as_ref().is_none_or(|c| data.len() + 1 < c.len())
            {
                return Ok(Body::new(TEMPORAL, data));
            }
        }
        if let Some(body) = candidate {
            return Ok(body);
        }
        if opts.gradient && smooth < 24 && flat < 4 {
            return Ok(Body::new(RAW, input));
        }
        if opts.palette && flat >= 64 {
            if let Some((vertical, table)) = palette::encode(input, refs.size.w, opts.columns) {
                return packed(
                    if vertical { COLUMNS } else { PALETTE },
                    table,
                    opts.level,
                    &mut lane.deflate,
                );
            }
        }
        if opts.gradient && flat < 64 {
            let values = gradient::encode(input, refs.size.w * 3, None, &mut lane.program);
            if values.len() < input.len() {
                return Ok(Body::new(GRADIENT, values));
            }
        }
    }
    if let Some(body) = candidate {
        return Ok(body);
    }
    packed(RAW, input, opts.level, &mut lane.deflate)
}

#[derive(Default)]
pub(crate) struct Unpack {
    out: Vec<u8>,
    inflate: Option<Decompress>,
    pub damage: Option<Region>,
}

impl Unpack {
    fn inflate(&mut self, bytes: &[u8], limit: usize) -> Result<&[u8]> {
        let d = self.inflate.get_or_insert_with(|| Decompress::new(false));
        d.reset(false);
        if self.out.len() <= limit {
            self.out.resize(limit + 1, 0);
        }
        let status = d
            .decompress(bytes, &mut self.out[..=limit], FlushDecompress::Finish)
            .map_err(|_| bad("bad deflate stream"))?;
        if status != Status::StreamEnd
            || d.total_in() != bytes.len() as u64
            || d.total_out() > limit as u64
        {
            return Err(bad("incomplete, oversized or trailing deflate data"));
        }
        Ok(&self.out[..d.total_out() as usize])
    }
}

pub fn decode(
    body: &[u8],
    i: usize,
    refs: Refs<'_>,
    previous: u32,
    anchor: u32,
    dst: &mut [u8],
    lane: &mut Unpack,
) -> Result<bool> {
    let (&tag, data) = body.split_first().ok_or_else(|| bad("empty strip"))?;
    lane.damage = Some(Region::strip(refs.size, i));
    if data.len() > dst.len() {
        return Err(bad("oversized strip"));
    }
    // These modes forbid DEFLATE, so the inflater's output buffer is free
    // for the three planes. Missing history still requires full syntax checks.
    if matches!(tag, GRADIENT | TEMPORAL) {
        lane.out.resize(dst.len(), 0);
        let prev = if tag == TEMPORAL {
            if previous & (1 << i) == 0 {
                gradient::decode_planes(data, &mut lane.out)?;
                return Ok(false);
            }
            let image = refs.prev.ok_or_else(|| bad("missing preceding frame"))?;
            Some(&image[refs.size.range(i)])
        } else {
            None
        };
        gradient::decode(data, refs.size.w * 3, dst, prev, &mut lane.out)?;
        return Ok(true);
    }
    let data = if tag & DEFLATE != 0 {
        lane.inflate(data, dst.len())?
    } else {
        data
    };
    let mode = tag & !DEFLATE;
    match mode {
        RAW if data.len() == dst.len() => dst.copy_from_slice(data),
        SCROLL if tag == SCROLL && data.is_empty() => {
            let (pixels, mask) = refs.scroll(i).ok_or_else(|| bad("invalid scroll source"))?;
            if mask & !previous != 0 {
                return Ok(false);
            }
            dst.copy_from_slice(pixels);
        }
        WARP if tag == WARP => {
            return warp::decode(
                refs.size,
                i,
                data,
                refs.prev.ok_or_else(|| bad("missing image"))?,
                previous,
                dst,
            )
        }
        PALETTE | COLUMNS => palette::decode(data, dst, refs.size.w, mode == COLUMNS)?,
        SOLID if data.len() == 3 => {
            for pixel in dst.as_chunks_mut::<3>().0 {
                pixel.copy_from_slice(data);
            }
        }
        SAME_ANCHOR if data.is_empty() => {
            if anchor & (1 << i) == 0 {
                return Ok(false);
            }
            dst.copy_from_slice(
                &refs.anchor.ok_or_else(|| bad("missing anchor"))?[refs.size.range(i)],
            );
        }
        PULL | ATLAS => {
            let mut src = Cursor::new(data);
            let (band, mut ok) = if mode == ATLAS {
                atlas::decode(&mut src, dst, refs.size, refs.anchor, anchor)?
            } else {
                (0..0, true)
            };
            let mut damage = (!band.is_empty()).then_some(Region {
                top: i * STRIP + band.start,
                bottom: i * STRIP + band.end,
                ..Region::full(refs.size)
            });
            for (row, line) in dst.chunks_exact_mut(3 * refs.size.w).enumerate() {
                if band.contains(&row) {
                    continue;
                }
                let mut x = 0;
                while x < refs.size.w {
                    let op = src.var()?;
                    let code = op & 7;
                    let n = (op >> 3) + 1;
                    if n > refs.size.w - x {
                        return Err(bad("pull crosses row"));
                    }
                    // Code 1 is an exact same-position copy from the
                    // previous display. All other operations may change it.
                    if code != 1 {
                        Region::include(&mut damage, x, i * STRIP + row, n);
                    }
                    let out = &mut line[3 * x..3 * (x + n)];
                    if code == 0 {
                        out.copy_from_slice(src.take(n * 3)?);
                    } else {
                        let (p, max, si) = source(refs, code, x, i * STRIP + row)
                            .ok_or_else(|| bad("bad source"))?;
                        if n > max {
                            return Err(bad("pull source crosses row"));
                        }
                        let (valid, image) = if stable(refs, code) {
                            (anchor, refs.anchor)
                        } else {
                            (previous, refs.prev)
                        };
                        if valid & (1 << si) == 0 {
                            ok = false;
                        } else {
                            out.copy_from_slice(
                                &image.ok_or_else(|| bad("missing reference"))?[p..p + 3 * n],
                            );
                        }
                    }
                    x += n;
                }
            }
            src.finish()?;
            lane.damage = damage;
            return Ok(ok);
        }
        _ => return Err(bad("invalid strip mode or length")),
    }
    Ok(true)
}
