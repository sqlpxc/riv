//! Host and surface admission share a single publication state machine.
use crate::{
    bad, policy, spatial, wire::SPATIAL_OVERHEAD, AccessUnit, Budget, Damage, Features, Mode,
    Observation, Overlay, Partition, Region, RegionStatus, Session, Surface, Video, VideoEncoder,
    OVERHEAD, SCREEN_WORKERS,
};
use riv_core::column_seed as columns;
use std::io::Result;

struct Host<'a, E> {
    rgb: &'a [u8],
    backend: &'a mut E,
    damage: Option<(u32, Damage)>,
}

impl<E: VideoEncoder> Surface for Host<'_, E> {
    fn screen_damage(&self) -> Option<(u32, Damage)> {
        self.damage
    }
    fn rgb(&mut self) -> Result<&[u8]> {
        Ok(self.rgb)
    }
    fn video(&mut self, key: bool) -> Result<AccessUnit> {
        self.backend.encode(self.rgb, key)
    }
    fn supports_regions(&self) -> bool {
        self.backend.supports_regions()
    }
    fn video_region(&mut self, rect: Region, key: bool) -> Result<AccessUnit> {
        self.backend.encode_region(self.rgb, rect, key)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Hold,
    ScreenOnly,
    Refresh,
    Screen,
    Resume,
    FrozenMatch,
    Motion,
    Hysteresis,
    OverBudget,
    Deferred,
    ColumnSeed,
    Spatial,
    Reveal,
}

pub struct Decision {
    pub tick: u32,
    /// Published dependency, or zero for an independent record or HOLD.
    pub base: u32,
    pub mode: Mode,
    pub reason: Reason,
    pub features: Features,
    /// None means no wire record. A HOLD never becomes a dependency.
    pub packet: Option<Vec<u8>>,
    // Captured at publication, before the sender clears its refresh flag.
    restart: Option<Session>,
}

/// One message for an ordered, message-oriented transport. Only `key` packets
/// can start a fresh receiver; an independent video access unit alone is not
/// enough because a later record may still reference the previous desktop.
pub struct FramePacket {
    pub key: bool,
    pub data: Vec<u8>,
}

impl Decision {
    /// Frame a host or surface decision identically. A video IDR can retain
    /// an older desktop, so `base == 0` alone is not a transport restart.
    pub fn into_framed(self) -> Option<FramePacket> {
        let mut data = self.packet?;
        if let Some(session) = self.restart {
            debug_assert_eq!(self.base, 0);
            data.splice(..0, session.header());
        }
        Some(FramePacket {
            key: self.restart.is_some(),
            data,
        })
    }
}

pub struct Sender {
    session: Session,
    video: Option<Video>,
    tick: u32,
    last_sent: u32,
    mode: Option<Mode>,
    last_source: Vec<u8>,
    screen: Option<(u32, riv_core::Encoder)>,
    frozen: Vec<u8>,
    video_since: u32,
    force: bool,
    quiet: u8,
    retry: policy::Retry,
    idle_trial: bool,
    refine: bool,
    partition: Partition,
    video_tick: u32,
    substrate: Vec<u8>,
    substrate_tick: u32,
    screen_lane: Option<rayon_core::ThreadPool>,
    next_probe: u32,
}

impl Sender {
    pub fn new(session: Session) -> Self {
        Self {
            session,
            video: session.video(),
            tick: 0,
            last_sent: 0,
            mode: None,
            last_source: Vec::new(),
            screen: None,
            frozen: Vec::new(),
            video_since: 0,
            force: false,
            quiet: 0,
            retry: policy::Retry::default(),
            idle_trial: false,
            refine: false,
            partition: Partition::Auto,
            video_tick: 0,
            substrate: Vec::new(),
            substrate_tick: 0,
            screen_lane: None,
            next_probe: 0,
        }
    }

