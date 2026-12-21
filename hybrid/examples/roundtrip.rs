//! Send a black frame, hold it, then change one pixel. No video backend needed.
use riv_hybrid::{AccessUnit, Budget, Receiver, Sender, Session, Size, VideoDecoder, VideoEncoder};
use std::io;

struct NoVideo;

impl VideoEncoder for NoVideo {
    fn encode(&mut self, _: &[u8], _: bool) -> io::Result<AccessUnit> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl VideoDecoder for NoVideo {
    fn decode(&mut self, _: &[u8], _: bool) -> io::Result<Vec<u8>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn main() -> io::Result<()> {
    let session = Session::new(1, Size::new(64, 64)?, 60, None)?;
    let mut tx = Sender::new(session);
    let mut rx = Receiver::new(Session::parse(&session.header())?);
    let budget = Budget::from_link(8000, session.fps(), 200, 0);
    let mut rgb = vec![0; session.size().bytes()];

    for red in [0, 0, 255] {
        rgb[0] = red;
        let decision = tx.submit(&rgb, budget, &mut NoVideo)?;
        if let Some(packet) = decision.packet {
            let record = session.inspect(&packet)?;
            rx.apply(&packet, &mut NoVideo)?;
            println!(
                "tick={} base={} bytes={}",
                record.tick,
                record.base,
                packet.len()
            );
        } else {
            println!("tick={} HOLD", decision.tick);
        }
        assert_eq!(rx.display(), Some(rgb.as_slice()));
    }
    Ok(())
}
