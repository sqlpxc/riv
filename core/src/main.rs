use riv_core::{write_packet, Decoder, Encoder, Options, Result, Size};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::time::Instant;

const HELP: &str = "RIV Core: lossless RGB24 screen codec

Usage:
  riv-core encode W H input.rgb output.core.riv [options]
  riv-core decode input.core.riv output.rgb [--workers 1..8]

Encode options:
  --workers 1..8   Number of workers (default: 1)
  --level 0..9     DEFLATE compression level (default: 1)
  --refresh N      Periodic strip refresh interval in ticks (default: 0, off)
  --no-motion  --no-warp  --no-anchor  --no-gradient  --no-palette  --no-columns

RGB files contain tightly packed RGB24 frames. Output files must not exist.
CSV timings on stdout exclude file I/O.";

fn usage() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, HELP)
}
fn number<T: std::str::FromStr>(s: &str) -> Result<T> {
    s.parse().map_err(|_| usage())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let (source, output, encode) = match args.first().map(String::as_str) {
        Some("-h" | "--help") if args.len() == 1 => {
            println!("{HELP}");
            return Ok(());
        }
        Some("encode") if args.len() >= 5 => (&args[3], &args[4], true),
        Some("decode") if args.len() == 3 || (args.len() == 5 && args[3] == "--workers") => {
            (&args[1], &args[2], false)
        }
        _ => return Err(usage()),
    };
    let mut input = BufReader::new(File::open(source)?);
    // Never clobber the source or a previous experiment.
    let create = || File::create_new(output).map(BufWriter::new);
    let mut times = BufWriter::new(io::stdout().lock());
    let mut packet = Vec::new();
    writeln!(times, "tick,packet_bytes,compute_ns")?;
    if encode {
        let size = Size::new(number(&args[1])?, number(&args[2])?)?;
        let mut opts = Options::default();
        let mut flags = args[5..].iter();
        while let Some(flag) = flags.next() {
            match flag.as_str() {
                "--no-motion" => opts.motion = false,
                "--no-anchor" => opts.anchor = false,
                "--no-gradient" => opts.gradient = false,
                "--no-palette" => opts.palette = false,
                "--no-columns" => opts.columns = false,
                "--no-warp" => opts.warp = false,
                "--level" => opts.level = number(flags.next().ok_or_else(usage)?)?,
                "--workers" => opts.workers = number(flags.next().ok_or_else(usage)?)?,
                "--refresh" => opts.refresh = number(flags.next().ok_or_else(usage)?)?,
                _ => return Err(usage()),
            }
        }
        if opts.level > 9
            || !(1..=8).contains(&opts.workers)
            || input.get_ref().metadata()?.len() % size.bytes() as u64 != 0
        {
            return Err(usage());
        }
        let mut encoder = Encoder::new(size, opts);
        let mut frame = vec![0; size.bytes()];
        let mut out = create()?;
        size.write(&mut out)?;
        let mut t = 0u32;
        while input.read(&mut frame[..1])? != 0 {
            input.read_exact(&mut frame[1..])?;
            let start = Instant::now();
            encoder.encode_into(&frame, 0, &mut packet)?;
            let elapsed = start.elapsed();
            t += 1;
            write_packet(&mut out, &packet)?;
            writeln!(times, "{},{},{}", t, packet.len() + 4, elapsed.as_nanos())?;
        }
        out.flush()?;
    } else {
        let size = Size::read(&mut input)?;
        let mut decoder = Decoder::new(size);
        if args.len() == 5 {
            decoder.set_workers(number(&args[4])?)?;
        }
        let mut out = create()?;
        while size.read_packet_into(&mut input, &mut packet)? {
            let tick = decoder.tick();
            let start = Instant::now();
            decoder.decode(&packet, 0)?;
            let elapsed = start.elapsed();
            if decoder.missing() != 0 || decoder.tick() != tick + 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing tick or dependency",
                ));
            }
            out.write_all(decoder.display())?;
            writeln!(
                times,
                "{},{},{}",
                decoder.tick(),
                packet.len() + 4,
                elapsed.as_nanos()
            )?;
        }
        out.flush()?;
    }
    times.flush()
}
