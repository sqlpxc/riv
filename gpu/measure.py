"""RIV GPU paced replay comparison. Run on Windows; verify the traces anywhere."""

import argparse
import csv
import hashlib
import io
import json
import platform
import subprocess as sp
import sys
import tempfile
import zipfile
from pathlib import Path

import numpy as np

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
PACE = ROOT / "target/release/examples/pace.exe"
DEC = ROOT / "target/release/riv-hybrid.exe"
W, H, FPS, N = 1920, 1080, 120, 84
FRAME = W * H * 3


def check(condition, message):
    if not condition:
        raise ValueError(message)


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def source(path, scene):
    sys.path.insert(0, str(ROOT / "hybrid"))
    import verify

    if scene == "scroll":
        # Move up and back without a cut at the cycle boundary.
        images = list(verify.frames("scroll", W, H, 43, 991007))
        with path.open("xb") as out:
            for img in images + images[-2:0:-1]:
                out.write(img)
    else:
        verify.generate(path)
    check(path.stat().st_size == N * FRAME, "clip length")


def parse(data, cycles, fps=FPS):
    rows = []
    tick = 0
    for i, row in enumerate(csv.DictReader(io.StringIO(data.decode()))):
        check(None not in row and int(row["capture"]) == i, "bad capture ID")
        r = {k: v if k in ("mode", "reason") else int(v or 0) for k, v in row.items()}
        check(
            r["due_ns"] == 25_000_000 + i * 10**9 // fps and r["published_ns"] >= r["due_ns"],
            "unexpected clock",
        )
        if r["mode"] != "skipped":
            tick += 1
            check(
                r["tick"] == tick and r["mode"] in ("screen", "video", "spatial", "hold"),
                "bad commit",
            )
            check(r["published_ns"] <= r["begin_ns"] <= r["ready_ns"] <= r["sink_ns"], "timestamps")
            check((r["bytes"] == 0) == (r["mode"] == "hold"), "hold bytes")
        rows.append(r)
    check(len(rows) == N * cycles and rows[-1]["tick"] == tick, "incomplete capture")
    return rows


def validate(path, raw, rows, count, warmup=0):
    rgb = path.with_suffix(".rgb")
    sp.run([DEC, "decode", path, rgb], check=True, timeout=150)
    check(rgb.stat().st_size == count * FRAME, "decoded size")
    video_sse = video_n = 0
    last = None
    with raw.open("rb") as src, rgb.open("rb") as dec:
        for r in rows:
            if not r["tick"]:
                continue
            got = dec.read(FRAME)
            src.seek((r["capture"] % N) * FRAME)
            expected = src.read(FRAME)
            if r["mode"] == "screen":
                check(got == expected, f"inexact screen at {r['capture']}")
            elif r["mode"] == "hold":
                check(last is not None and got == last[0] and expected == last[1], "false hold")
            elif r["capture"] >= warmup:
                diff = np.frombuffer(got, np.uint8).astype(np.int32) - np.frombuffer(
                    expected, np.uint8
                )
                video_sse += int(np.sum(diff * diff, dtype=np.int64))
                video_n += 1
            last = got, expected
    rgb.unlink()
    return {"video_sse": video_sse, "video_frames": video_n}


