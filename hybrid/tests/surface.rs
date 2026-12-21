use riv_hybrid::*;
use std::io;

struct Probe {
    pixels: Vec<u8>,
    reads: u32,
    video_keys: Vec<bool>,
    damage: Option<(u32, Damage)>,
}

impl Surface for Probe {
    fn screen_damage(&self) -> Option<(u32, Damage)> {
        self.damage
    }
    fn rgb(&mut self) -> io::Result<&[u8]> {
        self.reads += 1;
        Ok(&self.pixels)
    }
    fn video(&mut self, key: bool) -> io::Result<AccessUnit> {
        self.video_keys.push(key);
        Ok(AccessUnit {
            key,
            bytes: vec![5],
        })
    }
}

fn setup() -> (Sender, Probe, Observation, Budget) {
    let size = Size::new(64, 32).unwrap();
    let session = Session::new(1, size, 60, Some(Video::Av1)).unwrap();
    (
        Sender::new(session),
        Probe {
            pixels: vec![11; size.bytes()],
            reads: 0,
            video_keys: vec![],
            damage: None,
        },
        Observation {
            size,
            base: 0,
            identical: false,
            features: Features::default(),
        },
        Budget::from_link(8000, 60, 100, 0),
    )
}

#[test]
fn unrelated_lossless_mask_cannot_suppress_a_pixel() {
    struct Never;
    impl VideoDecoder for Never {
        fn decode(&mut self, _: &[u8], _: bool) -> io::Result<Vec<u8>> {
            panic!("unexpected video")
        }
    }
    let (mut sender, mut gpu, mut info, b) = setup();
    let mut receiver = Receiver::new(Session::new(1, info.size, 60, Some(Video::Av1)).unwrap());
    info.features.flat = 1000;
    let first = sender.submit_surface(info, b, &mut gpu).unwrap();
    receiver
        .apply(first.packet.as_ref().unwrap(), &mut Never)
        .unwrap();
    gpu.pixels[5] ^= 6;
    info.base = first.tick;
    gpu.damage = Some((first.tick + 1, Damage { strips: 0, dy: 0 }));
    let delta = sender.submit_surface(info, b, &mut gpu).unwrap();
    receiver.apply(&delta.packet.unwrap(), &mut Never).unwrap();
    assert_eq!(receiver.display().unwrap(), gpu.pixels);
}

#[test]
fn direct_video_and_hold_never_require_host_pixels() {
    let (mut sender, mut gpu, mut info, b) = setup();
    let first = sender.submit_surface(info, b, &mut gpu).unwrap();
    assert_eq!(first.mode, Mode::Video(Video::Av1));
    info.base = first.tick;
    info.identical = true;
    assert!(sender
        .submit_surface(info, b, &mut gpu)
        .unwrap()
        .packet
        .is_none());
    info.identical = false;
    sender.submit_surface(info, b, &mut gpu).unwrap();
    info.base = 3;
    info.identical = true;
    sender.request_refresh();
    assert!(sender
        .submit_surface(info, b, &mut gpu)
        .unwrap()
        .packet
        .is_some());
    assert_eq!(gpu.reads, 0);
    assert_eq!(gpu.video_keys, [true, false, true]);
}

#[test]
fn reject_stale_damage_or_wrong_dimensions_before_advancing() {
    let (mut sender, mut gpu, mut info, b) = setup();
    info.identical = true;
    assert!(sender.submit_surface(info, b, &mut gpu).is_err());
    info.identical = false;
    info.features.flat = 1000;
    let d = sender.submit_surface(info, b, &mut gpu).unwrap();
    assert_eq!((d.tick, d.mode), (1, Mode::Screen));
    info.identical = true;
    assert!(sender.submit_surface(info, b, &mut gpu).is_err());
    info.base = 1;
    let wrong = Observation {
        size: Size::new(32, 64).unwrap(),
        ..info
    };
    assert!(sender.submit_surface(wrong, b, &mut gpu).is_err());
    let d = sender.submit_surface(info, b, &mut gpu).unwrap();
    assert_eq!((d.tick, d.reason), (2, Reason::Hold));
    assert_eq!(gpu.reads, 1);
}

#[test]
fn oversize_trial_uses_video_and_does_not_publish_trial() {
    let (mut sender, mut gpu, mut info, _) = setup();
    info.features.flat = 1000;
    let d = sender
        .submit_surface(
            info,
            Budget {
                refresh: 30,
                delta: 30,
            },
            &mut gpu,
        )
        .unwrap();
    assert_eq!(d.reason, Reason::OverBudget);
    assert_eq!(gpu.reads, 1);
    assert_eq!(gpu.video_keys, [true]);
    assert!(sender.screen_reference().is_none());
}

#[test]
fn insufficient_header_budget_never_requests_pixels() {
    let (mut sender, mut gpu, mut info, _) = setup();
    info.features.flat = 1000;
    let b = Budget {
        refresh: 15,
        delta: 15,
    };
    let d = sender.submit_surface(info, b, &mut gpu).unwrap();
    assert_eq!(d.reason, Reason::OverBudget);
    assert_eq!(gpu.reads, 0);
}

