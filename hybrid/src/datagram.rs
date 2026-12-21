//! Optional fragmentation for an authenticated datagram transport.
//! Protect each record independently; never wait for a future capture.
//! The host owns ordering, pacing, retransmission, replay protection, and
//! hard bounds on simultaneous assemblies and their lifetimes.
use crate::{bad, Session, OVERHEAD};
use std::io::Result;
use std::ops::Range;

pub const MAX_DATAGRAM: usize = 1200;
const HEADER: usize = 4 + 4 + 2 + 1;
const TRAILER: usize = 4;
const BODY: usize = MAX_DATAGRAM - HEADER - TRAILER;

/// A group tolerates one missing datagram. Smaller groups cost more bytes.
/// For a single-fragment update, enabling parity duplicates that update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    None,
    Xor(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    session: Session,
    len: usize,
    width: u8,
}

fn xor(dst: &mut [u8], src: &[u8]) {
    for (a, b) in dst.iter_mut().zip(src) {
        *a ^= *b;
    }
}

impl Layout {
    /// Plan before sending. `len` includes the record envelope. Invalid lengths
    /// and group widths are rejected before allocating any assembly buffers.
    pub fn new(session: Session, len: usize, protection: Protection) -> Result<Self> {
        if len <= OVERHEAD || len > session.max_record() {
            return Err(bad("invalid datagram record length"));
        }
        let width = match protection {
            Protection::None => 0,
            Protection::Xor(w @ 2..=32) => w,
            Protection::Xor(_) => return Err(bad("invalid XOR group size")),
        };
        Ok(Self {
            session,
            len,
            width,
        })
    }

    pub fn data_count(self) -> usize {
        self.len.div_ceil(BODY)
    }

    pub fn record_bytes(self) -> usize {
        self.len
    }

    pub fn protection(self) -> Protection {
        match self.width {
            0 => Protection::None,
            width => Protection::Xor(width),
        }
    }

    pub fn parity_count(self) -> usize {
        if self.width == 0 {
            0
        } else {
            self.data_count().div_ceil(self.width as usize)
        }
    }

    /// Exact application bytes including all headers, CRCs and parity.
    /// Add the host's own transport overhead separately.
    pub fn wire_bytes(self) -> usize {
        let n = self.data_count();
        let g = self.parity_count();
        self.len + (n + g) * (HEADER + TRAILER) + g * (self.len / n) + g.min(self.len % n)
    }

    /// Include a host-supplied per-datagram envelope (e.g. IP/UDP and
    /// authentication). This does not include future retransmissions.
    pub fn total_bytes(self, overhead: usize) -> usize {
        self.wire_bytes()
            .saturating_add(overhead.saturating_mul(self.data_count() + self.parity_count()))
    }

    /// Keep parity only when it fits the transport's current byte credit.
    /// This never drops mandatory data. If the result still exceeds credit,
    /// retain the record and wait for the host's pacer.
    pub fn with_credit(self, credit: usize, overhead: usize) -> Self {
        if self.total_bytes(overhead) <= credit {
            self
        } else {
            Self { width: 0, ..self }
        }
    }

    // Split evenly so a record just over one fragment needs only half a
    // fragment of parity. The first member of each group is its longest.
    fn range(self, i: usize) -> Range<usize> {
        let n = self.data_count();
        let (short, extra) = (self.len / n, self.len % n);
        let start = i * short + i.min(extra);
        start..start + short + usize::from(i < extra)
    }

