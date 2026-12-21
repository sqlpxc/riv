#![cfg(all(windows, target_arch = "x86_64"))]

use anyhow::Result;
use riv_gpu::d3d11::{Device, Path, Stream, StreamConfig};
use riv_hybrid::rate::{Feedback, RateController};
use riv_hybrid::{Budget, Mode, Session, Size, Video, VideoSet};

#[test]
#[ignore = "requires D3D11 and dynamic NVENC AV1, HEVC and H.264"]
fn auto_open_publishes_the_selected_hardware_codec() -> Result<()> {
    use riv_hybrid::HEADER;
    use Video::*;
    let size = Size::new(640, 360)?;
    for (decoders, expected) in [
        (VideoSet::ALL, Av1),
        (VideoSet::H264 | VideoSet::HEVC, Hevc),
        (VideoSet::H264, H264),
    ] {
        let mut stream = Stream::open_auto(
            Device::nvidia(size)?,
            StreamConfig {
                path: Path::VideoOnly,
                ..StreamConfig::new(7, 60, 8000, decoders)
            },
        )?;
        assert!(stream.supports_dynamic_bitrate());
        assert_eq!(stream.session(), Session::new(7, size, 60, Some(expected))?);
        let frame = stream.device().upload(&vec![63; size.bytes()])?;
        let budget = Budget::from_link(4000, 60, 0, 0);
        let first = stream.submit_framed(&frame, 4000, budget, true)?.unwrap();
        assert!(first.key);
        let session = Session::parse(&first.data[..HEADER])?;
        assert_eq!(session, stream.session());
        assert_eq!(
            session.inspect(&first.data[HEADER..])?.mode,
            Mode::Video(expected)
        );
        assert_eq!(stream.bitrate_kbps(), 4000);
    }
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and dynamic NVENC AV1, HEVC and H.264"]
fn live_reconfiguration_no_idr_no_session_restart() -> Result<()> {
    let size = Size::new(640, 360)?;
    for codec in [Video::Av1, Video::Hevc, Video::H264] {
        let config = StreamConfig {
            path: Path::Incremental,
            require_video: true,
            ..StreamConfig::new(5, 60, 4000, VideoSet::only(codec))
        };
        let mut stream = Stream::open_auto(Device::nvidia(size)?, config)?;
        let session = stream.session();
        assert!(stream.supports_dynamic_bitrate(), "{codec:?}");
        assert!(stream.set_bitrate(0).is_err());
        assert!(stream.set_bitrate(500_001).is_err());
        assert_eq!(stream.bitrate_kbps(), 4000);
        let mut random = 123u32;
        let mut frames = Vec::new();
        for _ in 0..24 {
            let pixels = (0..size.bytes())
                .map(|_| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    (random >> 24) as u8
                })
                .collect::<Vec<_>>();
            frames.push(stream.device().upload(&pixels)?);
        }
        let mut volumes = [0; 3];
        let mut last = 0;
        for (i, rate) in [4000, 1000, 4000].into_iter().enumerate() {
            assert_eq!(stream.set_bitrate(rate)?, i != 0);
            assert!(!stream.set_bitrate(rate)?);
            assert_eq!(stream.bitrate_kbps(), rate);
            let b = Budget::from_link(rate, 60, 0, 0);
            for (j, f) in frames.iter().cycle().take(48).enumerate() {
                let (d, _) = stream.submit(f, b)?;
                let p = d.packet.unwrap();
                let record = session.inspect(&p)?;
                assert_eq!(record.mode, Mode::Video(codec));
                assert_eq!((record.base, record.tick), (last, last + 1));
                last = record.tick;
                if j >= 12 {
                    volumes[i] += record.payload.len();
                }
            }
        }
        eprintln!("{codec:?} steady bytes for 36 AUs: {volumes:?}");
        assert!(volumes[0] > volumes[1] * 2 && volumes[2] > volumes[1] * 2);
    }
    Ok(())
}

#[test]
#[ignore = "requires D3D11 and dynamic NVENC AV1"]
fn desktop_holds_coalesce_changes_and_blocked_input_is_not_consumed() -> Result<()> {
    let size = Size::new(640, 360)?;
    let mut tx = Stream::open_auto(
        Device::nvidia(size)?,
        StreamConfig {
            path: Path::Incremental,
            require_video: true,
            ..StreamConfig::new(33, 60, 8000, VideoSet::AV1)
        },
    )?;
    let session = tx.session();
    let mut rate = RateController::new(session, 500, 8000)?;
    let desktop = tx.device().upload(&vec![77; size.bytes()])?;
    let video = tx
        .device()
        .upload(&(0..size.bytes()).map(|x| x as u8).collect::<Vec<_>>())?;
    let (first, _) = tx.submit_adaptive(&desktop, &mut rate, 200, 0)?.unwrap();
    assert_eq!(first.mode, Mode::Screen);
    let len = first.packet.unwrap().len();
    rate.on_sent(first.tick, len, 0)?;
    rate.set_ceiling(4000)?;
    let (hold, time) = tx.submit_adaptive(&desktop, &mut rate, 200, 0)?.unwrap();
    assert!(hold.packet.is_none() && time.reconfigure.is_zero());
    assert_eq!(tx.bitrate_kbps(), 8000);
    let ack = Feedback {
        tick: first.tick,
        arrival_us: Some(30000),
        frames: 30,
        stalled: 30,
    };
    rate.on_feedback(&ack.encode(session)?, 41000)?;
    assert_eq!(rate.bitrate_kbps(), 3200);
    let (motion, time) = tx.submit_adaptive(&video, &mut rate, 200, 0)?.unwrap();
    assert_eq!(motion.mode, Mode::Video(Video::Av1));
    assert!(!time.reconfigure.is_zero());
    assert_eq!(tx.bitrate_kbps(), 3200);
    assert_eq!(motion.tick, 3);
    rate.on_sent(motion.tick, rate.window_bytes() + 1, 42000)?;
    assert!(tx.submit_adaptive(&desktop, &mut rate, 200, 0)?.is_none());
    rate.path_changed(true);
    tx.request_refresh();
    let (refresh, _) = tx.submit_adaptive(&video, &mut rate, 200, 0)?.unwrap();
    assert_eq!(refresh.tick, 4);
    assert_eq!(session.inspect(&refresh.packet.unwrap())?.base, 0);
    Ok(())
}