    /// The next submission publishes any layout change, even on an idle source.
    pub fn set_partition(&mut self, policy: Partition) -> Result<()> {
        if let Partition::Fixed(rect) = policy {
            self.session.region_size(rect)?;
            if self.video.is_none() {
                return Err(bad("video disabled"));
            }
        }
        self.partition = policy;
        Ok(())
    }

    pub fn video_region(&self) -> Option<Region> {
        match self.mode {
            Some(Mode::Spatial(r)) => Some(r),
            _ => None,
        }
    }

    /// Call after loss feedback or a delivery timeout, even on a static source.
    pub fn request_refresh(&mut self) {
        self.force = true;
        self.screen = None;
        self.substrate_tick = 0;
        self.next_probe = 0;
        self.frozen.clear();
        self.quiet = 0;
        self.retry = policy::Retry::default();
        self.idle_trial = false;
        self.refine = false;
        self.video_tick = 0;
    }

    /// Arm one lossless retry on the next *unchanged* video capture, e.g.
    /// after a budget increase. Unlike loss recovery it keeps the desktop
    /// anchor and never forces an IDR. A moving input cancels the request.
    /// Trigger on a host event, not on every tick.
    pub fn request_refinement(&mut self) -> bool {
        self.refine = !self.force
            && (matches!(self.mode, Some(Mode::Video(_)))
                || (self.video_region().is_some() && self.partition == Partition::Auto));
        self.refine
    }

    /// The last **published** lossless record, even while showing video.
    /// A GPU producer can restore its scratch copy after a rejected trial.
    pub fn screen_reference(&self) -> Option<(u32, &[u8])> {
        let (id, enc) = self.screen.as_ref()?;
        Some((*id, enc.reference()?))
    }

    /// A prediction for the next source-to-screen comparison, never a
    /// permission to copy pixels. Disabled during video excursions.
    pub fn screen_motion_hint(&self) -> Option<(i16, i16)> {
        let (tick, enc) = self.screen.as_ref()?;
        (*tick == self.last_sent)
            .then(|| enc.motion_hint())
            .flatten()
    }

    /// Explicit fallback if the negotiated backend becomes unavailable.
    /// The application must be willing to accept a full lossless refresh.
    pub fn disable_video(&mut self) {
        self.video = None;
        self.partition = Partition::Whole;
        self.request_refresh();
    }

    /// Like [`Self::submit`], with session headers on the first message and
    /// after refresh. Carry `key` out of band. HOLD consumes no message number.
    /// Use this for the entire stream, not interchangeably with raw records.
    pub fn submit_framed(
        &mut self,
        rgb: &[u8],
        budget: Budget,
        force_key: bool,
        backend: &mut impl VideoEncoder,
    ) -> Result<Option<FramePacket>> {
        if force_key && self.last_sent != 0 {
            self.request_refresh();
        }
        Ok(self.submit(rgb, budget, backend)?.into_framed())
    }

    pub fn submit(
        &mut self,
        rgb: &[u8],
        budget: Budget,
        backend: &mut impl VideoEncoder,
    ) -> Result<Decision> {
        if rgb.len() != self.session.size().bytes() {
            return Err(bad("RGB length mismatch"));
        }
        // The lossless encoder already owns the last exact screen source.
        // Only video needs a separate host shadow. Never use the frozen
        // screen as the last displayed source while a video is playing.
        let (previous, damage) = match (&mut self.screen, self.mode) {
            (Some((id, enc)), Some(Mode::Screen)) if *id == self.last_sent => {
                // The exact HOLD comparison is also the strip mask for Core.
                let damage = enc.compare(rgb)?;
                (enc.reference().unwrap(), Some((*id, damage)))
            }
            _ => (self.last_source.as_slice(), None),
        };
        let identical = damage.map_or_else(|| rgb == previous, |(_, d)| d.strips == 0);
        let features = if !identical && !self.force && self.video.is_some() {
            policy::analyze(self.session.size(), rgb, previous, &self.frozen)
        } else {
            Features::default()
        };
        let old_mode = self.mode;
        let frame = self.process(
            identical,
            features,
            budget,
            &mut Host {
                rgb,
                backend,
                damage,
            },
        )?;
        if frame.packet.is_some() {
            if !matches!(frame.mode, Mode::Video(_)) || self.screen.is_none() {
                self.frozen.clear();
            } else if old_mode != Some(frame.mode) || self.frozen.is_empty() {
                if let Some((_, pixels)) = self.screen_reference() {
                    self.frozen = policy::snapshot(self.session.size(), pixels);
                }
            }
            self.last_source.clear();
            if frame.mode != Mode::Screen {
                self.last_source.extend_from_slice(rgb);
            }
        }
        Ok(frame)
    }

