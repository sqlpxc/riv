"""RIV Hybrid integration check: two video excursions in an otherwise lossless desktop."""

import argparse
import csv
import hashlib
import io
import json
import platform
import subprocess as sp
import sys
import tempfile
from collections import Counter
from pathlib import Path

import av
import numpy as np
import PIL

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "bench"))
from framing import check_recording
from scenes import frames

BIN = (
    HERE.parent
    / "target"
    / "release"
    / ("riv-hybrid.exe" if sys.platform == "win32" else "riv-hybrid")
)
W, H, FPS, KBPS = 1920, 1080, 60, 8000
CASES = (
    ("auto-av1", "av1", 200),
    ("auto-hevc", "hevc", 200),
    ("auto-h264", "h264", 200),
    ("auto-av1-50ms", "av1", 50),
    ("tight-av1", "av1", 10),
    ("av1-only", "av1", 0),
    ("hevc-only", "hevc", 0),
    ("h264-only", "h264", 0),
    ("screen-only", "none", 200),
)


def check(test, msg):
    if not test:
        raise ValueError(msg)


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def generate(path):
    ui = frames("edit", W, H, 48, 991007)
    video = frames("shader", W, H, 24, 991007)
    labels = []
    with path.open("xb") as f:
        for visit in range(3):
            for _ in range(16):
                last = next(ui)
                f.write(last)
                labels.append("edit")
            for _ in range(4):
                f.write(last)
                labels.append("static")
            if visit < 2:
                for _ in range(12):
                    f.write(next(video))
                    labels.append("shader")
    return labels


def run(root, out, labels, name, video, burst):
    raw, stream, rgb = root / "source.rgb", root / f"{name}.hybrid.riv", root / f"{name}.rgb"
    args = [BIN, "encode", W, H, FPS, KBPS, burst, video, raw, stream]
    log = sp.check_output(list(map(str, args)), timeout=180)
    trace = list(csv.DictReader(io.StringIO(log.decode())))
    sp.run([BIN, "decode", stream, rgb], check=True, timeout=180)
    check(len(trace) == len(labels) and rgb.stat().st_size == raw.stat().st_size, "frame count")
    lengths = [int(r["bytes"]) for r in trace]
    check_recording(stream, W, H, FPS, lengths)
    size = sum(lengths)
    counts = Counter()
    active, screen, sent = None, 0, 0
    keys, returns, sse = [], [], 0
    previous = None
    with raw.open("rb") as source, rgb.open("rb") as decoded:
        for tick, (row, label) in enumerate(zip(trace, labels), 1):
            a, b = source.read(W * H * 3), decoded.read(W * H * 3)
            mode, base, n = row["mode"], int(row["base"]), int(row["bytes"])
            counts[mode] += 1
            check(tick == int(row["tick"]), "wrong capture index")
            if mode == "hold":
                check(n == 0 and b == previous and label == "static", "false hold")
            elif mode == "screen":
                check(a == b and base == screen, "incorrect lossless reference")
                if active == video:
                    returns.append(n)
                screen, active, sent = tick, mode, tick
            else:
                check(mode == video and video != "none", "wrong video codec")
                if active != mode:
                    check(base == 0, "video entry without random access")
                    keys.append(n)
                else:
                    check(base == sent, "wrong video predecessor")
                active, sent = mode, tick
            if label == "shader" and video != "none":
                check(mode == video, "dynamic scene not routed to video")
            if label == "edit" and name.startswith("auto-"):
                check(mode == "screen", "late return to known desktop")
            delta = np.frombuffer(a, np.uint8).astype(np.int32) - np.frombuffer(b, np.uint8)
            error = int(np.sum(delta * delta, dtype=np.int64))
            sse += error
            row.update(source=label, rgb_sse=error)
            previous = b
    check(counts["hold"] == 12, "expected 12 idle slots")
    if name.startswith("auto-"):
        check(
            trace[0]["reason"] == "ColumnSeed" and lengths[0] <= KBPS * burst // 8,
            "expected an independent column seed within the refresh budget",
        )
        check(len(returns) == len(keys) == 2 and active == "screen", "incomplete round trips")
    elif name == "screen-only":
        check(sse == 0, "screen baseline not lossless")
    elif name == "tight-av1":
        check(
            trace[0]["reason"] == "OverBudget" and trace[0]["mode"] == "av1",
            "oversized desktop key was not rejected",
        )
    else:
        check(counts["screen"] == 0, "unexpected screen record")
    with (out / f"{name}.csv").open("x", newline="", encoding="utf8") as f:
        writer = csv.DictWriter(f, fieldnames=trace[0])
        writer.writeheader()
        writer.writerows(trace)
    rgb.unlink()
    print(name, dict(counts), "record bytes", size, "video entries", keys, "returns", returns)
    return {
        "video": video,
        "burst_ms": burst,
        "records_bytes": size,
        "file_bytes": stream.stat().st_size,
        "stream_sha": sha(stream),
        "frames": dict(counts),
        "video_entries": keys,
        "returns": returns,
        "rgb_sse": sse,
    }


def main(out):
    out.mkdir(parents=True)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        labels = generate(root / "source.rgb")
        meta = {
            "platform": platform.platform(),
            "python": platform.python_version(),
            "av": av.__version__,
            "ffmpeg": av.ffmpeg_version_info,
            "numpy": np.__version__,
            "pillow": PIL.__version__,
            "width": W,
            "height": H,
            "fps": FPS,
            "kbps": KBPS,
            "binary_sha": sha(BIN),
            "source_sha": sha(root / "source.rgb"),
            "sources": {
                p.relative_to(HERE.parent).as_posix(): sha(p)
                for p in [
                    *sorted((HERE / "src").glob("*.rs")),
                    *sorted((HERE.parent / "core/src").glob("*.rs")),
                    HERE.parent / "core/Cargo.toml",
                    HERE.parent / "Cargo.lock",
                    HERE.parent / "Cargo.toml",
                    HERE / "Cargo.toml",
                    HERE / "video.py",
                    HERE / "verify.py",
                    HERE.parent / "bench/framing.py",
                    HERE.parent / "bench/scenes.py",
                ]
            },
            "cases": {
                name: run(root, out, labels, name, video, burst) for name, video, burst in CASES
            },
        }
    (out / "results.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory for per-tick and summary data")
    main(parser.parse_args().output)
