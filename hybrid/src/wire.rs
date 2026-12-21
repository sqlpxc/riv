use crate::{bad, Region, Size};
use std::io::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Video {
    Av1 = 2,
    Hevc = 3,
    H264 = 4,
}

impl Video {
    const PREFERENCE: [Self; 3] = [Self::Av1, Self::Hevc, Self::H264];

    pub fn from_id(id: u8) -> Option<Self> {
        Self::PREFERENCE
            .into_iter()
            .find(|codec| *codec as u8 == id)
    }

    /// No common video format means an exact desktop-only session.
    pub fn negotiate(encoders: VideoSet, decoders: VideoSet) -> Option<Self> {
        encoders.intersection(decoders).iter().next()
    }
}

/// Explicit video capabilities. Bit `1 << video_id` denotes support for
/// that wire codec. Zero means no video, never an implicit H.264 baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoSet(u8);

impl VideoSet {
    pub const NONE: Self = Self(0);
    pub const AV1: Self = Self::only(Video::Av1);
    pub const HEVC: Self = Self::only(Video::Hevc);
    pub const H264: Self = Self::only(Video::H264);
    pub const ALL: Self = Self(Self::AV1.0 | Self::HEVC.0 | Self::H264.0);

    pub const fn only(codec: Video) -> Self {
        Self(1 << codec as u8)
    }

    /// Unknown capability bits do not authorize an encoder.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::ALL.0)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, codec: Video) -> bool {
        self.0 & Self::only(codec).0 != 0
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Enumerate once per format in RIV preference order, including when
    /// hardware availability can only be determined by opening the encoder.
    pub fn iter(self) -> impl Iterator<Item = Video> {
        Video::PREFERENCE
            .into_iter()
            .filter(move |&v| self.contains(v))
    }
}

impl std::ops::BitOr for VideoSet {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::fmt::Display for Video {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Av1 => "AV1",
            Self::Hevc => "HEVC",
            Self::H264 => "H.264",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Screen,
    Video(Video),
    /// Full-sized lossless substrate plus an opaque video rectangle.
    Spatial(Region),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    id: u64,
    size: Size,
    fps: u16,
    video: Option<Video>,
}

#[derive(Debug)]
pub struct Record<'a> {
    pub tick: u32,
    pub base: u32,
    pub mode: Mode,
    /// An independent column dictionary establishing lossless tick 1.
    pub column_seed: bool,
    /// In spatial mode the screen part only, empty to retain the base.
    pub payload: &'a [u8],
    pub overlay: Option<Overlay<'a>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Overlay<'a> {
    /// Previous video picture tick, or zero for independent access.
    pub base: u32,
    /// Empty to keep displaying the named picture.
    pub data: &'a [u8],
}

const CONFIG: usize = 8 + 2 + 2 + 2 + 1;
/// Session configuration followed by its CRC-32.
pub const HEADER: usize = CONFIG + 4;
pub const OVERHEAD: usize = 13;
const COLUMN_MODE: u8 = 5;
const SPATIAL_MODE: u8 = 6;
pub(crate) const SPATIAL_OVERHEAD: usize = OVERHEAD + 17;

fn word(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}

fn checksum(first: &[u8], second: &[u8]) -> u32 {
    let mut hash = crc32fast::Hasher::new();
    hash.update(first);
    hash.update(second);
    hash.finalize()
}

impl Session {
    pub fn new(id: u64, size: Size, fps: u16, video: Option<Video>) -> Result<Self> {
        if id == 0
            || !(1..=240).contains(&fps)
            || (video.is_some()
                && (!size.width().is_multiple_of(2) || !size.height().is_multiple_of(2)))
        {
            return Err(bad("invalid session or odd 4:2:0 geometry"));
        }
        Ok(Self {
            id,
            size,
            fps,
            video,
        })
    }

    pub fn id(self) -> u64 {
        self.id
    }
    pub fn size(self) -> Size {
        self.size
    }
    pub fn video(self) -> Option<Video> {
        self.video
    }
    pub fn fps(self) -> u16 {
        self.fps
    }

    pub fn region_size(self, r: Region) -> Result<Size> {
        if self.video.is_none()
            || r.left >= r.right
            || r.top >= r.bottom
            || r.right > self.size.width()
            || r.bottom > self.size.height()
            || (r.left | r.top | r.right | r.bottom) & 1 != 0
            || r == Region::full(self.size)
        {
            return Err(bad("invalid spatial rectangle"));
        }
        Size::new(r.right - r.left, r.bottom - r.top)
    }

