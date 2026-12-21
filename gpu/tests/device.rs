#![cfg(all(windows, target_arch = "x86_64"))]

use anyhow::Result;
use riv_gpu::d3d11::{Device, Path, Preset, Stream, StreamConfig};
use riv_hybrid::{Budget, Mode, Reason, Session, Size, Video, VideoSet};

fn av1(id: u64, kbps: u32, path: Path) -> StreamConfig {
    StreamConfig {
        path,
        require_video: true,
        ..StreamConfig::new(id, 60, kbps, VideoSet::AV1)
    }
}

#[test]
#[ignore = "requires a D3D11 capture device"]
fn empty_video_set_runs_lossless_without_nvenc() -> Result<()> {
    use riv_hybrid::{SurfaceReceiver, HEADER};
    let size = Size::new(640, 360)?;
    let config = StreamConfig::new(91, 60, 8000, VideoSet::NONE);
    let mut stream = Stream::open_auto(Device::nvidia(size)?, config)?;
    let s = stream.session();
    assert_eq!(s.video(), None);
    assert!(!stream.supports_dynamic_bitrate());
    assert_eq!(stream.bitrate_kbps(), 0);
    assert!(!stream.set_bitrate(4000)?);
    let mut rx = SurfaceReceiver::<()>::new(s);
    let budget = Budget::from_link(4000, 60, 0, 0);
    for i in 0..2 {
        let rgb: Vec<_> = (0..size.bytes()).map(|x| (x * 17 + i) as u8).collect();
        let frame = stream.device().upload(&rgb)?;
        let p = stream.submit_framed(&frame, 4000, budget, false)?.unwrap();
        assert_eq!(p.key, i == 0);
        let record = if p.key {
            assert_eq!(Session::parse(&p.data[..HEADER])?, s);
            &p.data[HEADER..]
        } else {
            &p.data[..]
        };
        assert_eq!(s.inspect(record)?.mode, Mode::Screen);
        rx.apply_with(record, |_, _| unreachable!())?;
        assert!(rx.screen_update(None).unwrap().rgb == rgb);
        assert!(stream.submit_framed(&frame, 8000, budget, false)?.is_none());
    }
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and dynamic H.264 NVENC"]
fn framed_video_changes_bitrate_without_losing_desktop_history() -> Result<()> {
    use riv_hybrid::{CanvasDecoder, CANVAS_HEADER, HEADER};
    let size = Size::new(640, 360)?;
    let config = StreamConfig {
        require_video: true,
        ..StreamConfig::new(91, 60, 8000, VideoSet::H264)
    };
    let mut stream = Stream::open_auto(Device::nvidia(size)?, config)?;
    let session = stream.session();
    let mut rx = CanvasDecoder::new(session.video());
    let screen = stream.device().upload(&vec![0; size.bytes()])?;
    let motion = stream.device().upload(&vec![127; size.bytes()])?;
    let room = Budget::from_link(8000, 60, 200, 0);
    let no_room = Budget::from_link(4000, 60, 0, 0);
    let mut out = Vec::new();
    let first = stream.submit_framed(&screen, 8000, room, false)?.unwrap();
    assert!(first.key);
    assert_eq!(Session::parse(&first.data[..HEADER])?, session);
    rx.decode_into(true, size, &first.data, &mut out)?;
    assert_eq!(out.len(), CANVAS_HEADER + 640 * 360 * 4);
    assert!(stream.submit_framed(&screen, 4000, room, false)?.is_none());
    assert_eq!(stream.bitrate_kbps(), 8000);
    let video = stream
        .submit_framed(&motion, 4000, no_room, false)?
        .unwrap();
    assert_eq!(stream.bitrate_kbps(), 4000);
    assert!(!video.key);
    let r = session.inspect(&video.data)?;
    assert_eq!((r.mode, r.base), (Mode::Video(Video::H264), 0));
    out.clear();
    rx.decode_into(false, size, &video.data, &mut out)?;
    assert_eq!(&out[CANVAS_HEADER..], r.payload);
    let key = stream.submit_framed(&motion, 4000, no_room, true)?.unwrap();
    assert!(key.key);
    CanvasDecoder::new(session.video()).decode_into(true, size, &key.data, &mut out)?;
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn spatial_clipped_tiles_hold_each_layer_and_restore() -> Result<()> {
    use riv_hybrid::{Partition, Region, SurfaceReceiver};
    let size = Size::new(642, 362)?;
    let room = Budget::from_link(8_000, 60, 200, 0);
    let r = Region {
        left: 154,
        top: 86,
        right: 474,
        bottom: 266,
    };
    let mut stream = Stream::open_auto(Device::nvidia(size)?, av1(17, 8000, Path::Interactive))?;
    let s = stream.session();
    let mut rx = SurfaceReceiver::<u32>::new(s);
    let mut rgb = vec![33; size.bytes()];
    let index = |x, y| ((y * size.width()) + x) * 3usize;
    stream.set_partition(Partition::Fixed(r))?;
    for tick in 1..=6 {
        match tick {
            2 => rgb[index(r.left, r.top)] ^= 1,
            3 => rgb[index(r.left - 1, r.top)] ^= 1,
            4 => {
                stream.set_bitrate(4000)?;
                rgb[index(r.right - 1, r.bottom - 1)] ^= 1;
                rgb[index(r.right, r.bottom - 1)] ^= 1;
            }
            6 => stream.request_refresh(),
            _ => {}
        }
        let frame = stream.device().upload(&rgb)?;
        let (d, timing) = stream.submit(&frame, room)?;
        assert_eq!(d.mode, Mode::Spatial(r));
        if tick == 5 {
            assert!(d.packet.is_none());
            continue;
        }
        let packet = d.packet.unwrap();
        let record = s.inspect(&packet)?;
        let v = record.overlay.unwrap();
        if tick == 2 {
            assert!(record.payload.is_empty());
            assert_eq!(timing.bgra_bytes, 0);
        } else if tick == 3 {
            assert!(v.data.is_empty() && timing.video.is_zero());
            assert_eq!(v.base, 2);
        } else if tick == 6 {
            assert_eq!((record.base, v.base), (0, 0));
        }
        rx.apply_sized(&packet, |_, _, expected| {
            assert_eq!(expected, Size::new(320, 180)?);
            Ok((expected, tick))
        })?;
        let screen = rx.screen_update(None).unwrap();
        assert_eq!(
            screen.rgb[index(r.left - 1, r.top)],
            rgb[index(r.left - 1, r.top)]
        );
        assert_eq!(
            screen.rgb[index(r.right, r.bottom - 1)],
            rgb[index(r.right, r.bottom - 1)]
        );
    }
    stream.set_partition(Partition::Whole)?;
    let (close, _) = stream.submit(&stream.device().upload(&rgb)?, room)?;
    rx.apply_with(&close.packet.unwrap(), |_, _| panic!("expected desktop"))?;
    assert!(rx.screen_update(None).unwrap().rgb == rgb);
    assert!(rx.video().is_none());
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn video_only_preserves_references_and_never_maps_a_capture() -> Result<()> {
    let size = Size::new(640, 360)?;
    let room = Budget::from_link(64_000, 120, 200, 0);
    let config = StreamConfig {
        preset: Preset::P1,
        fps: 120,
        ..av1(98, 8000, Path::VideoOnly)
    };
    let mut stream = Stream::open_auto(Device::nvidia(size)?, config)?;
    let session = stream.session();
    let rgb = vec![123; size.bytes()];
    let f = stream.device().upload(&rgb)?;
    let (first, t) = stream.submit(&f, room)?;
    assert_eq!(first.mode, Mode::Video(Video::Av1));
    assert!(!stream.request_refinement());
    assert_eq!(session.inspect(&first.packet.unwrap())?.base, 0);
    assert_eq!((t.metadata_bytes, t.bgra_bytes), (0, 0));
    assert!(t.readback.is_zero() && t.analysis.is_zero());
    for _ in 0..6 {
        let (hold, t) = stream.submit(&f.clone(), room)?;
        assert!(hold.packet.is_none() && t.video.is_zero());
        assert_eq!((t.metadata_bytes, t.bgra_bytes), (0, 0));
    }
    // The caller, not a GPU comparison, controls distinct video inputs.
    let b = stream.device().upload(&rgb)?;
    stream.set_bitrate(4000)?;
    let (next, t) = stream.submit(&b, room)?;
    assert_eq!(session.inspect(&next.packet.unwrap())?.base, first.tick);
    assert_eq!((t.metadata_bytes, t.bgra_bytes), (0, 0));
    stream.request_refresh();
    let (key, _) = stream.submit(&b, room)?;
    assert_eq!(session.inspect(&key.packet.unwrap())?.base, 0);
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn sparse_rgb_pack_clips_falls_back_and_survives_a_rejected_trial() -> Result<()> {
    struct Never;
    impl riv_hybrid::VideoDecoder for Never {
        fn decode(&mut self, _: &[u8], _: bool) -> std::io::Result<Vec<u8>> {
            panic!("unexpected video decode")
        }
    }
    let size = Size::new(642, 362)?;
    let mut tx = Stream::open_auto(Device::nvidia(size)?, av1(90, 8000, Path::Interactive))?;
    let s = tx.session();
    let mut rx = riv_hybrid::Receiver::new(s);
    let mut rgb = vec![2; size.bytes()];
    let room = Budget::from_link(32_000, 60, 200, 0);
    let first = tx.device().upload(&rgb)?;
    let (key, _) = tx.submit(&first, room)?;
    rx.apply(&key.packet.unwrap(), &mut Never)?;
    let (hold, t) = tx.submit(&first, room)?;
    assert!(hold.packet.is_none());
    assert_eq!((t.metadata_bytes, t.bgra_bytes), (0, 0));
    for i in 0..3 {
        for (x, y) in [(0, 0), (31, 15), (32, 16), (641, 361), (640, 356)] {
            let p = 3 * (y * size.width() + x);
            rgb[p..p + 3].copy_from_slice(&[i * 70, x as u8, y as u8]);
        }
        if i == 1 {
            // More than the predicted eight slots. Partial data must not
            // be used; the ordinary staging pass covers every dirty tile.
            for j in 0..16 {
                rgb[3 * (size.width() * 150 + 32 * j)] = 97;
            }
        }
        let frame = tx.device().upload(&rgb)?;
        let (decision, t) = tx.submit(&frame, room)?;
        if i == 0 {
            assert_eq!(t.regions, 0);
            assert_eq!(t.bgra_bytes, 8 * 32 * 16 * 3);
        } else if i == 1 {
            assert!(t.regions > 0 && t.bgra_bytes > 8 * 32 * 16 * 3);
        }
        rx.apply(&decision.packet.unwrap(), &mut Never)?;
        assert!(rx.display().unwrap() == rgb);
    }
    rgb[0] ^= 1;
    let candidate = tx.device().upload(&rgb)?;
    let tiny = Budget {
        refresh: 24,
        delta: 24,
    };
    let (video, t) = tx.submit(&candidate, tiny)?;
    assert_eq!(video.reason, Reason::OverBudget);
    assert!(t.regions == 0 && t.bgra_bytes > 0);
    // The fourth immutable repeat is a real screen trial. Rebuild from
    // this capture, never the previous invocation's cached tile payload.
    for _ in 0..3 {
        let (d, _) = tx.submit(&candidate, room)?;
        assert!(d.packet.is_none());
    }
    let (restored, t) = tx.submit(&candidate, room)?;
    assert_eq!(restored.mode, Mode::Screen);
    assert_eq!(t.bgra_bytes, size.width() * size.height() * 4);
    rx.apply(&restored.packet.unwrap(), &mut Never)?;
    assert!(rx.display().unwrap() == rgb);
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn rearm_a_static_desktop_after_send_credit_returns() -> Result<()> {
    let size = Size::new(640, 360)?;
    let mut stream = Stream::open_auto(Device::nvidia(size)?, av1(123, 8000, Path::Interactive))?;
    let s = stream.session();
    let frame = stream.device().upload(&vec![15; size.bytes()])?;
    let empty = Budget {
        refresh: 0,
        delta: 0,
    };
    let (first, _) = stream.submit(&frame, empty)?;
    assert_eq!(first.mode, Mode::Video(Video::Av1));
    for _ in 0..7 {
        let (d, t) = stream.submit(&frame, empty)?;
        assert_eq!(d.reason, Reason::Hold);
        assert!(t.readback.is_zero() && t.video.is_zero());
    }
    assert!(stream.request_refinement());
    let (exact, t) = stream.submit(&frame, Budget::from_link(8000, 60, 200, 0))?;
    assert_eq!(exact.mode, Mode::Screen);
    assert_eq!(s.inspect(&exact.packet.unwrap())?.base, 0);
    assert!(t.video.is_zero());
    assert_eq!(t.bgra_bytes, size.width() * size.height() * 4);
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn packed_scroll_and_reversal_match_original_with_clipped_tiles() -> Result<()> {
    struct NoVideo;
    impl riv_hybrid::VideoDecoder for NoVideo {
        fn decode(&mut self, _: &[u8], _: bool) -> std::io::Result<Vec<u8>> {
            panic!("expected screen data")
        }
    }
    let size = Size::new(642, 362)?;
    let mut stream = Stream::open_auto(Device::nvidia(size)?, av1(70, 64000, Path::PackedScroll))?;
    let session = stream.session();
    let mut rx = riv_hybrid::Receiver::new(session);
    for (i, offset) in [0, 9, 18, 27, 18, 9, 8, 11, 32, 9, 14]
        .into_iter()
        .enumerate()
    {
        let mut rgb = vec![17; size.bytes()];
        for y in 0..size.height() {
            for x in 0..size.width() {
                if x % 32 < 6 {
                    let p = 3 * (y * size.width() + x);
                    rgb[p..p + 3].copy_from_slice(&[
                        (y + offset) as u8,
                        ((y + offset) >> 8) as u8,
                        x as u8,
                    ]);
                }
            }
        }
        *rgb.last_mut().unwrap() = i as u8;
        if i == 10 {
            // More than 192 residual tiles, without destroying the motion vote.
            for y in (0..size.height()).step_by(16) {
                for x in (0..size.width()).step_by(32) {
                    rgb[3 * (y * size.width() + x) + 2] = 240;
                }
            }
        }
        let f = stream.device().upload(&rgb)?;
        let (d, t) = stream.submit(&f, Budget::from_link(64000, 60, 200, 0))?;
        if i == 10 {
            assert_eq!(t.regions, 1);
            assert!(t.bgra_bytes > 4 * size.width() * size.height());
        } else if i >= 2 {
            assert!(t.moved_pixels > 0);
            assert_eq!(t.regions, 0);
            assert!(t.bgra_bytes > 0);
        }
        rx.apply(&d.packet.unwrap(), &mut NoVideo)?;
        assert!(rx.display().unwrap() == rgb, "incorrect frame {i}");
    }
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn diagonal_prediction_and_textured_video_still_detect_unsampled_pixels() -> Result<()> {
    let size = Size::new(768, 512)?;
    let room = Budget::from_link(64_000, 60, 200, 0);
    let mut tx = Stream::open_auto(Device::nvidia(size)?, av1(56, 8000, Path::Interactive))?;
    let s = tx.session();
    let mut rx = riv_hybrid::SurfaceReceiver::<()>::new(s);
    let mut moved = 0;
    for (left, top) in [(64, 64), (75, 67), (86, 70), (97, 73), (86, 70), (75, 67)] {
        let mut rgb = vec![21; size.bytes()];
        for y in 0..216 {
            for x in 0..320 {
                let p = 3 * ((y + top) * size.width() + left + x);
                rgb[p..p + 3].copy_from_slice(&[x as u8, y as u8, (x * y + x / 3) as u8]);
            }
        }
        let f = tx.device().upload(&rgb)?;
        let (d, t) = tx.submit(&f, room)?;
        assert_eq!(d.mode, Mode::Screen);
        moved += usize::from(t.moved_pixels > 0);
        rx.apply_with(&d.packet.unwrap(), |_, _| panic!("unexpected video"))?;
        assert!(rx.screen_update(None).unwrap().rgb == rgb);
    }
    assert!(moved >= 2);
    let mut rgb: Vec<_> = (0..size.bytes()).map(|i| (i * 19) as u8).collect();
    for _ in 0..2 {
        let (d, _) = tx.submit(&tx.device().upload(&rgb)?, room)?;
        assert_eq!(d.mode, Mode::Video(Video::Av1));
        for v in &mut rgb {
            *v ^= 0xff;
        }
    }
    for v in &mut rgb {
        *v ^= 0xff;
    }
    // Distinct immutable texture, identical RGB. Zero changed probes must
    // still run the full comparison before declaring HOLD.
    let (hold, _) = tx.submit(&tx.device().upload(&rgb)?, room)?;
    assert!(hold.packet.is_none());
    *rgb.last_mut().unwrap() ^= 1;
    let (edge, _) = tx.submit(&tx.device().upload(&rgb)?, room)?;
    assert_eq!(edge.features.changed, 0);
    assert!(edge.packet.is_some());
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn native_holds_edges_video_and_frozen_shadow() -> Result<()> {
    let size = Size::new(640, 360)?;
    let budget = Budget::from_link(8000, 60, 200, 0);
    let device = Device::nvidia(size)?;
    let mut ui = vec![0; size.bytes()];
    let a = device.upload(&ui)?;
    let mut stream = Stream::open_auto(device, av1(4, 8000, Path::Incremental))?;
    let session = stream.session();
    let (first, costs) = stream.submit(&a, budget)?;
    assert_eq!(first.mode, Mode::Screen);
    assert_eq!(costs.bgra_bytes, 640 * 360 * 4);
    let (hold, costs) = stream.submit(&a, budget)?;
    assert!(hold.packet.is_none());
    assert_eq!(costs.bgra_bytes, 0);
    *ui.last_mut().unwrap() = 1;
    let b = stream.device().upload(&ui)?;
    let (delta, costs) = stream.submit(&b, budget)?;
    assert!(delta.packet.is_some());
    assert_eq!(costs.bgra_bytes, 32 * 8 * 4);
    for t in 0..4 {
        let rgb = (0..size.bytes()).map(|n| (n + t) as u8).collect::<Vec<_>>();
        let f = stream.device().upload(&rgb)?;
        let (v, costs) = stream.submit(&f, budget)?;
        assert_eq!(v.mode, Mode::Video(Video::Av1));
        assert_eq!(costs.bgra_bytes, 0);
        assert!(costs.metadata_bytes > 0);
        assert!(costs.video.as_nanos() > 0);
    }
    let (restored, costs) = stream.submit(&a, budget)?;
    assert_eq!(restored.reason, Reason::FrozenMatch);
    assert_eq!(
        session.inspect(restored.packet.as_ref().unwrap())?.base,
        delta.tick
    );
    assert_eq!(costs.bgra_bytes, 32 * 8 * 4);
    stream.request_refresh();
    let (key, costs) = stream.submit(&a, budget)?;
    assert_eq!(session.inspect(&key.packet.unwrap())?.base, 0);
    assert_eq!(costs.bgra_bytes, 640 * 360 * 4);
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and NVENC AV1"]
fn rejected_readback_cannot_poison_frozen_pixels_or_future_damage() -> Result<()> {
    struct Never;
    impl riv_hybrid::VideoDecoder for Never {
        fn decode(&mut self, _: &[u8], _: bool) -> std::io::Result<Vec<u8>> {
            panic!("test skips the video chain")
        }
    }
    let size = Size::new(642, 362)?;
    let room = Budget::from_link(4000, 60, 200, 0);
    for path in [Path::Incremental, Path::PackedScroll] {
        let mut stream = Stream::open_auto(Device::nvidia(size)?, av1(5, 4000, path))?;
        let session = stream.session();
        let mut rx = riv_hybrid::Receiver::new(session);
        let mut img = vec![9; size.bytes()];
        let key = stream.device().upload(&img)?;
        let (first, _) = stream.submit(&key, room)?;
        rx.apply(&first.packet.unwrap(), &mut Never)?;
        // The changed first tile is read but its lossless packet cannot fit.
        img[0] = 187;
        let bad = stream.device().upload(&img)?;
        let tiny = Budget {
            refresh: 32,
            delta: 32,
        };
        let (v, t) = stream.submit(&bad, tiny)?;
        assert_eq!(v.reason, Reason::OverBudget);
        assert_eq!(t.bgra_bytes, 32 * 16 * 4);
        for phase in 0..4 {
            let video = (0..size.bytes())
                .map(|n| (n + phase) as u8)
                .collect::<Vec<_>>();
            let f = stream.device().upload(&video)?;
            let (v, t) = stream.submit(&f, room)?;
            assert_eq!(v.mode, Mode::Video(Video::Av1));
            assert_eq!(t.bgra_bytes, 0);
        }
        // A different edit in the same strip. The first tile must have
        // rolled back; GPU damage against the frozen lease will not read it.
        img[0] = 9;
        img[640 * 3] = 211;
        let current = stream.device().upload(&img)?;
        let (d, t) = stream.submit(&current, room)?;
        assert_eq!(d.reason, Reason::FrozenMatch);
        assert_eq!(t.bgra_bytes, 2 * 16 * 4);
        let packet = d.packet.unwrap();
        assert_eq!(session.inspect(&packet)?.base, 1);
        rx.apply(&packet, &mut Never)?;
        assert!(rx.display().unwrap() == img);
    }
    Ok(())
}
