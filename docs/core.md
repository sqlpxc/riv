# RIV Core lossless bitstream

[Core usage](../core/README.md) · [Hybrid wire format](README.md) · [Decoder](../core/src/decoder.rs) · [Test vectors](../core/tests/codec.rs)

A frame is a tightly packed RGB24 raster, left to right and top to bottom, with no row padding. Width `W` is 1–4096 pixels and height `H` is 1–2304 pixels. Each strip spans the full width and up to 128 rows. Strip `i` starts at row `128i`; the last strip uses only the remaining rows.

Unless noted otherwise, fixed-width integers are big-endian. `u` denotes an unsigned integer and `s` a two's-complement signed integer. `V` is a shortest-form unsigned LEB128 integer of at most four bytes. `CRC` is IEEE CRC-32 and `||` means concatenation.

## Files and packets

```text
header   = W:u16 H:u16
file     = header { length:u32 packet[length] }*
manifest = tick:u32 updates:V descriptor:u8 { dx:s16 dy:s16 } × k
packet   = manifest CRC(header || manifest):u32 { strip } × popcount(updates)
strip    = length:V target_crc:u32 body[length]
```

A standalone file starts with a four-byte header. Each packet has a four-byte length prefix; the packet itself is 10 to `3WH + 1024` bytes. [Hybrid mode 1](README.md#media-records) carries only `packet`. Reconstruct `header` from the session dimensions for checksum calculations.

- `updates` is a bitmask. Bit 0 selects the top strip. Higher bits select successive strips; bits beyond the image must be zero. Write selected strips in increasing index order.
- The low four bits of `descriptor` give the number of motion vectors `k` (0–4). Bit `4+j` selects the previous frame (0) or the fixed first frame, called the **anchor** (1), for vector `j`. Unused bits must be zero. A vector maps destination `(x, y)` to source `(x+dx, y+dy)`.
- `target_crc = CRC(header || manifest || i:u8 || reconstructed_strip_RGB)`. The strip index `i` is zero-based. Check the entire reconstructed strip, not just changed pixels or compressed bytes.

### Reference state

Standalone ticks start at 1 and increase by one. Tick 1 must update every strip without reading history and becomes the anchor. An unselected strip inherits its previous validity. A malformed packet or failed checksum must not replace the committed display or references.

The library also supports simulated erasures. A tick gap invalidates all previous-frame references, but not an intact anchor. If a strip is erased or a required source strip is unavailable, keep its old display pixels and mark it invalid for prediction. `Decoder::missing()` returns the invalid strip mask. The file CLI requires consecutive, complete frames.

### Example: one black pixel

This is a complete 27-byte file. The `0x13` length covers the 19-byte packet, not the file header or length prefix.

```text
00 01 00 01               width=1, height=1
00 00 00 13               packet length
00 00 00 01 01 00         tick=1, update strip 0, no vectors
4a 5f 2c f7               manifest CRC
04 a0 88 a7 93            body length=4, target CRC
01 00 00 00               solid strip, RGB=(0, 0, 0)
```

The [codec tests](../core/tests/codec.rs) also cover an unchanged second frame and a scroll that reads two source strips.

## Strip modes

The low seven bits of `body[0]` select the mode. If bit `0x80` is set, inflate the rest of the body as one raw DEFLATE stream. The bytes after the tag, before and after inflation, must not exceed the strip's RGB byte count. Consume all input exactly. Modes 4, 6, 8 and 10 forbid DEFLATE.

| Mode | Data after the tag |
| ---: | --- |
| 0 | Raw RGB24 for the entire strip |
| 1 | One RGB triple repeated across the strip |
| 2 | [PULL](#pull) instructions in row order |
| 3 | No data; copy the same strip from the anchor |
| 4 | [Spatial residuals](#spatial-and-temporal-residuals), three rANS planes |
| 5 | [Palette](#palette-and-column-dictionary) and one index per pixel |
| 6 | [Temporal residuals](#spatial-and-temporal-residuals), three rANS planes |
| 7 | Palette, row layout and [column dictionary](#palette-and-column-dictionary) |
| 8 | [Scale and translation](#scale-and-translation) with residuals |
| 9 | [Scroll atlas](#scroll-atlas) for newly exposed rows |
| 10 | No data; [whole-strip scroll](#whole-strip-scroll) using vector 0 |

### PULL

Read `v:V` for each run. Write `n = (v >> 3) + 1` pixels using the operation selected by `v & 7`:

| Code | Operation |
| ---: | --- |
| 0 | Read `3n` literal RGB bytes. |
| 1 | Copy from the same position in the previous frame. |
| 2 | Copy from the same position in the anchor. |
| 3–6 | Copy using vector `code − 3`. The vector must exist. |
| 7 | Invalid. |

Neither source nor destination may cross a row boundary. Fill each row exactly. See [strip.rs](../core/src/strip.rs).

### Scroll atlas

Read a strip-relative `top:u8` and `h:u8` (1–24). The full band of `h` rows must fit in the strip. Fill it from left to right with rectangles. Each `v:V` specifies a width of `(v >> 1) + 1` pixels:

- Low bit 0: read the rectangle's literal RGB pixels in row order.
- Low bit 1: read `pos:V` and copy the rectangle from anchor pixel `pos = yW + x`.

Rectangles must fit both source and destination. After filling the band, decode the remaining rows in their original order using PULL. See [atlas.rs](../core/src/atlas.rs).

### Whole-strip scroll

Vector 0 must refer to the previous frame with `dx=0` and `dy≠0`. Copy the destination strip's actual row count starting at source row `128i + dy`. The region must fit in the frame. It can span two source strips; both must be valid.

### Palette and column dictionary

[Modes 5 and 7](../core/src/palette.rs) start with `count:u16` (1–4336) followed by `count` RGB triples. For an index whose first byte is `b`, use `b` if `b < 240`; otherwise read one more byte and use `240 + (b − 240) × 256 + next_byte`. Reject indices outside the palette.

Mode 5 reads one index per pixel in raster order. Mode 7 instead reads:

1. A sequence of layout bytes covering exactly the strip height. Zero denotes one background row (palette index 0); 1–24 denotes a group of `h` rows.
2. A dictionary size `u16` (1–8192). Each entry is `end:u8` (0–24) followed by `end` palette indices. Pad the column with the background color to 24 pixels.
3. For every nonzero group, `W` zero-based `u16` dictionary IDs in left-to-right order. Use the first `h` pixels of each referenced column.

## Residual coding

### Four-way interleaved rANS

Each nonempty stream starts with `symbol_count_minus_one:u8` followed by `(symbol:u8, frequency:V)` pairs in strictly increasing symbol order. Frequencies must be positive and sum to 4096. The surrounding mode determines the number of output bytes.

1. For a single symbol, fill the output with that symbol. There are no states or refill words.
2. Otherwise read four `state:u32` values in order, each in `[2^15, 2^31)`.
3. For output byte `i` starting at zero, use lane `i mod 4`. Find the cumulative frequency interval `[start, start + freq)` containing `slot = state mod 4096`. Emit its symbol and set `state = freq × floor(state / 4096) + slot − start`.
4. If the new state is below `2^15`, read one big-endian `u16` from the shared word stream in symbol order and set `state = state × 65536 + word`.
5. Do not pad a partial group of four. At the end, all four states must equal `2^15`.

See the [rANS implementation and byte-level tests](../core/src/ans.rs).

### Spatial and temporal residuals

Each mode stores three consecutive rANS streams, each with one byte per pixel in raster order. Arithmetic wraps modulo 256. Neighbors outside the strip are zero.

- **Mode 4:** For each channel, `d = X − left − above + above_left`. The planes are `dG`, `dR − dG`, `dB − dG`, in that order.
- **Mode 6:** Let `e = X − previous` at the same position and channel. Encode `e − floor((left_e + above_e) / 2)` in R, G, B plane order. Interpret the neighboring differences as signed 8-bit values before averaging.

See [gradient.rs](../core/src/gradient.rs).

### Scale and translation

Mode 8 starts with `step:s16 tx:s32 ty:s32`. The absolute value of `step` must not exceed 8192. Each translation is bounded in magnitude by `1024 × 65536`.

1. For each axis, use the absolute destination coordinate `p`, axis length `n` and corresponding translation `t`. Compute `q = floor((p × (65536 + step) + t + 128) / 256)` and clamp to `[0, 256 × (n − 1)]`. Sample the previous frame at `floor(q / 256)` and the next position, clamped to the edge. The weights are `256 − (q mod 256)` and `q mod 256`.
2. For each channel, let `Z` be the bilinear sum of the four samples weighted by the products of the two axis weights. Set `a = Z mod 65536` and `P = floor((Z + 32768) / 65536)`.
3. The range (maximum minus minimum) of the four samples selects the bucket. Ranges `0`, `1`, `2–3`, `4–7`, `8–15`, `≥16` map to `0`, `1`, `3`, `5`, `7`, `9` respectively. For the middle four ranges, add 1 when `16384 ≤ a < 49152`.
4. Read ten buckets in order. Each begins with a symbol count `V`, followed by an rANS stream if nonempty. The counts must sum to the strip's RGB byte count.
5. In raster RGB order, take the next byte `d` from the selected bucket. Reconstruct `P − d` if `a ≥ 32768`, otherwise `P + d`, modulo 256. Consume every bucket exactly.

See [warp.rs](../core/src/warp.rs).

## Column seed

This is **Hybrid record mode 5**, not Core strip mode 5. It requires `base=0` and establishes an independent lossless anchor.

```text
payload = plain_length:u32 CRC(full_frame_RGB):u32 raw_DEFLATE
```

Let `B = floor(H / 4)`. Inflate exactly `plain_length` bytes with no trailing input. The length must be positive and at most `min(3WH, B × (1 + 2W) + 4 + 8192 × 72)`.

1. Read band heights `u8` (1–24) until their sum is exactly `H`, with at most `B` bands. Then read `W` **little-endian** `u16` column IDs per band, left to right.
2. Read `expanded:u32`. Zero means the remaining bytes are raw RGB columns. Otherwise decode `expanded` bytes using the mode 5 palette grammar without the mode tag. The value must be a multiple of 3 and at most `min(3WH, 8192 × 72)`.
3. Visit the IDs in order. ID 0 consumes `3h` literal bytes for a new column of height `h`, numbered from 1 in definition order. Define at most 8192 columns. Nonzero IDs must refer to an already defined column of the same height.
4. Require exact consumption of the column data and verify the complete RGB checksum before installing the result as Core tick 1.

See [column_seed.rs](../core/src/column_seed.rs).
