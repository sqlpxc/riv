"""Collect exact, matched rows, not a BD-Rate or an end-to-end result."""

import argparse
import csv
import json
from pathlib import Path


def collect(path):
    meta = json.loads((path / "manifest.json").read_text(encoding="utf8"))
    if (path / "errors.json").exists():
        raise ValueError(f"not archiving incomplete comparisons: {path}/errors.json")
    records = {}
    for line in (path / "results.jsonl").read_text(encoding="utf8").splitlines():
        row = json.loads(line)
        group = records.setdefault(row["scene"], {})
        if row["codec"] in group:
            raise ValueError("duplicate codec row")
        group[row["codec"]] = row
    for scene, group in records.items():
        if len({v["rgb_sha"] for v in group.values()}) != 1:
            raise ValueError("source mismatch")
        name = "riv-par" if "riv-par" in group else "riv"
        if name not in group:
            raise ValueError(f"{scene}: include riv or riv-par in --codecs to generate a report")
        main = group[name]
        candidates = [v for k, v in group.items() if k.startswith(("x264-", "x265-", "aom-"))]
        if candidates:
            best = min(candidates, key=lambda v: v["bytes"])
            saving = 100 * (1 - main["bytes"] / best["bytes"])
            print(
                f"{path.name:15} {scene:10} {name:8} {main['bytes']:10,d} B  "
                f"vs {best['codec']:16} {best['bytes']:10,d} B  saving {saving:+6.2f}%"
            )
        else:
            print(
                f"{path.name:15} {scene:10} {name:8} {main['bytes']:10,d} B  "
                f"P99 compute ms {main['encode_p99_ms']:.3f}/{main['decode_p99_ms']:.3f}"
            )
    return meta, [v for group in records.values() for v in group.values()]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("runs", type=Path, nargs="+")
    parser.add_argument("--archive", type=Path, help="new directory for compact measured evidence")
    args = parser.parse_args()
    combined, manifests = [], {}
    for run in args.runs:
        if run.name in manifests:
            raise ValueError("duplicate run name")
        meta, rows = collect(run)
        manifests[run.name] = meta
        combined.extend({"run": run.name, **row} for row in rows)
    if args.archive:
        # Avoid duplicating tool fingerprints for every scene.
        configs = {k: v["argv"] for k, v in manifests.items()}
        for v in manifests.values():
            v.pop("argv")
        first = next(iter(manifests.values()))
        if any(v != first for v in manifests.values()):
            raise ValueError("toolchain or source changes between runs; keep evidence separate")
        args.archive.mkdir(parents=True)
        keys = list(dict.fromkeys(k for row in combined for k in row))
        with (args.archive / "results.csv").open("x", newline="", encoding="utf8") as f:
            writer = csv.DictWriter(f, fieldnames=keys)
            writer.writeheader()
            writer.writerows(combined)
        (args.archive / "environment.json").write_text(
            json.dumps({"configurations": configs, **first}, indent=2) + "\n", encoding="utf8"
        )


if __name__ == "__main__":
    main()
