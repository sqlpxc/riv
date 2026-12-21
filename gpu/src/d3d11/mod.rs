//! Same-device BGRA -> GPU change map -> lazy screen readback OR
//! D3D11 video processor -> registered NV12 -> NVENC.
mod changes;
mod device;
mod nvenc;
mod pixels;
mod screen;
pub use device::{Device, Frame};
pub use screen::ScreenTexture;

use anyhow::{ensure, Result};
use changes::Changes;
use device::VideoPath;
use riv_hybrid::rate::RateController;
use riv_hybrid::{
    AccessUnit, Budget, Decision, FramePacket, Mode, Observation, Partition, Region, RegionStatus,
    Sender, Session, Surface, VideoEncoder,
};
use std::{
    io,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    /// Control: full staging readback, original host policy, same hardware encoder.
    Full,
    /// Ablation: detect dirty tiles but don't reuse vertical copies.
    Tiles,
    /// Only read actual pixels for lossless trials.
    Incremental,
    /// During predicted scrolling, prefetch a bounded residual in the mask read.
    PackedScroll,
    /// Also pack sparse tiles and verify the last 2-D window translation.
    Interactive,
    /// No pixel analysis, staging textures or host reads. Submit only fresh
    /// captures: distinct leases are encoded even if the pixels are identical.
    VideoOnly,
}

/// NVENC speed/quality preset. P1 favors throughput, P7 quality. All
/// presets use the same low-latency GOP, no lookahead and two-frame VBV.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preset {
    P1,
    P2,
    P3,
    #[default]
    P4,
    P5,
    P6,
    P7,
}

#[derive(Default, Debug)]
pub struct Timing {
    pub analysis: Duration,
    pub readback: Duration,
    pub reconfigure: Duration,
    pub video: Duration,
    pub metadata_bytes: usize,
    /// Requested pixel DMA bytes: BGRA staging regions and packed RGB tiles
    /// (including padding and any unused reserved slots).
    pub bgra_bytes: usize,
    pub regions: usize,
    pub moved_pixels: usize,
}

pub struct Stream {
    device: Device,
    session: Session,
    sender: Sender,
    changes: Option<Changes>,
    video: VideoPath,
    path: Path,
    base: u32,
    previous: Option<Frame>,
    shadow: Option<(u32, Frame)>,
    failed: bool,
}

struct Input<'a> {
    d: &'a Device,
    frame: &'a Frame,
    previous: Option<&'a Frame>,
    changes: &'a mut Changes,
    video: &'a mut VideoPath,
    time: &'a mut Timing,
    read: bool,
    shadow_id: Option<u32>,
}

impl Input<'_> {
    fn pixels(&mut self, exclude: Option<Region>) -> io::Result<&[u8]> {
        // A different layout exposes pixels deliberately omitted by the
        // masked comparison. Never expose those scratch pixels to Core.
        if self.changes.crop.is_some_and(|(r, _)| Some(r) != exclude) {
            self.changes.full(self.d);
            self.read = false;
        }
        if self.read {
            return Ok(&self.changes.rgb);
        }
        let start = Instant::now();
        self.time.regions = self.changes.rects.len();
        self.time.bgra_bytes += self
            .changes
            .read(self.d, self.frame)
            .map_err(io::Error::other)?;
        self.time.readback += start.elapsed();
        self.time.moved_pixels = self.changes.moved_pixels;
        self.read = true;
        Ok(&self.changes.rgb)
    }
}

impl Surface for Input<'_> {
    fn screen_damage(&self) -> Option<(u32, riv_hybrid::Damage)> {
        if self.changes.crop.is_some() || self.changes.rects == [Region::full(self.d.size)] {
            return None;
        }
        self.shadow_id.map(|id| (id, self.changes.damage))
    }
    fn rgb(&mut self) -> io::Result<&[u8]> {
        self.pixels(None)
    }
    fn desktop(&mut self, region: Region) -> io::Result<&[u8]> {
        self.pixels(Some(region))
    }
    fn supports_regions(&self) -> bool {
        true
    }
    fn region_status(&self, region: Region) -> Option<RegionStatus> {
        self.changes
            .crop
            .filter(|(r, _)| *r == region)
            .map(|(_, status)| status)
    }
    fn previous_capture(&mut self) -> io::Result<Option<Vec<u8>>> {
        let Some(previous) = self.previous else {
            return Ok(None);
        };
        let start = Instant::now();
        self.changes.full(self.d);
        self.time.bgra_bytes += self
            .changes
            .read(self.d, previous)
            .map_err(io::Error::other)?;
        self.read = false;
        let pixels = self.changes.rgb.clone();
        self.time.readback += start.elapsed();
        Ok(Some(pixels))
    }
    fn video_region(&mut self, region: Region, key: bool) -> io::Result<AccessUnit> {
        let source = self
            .changes
            .crop
            .is_none()
            .then_some(self.changes.rgb.as_slice());
        Hardware(self.video, self.frame, self.time, self.d).crop(region, key, source)
    }
    fn video(&mut self, force_key: bool) -> io::Result<AccessUnit> {
        let mut hardware = Hardware(self.video, self.frame, self.time, self.d);
        hardware.run(force_key)
    }
}

