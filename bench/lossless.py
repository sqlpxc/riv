"""RGB-lossless, causal-settings smoke benchmark. Not a latency benchmark."""

import argparse
import csv
import hashlib
import json
import platform
import shutil
import subprocess
import sys
import time
from pathlib import Path

import numpy as np
import PIL
from framing import CORE_HEADER, check_core
from scenes import FFMPEG_SCENES, SCENES, generate

ROOT = Path(__file__).resolve().parents[1]
RIV_CORE = ROOT / "target" / "release" / ("riv-core.exe" if sys.platform == "win32" else "riv-core")


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def tool_metadata(args, parser):
    """Check and fingerprint only the tools this run will actually use."""
    tools = {}
    if any(codec.startswith("riv") for codec in args.codecs):
        if not RIV_CORE.is_file():
            parser.error(
                "riv-core not found; run `cargo build --locked --release -p riv-core` first"
            )
        tools["riv_sha"] = sha(RIV_CORE)

    compare = any(not codec.startswith("riv") for codec in args.codecs)
    generate_video = not args.input and any(scene in FFMPEG_SCENES for scene in args.scenes)
    if compare or generate_video:
        ffmpeg = shutil.which("ffmpeg")
        if not ffmpeg:
            parser.error("the selected scenes or codecs require ffmpeg on PATH")
        tools["ffmpeg_sha"] = sha(Path(ffmpeg))
        tools["ffmpeg"] = subprocess.check_output([ffmpeg, "-version"], text=True)
    if compare:
        ffprobe = shutil.which("ffprobe")
        if not ffprobe:
            parser.error("codec comparisons require ffprobe on PATH")
        tools["ffprobe_sha"] = sha(Path(ffprobe))
    return tools


def baselines(threads):
    return {
        "riv": [],
        "riv-par": ["--workers", str(threads)],
        "riv-compact": ["--level", "6"],
        "riv-no-motion": ["--no-motion", "--no-warp"],
        "riv-no-warp": ["--no-warp"],
        "riv-no-anchor": ["--no-anchor"],
        "riv-no-gradient": ["--no-gradient"],
        "riv-no-palette": ["--no-palette"],
        "riv-no-columns": ["--no-columns"],
        "riv-repair4": ["--refresh", "4"],
        "zmbv": ["-c:v", "zmbv", "-pix_fmt", "bgr0", "-f", "avi"],
        **{
            f"x264-{preset}": [
                "-c:v",
                "libx264rgb",
                "-pix_fmt",
                "+rgb24",
                "-qp",
                "0",
                "-preset",
                preset,
                "-tune",
                "zerolatency",
                "-x264-params",
                "bframes=0:rc-lookahead=0:sync-lookahead=0:scenecut=0",
                "-f",
                "h264",
            ]
            for preset in ("ultrafast", "veryfast", "fast", "medium")
        },
        **{
            f"x265-{preset}": [
                "-c:v",
                "libx265",
                "-vf",
                "format=gbrp",
                "-pix_fmt",
                "gbrp",
                "-preset",
                preset,
                "-tune",
                "zerolatency",
                "-x265-params",
                f"lossless=1:bframes=0:rc-lookahead=0:frame-threads=1:scenecut=0:pools={threads}",
                "-f",
                "hevc",
            ]
            for preset in ("ultrafast", "veryfast", "fast", "medium")
        },
        **{
            f"aom-{speed}{tune}": [
                "-c:v",
                "libaom-av1",
                "-vf",
                "format=gbrp",
                "-pix_fmt",
                "gbrp",
                "-usage",
                "realtime",
                "-cpu-used",
                str(speed),
                "-lag-in-frames",
                "0",
                "-auto-alt-ref",
                "0",
                "-row-mt",
                "1",
                "-crf",
                "0",
                "-b:v",
                "0",
                "-qmin",
                "0",
                "-qmax",
                "0",
                "-aom-params",
                "lossless=1" + (":tune-content=screen" if tune else ""),
                "-f",
                "obu",
            ]
            for speed in (5, 6, 8)
            for tune in ("", "-screen")
        },
        "aom-good": [
            "-c:v",
            "libaom-av1",
            "-vf",
            "format=gbrp",
            "-pix_fmt",
            "gbrp",
            "-usage",
            "good",
            "-cpu-used",
            "5",
            "-lag-in-frames",
            "0",
            "-auto-alt-ref",
            "0",
            "-row-mt",
            "1",
            "-crf",
            "0",
            "-b:v",
            "0",
            "-qmin",
            "0",
            "-qmax",
            "0",
            "-aom-params",
            "lossless=1:tune-content=screen",
            "-f",
            "obu",
        ],
    }


