//! Deterministic strip-erasure experiment. Reads the same RGB24 clip as the
//! CLI. The manifest and tick 1 are reliable; the feedback delay is in ticks.
use riv_core::{Decoder, Encoder, Options, Result, Size, STRIP};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let usage = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "erasure W H source.rgb feedback_delay_ticks(0=off) refresh_ticks(0=off) [dedup]",
        )
    };
    if args.len() != 5 && !(args.len() == 6 && args[5] == "dedup") {
        return Err(usage());
    }
    let num = |i: usize| args[i].parse::<usize>().map_err(|_| usage());
    let size = Size::new(num(0)?, num(1)?)?;
    let delay = num(3)?;
    let refresh = u32::try_from(num(4)?).map_err(|_| usage())?;
    if delay > 1000 {
        return Err(usage());
    }
    let mut pending = VecDeque::new();
    let mut sent = vec![0usize; size.strips()];
    let mut enc = Encoder::new(
        size,
        Options {
            refresh,
            ..Options::default()
        },
    );
    let mut dec = Decoder::new(size);
    let mut src = File::open(&args[2])?;
    let mut rgb = vec![0; size.bytes()];
    let mut t = 0;
    println!("tick,bytes,erased,repair,missing,stale_pixels");
    while src.read(&mut rgb[..1])? != 0 {
        src.read_exact(&mut rgb[1..])?;
        t += 1;
        let mut repair = if delay > 0 && pending.len() == delay {
            pending.pop_front().unwrap()
        } else {
            0
        };
        // Suppress stale negative reports that predate the last attempted
        // repair. The next loss report at or after its tick can still retry.
        if args.len() == 6 && t > delay {
            for (i, last) in sent.iter_mut().enumerate() {
                if *last > t - delay {
                    repair &= !(1 << i);
                }
                if repair & (1 << i) != 0 {
                    *last = t;
                }
            }
        }
        let packet = enc.encode(&rgb, repair)?;
        // One middle strip at tick 8, then a two-tick burst covering all
        // update records. Identical times across all policies and inputs.
        let erased = match t {
            8 => 1 << (size.strips() / 2),
            24 | 25 => size.mask(),
            _ => 0,
        };
        dec.decode(&packet, erased)?;
        let mut stale = 0;
        let len = STRIP * size.width() * 3;
        for (i, (source, view)) in rgb.chunks(len).zip(dec.display().chunks(len)).enumerate() {
            if dec.missing() & (1 << i) == 0 {
                assert!(source == view, "silent drift at tick {t} strip {i}");
            } else {
                stale += source
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(view.as_chunks::<3>().0)
                    .filter(|(a, b)| a != b)
                    .count();
            }
        }
        if delay > 0 {
            pending.push_back(dec.missing());
        }
        println!(
            "{t},{},{erased},{repair},{},{stale}",
            packet.len() + 4,
            dec.missing()
        );
    }
    Ok(())
}
