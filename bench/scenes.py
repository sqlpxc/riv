"""Deterministic synthetic test sources, no capture, network or input hints."""

import hashlib
import random
import subprocess
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

FFMPEG_SCENES = ("mandelbrot", "testsrc2")
SCENES = ("edit", "scroll", "drag", "plot", "pan", "noise", "shader", "mixed", *FFMPEG_SCENES)


def document(w, h, seed):
    rng = random.Random(seed)
    img = Image.new("RGB", (w, h), "#171d27")
    d = ImageDraw.Draw(img)
    font = ImageFont.load_default(size=15)
    names = [
        "client",
        "server",
        "ready",
        "origin",
        "buffer",
        "cursor",
        "clock",
        "width",
        "color",
        "state",
        "raster",
    ]
    for n, y in enumerate(range(4, h, 22), 1):
        d.text((8, y), f"{n:04}", "#7992af", font)
        x = 68 + rng.randrange(4) * 18
        for _ in range(max(4, (w - 80) // 147)):
            text = f"{rng.choice(names)}[{rng.randrange(10)}] = {rng.randrange(10000)};  "
            d.text((x, y), text, rng.choice(["#89cbff", "#efb283", "#aaffab", "#efebec"]), font)
            x += int(d.textlength(text, font))
    return img


def frames(name, w, h, count, seed):
    if w < 320 or h < 180:
        raise ValueError("generator minimum: 320x180")
    font = ImageFont.load_default(size=16)
    rng = np.random.default_rng(seed)
    if name == "shader":
        # Nonrigid field, a scrolling sampling phase, fine grain and a HUD.
        # Deliberately unfriendly to pixel-exact translation. Not game footage.
        y, x = np.ogrid[0:h, 0:w]
        for t in range(count):
            a = 0.023 * x + np.sin(0.027 * y + 0.079 * t)
            b = 0.033 * y - np.cos(0.031 * x - 0.073 * t)
            z = 90 + 43 * np.sin(2 * a + b + 0.12 * t) + 42 * np.cos(2 * b - a + 0.09 * t)
            data = np.stack(
                [z + 35 + 23 * np.sin(a + b), z + 25 + 14 * np.cos(a - b), 210 - z], axis=-1
            )
            data += rng.integers(-1, 2, size=(h, w, 1), dtype=np.int8)
            img = Image.fromarray(np.clip(data, 0, 255).astype(np.uint8))
            d = ImageDraw.Draw(img)
            d.text(
                (12, 9), f"Telemetry : {t:05}", "white", font, stroke_width=1, stroke_fill="black"
            )
            yield img.tobytes()
        return
    if name in ("pan", "noise"):
        # Translated textured raster vs. independent incompressible samples.
        if name == "pan":
            img = rng.integers(0, 256, (h + count * 3, w + count * 5, 3), dtype=np.uint8)
        for t in range(count):
            if name == "pan":
                yield img[t * 3 : t * 3 + h, t * 5 : t * 5 + w].tobytes()
            else:
                yield rng.integers(0, 256, (h, w, 3), dtype=np.uint8).tobytes()
        return
    page = document(w, h + (9 * count if name in ("scroll", "mixed") else 0), seed)
    if name in ("drag", "mixed"):
        panel = document(w // 2, h // 2, seed + 1)
        d = ImageDraw.Draw(panel)
        d.rectangle((0, 0, panel.width - 1, panel.height - 1), outline="#bde2ff", width=2)
        d.rectangle((2, 2, panel.width - 3, 32), fill="#34445e")
        d.text((10, 6), "Task manager", "white", font)
    if name == "plot":
        page = Image.new("RGB", (w, h), "#f6f8fb")
        d = ImageDraw.Draw(page)
        for x in range(0, w, 19):
            d.line((x, 0, x, h), "#ccdeeb")
        for y in range(0, h, 19):
            d.line((0, y, w, y), "#ccdeeb")
    for t in range(count):
        k = (t * 17) % (w - 40)
        top = t * 9 if name == "scroll" else (t * 7 if name == "mixed" else 0)
        img = page.crop((0, top, w, top + h))
        d = ImageDraw.Draw(img)
        if name == "edit":
            d.rectangle((0, h - 38, w, h), fill="#122136")
            text = "user@desktop > " + ("inspect --target node01 --latency 16"[: (t // 2) % 37])
            d.text((10, h - 29), text, "white", font)
            x = 13 + int(d.textlength(text, font))
            d.line((x, h - 29, x, h - 10), "#99ff88", width=2)
            d.polygon(
                [(k, 70), (k + 5, 88), (k + 9, 82), (k + 17, 80)], fill="white", outline="black"
            )
        elif name == "scroll":
            d.rectangle((0, 0, w, 38), fill="#324357")
            d.text((13, 9), "Workspace   /   diagnostic.log", "white", font)
            d.rectangle((w - 12, 39, w, h), fill="#33475a")
            y = 40 + t * (h - 120) // count
            d.rectangle((w - 10, y, w - 2, y + 60), fill="#aaaabb")
        elif name in ("drag", "mixed"):
            x = (11 * t) % (w - panel.width)
            y = (3 * t) % (h - panel.height)
            if name == "mixed":
                # Two unrelated motions, translucent composition and new data.
                area = img.crop((x, y, x + panel.width, y + panel.height))
                img.paste(Image.blend(area, panel, 0.85), (x, y))
                d.text((x + 12, y + 40), f"{t % 17:2} tasks", "yellow", font)
            else:
                img.paste(panel, (x, y))
        elif name == "plot":
            pts = [
                (x, int(h * (0.5 + 0.31 * np.sin(x / 64 + t / 13) + 0.12 * np.cos(x / 40 - t / 7))))
                for x in range(0, w, 3)
            ]
            d.line(pts, "#d12d3a", width=1)
            d.line((k, 0, k, h), "#006aaa", width=1)
            d.text((7, 6), f"Signal / step {t:05}", "#201a5a", font)
        else:
            raise ValueError(name)
        yield img.tobytes()


def generate(path: Path, name, w, h, count, seed, fps):
    digest = hashlib.sha256()
    if name in FFMPEG_SCENES:
        graph = f"{name}=s={w}x{h}:r={fps}" + (":maxiter=128" if name == "mandelbrot" else "")
        subprocess.run(
            [
                "ffmpeg",
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                graph,
                "-frames:v",
                str(count),
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                path,
            ],
            check=True,
        )
        with path.open("rb") as f:
            return hashlib.file_digest(f, "sha256").hexdigest()
    with path.open("xb") as stream:
        for rgb in frames(name, w, h, count, seed):
            digest.update(rgb)
            stream.write(rgb)
    return digest.hexdigest()
