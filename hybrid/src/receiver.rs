//! Ordered presentation and persistent lossless display state.
use crate::{bad, Mode, Record, Region, Session, Size, VideoDecoder, SCREEN_WORKERS};
use riv_core::column_seed as columns;
use std::io::Result;

/// Cache identity for a separate, persistent lossless display surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenId(Session, u32);

pub struct ScreenUpdate<'a> {
    pub id: ScreenId,
    pub size: Size,
    pub rgb: &'a [u8],
    pub regions: &'a [Region],
    /// Optional source offset (dx, dy) and cached RGB. Exact comparisons against
    /// `rgb` are mandatory before replacing any upload with a local blit.
    pub motion: Option<((i16, i16), &'a [u8])>,
}

/// The software receiver uses RGB24 video. Hardware hosts can keep an
/// immutable decoder output lease instead, without a GPU-to-CPU round trip.
pub struct Receiver {
    inner: SurfaceReceiver<Vec<u8>>,
    composite: Vec<u8>,
}

impl std::ops::Deref for Receiver {
    type Target = SurfaceReceiver<Vec<u8>>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

pub struct SurfaceReceiver<V> {
    session: Session,
    tick: u32,
    // A video excursion never overwrites the last lossless reference.
    screen: Option<(u32, riv_core::Decoder)>,
    screen_base: u32,
    full: Region,
    video: Option<V>,
    video_valid: bool,
    video_tick: u32,
    region: Option<Region>,
}

impl Receiver {
    pub fn new(session: Session) -> Self {
        Self {
            inner: SurfaceReceiver::new(session),
            composite: Vec::new(),
        }
    }

    pub fn display(&self) -> Option<&[u8]> {
        if self.region.is_some() {
            return Some(&self.composite);
        }
        self.video
            .as_deref()
            .or_else(|| self.screen.as_ref().map(|(_, d)| d.display()))
    }

    /// On rejection keep displaying the previous image. Request a refresh for
    /// missing dependencies or decoder failures; don't roll back late frames.
    pub fn apply(&mut self, packet: &[u8], backend: &mut impl VideoDecoder) -> Result<()> {
        let old = self.region;
        let old_video = self.video_tick;
        let cached = self
            .screen
            .as_ref()
            .map(|(id, _)| ScreenId(self.session, *id));
        self.inner.apply_sized(packet, |data, reset, size| {
            let pixels = backend.decode_sized(data, reset, size)?;
            if pixels.len() != size.bytes() {
                return Err(bad("video output size mismatch"));
            }
            Ok((size, pixels))
        })?;
        if let Some(rect) = self.inner.region {
            let size = self.inner.session.size();
            let stride = size.width() * 3;
            let screen = self.inner.screen_update(cached).unwrap();
            let mut repaint = old_video != self.inner.video_tick;
            if old != Some(rect) {
                self.composite.clear();
                self.composite.extend_from_slice(screen.rgb);
            } else {
                // Do not copy a full desktop on a video-only update.
                for r in screen.regions {
                    repaint |= r.left < rect.right
                        && r.right > rect.left
                        && r.top < rect.bottom
                        && r.bottom > rect.top;
                    for y in r.top..r.bottom {
                        let span = y * stride + r.left * 3..y * stride + r.right * 3;
                        self.composite[span.clone()].copy_from_slice(&screen.rgb[span]);
                    }
                }
            }
            if !repaint {
                return Ok(());
            }
            let width = (rect.right - rect.left) * 3;
            for (y, row) in self
                .inner
                .video
                .as_ref()
                .unwrap()
                .chunks_exact(width)
                .enumerate()
            {
                let start = (rect.top + y) * stride + rect.left * 3;
                self.composite[start..start + width].copy_from_slice(row);
            }
        }
        Ok(())
    }
}

impl<V> SurfaceReceiver<V> {
    pub fn new(session: Session) -> Self {
        Self {
            session,
            tick: 0,
            screen: None,
            screen_base: 0,
            full: Region::full(session.size()),
            video: None,
            video_valid: false,
            video_tick: 0,
            region: None,
        }
    }
    pub fn tick(&self) -> u32 {
        self.tick
    }
    /// Currently displayed video lease, even after a failed decode.
    pub fn video(&self) -> Option<&V> {
        self.video.as_ref()
    }

    /// Composite this opaque video lease over `screen_update()` at 1:1.
    /// `None` means a full-screen video lease or desktop alone.
    pub fn video_region(&self) -> Option<Region> {
        self.region
    }

