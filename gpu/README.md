# RIV GPU

[Hybrid integration](../hybrid/README.md#rust-integration) · [D3D11 API](src/d3d11/mod.rs) · [Sender replay](examples/pace.rs) · [Receiver upload](examples/present.rs)

`riv-gpu` is an optional **Windows x64** backend for [RIV Hybrid](../hybrid/README.md). It can inspect D3D11 textures for changes and encode video with NVIDIA NVENC. For lossless updates it reads back the required pixels and lets [RIV Core](../core/README.md) encode them on the CPU. It does not capture the desktop or send packets.

If your input is already RGB24 in system memory and you only need lossless updates, start with Core or Hybrid. Neither requires a GPU.

## Replay a clip

Run from the repository root on an NVIDIA GPU with driver support for the chosen codec. This example preloads a tightly packed 1920×1080 RGB24 file, submits frames at 60 fps and writes a new Hybrid recording:

```powershell
cargo run --locked --release -p riv-gpu --example pace -- 1920 1080 60 8000 av1 interactive fifo 1 0 input.rgb out.hybrid.riv
```

`interactive` selects the desktop path. Replace `av1` with `none` to test D3D11 change detection and lossless delivery without opening NVENC. `fifo` submits captures in order; `latest` replaces only captures that have not yet been encoded. The numbers `1 0` mean one replay cycle and no simulated stall in milliseconds. The optional last argument is the NVENC preset (`p1`–`p7`, default `p4`). Decode the result with the [Hybrid video backend](../hybrid/README.md#optional-video-backend).

`interactive` includes [automatic spatial coding](../hybrid/README.md#spatial-encoding). For a whole-frame control use `whole` instead. In Rust, `Stream::set_partition` selects `Auto`, `Whole` or a caller-supplied fixed rectangle. `VideoOnly` deliberately bypasses all partitioning.

On entry the detector may read back a capture. During stable playback the shader distinguishes exact changes inside and outside the crop, including on partial edge tiles. It rejects scroll copies from hidden pixels. Video passes directly from the full input texture through a D3D11 source rectangle into a crop-sized NV12 texture. One additional NVENC session is created lazily and reused; reserve capacity for both sessions. Crop creation and layout changes can cause latency spikes. The first crop frame is independent.

### Measure receiver uploads

Use the lossless scroll recording from [Hybrid offline replay](../hybrid/README.md#offline-replay). The `present` example requires a screen-only session with an update at every tick, so it rejects video sessions and HOLDs.

```powershell
cargo run --locked --release -p riv-gpu --example present -- full 1 runs/smoke/scroll.hybrid.riv
cargo run --locked --release -p riv-gpu --example present -- dirty 1 runs/smoke/scroll.hybrid.riv
```

`full` invalidates the texture before every upload. `dirty` reuses it across updates. `decode_ns` measures decoding separately. `submit_ns` and `complete_ns` both start before the texture update; the latter includes waiting for the D3D11 event. Do not add them together. There is no swap chain, so neither value measures time to display.

## Integrate with a renderer

1. **Attach the device.** `Device::attach` requires serialized access to the immediate context on the owning thread. The pipeline uses compute shader state, SRV slots 0–2, constant buffer 0 and UAV 0 as scratch. See the [safety contracts](src/d3d11/device.rs).
2. **Import an immutable frame.** `Device::import` requires a same-device `B8G8R8A8_UNORM` texture of the configured size, with one mip level, one array slice, one sample and support for a shader resource view. Never overwrite or recycle it while any `Frame` clone exists. If `ReleaseFrame` invalidates a capture, copy it to an owned texture first.
3. **Choose a path.** Use `Stream::open_auto` with `Path::Interactive` for desktop updates. `Path::VideoOnly` skips pixel analysis and treats distinct texture leases as fresh, even if their pixels match. `Stream::submit` returns a decision and timing, not a delivery receipt.
4. **Respect backpressure.** With `submit_adaptive`, `None` means the capture was not consumed and can be replaced. A returned decision with no packet is a committed HOLD. For a packet, wait for `can_send(actual_bytes)` and register `on_sent` before publishing. Retain the packet until then.
5. **Recover explicitly.** If you abandon in-flight records, call `rate.path_changed(true)` and `stream.request_refresh()`. Rebuild the stream with a fresh session ID after a driver error.

On the receiving side, [`ScreenTexture::update`](src/d3d11/screen.rs) uploads lossless changes. Reacquire `view()` after each update because a blit can swap the textures. `update` returning `None` means full-screen video is active or no screen has arrived; a cached view may still contain an old desktop. In spatial mode draw the cropped video lease over this texture at `video_region()` before presentation. Use `invalidate()` on cache loss and recreate both device and texture on device loss.

### Automatic video selection

`Stream::open_auto(device, config)` is the single stream constructor. Pass the receiver's explicit decoder set, not a preference order:

```rust
use riv_gpu::d3d11::{Device, Stream, StreamConfig};
use riv_hybrid::VideoSet;

fn open(device: Device, session_id: u64, decoders: VideoSet) -> anyhow::Result<Stream> {
    let config = StreamConfig::new(session_id, 60, 8000, decoders);
    Stream::open_auto(device, config)
}
```

RIV tries AV1, HEVC and H.264 in that order, skipping any format the receiver did not advertise. It keeps the first encoder that opens on this device at its configured dimensions and supports dynamic bitrate changes. `stream.session()` identifies the selected format for both full-screen video and crops. Use that session for rate control and signaling, not a guessed codec.

`StreamConfig::new` defaults to `Path::Interactive`, `Preset::P4` and optional video. An empty set skips NVENC. If no candidate opens, D3D11 still tracks changes and the CPU encodes lossless updates. The session reports `video() == None`; there is no video bitrate to change. This mode requires a transport able to carry a full lossless refresh.

Set `require_video: true` to get an error instead, for instance when the application can offer a software video backend. `Path::VideoOnly` always requires video. For a fixed-codec benchmark use a singleton such as `VideoSet::AV1`, set `require_video`, and choose `path` and `preset` in the same config. A change to decoder capabilities requires a new stream with a fresh session ID.

### Shared capture devices and ordered messages

Use `Device::attach_shared` on an existing immediate context with `ID3D11Multithread` protection enabled. The compute bindings and dispatches are serialized as a group, not across the CPU trial or NVENC wait. Keep the compute slots reserved for this purpose. Create and drive each `Stream` on its own encoding thread.

For pooled textures, `Device::import_leased(texture, guard)` keeps the caller's `Arc` guard alive with each frame clone. The producer must check that guard before writing to the texture again. A COM reference alone does **not** make the pixels immutable. In particular, a previous lossless texture can stay live across many video frames.

When the application already handles pacing, `Stream::submit_framed(&frame, kbps, budget, force_key)` returns the same [ordered messages](../hybrid/README.md#ordered-messages-and-native-canvas-output) as the CPU sender. It coalesces bitrate changes until a video unit is required. A HOLD produces no message. Never discard a published dependency without requesting a refresh.

## Hardware checks

The ignored hardware tests require AV1, HEVC and H.264 encoding with dynamic bitrate support. For the Python measurement suite, install the [video test dependencies](../hybrid/README.md#optional-video-backend), make `nvidia-smi` available on `PATH` and choose a new output directory.

```powershell
cargo test --locked --release -p riv-gpu -- --include-ignored --test-threads=1
cargo build --locked --release --workspace --bins --examples
python gpu/measure.py --run runs/gpu-check --quick
```

The [measurement script](measure.py) uses synthetic input, compares readback and queue policies, and validates recordings offline. The published [video window results](../docs/performance.md#spatial-versus-whole-frame-hybrid) use preloaded D3D11 textures and NVENC. The [editor/video switching results](../docs/performance.md#hybrid-versus-video-only) use PyAV to drive NVENC instead. In both tests, RIV Core encodes lossless updates on the CPU. Neither test measures desktop capture.
