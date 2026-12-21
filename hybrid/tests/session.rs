use riv_hybrid::*;
use std::io::{self, Result};

const ROOM: Budget = Budget {
    refresh: 50000,
    delta: 50000,
};
const FULL: Budget = Budget {
    refresh: 0,
    delta: 0,
};

fn session() -> Session {
    Session::new(55, Size::new(64, 64).unwrap(), 60, Some(Video::Av1)).unwrap()
}

fn flat(value: u8) -> Vec<u8> {
    vec![value; session().size().bytes()]
}

fn moving(phase: u8) -> Vec<u8> {
    (0..session().size().bytes())
        .map(|i| (i as u8).wrapping_add(phase))
        .collect()
}

// Make video pixels deliberately unlike the sender's RGB. Reusing a video
// display as the lossless prediction reference must fail these tests.
#[derive(Default)]
struct Mock {
    keys: Vec<bool>,
    fail_decode: bool,
    ignore_key: bool,
}
impl VideoEncoder for Mock {
    fn encode(&mut self, rgb: &[u8], key: bool) -> Result<AccessUnit> {
        self.keys.push(key);
        Ok(AccessUnit {
            key: key && !self.ignore_key,
            bytes: vec![rgb[0] ^ 0xff],
        })
    }
}
impl VideoDecoder for Mock {
    fn decode(&mut self, bytes: &[u8], _: bool) -> Result<Vec<u8>> {
        if self.fail_decode {
            return Err(io::Error::other("test failure"));
        }
        Ok(flat(bytes[0]))
    }
}

fn pair() -> (Sender, Receiver, Mock) {
    (
        Sender::new(session()),
        Receiver::new(session()),
        Mock::default(),
    )
}

#[test]
fn static_and_probed_encoders_use_the_same_preference() {
    use Video::*;
    let advertised = VideoSet::H264 | VideoSet::HEVC | VideoSet::H264 | VideoSet::AV1;
    assert_eq!(advertised.iter().collect::<Vec<_>>(), [Av1, Hevc, H264]);
    assert_eq!(Video::negotiate(VideoSet::ALL, advertised), Some(Av1));
    assert_eq!(
        Video::negotiate(VideoSet::H264 | VideoSet::HEVC, advertised),
        Some(Hevc)
    );
    assert_eq!(Video::negotiate(VideoSet::H264, VideoSet::AV1), None);
    assert_eq!(Video::negotiate(VideoSet::ALL, VideoSet::default()), None);
    assert_eq!(VideoSet::from_bits(0xff), VideoSet::ALL);
    assert_eq!(VideoSet::from_bits(0b11), VideoSet::NONE);
    for (codec, bits) in [(Av1, 4), (Hevc, 8), (H264, 16)] {
        assert_eq!(VideoSet::only(codec).bits(), bits);
        assert_eq!(
            Video::negotiate(advertised, VideoSet::from_bits(bits)),
            Some(codec)
        );
    }
}

#[test]
fn negotiation_and_header() {
    use Video::*;
    let h = session().header();
    assert_eq!(
        h,
        [0, 0, 0, 0, 0, 0, 0, 55, 0, 64, 0, 64, 0, 60, 2, 0x51, 0x6a, 0x13, 0x01]
    );
    assert_eq!(Session::parse(&h).unwrap(), session());
    assert!(Session::parse(&[h.as_slice(), &[0]].concat()).is_err());
    // The complete byte is a codec ID. A valid CRC cannot authorize other values.
    for id in 0..=u8::MAX {
        let mut header = h;
        header[14] = id;
        let crc = crc32fast::hash(&header[..HEADER - 4]);
        header[HEADER - 4..].copy_from_slice(&crc.to_be_bytes());
        let parsed = Session::parse(&header);
        if matches!(id, 0 | 2 | 3 | 4) {
            assert_eq!(parsed.unwrap().header(), header);
        } else {
            assert!(parsed.is_err());
        }
    }
    for i in 0..HEADER {
        assert!(Session::parse(&h[..i]).is_err());
        let mut bad = h;
        bad[i] ^= 1;
        assert!(Session::parse(&bad).is_err());
    }
    assert!(Session::new(1, Size::new(3, 4).unwrap(), 60, Some(H264)).is_err());
    assert!(Session::new(0, session().size(), 60, None).is_err());
}