    /// Pass the ID of the last lossless image actually present in the
    /// destination. On a skipped update, cache loss, session change or
    /// refresh, the entire frame is returned. Advance the ID only once all
    /// regions are uploaded. Only a full-screen video display returns None.
    pub fn screen_update(&self, cached: Option<ScreenId>) -> Option<ScreenUpdate<'_>> {
        if self.video.is_some() && self.region.is_none() {
            return None;
        }
        let (tick, decoder) = self.screen.as_ref()?;
        let id = ScreenId(self.session, *tick);
        let mut motion = None;
        let regions = if cached == Some(id) {
            &[][..]
        } else if self.screen_base != 0 && cached == Some(ScreenId(self.session, self.screen_base))
        {
            motion = decoder.motion_reference();
            decoder.updated()
        } else {
            std::slice::from_ref(&self.full)
        };
        Some(ScreenUpdate {
            id,
            size: self.session.size(),
            rgb: decoder.display(),
            regions,
            motion,
        })
    }

    fn apply_screen(&mut self, r: Record<'_>) -> Result<()> {
        let local = || {
            r.payload
                .first_chunk::<4>()
                .copied()
                .map(u32::from_be_bytes)
                .ok_or_else(|| bad("missing screen tick"))
        };
        if r.base == 0 {
            let size = self.session.size();
            let mut decoder = if r.column_seed {
                riv_core::Decoder::from_seed(size, columns::decode(size, r.payload)?)?
            } else {
                if local()? != 1 {
                    return Err(bad("independent screen update must start at tick 1"));
                }
                riv_core::Decoder::new(size)
            };
            decoder.set_workers(SCREEN_WORKERS)?;
            if !r.column_seed {
                decoder.decode(r.payload, 0)?;
            }
            self.screen = Some((r.tick, decoder));
        } else {
            let (id, decoder) = self
                .screen
                .as_mut()
                .ok_or_else(|| bad("missing screen base"))?;
            if r.base != *id || decoder.tick().checked_add(1) != Some(local()?) {
                return Err(bad("wrong screen base"));
            }
            decoder.decode(r.payload, 0)?;
            *id = r.tick;
        }
        self.screen_base = r.base;
        Ok(())
    }

    /// Decode one record in order. `decode` must return a complete immutable
    /// display lease and its actual dimensions. On reset discard old decoder
    /// history and verify an independent access unit. Never overwrite the
    /// displayed lease when submitting the next picture to the decoder.
    pub fn apply_with(
        &mut self,
        packet: &[u8],
        decode: impl FnOnce(&[u8], bool) -> Result<(Size, V)>,
    ) -> Result<()> {
        self.apply_sized(packet, |data, reset, _| decode(data, reset))
    }

    /// As `apply_with`, with the required decoded dimensions passed to the backend.
    pub fn apply_sized<'a>(
        &mut self,
        packet: &'a [u8],
        decode: impl FnOnce(&'a [u8], bool, Size) -> Result<(Size, V)>,
    ) -> Result<()> {
        let r = self.session.inspect(packet)?;
        if r.tick <= self.tick {
            return Err(bad("stale record"));
        }
        let tick = r.tick;
        match r.mode {
            Mode::Screen => {
                self.apply_screen(r)?;
                self.video = None;
                self.video_valid = false;
                self.region = None;
            }
            Mode::Video(_) => {
                if r.base != 0
                    && (!self.video_valid || self.region.is_some() || r.base != self.video_tick)
                {
                    return Err(bad("missing video base"));
                }
                self.video_valid = false;
                let (size, frame) = decode(r.payload, r.base == 0, self.session.size())?;
                if size != self.session.size() {
                    return Err(bad("video output size mismatch"));
                }
                self.video = Some(frame);
                self.video_valid = true;
                self.video_tick = tick;
                self.region = None;
            }
            Mode::Spatial(rect) => {
                let v = r.overlay.unwrap();
                if r.base != 0 && self.screen.as_ref().map(|(t, _)| *t) != Some(r.base) {
                    return Err(bad("missing spatial screen base"));
                }
                if v.base != 0
                    && (!self.video_valid || self.region != Some(rect) || self.video_tick != v.base)
                {
                    return Err(bad("missing spatial video base"));
                }
                // Stage video first. Core decode is transactional; after its
                // commit nothing can fail. A consumed but unpublished video
                // access unit invalidates prediction, not the displayed lease.
                let staged = if v.data.is_empty() {
                    None
                } else {
                    self.video_valid = false;
                    let expected = self.session.region_size(rect)?;
                    let (size, frame) = decode(v.data, v.base == 0, expected)?;
                    if size != expected {
                        return Err(bad("wrong spatial video dimensions"));
                    }
                    Some(frame)
                };
                if !r.payload.is_empty() {
                    self.apply_screen(r)?;
                }
                if let Some(frame) = staged {
                    self.video = Some(frame);
                    self.video_tick = tick;
                    self.video_valid = true;
                }
                self.region = Some(rect);
            }
        }
        self.tick = tick;
        Ok(())
    }
}