    /// Emit data in order followed by interleaved XOR groups. The buffer
    /// is reused on every call. On a partial write retain the original
    /// record; do not discard it and advance the encoder's reference.
    pub fn send(self, record: &[u8], mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if record.len() != self.len {
            return Err(bad("wrong record length"));
        }
        let tick = self.session.inspect(record)?.tick;
        let n = self.data_count();
        let groups = self.parity_count();
        let mut buf = [0; MAX_DATAGRAM];
        buf[..4].copy_from_slice(&tick.to_be_bytes());
        buf[4..8].copy_from_slice(&(self.len as u32).to_be_bytes());
        buf[10] = self.width;
        for i in 0..n + groups {
            // Even the largest negotiated geometry and smallest group
            // produce fewer than 65536 fragments.
            buf[8..10].copy_from_slice(&(i as u16).to_be_bytes());
            let first = if i < n { i } else { i - n };
            let range = self.range(first);
            let end = HEADER + range.len();
            let body = &mut buf[HEADER..end];
            body.copy_from_slice(&record[range]);
            if i >= n {
                for j in (first + groups..n).step_by(groups) {
                    xor(body, &record[self.range(j)]);
                }
            }
            let checksum = self.session.datagram_crc(&buf[..end]);
            buf[end..end + TRAILER].copy_from_slice(&checksum.to_be_bytes());
            emit(&buf[..end + TRAILER])?;
        }
        Ok(())
    }
}

/// Borrowed validated fragment. The CRC detects corruption, not forgery.
#[derive(Clone, Copy, Debug)]
pub struct Fragment<'a> {
    layout: Layout,
    tick: u32,
    index: usize,
    body: &'a [u8],
}

impl<'a> Fragment<'a> {
    pub fn parse(session: Session, packet: &'a [u8]) -> Result<Self> {
        // Even a single-fragment record contains its envelope and a payload.
        if !(HEADER + TRAILER + OVERHEAD + 1..=MAX_DATAGRAM).contains(&packet.len()) {
            return Err(bad("invalid fragment header"));
        }
        let (bytes, tail) = packet.split_at(packet.len() - TRAILER);
        if session.datagram_crc(bytes).to_be_bytes() != tail {
            return Err(bad("fragment checksum mismatch"));
        }
        let tick = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        let len = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let index = u16::from_be_bytes(bytes[8..10].try_into().unwrap()) as usize;
        let layout = Layout::new(
            session,
            len,
            match bytes[10] {
                0 => Protection::None,
                w => Protection::Xor(w),
            },
        )?;
        let n = layout.data_count();
        if tick == 0 || index >= n + layout.parity_count() {
            return Err(bad("invalid fragment index or tick"));
        }
        let body = &bytes[HEADER..];
        if body.len() != layout.range(index % n).len() {
            return Err(bad("invalid fragment size"));
        }
        Ok(Self {
            layout,
            tick,
            index,
            body,
        })
    }

    pub fn tick(self) -> u32 {
        self.tick
    }
    pub fn index(self) -> usize {
        self.index
    }
    pub fn layout(self) -> Layout {
        self.layout
    }
}

// Interleaving assigns index i to group i % groups and bit i / groups.
// Width is bounded by 32, so testing for a sole hole needs no member scan.
struct Group {
    holes: u32,
    parity: Option<Box<[u8]>>,
}

/// One in-flight picture. Data goes directly to its final offset. A group
/// retains at most one parity payload, and only while it has multiple holes.
pub struct Assembly {
    tick: u32,
    layout: Layout,
    data: Vec<u8>,
    groups: Vec<Group>,
    left: usize,
    repaired: usize,
}

impl Assembly {
    /// Reserve a slot using an already validated fragment, then `push` that
    /// fragment as well. `max_record` bounds the contiguous record allocation;
    /// account for parity and metadata separately in the host's pool.
    pub fn new(first: Fragment<'_>, max_record: usize) -> Result<Self> {
        let layout = first.layout;
        if layout.len > max_record {
            return Err(bad("record exceeds assembly limit"));
        }
        let n = layout.data_count();
        // Unprotected records use the same bitmap layout, without parity.
        let count = layout.parity_count().max(n.div_ceil(32));
        let groups = (0..count)
            .map(|g| Group {
                holes: u32::MAX >> (32 - (n - g).div_ceil(count)),
                parity: None,
            })
            .collect();
        Ok(Self {
            tick: first.tick,
            layout,
            data: vec![0; layout.len],
            groups,
            left: n,
            repaired: 0,
        })
    }