def command(dir_, stage, argv):
    cmd = list(map(str, argv))
    (dir_ / f"{stage}.json").write_text(json.dumps(cmd, indent=2), encoding="utf8")
    start = time.perf_counter()
    with (dir_ / f"{stage}.log").open("wb") as err, (dir_ / f"{stage}.csv").open("wb") as out:
        subprocess.run(cmd, stdout=out, stderr=err, check=True)
    return time.perf_counter() - start


def test(args, directory, src, codec, options):
    work = directory / codec
    work.mkdir()
    rgb = work / "reconstruction.rgb"
    w, h, fps = args.width, args.height, args.fps
    threads = str(args.threads)
    if codec.startswith("riv"):
        bitstream = work / "stream.core.riv"
        enc = [RIV_CORE, "encode", w, h, src, bitstream, *options]
        dec = [RIV_CORE, "decode", bitstream, rgb, *(options if codec == "riv-par" else [])]
    else:
        bitstream = work / f"stream.{options[-1]}"
        common = ["ffmpeg", "-nostdin", "-hide_banner", "-nostats", "-filter_threads", "1"]
        enc = [
            *common,
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            f"{w}x{h}",
            "-framerate",
            fps,
            "-i",
            src,
            "-an",
            "-fps_mode",
            "passthrough",
            "-threads",
            threads,
            "-g",
            max(args.frames + 1, 9999),
            *options,
            bitstream,
        ]
        dec = [
            *common,
            "-threads",
            threads,
            "-f",
            options[-1],
            "-i",
            bitstream,
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            rgb,
        ]
    enc_s = command(work, "encode", enc)
    dec_s = command(work, "decode", dec)
    if rgb.stat().st_size != src.stat().st_size or sha(rgb) != args.source_sha:
        raise ValueError(f"{codec}: decoded RGB hash or length mismatch")
    rgb.unlink()
    n = bitstream.stat().st_size
    row = {
        "scene": directory.name,
        "codec": codec,
        "file_bytes": n,
        "enc_wall_s": enc_s,
        "dec_wall_s": dec_s,
        "stream_sha": sha(bitstream),
        "rgb_sha": args.source_sha,
        "frames": args.frames,
        "width": w,
        "height": h,
        "fps": fps,
    }
    if codec.startswith("riv"):
        for stage in ("encode", "decode"):
            with (work / f"{stage}.csv").open() as f:
                trace = list(csv.DictReader(f))
            lengths = [int(r["packet_bytes"]) for r in trace]
            if len(trace) != args.frames or sum(lengths) + CORE_HEADER.size != n:
                raise ValueError(f"{codec}: trace length or byte accounting mismatch")
            if stage == "encode":
                check_core(bitstream, w, h, lengths)
                row["first_bytes"] = CORE_HEADER.size + lengths[0]
            ms = np.array([int(r["compute_ns"]) for r in trace]) / 1e6
            for p in [50, 95, 99]:
                row[f"{stage}_p{p}_ms"] = float(np.percentile(ms, p))
            row[f"{stage}_first_ms"] = ms[0]
            row[f"{stage}_over_period"] = int(np.sum(ms > 1000 / fps))
            if len(ms) > 1:
                row[f"{stage}_p99_after_first_ms"] = float(np.percentile(ms[1:], 99))
    else:
        probe = subprocess.check_output(
            [
                "ffprobe",
                "-loglevel",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "frame=key_frame,pict_type,pkt_size,pix_fmt",
                "-of",
                "json",
                bitstream,
            ]
        )
        (work / "frames.json").write_bytes(probe)
        frames = json.loads(probe)["frames"]
        if (
            len(frames) != args.frames
            or not frames[0]["key_frame"]
            or any(f["key_frame"] or f["pict_type"] == "B" for f in frames[1:])
        ):
            raise ValueError(f"{codec}: unexpected frame count, key frames or B pictures")
        if codec != "zmbv" and any(f["pix_fmt"] != "gbrp" for f in frames):
            raise ValueError(f"{codec}: unexpected decoded pixel format")
        row["first_bytes"] = int(frames[0]["pkt_size"])
        if codec == "zmbv":
            n = sum(int(f["pkt_size"]) for f in frames)
    row["container_bytes"] = row["file_bytes"] - n
    row["bytes"] = n
    row["bpp"] = n * 8 / (w * h * args.frames)
    row["remaining_bytes"] = n - row["first_bytes"]
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new experiment directory")
    parser.add_argument("--width", type=int, default=960)
    parser.add_argument("--height", type=int, default=540)
    parser.add_argument("--fps", type=int, default=60)
    parser.add_argument("--frames", type=int, default=48)
    parser.add_argument("--seed", type=int, default=1749)
    parser.add_argument("--threads", type=int, default=4)
    parser.add_argument(
        "--scenes", nargs="+", choices=SCENES, default=["edit", "scroll", "drag", "plot"]
    )
    parser.add_argument("--input", type=Path, help="use an existing packed RGB24 clip instead")
    parser.add_argument(
        "--codecs",
        nargs="+",
        choices=baselines(1),
        default=["riv", "riv-compact", "x264-veryfast", "x265-veryfast", "aom-good"],
    )
    parser.add_argument("--keep-source", action="store_true")
    args = parser.parse_args()
    if min(args.threads, args.fps, args.frames, args.width, args.height) < 1:
        parser.error("positive dimensions, threads, frames and fps required")
    if args.threads > 8 and "riv-par" in args.codecs:
        parser.error("riv-par supports up to 8 workers")
    out = args.output
    if out.exists():
        parser.error(f"output directory already exists: {out}")
    manifest = {
        "argv": sys.argv,
        "platform": platform.platform(),
        "python": platform.python_version(),
        "numpy": np.__version__,
        "pillow": PIL.__version__,
        **tool_metadata(args, parser),
        "sources": {
            p.relative_to(ROOT).as_posix(): sha(p)
            for p in [
                *sorted((ROOT / "core/src").glob("*.rs")),
                ROOT / "core/Cargo.toml",
                ROOT / "Cargo.lock",
                ROOT / "Cargo.toml",
                *sorted((ROOT / "bench").glob("*.py")),
            ]
        },
    }
    out.mkdir(parents=True)
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf8")
    errors = []
    for name in ["external"] if args.input else args.scenes:
        directory = out / name
        directory.mkdir()
        src = args.input or directory / "source.rgb"
        args.source_sha = (
            sha(src)
            if args.input
            else generate(src, name, args.width, args.height, args.frames, args.seed, args.fps)
        )
        if src.stat().st_size != args.width * args.height * args.frames * 3:
            raise ValueError("source size does not agree with --width/--height/--frames")
        rows = {}
        for codec in args.codecs:
            try:
                row = test(args, directory, src, codec, baselines(args.threads)[codec])
            except (ValueError, subprocess.CalledProcessError) as exc:
                errors.append({"scene": name, "codec": codec, "error": str(exc)})
                print(str(exc), flush=True)
                continue
            rows[codec] = row
            with (out / "results.jsonl").open("a", encoding="utf8") as log:
                print(json.dumps(row), file=log)
            print(
                f"{name:10} {codec:18} {row['bytes']:10,d} B  "
                f"wall {1e3 * row['enc_wall_s'] / args.frames:7.2f}/{1e3 * row['dec_wall_s'] / args.frames:6.2f} ms/frame  RGB OK",
                flush=True,
            )
        if (
            "riv" in rows
            and "riv-par" in rows
            and rows["riv"]["stream_sha"] != rows["riv-par"]["stream_sha"]
        ):
            raise ValueError("serial and parallel bitstreams differ")
        if not args.input and not args.keep_source:
            src.unlink()
    if errors:
        (out / "errors.json").write_text(json.dumps(errors, indent=2), encoding="utf8")
        raise SystemExit(f"{len(errors)} invalid run(s); see {out}/errors.json")


if __name__ == "__main__":
    main()