#[test]
fn holds_and_single_unsampled_pixel() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut img = flat(3);
    let first = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
    rx.apply(&first, &mut hw).unwrap();
    assert!(tx.submit(&img, ROOM, &mut hw).unwrap().packet.is_none());
    *img.last_mut().unwrap() = 42;
    let next = tx.submit(&img, ROOM, &mut hw).unwrap();
    assert_eq!(next.features.changed, 0);
    let bytes = next.packet.unwrap();
    assert_eq!(session().inspect(&bytes).unwrap().base, 1);
    rx.apply(&bytes, &mut hw).unwrap();
    assert_eq!(rx.tick(), 3);
    assert_eq!(rx.display(), Some(img.as_slice()));
    assert!(hw.keys.is_empty());
}

#[test]
fn frozen_screen_survives_video_and_restores_exact_pixels() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut ui = flat(2);
    let p = tx.submit(&ui, ROOM, &mut hw).unwrap().packet.unwrap();
    rx.apply(&p, &mut hw).unwrap();
    for img in [moving(6), moving(7), ui.clone()] {
        let p = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
        rx.apply(&p, &mut hw).unwrap();
        assert_ne!(rx.display(), Some(img.as_slice()));
    }
    for i in 0..4 {
        ui[i] = 9;
        let d = tx.submit(&ui, ROOM, &mut hw).unwrap();
        let bytes = d.packet.unwrap();
        if i == 3 {
            assert_eq!(d.reason, Reason::Resume);
            assert_eq!(session().inspect(&bytes).unwrap().base, 1);
        } else {
            assert_eq!(d.reason, Reason::Hysteresis);
        }
        rx.apply(&bytes, &mut hw).unwrap();
    }
    assert_eq!(rx.display(), Some(ui.as_slice()));
    let v = tx
        .submit(&moving(1), ROOM, &mut hw)
        .unwrap()
        .packet
        .unwrap();
    assert_eq!(session().inspect(&v).unwrap().base, 0);
    assert_eq!(hw.keys, [true, false, false, false, false, false, true]);
}

#[test]
fn cuts_back_to_known_desktop_without_a_lossy_transition() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut ui = flat(7);
    let p = tx.submit(&ui, ROOM, &mut hw).unwrap().packet.unwrap();
    rx.apply(&p, &mut hw).unwrap();
    for i in 1..=4 {
        let p = tx
            .submit(&moving(i), ROOM, &mut hw)
            .unwrap()
            .packet
            .unwrap();
        rx.apply(&p, &mut hw).unwrap();
    }
    ui[99] = 13;
    let d = tx.submit(&ui, ROOM, &mut hw).unwrap();
    assert_eq!(d.reason, Reason::FrozenMatch);
    let p = d.packet.unwrap();
    assert_eq!(session().inspect(&p).unwrap().base, 1);
    rx.apply(&p, &mut hw).unwrap();
    assert_eq!(rx.display(), Some(ui.as_slice()));
}

#[test]
fn exact_scroll_is_not_full_motion() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut img: Vec<_> = (0u8..64).flat_map(|y| vec![y; 64 * 3]).collect();
    let p = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
    rx.apply(&p, &mut hw).unwrap();
    img.rotate_left(9 * 64 * 3);
    let d = tx.submit(&img, ROOM, &mut hw).unwrap();
    assert_eq!(d.features.changed, 1000);
    assert!(d.features.novel < 200);
    assert_eq!(d.mode, Mode::Screen);
    rx.apply(&d.packet.unwrap(), &mut hw).unwrap();
    assert_eq!(rx.display(), Some(img.as_slice()));
}

#[test]
fn discarded_trial_never_becomes_a_reference() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut img = flat(0);
    rx.apply(
        &tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap(),
        &mut hw,
    )
    .unwrap();
    img[0] = 1;
    let tiny = Budget {
        refresh: 32,
        delta: 32,
    };
    let d = tx.submit(&img, tiny, &mut hw).unwrap();
    assert_eq!(d.reason, Reason::OverBudget);
    rx.apply(&d.packet.unwrap(), &mut hw).unwrap();
    assert_eq!(tx.screen_reference().unwrap(), (1, flat(0).as_slice()));
    for _ in 1..4 {
        assert!(tx.submit(&img, ROOM, &mut hw).unwrap().packet.is_none());
    }
    let p = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
    let key = session().inspect(&p).unwrap();
    // Restore from the last published record, not a new key or failed input.
    assert_eq!((key.base, key.mode), (1, Mode::Screen));
    assert_eq!(key.payload[..4], 2u32.to_be_bytes());
    rx.apply(&p, &mut hw).unwrap();
    assert_eq!(rx.display(), Some(img.as_slice()));
}

