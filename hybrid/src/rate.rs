//! Per-session end-to-end media rate control. Timestamps ending in
//! `_us` are monotonic microseconds, not wall time. The two endpoints do
//! not need a common origin. This does not replace transport congestion control.
use crate::{bad, datagram::MAX_DATAGRAM, Budget, Session};
use std::collections::VecDeque;
use std::io::Result;

const MAX_FLIGHT: usize = 32;
const MAX_WINDOW: usize = 4 * 1024 * 1024;
const MIN_SPAN: u64 = 100_000;
const BASELINE_US: u64 = 10_000_000;
const REPAIR_LOAN_US: u64 = 2_000_000;
const REPAIR_BURST_US: u64 = 250_000;
const FIELDS: usize = 4 + 8 + 2 + 2;
pub const FEEDBACK_SIZE: usize = FIELDS + 4;

/// Cumulative receipt of an actual record (never a HOLD). Arrival is the
/// later of first byte and release of the preceding ordered record, before
/// display. Counts, if present, cover a new non-overlapping report interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feedback {
    pub tick: u32,
    pub arrival_us: Option<u64>,
    pub frames: u16,
    pub stalled: u16,
}

impl Feedback {
    fn validate(self) -> Result<()> {
        if self.tick == 0 || self.stalled > self.frames || self.arrival_us == Some(u64::MAX) {
            return Err(bad("invalid receipt"));
        }
        Ok(())
    }

    /// Optional feedback datagram. Authenticate the enclosing channel; CRC
    /// only detects accidental corruption and cross-session delivery.
    pub fn encode(self, session: Session) -> Result<[u8; FEEDBACK_SIZE]> {
        self.validate()?;
        let mut b = [0; FEEDBACK_SIZE];
        b[..4].copy_from_slice(&self.tick.to_be_bytes());
        b[4..12].copy_from_slice(&self.arrival_us.unwrap_or(u64::MAX).to_be_bytes());
        b[12..14].copy_from_slice(&self.frames.to_be_bytes());
        b[14..16].copy_from_slice(&self.stalled.to_be_bytes());
        let crc = session.datagram_crc(&b[..FIELDS]);
        b[FIELDS..].copy_from_slice(&crc.to_be_bytes());
        Ok(b)
    }

    pub fn decode(session: Session, b: &[u8]) -> Result<Self> {
        if b.len() != FEEDBACK_SIZE
            || session.datagram_crc(&b[..FIELDS]).to_be_bytes() != b[FIELDS..]
        {
            return Err(bad("invalid feedback datagram"));
        }
        let arrival = u64::from_be_bytes(b[4..12].try_into().unwrap());
        let ack = Self {
            tick: u32::from_be_bytes(b[..4].try_into().unwrap()),
            arrival_us: (arrival != u64::MAX).then_some(arrival),
            frames: u16::from_be_bytes(b[12..14].try_into().unwrap()),
            stalled: u16::from_be_bytes(b[14..16].try_into().unwrap()),
        };
        ack.validate()?;
        Ok(ack)
    }
}

#[derive(Debug, Default)]
struct Minimum(VecDeque<(u64, i128)>);

impl Minimum {
    fn push(&mut self, now: u64, value: i128) -> i128 {
        while self.0.back().is_some_and(|p| p.1 >= value) {
            self.0.pop_back();
        }
        self.0.push_back((now, value));
        while self.0.len() > 4096 || now - self.0[0].0 > BASELINE_US {
            self.0.pop_front();
        }
        self.0[0].1
    }
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    tick: u32,
    time: u64,
    before: u64,
    bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    sent: u64,
    acked: u64,
    arrival: u64,
    before: u64,
    queue: u64,
}

