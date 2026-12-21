#![cfg(all(windows, target_arch = "x86_64"))]

use anyhow::Result;
use riv_gpu::d3d11::{Device, Path, Stream};
use riv_hybrid::rate::{Feedback, RateController};
use riv_hybrid::{Budget, Mode, Session, Size, Video};

#[test]
#[ignore = "requires D3D11 and dynamic NVENC AV1, HEVC and H.264"]
fn live_reconfiguration_no_idr_no_session_restart() -> Result<()> {
    let size = Size::new(640, 360)?;
    for codec in [Video::Av1, Video::Hevc, Video::H264] {
        let session = Session::new(5, size, 60, Some(codec))?;
        let mut stream = Stream::new(Device::nvidia(size)?, session, 4000, Path::Incremental)?;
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
    let session = Session::new(33, size, 60, Some(Video::Av1))?;
    let mut tx = Stream::new(Device::nvidia(size)?, session, 8000, Path::Incremental)?;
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
