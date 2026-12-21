"""Replay strip losses with the intact manifest (not a packet/network model)."""

import argparse
import csv
import hashlib
import io
import json
import subprocess
import sys
from pathlib import Path

from framing import CORE_HEADER

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/release/examples" / ("erasure.exe" if sys.platform == "win32" else "erasure")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", type=Path, help="a lossless.py run made with --keep-source")
    parser.add_argument("output", type=Path, help="new CSV summary path")
    args = parser.parse_args()
    rows = []
    for line in (args.run / "results.jsonl").read_text(encoding="utf8").splitlines():
        row = json.loads(line)
        if row["codec"] != "riv":
            continue
        w, h, count = row["width"], row["height"], row["frames"]
        src = args.run / row["scene"] / "source.rgb"
        with src.open("rb") as f:
            if hashlib.file_digest(f, "sha256").hexdigest() != row["rgb_sha"]:
                raise ValueError(f"source changed: {src}")
        for delay, refresh, dedup in [
            (0, 0, False),
            (0, 4, False),
            (1, 0, False),
            (3, 0, False),
            (3, 0, True),
            (6, 0, False),
            (6, 0, True),
        ]:
            cmd = [BIN, str(w), str(h), src, str(delay), str(refresh)]
            if dedup:
                cmd.append("dedup")
            text = subprocess.check_output(cmd, text=True)
            trace = list(csv.DictReader(io.StringIO(text)))
            if len(trace) != count:
                raise ValueError("incomplete trace")
            name = f"delay{delay}-refresh{refresh}-dedup{int(dedup)}"
            (src.parent / f"{name}.csv").write_text(text, encoding="utf8")
            sent = CORE_HEADER.size + sum(int(t["bytes"]) for t in trace)
            if not delay and not refresh and sent != row["bytes"]:
                raise ValueError("reference stream size differs")
            stats = {
                "scene": row["scene"],
                "feedback_ticks": delay,
                "refresh": refresh,
                "dedup": int(dedup),
                "media_bytes": sent,
                "ticks_missing": sum(int(t["missing"]) != 0 for t in trace),
                "stale_pixel_ticks": sum(int(t["stale_pixels"]) for t in trace),
                "final_missing_mask": int(trace[-1]["missing"]),
            }
            rows.append(stats)
            print(
                f"{row['scene']:9} {name} {sent:11,d} B {stats['stale_pixel_ticks']:11,d} px*ticks"
            )
    if not rows:
        raise ValueError("no riv data")
    with args.output.open("x", encoding="utf8", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=rows[0].keys())
        writer.writeheader()
        writer.writerows(rows)


if __name__ == "__main__":
    main()
