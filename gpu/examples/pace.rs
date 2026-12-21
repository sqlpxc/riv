//! Capture clock -> single-owner GPU encoder -> ordered, bounded record sink.
//! Synthetic preloaded frames only. The receiver is validated offline.
#[cfg(not(all(windows, target_arch = "x86_64")))]
fn main() {
    eprintln!("D3D11 replay requires Windows x64");
    std::process::exit(2);
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn main() -> anyhow::Result<()> {
    use anyhow::{bail, ensure, Context};
    use riv_gpu::d3d11::{Device, Path, Preset, Stream, StreamConfig, Timing};
    use riv_hybrid::{recording, Budget, Decision, Mode, Size, VideoSet};
    use std::{
        fs::File,
        io::{self, BufReader, BufWriter, Read, Write},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    struct Sample {
        capture: usize,
        begin: u128,
        ready: u128,
        decision: Decision,
        time: Timing,
    }

    let args: Vec<_> = std::env::args().skip(1).collect();
    ensure!(
        (11..=12).contains(&args.len()),
        "pace W H FPS KBPS none|av1|hevc|h264 full|tiles|gpu|packed|interactive|whole|video fifo|latest CYCLES STALL_MS input.rgb out.hybrid.riv [p1..p7]"
    );
    let preset = match args.get(11).map(String::as_str).unwrap_or("p4") {
        "p1" => Preset::P1,
        "p2" => Preset::P2,
        "p3" => Preset::P3,
        "p4" => Preset::P4,
        "p5" => Preset::P5,
        "p6" => Preset::P6,
        "p7" => Preset::P7,
        _ => bail!("preset"),
    };
    let size = Size::new(args[0].parse()?, args[1].parse()?)?;
    let fps = args[2].parse()?;
    let kbps = args[3].parse()?;
    let session = recording::session(size, fps, &args[4])?;
    let decoders = session.video().map_or(VideoSet::NONE, VideoSet::only);
    let path = match args[5].as_str() {
        "full" => Path::Full,
        "tiles" => Path::Tiles,
        "gpu" => Path::Incremental,
        "packed" => Path::PackedScroll,
        "interactive" | "whole" => Path::Interactive,
        "video" => Path::VideoOnly,
        _ => bail!("path"),
    };
    let latest = match args[6].as_str() {
        "latest" => true,
        "fifo" => false,
        _ => bail!("queue"),
    };
    let cycles = args[7].parse::<usize>()?;
    let stall = args[8].parse::<u64>()?;
    let mut input = BufReader::new(File::open(&args[9])?);
    let bytes = input.get_ref().metadata()?.len() as usize;
    let n = bytes / size.bytes();
    ensure!(
        n > 0
            && n * size.bytes() == bytes
            && bytes <= 1_500_000_000
            && (1..=64).contains(&cycles)
            && n * cycles <= 20000
            && stall <= 100,
        "invalid or excessive replay"
    );
    let mut output = BufWriter::new(File::create_new(&args[10])?);
    let d = Device::nvidia(size)?;
    let mut images = Vec::with_capacity(n);
    let mut buf = vec![0; size.bytes()];
    for _ in 0..n {
        input.read_exact(&mut buf)?;
        images.push(d.upload(&buf)?);
    }
    let config = StreamConfig {
        path,
        preset,
        require_video: session.video().is_some(),
        ..StreamConfig::new(session.id(), fps, kbps, decoders)
    };
    let mut stream = Stream::open_auto(d, config)?;
    ensure!(stream.session() == session, "replay format changed");
    if args[5] == "whole" {
        stream.set_partition(riv_hybrid::Partition::Whole)?;
    }
    let budget = Budget::from_link(kbps, fps, 200, 0);
    let total = n * cycles;
    let (mut producer, consumer) = riv_gpu::latest::<usize>();
    let (ordered, fifo) = mpsc::channel::<usize>(); // test control, not for live capture
    let (send, receive) = mpsc::sync_channel::<Sample>(1);
    let zero = Instant::now();
    let due = move |i: usize| 25_000_000 + i as u128 * 1_000_000_000 / u128::from(fps);
    let sink = thread::spawn(move || -> anyhow::Result<_> {
        let mut samples = Vec::with_capacity(total);
        for s in receive {
            if let Some(data) = &s.decision.packet {
                let r = session.inspect(data)?;
                ensure!(
                    r.tick == s.decision.tick
                        && r.mode == s.decision.mode
                        && r.base == s.decision.base,
                    "invalid published packet"
                );
            }
            samples.push((s, zero.elapsed().as_nanos()));
        }
        Ok(samples)
    });
    let capture = thread::spawn(move || {
        let mut published = Vec::with_capacity(total);
        for i in 0..total {
            let deadline = due(i);
            loop {
                let slack = deadline.saturating_sub(zero.elapsed().as_nanos());
                if slack == 0 {
                    break;
                }
                if slack > 300_000 {
                    thread::sleep(Duration::from_nanos((slack - 200_000) as u64));
                } else {
                    std::hint::spin_loop();
                }
            }
            // Publish an immutable lease (an index into the preloaded set).
            published.push(zero.elapsed().as_nanos());
            if latest {
                if producer.publish(i).is_err() {
                    break;
                }
            } else if ordered.send(i).is_err() {
                break;
            }
        }
        published
    });
    let work: Box<dyn Iterator<Item = usize>> = if latest {
        Box::new(consumer)
    } else {
        Box::new(fifo.into_iter())
    };
    let mut next_stall = 23;
    for i in work {
        let begin = zero.elapsed().as_nanos();
        // Controlled encoder blockage, charged to service and downstream backlog.
        if stall != 0 && i >= next_stall {
            thread::sleep(Duration::from_millis(stall));
            next_stall += 24;
        }
        let (decision, time) = stream.submit(&images[i % n], budget)?;
        let ready = zero.elapsed().as_nanos();
        send.send(Sample {
            capture: i,
            begin,
            ready,
            decision,
            time,
        })
        .map_err(|_| anyhow::anyhow!("record sink failed"))?;
    }
    drop(send);
    let published = capture
        .join()
        .map_err(|_| anyhow::anyhow!("capture failed"))?;
    let samples = sink.join().map_err(|_| anyhow::anyhow!("sink failed"))??;
    ensure!(
        published.len() == total && samples.last().map(|x| x.0.capture) == Some(total - 1),
        "missing last frame"
    );
    recording::write_header(&mut output, session, samples.len() as u32)?;
    let mut csv = BufWriter::new(io::stdout().lock());
    writeln!(csv,"capture,due_ns,published_ns,begin_ns,ready_ns,sink_ns,tick,mode,reason,base,bytes,analysis_ns,read_ns,video_ns,meta_bytes,bgra_bytes,regions,moved_pixels")?;
    let mut iter = samples.into_iter().peekable();
    for (i, pub_ns) in published.into_iter().enumerate() {
        write!(csv, "{i},{},{pub_ns},", due(i))?;
        if iter.peek().is_none_or(|(s, _)| s.capture != i) {
            writeln!(csv, ",,,,skipped,,,,,,,,,,")?;
            continue;
        }
        let (s, sink_ns) = iter.next().context("missing sample")?;
        let t = s.time;
        let d = s.decision;
        let data = d.packet.as_deref().unwrap_or_default();
        let base = d.base;
        let mode = if data.is_empty() {
            "hold"
        } else {
            match d.mode {
                Mode::Screen => "screen",
                Mode::Video(_) => "video",
                Mode::Spatial(_) => "spatial",
            }
        };
        recording::write_frame(&mut output, data)?;
        writeln!(
            csv,
            "{},{},{sink_ns},{},{mode},{:?},{base},{},{},{},{},{},{},{},{}",
            s.begin,
            s.ready,
            d.tick,
            d.reason,
            data.len(),
            t.analysis.as_nanos(),
            t.readback.as_nanos(),
            t.video.as_nanos(),
            t.metadata_bytes,
            t.bgra_bytes,
            t.regions,
            t.moved_pixels
        )?;
    }
    output.flush()?;
    csv.flush()?;
    Ok(())
}