    fn config(self) -> [u8; CONFIG] {
        let mut h = [0; CONFIG];
        h[..8].copy_from_slice(&self.id.to_be_bytes());
        h[8..10].copy_from_slice(&(self.size.width() as u16).to_be_bytes());
        h[10..12].copy_from_slice(&(self.size.height() as u16).to_be_bytes());
        h[12..14].copy_from_slice(&self.fps.to_be_bytes());
        h[14] = self.video.map_or(0, |v| v as u8);
        h
    }

    pub fn header(self) -> [u8; HEADER] {
        let config = self.config();
        let mut h = [0; HEADER];
        h[..CONFIG].copy_from_slice(&config);
        h[CONFIG..].copy_from_slice(&crc32fast::hash(&config).to_be_bytes());
        h
    }

    pub fn parse(h: &[u8]) -> Result<Self> {
        if h.len() != HEADER || crc32fast::hash(&h[..CONFIG]) != word(&h[CONFIG..]) {
            return Err(bad("invalid session header"));
        }
        let video = match h[14] {
            0 => None,
            id => Some(Video::from_id(id).ok_or_else(|| bad("unknown video codec"))?),
        };
        let short = |i| u16::from_be_bytes([h[i], h[i + 1]]);
        Self::new(
            u64::from_be_bytes(h[..8].try_into().unwrap()),
            Size::new(short(8) as usize, short(10) as usize)?,
            short(12),
            video,
        )
    }

    pub fn max_record(self) -> usize {
        self.size.bytes() + 65536 + OVERHEAD
    }

    fn record_crc(self, data: &[u8]) -> u32 {
        checksum(&self.config(), data)
    }

    // Records and datagrams can have identical field bytes. Using opposite
    // checksum orders helps catch accidental misrouting, not authenticate it.
    pub(crate) fn datagram_crc(self, data: &[u8]) -> u32 {
        checksum(data, &self.config())
    }

    pub(crate) fn wrap(self, tick: u32, base: u32, mode: Mode, data: &[u8]) -> Result<Vec<u8>> {
        self.pack(
            tick,
            base,
            match mode {
                Mode::Screen => 1,
                Mode::Video(v) => v as u8,
                Mode::Spatial(_) => return Err(bad("spatial record needs both descriptors")),
            },
            data,
        )
    }

    pub(crate) fn wrap_seed(self, tick: u32, data: &[u8]) -> Result<Vec<u8>> {
        self.pack(tick, 0, COLUMN_MODE, data)
    }