    pub fn submit_surface(
        &mut self,
        observation: Observation,
        budget: Budget,
        source: &mut impl Surface,
    ) -> Result<Decision> {
        if observation.size != self.session.size()
            || observation.base != self.last_sent
            || (observation.identical && self.last_sent == 0)
        {
            return Err(bad("wrong surface dimensions or comparison base"));
        }
        let frame = self.process(observation.identical, observation.features, budget, source)?;
        if frame.packet.is_some() {
            // Never compare a later host submission to a stale host shadow.
            self.last_source.clear();
            self.frozen.clear();
        }
        Ok(frame)
    }

    fn process(
        &mut self,
        same: bool,
        features: Features,
        budget: Budget,
        source: &mut impl Surface,
    ) -> Result<Decision> {
        let tick = self
            .tick
            .checked_add(1)
            .ok_or_else(|| bad("start a new session"))?;
        match self.choose(tick, same, features, budget, source) {
            Ok(mut frame) => {
                if frame.packet.is_some() {
                    if self.last_sent == 0 || self.force {
                        frame.restart = Some(self.session);
                    }
                    if matches!(frame.mode, Mode::Video(_)) && self.mode != Some(frame.mode) {
                        self.video_since = tick;
                    }
                    self.mode = Some(frame.mode);
                    self.last_sent = tick;
                    self.force = false;
                }
                self.tick = tick;
                Ok(frame)
            }
            Err(e) => {
                // A stateful backend may have consumed a frame without
                // returning a usable packet. Do not chain from that state.
                self.request_refresh();
                Err(e)
            }
        }
    }

    fn candidate(
        &mut self,
        tick: u32,
        same: bool,
        features: Features,
        source: &mut impl Surface,
    ) -> Result<Option<Region>> {
        match self.partition {
            Partition::Fixed(r) => return Ok(Some(r)),
            Partition::Whole => return Ok(None),
            Partition::Auto => {}
        }
        if let Some(active) = self.video_region() {
            return Ok(Some(active));
        }
        if same
            || self.force
            || tick < self.next_probe
            || !(15..=710).contains(&features.novel)
            || features.flat < 180
        {
            return Ok(None);
        }
        let in_video = matches!(self.mode, Some(Mode::Video(_)));
        let recovered = if in_video && self.last_source.is_empty() {
            source.previous_capture()?
        } else {
            None
        };
        let prev = recovered
            .as_deref()
            .unwrap_or_else(|| self.previous_pixels());
        if prev.is_empty() {
            return Ok(None);
        }
        self.check_rgb(prev)?;
        let rgb = source.rgb()?;
        self.check_rgb(rgb)?;
        let rect = spatial::detect(self.session.size(), rgb, prev);
        if rect.is_none() && in_video {
            // Bound staging reads while a natural full-size video happens
            // to resemble a mixed desktop.
            self.next_probe = tick.saturating_add(u32::from(self.session.fps()).div_ceil(5));
        }
        Ok(rect)
    }

