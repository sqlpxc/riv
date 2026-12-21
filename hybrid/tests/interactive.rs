//! From untrusted delivery order back to an exact, intermittently updated
//! client cache. Exercise the built-in screen modes together, without a GPU.
use riv_hybrid::{
    datagram::{Assembly, Fragment, Layout, Protection},
    AccessUnit, Budget, Mode, Sender, Session, Size, SurfaceReceiver, Video, VideoEncoder,
};
use std::io;

struct Backend;
impl VideoEncoder for Backend {
    fn encode(&mut self, rgb: &[u8], key: bool) -> io::Result<AccessUnit> {
        Ok(AccessUnit {
            key,
            bytes: rgb[..4096].to_vec(),
        })
    }
}

fn recover(session: Session, packet: &[u8]) -> io::Result<Vec<u8>> {
    let plan = Layout::new(session, packet.len(), Protection::Xor(4))?;
    let mut fragments = vec![];
    plan.send(packet, |d| {
        fragments.push(d.to_vec());
        Ok(())
    })?;
    // Drop the first member of every group. Deliver parity first, then
    // everything else backwards, repeating each arrival once.
    let mut slot = Assembly::new(
        Fragment::parse(session, fragments.last().unwrap())?,
        packet.len(),
    )?;
    let mut recovered = None;
    for data in fragments[plan.parity_count()..].iter().rev() {
        let part = Fragment::parse(session, data)?;
        if let Some(record) = slot.push(part)? {
            assert!(recovered.replace(record).is_none());
        }
        assert!(slot.push(part)?.is_none());
    }
    assert_eq!(slot.repaired(), plan.parity_count());
    Ok(recovered.unwrap())
}

#[test]
fn scrolling_video_excursions_and_skipped_presentations_survive_reordering() -> io::Result<()> {
    let size = Size::new(642, 514)?;
    let s = Session::new(817, size, 120, Some(Video::Av1))?;
    let mut tx = Sender::new(s);
    let mut rx = SurfaceReceiver::<u8>::new(Session::parse(&s.header())?);
    let budget = Budget {
        refresh: 25_000,
        delta: 8_000,
    };
    let mut screen = vec![12; size.bytes()];
    for y in 0..size.height() {
        for x in 0..size.width() {
            if y % 21 > 5 && x % 31 < 7 {
                let p = 3 * (y * size.width() + x);
                screen[p..p + 3].copy_from_slice(&[(x % 17) as u8, (y % 21) as u8, 233]);
            }
        }
    }
    let mut cache = vec![0; size.bytes()];
    let mut cached = None;
    let mut video = vec![0; size.bytes()];
    let mut counts = [0; 3];
    for i in 0..48 {
        let src = if (12..20).contains(&i) {
            for (j, v) in video.iter_mut().enumerate() {
                *v = (j * 19 + i) as u8;
            }
            &video
        } else {
            if i != 20 && i % 9 != 0 {
                screen.rotate_left(3 * size.width() * (i % 13 + 1));
                screen[3 * (i * 14 + 1)] ^= 17;
            }
            &screen
        };
        let d = tx.submit(src, budget, &mut Backend)?;
        if let Some(packet) = d.packet {
            let restored = recover(s, &packet)?;
            assert_eq!(restored, packet);
            rx.apply_with(&restored, |payload, _| Ok((size, payload[0])))?;
            if i == 0 {
                assert!(s.inspect(&restored)?.column_seed);
            }
        } else {
            counts[2] += 1;
        }
        if (12..20).contains(&i) {
            assert_eq!(rx.video(), Some(&video[0]));
            assert!(rx.screen_update(cached).is_none());
            counts[1] += 1;
            continue;
        }
        assert_eq!(d.mode, Mode::Screen);
        if i % 7 == 3 {
            continue;
        }
        let image = rx.screen_update(cached).unwrap();
        for r in image.regions {
            for y in r.top..r.bottom {
                let run = 3 * (y * size.width() + r.left)..3 * (y * size.width() + r.right);
                cache[run.clone()].copy_from_slice(&image.rgb[run]);
            }
        }
        cached = Some(image.id);
        assert!(cache == screen, "incorrect presentation at {i}");
        counts[0] += 1;
    }
    assert!(counts[0] > 30 && counts[1] == 8 && counts[2] >= 3);
    Ok(())
}
