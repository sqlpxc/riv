//! Incremental presentation bridge for a canvas or a separate video decoder.
use crate::{bad, Region, ScreenId, Session, Size, SurfaceReceiver, Video, HEADER};
use std::io::Result;

/// Local display buffer, **not** a network record. Two little-endian u16
/// rectangles (x, y, width, height) for dirty desktop and video, then a
/// little-endian u32 video reset flag. Empty rectangles are all zeroes.
/// Followed by tightly packed opaque RGBA for the dirty rectangle, then an
/// optional compressed video unit. A video rectangle without a new unit means
/// reuse the last video picture. No video rectangle removes the overlay.
pub const CANVAS_HEADER: usize = 20;

/// Decodes the desktop natively but leaves video to another API, e.g. WebCodecs.
/// One instance per ordered stream. Retain a composite canvas and a separate
/// video picture. Present only after the unit has decoded at the specified size.
/// If decoding or presentation fails, discard pending updates and restart at a
/// transport key. For synchronous video backends prefer [`crate::SurfaceReceiver`].
pub struct CanvasDecoder {
    video: Option<Video>,
    stream: Option<(Size, SurfaceReceiver<()>)>,
    cached: Option<ScreenId>,
}

impl CanvasDecoder {
    /// The expected, negotiated video codec, or `None` for lossless only.
    pub fn new(video: Option<Video>) -> Self {
        Self {
            video,
            stream: None,
            cached: None,
        }
    }

    /// Decode a [`crate::Sender::submit_framed`] message and append a local
    /// display update (see [`CANVAS_HEADER`]) to `out`. On error `out` is
    /// unchanged. The size must agree with the outer transport.
    pub fn decode_into(
        &mut self,
        key: bool,
        size: Size,
        packet: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let mut restart = None;
        let (receiver, record, cached) = if key {
            let (header, record) = packet
                .split_at_checked(HEADER)
                .ok_or_else(|| bad("truncated session header"))?;
            let session = Session::parse(header)?;
            if session.size() != size || session.video() != self.video {
                return Err(bad("unexpected canvas configuration"));
            }
            let (_, receiver) = restart.insert((size, SurfaceReceiver::new(session)));
            (receiver, record, None)
        } else {
            let (expected, receiver) = self
                .stream
                .as_mut()
                .ok_or_else(|| bad("missing canvas session"))?;
            if *expected != size {
                return Err(bad("canvas size changed without a key"));
            }
            (receiver, packet, self.cached)
        };
        let previous = receiver.video_region();
        let mut unit = &[][..];
        let mut reset = false;
        receiver.apply_sized(record, |bytes, key, dimensions| {
            unit = bytes;
            reset = key;
            Ok((dimensions, ()))
        })?;
        let region = receiver.video_region();
        let video = receiver
            .video()
            .map(|_| region.unwrap_or_else(|| Region::full(size)));
        let screen = receiver.screen_update(cached);
        self.cached = screen.as_ref().map(|s| s.id);
        // Repaint the exposed part of the old overlay even if the underlying
        // desktop did not change. Full-screen video invalidates the canvas
        // cache, but the exact predictor inside the receiver remains valid.
        let mut dirty = previous.filter(|_| previous != region && screen.is_some());
        if let Some(s) = &screen {
            for &r in s.regions {
                dirty = Some(match dirty {
                    None => r,
                    Some(d) => Region {
                        left: d.left.min(r.left),
                        top: d.top.min(r.top),
                        right: d.right.max(r.right),
                        bottom: d.bottom.max(r.bottom),
                    },
                });
            }
        }
        out.reserve(CANVAS_HEADER + dirty.map_or(0, |r| r.pixels() * 4) + unit.len());
        for rect in [dirty, video] {
            let fields = rect.map_or([0; 4], |r| {
                [r.left, r.top, r.right - r.left, r.bottom - r.top]
            });
            for n in fields {
                out.extend_from_slice(&(n as u16).to_le_bytes());
            }
        }
        out.extend_from_slice(&u32::from(reset).to_le_bytes());
        if let (Some(s), Some(r)) = (screen, dirty) {
            let start = out.len();
            out.resize(start + r.pixels() * 4, 255);
            let stride = (r.right - r.left) * 4;
            for (y, dst) in (r.top..r.bottom).zip(out[start..].chunks_exact_mut(stride)) {
                let row = y * size.width();
                let (pixels, _) = s.rgb[3 * (row + r.left)..3 * (row + r.right)].as_chunks::<3>();
                for (rgb, rgba) in pixels.iter().zip(dst.as_chunks_mut::<4>().0) {
                    rgba[..3].copy_from_slice(rgb);
                }
            }
        }
        out.extend_from_slice(unit);
        if restart.is_some() {
            self.stream = restart;
        }
        Ok(())
    }
}
