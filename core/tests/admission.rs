use riv_core::{column_seed, Damage, Decoder, Encoder, Options, Size};

#[test]
fn budget_counts_only_appended_bytes_and_rejection_preserves_the_prefix() {
    let size = Size::new(119, 270).unwrap();
    let options = Options {
        workers: 3,
        level: 0,
        gradient: false,
        palette: false,
        ..Default::default()
    };
    let mut rgb: Vec<_> = (0..size.bytes()).map(|x| x as u8).collect();
    let mut control = Encoder::new(size, options);
    let mut tx = Encoder::new(size, options);
    let mut out = vec![42; 9];
    let mut packet = Vec::new();
    for mask in [size.mask(), 0, 4, 1] {
        if mask == 4 {
            *rgb.last_mut().unwrap() ^= 1;
        } else if mask == 1 {
            rgb[0] ^= 1;
        }
        control.encode_into(&rgb, 0, &mut packet).unwrap();
        let damage = tx.compare(&rgb).unwrap();
        assert_eq!(damage.strips, mask);
        assert!(!tx
            .try_encode_into(&rgb, Some(damage), packet.len() - 1, &mut out)
            .unwrap());
        assert!(tx
            .try_encode_into(&rgb[1..], None, packet.len(), &mut out)
            .is_err());
        assert_eq!(out, [42; 9]);
        assert!(tx
            .try_encode_into(&rgb, Some(damage), packet.len(), &mut out)
            .unwrap());
        assert_eq!(out[..9], [42; 9]);
        assert!(out[9..] == packet);
        out.truncate(9);
    }
}

#[test]
fn rejecting_any_length_never_publishes_pixels_or_search_state() {
    let size = Size::new(512, 650).unwrap();
    let make = |shift: usize| {
        (0..size.bytes())
            .map(|i| {
                let p = i + shift * 512 * 3;
                (((p * 39) ^ (p >> 9) ^ (p >> 15)) % 223) as u8
            })
            .collect::<Vec<_>>()
    };
    let base = make(0);
    let rejected = make(23);
    let next = make(9);
    for workers in [1, 4] {
        let options = Options {
            workers,
            ..Default::default()
        };
        let mut control = Encoder::new(size, options);
        let key = control.encode(&base, 0).unwrap();
        let expected = control.encode(&next, 0).unwrap();
        let mut tx = Encoder::new(size, options);
        assert!(tx.try_encode(&base, None, key.len() - 1).unwrap().is_none());
        assert!(tx.reference().is_none());
        assert_eq!(tx.try_encode(&base, None, key.len()).unwrap().unwrap(), key);
        let damage = Damage {
            strips: size.mask(),
            dy: 23,
        };
        for budget in [0, 9, 64, 220] {
            assert!(tx
                .try_encode(&rejected, Some(damage), budget)
                .unwrap()
                .is_none());
            assert_eq!(tx.reference().unwrap(), base);
        }
        assert!(tx
            .try_encode(&next, None, expected.len() - 1)
            .unwrap()
            .is_none());
        let got = tx.try_encode(&next, None, expected.len()).unwrap().unwrap();
        assert_eq!(got, expected);
        let mut rx = Decoder::from_seed(size, base.clone()).unwrap();
        rx.decode(&got, 0).unwrap();
        assert_eq!(rx.display(), next);
        assert_eq!(rx.tick(), 2);
    }
}

#[test]
fn independent_seed_supports_anchor_and_clipped_last_strip() {
    let s = Size::new(19, 129).unwrap();
    assert!(Decoder::from_seed(s, vec![]).is_err());
    assert!(Encoder::from_seed(s, Options::default(), &[1]).is_err());
    let key = vec![17; s.bytes()];
    let mut enc = Encoder::from_seed(s, Options::default(), &key).unwrap();
    let mut dec = Decoder::from_seed(s, key.clone()).unwrap();
    let mut image = key.clone();
    *image.last_mut().unwrap() ^= 9;
    for source in [&image, &key] {
        let packet = enc
            .try_encode(source, Some(Damage { strips: 2, dy: 0 }), 500)
            .unwrap()
            .unwrap();
        dec.decode(&packet, 0).unwrap();
        assert_eq!(dec.display(), source);
        assert_eq!(dec.missing(), 0);
    }
}

#[test]
fn seed_handles_literal_colors_outside_palette_and_rejects_dense_noise() {
    let s = Size::new(512, 192).unwrap();
    // More than 4336 colors, but the same set of columns in every band.
    let rgb = (0..s.bytes() / 3)
        .flat_map(|i| {
            let id = (i % (512 * 24)) as u16;
            [id as u8, (id >> 8) as u8, 221]
        })
        .collect::<Vec<_>>();
    let bytes = column_seed::encode(s, &rgb, 100_000).unwrap().unwrap();
    assert_eq!(column_seed::decode(s, &bytes).unwrap(), rgb);
    let s = Size::new(512, 480).unwrap();
    let dense = (0..s.bytes() / 3)
        .flat_map(|i| [i as u8, (i >> 8) as u8, (i >> 16) as u8])
        .collect::<Vec<_>>();
    assert!(column_seed::encode(s, &dense, 100_000).unwrap().is_none());
    assert!(column_seed::encode(s, &dense[..10], 100_000).is_err());
}