    fn choose(
        &mut self,
        tick: u32,
        same: bool,
        features: Features,
        budget: Budget,
        source: &mut impl Surface,
    ) -> Result<Decision> {
        let in_video = matches!(self.mode, Some(Mode::Video(_)));
        let refine = std::mem::take(&mut self.refine) && same;
        let active = self.video_region();
        if !same {
            self.idle_trial = false;
        }
        let candidate =
            if self.video.is_some() && budget.delta > SPATIAL_OVERHEAD && source.supports_regions()
            {
                self.candidate(tick, same, features, source)?
            } else {
                None
            };
        if let Some(r) = candidate {
            let mut status = RegionStatus::default();
            if active == Some(r) && !self.force {
                self.quiet = if same {
                    self.quiet.saturating_add(1)
                } else {
                    0
                };
                if same
                    && !refine
                    && (self.quiet < 4 || self.idle_trial || self.partition != Partition::Auto)
                {
                    return Ok(self.hold(tick, features));
                }
                status = match source.region_status(r) {
                    Some(s) => s,
                    None => {
                        let rgb = source.rgb()?;
                        self.check_rgb(rgb)?;
                        spatial::status(self.session.size(), r, rgb, self.previous_pixels())
                    }
                };
                status.unchanged |= same;
            }
            let reveal = active == Some(r)
                && !self.force
                && self.partition == Partition::Auto
                && (same || status.desktop_like);
            if !reveal {
                if let Some(frame) = self.split(tick, r, status, features, budget, source)? {
                    return Ok(frame);
                }
                // The desktop itself was over budget. Do not re-encode
                // the entire composite with Core before falling back.
                self.next_probe = tick.saturating_add(u32::from(self.session.fps()).div_ceil(5));
                return self.full_video(tick, features, Reason::OverBudget, source);
            }
        }
        let mut reason = Reason::ScreenOnly;
        let mut attempt = self.video.is_none();
        if active.is_some() {
            attempt = true;
            reason = Reason::Reveal;
            self.retry = policy::Retry::default();
        } else if self.force {
            reason = Reason::Refresh;
            attempt |= !in_video;
        } else if self.video.is_some() {
            if in_video {
                self.quiet = if same || features.screen_like() {
                    self.quiet.saturating_add(1)
                } else {
                    0
                };
                // Two successive UI updates are stronger evidence than a
                // paused movie. Preserve the reversal guard for a short
                // excursion over the frozen desktop.
                let settled = !same && features.frozen_match < 980 && self.quiet >= 2;
                attempt = refine || ((settled || self.quiet >= 4) && !self.idle_trial);
                // A cut back to a known desktop can cost a large video frame
                // for only a few changed glyphs. Still verify the actual delta.
                reason = if self.screen.is_some()
                    && tick - self.video_since >= 4
                    && features.changed >= 300
                    && features.frozen_match >= 980
                {
                    attempt = true;
                    Reason::FrozenMatch
                } else if attempt {
                    Reason::Resume
                } else {
                    Reason::Hysteresis
                };
            } else {
                attempt = if self.screen.is_none() {
                    features.flat >= 550
                } else {
                    features.novel < 220
                };
                reason = if attempt {
                    Reason::Screen
                } else {
                    Reason::Motion
                };
            }
        }

        if attempt && (!same || self.force || in_video || active.is_some()) {
            // Try the frozen predictor first. A different desktop, or an
            // idle reveal, can outgrow a delta even when a new anchor fits.
            let restart = budget.refresh > budget.delta
                && ((reason == Reason::Resume && (same || features.frozen_match < 600))
                    || (reason == Reason::Reveal && same));
            let delta = self.screen.is_some() && !restart;
            let limit = if delta { budget.delta } else { budget.refresh };
            if self.video.is_some() && limit < OVERHEAD + 10 {
                // Even the smallest empty screen delta cannot fit. No pixel read.
                self.idle_trial = same;
                reason = Reason::OverBudget;
            } else if self.video.is_some()
                && !refine
                && !self.retry.allows(tick, budget, features, same)
            {
                reason = Reason::Deferred;
            } else {
                if let Some((base, packet, reason)) =
                    self.trial(tick, source, budget, restart, reason, features)?
                {
                    self.next_probe = 0;
                    self.quiet = 0;
                    self.retry = policy::Retry::default();
                    return Ok(Decision {
                        restart: None,
                        tick,
                        base,
                        mode: Mode::Screen,
                        reason,
                        features,
                        packet: Some(packet),
                    });
                }
                self.retry
                    .failed(tick, self.session.fps(), budget, features, delta);
                self.idle_trial = same;
                reason = Reason::OverBudget;
            }
        }
        if same
            && !self.force
            && (active.is_none() || (candidate.is_some() && self.partition == Partition::Auto))
        {
            self.idle_trial |= active.is_some();
            return Ok(self.hold(tick, features));
        }
        self.full_video(tick, features, reason, source)
    }

