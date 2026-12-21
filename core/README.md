# RIV Core

[Rust example](src/lib.rs) · [Bitstream reference](../docs/core.md) · [Performance](../docs/performance.md) · [RIV Hybrid](../hybrid/README.md)

`riv-core` is a CPU codec for lossless RGB24 screen updates. Use it on its own when every decoded pixel must match the source. It needs no GPU, Python runtime, video codec or application-provided damage map.

The encoder splits the picture into full-width strips of up to 128 rows. It can skip unchanged strips, copy pixels from the previous frame or the first frame, and encode new pixels with a palette, residuals or literals. When a page scrolls, the encoder can copy whole strips and use the [scroll atlas](../docs/core.md#scroll-atlas) to match newly exposed text against the first frame.

## Encode and decode a file

Run from the repository root with [stable Rust](https://www.rust-lang.org/tools/install). Use a new path for each output. Here `input.rgb` contains consecutive 1920×1080 frames: three bytes per pixel in R, G, B order, starting at the upper left, with no header or row padding.

```sh
cargo run --locked --release -p riv-core -- encode 1920 1080 input.rgb screen.core.riv --workers 4
cargo run --locked --release -p riv-core -- decode screen.core.riv output.rgb --workers 4
```

`output.rgb` should match `input.rgb` byte for byte. If you do not have a clip, the [CPU smoke test](../bench/README.md#cpu-smoke-test) generates two and verifies the round trip.

| Option | Effect |
| --- | --- |
| `--workers 1..8` | Limit parallel strip work for encoding or decoding. Default: 1. |
| `--level 0..9` | Set the encoder's DEFLATE level. Default: 1; 0 disables DEFLATE trials. |
| `--refresh N` | Periodically prevent strips from depending on the preceding tick. Default: 0 (off). |

Run `cargo run --locked -p riv-core -- --help` for feature switches. Both commands print `tick,packet_bytes,compute_ns` as CSV. `packet_bytes` includes the four-byte packet length but not the four-byte file header. `compute_ns` excludes file I/O.

## Rust integration

Keep an `Encoder` and `Decoder` for each continuous sequence at a fixed `Size`. Change dimensions by starting a new sequence. The [tested example](src/lib.rs) uses the same pattern:

```rust
use riv_core::{Decoder, Encoder, Options, Size};

fn round_trip() -> std::io::Result<()> {
    let size = Size::new(64, 64)?;
    let mut tx = Encoder::new(size, Options::default());
    let mut rx = Decoder::new(size);
    let mut rgb = vec![0; size.bytes()];

    for red in [0, 255] {
        rgb[0] = red;
        let packet = tx.encode(&rgb, 0)?;
        rx.decode(&packet, 0)?;
        assert_eq!(rx.missing(), 0);
        assert_eq!(rx.display(), rgb.as_slice());
    }
    Ok(())
}
```

`encode` returns one packet, **not** a file. For the standalone format, write `Size::write` once, then `riv_core::write_packet` for each packet. Read with `Size::read` and `Size::read_packet_into`. Use `Encoder::encode_into` to reuse a packet buffer.

The second argument to `encode` is a repair mask; the second argument to `decode` simulates erased strips. Both are zero above. A nonzero `missing()` means some displayed pixels are stale. With an intact first frame, the sender can use that mask to repair the affected strips. See the [erasure experiment](../bench/README.md#strip-loss-and-timing).

### Avoiding unnecessary work

- `Encoder::compare` returns the exact changed-strip mask against the committed reference. Reuse it only for that input and reference. A missed change can silently leave stale pixels.
- `try_encode_into` appends a candidate packet after an existing prefix. The byte limit applies only to appended data. An over-budget candidate returns `false` without advancing the reference or modifying the prefix.
- `Decoder::updated()` describes regions to copy after a successful decode. A motion hint is not proof that a copy is correct; check the pixels before using it.

An unchanged Core frame still has a packet. To send **nothing** for an unchanged sample, switch between lossless and video, or handle fragmentation and feedback, use [RIV Hybrid](../hybrid/README.md).
