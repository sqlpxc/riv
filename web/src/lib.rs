//! Browser ABI for riv_hybrid::CanvasDecoder. Instantiate once per stream.
//! Only the ABI belongs here: native and browser clients use the same decoder.
use riv_hybrid::{CanvasDecoder, Size, Video, HEADER, OVERHEAD};
use std::cell::RefCell;

#[derive(Default)]
struct State {
    input: Vec<u8>,
    output: Vec<u8>,
    decoder: Option<CanvasDecoder>,
}

thread_local! {
    static STREAM: RefCell<State> = RefCell::default();
}

/// Select the negotiated video codec (0: disabled, 2: AV1, 3: HEVC, 4: H.264).
#[no_mangle]
pub extern "C" fn open_stream(codec: u32) -> bool {
    let video = match codec {
        0 => None,
        id => match u8::try_from(id).ok().and_then(Video::from_id) {
            Some(video) => Some(video),
            None => return false,
        },
    };
    STREAM.with_borrow_mut(|s| s.decoder = Some(CanvasDecoder::new(video)));
    true
}

/// Copy exactly `len` bytes to this address before calling `decode`.
#[no_mangle]
pub extern "C" fn reserve(len: usize) -> *mut u8 {
    if len == 0 || len > 4096 * 2304 * 3 + 65536 + OVERHEAD + HEADER {
        return std::ptr::null_mut();
    }
    STREAM.with_borrow_mut(|s| {
        s.input.resize(len, 0);
        s.input.as_mut_ptr()
    })
}

/// Returns zero on rejection. Reacquire memory.buffer after calls that may
/// grow memory. The canvas update is borrowed until the next submission.
#[no_mangle]
pub extern "C" fn decode(key: bool, width: usize, height: usize) -> *const u8 {
    STREAM.with_borrow_mut(|s| {
        s.output.clear();
        if let (Some(decoder), Ok(size)) = (&mut s.decoder, Size::new(width, height)) {
            if decoder
                .decode_into(key, size, &s.input, &mut s.output)
                .is_ok()
            {
                return s.output.as_ptr();
            }
        }
        std::ptr::null()
    })
}

#[no_mangle]
pub extern "C" fn output_len() -> usize {
    STREAM.with_borrow(|s| s.output.len())
}