    /// Data indices still needed for selective retransmission. Parity
    /// fragments are never required for completion.
    pub fn missing(&self) -> impl Iterator<Item = usize> + '_ {
        let count = self.groups.len();
        let n = if self.left == 0 {
            0
        } else {
            self.layout.data_count()
        };
        (0..n).filter(move |&i| self.groups[i % count].holes & (1 << (i / count)) != 0)
    }

    pub fn repaired(&self) -> usize {
        self.repaired
    }

    /// Returns a CRC-checked record exactly once. Do not apply it ahead
    /// of its dependencies. Discard this slot on error, not the display.
    pub fn push(&mut self, piece: Fragment<'_>) -> Result<Option<Vec<u8>>> {
        if piece.tick != self.tick || piece.layout != self.layout {
            return Err(bad("fragment from another record"));
        }
        if self.left == 0 {
            return Ok(None);
        }
        let n = self.layout.data_count();
        let count = self.groups.len();
        let i = piece.index;
        let g = if i < n { i % count } else { i - n };
        let group = &mut self.groups[g];
        if i < n {
            let bit = 1 << (i / count);
            let dest = &mut self.data[self.layout.range(i)];
            if group.holes & bit == 0 {
                if dest != piece.body {
                    return Err(bad("conflicting data fragment"));
                }
                return Ok(None);
            }
            dest.copy_from_slice(piece.body);
            group.holes &= !bit;
            self.left -= 1;
        } else {
            if let Some(prior) = group.parity.as_deref() {
                if prior != piece.body {
                    return Err(bad("conflicting parity fragment"));
                }
                return Ok(None);
            }
            if group.holes == 0 {
                return Ok(None);
            }
            group.parity = Some(piece.body.into());
        }
        if group.holes.is_power_of_two() {
            if let Some(mut bytes) = group.parity.take() {
                let hole = g + group.holes.trailing_zeros() as usize * count;
                for j in (g..n).step_by(count) {
                    if j != hole {
                        xor(&mut bytes, &self.data[self.layout.range(j)]);
                    }
                }
                let range = self.layout.range(hole);
                if bytes[range.len()..].iter().any(|&b| b != 0) {
                    return Err(bad("nonzero parity padding"));
                }
                self.data[range.clone()].copy_from_slice(&bytes[..range.len()]);
                group.holes = 0;
                self.repaired += 1;
                self.left -= 1;
            }
        }
        if self.left != 0 {
            return Ok(None);
        }
        if self.layout.session.inspect(&self.data)?.tick != self.tick {
            return Err(bad("assembled tick mismatch"));
        }
        Ok(Some(std::mem::take(&mut self.data)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Mode, Size, Video};

    fn session() -> Session {
        Session::new(42, Size::new(640, 360).unwrap(), 120, Some(Video::Av1)).unwrap()
    }

    fn record(n: usize) -> Vec<u8> {
        let payload: Vec<_> = (0..n - OVERHEAD)
            .map(|i| (i * 19 + i / 113) as u8)
            .collect();
        session()
            .wrap(9, 7, Mode::Video(Video::Av1), &payload)
            .unwrap()
    }

    fn split(data: &[u8], mode: Protection) -> Vec<Vec<u8>> {
        let layout = Layout::new(session(), data.len(), mode).unwrap();
        let mut packets = Vec::new();
        layout
            .send(data, |p| {
                assert!(p.len() <= MAX_DATAGRAM);
                packets.push(p.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(packets.len(), layout.data_count() + layout.parity_count());
        assert_eq!(
            packets.iter().map(Vec::len).sum::<usize>(),
            layout.wire_bytes()
        );
        packets
    }

    fn parse(p: &[u8]) -> Fragment<'_> {
        Fragment::parse(session(), p).unwrap()
    }

    fn seal(p: &mut [u8]) {
        let n = p.len() - TRAILER;
        let checksum = session().datagram_crc(&p[..n]);
        p[n..].copy_from_slice(&checksum.to_be_bytes());
    }

    #[test]
    fn datagrams_start_with_the_tick_and_use_disjoint_lengths() {
        use crate::rate::Feedback;

        let s = session();
        let parts = split(&record(14), Protection::Xor(8));
        assert_eq!(
            parts[0],
            [
                0, 0, 0, 9, 0, 0, 0, 14, 0, 0, 8, 0, 0, 0, 9, 0, 0, 0, 7, 2, 0, 0xf0, 0x79, 0x3b,
                0xeb, 0x2f, 0x07, 0xd0, 0x45
            ]
        );
        let ack = Feedback {
            tick: 9,
            arrival_us: Some(123456789),
            frames: 60,
            stalled: 3,
        }
        .encode(s)
        .unwrap();
        assert_eq!(
            ack,
            [0, 0, 0, 9, 0, 0, 0, 0, 7, 0x5b, 0xcd, 0x15, 0, 60, 0, 3, 0x38, 0xb0, 0xd0, 0x27]
        );
        assert!(Fragment::parse(s, &ack).is_err());
        assert!(Feedback::decode(s, &parts[0]).is_err());
        assert_eq!(
            split(&record(1185), Protection::None)[0].len(),
            MAX_DATAGRAM
        );
        assert_eq!(split(&record(1186), Protection::None).len(), 2);
    }

    #[test]
    fn matching_fields_do_not_make_a_record_a_receipt() {
        use crate::rate::Feedback;

        let s = session();
        let video = s.wrap(9, 0, Mode::Video(Video::Av1), &[0; 7]).unwrap();
        let ack = Feedback {
            tick: 9,
            arrival_us: Some(0x0200_0000),
            frames: 0,
            stalled: 0,
        }
        .encode(s)
        .unwrap();
        assert_eq!(video[..16], ack[..16]);
        assert!(Feedback::decode(s, &video).is_err());
        assert!(s.inspect(&ack).is_err());
    }

    #[test]
    fn all_fragment_boundaries_reorder_duplicates_and_single_erasures() {
        for len in [
            14,
            BODY - 1,
            BODY,
            BODY + 1,
            2 * BODY + 3,
            17 * BODY,
            31 * BODY + 1,
            65 * BODY - 1,
        ] {
            let data = record(len);
            for mode in [
                Protection::None,
                Protection::Xor(2),
                Protection::Xor(16),
                Protection::Xor(32),
            ] {
                let parts = split(&data, mode);
                let layout = parse(&parts[0]).layout();
                for erased in 0..=parts.len() {
                    let mut rx = Assembly::new(parse(&parts[0]), len).unwrap();
                    let mut delivered = 0;
                    for (i, part) in parts.iter().enumerate().rev() {
                        if i == erased {
                            continue;
                        }
                        let piece = parse(part);
                        assert_eq!((piece.index(), piece.tick()), (i, 9));
                        for _ in 0..2 {
                            if let Some(packet) = rx.push(piece).unwrap() {
                                assert_eq!(packet, data);
                                delivered += 1;
                            }
                        }
                    }
                    if mode == Protection::None && erased < layout.data_count() {
                        assert_eq!(delivered, 0);
                        assert_eq!(rx.missing().collect::<Vec<_>>(), [erased]);
                    } else {
                        assert_eq!(delivered, 1);
                        assert_eq!(rx.missing().count(), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn adjacent_losses_repair_but_a_second_hole_in_a_group_needs_retransmission() {
        let data = record(BODY * 17 - 5);
        let parts = split(&data, Protection::Xor(8));
        assert_eq!(parse(&parts[0]).layout().parity_count(), 3);
        for missing in [[4, 5, 6], [4, 5, 7]] {
            let mut rx = Assembly::new(parse(&parts[0]), data.len()).unwrap();
            let mut result = None;
            for (i, p) in parts.iter().enumerate() {
                if !missing.contains(&i) {
                    result = rx.push(parse(p)).unwrap().or(result);
                }
            }
            if missing[2] == 7 {
                assert!(result.is_none());
                assert_eq!(rx.missing().collect::<Vec<_>>(), [4, 7]);
                result = rx.push(parse(&parts[4])).unwrap();
                assert_eq!(rx.repaired(), 2);
            } else {
                assert_eq!(rx.repaired(), 3);
            }
            assert_eq!(result.unwrap(), data);
        }
    }

    #[test]
    fn reject_bad_layout_corruption_and_cross_record_splices() {
        let s = session();
        for width in [0, 1, 33, 255] {
            assert!(Layout::new(s, BODY, Protection::Xor(width)).is_err());
        }
        let max = Session::new(1, Size::new(4096, 2304).unwrap(), 240, None).unwrap();
        let l = Layout::new(max, max.max_record(), Protection::Xor(2)).unwrap();
        assert!(l.data_count() + l.parity_count() <= u16::MAX as usize);
        for len in [0, OVERHEAD, s.max_record() + 1, usize::MAX] {
            assert!(Layout::new(s, len, Protection::None).is_err());
        }
        let parts = split(&record(2 * BODY - 1), Protection::Xor(4));
        let first = parse(&parts[0]);
        assert!(Assembly::new(first, BODY).is_err());
        let other = Session::new(42, s.size(), s.fps(), Some(Video::Hevc)).unwrap();
        assert!(Fragment::parse(other, &parts[0]).is_err());
        for end in 0..parts[0].len() {
            assert!(Fragment::parse(s, &parts[0][..end]).is_err());
        }
        for index in [0, 4, 8, 10, HEADER, BODY] {
            let mut bad = parts[0].clone();
            bad[index] ^= 1;
            assert!(Fragment::parse(s, &bad).is_err());
        }
        let mut zero_tick = parts[0].clone();
        zero_tick[..4].fill(0);
        seal(&mut zero_tick);
        assert!(Fragment::parse(s, &zero_tick).is_err());
        for i in [4, 8, 10] {
            let mut bad = parts[0].clone();
            bad[i] = 255;
            seal(&mut bad);
            assert!(Fragment::parse(s, &bad).is_err());
        }
        let mut rx = Assembly::new(first, s.max_record()).unwrap();
        assert!(rx.push(first).unwrap().is_none());
        for i in [3, HEADER] {
            let mut bad = parts[0].clone();
            bad[i] ^= 1;
            seal(&mut bad);
            assert!(rx.push(parse(&bad)).is_err());
        }
        // The per-fragment CRC can be correct while the reconstructed
        // record, or the implied zero padding, is incorrect.
        for i in [HEADER, MAX_DATAGRAM - TRAILER - 1] {
            let mut rx = Assembly::new(first, s.max_record()).unwrap();
            rx.push(first).unwrap();
            let mut bad = parts[2].clone();
            bad[i] ^= 1;
            seal(&mut bad);
            assert!(rx.push(parse(&bad)).is_err());
        }
    }

    #[test]
    fn parity_credit_includes_outer_headers_but_never_discards_data() {
        let n = 16 * BODY - 1;
        let layout = Layout::new(session(), n, Protection::Xor(8)).unwrap();
        let bytes = layout.wire_bytes() + 18 * 28;
        assert_eq!(layout.total_bytes(28), bytes);
        assert_eq!(layout.with_credit(bytes, 28), layout);
        let plain = layout.with_credit(bytes - 1, 28);
        assert_eq!(plain.protection(), Protection::None);
        assert_eq!(plain.total_bytes(28), n + 16 * 43);
        assert_eq!(plain.record_bytes(), n);
        assert_eq!(layout.with_credit(0, 28), plain);
        assert_eq!(layout.total_bytes(usize::MAX), usize::MAX);
    }
}
