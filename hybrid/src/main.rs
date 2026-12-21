//! Offline replay adapter. Applications can implement the two video traits
//! directly instead of using the Python reference worker and its RGB copies.
use riv_hybrid::{
    recording, AccessUnit, Budget, Mode, Partition, Receiver, Region, Sender, Session, Size, Video,
    VideoDecoder, VideoEncoder,
};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Result, Write};
use std::process::{Child, Command, Stdio};

const USAGE: &str = "RIV Hybrid: offline recording and replay

Usage:
  riv-hybrid encode W H FPS KBPS BURST_MS FORMAT input.rgb output.hybrid.riv [auto|whole|X,Y,W,H]
  riv-hybrid decode input.hybrid.riv output.rgb

FORMAT: none|av1|hevc|h264
  none       Lossless screen updates and HOLD only. No Python or GPU required.
  av1, hevc, h264
             Enable video using PyAV. Encoding requires NVENC and even dimensions.
             Set RIV_PYTHON to select the Python executable.

FPS: 1..240. KBPS: 64..500000. BURST_MS: 0 disables lossless trials with video.
Partition defaults to auto. Coordinates and dimensions must be even.
RGB files contain tightly packed RGB24 frames. Output files must not exist.";

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn number<T: std::str::FromStr>(s: &str) -> Result<T> {
    s.parse().map_err(|_| invalid(USAGE))
}

fn codec(v: Video) -> &'static str {
    match v {
        Video::Av1 => "av1",
        Video::Hevc => "hevc",
        Video::H264 => "h264",
    }
}

struct Worker {
    child: Option<Child>,
    session: Session,
    kbps: u32,
    crop: Vec<u8>,
}

