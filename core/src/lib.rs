//! RIV Core: lossless screen encoding and decoding.
//! Frames are tightly packed RGB24. No renderer or damage information is needed.
//!
//! Keep the same [`Encoder`] and [`Decoder`] across frames. In this example no
//! strips are lost, so both the repair and erasure masks are zero.
//!
//! ```
//! use riv_core::{Decoder, Encoder, Options, Size};
//!
//! let size = Size::new(64, 64)?;
//! let mut encoder = Encoder::new(size, Options::default());
//! let mut decoder = Decoder::new(size);
//! let mut rgb = vec![0; size.bytes()];
//! for red in [0, 255] {
//!     rgb[0] = red;
//!     let packet = encoder.encode(&rgb, 0)?;
//!     decoder.decode(&packet, 0)?;
//!     assert_eq!(decoder.missing(), 0);
//!     assert_eq!(decoder.display(), rgb);
//! }
//! # Ok::<(), std::io::Error>(())
//! ```
mod ans;
mod atlas;
pub mod column_seed;
mod decoder;
mod encoder;
mod gradient;
mod motion;
mod palette;
mod region;
mod strip;
mod warp;
mod wire;
mod workers;

pub use decoder::Decoder;
pub use encoder::{Damage, EncodeTiming, Encoder, Options};
pub use region::Region;
use std::io::{self, Read, Write};
use wire::bad;

pub const STRIP: usize = 128;
pub type Result<T> = io::Result<T>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Size {
    w: usize,
    h: usize,
}

impl Size {
    pub fn new(w: usize, h: usize) -> Result<Self> {
        if !(1..=4096).contains(&w) || !(1..=2304).contains(&h) {
            return Err(bad("invalid RGB dimensions"));
        }
        Ok(Self { w, h })
    }

    pub fn bytes(self) -> usize {
        self.w * self.h * 3
    }
    pub fn width(self) -> usize {
        self.w
    }
    pub fn height(self) -> usize {
        self.h
    }
    pub fn strips(self) -> usize {
        self.h.div_ceil(STRIP)
    }
    pub fn mask(self) -> u32 {
        (1 << self.strips()) - 1
    }
    fn range(self, i: usize) -> std::ops::Range<usize> {
        i * STRIP * self.w * 3..((i + 1) * STRIP).min(self.h) * self.w * 3
    }

    fn header(self) -> [u8; 4] {
        let [w0, w1] = (self.w as u16).to_be_bytes();
        let [h0, h1] = (self.h as u16).to_be_bytes();
        [w0, w1, h0, h1]
    }

    fn manifest_crc(self, manifest: &[u8]) -> u32 {
        let mut h = crc32fast::Hasher::new();
        h.update(&self.header());
        h.update(manifest);
        h.finalize()
    }

    /// Write the file header: width and height as big-endian u16 values.
    pub fn write(self, mut out: impl Write) -> Result<()> {
        out.write_all(&self.header())
    }

    pub fn read(mut input: impl Read) -> Result<Self> {
        let mut h = [0; 4];
        input.read_exact(&mut h)?;
        Self::new(
            u16::from_be_bytes([h[0], h[1]]) as usize,
            u16::from_be_bytes([h[2], h[3]]) as usize,
        )
    }

    pub fn read_packet(self, mut input: impl Read) -> Result<Option<Vec<u8>>> {
        let mut packet = Vec::new();
        Ok(self
            .read_packet_into(&mut input, &mut packet)?
            .then_some(packet))
    }

    /// Read one length-prefixed packet, reusing `packet`. False indicates EOF.
    pub fn read_packet_into(self, mut input: impl Read, packet: &mut Vec<u8>) -> Result<bool> {
        let mut len = [0u8; 4];
        if input.read(&mut len[..1])? == 0 {
            return Ok(false);
        }
        input.read_exact(&mut len[1..])?;
        let n = u32::from_be_bytes(len) as usize;
        if n < 10 || n > self.bytes() + 1024 {
            return Err(bad("invalid packet length"));
        }
        packet.resize(n, 0);
        input.read_exact(packet)?;
        Ok(true)
    }
}

// Bind output bytes to their destination and complete reference declaration.
// A CRC catches accidental damage, not a malicious peer.
fn target_crc(manifest_crc: u32, strip: usize, pixels: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(manifest_crc);
    h.update(&[strip as u8]);
    h.update(pixels);
    h.finalize()
}

pub fn write_packet(mut out: impl Write, packet: &[u8]) -> Result<()> {
    out.write_all(&(packet.len() as u32).to_be_bytes())?;
    out.write_all(packet)
}
