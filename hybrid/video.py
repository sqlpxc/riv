"""Persistent NVENC / software decode test adapter. Not the transport protocol."""

import struct
import sys
from fractions import Fraction

import av
import numpy as np


def encoder(codec, w, h, fps, kbps):
    ctx = av.CodecContext.create(codec + "_nvenc", "w")
    ctx.width, ctx.height, ctx.pix_fmt = w, h, "nv12"
    ctx.framerate, ctx.time_base = Fraction(fps, 1), Fraction(1, fps)
    ctx.bit_rate, ctx.gop_size, ctx.max_b_frames = kbps * 1000, 36000, 0
    ctx.colorspace, ctx.color_range = 1, 1
    ctx.options = {
        "preset": "p4",
        "tune": "ull",
        "rc": "cbr",
        "rc-lookahead": "0",
        "delay": "0",
        "zerolatency": "1",
        "forced-idr": "1",
        "bufsize": str(2000 * kbps // fps),
        "maxrate": str(1000 * kbps),
    }
    ctx.open()
    if ctx.options:
        raise RuntimeError(f"unused NVENC options: {ctx.options}")
    return ctx


def decoder(codec):
    ctx = av.CodecContext.create("libdav1d" if codec == "av1" else codec, "r")
    ctx.thread_count = 1
    ctx.options = {"err_detect": "explode"}
    ctx.open()
    return ctx


def main(direction, codec, max_w, max_h, fps, kbps):
    src, dst = sys.stdin.buffer, sys.stdout.buffer
    encode = direction == "encode"
    ctx = None
    dimensions = target = None
    dst.write(b"OK")
    dst.flush()
    pts = 0
    while header := src.read(13):
        reset, n, w, h, rate = struct.unpack(">BIHHI", header)
        if not (0 < w <= max_w and 0 < h <= max_h) or (w | h) & 1:
            raise ValueError("invalid video dimensions")
        if not 0 < n <= 3 * w * h + 65536 or reset > 1:
            raise ValueError("worker input length or flag")
        if dimensions != (w, h) or (encode and reset and rate != target):
            if not reset:
                raise ValueError("resize without independent frame")
            dimensions = (w, h)
            if encode:
                if not 64 <= rate <= kbps:
                    raise ValueError("invalid video rate")
                ctx = None
                ctx = encoder(codec, w, h, fps, rate)
                target = rate
                pts = 0
        payload = src.read(n)
        if len(payload) != n:
            raise EOFError("truncated input")
        if encode:
            rgb = np.frombuffer(payload, np.uint8).reshape(h, w, 3)
            frame = av.VideoFrame.from_ndarray(rgb, format="rgb24").reformat(
                format="nv12", dst_colorspace="ITU709", src_color_range=2, dst_color_range=1
            )
            frame.pts = pts
            if reset:
                frame.pict_type = av.video.frame.PictureType.I
            (packet,) = ctx.encode(frame)
            if packet.pts != pts:
                raise ValueError("delayed or reordered output")
            pts += 1
            key, data = packet.is_keyframe, bytes(packet)
        else:
            if reset:
                ctx = decoder(codec)
            (frame,) = ctx.decode(av.Packet(payload))
            if frame.is_corrupt or (frame.width, frame.height) != (w, h):
                raise ValueError("invalid video frame")
            key = frame.key_frame
            data = (
                frame.reformat(
                    format="rgb24", src_colorspace="ITU709", src_color_range=1, dst_color_range=2
                )
                .to_ndarray()
                .tobytes()
            )
        if reset and not key:
            raise ValueError("missing independent picture")
        dst.write(struct.pack(">BI", int(key), len(data)))
        dst.write(data)
        dst.flush()


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], *map(int, sys.argv[3:]))