#[test]
fn explicit_static_refinement_uses_one_opportunity_and_never_forces_an_idr() {
    let (mut sender, mut source, mut info, room) = setup();
    assert!(!sender.request_refinement());
    let tight = Budget {
        refresh: 30,
        delta: 30,
    };
    let first = sender.submit_surface(info, room, &mut source).unwrap();
    assert_eq!(first.mode, Mode::Video(Video::Av1));
    info.base = first.tick;
    info.identical = true;
    for _ in 0..12 {
        let d = sender.submit_surface(info, tight, &mut source).unwrap();
        assert_eq!(d.reason, Reason::Hold);
    }
    assert_eq!(source.reads, 1);
    assert!(sender.request_refinement());
    let still_too_big = sender.submit_surface(info, tight, &mut source).unwrap();
    assert_eq!(still_too_big.reason, Reason::Hold);
    for _ in 0..20 {
        assert!(sender
            .submit_surface(info, room, &mut source)
            .unwrap()
            .packet
            .is_none());
    }
    assert_eq!(source.reads, 2);
    assert!(sender.request_refinement());
    let exact = sender.submit_surface(info, room, &mut source).unwrap();
    assert_eq!(exact.mode, Mode::Screen);
    assert_eq!(source.reads, 3);
    assert_eq!(source.video_keys, [true]);
    assert!(!sender.request_refinement());
}

#[test]
fn refinement_request_is_not_used_on_a_moving_frame_or_after_loss() {
    let (mut sender, mut source, mut info, room) = setup();
    info.base = sender.submit_surface(info, room, &mut source).unwrap().tick;
    assert!(sender.request_refinement());
    source.pixels[0] ^= 1;
    let second = sender.submit_surface(info, room, &mut source).unwrap();
    info.base = second.tick;
    info.identical = true;
    assert!(sender
        .submit_surface(info, room, &mut source)
        .unwrap()
        .packet
        .is_none());
    assert_eq!(source.reads, 0);
    assert!(sender.request_refinement());
    sender.request_refresh();
    assert!(!sender.request_refinement());
    let refresh = sender.submit_surface(info, room, &mut source).unwrap();
    assert_eq!(refresh.reason, Reason::Refresh);
    assert_eq!(source.video_keys, [true, false, true]);
}

#[test]
fn negative_evidence_blocks_readback_until_budget_or_content_improves() {
    let (mut sender, mut gpu, mut info, room) = setup();
    info.features.flat = 800;
    let tiny = Budget {
        refresh: 30,
        delta: 30,
    };
    for i in 0..500 {
        gpu.pixels.fill(i as u8);
        let d = sender.submit_surface(info, tiny, &mut gpu).unwrap();
        assert_eq!(d.mode, Mode::Video(Video::Av1));
        if i == 0 || i == 240 {
            assert_eq!(d.reason, Reason::OverBudget);
        } else if i >= 4 {
            assert_eq!(d.reason, Reason::Deferred);
        }
        info.base = d.tick;
    }
    assert_eq!(gpu.reads, 2);
    gpu.pixels.fill(77);
    let d = sender.submit_surface(info, room, &mut gpu).unwrap();
    assert_eq!(d.mode, Mode::Screen);
    assert_eq!(gpu.reads, 3);
}

#[test]
fn switching_to_refresh_class_does_not_fake_link_recovery() {
    let (mut sender, mut gpu, mut info, room) = setup();
    info.features.flat = 850;
    sender.submit_surface(info, room, &mut gpu).unwrap();
    info.base = 1;
    let pressure = Budget {
        refresh: room.refresh,
        delta: 32,
    };
    for i in 2..100 {
        gpu.pixels[0] = i;
        let d = sender.submit_surface(info, pressure, &mut gpu).unwrap();
        assert_eq!(d.mode, Mode::Video(Video::Av1));
        info.base = d.tick;
    }
    assert_eq!(gpu.reads, 2);
    assert_eq!(sender.screen_reference().unwrap().0, 1);
    gpu.pixels[0] = 11;
    info.features.changed = 800;
    info.features.novel = 700;
    info.features.frozen_match = 1000;
    let back = sender.submit_surface(info, pressure, &mut gpu).unwrap();
    assert_eq!(back.reason, Reason::FrozenMatch);
    assert_eq!(gpu.reads, 3);
}

#[test]
fn long_pressure_is_capped_but_an_actual_cut_can_escape() {
    let (mut sender, mut gpu, mut info, room) = setup();
    info.features.flat = 780;
    let tight = Budget {
        refresh: 30,
        delta: 30,
    };
    let mut attempts = Vec::new();
    for i in 0..6000 {
        gpu.pixels.fill(i as u8);
        let before = gpu.reads;
        let d = sender.submit_surface(info, tight, &mut gpu).unwrap();
        if gpu.reads != before {
            attempts.push(i);
        }
        assert_eq!(d.mode, Mode::Video(Video::Av1));
        info.base = d.tick;
    }
    // 4, 8, 16, 32, 32 nominal seconds, not one full trial every 30 frames.
    assert_eq!(attempts, [0, 240, 720, 1680, 3600, 5520]);
    gpu.pixels.fill(17);
    info.features.flat = 990;
    let d = sender.submit_surface(info, tight, &mut gpu).unwrap();
    assert_eq!(d.reason, Reason::OverBudget);
    assert_eq!(gpu.reads, 7);
    sender.request_refresh();
    info.base = d.tick;
    let key = sender.submit_surface(info, room, &mut gpu).unwrap();
    assert_eq!(key.reason, Reason::Refresh);
    assert_eq!(gpu.video_keys.last(), Some(&true));
}
