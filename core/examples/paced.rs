//! Preloaded RGB -> independent producer and consumer -> decoded reference.
//! No socket, screen capture, renderer or display. A late tick is never dropped.
use riv_core::{Decoder, Encoder, Options, Result, Size};
use std::io::{self, BufWriter, Write};
use std::sync::mpsc::sync_channel;
use std::time::{Duration, Instant};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let usage = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "paced W H source.rgb Hz workers-per-endpoint repetitions",
        )
    };
    if args.len() != 6 {
        return Err(usage());
    }
    let num = |i: usize| args[i].parse::<usize>().map_err(|_| usage());
    let size = Size::new(num(0)?, num(1)?)?;
    let (hz, workers, repetitions) = (num(3)?, num(4)?, num(5)?);
    let len = std::fs::metadata(&args[2])?.len();
    if !(1..=240).contains(&hz)
        || !(1..=8).contains(&workers)
        || !(1..=100).contains(&repetitions)
        || len == 0
        || len > 4_000_000_000
        || len % size.bytes() as u64 != 0
        || len / size.bytes() as u64 > 100_000
    {
        return Err(usage());
    }
    let source = std::fs::read(&args[2])?;
    if source.len() as u64 != len {
        return Err(usage());
    }
    let mut csv = BufWriter::new(io::stdout().lock());
    writeln!(
        csv,
        "run,tick,bytes,due_ns,start_ns,ready_ns,decode_ns,done_ns"
    )?;
    for run in 1..=repetitions {
        let mut enc = Encoder::new(
            size,
            Options {
                workers,
                ..Options::default()
            },
        );
        let mut dec = Decoder::new(size);
        dec.set_workers(workers)?;
        let frames = source.len() / size.bytes();
        let (send, recv) = sync_channel::<(Vec<u8>, u128, u128, u128)>(1);
        let zero = Instant::now();
        let reader = std::thread::spawn(move || -> Result<_> {
            let mut samples = Vec::with_capacity(frames);
            for (packet, due, start, ready) in recv {
                let decode = zero.elapsed().as_nanos();
                dec.decode(&packet, 0)?;
                let done = zero.elapsed().as_nanos();
                if dec.missing() != 0 {
                    return Err(io::Error::other("unexpected erasure"));
                }
                samples.push((
                    dec.tick(),
                    packet.len() + 4,
                    due,
                    start,
                    ready,
                    decode,
                    done,
                ));
            }
            Ok(samples)
        });
        // Start after thread creation. Accumulated scheduling error and a full
        // queue are charged to the following ticks instead of shifting the clock.
        let lead = 10_000_000u128;
        for (i, rgb) in source.chunks_exact(size.bytes()).enumerate() {
            let due = lead + i as u128 * 1_000_000_000 / hz as u128;
            loop {
                let now = zero.elapsed().as_nanos();
                if now >= due {
                    break;
                }
                if due - now > 300_000 {
                    std::thread::sleep(Duration::from_nanos((due - now - 200_000) as u64));
                } else {
                    std::hint::spin_loop();
                }
            }
            let start = zero.elapsed().as_nanos();
            let packet = enc.encode(rgb, 0)?;
            let ready = zero.elapsed().as_nanos();
            send.send((packet, due, start, ready))
                .map_err(|_| io::Error::other("decoder exited"))?;
        }
        drop(send);
        let samples = reader
            .join()
            .map_err(|_| io::Error::other("decoder failed"))??;
        if samples.len() != frames {
            return Err(io::Error::other("incomplete replay"));
        }
        for (tick, bytes, due, start, ready, decode, done) in samples {
            writeln!(
                csv,
                "{run},{tick},{bytes},{due},{start},{ready},{decode},{done}"
            )?;
        }
    }
    csv.flush()
}