    fn previous_pixels(&self) -> &[u8] {
        if self.mode == Some(Mode::Screen) {
            self.screen_reference().map_or(&[], |(_, p)| p)
        } else {
            &self.last_source
        }
    }

    fn check_rgb(&self, pixels: &[u8]) -> Result<()> {
        if pixels.len() != self.session.size().bytes() {
            return Err(bad("invalid surface length"));
        }
        Ok(())
    }

    fn hold(&self, tick: u32, features: Features) -> Decision {
        Decision {
            restart: None,
            tick,
            base: 0,
            mode: self.mode.unwrap(),
            reason: Reason::Hold,
            features,
            packet: None,
        }
    }

    fn full_video(
        &self,
        tick: u32,
        features: Features,
        reason: Reason,
        source: &mut impl Surface,
    ) -> Result<Decision> {
        let mode = Mode::Video(self.video.ok_or_else(|| bad("no video backend"))?);
        let reset = self.force || self.mode != Some(mode);
        let au = source.video(reset)?;
        if reset && !au.key {
            return Err(bad("video transition requires key"));
        }
        let base = if au.key { 0 } else { self.last_sent };
        let packet = self.session.wrap(tick, base, mode, &au.bytes)?;
        Ok(Decision {
            restart: None,
            tick,
            base,
            mode,
            reason,
            features,
            packet: Some(packet),
        })
    }

    fn split(
        &mut self,
        tick: u32,
        rect: Region,
        status: RegionStatus,
        features: Features,
        budget: Budget,
        source: &mut impl Surface,
    ) -> Result<Option<Decision>> {
        let size = self.session.size();
        let (base, prev) = self
            .screen
            .as_ref()
            .map_or((0, &[][..]), |(id, enc)| (*id, enc.reference().unwrap()));
        let reset = self.force || self.video_region() != Some(rect) || base == 0;
        let unchanged = status.unchanged;
        let damage = if !reset && status.desktop_unchanged {
            None
        } else {
            let rgb = source.desktop(rect)?;
            self.check_rgb(rgb)?;
            spatial::substrate(
                size,
                rect,
                rgb,
                prev,
                &mut self.substrate,
                base != 0 && self.substrate_tick == base,
            )
        };
        let mut seed = false;
        let mut screen = Vec::new();
        let mut staged = None;
        if let Some(damage) = damage {
            self.substrate_tick = 0;
            let room = if base == 0 {
                budget.refresh
            } else {
                budget.delta
            }
            .min(self.session.max_record())
            .saturating_sub(SPATIAL_OVERHEAD);
            let options = riv_core::Options {
                workers: SCREEN_WORKERS,
                ..Default::default()
            };
            if base == 0 && features.seed_candidate(size) {
                if let Some(bytes) = columns::encode(size, &self.substrate, room)? {
                    seed = true;
                    screen = bytes;
                    self.screen = Some((
                        tick,
                        riv_core::Encoder::from_seed(size, options, &self.substrate)?,
                    ));
                }
            }
            if !seed {
                let (id, enc) = self
                    .screen
                    .get_or_insert_with(|| (0, riv_core::Encoder::new(size, options)));
                // Keep the graphics context on its owner thread. Only a
                // continuing crop can be speculative: if the trial fails
                // we transition to a full-size independent picture.
                let mut encode =
                    || enc.try_encode_into(&self.substrate, Some(damage), room, &mut screen);
                let speculate = SCREEN_WORKERS > 1 && !unchanged && !reset;
                let admitted = if speculate && size.bytes() >= 512 * 1024 {
                    if self.screen_lane.is_none() {
                        self.screen_lane = Some(
                            rayon_core::ThreadPoolBuilder::new()
                                .num_threads(1)
                                .thread_name(|_| "riv-substrate".into())
                                .build()
                                .map_err(std::io::Error::other)?,
                        );
                    }
                    let mut result = None;
                    staged = Some(self.screen_lane.as_ref().unwrap().in_place_scope(|scope| {
                        scope.spawn(|_| result = Some(encode()));
                        source.video_region(rect, false)
                    })?);
                    result.unwrap()?
                } else {
                    encode()?
                };
                if !admitted {
                    if base == 0 {
                        self.screen = None;
                    }
                    return Ok(None);
                }
                *id = tick;
            }
            self.substrate_tick = tick;
        } else if unchanged {
            return Ok(Some(self.hold(tick, features)));
        }
        let mut video_base = self.video_tick;
        let bytes = if unchanged {
            Vec::new()
        } else {
            let unit = match staged {
                Some(unit) => unit,
                None => source.video_region(rect, reset)?,
            };
            if unit.bytes.is_empty() || (reset && !unit.key) {
                return Err(bad("invalid spatial video transition"));
            }
            if unit.key {
                video_base = 0;
            }
            self.video_tick = tick;
            unit.bytes
        };
        let packet = self.session.spatial_packet(
            tick,
            base,
            rect,
            &screen,
            seed,
            Overlay {
                base: video_base,
                data: &bytes,
            },
        )?;
        self.quiet = 0;
        self.retry = policy::Retry::default();
        self.idle_trial = false;
        Ok(Some(Decision {
            restart: None,
            tick,
            base,
            mode: Mode::Spatial(rect),
            reason: Reason::Spatial,
            features,
            packet: Some(packet),
        }))
    }

