use riv_hybrid::{
    AccessUnit, Budget, Mode, Partition, Receiver, Region, Sender, Session, Size, SurfaceReceiver,
    Video, VideoDecoder, VideoEncoder, HEADER,
};
use std::io::{self, Result};

const RECT: Region = Region {
    left: 8,
    top: 6,
    right: 40,
    bottom: 30,
};
const ROOM: Budget = Budget {
    refresh: 100_000,
    delta: 40_000,
};

struct Codec {
    size: Size,
    keys: Vec<bool>,
    fail: bool,
}

impl VideoEncoder for Codec {
    fn encode(&mut self, rgb: &[u8], key: bool) -> Result<AccessUnit> {
        self.keys.push(key);
        Ok(AccessUnit {
            bytes: vec![!rgb[0]],
            key,
        })
    }
    fn supports_regions(&self) -> bool {
        true
    }
    fn encode_region(&mut self, rgb: &[u8], r: Region, key: bool) -> Result<AccessUnit> {
        self.encode(&rgb[3 * (r.top * self.size.width() + r.left)..], key)
    }
}

impl VideoDecoder for Codec {
    fn decode(&mut self, data: &[u8], reset: bool) -> Result<Vec<u8>> {
        self.decode_sized(data, reset, self.size)
    }
    fn decode_sized(&mut self, data: &[u8], _: bool, size: Size) -> Result<Vec<u8>> {
        if self.fail {
            return Err(io::Error::other("backend failed"));
        }
        Ok(vec![data[0]; size.bytes()])
    }
}

fn setup(w: usize, h: usize) -> (Session, Sender, Receiver, Codec) {
    let size = Size::new(w, h).unwrap();
    let s = Session::new(5, size, 60, Some(Video::Av1)).unwrap();
    let mut tx = Sender::new(s);
    tx.set_partition(Partition::Fixed(RECT)).unwrap();
    (
        s,
        tx,
        Receiver::new(s),
        Codec {
            size,
            keys: vec![],
            fail: false,
        },
    )
}

fn fill(rgb: &mut [u8], size: Size, rect: Region, v: u8) {
    for y in rect.top..rect.bottom {
        rgb[3 * (y * size.width() + rect.left)..3 * (y * size.width() + rect.right)].fill(v);
    }
}

fn crc(s: Session, packet: &mut [u8]) {
    let end = packet.len() - 4;
    let mut h = crc32fast::Hasher::new();
    h.update(&s.header()[..HEADER - 4]);
    h.update(&packet[..end]);
    packet[end..].copy_from_slice(&h.finalize().to_be_bytes());
}

#[test]
fn independent_dependencies_hold_resize_and_reveal() -> Result<()> {
    let (s, mut tx, mut rx, mut codec) = setup(64, 48);
    let mut img = vec![3; s.size().bytes()];
    let mut expected = img.clone();
    let mut hardware = SurfaceReceiver::<u8>::new(s);
    for tick in 1..=6 {
        let value = if tick < 3 { 10 } else { 19 };
        fill(&mut img, s.size(), RECT, value);
        fill(&mut expected, s.size(), RECT, !value);
        if tick == 2 || tick == 5 {
            img[0] += 1;
            expected[0] += 1;
        }
        if tick == 5 {
            // The UI and only the very last pixel of the crop change.
            img[3 * ((RECT.bottom - 1) * s.size().width() + RECT.right) - 1] ^= 3;
        }
        let decision = tx.submit(&img, ROOM, &mut codec)?;
        assert_eq!(decision.mode, Mode::Spatial(RECT));
        if tick == 4 {
            assert!(decision.packet.is_none());
            continue;
        }
        let packet = decision.packet.unwrap();
        let record = s.inspect(&packet)?;
        let video = record.overlay.unwrap();
        let pair = match tick {
            1 => (0, 0),
            2 => (1, 1),
            3 => (2, 1),
            5 => (2, 3),
            6 => (5, 5),
            _ => unreachable!(),
        };
        assert_eq!((record.base, video.base), pair);
        assert_eq!(record.payload.is_empty(), matches!(tick, 3 | 6));
        assert_eq!(video.data.is_empty(), tick == 2);
        rx.apply(&packet, &mut codec)?;
        hardware.apply_sized(&packet, |bytes, _, size| Ok((size, bytes[0])))?;
        assert_eq!(hardware.video_region(), Some(RECT));
        assert_eq!(hardware.video(), Some(&!value));
        assert_eq!(rx.display().unwrap(), expected);
        assert_eq!(
            rx.screen_update(None).unwrap().rgb,
            tx.screen_reference().unwrap().1
        );
        assert_eq!(rx.screen_update(None).unwrap().rgb[3 * (6 * 64 + 8)], 0);
    }
    let new = Region {
        left: 12,
        right: 32,
        ..RECT
    };
    tx.set_partition(Partition::Fixed(new))?;
    let moved = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    assert_eq!(s.inspect(&moved)?.overlay.unwrap().base, 0);
    rx.apply(&moved, &mut codec)?;
    assert_eq!(rx.video_region(), Some(new));
    tx.set_partition(Partition::Whole)?;
    let close = tx.submit(&img, ROOM, &mut codec)?;
    assert_eq!(close.mode, Mode::Screen);
    rx.apply(&close.packet.unwrap(), &mut codec)?;
    assert_eq!(rx.display().unwrap(), img);
    assert_eq!(codec.keys, [true, false, false, false, true]);
    Ok(())
}