def execute(folder, quick):
    import av
    import PIL

    sys.path.insert(0, str(ROOT / "bench"))
    from framing import check_recording

    folder.mkdir(parents=True)
    cycles, rounds = (2, 1) if quick else (5, 4)
    sources = [
        Path(__file__).resolve(),
        ROOT / "Cargo.lock",
        ROOT / "Cargo.toml",
        HERE / "examples/pace.rs",
        ROOT / "hybrid/video.py",
        ROOT / "hybrid/verify.py",
        ROOT / "bench/framing.py",
        ROOT / "bench/scenes.py",
    ]
    for parent in (ROOT / "core", ROOT / "hybrid", HERE):
        sources.append(parent / "Cargo.toml")
        sources.extend(sorted((parent / "src").rglob("*")))
    meta = {
        "platform": platform.platform(),
        "python": platform.python_version(),
        "numpy": np.__version__,
        "av": av.__version__,
        "ffmpeg": av.ffmpeg_version_info,
        "pillow": PIL.__version__,
        "gpu": sp.check_output(
            ["nvidia-smi", "--query-gpu=name,driver_version", "--format=csv,noheader"], text=True
        ).strip(),
        "rust": sp.check_output(["rustc", "-V"], text=True).strip(),
        "sources": {p.relative_to(ROOT).as_posix(): digest(p) for p in sources if p.is_file()},
        "pace_sha": digest(PACE),
        "decoder_sha": digest(DEC),
        "cycles": cycles,
        "rounds": rounds,
        "width": W,
        "height": H,
        "fps": FPS,
        "cycle_slots": N,
        "warmup_slots": N,
        "inputs": {},
        "runs": [],
    }
    with zipfile.ZipFile(folder / "traces.zip", "x", zipfile.ZIP_DEFLATED) as z:
        for scene in ("mixed", "scroll"):
            with tempfile.TemporaryDirectory() as t:
                d = Path(t)
                raw = d / "source.rgb"
                source(raw, scene)
                meta["inputs"][scene] = digest(raw)
                jobs = []
                for i in range(rounds):
                    ab = [("full", "fifo", 0), ("gpu", "fifo", 0)]
                    if scene == "mixed":
                        ab += [("gpu", "latest", 0), ("gpu", "fifo", 25), ("gpu", "latest", 25)]
                    else:
                        ab.insert(1, ("tiles", "fifo", 0))
                        ab.append(("packed", "fifo", 0))
                    jobs.extend(("av1", *x, i) for x in (ab[::-1] if i % 2 else ab))
                if scene == "mixed":
                    jobs.extend((c, "gpu", "fifo", 0, 0) for c in ("hevc", "h264"))
                seen = {}
                for codec, path, queue, stall, trial in jobs:
                    case = f"{scene}-{codec}-{path}-{queue}-{stall}"
                    name = f"{case}-{trial}"
                    kbps = 8000 if scene == "mixed" else 24000
                    args = list(map(str, [W, H, FPS, kbps, codec, path, queue, cycles, stall]))
                    out = d / (name + ".hybrid.riv")
                    data = sp.check_output([PACE, *args, raw, out], timeout=90)
                    z.writestr(name + ".csv", data)
                    rows = parse(data, cycles)
                    count = rows[-1]["tick"]
                    check_recording(out, W, H, FPS, [r["bytes"] for r in rows if r["tick"]])
                    sha = digest(out)
                    info = {
                        "name": name,
                        "case": case,
                        "argv": args,
                        "stream_sha": sha,
                        "frames": count,
                    }
                    meta["runs"].append(info)
                    ids = tuple(r["capture"] for r in rows if r["tick"])
                    seen.setdefault((sha, ids), []).append((out, rows, info))
                    print(name, count, "committed", sha[:12], flush=True)
                # Decode only after the timing runs. Equal streams with equal
                # capture indices need one decode; do not pool skipped inputs.
                for entries in seen.values():
                    out, rows, info = entries[0]
                    result = validate(out, raw, rows, info["frames"])
                    for _, _, r in entries:
                        r.update(result)
    (folder / "environment.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf8")


def percentile(values, p):
    return round(float(np.percentile(values, p)) / 1e6, 6)


