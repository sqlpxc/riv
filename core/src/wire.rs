use crate::{motion::Vector, Result, Size};

pub(crate) struct Manifest {
    pub tick: u32,
    pub mask: u32,
    pub vectors: Vec<Vector>,
}

impl Manifest {
    pub fn write(&self, size: Size, out: &mut Vec<u8>) -> u32 {
        let start = out.len();
        out.extend(self.tick.to_be_bytes());
        var(out, self.mask as usize);
        let mut desc = self.vectors.len() as u8;
        for (j, v) in self.vectors.iter().enumerate() {
            desc |= (v.anchor as u8) << (4 + j);
        }
        out.push(desc);
        for v in &self.vectors {
            out.extend(v.dx.to_be_bytes());
            out.extend(v.dy.to_be_bytes());
        }
        let crc = size.manifest_crc(&out[start..]);
        out.extend(crc.to_be_bytes());
        crc
    }

    pub fn read(size: Size, src: &mut Cursor<'_>) -> Result<(Self, u32)> {
        let start = src.0;
        let tick = src.u32()?;
        let mask = src.var()? as u32;
        if mask & !size.mask() != 0 || (tick == 1 && mask != size.mask()) {
            return Err(bad("invalid update mask"));
        }
        let desc = src.byte()?;
        let n = desc & 15;
        if n > 4 || (desc >> 4) >> n != 0 {
            return Err(bad("too many vectors"));
        }
        let mut vectors = Vec::with_capacity(n as usize);
        for j in 0..n {
            vectors.push(Vector {
                dx: src.i16()?,
                dy: src.i16()?,
                anchor: desc & (16 << j) != 0,
            });
        }
        let crc = size.manifest_crc(&start[..start.len() - src.0.len()]);
        if src.u32()? != crc {
            return Err(bad("manifest checksum mismatch"));
        }
        Ok((
            Self {
                tick,
                mask,
                vectors,
            },
            crc,
        ))
    }
}

pub fn bad(msg: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

pub fn var(out: &mut Vec<u8>, mut n: usize) {
    while n >= 128 {
        out.push((n as u8) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

pub struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self(b)
    }
    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub fn var(&mut self) -> Result<usize> {
        let mut value = 0;
        for shift in [0, 7, 14, 21] {
            let b = self.byte()?;
            value |= ((b & 127) as usize) << shift;
            if b < 128 {
                if shift != 0 && b == 0 {
                    return Err(bad("non-canonical integer"));
                }
                return Ok(value);
            }
        }
        Err(bad("oversized integer"))
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(bad("truncated payload"));
        }
        let (v, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(v)
    }
    pub fn finish(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(bad("trailing data"))
        }
    }
}
