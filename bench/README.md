# Benchmarking RIV

[Measured results](../docs/performance.md) · [Core codec](../core/README.md) · [Hybrid replay](../hybrid/README.md#offline-replay) · [GPU checks](../gpu/README.md#hardware-checks)

Choose the benchmark that matches the question:

- **CPU versus NVENC — desktop and full-screen motion.** [Replay the same 1080p frames](../docs/performance.md#replay-the-cpu-and-nvenc-tests) with `paced` (lossless Core in RAM) and `pace` (lossy video from D3D11 textures). The per-frame measurements exclude file I/O and initial upload.
- **CPU only — lossless RGB.** [`lossless.py`](lossless.py) runs RIV Core, x264 RGB, x265 and libaom on identical packed RGB24 input. Both encoding and decoding use software. The script rejects a reconstruction if its length or SHA-256 differs from the source.
- **CPU + NVENC — switching between desktop and video.** [`hybrid/verify.py`](../hybrid/verify.py) measures record bytes and verifies mode transitions. Both the video-only and Hybrid runs use NVENC hardware encoding for video. RIV Core handles lossless updates on the CPU. Video pixels need not be lossless, so this is a separate experiment.

None of these experiments measures capture-to-display latency.

## Spatial video windows

[`spatial.py`](spatial.py) replays identical RGB inputs through `whole` and `auto` using real Hybrid records. Each clip contains 12 desktop samples, 120 samples with a video window, then another 12 desktop samples. The encoder receives **no rectangle hint**. The independent parser validates the layered dependencies and the decoder is checked against ground truth outside the window and after closure. The test reports RGB PSNR inside the window, record bytes and process wall times. `--gpu` also measures sender service times from the D3D11 `pace` example; these exclude capture, network, decoding and display.

**Both modes require NVENC.** By default, the sender uses PyAV to drive NVENC. `--gpu` switches to the native D3D11/NVENC sender; it does not move lossless encoding off the CPU. Both modes use the same [software video decoder](../hybrid/video.py) for verification.

Use the [NVENC replay prerequisites](../hybrid/README.md#optional-video-backend), FFmpeg on `PATH` for `detail`, and a fresh directory per run:

```sh
cargo build --locked --release --workspace --bins --examples
python bench/spatial.py runs/windows-host
python bench/spatial.py runs/windows-d3d --gpu
python bench/spatial.py runs/windows-hevc --codec hevc --scenes edit scroll
```

The default video ceiling is 8,000 kbps. The crop has its own reduced target; PSNR and total bytes are both important. Use `--scenes edit scroll small large detail static` to select cases. Raw frames and streams are temporary; the CSVs and per-scene `result.json` remain.

## CPU smoke test

From the repository root, use stable Rust and Python 3.12. An optional virtual environment keeps the Python dependencies local: run `python -m venv .venv`, then `.\.venv\Scripts\Activate.ps1` in PowerShell or `source .venv/bin/activate` in Bash.

```sh
cargo build --locked --release -p riv-core
python -m pip install -r bench/requirements.txt
python bench/lossless.py runs/smoke --width 640 --height 360 --frames 32 --scenes edit scroll --codecs riv riv-par --keep-source
python bench/report.py runs/smoke
```

This does not require FFmpeg or a GPU. The scripts look for binaries under `target/release/`. **Use a new output directory for each run**; change `runs/smoke` everywhere if that directory already exists.

Expect four `RGB OK` lines. `edit` simulates typing and pointer movement. `scroll` moves a document under a fixed toolbar. `riv` uses one worker; `riv-par` uses `--threads` workers (default 4). When both are present, the script also checks that their compressed streams match byte for byte.

`--keep-source` saves `source.rgb` in each scene directory. Use `runs/smoke/scroll/source.rgb` for the [Hybrid replay example](../hybrid/README.md#offline-replay) and the experiments below.

## Compare lossless codecs

Put `ffmpeg` and `ffprobe` on `PATH`. The comparison below needs the `libx264rgb`, `libx265` and `libaom-av1` encoders. Check with `ffmpeg -hide_banner -encoders`. The [preset definitions](lossless.py) are the authoritative command-line settings.

```sh
python bench/lossless.py runs/comparison --width 1280 --height 720 --fps 60 --frames 36 --seed 1749 --threads 4 --scenes edit scroll drag plot pan mixed shader noise --codecs riv riv-par x264-veryfast x265-veryfast aom-6-screen
python bench/report.py runs/comparison
```

This runs the eight built-in Python scenes once. The [published comparison](../docs/performance.md#reproduce-the-comparison) also includes two FFmpeg scenes.

- Run `python bench/lossless.py --help` for other presets and scenes. The default codec list includes external encoders. The `mandelbrot` and `testsrc2` sources also need FFmpeg, even for a Core-only test.
- For a private clip use `--input path/to/clip.rgb` instead of `--scenes`. Set `--width`, `--height`, `--frames` and `--fps` explicitly. File size must be exactly `width × height × 3 × frames` bytes.
- A successful external run must also pass the frame-count and picture-type checks: initial keyframe, no later keyframes or B-frames. Except for ZMBV, the decoded FFmpeg pixel format must be `gbrp`.

## Read a run

| Path relative to the run | Contents |
| --- | --- |
| `manifest.json` | Arguments, platform, dependency versions and fingerprints for the tools and sources used |
| `results.jsonl` | One verified row per scene and codec, with byte counts, wall times and digests |
| `scroll/riv/stream.core.riv` | Standalone lossless file for `riv-core decode` |
| `scroll/riv/encode.csv`, `decode.csv` | Per-frame packet bytes and Core compute time in nanoseconds |
| `scroll/x264-veryfast/frames.json` | FFprobe frame metadata for an external encoder |
| `errors.json` | Failed comparisons, if any. Inspect the affected codec's command and log before retrying. |

`enc_wall_s` and `dec_wall_s` time separate processes, including startup and file I/O. Divide by frame count for a per-frame average. Core's `compute_ns` excludes file I/O. Do not compare its percentiles with an external process's wall time.

[`report.py`](report.py) requires `riv` or `riv-par` and prefers `riv-par` if both exist. With x264, x265 or libaom rows it reports the smallest of those streams **per scene** and computes `100 × (1 − RIV bytes / baseline bytes)`. Without them it prints Core P99 encode/decode compute time. It refuses to archive incomplete runs, duplicate rows or mismatched inputs.

To keep compact evidence without raw frames or encoded streams, use a new archive directory:

```sh
python bench/report.py runs/comparison --archive runs/comparison-summary
```

Multiple input directories can share an archive if the sources and toolchain match. Review `environment.json`, command arguments and logs for private paths before sharing. Never publish a real desktop clip or a compressed copy of it.

## Strip loss and timing

These examples reuse the CPU smoke test input. [`erasure.py`](erasure.py) needs both `riv` results and `--keep-source`. The first frame and every manifest stay intact. This tests missing Core strips and delayed feedback, not [lost Hybrid datagrams](../hybrid/README.md#simulate-fragment-loss).

```sh
cargo build --locked --release -p riv-core --example erasure
python bench/erasure.py runs/smoke runs/smoke/erasure.csv
```

For timing without file reads in the inner loop, [profile the stages](../core/examples/stages.rs) or [replay at a fixed cadence](../core/examples/paced.rs). Both preload the input.

```sh
cargo run --locked --release -p riv-core --example stages -- 640 360 4 1 runs/smoke/scroll/source.rgb
cargo run --locked --release -p riv-core --example paced -- 640 360 runs/smoke/scroll/source.rgb 60 4 1
```