#[test]
fn bad_geometry_lengths_and_dependencies_never_reach_the_backend() -> Result<()> {
    let (s, mut tx, _, mut codec) = setup(64, 48);
    let img = vec![13; s.size().bytes()];
    let packet = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    // Fixed byte vector including the two independent dependency fields.
    assert_eq!(
        &packet[..22],
        &[0, 0, 0, 1, 0, 0, 0, 0, 6, 0, 8, 0, 6, 0, 32, 0, 24, 0, 0, 0, 0, 1]
    );
    for (offset, value) in [
        (10, 9),
        (12, 7),
        (14, 0),
        (16, 64),
        (20, 1),
        (21, 0),
        (21, 4),
        (22, 255),
    ] {
        let mut bad = packet.clone();
        bad[offset] = value;
        crc(s, &mut bad);
        assert!(s.inspect(&bad).is_err(), "offset {offset}");
    }
    let mut bad = packet[..packet.len() - 1].to_vec();
    crc(s, &mut bad);
    assert!(s.inspect(&bad).is_err());
    let mut rx = SurfaceReceiver::<()>::new(s);
    assert!(rx.apply_with(&packet, |_, _| Ok((s.size(), ()))).is_err());
    assert_eq!(rx.tick(), 0);
    assert!(rx.screen_update(None).is_none());
    assert!(tx
        .set_partition(Partition::Fixed(Region {
            right: usize::MAX,
            ..RECT
        }))
        .is_err());
    Ok(())
}

#[test]
fn transaction_failure_missing_updates_and_refresh() -> Result<()> {
    let (s, mut tx, mut rx, mut codec) = setup(64, 48);
    let mut img = vec![1; s.size().bytes()];
    let first = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    rx.apply(&first, &mut codec)?;
    let old = rx.display().unwrap().to_vec();
    let substrate = rx.screen_update(None).unwrap().rgb.to_vec();
    img.fill(2);
    let both = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    let mut corrupt = both.clone();
    let last = 26 + s.inspect(&both)?.payload.len() - 1;
    corrupt[last] ^= 1;
    crc(s, &mut corrupt);
    assert!(rx.apply(&corrupt, &mut codec).is_err());
    assert_eq!(rx.tick(), 1);
    assert_eq!(rx.display().unwrap(), old);
    assert_eq!(rx.screen_update(None).unwrap().rgb, substrate);
    // Even valid predicted video cannot reuse the backend after the
    // successful video decode followed by a failed screen transaction.
    assert!(rx.apply(&both, &mut codec).is_err());
    let mut lost = Receiver::new(s);
    lost.apply(&first, &mut codec)?;
    img[0] += 1;
    let next = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    assert!(lost.apply(&next, &mut codec).is_err());
    tx.request_refresh();
    let reset = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    assert_eq!(s.inspect(&reset)?.base, 0);
    codec.fail = true;
    assert!(rx.apply(&reset, &mut codec).is_err());
    assert_eq!(rx.display().unwrap(), old);
    codec.fail = false;
    rx.apply(&reset, &mut codec)?;
    lost.apply(&reset, &mut codec)?;
    assert_eq!(rx.display(), lost.display());
    assert_eq!(rx.tick(), 4);
    Ok(())
}

