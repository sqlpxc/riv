"""Compare real RIV composite records against whole-frame switching on identical RGB."""

import argparse
import csv
import hashlib
import io
import json
import math
import os
import statistics
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

import numpy as np
from framing import check_recording
from scenes import frames, generate

BIN = Path(__file__).resolve().parents[1] / "target/release"
SUFFIX = ".exe" if os.name == "nt" else ""
CLI = BIN / ("riv-hybrid" + SUFFIX)
PACE = BIN / "examples" / ("pace" + SUFFIX)
W, H, FPS = 1920, 1080, 60
PRE, LIVE, POST = 12, 120, 12
COUNT = PRE + LIVE + POST
SEED = 991007
CASES = {
    "edit": ("edit", "shader", 960, 540),
    "scroll": ("scroll", "shader", 960, 540),
    "small": ("edit", "shader", 480, 270),
    "large": ("edit", "shader", 1440, 810),
    "detail": ("edit", "mandelbrot", 960, 540),
    "static": ("still", "shader", 960, 540),
}


def make(tmp, scene):
    bg, video, w, h = CASES[scene]
    x, y = (W - w) // 4 * 2, (H - h) // 4 * 2
    raw, crop = tmp / "source.rgb", tmp / "video.rgb"
    generate(crop, video, w, h, LIVE, SEED, FPS)
    ui = frames("edit" if bg == "still" else bg, W, H, COUNT, SEED)
    with raw.open("xb") as dst, crop.open("rb") as src:
        for i in range(COUNT):
            if not i or bg != "still":
                rgb = next(ui)
            if PRE <= i < PRE + LIVE:
                img = np.frombuffer(rgb, np.uint8).reshape(H, W, 3).copy()
                img[y : y + h, x : x + w] = np.frombuffer(src.read(3 * w * h), np.uint8).reshape(
                    h, w, 3
                )
                dst.write(img.tobytes())
            else:
                dst.write(rgb)
    return raw, (x, y, w, h)


def run(raw, rect, out, policy, args):
    stream, decoded = raw.parent / "session.riv", raw.parent / "out.rgb"
    config = [W, H, FPS, args.kbps]
    if args.gpu:
        path = "whole" if policy == "whole" else "interactive"
        cmd = [PACE, *config, args.codec, path, "fifo", 1, 0, raw, stream]
    else:
        cmd = [CLI, "encode", *config, 200, args.codec, raw, stream, policy]
    start = time.perf_counter()
    log = sp.check_output(list(map(str, cmd)), timeout=180)
    enc_s = time.perf_counter() - start
    with (out / (policy + ".csv")).open("xb") as f:
        f.write(log)
    rows = list(csv.DictReader(io.StringIO(log.decode())))
    sizes = [int(r["bytes"]) for r in rows]
    check_recording(stream, W, H, FPS, sizes)
    start = time.perf_counter()
    sp.run([CLI, "decode", stream, decoded], check=True, timeout=180)
    dec_s = time.perf_counter() - start
    if len(rows) != COUNT or decoded.stat().st_size != raw.stat().st_size:
        raise ValueError("wrong frame count")
    x, y, w, h = rect
    window = np.s_[y : y + h, x : x + w]
    exact = active = sse = restored = 0
    with raw.open("rb") as src, decoded.open("rb") as dst:
        for i, r in enumerate(rows):
            a = src.read(W * H * 3)
            b = dst.read(W * H * 3)
            if r["mode"] == "screen" and a != b:
                raise ValueError(f"screen mismatch at {i}")
            if i >= PRE + LIVE:
                restored += a == b
            if PRE <= i < PRE + LIVE:
                active += r["mode"] == "spatial"
                if (
                    not args.gpu
                    and r["mode"] == "spatial"
                    and tuple(int(r[k]) for k in "xywh") != rect
                ):
                    raise ValueError(f"incorrect crop at {i}")
                src_rgb = np.frombuffer(a, np.uint8).reshape(H, W, 3)
                got = np.frombuffer(b, np.uint8).reshape(H, W, 3).copy()
                diff = src_rgb[window].astype(np.int32) - got[window]
                sse += int(np.sum(diff * diff, dtype=np.int64))
                got[window] = src_rgb[window]
                exact += np.array_equal(src_rgb, got)
    stream.unlink()
    decoded.unlink()
    result = {
        "records": sum(sizes),
        "active_bytes": sum(sizes[PRE : PRE + LIVE]),
        "peak_active": max(sizes[PRE : PRE + LIVE]),
        "exit": sizes[PRE + LIVE],
        "spatial": active,
        "ui_exact": exact,
        "restored": restored,
        "crop_psnr": 10 * math.log10(255**2 * LIVE * w * h * 3 / sse) if sse else None,
        "encode_wall_s": enc_s,
        "decode_wall_s": dec_s,
    }
    if args.gpu:
        service = [(int(r["ready_ns"]) - int(r["begin_ns"])) / 1e6 for r in rows[PRE : PRE + LIVE]]
        result.update(
            service_median_ms=statistics.median(service),
            service_p95_ms=float(np.percentile(service, 95)),
            readback=sum(int(r["bgra_bytes"]) for r in rows[PRE : PRE + LIVE]),
        )
    print(out.name, policy, result, flush=True)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("--codec", choices=("av1", "hevc", "h264"), default="av1")
    parser.add_argument("--kbps", type=int, default=8000)
    parser.add_argument(
        "--gpu", action="store_true", help="use D3D11 pace instead of PyAV for encode"
    )
    parser.add_argument("--scenes", nargs="+", choices=CASES, default=list(CASES))
    args = parser.parse_args()
    os.environ["RIV_PYTHON"] = sys.executable
    args.out.mkdir(parents=True)
    for scene in args.scenes:
        out = args.out / scene
        out.mkdir()
        with tempfile.TemporaryDirectory(dir=out) as tmp:
            raw, rect = make(Path(tmp), scene)
            with raw.open("rb") as f:
                source = hashlib.file_digest(f, "sha256").hexdigest()
            result = {
                "source": source,
                "rect": rect,
                "codec": args.codec,
                "kbps": args.kbps,
                "gpu": args.gpu,
            }
            for policy in ("whole", "auto"):
                result[policy] = run(raw, rect, out, policy, args)
            (out / "result.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf8")
            if result["whole"]["spatial"] or result["auto"]["spatial"] != LIVE:
                raise ValueError(f"unexpected routing in {scene}")
            if result["auto"]["ui_exact"] != LIVE or result["auto"]["restored"] != POST:
                raise ValueError(f"desktop mismatch in {scene}")


if __name__ == "__main__":
    main()
