//! Offline framing shared by CLI replay, datagram experiments and GPU tools.
//! A zero-length frame is a HOLD, not an empty wire record.
use crate::{bad, Session, Size, Video, HEADER, OVERHEAD};
use std::io::{Read, Result, Write};

/// Single-session recording, never a live session ID allocator.
pub fn session(size: Size, fps: u16, format: &str) -> Result<Session> {
    let video = match format {
        "none" => None,
        "av1" => Some(Video::Av1),
        "hevc" => Some(Video::Hevc),
        "h264" => Some(Video::H264),
        _ => return Err(bad("unknown recording format")),
    };
    Session::new(1, size, fps, video)
}

pub fn write_header(mut out: impl Write, session: Session, frames: u32) -> Result<()> {
    if frames == 0 {
        return Err(bad("empty recording"));
    }
    out.write_all(&session.header())?;
    out.write_all(&frames.to_be_bytes())
}

pub fn write_frame(mut out: impl Write, packet: &[u8]) -> Result<()> {
    let n = u32::try_from(packet.len()).map_err(|_| bad("record too large"))?;
    out.write_all(&n.to_be_bytes())?;
    out.write_all(packet)
}

fn word(input: &mut impl Read) -> Result<u32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

pub struct Reader<R> {
    input: R,
    session: Session,
    frames: u32,
    tick: u32,
}

impl<R: Read> Reader<R> {
    pub fn new(mut input: R) -> Result<Self> {
        let mut header = [0; HEADER];
        input.read_exact(&mut header)?;
        let session = Session::parse(&header)?;
        let frames = word(&mut input)?;
        if frames == 0 {
            return Err(bad("empty recording"));
        }
        Ok(Self {
            input,
            session,
            frames,
            tick: 0,
        })
    }

    pub fn session(&self) -> Session {
        self.session
    }

    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// Checks framing and tick order. The consumer must still validate
    /// the record CRC and dependencies via `Session::inspect` or a receiver.
    pub fn read_frame(&mut self, packet: &mut Vec<u8>) -> Result<Option<u32>> {
        if self.tick == self.frames {
            if self.input.read(&mut [0])? != 0 {
                return Err(bad("trailing recording bytes"));
            }
            return Ok(None);
        }
        let n = word(&mut self.input)? as usize;
        if n == 0 {
            if self.tick == 0 {
                return Err(bad("initial HOLD"));
            }
        } else if !(OVERHEAD + 1..=self.session.max_record()).contains(&n) {
            return Err(bad("invalid recording length"));
        }
        packet.resize(n, 0);
        self.input.read_exact(packet)?;
        let tick = self.tick + 1;
        if n != 0 && packet[..4] != tick.to_be_bytes() {
            return Err(bad("wrong recording tick"));
        }
        self.tick = tick;
        Ok(Some(tick))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mode;

    #[test]
    fn recording_checks_holds_order_and_exact_end() {
        let size = Size::new(32, 32).unwrap();
        let s = session(size, 60, "av1").unwrap();
        assert_eq!(s.video(), Some(Video::Av1));
        assert!(session(size, 60, "av1+extra").is_err());
        let record = s.wrap(1, 0, Mode::Video(Video::Av1), &[2]).unwrap();
        let mut bytes = Vec::new();
        write_header(&mut bytes, s, 2).unwrap();
        write_frame(&mut bytes, &record).unwrap();
        write_frame(&mut bytes, &[]).unwrap();
        let read = |data: &[u8]| -> Result<()> {
            let mut r = Reader::new(data)?;
            let mut buf = Vec::new();
            assert_eq!(r.session(), s);
            assert_eq!(r.read_frame(&mut buf)?, Some(1));
            assert_eq!(buf, record);
            assert_eq!(r.read_frame(&mut buf)?, Some(2));
            assert!(buf.is_empty());
            assert_eq!(r.read_frame(&mut buf)?, None);
            Ok(())
        };
        read(&bytes).unwrap();
        for n in 0..bytes.len() {
            assert!(read(&bytes[..n]).is_err());
        }
        bytes.push(1);
        assert!(read(&bytes).is_err());
        bytes.pop();
        bytes[HEADER + 11] = 2;
        assert!(read(&bytes).is_err());
        bytes[HEADER + 4..HEADER + 8].fill(0);
        assert!(read(&bytes).is_err());
    }
}
