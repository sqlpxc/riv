# RIV — Real-time Interactive Video

[Quick start](#quick-start) · [Performance](docs/performance.md) · [Rust integration](hybrid/README.md#rust-integration) · [Wire format](docs/README.md) · [简体中文](README.zh-CN.md)

RIV is an experimental video transport protocol for remote desktops and other interactive applications, with a reference implementation in Rust. It favors lossless updates for text and scrolling, can switch to AV1, HEVC or H.264 for sustained motion, and usually sends nothing when the picture is unchanged.

**A video window need not turn the whole desktop into video.** [Spatial mode](hybrid/README.md#spatial-encoding) sends a lossless desktop and one cropped video picture in the same record. Text outside the rectangle stays pixel-exact. During full-screen playback both endpoints keep the last lossless desktop for later updates. Decoded video pixels never become a lossless reference.

RIV provides codecs, session logic and offline replay tools. It does not capture the desktop, forward keyboard or mouse input, or run a network service.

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

Add the session library to `Cargo.toml`. It includes Core. The GPU backend is optional:

```toml
[dependencies]
riv-hybrid = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.0" }

[target.'cfg(all(windows, target_arch = "x86_64"))'.dependencies]
riv-gpu = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.0" }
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

## Performance

In [six synthetic 1080p window replays](docs/performance.md#spatial-versus-whole-frame-hybrid), spatial coding used 34.83% fewer media record bytes than whole-frame switching with D3D11/NVENC AV1. The area outside the window was pixel-exact in all 720 active frames. The crop used a reduced video target; this is not an equal-rate comparison.

On four synthetic 720p desktop clips, RIV Core used **892,229 bytes**, 79.16% fewer than x264 RGB. On the `mandelbrot` fractal zoom, Core used 76.86% more bytes than x265. See the [lossless comparison](docs/performance.md#encoded-size-by-scene) and [reproduction commands](docs/performance.md#reproduce-the-comparison).

In a separate [1080p Hybrid replay](docs/performance.md#hybrid-versus-video-only), switching between an editor and video used 52.48–69.07% fewer record bytes than video-only NVENC. Hybrid preserved the editor pixels exactly; the video-only control did not. This was not an equal-quality comparison or a measurement of network latency.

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
