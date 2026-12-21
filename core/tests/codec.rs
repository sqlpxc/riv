use riv_core::{Damage, Decoder, Encoder, Options, Size, STRIP};

fn noise(size: Size, mut seed: u32) -> Vec<u8> {
    (0..size.bytes())
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

#[test]
fn different_sizes_modes_and_exact_pixels() {
    for (w, h) in [(1, 1), (2, 129), (127, 128), (301, 271), (1920, 7)] {
        let size = Size::new(w, h).unwrap();
        for level in [0, 1, 6] {
            let mut enc = Encoder::new(
                size,
                Options {
                    level,
                    refresh: 4,
                    ..Options::default()
                },
            );
            let mut dec = Decoder::new(size);
            let mut frame = noise(size, 42);
            for t in 1..=12 {
                match t {
                    2 => {}
                    3 => frame.fill(17),
                    4 => frame = noise(size, 42),
                    _ => {
                        let n = frame.len();
                        frame[t % n] ^= 1;
                    }
                }
                let packet = enc.encode(&frame, 0).unwrap();
                if t == 2 {
                    assert_eq!(packet.len(), 10);
                }
                dec.decode(&packet, 0).unwrap();
                assert_eq!(dec.missing(), 0);
                assert!(dec.display() == frame);
            }
        }
    }
}

#[test]
fn scroll_record_binds_both_source_strips_and_checks_the_target() {
    let s = Size::new(1, 129).unwrap();
    let seed: Vec<_> = (0..=128u8).flat_map(|y| [y; 3]).collect();
    // tick 2, mask 1, previous-frame vector (0,1), tag 10 with no payload.
    let packet = [
        0, 0, 0, 2, 1, 1, 0, 0, 0, 1, 172, 230, 145, 183, 1, 3, 250, 150, 20, 10,
    ];
    let mut d = Decoder::from_seed(s, seed.clone()).unwrap();
    let mut bad = packet;
    bad[15] ^= 1;
    assert!(d.decode(&bad, 0).is_err());
    assert!(d.decode(&packet_with_body(s, 2, &[10]), 0).is_err());
    assert_eq!(d.tick(), 1);
    assert_eq!(d.display(), seed);
    d.decode(&packet, 0).unwrap();
    assert_eq!(&d.display()[..STRIP * 3], &seed[3..]);
    let key = Encoder::new(s, Options::default())
        .encode(&seed, 0)
        .unwrap();
    for lost in [1, 2] {
        let mut d = Decoder::new(s);
        d.decode(&key, lost).unwrap();
        let before = d.display().to_vec();
        d.decode(&packet, 0).unwrap();
        assert_eq!(d.missing(), lost | 1);
        assert_eq!(d.display(), before);
    }
}

#[test]
fn translation_crosses_strip_boundaries_and_repairs() {
    let s = Size::new(480, 384).unwrap();
    let mut frame = noise(s, 101);
    let mut enc = Encoder::new(s, Options::default());
    let mut dec = Decoder::new(s);
    let first = enc.encode(&frame, 0).unwrap();
    dec.decode(&first, 0).unwrap();
    frame.rotate_left(7 * s.width() * 3);
    let second = enc.encode(&frame, 0).unwrap();
    assert!(second.len() < s.bytes() / 10);
    let first_record = 10 + 4 * (second[5] & 15) as usize;
    assert_eq!(second[first_record], 1);
    assert_eq!(second[first_record + 5], 10);
    dec.decode(&second, 2).unwrap();
    assert_eq!(dec.missing(), 2);
    frame.rotate_left(7 * s.width() * 3);
    dec.decode(&enc.encode(&frame, 0).unwrap(), 0).unwrap();
    // The preceding strip also pulled seven rows from the erased one.
    assert_eq!(dec.missing(), 3);
    assert!(dec.display()[STRIP * 2 * s.width() * 3..] == frame[STRIP * 2 * s.width() * 3..]);
    let repair = enc.encode(&frame, dec.missing()).unwrap();
    dec.decode(&repair, 0).unwrap();
    assert_eq!(dec.missing(), 0);
    assert!(dec.display() == frame);
}

#[test]
fn lost_last_change_cannot_be_promoted_by_a_hold() {
    let s = Size::new(90, 147).unwrap();
    let mut enc = Encoder::new(
        s,
        Options {
            refresh: 4,
            ..Options::default()
        },
    );
    let mut dec = Decoder::new(s);
    let mut frame = noise(s, 216);
    dec.decode(&enc.encode(&frame, 0).unwrap(), 0).unwrap();
    frame[14] ^= 7;
    dec.decode(&enc.encode(&frame, 0).unwrap(), 1).unwrap();
    for _ in 0..2 {
        dec.decode(&enc.encode(&frame, 0).unwrap(), 0).unwrap();
        assert_eq!(dec.missing(), 1);
        assert_ne!(dec.display()[14], frame[14]);
    }
    dec.decode(&enc.encode(&frame, 0).unwrap(), 0).unwrap();
    assert!(dec.display() == frame);
    assert_eq!(dec.missing(), 0);
}

#[test]
fn tick_gap_invalidates_previous_but_not_the_initial_anchor() {
    let s = Size::new(65, 131).unwrap();
    let a = noise(s, 19);
    let mut enc = Encoder::new(s, Options::default());
    let mut dec = Decoder::new(s);
    let first = enc.encode(&a, 0).unwrap();
    dec.decode(&first, 0).unwrap();
    let b = noise(s, 20);
    enc.encode(&b, 0).unwrap();
    dec.decode(&enc.encode(&b, 0).unwrap(), 0).unwrap();
    assert_eq!(dec.missing(), s.mask());
    dec.decode(&enc.encode(&a, 0).unwrap(), 0).unwrap();
    assert_eq!(dec.missing(), 0);
    assert!(dec.display() == a);
    assert!(dec.decode(&first, 0).is_err());
}

#[test]
fn unavailable_first_anchor_is_not_black_reference() {
    let s = Size::new(16, 16).unwrap();
    let a = vec![0; s.bytes()];
    let mut e = Encoder::new(s, Options::default());
    let mut d = Decoder::new(s);
    d.decode(&e.encode(&a, 0).unwrap(), 1).unwrap();
    d.decode(&e.encode(&a, 1).unwrap(), 0).unwrap();
    assert_eq!(d.missing(), 1);
    e.abandon_anchor();
    d.decode(&e.encode(&a, s.mask()).unwrap(), 0).unwrap();
    assert_eq!(d.missing(), 0);
}

#[test]
fn feedback_repairs_do_not_read_a_missing_neighbor() {
    let s = Size::new(512, 384).unwrap();
    let mut e = Encoder::new(s, Options::default());
    let mut d = Decoder::new(s);
    let mut a = noise(s, 712);
    d.decode(&e.encode(&a, 0).unwrap(), 0).unwrap();
    a.rotate_left(s.width() * 3 * 11);
    d.decode(&e.encode(&a, 0).unwrap(), 2).unwrap();
    a.rotate_left(s.width() * 3 * 11);
    d.decode(&e.encode(&a, d.missing()).unwrap(), 0).unwrap();
    assert_eq!(d.missing(), 0);
    assert!(d.display() == a);
}

#[test]
fn schedules_are_bit_exact_and_erasures_never_silently_drift() {
    let size = Size::new(329, 385).unwrap();
    let mut serial = Encoder::new(size, Options::default());
    let mut parallel = Encoder::new(
        size,
        Options {
            workers: 4,
            ..Options::default()
        },
    );
    let mut reliable = Decoder::new(size);
    let mut lossy = Decoder::new(size);
    lossy.set_workers(3).unwrap();
    let mut a = noise(size, 199);
    for t in 1..=40 {
        a.rotate_left(3 * size.width() * 7);
        if t % 6 == 0 {
            a[..5000].fill(t as u8);
        }
        let feedback = if t % 4 == 0 { lossy.missing() } else { 0 };
        let encoded = serial.encode(&a, feedback).unwrap();
        assert_eq!(encoded, parallel.encode(&a, feedback).unwrap());
        reliable.decode(&encoded, 0).unwrap();
        assert!(reliable.display() == a);
        let erase = if t % 3 == 2 { 1 << ((t / 3) % 4) } else { 0 };
        lossy.decode(&encoded, erase).unwrap();
        for (i, strip) in a.chunks(STRIP * size.width() * 3).enumerate() {
            if lossy.missing() & (1 << i) == 0 {
                let start = i * STRIP * size.width() * 3;
                assert!(lossy.display()[start..start + strip.len()] == *strip);
            }
        }
    }
}

#[test]
fn tiny_manifest_and_exact_solid_golden_bytes() {
    let s = Size::new(1, 1).unwrap();
    let mut enc = Encoder::new(s, Options::default());
    let mut file = vec![];
    s.write(&mut file).unwrap();
    let first = enc.encode(&[0, 0, 0], 0).unwrap();
    riv_core::write_packet(&mut file, &first).unwrap();
    assert_eq!(
        file,
        [
            0, 1, 0, 1, 0, 0, 0, 19, 0, 0, 0, 1, 1, 0, 0x4a, 0x5f, 0x2c, 0xf7, 4, 0xa0, 0x88, 0xa7,
            0x93, 1, 0, 0, 0
        ]
    );
    let mut bytes = &file[..];
    assert_eq!(Size::read(&mut bytes).unwrap(), s);
    assert_eq!(s.read_packet(&mut bytes).unwrap(), Some(first));
    assert_eq!(s.read_packet(&mut bytes).unwrap(), None);
    assert_eq!(
        enc.encode(&[0, 0, 0], 0).unwrap(),
        [0, 0, 0, 2, 0, 0, 0x51, 0x02, 0xa3, 0xef]
    );
}

#[test]
fn header_dimensions_are_checked_and_bound_to_packets() {
    let size = Size::new(320, 180).unwrap();
    let mut header = Vec::new();
    size.write(&mut header).unwrap();
    assert_eq!(header, [1, 64, 0, 180]);
    for end in 0..header.len() {
        assert!(Size::read(&header[..end]).is_err());
    }
    for invalid in [[0, 0, 0, 1], [0, 1, 9, 1], [16, 1, 0, 1]] {
        assert!(Size::read(&invalid[..]).is_err());
    }
    let packet = Encoder::new(size, Options::default())
        .encode(&vec![0; size.bytes()], 0)
        .unwrap();
    // Same strip mask and solid fill, but a different width.
    let mut decoder = Decoder::new(Size::new(319, 180).unwrap());
    assert!(decoder.decode(&packet, 0).is_err());
    assert_eq!(decoder.tick(), 0);
}

#[test]
fn moved_mask_and_substituted_strip_never_commit() {
    let s = Size::new(16, 256).unwrap();
    let mut e = Encoder::new(s, Options::default());
    let mut d = Decoder::new(s);
    let mut pixels = vec![0; s.bytes()];
    d.decode(&e.encode(&pixels, 0).unwrap(), 0).unwrap();
    pixels[..s.bytes() / 2].fill(255);
    let packet = e.encode(&pixels, 0).unwrap();
    for bit in 0..packet.len() * 8 {
        let mut damaged = packet.clone();
        damaged[bit / 8] ^= 1 << (bit % 8);
        assert!(d.decode(&damaged, 0).is_err());
    }
    let mut bad = packet.clone();
    bad[4] = 2;
    assert!(d.decode(&bad, 0).is_err());
    assert_eq!(d.tick(), 1);
    assert!(d.display().iter().all(|&b| b == 0));
    d.decode(&packet, 0).unwrap();
    pixels[..s.bytes() / 2].fill(33);
    pixels[s.bytes() / 2..].fill(44);
    let mut reordered = e.encode(&pixels, 0).unwrap();
    reordered[10..].rotate_left(9);
    assert!(d.decode(&reordered, 0).is_err());
    assert_eq!(d.tick(), 2);
}

fn packet_with_body(s: Size, t: u32, body: &[u8]) -> Vec<u8> {
    let mut p = t.to_be_bytes().to_vec();
    p.extend([1, 0]);
    let mut h = Vec::new();
    s.write(&mut h).unwrap();
    h.extend(&p);
    p.extend(crc32fast::hash(&h).to_be_bytes());
    p.push(body.len() as u8);
    p.extend([0; 4]);
    p.extend(body);
    p
}

#[test]
fn temporal_syntax_is_checked_even_on_loss() {
    let s = Size::new(10, 4).unwrap();
    let mut d = Decoder::new(s);
    assert!(d.decode(&packet_with_body(s, 2, &[6]), 0).is_err());
    assert_eq!(d.tick(), 0);
}

#[test]
fn parsing_errors_are_transactional() {
    let s = Size::new(5, 130).unwrap();
    let mut enc = Encoder::new(s, Options::default());
    let mut d = Decoder::new(s);
    let frame = noise(s, 21);
    let p = enc.encode(&frame, 0).unwrap();
    for end in 0..p.len() {
        assert!(d.decode(&p[..end], 0).is_err());
    }
    let mut bad = p.clone();
    *bad.last_mut().unwrap() ^= 1;
    assert!(d.decode(&bad, 0).is_err());
    assert!(d.display().iter().all(|&p| p == 0));
    assert_eq!(d.tick(), 0);
    d.decode(&p, 0).unwrap();
    let mut duplicate = p.clone();
    duplicate[3] = 2;
    duplicate.push(0);
    assert!(d.decode(&duplicate, 0).is_err());
    assert_eq!(d.tick(), 1);
    assert!(d.display() == frame);
}

#[test]
fn hostile_lengths_dimensions_and_vectors() {
    assert!(Size::new(0, 10).is_err());
    assert!(Size::new(4097, 1).is_err());
    let size = Size::new(10, 4).unwrap();
    assert!(size.read_packet(&[255u8; 4][..]).is_err());
    let mut d = Decoder::new(size);
    for v in [
        vec![0, 0, 0, 1, 128, 128, 128, 128],
        vec![0, 0, 0, 1, 1, 9],
        packet_with_body(size, 1, &[2, 7]),
        packet_with_body(size, 1, &[2, 88]),
        packet_with_body(size, 1, &[128, 3, 0]),
    ] {
        assert!(d.decode(&v, 0).is_err());
    }
}

#[test]
fn exact_damage_and_bad_velocity_do_not_change_pixels() {
    let size = Size::new(531, 389).unwrap();
    let opts = Options {
        workers: 4,
        refresh: 7,
        ..Default::default()
    };
    let mut encoder = Encoder::new(size, opts);
    let mut decoder = Decoder::new(size);
    let mut rgb = noise(size, 83);
    for i in 0..36 {
        let idx = i % size.strips();
        let dirty = match i % 4 {
            0 => {
                rgb.rotate_left(3 * size.width() * 11);
                size.mask()
            }
            1 => {
                rgb[idx * STRIP * size.width() * 3] ^= 99;
                1 << idx
            }
            2 => 0,
            _ => size.mask(), // conservative over-reporting
        };
        assert!(encoder
            .encode_damage(
                &rgb,
                Damage {
                    strips: size.mask() + 1,
                    dy: 0
                }
            )
            .is_err());
        let packet = encoder
            .encode_damage(
                &rgb,
                Damage {
                    strips: dirty,
                    dy: if i % 8 == 0 { i16::MIN } else { -7 },
                },
            )
            .unwrap();
        decoder.set_workers(i % 8 + 1).unwrap();
        decoder.decode(&packet, 0).unwrap();
        assert_eq!(decoder.tick(), (i + 1) as u32);
        assert!(decoder.display() == rgb && decoder.missing() == 0);
    }
}

#[test]
fn sparse_parallel_scan_and_dense_commit_match_serial_with_partial_repairs() {
    let s = Size::new(801, 941).unwrap();
    let mut serial = Encoder::new(s, Options::default());
    let mut parallel = Encoder::new(
        s,
        Options {
            workers: 4,
            ..Options::default()
        },
    );
    let mut dec = Decoder::new(s);
    dec.set_workers(3).unwrap();
    let mut frame = vec![24; s.bytes()];
    for tick in 0..12 {
        let repair = if tick == 8 { 0b10101 } else { 0 };
        match tick % 6 {
            1 => *frame.last_mut().unwrap() ^= 1,
            2 => frame[3 * s.width() * STRIP] ^= 3,
            3 => frame.fill(65 + tick),
            4 => frame[0] ^= 4,
            _ => {}
        }
        let packet = parallel.encode(&frame, repair).unwrap();
        assert_eq!(packet, serial.encode(&frame, repair).unwrap());
        dec.decode(&packet, 0).unwrap();
        assert_eq!(dec.missing(), 0);
        assert!(dec.display() == frame);
    }
}

#[test]
fn profiled_and_normal_encoders_agree_with_lane_reuse() {
    let size = Size::new(340, 530).unwrap();
    let mut single = Encoder::new(size, Options::default());
    let mut timed = Encoder::new(
        size,
        Options {
            workers: 4,
            ..Options::default()
        },
    );
    let mut decoder = Decoder::new(size);
    decoder.set_workers(4).unwrap();
    let mut rgb = noise(size, 313);
    for t in 0..16 {
        rgb.rotate_left(3 * 340 * 5);
        rgb[..3000].fill(t);
        let (data, timing) = timed.encode_profiled(&rgb, 0).unwrap();
        assert!(timing.active > 0);
        assert_eq!(data, single.encode(&rgb, 0).unwrap());
        let mut bad = data.clone();
        *bad.last_mut().unwrap() ^= 0x40;
        // Corrupt the first destination checksum as well. Deflate tail
        // padding is not necessarily meaningful.
        let vectors = usize::from(data[5] & 15);
        let mut pos = 10 + 4 * vectors;
        while data[pos] & 128 != 0 {
            pos += 1;
        }
        bad[pos + 1] ^= 1;
        assert!(decoder.decode(&bad, 0).is_err());
        assert_eq!(decoder.tick(), t as u32);
        decoder.decode(&data, 0).unwrap();
        assert!(decoder.display() == rgb);
    }
}

#[test]
fn atlas_is_automatic_transactional_and_checks_erased_anchor_strips() {
    let size = Size::new(768, 512).unwrap();
    let anchor = noise(size, 555);
    let mut current = anchor.clone();
    current.rotate_left(9 * size.width() * 3);
    let first = size.bytes() - 9 * size.width() * 3;
    let end = first + size.width() * 3;
    // Introduce literal columns next to a rectangle copied from strip 0.
    current[first..end][..9].fill(30);
    *current.last_mut().unwrap() = 192;

    let mut enc = Encoder::new(size, Options::default());
    let seed = enc.encode(&anchor, 0).unwrap();
    let packet = enc.encode(&current, 0).unwrap();
    let mut prev_only = Encoder::from_seed(
        size,
        Options {
            anchor: false,
            ..Default::default()
        },
        &anchor,
    )
    .unwrap();
    let regular = prev_only.encode(&current, 0).unwrap();
    assert!(packet.len() < regular.len() / 4);

    let workers = Options {
        workers: 4,
        ..Default::default()
    };
    let mut trial = Encoder::from_seed(size, workers, &anchor).unwrap();
    assert!(trial
        .try_encode(&current, None, packet.len() - 1)
        .unwrap()
        .is_none());
    assert_eq!(trial.reference(), Some(anchor.as_slice()));
    assert_eq!(
        trial
            .try_encode(&current, None, packet.len())
            .unwrap()
            .unwrap(),
        packet
    );

    let mut rx = Decoder::from_seed(size, anchor.clone()).unwrap();
    for n in 0..packet.len() {
        assert!(rx.decode(&packet[..n], 0).is_err());
    }
    assert_eq!(rx.tick(), 1);
    assert!(rx.display() == anchor);
    rx.decode(&packet, 0).unwrap();
    assert!(rx.display() == current);
    assert_eq!(rx.motion_reference().unwrap().1, anchor);
    // A new strip can write scratch and then fail its destination CRC.
    // Keep the prior display and damage, but never offer poisoned source
    // pixels for a deferred GPU scroll blit.
    let mut next = current.clone();
    next[0] ^= 111;
    let mut bad = trial.encode(&next, 0).unwrap();
    let mut crc = 10 + (bad[5] & 15) as usize * 4;
    while bad[crc] & 0x80 != 0 {
        crc += 1;
    }
    bad[crc + 1] ^= 1;
    assert!(rx.decode(&bad, 0).is_err());
    assert!(rx.motion_reference().is_none());
    assert!(rx.display() == current);

    let mut damaged = Decoder::new(size);
    damaged.decode(&seed, 1).unwrap();
    damaged.decode(&packet, 0).unwrap();
    assert_ne!(damaged.missing() & 8, 0);
    enc.abandon_anchor();
    let repair = enc.encode(&current, damaged.missing()).unwrap();
    damaged.decode(&repair, 0).unwrap();
    assert_eq!(damaged.missing(), 0);
    assert!(damaged.display() == current);
}

#[test]
fn decoded_damage_reconstructs_the_display_even_with_erasures() {
    let s = Size::new(401, 526).unwrap();
    let mut enc = Encoder::new(
        s,
        Options {
            workers: 4,
            ..Default::default()
        },
    );
    let mut rx = Decoder::new(s);
    rx.set_workers(3).unwrap();
    let mut current = noise(s, 88);
    let mut cache = vec![0; s.bytes()];
    for i in 0..45 {
        match i % 6 {
            0 => current.rotate_left(3 * s.width() * 7),
            1 => current.fill(i as u8),
            2 => (),
            3 => current[3 * (i + 1)] ^= 171,
            4 => *current.last_mut().unwrap() ^= 31,
            _ => current = noise(s, 86 + i as u32),
        }
        let data = enc.encode(&current, rx.missing()).unwrap();
        let last = rx.updated().to_vec();
        assert!(rx.decode(&data[..data.len() - 1], 0).is_err());
        assert_eq!(rx.updated(), last);
        rx.decode(&data, if i % 7 == 3 { 1 << (i % s.strips()) } else { 0 })
            .unwrap();
        let mut bottom = 0;
        for region in rx.updated() {
            assert!(region.top >= bottom && region.top < region.bottom);
            assert!(region.left < region.right && region.right <= s.width());
            bottom = region.bottom;
            for y in region.top..region.bottom {
                let span = 3 * (y * s.width() + region.left)..3 * (y * s.width() + region.right);
                cache[span.clone()].copy_from_slice(&rx.display()[span]);
            }
        }
        assert!(cache == rx.display(), "dirty cache drift at {i}");
        if rx.missing() == 0 {
            assert!(current == cache);
        }
    }
}