struct Hardware<'a>(&'a mut VideoPath, &'a Frame, &'a mut Timing, &'a Device);

impl Hardware<'_> {
    fn crop(&mut self, region: Region, key: bool, rgb: Option<&[u8]>) -> io::Result<AccessUnit> {
        let start = Instant::now();
        let result = self.0.encode_region(self.3, self.1, region, key, rgb);
        self.2.video = start.elapsed();
        result.map_err(io::Error::other)
    }
    fn run(&mut self, key: bool) -> io::Result<AccessUnit> {
        if self.0.kbps() != self.0.requested_kbps {
            let start = Instant::now();
            self.0
                .set_bitrate(self.0.requested_kbps)
                .map_err(io::Error::other)?;
            self.2.reconfigure = start.elapsed();
        }
        let start = Instant::now();
        let result = self.0.encode(self.1, key);
        self.2.video = start.elapsed();
        result.map_err(io::Error::other)
    }
}

impl VideoEncoder for Hardware<'_> {
    fn encode(&mut self, _: &[u8], key: bool) -> io::Result<AccessUnit> {
        self.run(key)
    }
    fn supports_regions(&self) -> bool {
        true
    }
    fn encode_region(&mut self, rgb: &[u8], region: Region, key: bool) -> io::Result<AccessUnit> {
        self.crop(region, key, Some(rgb))
    }
}

impl Surface for Hardware<'_> {
    fn rgb(&mut self) -> io::Result<&[u8]> {
        Err(io::Error::other("video-only path requested screen pixels"))
    }

    fn video(&mut self, key: bool) -> io::Result<AccessUnit> {
        self.run(key)
    }
}

impl Stream {
    pub fn new(device: Device, session: Session, kbps: u32, path: Path) -> Result<Self> {
        Self::with_preset(device, session, kbps, path, Preset::default())
    }

