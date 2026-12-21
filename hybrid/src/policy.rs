use crate::Size;

/// Admission limits for a screen record, including its envelope.
/// Not a video VBV or a congestion controller.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub refresh: usize,
    pub delta: usize,
}

impl Budget {
    pub fn from_link(kbps: u32, fps: u16, burst_ms: u16, queued_bytes: usize) -> Self {
        let capacity = |bytes: u64| bytes.min(usize::MAX as u64) as usize;
        let refresh = capacity(kbps as u64 * burst_ms as u64 / 8);
        let delta = capacity(kbps as u64 * 1000 / (4 * fps.max(1) as u64));
        Self {
            refresh: refresh.saturating_sub(queued_bytes),
            delta: delta.min(refresh).saturating_sub(queued_bytes),
        }
    }
}

/// Fractions of sampled four-pixel runs, in thousandths. These are only
/// routing hints: they can neither suppress a frame nor authorize a copy.
#[derive(Default, Debug, Clone, Copy)]
pub struct Features {
    pub flat: u16,
    pub changed: u16,
    pub novel: u16,
    pub frozen_match: u16,
}

fn probes(size: Size) -> impl Iterator<Item = (usize, usize)> {
    let (w, h) = (size.width(), size.height());
    let columns = w + 1 - w.min(4);
    (0..h).step_by(h.div_ceil(36)).flat_map(move |y| {
        (0..columns)
            .step_by(columns.div_ceil(64))
            .map(move |col| ((col + y * 17) % columns, y))
    })
}

// Snapshot only on entry to video; the lossless encoder retains the full picture.
pub(crate) fn snapshot(size: Size, rgb: &[u8]) -> Vec<u8> {
    let w = size.width();
    let mut out = Vec::with_capacity(64 * 36 * 12);
    for (x, y) in probes(size) {
        let pos = (y * w + x) * 3;
        out.extend_from_slice(&rgb[pos..pos + w.min(4) * 3]);
    }
    out
}

pub(crate) fn analyze(size: Size, rgb: &[u8], prev: &[u8], frozen: &[u8]) -> Features {
    let (w, h) = (size.width(), size.height());
    let len = w.min(4) * 3;
    let mut samples = 0u32;
    let (mut flat, mut changed, mut novel, mut frozen_match) = (0, 0, 0, 0);
    for (x, y) in probes(size) {
        let pos = (y * w + x) * 3;
        let run = &rgb[pos..pos + len];
        let start = samples as usize * len;
        frozen_match += u32::from(frozen.get(start..start + len) == Some(run));
        samples += 1;
        flat += u32::from(run[3..] == run[..len - 3]);
        if prev.is_empty() || run == &prev[pos..pos + len] {
            continue;
        }
        changed += 1;
        // Wide scrolling updates are often exact copies, even when most
        // sample positions changed. Probe both directions before routing.
        let copied = (y.saturating_sub(24)..=(y + 24).min(h - 1)).any(|r| {
            let p = (r * w + x) * 3;
            run == &prev[p..p + len]
        });
        novel += u32::from(!copied);
    }
    let fraction = |n: u32| (1000 * n / samples) as u16;
    Features {
        flat: fraction(flat),
        changed: fraction(changed),
        novel: fraction(novel),
        frozen_match: fraction(frozen_match),
    }
}

impl Features {
    pub(crate) fn screen_like(self) -> bool {
        self.flat >= 550 && (self.changed <= 150 || self.novel <= 50)
    }

    pub(crate) fn seed_candidate(self, size: Size) -> bool {
        // Tiny or nearly solid desktops are cheap as ordinary strips.
        // More link credit is not a reason to skip a useful dictionary.
        size.bytes() >= 128 * 1024 && self.flat < 998
    }
}

/// Negative evidence about the most recent rejected trial. This is a CPU/GPU
/// work governor, never a substitute for measuring an actual packet.
#[derive(Default)]
pub(crate) struct Retry {
    until: u32,
    budget: Option<Budget>,
    delta: bool,
    features: Features,
    strikes: u8,
}

impl Retry {
    pub fn allows(&self, tick: u32, budget: Budget, features: Features, same: bool) -> bool {
        let Some(old) = self.budget else {
            return true;
        };
        // Compare like to like. A return to desktop can use the refresh
        // allowance, but that doesn't mean the link's delta budget grew.
        let allowance = |b: Budget| if self.delta { b.delta } else { b.refresh };
        let before = allowance(old);
        let more_room = allowance(budget) > before.saturating_add(before / 4);
        let simpler = features.flat >= self.features.flat.saturating_add(100);
        // A scroll reversal can land on the frozen image for a single tick.
        // Only a cut (many novel pixels) justifies overriding backoff.
        let closer = features.frozen_match >= 980
            && self.features.frozen_match < 980
            && features.novel >= 220;
        more_room || (!same && (simpler || closer)) || tick >= self.until
    }

    pub fn failed(&mut self, tick: u32, fps: u16, budget: Budget, features: Features, delta: bool) {
        // Count submitted opportunities, not wall time or video bytes.
        // A larger budget or a return to a known desktop can bypass the wait.
        let delay = u32::from(fps) * (4 << self.strikes.min(3));
        self.until = tick.saturating_add(delay);
        self.budget = Some(budget);
        self.delta = delta;
        self.features = features;
        self.strikes = self.strikes.saturating_add(1);
    }
}
