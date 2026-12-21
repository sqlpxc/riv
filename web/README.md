# RIV Web

Optional browser binding for the [native Hybrid canvas decoder](../hybrid/README.md#ordered-messages-and-native-canvas-output). It decodes lossless references and returns compressed video units for an external decoder. It needs no JS imports, shared memory, Python or GPU. Native clients should use `riv_hybrid::CanvasDecoder` directly.

```sh
rustup target add wasm32-unknown-unknown
cargo build --locked --release --target wasm32-unknown-unknown -p riv-web
```

Serve `target/wasm32-unknown-unknown/release/riv_web.wasm` as `application/wasm`. Compile once and instantiate separately per stream in a worker:

```js
const module = await WebAssembly.compileStreaming(fetch("riv_web.wasm"));
const decoder = new WebAssembly.Instance(module).exports;

function unpack(key, width, height, packet) {
  // The selected codec is a single ID, not a capability mask.
  // 0 = lossless only, 2 = AV1, 3 = HEVC, 4 = H.264.
  if (key && (packet.length < 19 || !decoder.open_stream(packet[14]))) {
    throw new Error("invalid session header");
  }
  const input = decoder.reserve(packet.byteLength);
  if (!input) throw new Error("invalid packet length");
  new Uint8Array(decoder.memory.buffer, input, packet.byteLength).set(packet);
  const ptr = decoder.decode(key, width, height);
  if (!ptr) throw new Error("request a refresh");
  return new Uint8Array(decoder.memory.buffer, ptr, decoder.output_len());
}
```

Pass authenticated ordered messages from `Sender::submit_framed` with their key flag and expected dimensions. The returned view is borrowed until the next submission. Read `memory.buffer` again after `reserve` and `decode` because either can grow memory. Copy the result if you need it for longer. On error keep the previous display, request a transport key and skip deltas until it arrives.

## Canvas update

This is a local display buffer, **not** the RIV wire format. Its 20-byte header uses little-endian fields:

| Offset | Type | Meaning |
| --- | --- | --- |
| 0 | 4 × u16 | Dirty desktop x, y, width, height |
| 8 | 4 × u16 | Video x, y, width, height |
| 16 | u32 | Reset video decoder before this unit (0 or 1) |

The next `dirty_width * dirty_height * 4` bytes are tightly packed RGBA with opaque alpha. The remaining bytes, if any, are one compressed video unit. An all-zero rectangle means that layer has no update (desktop) or is absent (video). A video rectangle without bytes retains the previous video picture.

Decode a new video unit at the indicated dimensions, verifying independent access on reset. Only then apply the desktop patch at its origin and draw the current video picture on top at 1:1. Retain the video picture separately for desktop-only edits. Never present just one layer of an incomplete update.