#[test]
fn automatic_rectangle_with_sparse_ui_and_over_budget_fallback() -> Result<()> {
    let (s, mut tx, mut rx, mut codec) = setup(640, 360);
    let r = Region {
        left: 150,
        top: 82,
        right: 470,
        bottom: 262,
    };
    tx.set_partition(Partition::Auto)?;
    let mut ui = vec![17; s.size().bytes()];
    let start = tx.submit(&ui, ROOM, &mut codec)?.packet.unwrap();
    rx.apply(&start, &mut codec)?;
    for t in 1..6 {
        let mut img = ui.clone();
        for y in r.top..r.bottom {
            for x in r.left..r.right {
                let p = 3 * (y * 640 + x);
                img[p..p + 3].copy_from_slice(&[x as u8, y as u8, t]);
            }
        }
        img[13] = t;
        let d = tx.submit(&img, ROOM, &mut codec)?;
        assert_eq!(d.mode, Mode::Spatial(r));
        rx.apply(&d.packet.unwrap(), &mut codec)?;
        fill(&mut img, s.size(), r, !(r.left as u8));
        assert!(rx.display().unwrap() == img);
    }
    let reveal = tx.submit(&ui, ROOM, &mut codec)?;
    assert_eq!(reveal.mode, Mode::Screen);
    rx.apply(&reveal.packet.unwrap(), &mut codec)?;
    assert!(rx.display().unwrap() == ui);

    tx.set_partition(Partition::Fixed(r))?;
    let open = tx.submit(&ui, ROOM, &mut codec)?.packet.unwrap();
    rx.apply(&open, &mut codec)?;
    let before = tx.screen_reference().unwrap().0;
    ui.fill(45);
    let tiny = Budget { delta: 31, ..ROOM };
    let fallback = tx.submit(&ui, tiny, &mut codec)?;
    assert_eq!(fallback.mode, Mode::Video(Video::Av1));
    assert_eq!(fallback.base, 0);
    rx.apply(&fallback.packet.unwrap(), &mut codec)?;
    assert_eq!(tx.screen_reference().unwrap().0, before);
    tx.disable_video();
    rx.apply(
        &tx.submit(&ui, tiny, &mut codec)?.packet.unwrap(),
        &mut codec,
    )?;
    assert!(rx.display().unwrap() == ui);
    Ok(())
}

#[test]
fn clipped_scroll_reversal_and_skipped_video_keep_independent_bases() -> Result<()> {
    let (s, mut tx, mut rx, mut codec) = setup(642, 514);
    let rect = Region {
        left: 10,
        top: 126,
        right: 618,
        bottom: 410,
    };
    tx.set_partition(Partition::Fixed(rect))?;
    let size = s.size();
    let mut ui = vec![0; size.bytes()];
    for (i, px) in ui.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        let y = i / size.width();
        px.copy_from_slice(&[y as u8, (i % 11) as u8, (y / 256) as u8]);
    }
    let mut lost = Receiver::new(s);
    for (phase, dy) in [0isize, 9, 9, 9, -9, -9, 0, 0].into_iter().enumerate() {
        if dy != 0 {
            let rows = dy.rem_euclid(size.height() as isize) as usize;
            ui.rotate_left(rows * 3 * size.width());
        }
        let mut capture = ui.clone();
        let value = 100 + phase as u8;
        fill(&mut capture, size, rect, value);
        let packet = tx.submit(&capture, ROOM, &mut codec)?.packet.unwrap();
        assert_eq!(s.inspect(&packet)?.mode, Mode::Spatial(rect));
        rx.apply(&packet, &mut codec)?;
        fill(&mut capture, size, rect, !value);
        assert!(rx.display().unwrap() == capture);
        if phase < 6 {
            lost.apply(&packet, &mut codec)?;
        } else if phase == 7 {
            assert!(lost.apply(&packet, &mut codec).is_err());
        }
    }
    tx.set_partition(Partition::Whole)?;
    let reveal = tx.submit(&ui, ROOM, &mut codec)?.packet.unwrap();
    for receiver in [&mut rx, &mut lost] {
        receiver.apply(&reveal, &mut codec)?;
        assert!(receiver.display().unwrap() == ui);
    }
    Ok(())
}

#[test]
fn no_op_reveal_still_removes_overlay_and_idle_refresh_is_independent() -> Result<()> {
    let (s, mut tx, mut rx, mut codec) = setup(64, 48);
    let img = vec![0; s.size().bytes()];
    let first = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    rx.apply(&first, &mut codec)?;
    tx.request_refresh();
    let independent = tx.submit(&img, ROOM, &mut codec)?.packet.unwrap();
    let r = s.inspect(&independent)?;
    assert_eq!((r.base, r.overlay.unwrap().base), (0, 0));
    rx.apply(&independent, &mut codec)?;
    assert_ne!(rx.display().unwrap(), img);
    tx.set_partition(Partition::Whole)?;
    let reveal = tx.submit(&img, ROOM, &mut codec)?;
    assert_eq!(reveal.base, 2);
    rx.apply(&reveal.packet.unwrap(), &mut codec)?;
    assert_eq!(rx.display().unwrap(), img);
    assert!(tx.submit(&img, ROOM, &mut codec)?.packet.is_none());
    Ok(())
}
