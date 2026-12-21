//! Receiver-side persistent desktop texture. Keep it separate from the
//! video decoder's surface pool so a video excursion does not evict it.
use super::{pixels::pack, Device};
use crate::regions::{plan, Shift};
use anyhow::{ensure, Context, Result};
use riv_hybrid::{Region, ScreenId, Size, SurfaceReceiver};
use windows::Win32::Graphics::Direct3D11::*;

struct Target {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

impl Target {
    fn new(device: &ID3D11Device, desc: D3D11_TEXTURE2D_DESC) -> Result<Self> {
        let (mut tex, mut view) = (None, None);
        // SAFETY: single-subresource BGRA8 texture with a matching shader view.
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let texture = tex.context("no display texture")?;
            device.CreateShaderResourceView(&texture, None, Some(&mut view))?;
            Ok(Self {
                texture,
                view: view.context("no display SRV")?,
            })
        }
    }
}

pub struct ScreenTexture {
    size: Size,
    front: Target,
    back: Option<Target>,
    context: ID3D11DeviceContext,
    cached: Option<ScreenId>,
    pixels: Vec<[u8; 4]>,
    overlays: Vec<Region>,
    moves: Vec<Region>,
    tiles: Vec<u32>,
}

impl ScreenTexture {
    pub fn new(device: &Device) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..device.desc()
        };
        Ok(Self {
            size: device.size,
            front: Target::new(&device.device, desc)?,
            back: None,
            context: device.ctx.clone(),
            cached: None,
            pixels: Vec::new(),
            overlays: Vec::new(),
            moves: Vec::new(),
            tiles: Vec::new(),
        })
    }

    /// A mutable display cache, not an immutable capture. Do not import it
    /// as a `Frame`. Reacquire after each update: a blit swaps the targets.
    /// During video it still contains the frozen desktop.
    pub fn view(&self) -> Option<&ID3D11ShaderResourceView> {
        self.cached.map(|_| &self.front.view)
    }

    /// Force a complete upload on the next screen. On device loss recreate
    /// the texture and the device, not just the cache ID.
    pub fn invalidate(&mut self) {
        self.cached = None;
    }

    /// Serialize with rendering on the same immediate context. Returns
    /// requested BGRA bytes (not bus counters), or None on video/no frame.
    pub fn update<V>(&mut self, receiver: &SurfaceReceiver<V>) -> Result<Option<usize>> {
        let Some(screen) = receiver.screen_update(self.cached) else {
            return Ok(None);
        };
        ensure!(screen.size == self.size, "display dimensions changed");
        let area = screen.regions.iter().map(|r| r.pixels()).sum::<usize>();
        let mut regions = screen.regions;
        if let Some(((dx, dy), previous)) = screen.motion {
            // Only consider bulk moves for large updates. The previous
            // image is already in the decoder's idle back buffer.
            if 4 * area >= self.size.width() * self.size.height() {
                let shift = Shift {
                    dx: i32::from(dx),
                    dy: i32::from(dy),
                };
                let global = 4 * area >= 3 * self.size.width() * self.size.height();
                let overlay = if global {
                    self.compare(shift, previous, screen.rgb)
                } else {
                    self.window(shift, previous, screen.rgb, screen.regions)
                };
                if 2 * overlay < area && self.moves.len() <= 96 {
                    if !self.moves.is_empty() {
                        self.blit(shift, global)?;
                    }
                    regions = &self.overlays;
                }
            }
        }
        let mut bytes = 0;
        for r in regions {
            let width = r.right - r.left;
            let len = r.pixels();
            if self.pixels.len() < len {
                self.pixels.resize(len, [0; 4]);
            }
            let pixels = &mut self.pixels[..len];
            for (y, row) in (r.top..r.bottom).zip(pixels.chunks_exact_mut(width)) {
                let offset = (y * self.size.width() + r.left) * 3;
                pack(&screen.rgb[offset..offset + width * 3], row);
            }
            let region = D3D11_BOX {
                left: r.left as u32,
                top: r.top as u32,
                right: r.right as u32,
                bottom: r.bottom as u32,
                front: 0,
                back: 1,
            };
            // SAFETY: Receiver supplies validated non-empty rectangles.
            // All packed rows have the requested pitch; UpdateSubresource on
            // the immediate context consumes the source before returning.
            unsafe {
                self.context.UpdateSubresource(
                    &self.front.texture,
                    0,
                    Some(&region),
                    pixels.as_ptr().cast(),
                    (width * 4) as u32,
                    0,
                );
            }
            bytes += len * 4;
        }
        self.cached = Some(screen.id);
        Ok(Some(bytes))
    }

    fn compare(&mut self, shift: Shift, previous: &[u8], current: &[u8]) -> usize {
        let (w, h) = (self.size.width(), self.size.height());
        let cols = w.div_ceil(32);
        // One rectangle covers the translated overlap. Mark every tile
        // outside it as an overlay, including clipped right/bottom edges.
        let left = ((-shift.dx).max(0) as usize).div_ceil(32);
        let right = if shift.dx > 0 {
            (w - shift.dx as usize) / 32
        } else {
            cols
        };
        if left >= right {
            return w * h;
        }
        let overlap = Region {
            left: left * 32,
            right: (right * 32).min(w),
            top: (-shift.dy).max(0) as usize,
            bottom: h - shift.dy.max(0) as usize,
        };
        self.moves.clear();
        self.moves.push(overlap);
        self.tiles.clear();
        self.tiles.resize(cols * h.div_ceil(16), 0);
        let len = (overlap.right - overlap.left) * 3;
        for (band, flags) in self.tiles.chunks_exact_mut(cols).enumerate() {
            let top = band * 16;
            let bottom = (top + 16).min(h);
            if top < overlap.top || bottom > overlap.bottom {
                flags.fill(2);
                continue;
            }
            flags[..left].fill(2);
            flags[right..].fill(2);
            for y in top..bottom {
                let p = (y * w + overlap.left) * 3;
                let q = ((y as i32 + shift.dy) as usize * w
                    + (overlap.left as i32 + shift.dx) as usize)
                    * 3;
                let row = &current[p..p + len];
                let shifted = &previous[q..q + len];
                if row != shifted {
                    for ((a, b), flag) in row
                        .chunks(96)
                        .zip(shifted.chunks(96))
                        .zip(&mut flags[left..right])
                    {
                        if *flag == 0 && a != b {
                            *flag = 2;
                        }
                    }
                }
            }
        }
        plan(
            self.size,
            &self.tiles,
            &mut self.overlays,
            Shift::default(),
            &mut Vec::new(),
        );
        self.overlays.iter().map(|r| r.pixels()).sum()
    }

    fn window(
        &mut self,
        shift: Shift,
        previous: &[u8],
        current: &[u8],
        regions: &[Region],
    ) -> usize {
        let (w, h) = (self.size.width(), self.size.height());
        let cols = w.div_ceil(32);
        self.tiles.clear();
        self.tiles.resize(cols * h.div_ceil(16), 0);
        // Only touch tiles intersecting the verified screen damage. Test
        // the complete clipped tile, not just the portion inside a region.
        for r in regions {
            for row in r.top / 16..r.bottom.div_ceil(16) {
                for col in r.left / 32..r.right.div_ceil(32) {
                    let flag = &mut self.tiles[row * cols + col];
                    if *flag != 0 {
                        continue;
                    }
                    let (x, y) = (col * 32, row * 16);
                    let (tw, th) = ((w - x).min(32), (h - y).min(16));
                    let (sx, sy) = (x as i32 + shift.dx, y as i32 + shift.dy);
                    let mut moved =
                        sx >= 0 && sy >= 0 && sx as usize + tw <= w && sy as usize + th <= h;
                    let mut same = true;
                    for j in 0..th {
                        let p = ((y + j) * w + x) * 3;
                        let line = &current[p..p + 3 * tw];
                        same = same && line == &previous[p..p + 3 * tw];
                        if moved {
                            let q = ((sy as usize + j) * w + sx as usize) * 3;
                            moved = line == &previous[q..q + 3 * tw];
                        }
                        if !same && !moved {
                            break;
                        }
                    }
                    *flag = if same {
                        1
                    } else if moved {
                        2
                    } else {
                        6
                    };
                }
            }
        }
        plan(
            self.size,
            &self.tiles,
            &mut self.overlays,
            shift,
            &mut self.moves,
        );
        // The source is a distinct snapshot, unlike the sender's in-place
        // CPU shadow. Adjacent blits with the same x range can be fused.
        self.moves.dedup_by(|next, prior| {
            let adjacent =
                prior.bottom == next.top && prior.left == next.left && prior.right == next.right;
            if adjacent {
                prior.bottom = next.bottom;
            }
            adjacent
        });
        self.overlays.iter().map(|r| r.pixels()).sum()
    }

    fn blit(&mut self, shift: Shift, global: bool) -> Result<()> {
        // SAFETY: same-device distinct targets. A global plan covers the
        // entire back buffer with the blit and overlays. Only a local move
        // needs a copy of the untouched desktop first.
        unsafe {
            if self.back.is_none() {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                self.front.texture.GetDesc(&mut desc);
                self.back = Some(Target::new(&self.front.texture.GetDevice()?, desc)?);
            }
            let back = self.back.as_mut().unwrap();
            if !global {
                self.context
                    .CopyResource(&back.texture, &self.front.texture);
            }
            for r in &self.moves {
                let region = D3D11_BOX {
                    left: (r.left as i32 + shift.dx) as u32,
                    right: (r.right as i32 + shift.dx) as u32,
                    top: (r.top as i32 + shift.dy) as u32,
                    bottom: (r.bottom as i32 + shift.dy) as u32,
                    back: 1,
                    ..Default::default()
                };
                self.context.CopySubresourceRegion(
                    &back.texture,
                    0,
                    r.left as u32,
                    r.top as u32,
                    0,
                    &self.front.texture,
                    0,
                    Some(&region),
                );
            }
            std::mem::swap(&mut self.front, back);
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires NVIDIA D3D11"]
fn read_back_sparse_uploads_skips_and_invalidations() -> Result<()> {
    use super::{Changes, Path};
    use riv_hybrid::{AccessUnit, Budget, Receiver, Sender, Session, VideoDecoder, VideoEncoder};
    struct Screen;
    impl VideoDecoder for Screen {
        fn decode(&mut self, _: &[u8], _: bool) -> std::io::Result<Vec<u8>> {
            unreachable!()
        }
    }
    impl VideoEncoder for Screen {
        fn encode(&mut self, _: &[u8], _: bool) -> std::io::Result<AccessUnit> {
            unreachable!()
        }
    }
    let size = Size::new(643, 515)?;
    let device = Device::nvidia(size)?;
    let mut cache = ScreenTexture::new(&device)?;
    let mut check = Changes::new(&device, Path::Full)?;
    let s = Session::new(19, size, 60, None)?;
    let mut tx = Sender::new(s);
    let mut rx = Receiver::new(s);
    let mut screen = Screen;
    let budget = Budget::from_link(8000, 60, 200, 0);
    let mut rgb: Vec<_> = (0..size.bytes()).map(|x| (x * 17) as u8).collect();
    assert!(cache.view().is_none());
    assert_eq!(cache.update(&rx)?, None);
    for i in 0..17 {
        if i == 12 {
            let mut state = 1u32;
            for v in &mut rgb {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *v = (state >> 24) as u8;
            }
        } else if i > 12 {
            let (dx, dy) = [(11, 3), (-6, -9), (6, 0), (-6, 0)][i - 13];
            let stride = size.width() * 3;
            let h = size.height() as i32;
            rgb.rotate_left(stride * (dy + h).rem_euclid(h) as usize);
            for row in rgb.chunks_exact_mut(stride) {
                row.rotate_left(
                    3 * (dx + size.width() as i32).rem_euclid(size.width() as i32) as usize,
                );
            }
            rgb[3 * (19 * size.width() + 417)] ^= 77;
        } else if i >= 8 {
            if i % 2 == 0 {
                rgb.rotate_left(size.width() * 3 * 9);
            } else {
                rgb.rotate_right(size.width() * 3 * 5);
            }
            *rgb.last_mut().unwrap() ^= 11;
        } else {
            let p = (i * 47 * size.width() + i * 19) * 3;
            rgb[p..p + 63].fill(73 + i as u8);
        }
        let packet = tx.submit(&rgb, budget, &mut screen)?.packet.unwrap();
        rx.apply(&packet, &mut screen)?;
        if i == 2 {
            continue; // skipped presentation forces next update to be full
        }
        if i == 5 {
            cache.invalidate();
        }
        let n = cache.update(&rx)?.unwrap();
        if matches!(i, 0 | 3 | 5 | 12) {
            assert_eq!(n, size.width() * size.height() * 4);
        } else if i >= 8 {
            assert!(
                n < size.width() * size.height(),
                "tick {i}, {n} bytes, hint {:?}",
                tx.screen_motion_hint()
            );
        } else {
            assert!(n > 0 && n <= 128);
        }
        assert_eq!(cache.update(&rx)?, Some(0));
        // SAFETY: the temporary read-only lease drops before the next write.
        let lease = unsafe { device.import(cache.front.texture.clone())? };
        check.full(&device);
        check.read(&device, &lease)?;
        assert!(check.rgb == rgb);
    }
    Ok(())
}
