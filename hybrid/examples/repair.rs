//! Replay a local Hybrid recording through datagram fragmentation and recovery.
//! Emit counts and bytes, not an estimate of end-to-end delay.
use riv_hybrid::{
    datagram::{Assembly, Fragment, Layout, Protection},
    recording,
};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Result, Write},
    time::Instant,
};

fn draw(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

fn main() -> Result<()> {
    let usage = || io::Error::other("repair input.hybrid.riv loss_ppm seed_count [burst_length]");
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(3..=4).contains(&args.len()) {
        return Err(usage());
    }
    let loss = args[1].parse::<u64>().map_err(|_| usage())?;
    let seeds = args[2].parse::<u64>().map_err(|_| usage())?;
    let burst = args
        .get(3)
        .map_or(Ok(1), |v| v.parse::<usize>())
        .map_err(|_| usage())?;
    if loss > 1_000_000 || !(1..=100).contains(&seeds) || !(1..=8).contains(&burst) {
        return Err(usage());
    }
    let mut input = recording::Reader::new(BufReader::new(File::open(&args[0])?))?;
    let session = input.session();
    if input.frames() > 20_000 {
        return Err(usage());
    }
    let mut out = BufWriter::new(io::stdout().lock());
    writeln!(out, "tick,seed,width,media,wire,packets,needed,prefix,lost,repaired,missing,retry,split_ns,join_ns")?;
    let mut record = Vec::new();
    while let Some(tick) = input.read_frame(&mut record)? {
        let n = record.len();
        if n == 0 {
            continue;
        }
        for width in [0, 16, 8] {
            let mode = if width == 0 {
                Protection::None
            } else {
                Protection::Xor(width)
            };
            let layout = Layout::new(session, n, mode)?;
            let start = Instant::now();
            let mut packets = Vec::with_capacity(layout.data_count() + layout.parity_count());
            layout.send(&record, |p| {
                packets.push(p.to_vec());
                Ok(())
            })?;
            let split = start.elapsed().as_nanos();
            assert_eq!(
                layout.wire_bytes(),
                packets.iter().map(Vec::len).sum::<usize>()
            );
            for seed in 1..=seeds {
                // Use the same data-packet draws for all codes. Extra parity
                // draws have their own indices. Bursts do not cross records.
                let mut loss_until = 0;
                let mut lost = 0;
                let mut needed = 0;
                let mut join = None;
                let mut output = None;
                let start = Instant::now();
                for (i, p) in packets.iter().enumerate() {
                    if draw((seed << 48) | (tick as u64) << 16 | i as u64) % 1_000_000 < loss {
                        loss_until = i + burst;
                    }
                    if i < loss_until {
                        lost += usize::from(i < layout.data_count());
                        continue;
                    }
                    if output.is_some() {
                        continue;
                    }
                    let piece = Fragment::parse(session, p)?;
                    if join.is_none() {
                        join = Some(Assembly::new(piece, session.max_record())?);
                    }
                    output = join.as_mut().unwrap().push(piece)?;
                    if output.is_some() {
                        needed = i + 1;
                    }
                }
                // Selective repeat of the remaining data holes, once. If
                // nothing arrived, retransmit all data. No repair losses.
                let missing: Vec<_> = match &join {
                    Some(j) => j.missing().collect(),
                    None => (0..layout.data_count()).collect(),
                };
                let repaired = join.as_ref().map_or(0, Assembly::repaired);
                let mut retry = 0;
                for &i in &missing {
                    retry += packets[i].len();
                    let piece = Fragment::parse(session, &packets[i])?;
                    if join.is_none() {
                        join = Some(Assembly::new(piece, session.max_record())?);
                    }
                    if output.is_none() {
                        output = join.as_mut().unwrap().push(piece)?;
                    }
                }
                let elapsed = start.elapsed().as_nanos();
                if output.as_deref() != Some(record.as_slice()) || lost != repaired + missing.len()
                {
                    return Err(io::Error::other("incorrect recovery"));
                }
                let prefix: usize = packets[..needed].iter().map(Vec::len).sum();
                writeln!(out, "{tick},{seed},{width},{n},{},{},{needed},{prefix},{lost},{repaired},{},{retry},{split},{elapsed}",
                    layout.wire_bytes(), packets.len(), missing.len())?;
            }
        }
    }
    out.flush()
}