#[test]
fn automatic_seed_loss_repair_and_exact_delta() {
    let size = Size::new(512, 256).unwrap();
    let session = Session::new(41, size, 60, Some(Video::Av1)).unwrap();
    let mut tx = Sender::new(session);
    let mut rx = Receiver::new(Session::parse(&session.header()).unwrap());
    let mut hw = Mock::default();
    let mut src = vec![15; size.bytes()];
    for y in 0..size.height() {
        for x in 0..size.width() {
            if y % 20 < 12 && x % 9 == 0 {
                src[3 * (y * size.width() + x)] = (y % 20 + x % 8 + 99) as u8;
            }
        }
    }
    let budget = Budget {
        refresh: 8000,
        delta: 2000,
    };
    let first = tx.submit(&src, budget, &mut hw).unwrap();
    assert_eq!(first.reason, Reason::ColumnSeed);
    let key = first.packet.unwrap();
    assert!(key.len() <= budget.refresh);
    assert!(session.inspect(&key).unwrap().column_seed);
    // Cross both of the former budget cutoffs: the same desktop should
    // not get a larger seed or switch to ordinary strips just for more room.
    for refresh in [4_000, 50_000] {
        let mut other = Sender::new(session);
        let d = other
            .submit(&src, Budget { refresh, ..budget }, &mut hw)
            .unwrap();
        assert_eq!(d.packet.unwrap(), key);
    }
    let mut missing = Receiver::new(session);
    rx.apply(&key, &mut hw).unwrap();
    assert_eq!(rx.display().unwrap(), src);
    src[3] ^= 1;
    let delta = tx.submit(&src, budget, &mut hw).unwrap().packet.unwrap();
    let r = session.inspect(&delta).unwrap();
    assert!(!r.column_seed);
    assert_eq!(r.base, 1);
    assert_eq!(r.payload[..4], 2u32.to_be_bytes());
    assert!(missing.apply(&delta, &mut hw).is_err());
    rx.apply(&delta, &mut hw).unwrap();
    assert_eq!(rx.display().unwrap(), src);
    tx.request_refresh();
    let restart = tx.submit(&src, budget, &mut hw).unwrap().packet.unwrap();
    assert_eq!(session.inspect(&restart).unwrap().base, 0);
    // Even a valid envelope cannot authorize an invalid reconstruction.
    let mut bad = restart.clone();
    bad[13] ^= 1;
    let end = bad.len() - 4;
    let mut hash = crc32fast::Hasher::new();
    hash.update(&session.header()[..HEADER - 4]);
    hash.update(&bad[..end]);
    bad[end..].copy_from_slice(&hash.finalize().to_be_bytes());
    assert!(session.inspect(&bad).is_ok());
    assert!(rx.apply(&bad, &mut hw).is_err());
    assert_eq!(rx.tick(), 2);
    assert_eq!(rx.display().unwrap(), src);
    missing.apply(&restart, &mut hw).unwrap();
    assert_eq!(missing.display().unwrap(), src);
    assert!(hw.keys.is_empty());
}

#[test]
fn full_column_dictionary_falls_back_to_strips_before_video() -> Result<()> {
    let size = Size::new(512, 1536)?;
    let s = Session::new(1, size, 60, Some(Video::H264))?;
    let mut rgb = vec![0; size.bytes()];
    // More than 8192 unique columns, but easy to code horizontally.
    for y in (0..512).step_by(24) {
        for x in 0..512 {
            let p = 3 * (y * 512 + x);
            rgb[p..p + 3].copy_from_slice(&[x as u8, (x >> 8) as u8, (y / 24 + 1) as u8]);
        }
    }
    assert!(riv_core::column_seed::encode(size, &rgb, usize::MAX)?.is_none());
    let budget = Budget::from_link(4000, 60, 200, 0);
    let mut tx = Sender::new(s);
    let mut rx = Receiver::new(s);
    let mut hw = Mock::default();
    let first = tx.submit(&rgb, budget, &mut hw)?;
    assert_eq!(
        first.mode,
        Mode::Screen,
        "{:?} {:?}",
        first.reason,
        first.features
    );
    let p = first.packet.unwrap();
    assert!(p.len() <= budget.refresh && !s.inspect(&p)?.column_seed);
    rx.apply(&p, &mut hw)?;
    assert!(rx.display().unwrap() == rgb);
    assert!(hw.keys.is_empty());
    Ok(())
}

