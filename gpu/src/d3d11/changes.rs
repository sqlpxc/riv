use super::{pixels::unpack, Device, Frame, Path};
use crate::regions::{plan, scroll, Rect, Shift};
use anyhow::{bail, ensure, Context, Result};
use riv_hybrid::{Damage, Features, Observation, RegionStatus, STRIP};
use std::slice;
use windows::{
    core::{s, PCSTR},
    Win32::Graphics::{Direct3D::Fxc::D3DCompile, Direct3D11::*},
};

const BLOCK: usize = 32 * 16 * 3;
const CAPACITY: usize = 192;

pub(super) struct Changes {
    tiles: ID3D11ComputeShader,
    probes: ID3D11ComputeShader,
    reduce: ID3D11ComputeShader,
    results: ID3D11Buffer,
    view: ID3D11UnorderedAccessView,
    staging: ID3D11Buffer,
    pixels: ID3D11Texture2D,
    motion: ID3D11Buffer,
    shift: Shift,
    pub damage: Damage,
    moves: Vec<Rect>,
    pub moved_pixels: usize,
    pub rects: Vec<Rect>,
    pub rgb: Vec<u8>,
    bins: usize,
    samples: usize,
    pub meta_bytes: usize,
    path: Path,
    recent_tiles: usize,
    blocks: Vec<(usize, usize)>,
    payload: Vec<u8>,
    pub extra_bytes: usize,
    pub crop: Option<(Rect, RegionStatus)>,
}

fn compile(d: &Device, name: PCSTR) -> Result<ID3D11ComputeShader> {
    let text = include_bytes!("changes.hlsl");
    let (mut code, mut errors, mut shader) = (None, None, None);
    // SAFETY: only compile our embedded shader; both blobs outlive the slices.
    unsafe {
        let status = D3DCompile(
            text.as_ptr().cast(),
            text.len(),
            None,
            None,
            None,
            name,
            s!("cs_5_0"),
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(err) = status {
            if let Some(e) = errors {
                let msg = slice::from_raw_parts(e.GetBufferPointer().cast(), e.GetBufferSize());
                bail!("HLSL: {}", String::from_utf8_lossy(msg));
            }
            return Err(err.into());
        }
        let code = code.context("missing shader code")?;
        let bytes = slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize());
        d.device
            .CreateComputeShader(bytes, None, Some(&mut shader))?;
    }
    shader.context("missing compute shader")
}

