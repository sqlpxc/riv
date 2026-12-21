use riv_hybrid::{
    AccessUnit, Budget, CanvasDecoder, Partition, Region, Sender, Session, Size, Video,
    VideoEncoder, CANVAS_HEADER, HEADER,
};
use std::io::Result;

struct Backend;

impl VideoEncoder for Backend {
    fn encode(&mut self, _: &[u8], key: bool) -> Result<AccessUnit> {
        Ok(AccessUnit {
            key,
            bytes: vec![42],
        })
    }
    fn supports_regions(&self) -> bool {
        true
    }
    fn encode_region(&mut self, rgb: &[u8], _: Region, key: bool) -> Result<AccessUnit> {
        self.encode(rgb, key)
    }
}

const ROOM: Budget = Budget {
    refresh: 100_000,
    delta: 10_000,
};

#[test]
fn message_boundaries_hold_independent_video_and_refresh() -> Result<()> {
    let size = Size::new(64, 256)?;
    let session = Session::new(7, size, 60, Some(Video::H264))?;
    let mut tx = Sender::new(session);
    let mut rx = CanvasDecoder::new(session.video());
    let mut rgb = vec![0; size.bytes()];
    let first = tx.submit_framed(&rgb, ROOM, false, &mut Backend)?.unwrap();
    assert!(first.key);
    assert_eq!(&first.data[..HEADER], &session.header());
    assert!(tx.submit_framed(&rgb, ROOM, false, &mut Backend)?.is_none());
    let mut out = vec![77];
    assert!(CanvasDecoder::new(Some(Video::Av1))
        .decode_into(true, size, &first.data, &mut out)
        .is_err());
    assert!(rx.decode_into(false, size, &first.data, &mut out).is_err());
    assert_eq!(out, [77]);
    rx.decode_into(true, size, &first.data, &mut out)?;
    assert_eq!(out.len(), 1 + CANVAS_HEADER + 64 * 256 * 4);
    assert_eq!(&out[..9], &[77, 0, 0, 0, 0, 64, 0, 0, 1]);
    // A damaged key must not discard the previous desktop or append any bytes.
    let mut broken = first.data.clone();
    *broken.last_mut().unwrap() ^= 1;
    assert!(rx.decode_into(true, size, &broken, &mut out).is_err());
    assert_eq!(out.len(), 1 + CANVAS_HEADER + 64 * 256 * 4);
    rgb[0] = 101;
    let delta = tx.submit_framed(&rgb, ROOM, false, &mut Backend)?.unwrap();
    assert!(!delta.key);
    assert_eq!(session.inspect(&delta.data)?.base, 1);
    out.clear();
    rx.decode_into(false, size, &delta.data, &mut out)?;
    assert_eq!(&out[CANVAS_HEADER..CANVAS_HEADER + 4], &[101, 0, 0, 255]);
    assert!(out.len() < 64 * 256 * 4);
    let no_room = Budget::from_link(1000, 60, 0, 0);
    rgb[1] = 1;
    let idr = tx
        .submit_framed(&rgb, no_room, false, &mut Backend)?
        .unwrap();
    assert!(!idr.key);
    out.clear();
    rx.decode_into(false, size, &idr.data, &mut out)?;
    assert_eq!(&out[8..], &[0, 0, 0, 0, 64, 0, 0, 1, 1, 0, 0, 0, 42]);
    let refresh = tx.submit_framed(&rgb, ROOM, true, &mut Backend)?.unwrap();
    assert!(refresh.key);
    CanvasDecoder::new(session.video()).decode_into(true, size, &refresh.data, &mut out)
}

#[test]
fn video_only_desktop_only_and_reveal() -> Result<()> {
    let size = Size::new(64, 48)?;
    let session = Session::new(8, size, 30, Some(Video::Hevc))?;
    let mut tx = Sender::new(session);
    let mut rx = CanvasDecoder::new(session.video());
    let mut rgb = vec![0; size.bytes()];
    let rect = Region {
        left: 8,
        top: 6,
        right: 40,
        bottom: 30,
    };
    let mut step = |tx: &mut Sender, rgb: &[u8]| -> Result<Vec<u8>> {
        let packet = tx.submit_framed(rgb, ROOM, false, &mut Backend)?.unwrap();
        let mut out = Vec::new();
        rx.decode_into(packet.key, size, &packet.data, &mut out)?;
        Ok(out)
    };
    step(&mut tx, &rgb)?;
    tx.set_partition(Partition::Fixed(rect))?;
    let pixel = 3 * (6 * 64 + 8);
    rgb[pixel] = 255;
    let video = step(&mut tx, &rgb)?;
    assert_eq!(video.len(), CANVAS_HEADER + 1);
    assert_eq!(&video[8..], &[8, 0, 6, 0, 32, 0, 24, 0, 1, 0, 0, 0, 42]);
    rgb[0] = 123;
    let edit = step(&mut tx, &rgb)?;
    assert_eq!(&edit[8..16], &video[8..16]);
    assert_eq!(&edit[CANVAS_HEADER..CANVAS_HEADER + 4], &[123, 0, 0, 255]);
    tx.set_partition(Partition::Whole)?;
    rgb[pixel] = 0;
    let reveal = step(&mut tx, &rgb)?;
    assert_eq!(&reveal[..8], &video[8..16]);
    assert_eq!(&reveal[8..CANVAS_HEADER], &[0; 12]);
    assert_eq!(reveal.len(), CANVAS_HEADER + rect.pixels() * 4);
    assert_eq!(&reveal[CANVAS_HEADER..CANVAS_HEADER + 4], &[0, 0, 0, 255]);
    Ok(())
}