#[test]
fn idle_video_can_replace_a_stale_anchor_without_overspending_delta() -> Result<()> {
    let (mut tx, mut rx, mut hw) = pair();
    let original = flat(1);
    let desktop = flat(7);
    for img in [&original, &moving(1), &desktop] {
        let packet = tx.submit(img, ROOM, &mut hw)?.packet.unwrap();
        rx.apply(&packet, &mut hw)?;
    }
    assert_eq!(hw.keys, [true, false]);
    assert!(tx.request_refinement());
    let tight = Budget {
        delta: 16,
        refresh: 24,
    };
    assert!(tx.submit(&desktop, tight, &mut hw)?.packet.is_none());
    assert_eq!(tx.screen_reference().unwrap(), (1, original.as_slice()));
    assert!(tx.request_refinement());
    let restored = tx.submit(&desktop, Budget { delta: 16, ..ROOM }, &mut hw)?;
    assert_eq!((restored.mode, restored.base), (Mode::Screen, 0));
    let p = restored.into_framed().unwrap();
    assert!(!p.key);
    rx.apply(&p.data, &mut hw)?;
    assert_eq!(rx.display().unwrap(), desktop);
    assert!(tx.submit(&desktop, ROOM, &mut hw)?.packet.is_none());
    assert_eq!(hw.keys, [true, false]);
    Ok(())
}

#[test]
fn stable_edits_recover_early_after_a_video_start() -> Result<()> {
    let (mut tx, mut rx, mut hw) = pair();
    let mut desktop = flat(5);
    for (i, img) in [moving(1), desktop.clone()].iter().enumerate() {
        let d = tx.submit(img, ROOM, &mut hw)?;
        assert_eq!(d.mode, Mode::Video(Video::Av1));
        assert_eq!(d.tick, i as u32 + 1);
        rx.apply(&d.packet.unwrap(), &mut hw)?;
    }
    for i in 0..2 {
        desktop[i] = 23;
        let d = tx.submit(&desktop, ROOM, &mut hw)?;
        if i == 1 {
            assert_eq!(d.reason, Reason::Resume);
        }
        rx.apply(&d.packet.unwrap(), &mut hw)?;
    }
    assert_eq!(rx.display().unwrap(), desktop);
    Ok(())
}

#[test]
fn missing_screen_then_repair_even_if_static() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut img = flat(7);
    let first = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
    rx.apply(&first, &mut hw).unwrap();
    img[0] ^= 1;
    let _lost = tx.submit(&img, ROOM, &mut hw).unwrap();
    img[1] ^= 2;
    let p = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
    assert!(rx.apply(&p, &mut hw).is_err());
    assert_eq!(rx.tick(), 1);
    assert_eq!(rx.display().unwrap(), flat(7));
    tx.request_refresh();
    let p = tx.submit(&img, ROOM, &mut hw).unwrap().packet.unwrap();
    assert_eq!(session().inspect(&p).unwrap().base, 0);
    rx.apply(&p, &mut hw).unwrap();
    assert!(rx.apply(&first, &mut hw).is_err());
    assert_eq!(rx.display(), Some(img.as_slice()));
}

#[test]
fn video_loss_and_decoder_failure_require_independent_restart() {
    let (mut tx, mut rx, mut hw) = pair();
    let first = tx
        .submit(&moving(1), ROOM, &mut hw)
        .unwrap()
        .packet
        .unwrap();
    rx.apply(&first, &mut hw).unwrap();
    assert!(tx
        .submit(&moving(1), ROOM, &mut hw)
        .unwrap()
        .packet
        .is_none());
    let lost = tx
        .submit(&moving(2), ROOM, &mut hw)
        .unwrap()
        .packet
        .unwrap();
    assert_eq!(session().inspect(&lost).unwrap().base, 1);
    let third = tx
        .submit(&moving(3), ROOM, &mut hw)
        .unwrap()
        .packet
        .unwrap();
    assert!(rx.apply(&third, &mut hw).is_err());
    hw.fail_decode = true;
    assert!(rx.apply(&lost, &mut hw).is_err());
    hw.fail_decode = false;
    assert!(rx.apply(&lost, &mut hw).is_err());
    assert_eq!(rx.tick(), 1);
    assert_eq!(rx.display().unwrap(), flat(254));
    tx.request_refresh();
    let key = tx
        .submit(&moving(3), ROOM, &mut hw)
        .unwrap()
        .packet
        .unwrap();
    rx.apply(&key, &mut hw).unwrap();
    assert_eq!(rx.display().unwrap(), flat(252));
    assert_eq!(hw.keys, [true, false, false, true]);
}

