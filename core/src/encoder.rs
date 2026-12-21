//! Frame analysis, bounded strip jobs and transactional reference publication.
use crate::{
    atlas, motion, strip, target_crc, warp,
    wire::{bad, Manifest},
    workers, Result, Size, STRIP,
};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub motion: bool,
    pub anchor: bool,
    pub gradient: bool,
    pub palette: bool,
    pub columns: bool,
    pub warp: bool,
    pub level: u32,
    /// Upper bound on strip jobs executed at once, including the caller.
    pub workers: usize,
    /// Force every strip to stop reading the preceding tick at this interval.
    /// Zero disables periodic repair. Tick 1 is always self contained.
    pub refresh: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            motion: true,
            anchor: true,
            gradient: true,
            palette: true,
            columns: true,
            warp: true,
            level: 1,
            workers: 1,
            refresh: 0,
        }
    }
}

pub struct Encoder {
    size: Size,
    options: Options,
    tick: u32,
    anchor: Vec<u8>,
    prev: Vec<u8>,
    search: motion::Search,
    pool: workers::Pool<strip::Pack>,
    sparse: bool,
    atlas: Option<atlas::Atlas>,
}

/// Diagnostic wall times, not CPU utilization. `body_sum` and `crc_sum`
/// include overlapping strip work and must not be added to `strips`.
#[derive(Debug, Default)]
pub struct EncodeTiming {
    pub detect: Duration,
    pub motion: Duration,
    pub warp: Duration,
    pub strips: Duration,
    pub body_sum: Duration,
    pub crc_sum: Duration,
    pub commit: Duration,
    pub active: usize,
    pub dominant_scroll: bool,
}

/// Complete damage against the last committed lossless source. Each marked
/// strip is encoded. A vertical hint is never authoritative.
#[derive(Clone, Copy, Debug)]
pub struct Damage {
    pub strips: u32,
    pub dy: i16,
}

impl Encoder {
    pub fn new(size: Size, options: Options) -> Self {
        Self {
            size,
            options,
            tick: 0,
            anchor: Vec::new(),
            prev: Vec::new(),
            search: motion::Search::default(),
            pool: workers::Pool::default(),
            sparse: false,
            atlas: None,
        }
    }

    /// Start at local tick 1 from an independently delivered exact RGB
    /// reference. The enclosing protocol must establish the same decoder seed.
    pub fn from_seed(size: Size, options: Options, rgb: &[u8]) -> Result<Self> {
        if rgb.len() != size.bytes() {
            return Err(bad("invalid reference size"));
        }
        let mut encoder = Self::new(size, options);
        encoder.commit(rgb, size.mask())?;
        encoder.tick = 1;
        Ok(encoder)
    }

    pub fn reference(&self) -> Option<&[u8]> {
        (self.tick != 0).then_some(&self.prev)
    }

    /// Most recent committed previous-frame translation, in source pixels.
    /// Only a prediction for a producer's next exact comparison.
    pub fn motion_hint(&self) -> Option<(i16, i16)> {
        self.search.hint()
    }

    /// If the initial picture was not delivered, disable its use until the
    /// next stream. Pass size.mask() as repair to the next encode call.
    pub fn abandon_anchor(&mut self) {
        self.options.anchor = false;
        self.anchor = Vec::new();
        self.atlas = None;
    }