impl Worker {
    fn start(session: Session, direction: &str, kbps: u32) -> Result<Self> {
        let mut worker = Self {
            child: None,
            session,
            kbps,
            crop: Vec::new(),
        };
        let Some(v) = session.video() else {
            return Ok(worker);
        };
        let size = session.size();
        let python = std::env::var_os("RIV_PYTHON").unwrap_or_else(|| "python".into());
        // Keep the worker with the binary, not at a path on the build machine.
        // -P keeps Python from prepending the current directory to sys.path.
        let child = Command::new(python)
            .args([
                "-B",
                "-P",
                "-c",
                include_str!("../video.py"),
                direction,
                codec(v),
            ])
            .args([
                size.width().to_string(),
                size.height().to_string(),
                session.fps().to_string(),
                kbps.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        worker.child = Some(child);
        let mut ready = [0; 2];
        worker
            .child
            .as_mut()
            .unwrap()
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)?;
        if &ready != b"OK" {
            return Err(invalid("video backend not ready"));
        }
        Ok(worker)
    }

    fn exchange(
        worker: &mut Option<Child>,
        data: &[u8],
        key: bool,
        size: Size,
        kbps: u32,
    ) -> Result<AccessUnit> {
        let child = worker.as_mut().ok_or_else(|| invalid("video disabled"))?;
        let input = child.stdin.as_mut().unwrap();
        let mut header = [0; 13];
        header[0] = u8::from(key);
        header[1..5].copy_from_slice(&(data.len() as u32).to_be_bytes());
        header[5..7].copy_from_slice(&(size.width() as u16).to_be_bytes());
        header[7..9].copy_from_slice(&(size.height() as u16).to_be_bytes());
        header[9..].copy_from_slice(&kbps.to_be_bytes());
        input.write_all(&header)?;
        input.write_all(data)?;
        input.flush()?;
        let output = child.stdout.as_mut().unwrap();
        let mut head = [0; 5];
        output.read_exact(&mut head)?;
        let n = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
        if head[0] > 1 || n == 0 || n > size.bytes() + 65536 {
            return Err(invalid("invalid worker output"));
        }
        let mut bytes = vec![0; n];
        output.read_exact(&mut bytes)?;
        Ok(AccessUnit {
            bytes,
            key: head[0] != 0,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            drop(child.stdin.take());
            let _ = child.wait();
        }
    }
}

impl VideoEncoder for Worker {
    fn encode(&mut self, rgb: &[u8], key: bool) -> Result<AccessUnit> {
        Self::exchange(&mut self.child, rgb, key, self.session.size(), self.kbps)
    }
    fn supports_regions(&self) -> bool {
        self.child.is_some()
    }
    fn encode_region(&mut self, rgb: &[u8], r: Region, key: bool) -> Result<AccessUnit> {
        let size = self.session.region_size(r)?;
        let w = self.session.size().width();
        self.crop.clear();
        self.crop.reserve(size.bytes());
        for y in r.top..r.bottom {
            self.crop
                .extend_from_slice(&rgb[3 * (y * w + r.left)..3 * (y * w + r.right)]);
        }
        let rate = if key {
            (self.kbps * self.session.region_percent(r, Some(rgb))? / 100).max(64)
        } else {
            // The worker retains the last independent picture's target.
            0
        };
        Self::exchange(&mut self.child, &self.crop, key, size, rate)
    }
}
impl VideoDecoder for Worker {
    fn decode(&mut self, bytes: &[u8], reset: bool) -> Result<Vec<u8>> {
        self.decode_sized(bytes, reset, self.session.size())
    }
    fn decode_sized(&mut self, bytes: &[u8], reset: bool, size: Size) -> Result<Vec<u8>> {
        let frame = Self::exchange(&mut self.child, bytes, reset, size, 0)?;
        if reset && !frame.key {
            return Err(invalid("video decoder did not return a key"));
        }
        Ok(frame.bytes)
    }
}

fn encode(args: &[String]) -> Result<()> {
    let size = Size::new(number(&args[1])?, number(&args[2])?)?;
    let fps = number(&args[3])?;
    let rate = number(&args[4])?;
    let burst = number(&args[5])?;
    if !(64..=500_000).contains(&rate) {
        return Err(invalid("bad kbps"));
    }
    let session = recording::session(size, fps, &args[6])?;
    let budget = Budget::from_link(rate, fps, burst, 0);
    let mut sender = Sender::new(session);
    let partition = match args.get(9).map(String::as_str).unwrap_or("auto") {
        "auto" => Partition::Auto,
        "whole" => Partition::Whole,
        spec => {
            let values = spec
                .split(',')
                .map(number::<u16>)
                .collect::<Result<Vec<_>>>()?;
            let &[x, y, w, h] = values.as_slice() else {
                return Err(invalid(USAGE));
            };
            Partition::Fixed(Region {
                left: x as usize,
                top: y as usize,
                right: x as usize + w as usize,
                bottom: y as usize + h as usize,
            })
        }
    };
    sender.set_partition(partition)?;
    let mut input = BufReader::new(File::open(&args[7])?);
    let len = input.get_ref().metadata()?.len();
    let n = len / size.bytes() as u64;
    if n == 0 || n > u32::MAX as u64 || len % size.bytes() as u64 != 0 {
        return Err(invalid("expected complete RGB24 frames"));
    }
    let mut worker = Worker::start(session, "encode", rate)?;
    let mut out = BufWriter::new(File::create_new(&args[8])?);
    recording::write_header(&mut out, session, n as u32)?;
    let mut rgb = vec![0; size.bytes()];
    let mut trace = BufWriter::new(io::stdout().lock());
    writeln!(
        trace,
        "tick,mode,reason,base,bytes,flat,changed,novel,frozen_match,x,y,w,h"
    )?;
    for _ in 0..n {
        input.read_exact(&mut rgb)?;
        let d = sender.submit(&rgb, budget, &mut worker)?;
        let packet = d.packet.as_deref().unwrap_or_default();
        let name = if packet.is_empty() {
            "hold"
        } else {
            match d.mode {
                Mode::Screen => "screen",
                Mode::Video(v) => codec(v),
                Mode::Spatial(_) => "spatial",
            }
        };
        recording::write_frame(&mut out, packet)?;
        let f = d.features;
        let (x, y, w, h) = match d.mode {
            Mode::Spatial(r) => (r.left, r.top, r.right - r.left, r.bottom - r.top),
            _ => (0, 0, 0, 0),
        };
        writeln!(
            trace,
            "{},{},{:?},{},{},{},{},{},{},{x},{y},{w},{h}",
            d.tick,
            name,
            d.reason,
            d.base,
            packet.len(),
            f.flat,
            f.changed,
            f.novel,
            f.frozen_match
        )?;
    }
    out.flush()?;
    trace.flush()
}

fn decode(src: &str, dst: &str) -> Result<()> {
    let mut input = recording::Reader::new(BufReader::new(File::open(src)?))?;
    let session = input.session();
    let mut worker = Worker::start(session, "decode", 0)?;
    let mut receiver = Receiver::new(session);
    let mut out = BufWriter::new(File::create_new(dst)?);
    let mut packet = Vec::new();
    while input.read_frame(&mut packet)?.is_some() {
        if !packet.is_empty() {
            receiver.apply(&packet, &mut worker)?;
        }
        out.write_all(
            receiver
                .display()
                .ok_or_else(|| invalid("hold without image"))?,
        )?;
    }
    out.flush()
}

fn main() -> Result<()> {
    let a = std::env::args().skip(1).collect::<Vec<_>>();
    match a.first().map(String::as_str) {
        Some("-h" | "--help") if a.len() == 1 => {
            println!("{USAGE}");
            Ok(())
        }
        Some("encode") if (9..=10).contains(&a.len()) => encode(&a),
        Some("decode") if a.len() == 3 => decode(&a[1], &a[2]),
        _ => Err(invalid(USAGE)),
    }
}