impl Sample {
    fn delivery(self, first: Self) -> Option<u32> {
        let span = self.arrival.saturating_sub(first.arrival);
        if span < 1000 {
            return None;
        }
        let kbps = (self.before - first.before) * 8000 / span;
        Some(kbps.min(500_000) as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Initial,
    Ceiling,
    Drain,
    Loss,
    Probe,
}

/// One owner serializes send and feedback events. No wall-clock polling or
/// locks are required. `bitrate_kbps` is the applied target, not goodput.
#[derive(Debug)]
pub struct RateController {
    session: Session,
    floor: u32,
    ceiling: u32,
    rate: u32,
    cause: Change,
    pending: VecDeque<Sent>,
    bytes: usize,
    total: u64,
    last_tick: u32,
    old_path: u32,
    clock: u64,
    min_rtt: Minimum,
    min_delay: Minimum,
    rtt: u64,
    noise: u64,
    samples: VecDeque<Sample>,
    remote_clock: Option<bool>,
    blocked: bool,
    last_cut: u64,
    cut_until: u64,
    next_probe: u64,
    loss_until: u64,
    loss_cut_until: u64,
    merge_until: u64,
    hold_credit: bool,
    packets: f64,
    bottleneck: Option<u32>,
}

impl RateController {
    pub fn new(session: Session, floor_kbps: u32, ceiling_kbps: u32) -> Result<Self> {
        if floor_kbps < 64 || floor_kbps > ceiling_kbps || ceiling_kbps > 500_000 {
            return Err(bad("invalid bitrate range"));
        }
        Ok(Self {
            session,
            floor: floor_kbps,
            ceiling: ceiling_kbps,
            rate: ceiling_kbps,
            cause: Change::Initial,
            pending: VecDeque::with_capacity(MAX_FLIGHT),
            bytes: 0,
            total: 0,
            last_tick: 0,
            old_path: 0,
            clock: 0,
            min_rtt: Minimum::default(),
            min_delay: Minimum::default(),
            rtt: 0,
            noise: 0,
            samples: VecDeque::with_capacity(128),
            remote_clock: None,
            blocked: false,
            last_cut: 0,
            cut_until: 0,
            next_probe: 0,
            loss_until: 0,
            loss_cut_until: 0,
            merge_until: 0,
            hold_credit: false,
            packets: 1.0,
            bottleneck: None,
        })
    }

    pub fn session(&self) -> Session {
        self.session
    }
    pub fn bitrate_kbps(&self) -> u32 {
        self.rate
    }
    pub fn last_change(&self) -> Change {
        self.cause
    }
    pub fn inflight_bytes(&self) -> usize {
        self.bytes
    }
    pub fn inflight(&self) -> usize {
        self.pending.len()
    }
    pub fn queue_us(&self) -> Option<u64> {
        self.samples.back().map(|s| s.queue)
    }
    pub fn oldest_age_us(&self, now_us: u64) -> Option<u64> {
        self.pending.front().map(|s| now_us.saturating_sub(s.time))
    }

    /// A lower cap applies immediately. Raising it does not undo a network cut.
    pub fn set_ceiling(&mut self, kbps: u32) -> Result<()> {
        if !(self.floor..=500_000).contains(&kbps) {
            return Err(bad("invalid bitrate ceiling"));
        }
        self.ceiling = kbps;
        if self.rate > kbps {
            self.rate = kbps;
            self.cause = Change::Ceiling;
            self.last_cut = self.clock;
        }
        Ok(())
    }

    fn period(&self) -> u64 {
        1_000_000 / u64::from(self.session.fps())
    }

    fn frame_bytes(&self, kbps: u32) -> u64 {
        u64::from(kbps) * 125 / u64::from(self.session.fps())
    }

    /// Budget the observed excess queue, not the whole bandwidth-delay
    /// product. Local backlog may be part of that measurement, so use max.
    pub fn budget(&self, burst_ms: u16, queued_bytes: usize) -> Budget {
        let queue = if self.pending.is_empty() {
            0
        } else {
            self.queue_us().unwrap_or(0).saturating_sub(4000)
        };
        let excess = (u64::from(self.rate) * queue / 8000) as usize;
        Budget::from_link(
            self.rate,
            self.session.fps(),
            burst_ms,
            queued_bytes.max(excess),
        )
    }

    pub fn window_bytes(&self) -> usize {
        let base = self.min_rtt.0.front().map_or_else(
            || {
                // A paced sender on a long path may fill its initial window
                // before the first receipt. Grow only with actual sends on
                // this path, never with polling time or HOLD ticks.
                let startup = self
                    .pending
                    .iter()
                    .find(|s| s.tick > self.old_path)
                    .zip(self.pending.back())
                    .map_or(0, |(first, last)| {
                        let span = last.time - first.time;
                        // One key can cost several ordinary slots. Lend at
                        // most one more paced span, never credit on a lone key.
                        let key = first.bytes as u64 * 8000 / u64::from(self.rate);
                        span.saturating_add(key.min(span))
                    });
                startup.clamp(80_000, 200_000)
            },
            |p| p.1 as u64,
        );
        // Ordered receipts may bunch up for a repair RTT. Do not grant
        // this temporary headroom while draining a congested path.
        let slack = if self.clock < self.merge_until && self.clock >= self.cut_until {
            if self.remote_clock == Some(true) {
                base.clamp(32_000, 80_000)
            } else {
                32_000
            }
        } else {
            0
        };
        let extra = (self.period() * 3 / 2 + 3000).clamp(18_000, 45_000) + slack;
        let nominal = self.frame_bytes(self.rate);
        let raw = u64::from(self.rate) * (base.min(2_000_000) + extra) / 8000;
        // Round up to a whole frame. A fractional slot can otherwise
        // deadlock probing on an idle path.
        let mut window = raw.div_ceil(nominal) * nominal;
        if self.hold_credit {
            window = window.min(self.bytes as u64);
        }
        window.clamp(4096, MAX_WINDOW as u64) as usize
    }

    /// Check again with the actual size before publication. Preserve any
    /// already encoded record while waiting. A single large key can progress.
    pub fn can_send(&self, bytes: usize) -> bool {
        self.pending.is_empty()
            || (self.pending.len() < MAX_FLIGHT
                && self.bytes.saturating_add(bytes) <= self.window_bytes())
    }

    pub fn note_blocked(&mut self) {
        self.blocked = true;
    }

    // The byte window absorbs variable-size access units; this second,
    // pre-encode gate guards against filling all that slack with stale
    // captures. Use both the count and the actual utilization, never tick
    // gaps. Only block at the ceiling. While probing, the signal can
    // reduce the cost of a repair loan but cannot stop a new capture.
    fn late_flight(&self) -> bool {
        let Some((_, base)) = self.min_rtt.0.front().copied() else {
            return false;
        };
        if self.remote_clock != Some(true)
            || self.samples.len() < 8
            || self.pending.len() < 2
            || self.clock < self.cut_until
            || (self.rate < self.ceiling && self.clock >= self.merge_until)
        {
            return false;
        }
        let period = self.period();
        let base = base as u64;
        let allowance = period / 2 + 3 * self.noise;
        // A particularly small video unit can depress the minimum RTT.
        // Keep recent ordinary completions, but reject repair-sized spikes.
        let normal = self
            .samples
            .iter()
            .rev()
            .take(16)
            .filter(|s| s.queue < 16_000)
            .map(|s| s.acked - s.sent)
            .filter(|&rtt| rtt <= base + period + self.noise * 4)
            .max()
            .unwrap_or(base);
        let frames = (base + allowance).max(normal).div_ceil(period);
        let expected = self.frame_bytes(self.rate);
        self.pending.len() as u64 >= frames && self.bytes as u64 * 10 >= frames * expected * 9
    }

    /// Target for the *next* video input. When only repair credit is left,
    /// spend less per picture rather than freeze for an entire repair RTT.
    /// A burst of closely spaced repairs should not repeatedly reconfigure
    /// the encoder. Never change the learned path rate on this signal alone.
    pub fn encoder_kbps(&self) -> u32 {
        if self.clock < self.merge_until
            && self.late_flight()
            && self.merge_until - self.clock < REPAIR_LOAN_US - REPAIR_BURST_US
        {
            (self.rate * 2 / 3).max(self.floor)
        } else {
            self.rate
        }
    }

    /// Non-mutating preflight for hosts with an event-driven wait loop.
    /// On failure call `note_blocked()` once, then wait for fresh credit.
    /// Already encoded data must use `can_send(actual_bytes)` instead.
    pub fn can_start(&self) -> bool {
        let expected = self.frame_bytes(self.encoder_kbps()) as usize;
        self.can_send(expected) && (self.clock < self.merge_until || !self.late_flight())
    }

    /// A false return applies backpressure *before* consuming a source.
    pub fn admit(&mut self) -> bool {
        let ready = self.can_start();
        if !ready {
            self.note_blocked();
        }
        ready
    }

    /// Register actual bytes just before publishing an ordered media record.
    /// Tick gaps (HOLDs) do not count as in flight.
    pub fn on_sent(&mut self, tick: u32, bytes: usize, now_us: u64) -> Result<()> {
        if tick <= self.last_tick
            || now_us < self.clock
            || bytes == 0
            || bytes > 32 * 1024 * 1024
            || !self.can_send(bytes)
        {
            return Err(bad("invalid send or full flight window"));
        }
        self.clock = now_us;
        self.last_tick = tick;
        self.pending.push_back(Sent {
            tick,
            time: now_us,
            before: self.total,
            bytes,
        });
        self.total += bytes as u64;
        self.bytes += bytes;
        self.packets = self.packets * 0.9 + bytes.div_ceil(MAX_DATAGRAM) as f64 * 0.1;
        Ok(())
    }

    fn reset_delay(&mut self) {
        self.samples.clear();
        self.min_delay.0.clear();
        self.noise = 0;
        self.merge_until = 0;
    }

    /// Keep the learned send rate, not measurements from another route.
    /// If abandoned is true, also request an independent refresh on the sender.
    pub fn path_changed(&mut self, abandoned: bool) {
        self.old_path = self.last_tick;
        if abandoned {
            self.pending.clear();
            self.bytes = 0;
        }
        self.min_rtt.0.clear();
        self.reset_delay();
        self.remote_clock = None;
        self.rtt = 0;
        self.packets = 1.0;
        self.blocked = false;
        self.last_cut = 0;
        self.cut_until = 0;
        self.next_probe = 0;
        self.loss_until = 0;
        self.loss_cut_until = 0;
        self.hold_credit = false;
        self.bottleneck = None;
    }

    pub fn on_feedback(&mut self, data: &[u8], now_us: u64) -> Result<bool> {
        self.on_ack(Feedback::decode(self.session, data)?, now_us)
    }

    /// Only an actually transmitted tick can grant cumulative credit.
    /// Duplicate, future, abandoned and HOLD receipts are ignored.
    pub fn on_ack(&mut self, ack: Feedback, now_us: u64) -> Result<bool> {
        ack.validate()?;
        if now_us < self.clock {
            return Err(bad("sender clock went backwards"));
        }
        let Some(i) = self.pending.iter().position(|s| s.tick == ack.tick) else {
            return Ok(false);
        };
        self.clock = now_us;
        let sent = self.pending[i];
        self.pending.drain(..=i);
        self.bytes = (self.total - sent.before - sent.bytes as u64) as usize;
        if sent.tick <= self.old_path {
            return Ok(true);
        }
        let rtt = (now_us - sent.time).min(10_000_000);
        self.min_rtt.push(now_us, rtt.into());
        self.rtt = if self.rtt == 0 {
            rtt
        } else {
            (7 * self.rtt + rtt) / 8
        };
        if ack.frames >= 20 {
            let clean = 1.0 - f64::from(ack.stalled) / f64::from(ack.frames);
            let loss = 1.0 - clean.powf(1.0 / self.packets);
            if loss > 0.02 {
                self.loss_until = now_us.saturating_add(1_000_000);
            }
            if loss > 0.10 && now_us >= self.loss_cut_until {
                self.loss_cut_until = now_us.saturating_add(1_000_000);
                if now_us >= self.cut_until {
                    self.cut(now_us, self.rate * 4 / 5, Change::Loss, 0);
                }
            }
        }
        let remote = ack.arrival_us.is_some();
        self.hold_credit = false;
        let arrival = ack.arrival_us.unwrap_or(now_us);
        if self.remote_clock != Some(remote) {
            self.reset_delay();
            self.remote_clock = Some(remote);
        }
        if let Some(last) = self.samples.back() {
            if arrival < last.arrival
                || arrival - last.arrival > (sent.time - last.sent).saturating_add(BASELINE_US)
            {
                // A discontinuous receiver clock must neither deadlock valid
                // credit nor poison the baseline for subsequent receipts.
                self.reset_delay();
                return Ok(true);
            }
            if sent.time - last.sent > (4 * self.period()).max(300_000) {
                self.samples.clear();
                self.blocked = false;
            } else if arrival == last.arrival && sent.time - last.sent > self.period() / 2 {
                self.merge_until = now_us.saturating_add(REPAIR_LOAN_US);
            }
        }
        let delay = i128::from(arrival) - i128::from(sent.time);
        let min = self.min_delay.push(now_us, delay);
        let queue = (delay - min).min(2_000_000) as u64;
        // Learn short-delay variation only on the clear part of the trace.
        // A congested queue must not train its own threshold upwards.
        if let Some(last) = self.samples.back().filter(|s| s.queue.max(queue) <= 10_000) {
            self.noise = (15 * self.noise + last.queue.abs_diff(queue)) / 16;
        }
        let before = sent.before + if remote { 0 } else { sent.bytes as u64 };
        let sample = Sample {
            sent: sent.time,
            acked: now_us,
            arrival,
            before,
            queue,
        };
        let horizon = (4 * self.period()).max(400_000);
        while self.samples.len() >= 128
            || self
                .samples
                .front()
                .is_some_and(|s| arrival - s.arrival > horizon)
        {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        self.adjust(sample, remote, i == 0);
        Ok(true)
    }

    fn cut(&mut self, now: u64, kbps: u32, cause: Change, queue: u64) {
        let next = kbps.clamp(self.floor, self.rate);
        if next != self.rate {
            self.rate = next;
            self.cause = cause;
        }
        self.last_cut = now;
        self.cut_until = now.saturating_add((self.rtt + queue).clamp(90_000, 700_000));
        self.next_probe = self.cut_until.saturating_add(120_000);
    }

    fn adjust(&mut self, s: Sample, remote: bool, single: bool) {
        let now = s.acked;
        let n = self.samples.len();
        if n < 3 {
            return;
        }
        let prev = self.samples[n - 2];
        let first = self.samples[n - 3];
        let period = self.period();
        let ack_gap = s.acked - prev.acked;
        let arrival_gap = s.arrival - prev.arrival;
        let send_gap = s.sent - prev.sent;
        let standing = prev.queue.min(s.queue);
        let rising = prev.queue > first.queue + 1500 && s.queue > prev.queue + 1500;
        // Old high-rate frames can still be in flight when the path loses
        // capacity a second time. Override cooldown only for two fresh ACK
        // intervals with rising delay and delivery well below the *new* rate.
        let cooling = now < self.cut_until || prev.sent < self.last_cut;
        let further_drop = cooling
            && remote
            && self.cause == Change::Drain
            && first.acked >= self.last_cut
            && rising
            && standing > 16_000
            && s.queue > first.queue + period
            && ack_gap.min(prev.acked - first.acked) > period / 2
            && s.delivery(first).is_some_and(|r| r < self.rate * 3 / 4)
            && s.delivery(prev).is_some_and(|r| r < self.rate * 3 / 4);
        if cooling && !further_drop {
            return;
        }
        let blocked = std::mem::take(&mut self.blocked);
        // A slow completion on an otherwise clear path could be a reverse
        // ACK delay or repair. Hold refill until the next receipt, not a
        // bitrate cut. Never wait on an empty flight or a batched receipt.
        self.hold_credit = remote
            && single
            && self.pending.len() >= 2
            && s.queue.max(prev.queue) < 10_000
            && (period / 2..=period * 2).contains(&send_gap)
            && ack_gap.saturating_sub(arrival_gap.max(send_gap)) > period.max(10_000);
        let draining = s.queue + 3500 < prev.queue || s.queue + 5000 < first.queue;
        let high = if remote { 16_000 } else { 28_000 };
        let testing = self.bottleneck.is_some_and(|cap| self.rate > cap);
        let probe_floor = (3000 + 3 * self.noise).clamp(3500, 12_000);
        // Bursts after a blocked encoder or a repaired loss don't provide
        // two independent delivery intervals. Keep the credit, not a cut.
        let burst = s.sent - first.sent < period
            || ack_gap < period / 4
            // Back-to-back repairs can stretch the first-byte interval
            // by a full RTT while their two completions are close together.
            || (remote && self.rate == self.ceiling && prev.queue < 10_000
                && ack_gap.saturating_mul(2) < arrival_gap
                && prev.acked - first.acked > period * 2)
            || (remote && ack_gap < period.min(arrival_gap / 3))
            || s.arrival == prev.arrival
            || prev.arrival == first.arrival
            || (n >= 4 && self.samples[n - 4].arrival == first.arrival);
        let persistent = n >= 4
            && self.samples[n - 4].queue > high
            && standing.min(first.queue) > high
            && (n < 5 || self.samples[n - 5].arrival != self.samples[n - 4].arrival);
        // After a steep drop the first backlogged frame can cost several
        // frame periods. Require *both* inter-arrival and ACK spacing to
        // expand, and the current frame's service time to have grown too.
        // A delayed reverse ACK or a single repaired loss is insufficient.
        // Do not promote sub-threshold jitter to a single-interval cut.
        let emergency = remote
            && prev.queue < 10_000
            && s.queue >= high
            && s.queue > prev.queue + (period * 2 / 3).max(10_000)
            && arrival_gap > period * 3 / 2
            && ack_gap > period * 5 / 4
            && self
                .min_rtt
                .0
                .front()
                .is_some_and(|p| s.acked - s.sent > p.1 as u64 + s.queue + period / 2)
            && s.delivery(prev).is_some_and(|r| r < self.rate * 7 / 10);
        let pressure = persistent
            || further_drop
            || emergency
            || (remote
                && testing
                && standing > probe_floor
                && s.queue > first.queue + 2500
                && s.delivery(first).is_some_and(|r| r < self.rate))
            || (remote
                && testing
                && standing.min(first.queue) > probe_floor + 1800
                && s.queue > first.queue)
            || (remote
                && standing > 10_000
                // Two moderate samples on a jittery clear path are common.
                // At the cap require the same high-water mark as the
                // emergency detector before starting a new drain cycle.
                && (self.rate < self.ceiling || s.queue >= high)
                && (rising || (blocked && first.queue > 10_000)));
        // A late capture followed by a catch-up frame can make a short
        // queue all by itself. Require another interval unless the delay
        // is already large or persistent. Once below the ceiling, even
        // unevenly timed updates can overload a known bottleneck. Do not
        // postpone drainage there or during a confirmed second drop.
        let compressed_input = remote
            && self.rate == self.ceiling
            && !persistent
            && !further_drop
            && s.queue < 2 * high
            && send_gap.min(prev.sent - first.sent) < period * 3 / 4;
        if pressure && !draining && !burst && !compressed_input {
            // Measure only over the busy tail. `before` aligns the byte count
            // with receiver first-byte timestamps, even for cumulative ACKs.
            let start = if emergency || further_drop {
                prev
            } else {
                first
            };
            let measured = s.delivery(start).unwrap_or(self.rate * 9 / 10);
            // Compressed completions after a repair can temporarily show
            // a large standing delay *and* delivery faster than the source.
            if measured > self.rate * 11 / 10 && !rising {
                return;
            }
            let capacity = measured.clamp(self.floor, self.rate);
            self.bottleneck = Some(capacity);
            self.cut(now, capacity * 9 / 10, Change::Drain, s.queue);
            return;
        }
        if self.hold_credit
            || s.queue > 6500
            || standing > 4000
            || now < self.next_probe
            || now < self.loss_until
            || self.rate >= self.ceiling
            || blocked
        {
            return;
        }
        // Do not use the pre-cut, high-rate tail to justify raising the
        // rate after the user has switched to sparse desktop edits.
        let Some(&start) = self.samples.iter().find(|a| a.sent >= self.last_cut) else {
            return;
        };
        if s.arrival - start.arrival < MIN_SPAN
            || s.delivery(start).unwrap_or(0) < self.rate * 3 / 5
        {
            return; // Application-limited: no bandwidth claim on sparse UI.
        }
        let mut next = self.rate + self.rate / 10 + 30;
        let mut interval = (self.rtt * 2).clamp(160_000, 600_000);
        if let Some(cap) = self.bottleneck {
            if self.rate < cap * 95 / 100 {
                next = next.min(cap * 98 / 100);
                interval = interval.max(450_000);
            } else if self.rate <= cap {
                next = cap * 106 / 100;
                interval = interval.max(240_000);
            } else {
                // NVENC can undershoot for several pictures. A bigger target
                // alone isn't evidence that the bottleneck has disappeared.
                let probe = self
                    .samples
                    .iter()
                    .rev()
                    .find(|a| s.arrival - a.arrival >= 150_000);
                if probe
                    .and_then(|a| s.delivery(*a))
                    .is_some_and(|r| r > cap * 103 / 100)
                {
                    self.bottleneck = None;
                } else {
                    next = self.rate + self.rate / 25;
                    interval = interval.max(250_000);
                }
            }
        }
        self.rate = next.min(self.ceiling);
        self.cause = Change::Probe;
        self.next_probe = now.saturating_add(interval);
    }
}