impl Changes {
    pub fn new(d: &Device, path: Path) -> Result<Self> {
        let packed = matches!(path, Path::PackedScroll | Path::Interactive);
        let (w, h) = (d.size.width(), d.size.height());
        let count = w.div_ceil(32) * h.div_ceil(16);
        let cols = w + 1 - w.min(4);
        let samples = cols.div_ceil(cols.div_ceil(64)) * h.div_ceil(h.div_ceil(36));
        let meta_bytes = 4 * (count + 8);
        let staging_bytes = meta_bytes + if packed { 4 + CAPACITY * BLOCK } else { 0 };
        let bins = staging_bytes / 4;
        let buffer_bytes = staging_bytes + 4 * 53 * samples.div_ceil(128);
        let mut motion = None;
        let mut results = None;
        let (mut view, mut staging, mut pixels) = (None, None, None);
        // SAFETY: fixed validated geometry; one 32-bit word per group plus
        // 53 words per group of 128 probes. Staging is never bound to CS.
        unsafe {
            d.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: 48,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut motion),
            )?;
            d.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: buffer_bytes as u32,
                    BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                    MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
                    StructureByteStride: 4,
                    ..Default::default()
                },
                None,
                Some(&mut results),
            )?;
            let results = results.context("no GPU mask")?;
            d.device
                .CreateUnorderedAccessView(&results, None, Some(&mut view))?;
            let view = view.context("no mask UAV")?;
            if packed {
                // Initialize unused DMA padding once. The reduction resets
                // the counter and the shader writes every byte of each slot.
                d.ctx.ClearUnorderedAccessViewUint(&view, &[0; 4]);
            }
            d.device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: staging_bytes as u32,
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut staging),
            )?;
            d.device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..d.desc()
                },
                None,
                Some(&mut pixels),
            )?;
            Ok(Self {
                tiles: compile(d, s!("tiles"))?,
                probes: compile(d, s!("probes"))?,
                reduce: compile(d, s!("reduce"))?,
                results,
                view,
                staging: staging.context("no mask staging")?,
                pixels: pixels.context("no BGRA staging")?,
                motion: motion.context("no shift constant")?,
                shift: Shift::default(),
                damage: Damage { strips: 0, dy: 0 },
                moves: Vec::new(),
                moved_pixels: 0,
                bins,
                samples,
                meta_bytes,
                path,
                recent_tiles: 0,
                blocks: Vec::new(),
                payload: Vec::new(),
                extra_bytes: 0,
                crop: None,
                rects: Vec::with_capacity(96),
                rgb: vec![0; d.size.bytes()],
            })
        }
    }

    pub fn compare(
        &mut self,
        d: &Device,
        frame: &Frame,
        previous: Option<&Frame>,
        shadow: Option<&Frame>,
        base: u32,
        sender: &riv_hybrid::Sender,
    ) -> Result<Observation> {
        let hint = sender.screen_motion_hint();
        let crop = sender.video_region();
        // Only the visible part of the last capture is valid in RGB while
        // compositing. The shader vetoes moves out of its hidden portion.
        let shadow = if crop.is_some() { previous } else { shadow };
        let ctx = &d.ctx;
        let inputs = [frame, previous.unwrap_or(frame), shadow.unwrap_or(frame)]
            .map(|f| Some(f.view.clone()));
        let output = Some(self.view.clone());
        let w = d.size.width().div_ceil(32);
        let rows = d.size.height().div_ceil(16);
        let mut totals = [0u32; 4];
        self.blocks.clear();
        // The previous speed only decides whether to reserve the pack
        // window. The displacement itself is estimated on the current frame.
        let can_move =
            self.path != Path::Tiles && previous.zip(shadow).is_some_and(|(p, s)| p.tex == s.tex);
        // Prior motion proposes a 2-D shift for a drag. If it is wrong, the
        // exact per-pixel comparison simply requests fresh regions. Prefer
        // the current vote for a vertical scroll, even on a reversal.
        let (dx, dy) = hint
            .filter(|(dx, _)| *dx != 0 && can_move && self.path == Path::Interactive)
            .unwrap_or_default();
        // For sparse updates use a short prefix of the same staging buffer.
        // The prediction only sizes a DMA; overflow falls back to exact tiles.
        let moving_window = dx != 0 && self.shift.dx != 0 && self.recent_tiles <= CAPACITY;
        let slots = if crop.is_some() {
            0
        } else if matches!(self.path, Path::PackedScroll | Path::Interactive)
            && can_move
            && ((self.shift.dy != 0 && self.shift.dx == 0) || moving_window)
        {
            // Reserve the last residual plus one extra tile row. A reversal
            // or a larger exposure can still overflow into exact staging.
            (self.recent_tiles + w).max(2 * w).min(CAPACITY)
        } else if self.path == Path::Interactive && can_move && self.recent_tiles <= 16 {
            (self.recent_tiles * 2).clamp(8, 32)
        } else {
            0
        };
        let pack = slots != 0;
        self.extra_bytes = if pack { 4 + BLOCK * slots } else { 0 };
        let bounds = crop.map_or([0; 4], |r| {
            [r.left as u32, r.top as u32, r.right as u32, r.bottom as u32]
        });
        let params = [
            self.samples.div_ceil(128) as u32,
            if pack {
                (self.meta_bytes / 4) as u32
            } else {
                0
            },
            if can_move { slots.max(1) as u32 } else { 0 },
            self.bins as u32,
            dx as u32,
            dy as u32,
            if self.path == Path::Interactive && !can_move && previous.is_some() && crop.is_none() {
                self.samples as u32
            } else {
                0
            },
            0,
            bounds[0],
            bounds[1],
            bounds[2],
            bounds[3],
        ];
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        let identical;
        // SAFETY: same-sized immutable textures. Ordered UAV dispatches:
        // sample -> vote -> verify. Map waits for the initialized prefix.
        unsafe {
            ctx.UpdateSubresource(&self.motion, 0, None, params.as_ptr().cast(), 0, 0);
            let guard = d.lock_compute();
            ctx.CSSetConstantBuffers(0, Some(&[Some(self.motion.clone())]));
            ctx.CSSetShaderResources(0, Some(&inputs));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&output), None);
            ctx.CSSetShader(&self.probes, None);
            ctx.Dispatch(self.samples.div_ceil(128) as u32, 1, 1);
            ctx.CSSetShader(&self.reduce, None);
            ctx.Dispatch(1, 1, 1);
            ctx.CSSetShader(&self.tiles, None);
            ctx.Dispatch(w as u32, rows as u32, 1);
            ctx.CSSetShader(None, None);
            ctx.CSSetConstantBuffers(0, Some(&[None]));
            ctx.CSSetShaderResources(0, Some(&[None, None, None]));
            ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            drop(guard);
            let prefix = D3D11_BOX {
                right: (self.meta_bytes + self.extra_bytes) as u32,
                bottom: 1,
                back: 1,
                ..Default::default()
            };
            ctx.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, &self.results, 0, Some(&prefix));
            ctx.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let data = slice::from_raw_parts(map.pData.cast::<u32>(), self.meta_bytes / 4);
            let (tiles, counters) = data.split_at(w * rows);
            identical = previous.is_some() && tiles.iter().all(|x| x & 1 == 0);
            totals.copy_from_slice(&counters[..4]);
            self.crop = crop.map(|r| {
                (
                    r,
                    RegionStatus {
                        unchanged: counters[5] == 0,
                        desktop_unchanged: tiles.iter().all(|flags| flags & 2 == 0),
                        desktop_like: counters[7] != 0 && counters[6] * 100 >= counters[7] * 55,
                    },
                )
            });
            self.shift = Shift {
                dx: i32::from(dx),
                dy: counters[4] as i32,
            };
            let invalid_shift = if dx == 0 {
                self.shift.dy.unsigned_abs() > 24
            } else {
                self.shift.dy != i32::from(dy)
            };
            if invalid_shift || totals.iter().any(|&v| v > self.samples as u32) {
                ctx.Unmap(&self.staging, 0);
                bail!("invalid GPU reduction");
            }
            // Full RGB comparisons against the lossless shadow, never
            // against a potentially unrelated previously displayed video.
            const {
                assert!(STRIP.is_multiple_of(16));
            }
            let mut dirty = 0;
            for (index, band) in tiles.chunks(w * (STRIP / 16)).enumerate() {
                if band.iter().any(|f| f & 2 != 0) {
                    dirty |= 1 << index;
                }
            }
            self.damage = Damage {
                strips: dirty,
                dy: if dx == 0 { self.shift.dy as i16 } else { 0 },
            };
            if shadow.is_some() || crop.is_some() {
                plan(d.size, tiles, &mut self.rects, self.shift, &mut self.moves);
                if matches!(self.path, Path::Interactive | Path::PackedScroll) {
                    self.recent_tiles = self
                        .rects
                        .iter()
                        .map(|r| (r.right - r.left).div_ceil(32) * (r.bottom - r.top).div_ceil(16))
                        .sum();
                }
                if pack && !self.rects.is_empty() {
                    let tail = slice::from_raw_parts(
                        map.pData.cast::<u8>().add(self.meta_bytes),
                        self.extra_bytes,
                    );
                    self.collect(d, tiles, tail);
                }
            } else {
                self.full(d);
            }
            ctx.Unmap(&self.staging, 0);
        }
        let [flat, changed, novel, matched] = totals
            .map(|v| v * 1000 / self.samples as u32)
            .map(|v| v as u16);
        let features = Features {
            flat,
            changed,
            novel,
            frozen_match: if shadow.is_some() { matched } else { 0 },
        };
        Ok(Observation {
            size: d.size,
            base,
            identical,
            features,
        })
    }

    pub fn full(&mut self, d: &Device) {
        self.crop = None;
        self.damage = Damage {
            strips: d.size.mask(),
            dy: 0,
        };
        self.shift = Shift::default();
        self.recent_tiles = 0;
        self.blocks.clear();
        self.moves.clear();
        self.rects.clear();
        self.rects.push(Rect::full(d.size));
    }

    fn collect(&mut self, d: &Device, tiles: &[u32], tail: &[u8]) {
        let count = u32::from_le_bytes(tail[..4].try_into().unwrap()) as usize;
        if count == 0 || count > CAPACITY || count * BLOCK > tail.len() - 4 {
            return;
        }
        let (w, h) = (d.size.width(), d.size.height());
        let cols = w.div_ceil(32);
        let mut covered = 0;
        let mut seen = [false; CAPACITY];
        for (tile, &flags) in tiles.iter().enumerate() {
            let id = (flags >> 3) as usize;
            if id == 0 {
                continue;
            }
            if flags & 2 == 0
                || (self.shift != Shift::default() && flags & 4 == 0)
                || id > count
                || seen[id - 1]
            {
                self.blocks.clear();
                return;
            }
            seen[id - 1] = true;
            self.blocks.push((tile, (id - 1) * BLOCK));
            covered += (w - tile % cols * 32).min(32) * (h - tile / cols * 16).min(16);
        }
        // Includes the case where the planner prefers a full staging copy
        // over many tiny regions. Never patch an incomplete set of tiles.
        if self.blocks.len() != count
            || covered != self.rects.iter().map(|r| r.pixels()).sum::<usize>()
        {
            self.blocks.clear();
            return;
        }
        self.payload.clear();
        self.payload.extend_from_slice(&tail[4..4 + count * BLOCK]);
        self.rects.clear();
    }

    fn apply_cached(&mut self, d: &Device) {
        self.moved_pixels = scroll(&mut self.rgb, d.size.width(), &self.moves, self.shift);
        let w = d.size.width();
        let cols = w.div_ceil(32);
        for &(tile, offset) in &self.blocks {
            let (x, y) = (tile % cols * 32, tile / cols * 16);
            let len = (w - x).min(32);
            for row in 0..(d.size.height() - y).min(16) {
                let src = offset + row * 96;
                let dst = ((y + row) * w + x) * 3;
                self.rgb[dst..dst + len * 3].copy_from_slice(&self.payload[src..src + len * 3]);
            }
        }
    }

    pub fn read(&mut self, d: &Device, frame: &Frame) -> Result<usize> {
        if self.rects.is_empty() {
            self.apply_cached(d);
            return Ok(0);
        }
        let w = d.size.width();
        let mut bytes = 0;
        let ctx = &d.ctx;
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: rectangles are clipped to the texture; read only copied
        // rectangles and respect RowPitch. No mapped pointer escapes Unmap.
        unsafe {
            for r in &self.rects {
                let region = D3D11_BOX {
                    left: r.left as u32,
                    right: r.right as u32,
                    top: r.top as u32,
                    bottom: r.bottom as u32,
                    front: 0,
                    back: 1,
                };
                ctx.CopySubresourceRegion(
                    &self.pixels,
                    0,
                    region.left,
                    region.top,
                    0,
                    &frame.tex,
                    0,
                    Some(&region),
                );
                bytes += 4 * r.pixels();
            }
            // Submit DMA first. Move only old host rows while the GPU
            // copies the new rectangles. Overlay after Map, never before.
            if !self.moves.is_empty() {
                ctx.Flush();
            }
            self.apply_cached(d);
            ctx.Map(&self.pixels, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let pitch = map.RowPitch as usize;
            if pitch < w * 4 {
                ctx.Unmap(&self.pixels, 0);
                bail!("short BGRA row");
            }
            for r in &self.rects {
                for y in r.top..r.bottom {
                    let p = map.pData.cast::<u8>().add(pitch * y + r.left * 4);
                    let row = slice::from_raw_parts(p, (r.right - r.left) * 4);
                    let target = &mut self.rgb[(y * w + r.left) * 3..(y * w + r.right) * 3];
                    unpack(row, target);
                }
            }
            ctx.Unmap(&self.pixels, 0);
        }
        ensure!(
            bytes <= 4 * d.size.width() * d.size.height(),
            "overlapping tiles"
        );
        Ok(bytes)
    }
}
