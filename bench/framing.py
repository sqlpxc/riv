"""Independent file layout checks shared by the benchmark and replay tools."""

from struct import Struct
from zlib import crc32

CORE_HEADER = Struct(">HH")  # width, height
SESSION_CONFIG = Struct(">QHHHB")  # session, width, height, fps, video codec
WORD = Struct(">I")
ANS_STATES = Struct(">4I")
RECORD = Struct(">IIB")
SPATIAL = Struct(">HHHHIBI")


def _var(data, offset):
    value = 0
    for shift in range(0, 28, 7):
        if offset == len(data):
            break
        b = data[offset]
        offset += 1
        value |= (b & 127) << shift
        if b < 128:
            if shift and not b:
                break
            return value, offset
    raise ValueError("invalid Core integer")


def _check_plane_header(plane):
    """Check the first rANS header independently of the Rust decoder."""
    if not plane:
        raise ValueError("missing rANS plane")
    offset, last, total = 1, -1, 0
    for _ in range(plane[0] + 1):
        if offset >= len(plane) or plane[offset] <= last:
            raise ValueError("invalid rANS symbols")
        last = plane[offset]
        freq, offset = _var(plane, offset + 1)
        if not freq:
            raise ValueError("empty rANS interval")
        total += freq
    if total != 4096:
        raise ValueError("invalid rANS histogram")
    if plane[0] and (
        len(plane) < offset + ANS_STATES.size
        or not all(2**15 <= state < 2**31 for state in ANS_STATES.unpack_from(plane, offset))
    ):
        raise ValueError("invalid interleaved rANS states")


def check_core(path, width, height, lengths):
    """Check framing and manifest CRCs outside the measured encode/decode runs."""
    header = CORE_HEADER.pack(width, height)
    full = (1 << ((height + 127) // 128)) - 1
    with path.open("rb") as stream:
        if stream.read(CORE_HEADER.size) != header:
            raise ValueError("invalid Core file header")
        for tick, length in enumerate(lengths, 1):
            n = length - WORD.size
            if not 10 <= n <= 3 * width * height + 1024 or stream.read(4) != WORD.pack(n):
                raise ValueError(f"invalid Core length at tick {tick}")
            packet = memoryview(stream.read(n))
            if len(packet) != n or packet[:4] != WORD.pack(tick):
                raise ValueError(f"invalid Core tick {tick}")
            mask, pos = _var(packet, 4)
            if mask & ~full or (tick == 1 and mask != full):
                raise ValueError("invalid Core strip mask")
            desc = packet[pos]
            vectors = desc & 15
            pos += 1 + vectors * 4
            if vectors > 4 or desc >> (vectors + 4) or pos + 4 > n:
                raise ValueError("invalid Core motion dictionary")
            if packet[pos : pos + 4] != WORD.pack(crc32(packet[:pos], crc32(header))):
                raise ValueError("invalid Core manifest CRC")
            pos += 4
            for _ in range(mask.bit_count()):
                size, pos = _var(packet, pos)
                pos += 4  # target CRC is verified over decoded pixels by the codec
                if not size or pos + size > n:
                    raise ValueError("invalid Core strip length")
                tag = packet[pos]
                if tag == 10:
                    if size != 1 or not vectors or desc & 16:
                        raise ValueError("invalid Core scroll strip")
                elif (tag & 127) > 9 or tag in (132, 134, 136):
                    raise ValueError("invalid Core strip tag")
                if tag in (4, 6):
                    _check_plane_header(packet[pos + 1 : pos + size])
                pos += size
            if pos != n:
                raise ValueError("trailing Core strip data")
        if stream.read(1):
            raise ValueError("trailing Core packets")


def check_recording(path, width, height, fps, lengths):
    """Compare the session and each recorded length against the encoder trace."""
    with path.open("rb") as stream:
        config = stream.read(SESSION_CONFIG.size)
        if len(config) != SESSION_CONFIG.size or stream.read(WORD.size) != WORD.pack(crc32(config)):
            raise ValueError("invalid session header")
        session, w, h, rate, codec = SESSION_CONFIG.unpack(config)
        if not session or (w, h, rate) != (width, height, fps):
            raise ValueError("session does not match the input")
        if codec not in (0, 2, 3, 4) or (codec and (w | h) & 1):
            raise ValueError("unknown codec or invalid geometry")
        if not lengths or stream.read(WORD.size) != WORD.pack(len(lengths)):
            raise ValueError("recording frame count mismatch")
        screen = video = 0
        region = None
        for tick, length in enumerate(lengths, 1):
            if stream.read(WORD.size) != WORD.pack(length):
                raise ValueError(f"record length mismatch at tick {tick}")
            if length == 0 and tick > 1:
                continue
            if not 13 < length <= 3 * w * h + 65536 + 13:
                raise ValueError("invalid media length")
            record = memoryview(stream.read(length))
            if len(record) != length or record[-4:] != WORD.pack(crc32(record[:-4], crc32(config))):
                raise ValueError("bad record CRC or truncated recording")
            t, base, mode = RECORD.unpack_from(record)
            if t != tick or base >= tick:
                raise ValueError("invalid record tick or base")
            if mode in (1, 5):
                if base and (mode == 5 or base != screen):
                    raise ValueError("invalid screen dependency or seed")
                screen, video = tick, 0
                region = None
            elif codec and mode == 6:
                payload = record[RECORD.size : -4]
                if len(payload) <= SPATIAL.size:
                    raise ValueError("short composite")
                x, y, rw, rh, prev, kind, count = SPATIAL.unpack_from(payload)
                rect = (x, y, rw, rh)
                n = len(payload) - SPATIAL.size - count
                if (
                    not rw
                    or not rh
                    or (x | y | rw | rh) & 1
                    or x + rw > w
                    or y + rh > h
                    or (rw, rh) == (w, h)
                    or kind not in (0, 1, 5)
                    or (kind == 0) != (count == 0)
                    or (base and (base != screen or kind == 5))
                    or (not base and (not count or prev))
                    or (prev and (prev != video or rect != region))
                    or not 0 <= n <= 3 * rw * rh + 65536
                    or (not n and not prev)
                ):
                    raise ValueError("invalid composite")
                if count:
                    screen = tick
                if n:
                    video = tick
                region = rect
            elif codec and mode == codec:
                if base and (base != video or region is not None):
                    raise ValueError("invalid video dependency")
                video = tick
                region = None
            else:
                raise ValueError("unnegotiated mode")
        if stream.read(1):
            raise ValueError("truncated recording or trailing bytes")
