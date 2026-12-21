# RIV Hybrid wire format

[Project overview](../README.md) · [Rust integration](../hybrid/README.md#rust-integration) · [Core bitstream](core.md) · [Record parser](../hybrid/src/wire.rs)

A session carries one evolving display. A record can update a lossless desktop, replace the display with video, or compose a lossless desktop and one opaque video rectangle. The receiver follows the dependencies in the record; it does not need to reproduce the sender's mode-selection policy.

**The enclosing transport supplies message boundaries and types.** Both endpoints use this layout. Exchange the session header reliably and route records, fragments and feedback by channel context, not by trying parsers or comparing checksums.

Integers are unsigned and big-endian. `||` means byte concatenation. `CRC` is IEEE CRC-32, not authentication. See [Security](../SECURITY.md) for transport requirements.

## Session header

```text
config = session:u64 width:u16 height:u16 fps:u16 video:u8
header = config CRC(config):u32
```

The header is **19 bytes**. Only the first 15 bytes (`config`) participate in subsequent checksums.

| Field | Allowed values |
| --- | --- |
| `session` | Nonzero ID. Use a fresh ID when changing the configuration or before tick overflow. |
| `width`, `height` | 1–4096 and 1–2304 respectively. Both must be even if video is enabled. |
| `fps` | 1–240 samples per second |
| `video` | `0` for no video, `2` for AV1, `3` for HEVC, `4` for H.264. Reject all other byte values. |

Select at most one video codec supported by both endpoints. If there is no common format, use `video=0` and send only lossless desktop updates. Every receiver supports [column seeds](core.md#column-seed) and [scroll atlas strips](core.md#scroll-atlas); the encoder decides when to use them.

The application can exchange `VideoSet::bits()` before session creation. This **capability set** is not the `video` field: each supported format contributes `1 << video_id` (AV1 = 4, HEVC = 8, H.264 = 16). The empty set is zero. No codec is implicit. `VideoSet::from_bits` ignores unknown capability bits, but unknown selected codec IDs in the session header are invalid.

## Media records

```text
body   = tick:u32 base:u32 mode:u8 payload
record = body CRC(config || body):u32
```

The envelope adds **13 bytes**. The payload must contain `1..(3 × width × height + 65536)` bytes. Validate the length, checksum, mode and dependency before decoding.

| `mode` | Payload | Requirements |
| --- | --- | --- |
| `1` | One [Core packet](core.md#files-and-packets), without a file header or length prefix | For `base=0`, start a new lossless chain at Core tick 1. Otherwise continue the existing chain. |
| `2` | AV1 low-overhead OBU stream | Match the negotiated codec. |
| `3` | HEVC Annex B | Match the negotiated codec. |
| `4` | H.264 Annex B | Match the negotiated codec. |
| `5` | [Column seed](core.md#column-seed) | Requires `base=0`. Establishes Core tick 1. |
| `6` | [Spatial composite](#spatial-composite) | Requires negotiated video. The outer `base` names the lossless dependency. |

Each video record must yield one immediately displayable picture. An independent video record must include the parameter sets needed to decode it without prior state.

### Ticks and references

`tick` starts at 1 and advances for each submitted sample. `0 ≤ base < tick`. A zero base means the record is independently decodable. A **HOLD** advances the sample counter but sends no record and changes neither reference chain. Gaps alone do not establish packet loss.

For example, consider an editor, two frames of video, then the editor again:

| Sample | Display | Transmitted `(tick, base)` | Core tick after display |
| ---: | --- | --- | ---: |
| 1 | Initial desktop | `(1, 0)` | 1 |
| 2 | Same desktop | No record | 1 |
| 3 | Independent video frame | `(3, 0)` | 1 |
| 4 | Predicted video frame | `(4, 3)` | 1 |
| 5 | Desktop delta | `(5, 1)` | 2 |

The last record references **sample 1, not sample 4**. Both endpoints retain the last exact desktop during video playback. A lossless delta must name the last committed lossless record, and its inner Core tick must advance by exactly one. Never predict lossless pixels from decoded video.

Entering full-screen video requires an independent frame, including from spatial mode. A predicted full-screen video record must reference the last committed record in that full-screen chain. A standalone screen record ends any video chain. Returning to the desktop requires a screen record even if the saved desktop already has the right pixels: a HOLD would leave video on display.

### Spatial composite

Mode 6 is a single transaction, with one outer tick, CRC, fragmentation layout and acknowledgement. The existing total record limit applies to **both parts together**. There are no nested Hybrid envelopes.

```text
payload = x:u16 y:u16 w:u16 h:u16 video_base:u32
          screen_kind:u8 screen_len:u32 screen[screen_len] video[remaining]
```

The descriptor is 17 bytes (30 bytes with the outer envelope). The half-open rectangle `[x,x+w) × [y,y+h)` must fit inside the session, be nonempty and not cover the entire display. All four values must be even. Validate bounds before slicing or allocating. At least one layer must contain data.

- **Desktop:** `base` names the latest committed lossless record, not necessarily the latest display. Kind 0 requires zero length and nonzero `base`: retain that desktop. Kind 1 carries one Core packet, with the same local-tick rules as mode 1. Kind 5 carries a column seed with `base=0`. Kinds 1 and 5 require nonzero length. Reject all other kinds. Advance the lossless ID to the outer tick only when this part is present.
- **Video:** the remaining bytes are at most `3wh + 65536`. A nonempty part is one access unit of the negotiated codec, decoded at exactly `w × h`. A zero `video_base` requires an independent picture. Otherwise require the current valid spatial video chain, identical rectangle and the last committed **picture** tick. An empty part retains that picture and requires nonzero `video_base`. Only a nonempty part advances the picture ID.
- **Entry and reset:** entering spatial mode, moving or resizing the rectangle requires independent video. A zero outer `base` also requires `video_base=0`: both layers must be independently decodable.
- **Commit:** stage the video output, verify the desktop update, then publish both together. Blit video 1:1 over the substrate, never into the lossless reference. The substrate's hidden pixels can be synthetic. Never display them while waiting for video. A failed transaction must not replace the previous display or lossless reference; invalidate any consumed but unpublished video prediction state.

For example, tick 1 establishes the desktop. Tick 2 opens a video window with `(base=1, video_base=0)` and no desktop payload. Tick 3 changes only text with `(1,2)`. Tick 4 changes only video with `(3,2)`. An ordinary mode 1 record at tick 5 can close the window with `base=3`; it must reconstruct all newly visible pixels. A missing tick 3 cannot be bypassed by tick 4.

### Failure and recovery

Reject ticks at or below the last committed tick. Replace the display only after a complete successful decode. If a dependency is missing or decoding fails, keep the previous image and request an independent refresh. A failed video decode invalidates video prediction until the next independent frame.

Time out unacknowledged records even when the source is idle. If the last change was lost, a later packet may never arrive to expose the gap. See the [receiver implementation](../hybrid/src/receiver.rs) and [recovery guidance](../hybrid/README.md#delivery-and-recovery).

## Optional datagrams

Fragments and feedback append `CRC(fields || config):u32` to the fields shown below. **The configuration comes last**, unlike the CRC input for a media record. This helps detect accidental misrouting but does not replace session binding, authentication or replay protection.

### Fragments and repair

```text
fields = tick:u32 record_len:u32 index:u16 group_width:u8 data
```

One datagram is at most 1,200 bytes: 11 bytes of fields before `data`, at most 1,185 data bytes and a 4-byte CRC. `tick` must match the enclosed record. `record_len` is the length `L` of the **entire** record, including its envelope and CRC.

1. Split the record in order into `N = ceil(L / 1185)` data fragments numbered `0..N-1`. The first `L mod N` fragments have `floor(L / N) + 1` bytes; the rest have `floor(L / N)` bytes.
2. `group_width=0` disables parity. Otherwise the width must be 2–32. Set `G = ceil(N / group_width)`.
3. For each `0 ≤ g < G`, parity fragment `N+g` is the bytewise XOR of data fragments `g, g+G, g+2G, …` below `N`. Pad shorter inputs on the right with zeroes to the longest length in the group.
4. Recover at most one missing data fragment per group using its parity. Trim padding to the calculated length. Request any remaining missing data indices from the sender.

For example, `N=5`, `group_width=3` gives two parity fragments: index 5 covers data indices `0, 2, 4` and index 6 covers `1, 3`.

Bound concurrent assemblies, memory and lifetime per session. Key each assembly by session and tick. `Assembly::new` reserves space; pass the first fragment to `Assembly::push` too. Validate the reassembled record's checksum and tick, then apply records in dependency order. See [datagram.rs](../hybrid/src/datagram.rs) and the [repair example](../hybrid/examples/repair.rs).

### Cumulative feedback

```text
fields = tick:u32 arrival_us:u64 frames:u16 stalled:u16
```

Feedback is **20 bytes** including the CRC. `tick` cumulatively acknowledges complete records received in order, never a HOLD or a fragment. It does not certify successful decoding.

`arrival_us` is the later of first-byte arrival and release of the preceding ordered record, in microseconds on the receiver's monotonic clock. Use `2^64−1` if unavailable. `frames` and `stalled` count total and stalled frames over a new, non-overlapping interval; `stalled ≤ frames`. See [rate.rs](../hybrid/src/rate.rs).

## Offline recordings

```text
recording = header count:u32 { length:u32 record[length] } × count
```

`count` is the nonzero number of samples, including HOLDs. A zero length repeats the previous display and is invalid at sample 1. Every nonempty record's tick must equal its one-based sample index. No trailing bytes are allowed.

This framing is for [local replay](../hybrid/README.md#offline-replay), not network delivery. The names `*.hybrid.riv` and `*.core.riv` are conventions, not format identifiers. Use the matching reader even when a Hybrid recording contains only lossless updates.
