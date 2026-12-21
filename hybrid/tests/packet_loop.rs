use riv_hybrid::{
    datagram::{Assembly, Fragment, Layout, Protection, MAX_DATAGRAM},
    rate::{Feedback, RateController, FEEDBACK_SIZE},
    AccessUnit, Budget, Receiver, Sender, Session, Size, VideoDecoder, VideoEncoder,
};
use std::{io, net::UdpSocket, time::Duration};

struct ScreenOnly;
impl VideoEncoder for ScreenOnly {
    fn encode(&mut self, _: &[u8], _: bool) -> io::Result<AccessUnit> {
        panic!("unexpected video")
    }
}
impl VideoDecoder for ScreenOnly {
    fn decode(&mut self, _: &[u8], _: bool) -> io::Result<Vec<u8>> {
        panic!("unexpected video")
    }
}

#[test]
#[ignore = "uses two ephemeral localhost UDP sockets"]
fn localhost_interleaved_repair_and_cumulative_credit() -> io::Result<()> {
    let a = UdpSocket::bind("127.0.0.1:0")?;
    let b = UdpSocket::bind("127.0.0.1:0")?;
    a.connect(b.local_addr()?)?;
    b.connect(a.local_addr()?)?;
    for socket in [&a, &b] {
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    }
    let size = Size::new(257, 153)?;
    let session = Session::new(434, size, 60, None)?;
    let mut control = RateController::new(session, 1000, 8000)?;
    let mut tx = Sender::new(session);
    let mut rx = Receiver::new(session);
    let mut seed = 1963u32;
    let mut image: Vec<_> = (0..size.bytes())
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let mut buf = [0; MAX_DATAGRAM];
    for tick in 1..=5 {
        if tick != 2 {
            image[303] ^= tick;
        }
        let mut video = ScreenOnly;
        let d = tx.submit(&image, control.budget(200, 0), &mut video)?;
        assert_eq!(d.tick as u8, tick);
        if tick == 2 {
            assert!(d.packet.is_none());
            continue;
        }
        let data = d.packet.unwrap();
        let layout = Layout::new(session, data.len(), Protection::Xor(8))?;
        assert!(control.can_send(layout.wire_bytes()));
        let sent = u64::from(tick) * 100_000;
        control.on_sent(d.tick, layout.wire_bytes(), sent)?;
        let mut slot: Option<Assembly> = None;
        let mut updates = 0;
        let mut ordinal = 0;
        let lost = layout.parity_count().min(3);
        if tick == 1 {
            assert_eq!(lost, 3);
        }
        layout.send(&data, |packet| {
            ordinal += 1;
            if ordinal <= lost {
                return Ok(());
            }
            assert_eq!(a.send(packet)?, packet.len());
            let n = b.recv(&mut buf)?;
            let f = Fragment::parse(session, &buf[..n])?;
            if slot.is_none() {
                slot = Some(Assembly::new(f, session.max_record())?);
            }
            if let Some(full) = slot.as_mut().unwrap().push(f)? {
                assert_eq!(full, data);
                rx.apply(&full, &mut video)?;
                updates += 1;
            }
            Ok(())
        })?;
        assert_eq!(slot.unwrap().repaired(), lost);
        assert_eq!(updates, 1);
        assert_eq!(rx.tick(), d.tick);
        assert!(rx.display().unwrap() == image);
        if tick == 3 {
            continue; // a lost ACK; the next cumulative receipt covers it
        }
        let feedback = Feedback {
            tick: d.tick,
            arrival_us: Some(sent + 20_000),
            frames: 0,
            stalled: 0,
        };
        assert_eq!(b.send(&feedback.encode(session)?)?, FEEDBACK_SIZE);
        let n = a.recv(&mut buf)?;
        assert!(control.on_feedback(&buf[..n], sent + 50_000)?);
        assert_eq!(control.inflight_bytes(), 0);
    }
    Ok(())
}

#[test]
fn a_late_recovered_record_cannot_undo_a_newer_refresh() -> io::Result<()> {
    let size = Size::new(140, 150)?;
    let s = Session::new(50, size, 30, None)?;
    let mut tx = Sender::new(s);
    let mut rx = Receiver::new(s);
    let mut video = ScreenOnly;
    let mut image = vec![77; size.bytes()];
    let budget = Budget::from_link(2000, 30, 200, 0);
    let first = tx.submit(&image, budget, &mut video)?.packet.unwrap();
    let layout = Layout::new(s, first.len(), Protection::Xor(16))?;
    let mut parity = Vec::new();
    layout.send(&first, |piece| {
        parity = piece.to_vec();
        Ok(())
    })?;
    image[0] ^= 1;
    let delta = tx.submit(&image, budget, &mut video)?.packet.unwrap();
    assert!(rx.apply(&delta, &mut video).is_err());
    tx.request_refresh();
    let key = tx.submit(&image, budget, &mut video)?.packet.unwrap();
    rx.apply(&key, &mut video)?;
    let f = Fragment::parse(s, &parity)?;
    let late = Assembly::new(f, first.len())?.push(f)?.unwrap();
    assert!(rx.apply(&late, &mut video).is_err());
    assert!(rx.display().unwrap() == image);
    Ok(())
}
