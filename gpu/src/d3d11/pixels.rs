//! RGB24 ↔ BGRA8 row conversion for upload, readback and presentation.
pub(super) fn unpack(bgra: &[u8], rgb: &mut [u8]) {
    assert_eq!(bgra.len() * 3, rgb.len() * 4);
    let mut count = 0;
    if std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: feature checked at runtime. The chunks encode full groups
        // of sixteen pixels, leaving the tail to the scalar loop.
        unsafe {
            unpack16(bgra.as_chunks::<64>().0, rgb.as_chunks_mut::<48>().0);
        }
        count = bgra.len() / 64;
    }
    for (p, q) in bgra[count * 64..]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgb[count * 48..].as_chunks_mut::<3>().0)
    {
        *q = [p[2], p[1], p[0]];
    }
}

#[target_feature(enable = "ssse3")]
unsafe fn unpack16(src: &[[u8; 64]], dst: &mut [[u8; 48]]) {
    use std::arch::x86_64::*;
    let mask = _mm_setr_epi8(2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1);
    for (s, d) in src.iter().zip(dst) {
        let input = s.as_ptr().cast::<__m128i>();
        let out = d.as_mut_ptr().cast::<__m128i>();
        let a = _mm_shuffle_epi8(_mm_loadu_si128(input), mask);
        let b = _mm_shuffle_epi8(_mm_loadu_si128(input.add(1)), mask);
        let c = _mm_shuffle_epi8(_mm_loadu_si128(input.add(2)), mask);
        let e = _mm_shuffle_epi8(_mm_loadu_si128(input.add(3)), mask);
        _mm_storeu_si128(out, _mm_or_si128(a, _mm_slli_si128::<12>(b)));
        _mm_storeu_si128(
            out.add(1),
            _mm_or_si128(_mm_srli_si128::<4>(b), _mm_slli_si128::<8>(c)),
        );
        _mm_storeu_si128(
            out.add(2),
            _mm_or_si128(_mm_srli_si128::<8>(c), _mm_slli_si128::<4>(e)),
        );
    }
}

#[test]
fn unaligned_rows_and_partial_vectors() {
    for w in 1..128 {
        let pixels: Vec<_> = (0..4 * w + 1).map(|x| x as u8).collect();
        let mut rgb = vec![0; 3 * w + 1];
        unpack(&pixels[1..], &mut rgb[1..]);
        for i in 0..w {
            assert_eq!(
                &rgb[1 + 3 * i..4 + 3 * i],
                &[pixels[3 + 4 * i], pixels[2 + 4 * i], pixels[1 + 4 * i]]
            );
        }
    }
}
pub(super) fn pack(src: &[u8], dst: &mut [[u8; 4]]) {
    assert_eq!(src.len(), dst.len() * 3);
    let mut n = 0;
    if std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: full 16-pixel blocks, feature tested. The partial block
        // is handled below without touching any padding outside the crop.
        unsafe {
            pack16(src.as_chunks::<48>().0, dst.as_chunks_mut::<16>().0);
        }
        n = dst.len() / 16 * 16;
    }
    for (p, v) in src[n * 3..].as_chunks::<3>().0.iter().zip(&mut dst[n..]) {
        *v = [p[2], p[1], p[0], 255];
    }
}

#[target_feature(enable = "ssse3")]
unsafe fn pack16(src: &[[u8; 48]], dst: &mut [[[u8; 4]; 16]]) {
    use std::arch::x86_64::*;
    let mask = _mm_setr_epi8(2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1);
    let alpha = _mm_set1_epi32(-16777216);
    for (input, output) in src.iter().zip(dst) {
        let p = input.as_ptr().cast::<__m128i>();
        let q = output.as_mut_ptr().cast::<__m128i>();
        let a = _mm_loadu_si128(p);
        let b = _mm_loadu_si128(p.add(1));
        let c = _mm_loadu_si128(p.add(2));
        let blocks = [
            a,
            _mm_alignr_epi8::<12>(b, a),
            _mm_alignr_epi8::<8>(c, b),
            _mm_srli_si128::<4>(c),
        ];
        for (i, v) in blocks.into_iter().enumerate() {
            _mm_storeu_si128(q.add(i), _mm_or_si128(_mm_shuffle_epi8(v, mask), alpha));
        }
    }
}

#[test]
fn clipped_rgb_rows_are_exact() {
    for w in 1..130 {
        let src: Vec<_> = (0..3 * w + 1).map(|i| (i * 17) as u8).collect();
        let mut dst = vec![[0; 4]; w + 1];
        pack(&src[1..], &mut dst[1..]);
        assert_eq!(dst[0], [0; 4]);
        for (i, p) in dst[1..].iter().enumerate() {
            assert_eq!(*p, [src[3 * i + 3], src[3 * i + 2], src[3 * i + 1], 255]);
        }
    }
}