def summarize(case, runs):
    rows = [r for run in runs for r in run[N:]]
    sent = [r for r in rows if r["tick"]]
    limit = 1e9 / FPS
    age = []
    for run in runs:
        # At each deadline, how far behind the desired capture is the latest
        # validated result? Includes skipped slots. A HOLD confirms freshness.
        consumed = [r for r in run if r["tick"]]
        j = 0
        for r in run[N:]:
            while j < len(consumed) and consumed[j]["sink_ns"] <= r["due_ns"] + limit:
                j += 1
            check(j > 0, "no warm result")
            age.append(max(0, r["due_ns"] - consumed[j - 1]["due_ns"]))
    summary = {
        "case": case,
        "slots": len(rows),
        "skipped": len(rows) - len(sent),
        "on_time": sum(r["sink_ns"] - r["due_ns"] <= limit for r in sent),
        "record_bytes": sum(r["bytes"] for r in sent),
        "bgra_bytes": sum(r["bgra_bytes"] for r in sent),
        "metadata_bytes": sum(r["meta_bytes"] for r in sent),
        "moved_pixels": sum(r["moved_pixels"] for r in sent),
        "video_with_readback": sum(r["mode"] == "video" and r["bgra_bytes"] > 0 for r in sent),
        "age_p95_ms": percentile(age, 95),
        "age_p99_ms": percentile(age, 99),
    }
    for mode in ("all", "screen", "video", "spatial", "hold"):
        samples = sent if mode == "all" else [r for r in sent if r["mode"] == mode]
        summary[mode] = len(samples)
        if samples:
            for p in (50, 95, 99):
                summary[f"{mode}_p{p}_ms"] = percentile(
                    [r["sink_ns"] - r["due_ns"] for r in samples], p
                )
    for k, v in {
        "wake": [r["published_ns"] - r["due_ns"] for r in rows],
        "queue": [r["begin_ns"] - r["published_ns"] for r in sent],
        "work": [r["ready_ns"] - r["begin_ns"] for r in sent],
        "active": [r["sink_ns"] - r["due_ns"] for r in sent if r["bytes"]],
        "analysis": [r["analysis_ns"] for r in sent],
        "read": [r["read_ns"] for r in sent],
        "hw": [r["video_ns"] for r in sent if r["mode"] in ("video", "spatial")],
    }.items():
        if v:
            for p in (50, 95, 99):
                summary[f"{k}_p{p}_ms"] = percentile(v, p)
    return summary


def report(folder, create):
    meta = json.loads((folder / "environment.json").read_text(encoding="utf8"))
    for path, sha in meta["sources"].items():
        check(digest(ROOT / path) == sha, f"source changed: {path}")
    groups, matched = {}, {}
    with zipfile.ZipFile(folder / "traces.zip") as z:
        check(z.testzip() is None, "damaged trace")
        for run in meta["runs"]:
            rows = parse(z.read(run["name"] + ".csv"), meta["cycles"])
            case = run["case"]
            groups.setdefault(case, []).append(rows)
            check(rows[-1]["tick"] == run["frames"], "frame count")
            check(
                sum(r["mode"] in ("video", "spatial") for r in rows) == run["video_frames"],
                "video count",
            )
            if "-fifo-" in case:
                check(len(rows) == run["frames"], "FIFO lost frames")
                if case.startswith("mixed-"):
                    check(
                        [sum(r["mode"] == m for r in rows) for m in ("screen", "video", "hold")]
                        == [meta["cycles"] * x for x in (48, 24, 12)],
                        "unexpected mixed schedule",
                    )
                    if "-gpu-" in case:
                        check(
                            not any(r["bgra_bytes"] for r in rows if r["mode"] != "screen"),
                            "unexpected video or HOLD pixel readback",
                        )
                else:
                    check(all(r["mode"] == "screen" for r in rows), "scroll left lossless mode")
                # The artificial wait is not a codec input. All AV1 FIFO
                # control/optimized runs of one scene must be byte-identical.
                key = tuple(case.split("-")[:2])
                check(
                    matched.setdefault(key, run["stream_sha"]) == run["stream_sha"],
                    f"different streams for {key}",
                )
    summaries = [summarize(k, v) for k, v in groups.items()]
    path = folder / "results.csv"
    keys = list(dict.fromkeys(k for r in summaries for k in r))
    if create:
        with path.open("x", newline="", encoding="utf8") as f:
            writer = csv.DictWriter(f, fieldnames=keys)
            writer.writeheader()
            writer.writerows(summaries)
    with path.open(encoding="utf8", newline="") as f:
        check(
            list(csv.DictReader(f)) == [{k: str(r.get(k, "")) for k in keys} for r in summaries],
            "trace and summary differ",
        )
    for row in summaries:
        print(
            row["case"],
            "P50/P95/P99 ms",
            *[row[f"all_p{q}_ms"] for q in (50, 95, 99)],
            "on time / slots",
            row["on_time"],
            row["slots"],
            "skipped",
            row["skipped"],
        )


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    g = p.add_mutually_exclusive_group(required=True)
    g.add_argument("--run", type=Path, help="new results directory")
    g.add_argument("--verify", type=Path, help="audit existing traces without a GPU")
    p.add_argument("--quick", action="store_true", help="short hardware smoke check")
    a = p.parse_args()
    if a.run:
        execute(a.run, a.quick)
    report(a.run or a.verify, bool(a.run))
