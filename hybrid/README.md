# RIV Hybrid

[Wire format](../docs/README.md) · [Minimal example](examples/roundtrip.rs) · [Repair example](examples/repair.rs) · [Video comparison](../docs/performance.md#hybrid-versus-video-only)

`riv-hybrid` manages a session, not a network connection. For each submitted image the sender publishes at most one logical record. The receiver follows the record's dependencies without running the sender's policy.

| Action | What the sender publishes | What stays available |
| --- | --- | --- |
| Screen | A [Core](../core/README.md) update or an independent [column seed](../docs/core.md#column-seed) | An exact desktop for later deltas |
| Video | One AV1, HEVC or H.264 access unit | The current video chain **and** the last lossless desktop |
| Spatial | A lossless desktop update, a cropped video access unit, or both | Independently advancing desktop and cropped video references |
| HOLD | No record | The current display and both reference states |

For example, if you switch from an editor to a video and back, the first desktop update after playback can refer to the editor from before the switch. It never uses decoded video as a lossless reference. See the [five-sample trace](../docs/README.md#ticks-and-references).

## Offline replay

Run from the repository root. The [CPU smoke test](../bench/README.md#cpu-smoke-test) creates the 640×360 `source.rgb` used below. Alternatively, supply your own tightly packed RGB24 input and adjust the dimensions. Use new output paths.

```sh
cargo run --locked --release -p riv-hybrid -- encode 640 360 60 8000 200 none runs/smoke/scroll/source.rgb runs/smoke/scroll.hybrid.riv
cargo run --locked --release -p riv-hybrid -- decode runs/smoke/scroll.hybrid.riv runs/smoke/decoded.rgb
```

With `none`, the two RGB files should be byte-identical. The intermediate file is still a Hybrid recording, **not** a standalone Core file.

```text
riv-hybrid encode W H FPS KBPS BURST_MS FORMAT input.rgb output.hybrid.riv [auto|whole|X,Y,W,H]
riv-hybrid decode input.hybrid.riv output.rgb
```

- `FPS`: 1–240. `KBPS`: 64–500000. `BURST_MS` sets the byte allowance for a lossless refresh when there is a video fallback. It is not a latency guarantee. With video enabled, `0` skips lossless trials.
- `FORMAT`: `none`, `av1`, `hevc` or `h264`. Video requires even dimensions. The sender can automatically use a [column seed](../docs/core.md#column-seed) for an independent desktop and the [scroll atlas](../docs/core.md#scroll-atlas) for newly exposed rows.
- The encoder prints one CSV row per sample. `mode` is `screen`, `spatial`, `hold` or the full-screen video codec. `reason` explains the choice, `base` is the outer dependency, `x,y,w,h` describe the active crop, and `bytes` counts the record, not the recording's length prefix. A HOLD has zero bytes.

With video enabled, the sender tries a column dictionary for large, non-uniform desktop keys, including the desktop behind a video window. The byte allowance determines whether a record fits, not the dictionary layout or compression level. If the dictionary fills up or the seed is too large, the sender tries ordinary Core strips under the same limit before falling back to video. Neither rejected attempt advances a reference.

### Spatial encoding

The bundled backends default to `auto`. A coarse motion mask locates a dense changing rectangle; the sender refines its edges, rejects likely translations and tests for text-like content. Automatic candidates are at least 192×128, occupy at most 70% of the desktop and require a previous capture. Detection is heuristic: it can miss a window or classify part of the UI as video. Use `whole` to disable partitioning or pass an even, in-bounds, opaque `X,Y,W,H` rectangle, for example `480,270,960,540` on a 1920×1080 desktop. A fixed rectangle applies for the entire CLI replay. Backend dimension limits still apply.

```rust,ignore
sender.set_partition(Partition::Fixed(Region {
    left: 480, top: 270, right: 1440, bottom: 810,
}))?;
// Submit captures as usual; remove the overlay on the next submission:
sender.set_partition(Partition::Whole)?;
```

`Partition::Auto` keeps a stable rectangle while active. The lossless layer continues to update outside it. Under the rectangle, the sender uses previously disclosed pixels or zeros, and can carry a scroll through the occlusion. Actual exposed pixels always come from the new capture. An ordinary screen update removes the overlay. If the substrate does not fit the trial allowance, the sender can fall back to full-screen video. A zero burst allowance disables spatial trials as well.

To reduce coding and transfer work, the bundled backends initially target the crop's share of the screen plus 25 percentage points, clamped to 35–85% of the full video target. A high density of sharp edges raises the minimum to 75% when full source samples are available. This heuristic is **not** a total bandwidth guarantee. Charge the whole record, not each layer separately, to the sending window. For large continuing composites the sender can run the CPU trial concurrently with video encoding. A rejected speculative crop is abandoned; full-screen fallback starts independently.

### Simulate fragment loss

```sh
cargo run --locked --release -p riv-hybrid --example repair -- runs/smoke/scroll.hybrid.riv 10000 3 2
```

The last three arguments specify the probability of starting a loss burst per datagram in parts per million (`10000` = 1%), the number of random seeds and the burst length. The [example](examples/repair.rs) compares no parity with XOR group widths 16 and 8, retransmits remaining data holes once without loss, and checks every recovered record against the original. It does not simulate network delay.

## Rust integration

Start with the [self-contained round trip](examples/roundtrip.rs):

```sh
cargo run --locked -p riv-hybrid --example roundtrip
```

1. **Choose video.** Both endpoints explicitly advertise a [`VideoSet`](../docs/README.md#session-header), for example `VideoSet::HEVC | VideoSet::H264`. `Video::negotiate(encoders, decoders)` selects the preferred common codec (AV1, then HEVC, then H.264), or `None` for lossless only. Create `Session::new(id, size, fps, video)`. If encoder availability is only known at initialization, try `decoders.iter()` in preference order, or use [`Stream::open_auto`](../gpu/README.md#automatic-video-selection) for NVENC.
2. **Open the session.** Exchange `session.header()` over a reliable authenticated channel. The peer calls `Session::parse` and checks the selected codec. Create `Sender` and `Receiver` for this session.
3. **Submit a complete source.** Call `Sender::submit(rgb, budget, backend)`. `Budget::from_link(kbps, fps, burst_ms, queued_bytes)` limits lossless trials only if video is an option. `Decision.packet == None` is a HOLD. Otherwise deliver the entire record in order. `Decision.base` is zero for an independent record or a HOLD.
4. **Display a committed frame.** Pass each record to `Receiver::apply`, then read RGB24 from `display()`. For hardware video decode, `SurfaceReceiver::apply_with` can retain an immutable output surface instead of copying RGB back to the CPU.

For a lossless-only session pass `&mut riv_hybrid::NoVideo` to `submit` and `apply`. No external codec is needed. Otherwise implement [`VideoEncoder` and `VideoDecoder`](src/lib.rs) for a custom synchronous backend. Each call must produce one access unit or one picture, without reordering. On reset, start from an empty decoder state and verify an independent frame.

On WebAssembly targets, Hybrid processes Core strips on the calling thread and does not start a speculative worker. This lets a browser worker run the receiver without shared memory or a thread pool. The wire format is identical to native builds.

To opt into spatial encoding implement `supports_regions` and `encode_region`. The host input is the entire RGB24 capture; encode only the indicated rectangle at its native size. `VideoDecoder::decode_sized` receives the expected picture size. `Receiver::display()` composites into RGB24. For hardware presentation use `SurfaceReceiver::apply_sized`, then draw the retained `screen_update()` and the `video()` lease at `video_region()`. When the region is absent a video lease covers the full display. Do not publish a partially decoded frame or use composited pixels as a desktop cache. See [record layout and layer dependencies](../docs/README.md#spatial-composite).

### Ordered messages and native canvas output

For a transport that already preserves message boundaries and has a keyframe flag, use `Sender::submit_framed(rgb, budget, force_key, backend)` instead of `submit`. Send `FramePacket.data` and `FramePacket.key` together. `None` means HOLD: do not allocate a transport sequence number. The first packet and each requested refresh contain `session.header()` followed by one independent record. All other packets contain just one record. An independent video unit **does not** reset the lossless prediction chain.

Use `CanvasDecoder` when the display and video decoder live outside Rust. The same API works natively and through the optional [browser binding](../web/README.md). It does not require a browser, GPU, or video library to decode the screen layer.

```rust,ignore
let mut decoder = riv_hybrid::CanvasDecoder::new(session.video());
let mut update = Vec::new();
// For each authenticated, ordered message, using the negotiated display size:
update.clear();
decoder.decode_into(packet.key, size, &packet.data, &mut update)?;
// Pass `update` to the local renderer, not back over the network.
```

`decode_into` appends to an existing buffer so the caller can prepend its own local routing header. The [canvas layout](../web/README.md#canvas-update) includes only the changed desktop rectangle, coordinates and any new compressed video unit. If an overlay disappears its old bounds are repainted even when the underlying pixels did not change. Apply updates in order. After any dropped update, failed video decode or lost canvas, request a refresh and discard intervening deltas. See the [native tests](tests/canvas.rs) for complete synthetic streams.

### Surface input

`submit_surface` accepts an immutable capture and can defer reading RGB until a lossless trial. A rejected trial can still require video encoding of **that same capture**. The two comparison bases are different:

- `Observation.base` is the tick of the last published source, even if it was video. Only a complete RGB comparison permits `identical=true`.
- `Surface::screen_damage()` is relative to the last **lossless** record. Marking extra strips is safe; missing a changed strip is not. Return `None` if uncertain so Core performs its own comparison.
- `Surface::desktop(rect)` may omit only pixels covered by that opaque rectangle. `region_status` equality flags must be proven against the last published source. The full capture must remain available to `rgb()` and `video()` for a reveal or fallback.

See [RIV GPU](../gpu/README.md) for one D3D11 implementation.

## Delivery and recovery

If using the optional [`RateController`](src/rate.rs), call `admit()` before encoding. Check `can_send(actual_bytes)` before publication, then register `on_sent()` just before sending. If the window is full, retain the encoded record and wait. **Do not discard it and submit the next frame**: the encoder has already advanced its reference. Process cumulative receipts with `on_feedback()`. The [UDP loopback test](tests/packet_loop.rs) shows this sequence.

Before the first receipt on a path, the provisional RTT starts at 80 ms and can grow to 200 ms as paced records are sent. The first record's serialization allowance is capped at the elapsed span of those sends. Waiting, HOLDs and old-path traffic cannot expand credit. The first valid receipt replaces the estimate. The 32-record and 4 MiB caps still apply, with the usual exception for a single record on an empty flight.

On leaving full-screen video, a close match can reuse the frozen desktop after the reversal guard. A different desktop can qualify after two quiet edits; unchanged video retains the four-sample guard. A settled desktop or an idle window reveal that fails the delta trial may establish a new independent desktop under the refresh allowance. This does not make the record a transport key.

On a missing dependency, decoder failure or final-record timeout, retain the current display. Signal the sender to call `request_refresh()` and resubmit the latest image, even on an idle desktop. `request_refinement()` instead retries an exact update on an unchanged video capture after a budget change; it does not repair loss.

The application still owns transport security, pacing, retransmission, reassembly limits and congestion control. Read the [datagram format](../docs/README.md#optional-datagrams) and [security guidance](../SECURITY.md) before sending over a network.

## Optional video backend

The offline CLI launches an [embedded PyAV worker](video.py) for video sessions. Rebuild after editing the script. The worker uses NVIDIA NVENC to encode and software decoders to replay. `RIV_PYTHON` overrides the Python executable. The `none` path needs neither Python nor a GPU.

The [switching test](verify.py) requires Python 3.12, PyAV with NVENC and libdav1d, and a GPU and driver supporting AV1, HEVC and H.264 encoding. Use a new output directory:

```sh
cargo build --locked --release -p riv-hybrid
python -m pip install -r bench/requirements.txt av==16.1.0
python hybrid/verify.py runs/hybrid-check
```

The test checks screen pixels, idle HOLDs, video entry points and both returns to the desktop. It writes per-tick CSVs and `results.json`. Compare [automatic switching with video-only encoding](../docs/performance.md#hybrid-versus-video-only) separately from lossless codec benchmarks.
