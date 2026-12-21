# RIV — Real-time Interactive Video

[Quick start](#quick-start) · [Performance](#performance) · [Rust integration](hybrid/README.md#rust-integration) · [Wire format](docs/README.md) · [简体中文](README.zh-CN.md)

RIV is an experimental video protocol for remote desktops and other interactive applications, implemented in Rust. It favors lossless updates for text and scrolling, can switch to AV1, HEVC or H.264 for sustained motion, and usually sends nothing when the picture is unchanged.

**A video window need not turn the whole desktop into video.** [Spatial mode](hybrid/README.md#spatial-encoding) encodes the video rectangle separately, keeping text outside it pixel-exact. Even during full-screen playback, both endpoints keep the last lossless desktop so they can resume with a small update.

## Performance

**1080p60 desktop: 0.73 ms median encode time on the CPU, with every pixel preserved.** Across 480 synthetic frames of typing, scrolling, window dragging and chart updates, RIV Core used **33.5–51.5% fewer bytes** than the three NVENC encoders targeting 8 Mbps.

| Encoder | Hardware | Median / frame | P95 / frame | Total payload |
| --- | --- | ---: | ---: | ---: |
| **RIV Core** | **CPU** | **0.73 ms** | **1.43 ms** | **3.23 MB** |
| H.264 | NVENC | 3.03 ms | 3.93 ms | 6.35 MB |
| HEVC | NVENC | 3.45 ms | 5.14 ms | 4.85 MB |
| AV1 | NVENC | 2.87 ms | 4.24 ms | 6.66 MB |

RIV Core encoded lossless RGB24 on an Intel Core i9-13980HX (four workers). An RTX 4080 Laptop GPU encoded lossy 4:2:0 video with NVENC P4. Inputs were preloaded in RAM or GPU memory. This measures encoding, not capture-to-display latency or equal-quality compression.

**When does NVENC win?** At a 4 Mbps target, HEVC used slightly less data on the same desktop (3.10 MB). On a separate 120-frame full-screen animation, NVENC AV1 at 8 Mbps was both faster and smaller: 2.80 ms and 2.01 MB versus 5.70 ms and 203.55 MB for lossless Core. This is why [RIV Hybrid](hybrid/README.md) switches to video for sustained motion.

[Results by scene and bitrate](docs/performance.md#riv-core-versus-nvenc) · [Reproduce the test](docs/performance.md#replay-the-cpu-and-nvenc-tests) · [More benchmarks](#more-benchmarks)

## Quick start

Install [stable Rust](https://www.rust-lang.org/tools/install) and run from the repository root. The example creates its own frames. No GPU, Python or network service is required.

```sh
cargo run --locked -p riv-hybrid --example roundtrip
```

```text
tick=1 base=0 bytes=32
tick=2 HOLD
tick=3 base=1 bytes=50
```

The [example](hybrid/examples/roundtrip.rs) sends a black frame, repeats it, then changes one pixel. It checks each decoded image against the source. Tick 2 sends no record, so tick 3 still refers to tick 1.

## Use RIV in a project

RIV provides codecs, session logic and offline replay tools. It does not capture the desktop, forward keyboard or mouse input, or run a network service.

Add the session library to `Cargo.toml`. It includes Core. The GPU backend is optional:

```toml
[dependencies]
riv-hybrid = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.1" }

[target.'cfg(all(windows, target_arch = "x86_64"))'.dependencies]
riv-gpu = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.1" }
```

Use the same tag on both ends. See [ordered messages and canvas output](hybrid/README.md#ordered-messages-and-native-canvas-output) for integration with an existing transport. [Releases](https://github.com/sqlpxc/riv/releases) include Windows and Linux x64 replay tools, the browser decoder and SHA-256 checksums.

## Choose a component

| If you need to… | Start with | Requirements |
| --- | --- | --- |
| Encode and decode pixel-exact RGB24 screen updates | [RIV Core](core/README.md) · `riv-core` | CPU only |
| Combine lossless updates with cropped video, switch whole frames or HOLD, repair fragments and process rate feedback | [RIV Hybrid](hybrid/README.md) · `riv-hybrid` | CPU only for lossless sessions; a backend for video |
| Decode in a browser worker and pass video to WebCodecs | [RIV Web](web/README.md) · `riv-web` | Optional WebAssembly build of Hybrid's native `CanvasDecoder` |
| Submit D3D11 textures, detect changes on the GPU and encode video with NVENC | [RIV GPU](gpu/README.md) · `riv-gpu` | Windows x64 and a compatible NVIDIA GPU |

The bundled video encoders use NVIDIA NVENC. Applications can implement [`VideoEncoder` and `VideoDecoder`](hybrid/src/lib.rs) for another backend. To try file replay without a GPU, [generate a synthetic clip](bench/README.md#cpu-smoke-test) and [replay it with Hybrid](hybrid/README.md#offline-replay).

## More benchmarks

### 1080p desktop with video — CPU + NVIDIA NVENC

In the [editor and full-screen video replay](docs/performance.md#hybrid-versus-video-only), both strategies used the same RTX 4080 Laptop GPU for video. RIV Hybrid encoded the editor losslessly on the CPU and used NVENC only for motion. All runs used software decoding for verification.

| Video codec | Video only (NVENC) | RIV Hybrid (CPU + NVENC) | Fewer record bytes |
| --- | ---: | ---: | ---: |
| AV1 | 1,540,970 B | **476,632 B** | **69.07%** |
| HEVC | 939,478 B | **446,405 B** | **52.48%** |
| H.264 | 1,200,942 B | **467,551 B** | **61.07%** |

The two updates that restored the editor pixel for pixel were just **274 and 358 bytes**. These totals compare strategies with different image quality, not CPU and GPU encoding speeds.

In a separate [video window replay](docs/performance.md#spatial-versus-whole-frame-hybrid), D3D11 detected changes, NVENC encoded the cropped AV1 video at a reduced bitrate target, and RIV Core encoded the surrounding desktop on the CPU. All **720 playback frames** were pixel-exact outside the window, with **34.83% fewer record bytes** than whole-frame switching.

### 720p lossless desktop — CPU only

**RIV Core used 79.16% fewer bytes than x264 RGB.** All four codecs reproduced every pixel across 144 synthetic desktop frames.

| CPU encoder (lossless RGB24) | CPU decoder | Total size | Encode / frame | Decode / frame |
| --- | --- | ---: | ---: | ---: |
| **RIV Core** | RIV Core | **0.89 MB** | **1.17 ms** | **1.20 ms** |
| H.264 (x264 RGB) | FFmpeg H.264 | 4.28 MB | 3.43 ms | 4.34 ms |
| HEVC (x265) | FFmpeg HEVC | 4.74 MB | 16.45 ms | 3.71 ms |
| AV1 (libaom) | dav1d | 5.85 MB | 33.76 ms | 5.05 ms |

Unlike the preloaded 1080p test, these times include CLI startup and file I/O. They are the median of four passes on an Intel Core i9-13980HX with four workers. See the [test method](docs/performance.md#desktop-cli-timings) and [all ten scenes](docs/performance.md#encoded-size-by-scene), including a fractal zoom where x265 produced fewer bytes.

## Tools and formats

```sh
cargo test --locked --workspace
cargo doc --locked --workspace --no-deps --open
cargo run --locked -p riv-core -- --help
cargo run --locked -p riv-hybrid -- --help
```

Use `riv-core` for [standalone lossless files](docs/core.md) (`*.core.riv`) and `riv-hybrid` for [session recordings](docs/README.md#offline-recordings) (`*.hybrid.riv`), even when video is disabled. The suffixes are conventions. Neither CLI overwrites existing output files.

During development both endpoints must use the current [wire format](docs/README.md). Only the video codec is negotiated.

## Security and license

CRC detects accidental corruption, not forgery. The host must provide authentication, encryption, replay protection and congestion control. Do not post real desktop recordings in public issues. See [Security](SECURITY.md) and [Contributing](CONTRIBUTING.md).

Code and documentation are [MIT licensed](LICENSE). Third-party dependencies and video codecs have their own terms.