    /// `repair` is a bitmask of strips that may not depend on the previous tick.
    /// For loss feedback, use the receiver's missing mask, or schedule a full
    /// refresh without feedback. Anchor references require a known good tick 1.
    pub fn encode(&mut self, rgb: &[u8], repair: u32) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.encode_into(rgb, repair, &mut out)?;
        Ok(out)
    }

    /// Replace the contents of a reusable packet buffer.
    pub fn encode_into(&mut self, rgb: &[u8], repair: u32, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        self.encode_inner::<false>(
            rgb,
            repair,
            None,
            usize::MAX,
            out,
            &mut EncodeTiming::default(),
        )?;
        Ok(())
    }

    /// For a producer that has already compared **every** RGB pixel (e.g.
    /// the GPU tile pass). Unmarked strips are inherited. Do not pass
    /// untrusted rectangles, hashes, or damage relative to a skipped frame.
    pub fn encode_damage(&mut self, rgb: &[u8], damage: Damage) -> Result<Vec<u8>> {
        self.try_encode(rgb, Some(damage), usize::MAX)
            .map(Option::unwrap)
    }

    /// A tentative update. `None` means over budget: no advance of the
    /// reference, anchor, motion history or local tick. As in `encode_damage`,
    /// an optional mask must be exact against this encoder's reference.
    pub fn try_encode(
        &mut self,
        rgb: &[u8],
        damage: Option<Damage>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        let admitted = self.try_encode_into(rgb, damage, max_bytes, &mut out)?;
        Ok(admitted.then_some(out))
    }

    /// Append a tentative packet directly to an outer record. `max_bytes`
    /// excludes any existing prefix. Rejection or error preserves that prefix.
    pub fn try_encode_into(
        &mut self,
        rgb: &[u8],
        damage: Option<Damage>,
        max_bytes: usize,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let prefix = out.len();
        let result = self.encode_inner::<false>(
            rgb,
            0,
            damage,
            max_bytes,
            out,
            &mut EncodeTiming::default(),
        );
        if !matches!(result, Ok(true)) {
            out.truncate(prefix);
        }
        result
    }

    pub fn encode_profiled(&mut self, rgb: &[u8], repair: u32) -> Result<(Vec<u8>, EncodeTiming)> {
        let mut timing = EncodeTiming::default();
        let mut data = Vec::new();
        self.encode_inner::<true>(rgb, repair, None, usize::MAX, &mut data, &mut timing)?;
        Ok((data, timing))
    }

    /// Exact comparison for callers that need to decide HOLD before encoding.
    /// Reuse the result only with this input and this committed reference.
    pub fn compare(&mut self, rgb: &[u8]) -> Result<Damage> {
        if rgb.len() != self.size.bytes() || !(1..=8).contains(&self.options.workers) {
            return Err(bad("invalid comparison input"));
        }
        let strips = if self.tick == 0 {
            self.size.mask()
        } else {
            self.changes(rgb, 0)?
        };
        Ok(Damage { strips, dy: 0 })
    }

    fn changes(&mut self, rgb: &[u8], repair: u32) -> Result<u32> {
        let size = self.size;
        let workers = self.options.workers.min(size.strips());
        if repair == size.mask() {
            return Ok(repair);
        }
        let changed = |i: usize| -> u32 {
            let bit = 1u32 << i;
            if repair & bit != 0 {
                return bit;
            }
            let r = size.range(i);
            if self.prev[r.clone()] == rgb[r] {
                0
            } else {
                bit
            }
        };
        // Sparse edits have the most expensive negative comparisons. Predict
        // *cost* from the previous mask, never which strips are unchanged.
        if self.sparse && workers > 1 && size.bytes() >= 2 * 1024 * 1024 {
            let mut tasks = [(0usize, 0u32); u32::BITS as usize];
            let tasks = &mut tasks[..size.strips()];
            for (i, task) in tasks.iter_mut().enumerate() {
                task.0 = i;
            }
            self.pool.run(tasks, workers, |(i, m), _| {
                *m = changed(*i);
                Ok(())
            })?;
            Ok(tasks.iter().fold(0, |mask, t| mask | t.1))
        } else {
            Ok((0..size.strips()).fold(0, |mask, i| mask | changed(i)))
        }
    }

    fn commit(&mut self, rgb: &[u8], mask: u32) -> Result<()> {
        let workers = self.options.workers.min(self.size.strips());
        let stride = self.size.width() * 3 * STRIP;
        let count = mask.count_ones() as usize;
        if self.tick == 0 {
            if self.options.anchor {
                self.anchor.extend_from_slice(rgb);
            }
            self.prev.extend_from_slice(rgb);
        } else if workers > 1 && count >= 4 && count * stride >= 2 * 1024 * 1024 {
            // All readers of the previous reference have left the scope.
            let mut chunks: Vec<_> = self
                .prev
                .chunks_mut(stride)
                .zip(rgb.chunks(stride))
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, v)| v)
                .collect();
            self.pool.run(&mut chunks, workers, |(dst, src), _| {
                dst.copy_from_slice(src);
                Ok(())
            })?;
        } else {
            for i in 0..self.size.strips() {
                if mask & (1 << i) != 0 {
                    let r = self.size.range(i);
                    self.prev[r.clone()].copy_from_slice(&rgb[r]);
                }
            }
        }
        self.sparse = count * 2 < self.size.strips();
        Ok(())
    }

    fn motion(
        &mut self,
        rgb: &[u8],
        mask: u32,
        repair: u32,
        hint: i16,
    ) -> (Vec<motion::Vector>, bool) {
        if !self.options.motion || self.tick == 0 {
            return (Vec::new(), false);
        }
        let (mut vectors, scroll) = if mask & !repair != 0 {
            self.search
                .estimate(self.size, rgb, &self.prev, true, hint, mask)
        } else {
            (Vec::new(), false)
        };
        if self.options.anchor && repair != 0 {
            vectors.truncate(2);
            let (stable, _) =
                self.search
                    .estimate(self.size, rgb, &self.anchor, false, 0, self.size.mask());
            vectors.extend(
                stable
                    .into_iter()
                    .take(4 - vectors.len())
                    .map(|v| motion::Vector { anchor: true, ..v }),
            );
        }
        (vectors, scroll)
    }

    fn encode_inner<const TRACE: bool>(
        &mut self,
        rgb: &[u8],
        mut repair: u32,
        damage: Option<Damage>,
        limit: usize,
        packet: &mut Vec<u8>,
        timing: &mut EncodeTiming,
    ) -> Result<bool> {
        let mut clock = TRACE.then(Instant::now);
        let mut lap = || {
            let now = Instant::now();
            now - clock.replace(now).unwrap()
        };
        if rgb.len() != self.size.bytes()
            || (repair | damage.map_or(0, |d| d.strips)) & !self.size.mask() != 0
            || self.options.level > 9
            || !(1..=8).contains(&self.options.workers)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid frame or settings",
            ));
        }
        let tick = self
            .tick
            .checked_add(1)
            .ok_or_else(|| bad("start new stream"))?;
        if tick == 1 || (self.options.refresh != 0 && (tick - 1) % self.options.refresh == 0) {
            repair = self.size.mask();
        }
        let mask = match damage {
            Some(d) => {
                debug_assert!((0..self.size.strips()).all(|i| {
                    (d.strips | repair) & (1 << i) != 0
                        || self.prev[self.size.range(i)] == rgb[self.size.range(i)]
                }));
                d.strips | repair
            }
            None => self.changes(rgb, repair)?,
        };
        // At least ten bytes of manifest plus length, CRC and tag per record.
        if limit < 10 + 6 * mask.count_ones() as usize {
            return Ok(false);
        }
        if TRACE {
            timing.detect = lap();
        }
        let (vectors, scroll) = self.motion(rgb, mask, repair, damage.map_or(0, |d| d.dy));
        // The lazy index depends solely on the immutable published anchor.
        // Even a rejected trial can retain it without advancing any reference.
        let atlas = if scroll && self.options.anchor && repair == 0 {
            Some(
                &*self
                    .atlas
                    .get_or_insert_with(|| atlas::Atlas::new(self.size, &self.anchor)),
            )
        } else {
            None
        };
        if TRACE {
            timing.motion = lap();
            timing.dominant_scroll = scroll;
        }

        let warp = if self.options.motion
            && self.options.warp
            && vectors.is_empty()
            && repair == 0
            && mask.count_ones() as usize * 2 >= self.size.strips()
        {
            warp::fit(self.size, rgb, &self.prev)
        } else {
            None
        };
        if TRACE {
            timing.warp = lap();
        }
        let prefix = packet.len();
        let manifest = Manifest {
            tick,
            mask,
            vectors,
        };
        packet.reserve(32);
        let manifest_crc = manifest.write(self.size, packet);
        let vectors = &manifest.vectors;
        let used = AtomicUsize::new(packet.len() - prefix);
        let mut active = Vec::with_capacity(mask.count_ones() as usize);
        for i in 0..self.size.strips() {
            if mask & (1 << i) != 0 {
                active.push((i, None, Duration::ZERO, Duration::ZERO));
            }
        }
        // The uncovered edge is usually the only expensive strip in a
        // scroll. Start it first instead of serializing it behind two waves
        // of almost empty copy programs. Restore canonical order after join.
        let bottom_first = scroll && vectors[0].dy > 0;
        if bottom_first {
            active.reverse();
        }
        self.pool.run(
            &mut active,
            self.options.workers.min(self.size.strips()),
            |(idx, record, body_time, crc_time), lane| {
                // Jobs already in flight may finish. The counter is only
                // for cancellation; the pool join precedes the final check.
                if limit != usize::MAX && used.load(Ordering::Relaxed) > limit {
                    return Ok(());
                }
                let start = TRACE.then(Instant::now);
                let i = *idx;
                let refs = strip::Refs {
                    size: self.size,
                    vectors,
                    warp,
                    avoid: repair,
                    prev: (repair & (1 << i) == 0).then_some(&self.prev),
                    anchor: (tick > 1 && self.options.anchor).then_some(&self.anchor),
                };
                let input = &rgb[self.size.range(i)];
                let body = strip::encode(input, i, refs, self.options, lane, atlas)?;
                let bytes = body.record_len();
                if used.fetch_add(bytes, Ordering::Relaxed) + bytes > limit {
                    return Ok(());
                }
                let encoded = TRACE.then(Instant::now);
                *record = Some((body, target_crc(manifest_crc, i, input)));
                if TRACE {
                    *body_time = encoded.unwrap() - start.unwrap();
                    *crc_time = encoded.unwrap().elapsed();
                }
                Ok(())
            },
        )?;
        let bytes = used.into_inner();
        if bytes > limit {
            return Ok(false);
        }
        if bottom_first {
            active.reverse();
        }
        if TRACE {
            timing.strips = lap();
            timing.active = active.len();
        }
        // Leave room for an enclosing record's checksum without reallocating.
        packet.reserve(prefix + bytes - packet.len() + 4);
        for (_, record, body_time, crc_time) in active {
            if TRACE {
                timing.body_sum += body_time;
                timing.crc_sum += crc_time;
            }
            let (body, crc) = record.unwrap();
            body.write(packet, crc);
        }
        debug_assert_eq!(packet.len() - prefix, bytes);
        self.commit(rgb, mask)?;
        self.search.commit(manifest.vectors, scroll);
        self.tick = tick;
        if TRACE {
            timing.commit = lap();
        }
        Ok(true)
    }
}