    /// Preset selection is session-wide. Bitrate changes do not reset it.
    pub fn with_preset(
        device: Device,
        session: Session,
        kbps: u32,
        path: Path,
        preset: Preset,
    ) -> Result<Self> {
        ensure!(
            device.size == session.size(),
            "different session dimensions"
        );
        Ok(Self {
            session,
            changes: (path != Path::VideoOnly)
                .then(|| Changes::new(&device, path))
                .transpose()?,
            video: VideoPath::new(&device, session, kbps, preset)?,
            device,
            sender: Sender::new(session),
            path,
            base: 0,
            previous: None,
            shadow: None,
            failed: false,
        })
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    pub fn session(&self) -> Session {
        self.session
    }

    pub fn set_partition(&mut self, policy: Partition) -> Result<()> {
        ensure!(
            self.path != Path::VideoOnly,
            "video-only stream cannot partition"
        );
        self.sender.set_partition(policy)?;
        Ok(())
    }

    pub fn supports_dynamic_bitrate(&self) -> bool {
        self.video.dynamic()
    }

    /// Last successfully applied NVENC target, not measured throughput.
    pub fn bitrate_kbps(&self) -> u32 {
        self.video.kbps()
    }

    /// Immediate manual change. Invalid values and missing capabilities do
    /// not mutate the stream. Driver errors require a fresh session.
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<bool> {
        ensure!(!self.failed, "stream needs recreation");
        ensure!((64..=500_000).contains(&kbps), "bad video rate");
        ensure!(
            kbps == self.bitrate_kbps() || self.video.dynamic(),
            "NVENC dynamic bitrate unavailable"
        );
        self.failed = true;
        let changed = self.video.set_bitrate(kbps)?;
        self.failed = false;
        Ok(changed)
    }

    pub fn request_refresh(&mut self) {
        self.shadow = None;
        self.sender.request_refresh();
    }

    /// Re-arm one exact idle-frame trial after a host budget change. Never
    /// use this instead of request_refresh() for a missing dependency.
    pub fn request_refinement(&mut self) -> bool {
        !self.failed && self.path != Path::VideoOnly && self.sender.request_refinement()
    }

    /// Like `Sender::submit_framed`, for applications with their own pacing.
    /// Apply the latest bitrate lazily, only when an actual video unit is needed.
    pub fn submit_framed(
        &mut self,
        frame: &Frame,
        kbps: u32,
        budget: Budget,
        force_key: bool,
    ) -> Result<Option<FramePacket>> {
        ensure!(!self.failed, "stream needs recreation");
        ensure!(
            frame.owner == self.device.device && frame.size == self.device.size,
            "foreign texture"
        );
        ensure!((64..=500_000).contains(&kbps), "bad video rate");
        ensure!(
            kbps == self.bitrate_kbps() || self.video.dynamic(),
            "NVENC dynamic bitrate unavailable"
        );
        self.video.requested_kbps = kbps;
        if force_key {
            self.request_refresh();
        }
        let (decision, _) = self.submit(frame, budget)?;
        Ok(decision.into_framed())
    }

    /// Backpressure is applied before encoding: None means the caller can
    /// replace this *unconsumed* capture with the latest one. A returned
    /// decision with no packet is instead a committed HOLD. Retain any
    /// encoded packet until `can_send(actual_bytes)` and `on_sent` succeed
    /// before submitting another capture. ACKs are supplied by the host.
    pub fn submit_adaptive(
        &mut self,
        frame: &Frame,
        control: &mut RateController,
        burst_ms: u16,
        queued_bytes: usize,
    ) -> Result<Option<(Decision, Timing)>> {
        ensure!(!self.failed, "stream needs recreation");
        ensure!(
            control.session() == self.session,
            "different rate-control session"
        );
        ensure!(self.video.dynamic(), "NVENC dynamic bitrate unavailable");
        if !control.admit() {
            return Ok(None);
        }
        // Coalesce changes while showing the desktop. Do not wake the
        // hardware encoder for a HOLD or a successful lossless update.
        self.video.requested_kbps = control.encoder_kbps();
        self.submit(frame, control.budget(burst_ms, queued_bytes))
            .map(Some)
    }

    /// A driver failure is terminal for this stream. Recreate it with a new
    /// session ID; never reuse a resource after a failed unmap or submit.
    pub fn submit(&mut self, frame: &Frame, budget: Budget) -> Result<(Decision, Timing)> {
        let d = &self.device;
        ensure!(!self.failed, "stream needs recreation");
        ensure!(
            frame.owner == d.device && frame.size == d.size,
            "foreign texture"
        );
        self.failed = true;
        let mut time = Timing::default();
        // Frame's import contract forbids all writes while our lease exists.
        // COM identity is therefore an exact match, not a hash or damage hint.
        let same_lease = self.previous.as_ref().is_some_and(|p| p.tex == frame.tex);
        let decision = match self.path {
            Path::VideoOnly => self.sender.submit_surface(
                Observation {
                    size: d.size,
                    base: self.base,
                    identical: same_lease,
                    features: Default::default(),
                },
                Budget {
                    refresh: 0,
                    delta: 0,
                },
                &mut Hardware(&mut self.video, frame, &mut time, d),
            )?,
            Path::Full => {
                let start = Instant::now();
                let changes = self.changes.as_mut().unwrap();
                changes.full(d);
                time.bgra_bytes = changes.read(d, frame)?;
                time.regions = 1;
                time.readback = start.elapsed();
                self.sender.submit(
                    &changes.rgb,
                    budget,
                    &mut Hardware(&mut self.video, frame, &mut time, d),
                )?
            }
            Path::Incremental | Path::Tiles | Path::PackedScroll | Path::Interactive => {
                let start = Instant::now();
                let changes = self.changes.as_mut().unwrap();
                let mut info = if same_lease {
                    // An idle-video refinement or requested refresh can still
                    // ask for RGB. No tile plan from an earlier trial is valid.
                    changes.full(d);
                    Observation {
                        size: d.size,
                        base: self.base,
                        identical: true,
                        features: Default::default(),
                    }
                } else {
                    let info = changes.compare(
                        d,
                        frame,
                        self.previous.as_ref(),
                        self.shadow.as_ref().map(|(_, f)| f),
                        self.base,
                        &self.sender,
                    )?;
                    time.metadata_bytes = changes.meta_bytes;
                    if changes.extra_bytes > 0 {
                        time.metadata_bytes += 4;
                        time.bgra_bytes = changes.extra_bytes - 4;
                    }
                    info
                };
                time.analysis = start.elapsed();
                let mut input = Input {
                    d,
                    frame,
                    previous: self.previous.as_ref(),
                    changes,
                    video: &mut self.video,
                    time: &mut time,
                    read: false,
                    shadow_id: self.shadow.as_ref().map(|(id, _)| *id),
                };
                if info.identical {
                    info.features = Default::default();
                }
                let decision = self.sender.submit_surface(info, budget, &mut input)?;
                if matches!(decision.mode, Mode::Spatial(_)) {
                    // The previous lease remains valid for the visible
                    // desktop only, not as a lossless reference texture.
                    self.shadow = None;
                } else if input.read && decision.mode == Mode::Screen {
                    self.shadow = Some((decision.tick, frame.clone()));
                } else if input.read && input.shadow_id.is_some() {
                    // Readback touched the scratch RGB, not the immutable GPU
                    // lease. Roll back only touched strips, even on a HOLD.
                    if let Some((id, pixels)) = self.sender.screen_reference() {
                        ensure!(input.shadow_id == Some(id), "screen shadow mismatch");
                        let stride = d.size.width() * 3 * riv_hybrid::STRIP;
                        let dirty = input.changes.damage.strips;
                        for (i, (dst, src)) in input
                            .changes
                            .rgb
                            .chunks_mut(stride)
                            .zip(pixels.chunks(stride))
                            .enumerate()
                        {
                            if dirty & (1 << i) != 0 {
                                dst.copy_from_slice(src);
                            }
                        }
                    } else {
                        self.shadow = None;
                    }
                }
                decision
            }
        };
        if self.path != Path::Full && decision.packet.is_some() {
            self.base = decision.tick;
            self.previous = Some(frame.clone());
        }
        self.failed = false;
        Ok((decision, time))
    }
}