    fn trial(
        &mut self,
        tick: u32,
        source: &mut impl Surface,
        budget: Budget,
        restart: bool,
        reason: Reason,
        features: Features,
    ) -> Result<Option<(u32, Vec<u8>, Reason)>> {
        let size = self.session.size();
        let room = |limit: usize| {
            if self.video.is_none() {
                usize::MAX
            } else {
                limit.saturating_sub(OVERHEAD)
            }
        };
        let damage = source.screen_damage();
        let rgb = source.rgb()?;
        if let Some((id, enc)) = &mut self.screen {
            let damage = damage.filter(|(base, _)| base == id).map(|(_, d)| d);
            let base = *id;
            if let Some(packet) = self.session.screen_packet(tick, base, |out| {
                enc.try_encode_into(rgb, damage, room(budget.delta), out)
            })? {
                *id = tick;
                return Ok(Some((base, packet, reason)));
            }
            if !restart {
                return Ok(None);
            }
        }

        // A seed may run out of dictionary entries or exceed the byte cap.
        // Give ordinary strips the same opportunity before switching to
        // video. Neither trial may replace a published predictor on failure.
        let room = room(budget.refresh);
        let options = riv_core::Options {
            workers: SCREEN_WORKERS,
            ..Default::default()
        };
        if self.video.is_some() && features.seed_candidate(size) {
            if let Some(data) = columns::encode(size, rgb, room)? {
                let packet = self.session.wrap_seed(tick, &data)?;
                self.screen = Some((tick, riv_core::Encoder::from_seed(size, options, rgb)?));
                return Ok(Some((0, packet, Reason::ColumnSeed)));
            }
        }
        let mut enc = riv_core::Encoder::new(size, options);
        let Some(packet) = self
            .session
            .screen_packet(tick, 0, |out| enc.try_encode_into(rgb, None, room, out))?
        else {
            return Ok(None);
        };
        self.screen = Some((tick, enc));
        Ok(Some((0, packet, reason)))
    }
}
