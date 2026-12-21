//! Decode into scratch first. Only a validated packet can update the display.
use crate::{
    strip, target_crc,
    wire::{bad, Cursor, Manifest},
    workers, Region, Result, Size, STRIP,
};

pub struct Decoder {
    size: Size,
    tick: u32,
    display: Vec<u8>,
    scratch: Vec<u8>,
    anchor: Vec<u8>,
    anchor_valid: u32,
    valid: u32,
    workers: usize,
    pool: workers::Pool<strip::Unpack>,
    updated: Vec<Region>,
    motion: Option<(i16, i16)>,
}

impl Decoder {
    /// Paired with `Encoder::from_seed`. Never use an approximate video
    /// reconstruction or an unverified partial picture here.
    pub fn from_seed(size: Size, rgb: Vec<u8>) -> Result<Self> {
        if rgb.len() != size.bytes() {
            return Err(bad("invalid reference size"));
        }
        let mut decoder = Self::with_display(size, rgb);
        decoder.tick = 1;
        decoder.valid = size.mask();
        decoder.save_anchor();
        decoder.updated.push(Region::full(size));
        Ok(decoder)
    }

    pub fn new(size: Size) -> Self {
        Self::with_display(size, vec![0; size.bytes()])
    }

    fn with_display(size: Size, display: Vec<u8>) -> Self {
        Self {
            size,
            tick: 0,
            display,
            scratch: vec![0; size.bytes()],
            anchor: Vec::new(),
            anchor_valid: 0,
            valid: 0,
            workers: 1,
            pool: workers::Pool::default(),
            updated: Vec::new(),
            motion: None,
        }
    }

    fn save_anchor(&mut self) {
        self.anchor.clone_from(&self.display);
        self.anchor_valid = self.valid;
    }

    pub fn set_workers(&mut self, n: usize) -> Result<()> {
        if !(1..=8).contains(&n) {
            return Err(bad("workers must be 1..8"));
        }
        if n != self.workers {
            self.pool = workers::Pool::default();
            self.workers = n;
        }
        Ok(())
    }
    pub fn display(&self) -> &[u8] {
        &self.display
    }
    /// Rectangles changed by the last successful decode relative to the
    /// preceding display. Failed packets do not replace this information.
    pub fn updated(&self) -> &[Region] {
        &self.updated
    }
    /// Optional previous display available at no extra copy after a back-buffer swap.
    /// `(dx, dy)` is only a hypothesis. Verify every pixel or send the complete
    /// damage instead. Never retain this reference across another decode.
    pub fn motion_reference(&self) -> Option<((i16, i16), &[u8])> {
        Some((self.motion?, &self.scratch))
    }
    pub fn tick(&self) -> u32 {
        self.tick
    }
    pub fn missing(&self) -> u32 {
        self.size.mask() & !self.valid
    }

    /// Decode an ordered presentation tick. `erased` simulates missing strip
    /// records, with an intact manifest. It is not a transport or FEC simulator.
    /// Missing pixels stay visible but are not eligible prediction references.
    /// A malformed packet never commits any part of the new state.
    pub fn decode(&mut self, packet: &[u8], erased: u32) -> Result<()> {
        if packet.len() > self.size.bytes() + 1024 {
            return Err(bad("oversized packet"));
        }
        let mut src = Cursor::new(packet);
        let (
            Manifest {
                tick,
                mask,
                vectors,
            },
            manifest_crc,
        ) = Manifest::read(self.size, &mut src)?;
        if tick <= self.tick || erased & !self.size.mask() != 0 {
            return Err(bad("invalid tick or erasure"));
        }
        let previous = if tick == self.tick + 1 { self.valid } else { 0 };
        let mut valid = previous & !mask;
        let refs = strip::Refs {
            size: self.size,
            vectors: &vectors,
            warp: None,
            avoid: 0,
            prev: Some(&self.display),
            anchor: (!self.anchor.is_empty()).then_some(&self.anchor),
        };
        let mut active = Vec::with_capacity((mask & !erased).count_ones() as usize);
        for (i, dst) in self.scratch.chunks_mut(STRIP * self.size.w * 3).enumerate() {
            if mask & (1 << i) == 0 {
                continue;
            }
            let len = src.var()?;
            let crc = src.u32()?;
            let body = src.take(len)?;
            if erased & (1 << i) != 0 {
                continue;
            }
            active.push((i, body, crc, dst, false, None));
        }
        src.finish()?;
        // Even a subsequently rejected decode can overwrite scratch. The
        // previous display and dirty regions stay valid, the blit hint does not.
        self.motion = None;
        self.pool.run(
            &mut active,
            self.workers.min(self.size.strips()),
            |(i, body, crc, dst, complete, damage), lane| {
                *complete = strip::decode(body, *i, refs, previous, self.anchor_valid, dst, lane)?;
                if tick == 1 && !*complete {
                    return Err(bad("first tick references history"));
                }
                if *complete && target_crc(manifest_crc, *i, dst) != *crc {
                    return Err(bad("strip checksum mismatch"));
                }
                *damage = lane.damage;
                Ok(())
            },
        )?;
        self.updated.clear();
        let mut untouched = self.size.w * self.size.h;
        for (i, _, _, _, complete, damage) in active {
            if complete {
                valid |= 1 << i;
                untouched -= self.size.range(i).len() / 3;
                if let Some(r) = damage {
                    r.append(&mut self.updated);
                }
            }
        }
        // CRC covers entire reconstructed strips, but sparse commits need
        // only copy possible changes. On a swap, incomplete and untouched
        // strips must still come from the old display, not stale scratch.
        if self.updated.iter().map(|r| r.pixels()).sum::<usize>() > untouched {
            std::mem::swap(&mut self.display, &mut self.scratch);
            self.motion = vectors
                .first()
                .filter(|v| {
                    !v.anchor
                        && (v.dx != 0 || v.dy != 0)
                        && usize::from(v.dx.unsigned_abs()) < self.size.w
                        && usize::from(v.dy.unsigned_abs()) < self.size.h
                })
                .map(|v| (v.dx, v.dy));
            for i in 0..self.size.strips() {
                if valid & mask & (1 << i) == 0 {
                    let r = self.size.range(i);
                    self.display[r.clone()].copy_from_slice(&self.scratch[r]);
                }
            }
        } else {
            for region in &self.updated {
                region.copy(self.size.w, &self.scratch, &mut self.display);
            }
        }
        self.valid = valid;
        self.tick = tick;
        if tick == 1 {
            self.save_anchor();
        }
        Ok(())
    }
}
