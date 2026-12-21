# RIV performance comparison

[Project overview](../README.md) · [CPU vs NVENC](#riv-core-versus-nvenc) · [Lossless CPU timings](#desktop-cli-timings) · [Benchmark guide](../bench/README.md) · [Hybrid measurements](../bench/results/hybrid.json)

These experiments use synthetic clips and count encoded bytes, not capture-to-display latency or network traffic.

| Test | Encoding | Decoding for verification |
| --- | --- | --- |
| [1080p desktop and animation](#riv-core-versus-nvenc) | Lossless RIV Core on CPU versus lossy H.264, HEVC and AV1 on NVENC | CPU: RIV Core, FFmpeg H.264/HEVC or dav1d |
| [720p lossless RGB24](#lossless-rgb24) | CPU only: RIV Core, x264 RGB, x265 or libaom | CPU: RIV Core, FFmpeg H.264/HEVC or dav1d |
| [1080p editor and full-screen video](#hybrid-versus-video-only) | NVENC for all video via PyAV; Hybrid uses RIV Core on the CPU for lossless desktop updates | CPU: RIV Core and PyAV software decoders |
| [1080p video windows](#spatial-versus-whole-frame-hybrid) | D3D11 change detection, NVENC for AV1 video, RIV Core on the CPU for lossless updates | CPU: RIV Core and dav1d via PyAV |

## RIV Core versus NVENC

The [README comparison](../README.md#performance) replays the same four synthetic 1920×1080 clips at 60 Hz: typing, scrolling a document, dragging a window and updating a chart. Each clip starts a new stream and contributes 120 frames, including its first frame. **RIV Core runs on the CPU without a video backend.** Each NVENC run encodes every frame as video, with no Hybrid switching or spatial partitioning.

| Encoder | Median at 8 Mbps | P95 at 8 Mbps | Payload at 8 Mbps | Payload at 4 Mbps |
| --- | ---: | ---: | ---: | ---: |
| **RIV Core (CPU)** | **0.73 ms** | **1.43 ms** | **3,230,233 B** | 3,230,233 B |
| H.264 (NVENC) | 3.03 ms | 3.93 ms | 6,345,987 B | 3,598,977 B |
| HEVC (NVENC) | 3.45 ms | 5.14 ms | 4,853,944 B | **3,103,539 B** |
| AV1 (NVENC) | 2.87 ms | 4.24 ms | 6,656,255 B | 3,328,740 B |

The targets apply **only to NVENC**. Core reproduces the input RGB24 exactly and has no fixed bitrate. NVENC encodes lossy NV12 (4:2:0), so the table compares two practical choices, not equal-quality streams. At 8 Mbps, Core used 49.10% fewer bytes than H.264, 33.45% fewer than HEVC and 51.47% fewer than AV1. At 4 Mbps, HEVC used fewer bytes than Core.

### Where the difference comes from

Payload bytes per 120-frame clip, with NVENC targeting 8 Mbps. The first four rows make up the desktop total. The last row is a separate full-screen procedural animation, **not** part of that total.

| Scene | RIV Core (CPU) | H.264 (NVENC) | HEVC (NVENC) | AV1 (NVENC) |
| --- | ---: | ---: | ---: | ---: |
| `edit` | **205,665** | 1,173,734 | 1,495,682 | 1,423,553 |
| `scroll` | **491,770** | 1,695,163 | 672,789 | 1,418,366 |
| `drag` | **725,277** | 1,724,392 | 954,696 | 1,902,519 |
| `plot` | 1,807,521 | 1,752,698 | **1,730,777** | 1,911,817 |
| `shader` | 203,553,470 | 1,916,661 | **1,874,323** | 2,006,806 |

Core can copy intact text and translated pixels. A changing plot leaves fewer pixels to reuse, and `shader` changes almost the entire picture. On `shader`, the median encode time was 5.70 ms for Core versus 3.10 ms for H.264, 3.51 ms for HEVC and 2.80 ms for AV1. This is the case for [switching to video](#hybrid-versus-video-only), not for sending every animation frame losslessly.

### Timing and byte accounting

- **Host:** Windows 11 x64, Intel Core i9-13980HX, RTX 4080 Laptop GPU, driver 621.01. [RIV v0.1.0](https://github.com/sqlpxc/riv/tree/v0.1.0), Rust 1.100.1 release builds. Two passes per target, rotating encoder order, with no dropped frames.
- **CPU:** [`paced`](../core/examples/paced.rs) measures `ready_ns − start_ns` for `Encoder::encode` with four workers and RGB24 preloaded in RAM. [`stages`](../core/examples/stages.rs) separately checked every decoded pixel and the packet lengths matched the timed runs.
- **NVENC:** [`pace`](../gpu/examples/pace.rs) measures `video_ns` from a preloaded BGRA texture through D3D11 conversion to NV12 and synchronous bitstream retrieval. Settings: P4, ultra-low latency, CBR, no lookahead or B-frames, FIFO. Record framing and CRC were checked before software decoding with PyAV 16.1.0.
- **Scope:** No capture, initial upload, GPU-to-CPU pixel readback, network, decoding or display is timed. If capture produces GPU textures, a CPU encoder may also need readback and pixel conversion. These timings do not predict end-to-end latency or CPU utilization.

To check the README against the [per-frame measurements (CSV)](../bench/results/cpu-nvenc.csv), filter to `nvenc_kbps = 8000` and exclude `shader`. For each encoder:

1. Combine `*_ns_1` and `*_ns_2` from both passes. Compute the median and linearly interpolated 95th percentile across the 960 samples, then divide by 1,000,000 to get milliseconds.
2. Sum `*_bytes` once across the 480 frames. Both passes produced identical sizes. The CSV already excludes the 4-byte packet length reported by `paced` and the 13-byte Hybrid envelope reported by `pace`. MB is decimal.

### Replay the CPU and NVENC tests

On Windows x64 with NVENC, follow the [GPU prerequisites](../gpu/README.md#hardware-checks) and run from the repository root. These commands generate the inputs and replay one scene with each encoder:

```powershell
cargo build --locked --release --workspace --bins --examples
python bench/lossless.py runs/direct --width 1920 --height 1080 --fps 60 --frames 120 --seed 1749 --threads 4 --scenes edit scroll drag plot shader --codecs riv-par --keep-source
$src = "runs/direct/edit/source.rgb"
.\target\release\examples\paced.exe 1920 1080 $src 60 4 1
foreach ($codec in "h264", "hevc", "av1") {
    .\target\release\examples\pace.exe 1920 1080 60 8000 $codec video fifo 1 0 $src "runs/direct/edit/$codec.hybrid.riv" p4
}
```

Repeat with the other scene directories and fresh output names. Use `4000` instead of `8000` for the lower video target. Do not use the file-based CLI wall times from `lossless.py` in this comparison.

## Spatial versus whole-frame Hybrid

[Spatial replay](../bench/README.md#spatial-video-windows) measures a video window **while the desktop remains visible**, rather than alternating between full-screen video and the editor. Each independent clip has 12 desktop frames, 120 frames with a window, then 12 desktop frames. Only the verifier knows the window coordinates. `whole` uses the normal whole-frame switching policy, not forced video. `auto` produced 120 composite records per clip, reproduced every RGB byte outside the window on all **720/720** active frames, and restored all 72 post-window desktop frames exactly. No active `whole` frame matched the entire outside region.

One D3D11 `pace` FIFO pass per policy, preloaded 1920×1080 textures at 60 Hz, AV1 NVENC P4, 8,000 kbps full-screen target, 200 ms desktop allowance, RTX 4080 Laptop GPU, driver 621.01. The crop target varies with area and edge density (35–85% of the full-screen target). **These are different bitrate allocations, not an equal-rate or equal-quality codec comparison.** `shader` is procedural animation, not camera footage. `detail` uses FFmpeg's `mandelbrot` zoom.

| Scene | Window | Whole bytes | Auto bytes | Saving | Window RGB PSNR, dB | Sender median, ms | Sender P95, ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| edit | 960×540 | 1,903,427 | 1,103,726 | 42.01% | 36.82 → 39.79 | 3.49 → 2.69 | 6.28 → 4.09 |
| scroll | 960×540 | 1,871,601 | 1,195,449 | 36.13% | 35.74 → 39.79 | 3.25 → 2.63 | 4.13 → 3.86 |
| small | 480×270 | 1,724,267 | 802,787 | 53.44% | 34.87 → 39.46 | 3.26 → 2.59 | 5.01 → 4.57 |
| large | 1440×810 | 2,010,259 | 1,692,961 | 15.78% | 38.29 → 39.77 | 3.15 → 3.29 | 4.54 → 4.58 |
| detail | 960×540 | 2,063,657 | 1,602,591 | 22.34% | 24.51 → 24.70 | 3.68 → 2.84 | 5.31 → 3.87 |
| static | 960×540 | 1,868,677 | 1,059,649 | 43.29% | 36.83 → 39.79 | 3.41 → 1.97 | 6.26 → 2.90 |

Totals for all 864 samples: **11,441,888 → 7,457,163 record bytes (−34.83%)**. This includes both layers, layout metadata and CRC, but excludes recording headers, network framing and repair. PSNR pools RGB squared error inside the original rectangle over playback. Times are `ready_ns − begin_ns` for the 120 active submissions per clip. Their pooled median fell from 3.32 to 2.67 ms, but the large window was slightly slower. Lazy encoder creation can still stall the first frame: the first spatial submission on `edit` took 27.60 ms. The test excludes capture, network, decoding and display. One run is not a latency guarantee.

With the separate PyAV/NVENC CLI path, the same inputs used 13,705,253 → 7,520,164 record bytes (−45.13%). Do not pool timings from the Python worker with the native D3D11 measurements.

## Lossless RGB24

### Desktop workloads

The four [desktop scenes](../bench/scenes.py) cover typing, document scrolling, window dragging and an animated plot. Each clip starts independently and contains 36 frames at 1280×720. Across these 144 frames, RIV Core used **892,229 bytes**, 79.16% fewer than x264 RGB (4,281,746 bytes), the smallest external total.

First frames account for 449,270 of Core's bytes. On `scroll`, the first picture used 174,531 bytes and the next 35 updates together used 31,546 bytes. The [scroll atlas](core.md#scroll-atlas) lets the encoder reuse parts of the first picture for newly exposed rows.

### Desktop CLI timings

We reran all four CPU codecs on the desktop clips with [RIV v0.1.0](https://github.com/sqlpxc/riv/tree/v0.1.0) and the [settings below](#settings-and-validation). Each codec ran first, second, third and last once across four passes. All 64 reconstructions matched the source RGB length and SHA-256. For each scene and codec, the encoded stream was identical across passes.

| CPU encoder | CPU decoder | Bytes per 144 frames | Encode, ms/frame | Decode, ms/frame |
| --- | --- | ---: | ---: | ---: |
| **RIV Core** | RIV Core | **892,229** | **1.17** | **1.20** |
| H.264 (x264 RGB) | FFmpeg H.264 | 4,281,746 | 3.43 | 4.34 |
| HEVC (x265) | FFmpeg HEVC | 4,741,041 | 16.45 | 3.71 |
| AV1 (libaom) | dav1d | 5,849,057 | 33.76 | 5.05 |

In the [four-pass measurements (CSV)](../bench/results/desktop/results.csv), group by `codec` and `run`. Sum `enc_wall_s` across the four clips, multiply by 1,000 and divide by 144. Take the median of those four averages for each codec. Repeat separately for `dec_wall_s`. The README uses decimal MB (1,000,000 bytes).

These are **command-line wall times**, including process startup, file I/O and any pixel format conversion. Each clip starts a new encoder and decoder process. Short clips make startup costs significant; these numbers do not measure in-process codec latency.

[Reproduce the four-pass comparison](#reproduce-the-comparison)

### Encoded size by scene

All values are bytes for one complete 36-frame clip, including the first frame. Core includes the file header and packet lengths. The other columns are elementary streams without a container. **Saving** is `100 × (1 − Core / smallest external stream)` for that row, not an average across presets.

| Scene | RIV Core | x264 RGB | x265 | libaom | Saving |
| --- | ---: | ---: | ---: | ---: | ---: |
| `edit` | 115,887 | 733,872 | 806,562 | 742,679 | 84.21% |
| `scroll` | 206,077 | 1,221,950 | 1,303,987 | 1,691,449 | 83.14% |
| `drag` | 244,091 | 1,298,290 | 1,369,767 | 1,524,352 | 81.20% |
| `plot` | 326,174 | 1,027,634 | 1,260,725 | 1,890,577 | 68.26% |
| `pan` | 3,593,148 | 5,487,703 | 4,955,850 | 4,968,281 | 27.50% |
| `mixed` | 4,823,649 | 10,467,146 | 8,428,660 | 11,140,759 | 42.77% |
| `shader` | 27,284,974 | 34,324,645 | 35,355,665 | 31,116,844 | 12.31% |
| `noise` | 99,535,036 | 148,393,147 | 132,077,326 | 140,889,463 | 24.64% |
| `testsrc2` | 3,218,383 | 4,065,440 | 3,786,800 | 3,768,181 | 14.59% |
| `mandelbrot` | 22,660,769 | 15,028,708 | 12,812,971 | 16,268,115 | **−76.86%** |

Three distinctions matter when applying these results:

- **Exact movement versus changing pixels.** `pan` translates a textured raster. `mixed` moves a translucent panel over a scrolling document. Pixels that move intact can be copied; blended pixels often need new data.
- **Smaller than other streams does not necessarily mean compressed.** `noise` generates independent random pixels. Core used 2,236 bytes **more** than the 99,532,800-byte raw input.
- **A zoom is not a scroll.** On FFmpeg's `mandelbrot` zoom, Core used 76.86% more bytes than x265. The `shader` scene is a procedural animation, not recorded gameplay.

### Settings and validation

- **Host:** Windows 11 x64, Intel Core i9-13980HX. Rust 1.100.1, workspace release profile, Python 3.12.1, NumPy 2.5.4, Pillow 12.3.0, FFmpeg/FFprobe 6.0. See the [external benchmark environment and commands](../bench/results/lossless/environment.json).
- **Input:** Packed RGB24, 1280×720, nominal 60 fps, 36 frames per scene. Seed 1749 for the Python generators. FFmpeg generated `testsrc2` and `mandelbrot`. Encoding was not paced to 60 fps.
- **Concurrency:** Four Core workers (`riv-par`), FFmpeg `-threads 4` and one filter thread. These settings are not a CPU-affinity limit.

| Benchmark name | Encoder settings |
| --- | --- |
| `riv-par` | Core defaults, four workers, no Hybrid policy or GPU |
| `x264-veryfast` | `libx264rgb`, RGB24, QP 0, `veryfast`, `zerolatency`, no B-frames or lookahead |
| `x265-veryfast` | `libx265`, planar GBR, lossless, `veryfast`, `zerolatency`, one frame thread, no B-frames or lookahead |
| `aom-6-screen` | `libaom-av1`, planar GBR, lossless realtime mode, speed 6, screen tuning, zero lag, no alternate reference frames |

We reran [Core](../bench/lossless.py) on all ten scenes with one and four workers. The streams matched byte for byte, and every decoded RGB length and SHA-256 matched the input. The external columns use archived encoder results with matching input hashes. That archive used an earlier Core build. The [four-pass desktop comparison](#desktop-cli-timings) uses the new runs for all four codecs.

## Hybrid versus video-only

Both policies use the **same NVENC hardware encoder** for video. Video-only sends all 72 changing samples to NVENC. Hybrid sends 48 editor updates to RIV Core on the CPU and only the two 12-frame motion segments to NVENC. The [Hybrid replay tool](../hybrid/verify.py) encoded the same 84-sample, 1920×1080 sequence at a nominal 60 fps and an 8,000 kbps video target.

The automatic policy had a 200 ms burst allowance for lossless refreshes. The video-only control set that allowance to zero. **Both policies kept HOLD enabled.** The figures count complete Hybrid media records, including their envelopes, but exclude the recording header, sample lengths, network headers, parity and retries.

| Video codec | Video-only bytes (NVENC) | Hybrid bytes (CPU + NVENC) | Fewer bytes with switching |
| --- | ---: | ---: | ---: |
| AV1 | 1,540,970 | 476,632 | 69.07% |
| HEVC | 939,478 | 446,405 | 52.48% |
| H.264 | 1,200,942 | 467,551 | 61.07% |

In all three automatic runs, the receiver reconstructed every editor update exactly. The two records that returned to the desktop were **274 and 358 bytes**. These are different quality policies, not equal-quality rate–distortion comparisons.

At 200 ms the initial [column seed](core.md#column-seed) used 51,984 bytes. At 50 ms the encoder compressed the seed more aggressively: 28,448 bytes fit the 50,000-byte allowance and the AV1 replay used 453,096 bytes in total. At 10 ms the seed did not fit and the replay matched the video-only stream. Forcing lossless updates throughout used 40,903,087 bytes.

This was one replay per configuration on an NVIDIA GeForce RTX 4080 Laptop GPU, driver 621.01, with Python 3.12.9, PyAV 16.1.0 and its FFmpeg 8.0.1 libraries. The [worker](../hybrid/video.py) used NV12, preset P4, ultra-low-latency tuning and CBR. The [summary](../bench/results/hybrid.json) includes frame counts, return sizes, RGB error sums and fingerprints for all nine configurations.

## Reproduce the comparison

From the repository root, follow the [dependency setup](../bench/README.md#compare-lossless-codecs). Use fresh output directories. For the first pass of the four-clip README comparison:

```sh
cargo build --locked --release -p riv-core
python -m pip install -r bench/requirements.txt
python bench/lossless.py runs/pass-1 --width 1280 --height 720 --fps 60 --frames 36 --seed 1749 --threads 4 --scenes edit scroll drag plot --codecs riv-par x264-veryfast x265-veryfast aom-6-screen
```

Repeat for `runs/pass-2`, `runs/pass-3` and `runs/pass-4`, moving the first codec to the end of the list each time. Collect the results with `python bench/report.py runs/pass-1 runs/pass-2 runs/pass-3 runs/pass-4 --archive runs/desktop-summary`, then [aggregate the wall times](#desktop-cli-timings).

For a single pass through all ten lossless scenes, including the serial Core check:

```sh
python bench/lossless.py runs/all-scenes --width 1280 --height 720 --fps 60 --frames 36 --seed 1749 --threads 4 --scenes edit scroll drag plot pan mixed shader noise testsrc2 mandelbrot --codecs riv riv-par x264-veryfast x265-veryfast aom-6-screen
python bench/report.py runs/all-scenes
```

For the separate NVENC experiment, follow the [video backend setup](../hybrid/README.md#optional-video-backend) and run:

```sh
cargo build --locked --release -p riv-hybrid
python -m pip install -r bench/requirements.txt av==16.1.0
python hybrid/verify.py runs/hybrid-comparison
```

Use the `records_bytes` field, not `file_bytes`, to compare policies. Check the input digests before comparing runs across machines. Library versions, hardware, driver behavior and system load can all change the results.