#[test]
fn bad_packets_and_other_sessions_cannot_replace_display() {
    let (mut tx, mut rx, mut hw) = pair();
    let key = tx.submit(&flat(0), ROOM, &mut hw).unwrap().packet.unwrap();
    let wrong = Session::new(56, session().size(), 60, Some(Video::Av1)).unwrap();
    assert!(wrong.inspect(&key).is_err());
    assert!(rx
        .apply(&vec![0; session().max_record() + 1], &mut hw)
        .is_err());
    for i in 0..key.len() {
        assert!(rx.apply(&key[..i], &mut hw).is_err());
        let mut corrupt = key.clone();
        corrupt[i] ^= 1;
        assert!(rx.apply(&corrupt, &mut hw).is_err());
    }
    assert!(rx.display().is_none());
    rx.apply(&key, &mut hw).unwrap();
    assert!(rx.apply(&key, &mut hw).is_err());
}

#[test]
fn no_video_and_backend_failure_are_explicit() {
    let (mut tx, mut rx, mut hw) = pair();
    hw.ignore_key = true;
    assert!(tx.submit(&moving(3), ROOM, &mut hw).is_err());
    tx.disable_video();
    let d = tx.submit(&moving(3), FULL, &mut hw).unwrap();
    assert_eq!((d.tick, d.mode), (1, Mode::Screen));
    rx.apply(&d.packet.unwrap(), &mut hw).unwrap();
    assert_eq!(rx.display().unwrap(), moving(3));
    let config = Session::new(7, Size::new(1, 1).unwrap(), 60, None).unwrap();
    let mut tx = Sender::new(config);
    assert!(tx.submit(&[], FULL, &mut hw).is_err());
    let d = tx.submit(&[1, 2, 3], FULL, &mut hw).unwrap();
    assert_eq!(d.reason, Reason::ScreenOnly);
    assert_eq!(hw.keys, [true]);
}

#[test]
fn queued_bytes_saturate_and_prevent_oversized_start() {
    let (mut tx, _, mut hw) = pair();
    let budget = Budget::from_link(8000, 60, 80, 1000);
    assert_eq!((budget.refresh, budget.delta), (79000, 32333));
    let budget = Budget::from_link(8000, 60, 80, 90000);
    assert_eq!((budget.refresh, budget.delta), (0, 0));
    let d = tx.submit(&flat(0), budget, &mut hw).unwrap();
    assert_eq!(d.reason, Reason::OverBudget);
    assert_eq!(d.mode, Mode::Video(Video::Av1));
}

#[test]
fn lost_desktop_update_cannot_be_repaired_by_an_unrelated_video_key() {
    let (mut tx, mut rx, mut hw) = pair();
    let mut ui = flat(1);
    let first = tx.submit(&ui, ROOM, &mut hw).unwrap().packet.unwrap();
    rx.apply(&first, &mut hw).unwrap();
    ui[0] = 77;
    let _lost = tx.submit(&ui, ROOM, &mut hw).unwrap();
    for i in 0..5 {
        let p = tx
            .submit(&moving(i), ROOM, &mut hw)
            .unwrap()
            .packet
            .unwrap();
        rx.apply(&p, &mut hw).unwrap();
    }
    let returning = tx.submit(&ui, ROOM, &mut hw).unwrap().packet.unwrap();
    assert_eq!(session().inspect(&returning).unwrap().base, 2);
    assert!(rx.apply(&returning, &mut hw).is_err());
    assert_eq!(rx.tick(), 7);
    assert_eq!(rx.display().unwrap(), flat(251));
    tx.request_refresh();
    let key = tx.submit(&ui, ROOM, &mut hw).unwrap().packet.unwrap();
    assert_eq!(session().inspect(&key).unwrap().base, 0);
    rx.apply(&key, &mut hw).unwrap();
    assert_eq!(rx.display(), Some(ui.as_slice()));
}

#[test]
fn failed_static_refinement_does_not_keep_retrying_on_holds() {
    let (mut tx, _, mut hw) = pair();
    let img = moving(1);
    tx.submit(&img, ROOM, &mut hw).unwrap();
    let tiny = Budget {
        refresh: 20,
        delta: 20,
    };
    for _ in 0..4 {
        assert!(tx.submit(&img, tiny, &mut hw).unwrap().packet.is_none());
    }
    for _ in 0..40 {
        assert!(tx.submit(&img, ROOM, &mut hw).unwrap().packet.is_none());
    }
    assert_eq!(hw.keys, [true]);
}
