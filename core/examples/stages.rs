//! Preloaded, untimed I/O. Compare output against the exact source every tick.
use riv_core::{Decoder, Encoder, Options, Result, Size};
use std::{
    io::{self, BufWriter, Write},
    time::Instant,
};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let usage = || io::Error::other("stages W H workers cycles input.rgb");
    if args.len() != 5 {
        return Err(usage());
    }
    let value = |i: usize| args[i].parse::<usize>().map_err(|_| usage());
    let size = Size::new(value(0)?, value(1)?)?;
    let workers = value(2)?;
    let cycles = value(3)?;
    let len = std::fs::metadata(&args[4])?.len();
    if !(1..=8).contains(&workers)
        || !(1..=64).contains(&cycles)
        || len == 0
        || len > 1_500_000_000
        || len % size.bytes() as u64 != 0
    {
        return Err(usage());
    }
    let raw = std::fs::read(&args[4])?;
    if raw.len() as u64 != len {
        return Err(usage());
    }
    let mut encoder = Encoder::new(
        size,
        Options {
            workers,
            ..Options::default()
        },
    );
    let mut decoder = Decoder::new(size);
    decoder.set_workers(workers)?;
    let mut csv = BufWriter::new(io::stdout().lock());
    writeln!(csv,"cycle,frame,active,bytes,crc,encode_ns,detect_ns,motion_ns,warp_ns,strips_ns,body_sum_ns,crc_sum_ns,commit_ns,decode_ns,scroll")?;
    for cycle in 0..cycles {
        for (i, rgb) in raw.chunks_exact(size.bytes()).enumerate() {
            let start = Instant::now();
            let (p, t) = encoder.encode_profiled(rgb, 0)?;
            let encoded = start.elapsed();
            let start = Instant::now();
            decoder.decode(&p, 0)?;
            let decoded = start.elapsed();
            if decoder.missing() != 0 || decoder.display() != rgb {
                return Err(io::Error::other("inexact reconstruction"));
            }
            writeln!(
                csv,
                "{cycle},{i},{},{},{:08x},{},{},{},{},{},{},{},{},{},{}",
                t.active,
                p.len(),
                crc32fast::hash(&p),
                encoded.as_nanos(),
                t.detect.as_nanos(),
                t.motion.as_nanos(),
                t.warp.as_nanos(),
                t.strips.as_nanos(),
                t.body_sum.as_nanos(),
                t.crc_sum.as_nanos(),
                t.commit.as_nanos(),
                decoded.as_nanos(),
                u8::from(t.dominant_scroll)
            )?;
        }
    }
    csv.flush()
}