    pub(crate) fn spatial_packet(
        self,
        tick: u32,
        base: u32,
        region: Region,
        screen: &[u8],
        seed: bool,
        video: Overlay<'_>,
    ) -> Result<Vec<u8>> {
        let size = self.region_size(region)?;
        if screen.len().saturating_add(video.data.len()) > self.max_record() - SPATIAL_OVERHEAD
            || video.data.len() > size.bytes() + 65536
            || video.base >= tick
            || base >= tick
            || (screen.is_empty() && (base == 0 || video.data.is_empty()))
            || (video.data.is_empty() && video.base == 0)
            || (base == 0 && video.base != 0)
            || (seed && (base != 0 || screen.is_empty()))
        {
            return Err(bad("invalid spatial access unit"));
        }
        let mut out = Self::prefix(
            tick,
            base,
            SPATIAL_MODE,
            17 + screen.len() + video.data.len(),
        );
        for n in [region.left, region.top, size.width(), size.height()] {
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        out.extend_from_slice(&video.base.to_be_bytes());
        out.push(if seed {
            COLUMN_MODE
        } else {
            u8::from(!screen.is_empty())
        });
        out.extend_from_slice(&(screen.len() as u32).to_be_bytes());
        out.extend_from_slice(screen);
        out.extend_from_slice(video.data);
        Ok(self.seal(out))
    }

    fn prefix(tick: u32, base: u32, tag: u8, capacity: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(capacity + OVERHEAD);
        out.extend(tick.to_be_bytes());
        out.extend(base.to_be_bytes());
        out.push(tag);
        out
    }

    fn seal(self, mut out: Vec<u8>) -> Vec<u8> {
        out.extend(self.record_crc(&out).to_be_bytes());
        out
    }

    pub(crate) fn screen_packet(
        self,
        tick: u32,
        base: u32,
        encode: impl FnOnce(&mut Vec<u8>) -> Result<bool>,
    ) -> Result<Option<Vec<u8>>> {
        if base >= tick {
            return Err(bad("invalid screen dependency"));
        }
        let mut out = Self::prefix(tick, base, 1, 32);
        if !encode(&mut out)? {
            return Ok(None);
        }
        debug_assert!(out.len() + 4 <= self.max_record());
        Ok(Some(self.seal(out)))
    }

    fn pack(self, tick: u32, base: u32, tag: u8, data: &[u8]) -> Result<Vec<u8>> {
        if data.is_empty() || data.len() > self.max_record() - OVERHEAD || base >= tick {
            return Err(bad("invalid access unit"));
        }
        let mut out = Self::prefix(tick, base, tag, data.len());
        out.extend_from_slice(data);
        Ok(self.seal(out))
    }

    pub fn inspect(self, packet: &[u8]) -> Result<Record<'_>> {
        if packet.len() <= OVERHEAD || packet.len() > self.max_record() {
            return Err(bad("bad record length"));
        }
        let (b, crc) = packet.split_at(packet.len() - 4);
        let (tick, base) = (word(b), word(&b[4..]));
        if base >= tick || self.record_crc(b) != word(crc) {
            return Err(bad("invalid dependency or checksum"));
        }
        if b[8] == SPATIAL_MODE {
            let p = &b[9..];
            if p.len() <= 17 {
                return Err(bad("short spatial record"));
            }
            let short = |i| u16::from_be_bytes([p[i], p[i + 1]]) as usize;
            let region = Region {
                left: short(0),
                top: short(2),
                right: short(0) + short(4),
                bottom: short(2) + short(6),
            };
            let size = self.region_size(region)?;
            let video_base = word(&p[8..]);
            let n = word(&p[13..]) as usize;
            let seed = p[12] == COLUMN_MODE;
            if n > p.len() - 17
                || !matches!(p[12], 0 | 1 | COLUMN_MODE)
                || (p[12] == 0) != (n == 0)
                || (seed && base != 0)
                || (base == 0 && (n == 0 || video_base != 0))
                || video_base >= tick
            {
                return Err(bad("invalid spatial descriptor"));
            }
            let (payload, data) = p[17..].split_at(n);
            if (data.is_empty() && video_base == 0) || data.len() > size.bytes() + 65536 {
                return Err(bad("invalid spatial video"));
            }
            return Ok(Record {
                tick,
                base,
                mode: Mode::Spatial(region),
                payload,
                column_seed: seed,
                overlay: Some(Overlay {
                    base: video_base,
                    data,
                }),
            });
        }
        let column_seed = b[8] == COLUMN_MODE;
        if column_seed && base != 0 {
            return Err(bad("column seed must be independent"));
        }
        let mode = if b[8] == 1 || column_seed {
            Mode::Screen
        } else {
            Mode::Video(
                self.video
                    .filter(|v| *v as u8 == b[8])
                    .ok_or_else(|| bad("unnegotiated video codec"))?,
            )
        };
        Ok(Record {
            tick,
            base,
            mode,
            column_seed,
            payload: &b[9..],
            overlay: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_video_only_record_vector() {
        let s = Session::new(7, Size::new(640, 360).unwrap(), 60, Some(Video::Av1)).unwrap();
        let rect = Region {
            left: 10,
            top: 12,
            right: 330,
            bottom: 192,
        };
        let packet = s
            .spatial_packet(
                4,
                2,
                rect,
                &[],
                false,
                Overlay {
                    base: 3,
                    data: b"abc",
                },
            )
            .unwrap();
        assert_eq!(
            packet,
            [
                0, 0, 0, 4, 0, 0, 0, 2, 6, 0, 10, 0, 12, 1, 64, 0, 180, 0, 0, 0, 3, 0, 0, 0, 0, 0,
                97, 98, 99, 146, 63, 44, 244,
            ]
        );
        let r = s.inspect(&packet).unwrap();
        assert_eq!(r.mode, Mode::Spatial(rect));
        assert!(r.payload.is_empty());
        assert_eq!(r.overlay.unwrap().data, b"abc");
    }

    #[test]
    fn column_seed_is_a_screen_record_and_must_be_independent() {
        let s = Session::new(7, Size::new(64, 32).unwrap(), 30, None).unwrap();
        let key = s.wrap_seed(2, &[1]).unwrap();
        let r = s.inspect(&key).unwrap();
        assert_eq!((r.mode, r.base, r.column_seed), (Mode::Screen, 0, true));
        let delta = s.pack(2, 1, COLUMN_MODE, &[1]).unwrap();
        assert!(s.inspect(&delta).is_err());
    }
}
