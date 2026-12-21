//! RIV Hybrid: adaptive transport for desktop, video and composite frames.
//! RIV Core handles lossless frames. Applications can supply a negotiated,
//! synchronous video backend that processes one access unit at a time.
//! The transport routes session headers, records, fragments and feedback
//! to the right parser by channel context.
mod canvas;
pub mod datagram;
mod policy;
pub mod rate;
mod receiver;
pub mod recording;
mod sender;
mod spatial;
mod wire;

pub use canvas::{CanvasDecoder, CANVAS_HEADER};
pub use policy::{Budget, Features};
pub use receiver::{Receiver, ScreenId, ScreenUpdate, SurfaceReceiver};
pub use riv_core::{Damage, Region, Size, STRIP};
pub use sender::{Decision, FramePacket, Reason, Sender};
pub use spatial::{Partition, RegionStatus};
use std::io::{self, Result};
pub use wire::{Mode, Overlay, Record, Session, Video, VideoSet, HEADER, OVERHEAD};

// A browser worker running wasm32-unknown-unknown has no std::thread::spawn.
// Keep multi-strip frames decodable without shared memory or a Rayon pool.
const SCREEN_WORKERS: usize = if cfg!(target_family = "wasm") { 1 } else { 4 };

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub struct AccessUnit {
    pub bytes: Vec<u8>,
    /// Must be independently decodable, including parameter sets.
    pub key: bool,
}

/// Backend for sessions negotiated without video. An unexpected video
/// request is an error, never a reason to return a fabricated picture.
pub struct NoVideo;

impl VideoEncoder for NoVideo {
    fn encode(&mut self, _: &[u8], _: bool) -> Result<AccessUnit> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl VideoDecoder for NoVideo {
    fn decode(&mut self, _: &[u8], _: bool) -> Result<Vec<u8>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

pub trait VideoEncoder {
    fn encode(&mut self, rgb: &[u8], force_key: bool) -> Result<AccessUnit>;

    /// Opt in only if independent pictures can change dimensions.
    fn supports_regions(&self) -> bool {
        false
    }

    /// `rgb` is the complete source. Encode only `region`, with no scaling.
    fn encode_region(&mut self, _rgb: &[u8], _region: Region, _key: bool) -> Result<AccessUnit> {
        Err(bad("video backend cannot crop"))
    }
}

/// A single immutable capture. `rgb` is lazy: requested only when trying
/// lossless coding. A rejected trial can still be followed by `video`.
pub trait Surface {
    fn rgb(&mut self) -> Result<&[u8]>;
    fn video(&mut self, force_key: bool) -> Result<AccessUnit>;
    fn supports_regions(&self) -> bool {
        false
    }
    fn video_region(&mut self, _region: Region, _key: bool) -> Result<AccessUnit> {
        Err(bad("surface cannot crop"))
    }
    /// Optional fast path. Only an exact comparison can establish `unchanged`.
    fn region_status(&self, _region: Region) -> Option<RegionStatus> {
        None
    }
    /// Optional recovery of the last published capture for auto-detection
    /// after full-screen video. Not needed while a screen reference exists.
    fn previous_capture(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    /// Complete RGB24 except for the opaque rectangle. A later `rgb()` must
    /// still be able to provide the original capture, including the rectangle.
    fn desktop(&mut self, _region: Region) -> Result<&[u8]> {
        self.rgb()
    }
    /// Optional exact damage against a *lossless* record, not a video
    /// frame. Missing or stale information uses the ordinary full compare.
    fn screen_damage(&self) -> Option<(u32, Damage)> {
        None
    }
}

/// Measured against the last *published* source, not the last captured
/// frame. Only a complete RGB comparison may set `identical` to true.
/// A hash, sparse sample or untracked damage gap is insufficient.
#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub size: Size,
    pub base: u32,
    pub identical: bool,
    pub features: Features,
}

pub trait VideoDecoder {
    /// Reset must start from an empty reference store and verify a key frame.
    fn decode(&mut self, bytes: &[u8], reset: bool) -> Result<Vec<u8>>;

    /// The expected coded picture size, not necessarily the session size.
    fn decode_sized(&mut self, bytes: &[u8], reset: bool, _size: Size) -> Result<Vec<u8>> {
        self.decode(bytes, reset)
    }
}
