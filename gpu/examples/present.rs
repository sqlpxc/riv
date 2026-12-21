//! Decode a screen-only recording, update a persistent D3D11 texture, then
//! wait for an event query. No swap chain: this measures upload, not display.
#[cfg(not(all(windows, target_arch = "x86_64")))]
fn main() {
    eprintln!("D3D11 replay requires Windows x64");
    std::process::exit(2);
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn main() -> anyhow::Result<()> {
    use anyhow::{ensure, Context};
    use riv_gpu::d3d11::{Device, ScreenTexture};
    use riv_hybrid::{recording, Receiver, VideoDecoder};
    use std::{
        fs::File,
        io::{self, BufReader, BufWriter, Write},
        time::{Duration, Instant},
    };
    use windows::Win32::Graphics::Direct3D11::*;

    struct Screen;
    impl VideoDecoder for Screen {
        fn decode(&mut self, _: &[u8], _: bool) -> io::Result<Vec<u8>> {
            Err(io::Error::other("screen-only replay required"))
        }
    }

    let args: Vec<_> = std::env::args().skip(1).collect();
    ensure!(
        args.len() == 3 && matches!(args[0].as_str(), "full" | "dirty"),
        "present full|dirty cycles screen.hybrid.riv"
    );
    let cycles: usize = args[1].parse()?;
    let file = File::open(&args[2])?;
    ensure!(file.metadata()?.len() <= 1_500_000_000);
    let mut input = recording::Reader::new(BufReader::new(file))?;
    let session = input.session();
    ensure!(session.video().is_none() && (1..=64).contains(&cycles));
    ensure!(input.frames() as usize <= 20000 / cycles);
    let mut records = Vec::with_capacity(input.frames() as usize);
    let mut bytes = Vec::new();
    while input.read_frame(&mut bytes)?.is_some() {
        ensure!(!bytes.is_empty(), "expected an update every tick");
        session.inspect(&bytes)?;
        records.push(std::mem::take(&mut bytes));
    }
    let d = Device::nvidia(session.size())?;
    let mut texture = ScreenTexture::new(&d)?;
    let mut sync: Option<(ID3D11DeviceContext, ID3D11Query)> = None;
    let mut out = BufWriter::new(io::stdout().lock());
    writeln!(out, "cycle,tick,bytes,decode_ns,submit_ns,complete_ns")?;
    for cycle in 0..cycles {
        let mut rx = Receiver::new(session);
        texture.invalidate();
        for data in &records {
            let start = Instant::now();
            rx.apply(data, &mut Screen)?;
            let decoded = start.elapsed();
            if args[0] == "full" {
                texture.invalidate();
            }
            let begin = Instant::now();
            let bytes = texture.update(&rx)?.context("no screen")?;
            let submitted = begin.elapsed();
            // SAFETY: one owner of the same immediate context, one event
            // query outstanding. A four-byte BOOL is checked even on S_FALSE.
            unsafe {
                if sync.is_none() {
                    let owner = texture.view().context("no view")?.GetDevice()?;
                    let mut query = None;
                    owner.CreateQuery(
                        &D3D11_QUERY_DESC {
                            Query: D3D11_QUERY_EVENT,
                            MiscFlags: 0,
                        },
                        Some(&mut query),
                    )?;
                    sync = Some((
                        owner.GetImmediateContext()?,
                        query.context("no event query")?,
                    ));
                }
                let (ctx, query) = sync.as_ref().unwrap();
                ctx.End(query);
                ctx.Flush();
                let mut done = 0u32;
                while done == 0 {
                    ctx.GetData(
                        query,
                        Some(std::ptr::addr_of_mut!(done).cast()),
                        4,
                        D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                    )?;
                    ensure!(begin.elapsed() < Duration::from_secs(5), "GPU timeout");
                    std::hint::spin_loop();
                }
            }
            let elapsed = begin.elapsed();
            writeln!(
                out,
                "{cycle},{},{bytes},{},{},{}",
                rx.tick(),
                decoded.as_nanos(),
                submitted.as_nanos(),
                elapsed.as_nanos()
            )?;
        }
    }
    out.flush()?;
    Ok(())
}
