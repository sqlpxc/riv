use riv_hybrid::{
    AccessUnit, Budget, Mode, Region, Sender, Session, Size, SurfaceReceiver, Video, VideoEncoder,
};
use std::io;

struct Encoder;
impl VideoEncoder for Encoder {
    fn encode(&mut self, rgb: &[u8], key: bool) -> io::Result<AccessUnit> {
        Ok(AccessUnit {
            key,
            bytes: vec![rgb[0]],
        })
    }
}

#[test]
fn leases_survive_decode_errors_and_stale_screen_caches_get_full_uploads() {
    // Deliberately not Clone: the host owns the lifetime of decoded surfaces.
    struct Lease(u8);
    let size = Size::new(640, 360).unwrap();
    let s = Session::new(71, size, 60, Some(Video::Av1)).unwrap();
    let mut tx = Sender::new(s);
    let mut rx = SurfaceReceiver::<Lease>::new(s);
    let room = Budget::from_link(8000, 60, 200, 0);
    let mut rgb: Vec<_> = (0..size.height())
        .flat_map(|y| vec![y as u8; size.width() * 3])
        .collect();
    let decode = |bytes: &[u8], _: bool| Ok((size, Lease(bytes[0])));
    let first = tx.submit(&rgb, room, &mut Encoder).unwrap().packet.unwrap();
    rx.apply_with(&first, decode).unwrap();
    let first = rx.screen_update(None).unwrap();
    assert_eq!(first.regions, [Region::full(size)]);
    let cached = first.id;
    assert!(rx.screen_update(Some(cached)).unwrap().regions.is_empty());
    for i in 1..=4 {
        let video: Vec<_> = (0..size.bytes()).map(|n| (n + i) as u8).collect();
        let d = tx.submit(&video, room, &mut Encoder).unwrap();
        assert_eq!(d.mode, Mode::Video(Video::Av1));
        let packet = d.packet.unwrap();
        match i {
            1 | 2 => {
                rx.apply_with(&packet, decode).unwrap();
                assert_eq!(rx.video().unwrap().0, i as u8);
            }
            3 => {
                // A bad surface invalidates the video chain, not the display.
                assert!(rx
                    .apply_with(&packet, |_, _| Ok((Size::new(642, 360)?, Lease(9))))
                    .is_err());
                assert_eq!(rx.video().unwrap().0, 2);
            }
            _ => assert!(rx
                .apply_with(&packet, |_, _| panic!("bad video base"))
                .is_err()),
        }
        assert!(rx.screen_update(Some(cached)).is_none());
    }
    rgb[57] ^= 1;
    let cut = tx.submit(&rgb, room, &mut Encoder).unwrap();
    assert_eq!(cut.mode, Mode::Screen);
    rx.apply_with(&cut.packet.unwrap(), decode).unwrap();
    assert!(rx.video().is_none());
    let update = rx.screen_update(Some(cached)).unwrap();
    assert!(update.rgb == rgb);
    assert_eq!(update.regions.len(), 1);
    assert!(update.regions[0].pixels() <= 3);
    let current = update.id;
    *rgb.last_mut().unwrap() ^= 1;
    let next = tx.submit(&rgb, room, &mut Encoder).unwrap().packet.unwrap();
    rx.apply_with(&next, decode).unwrap();
    assert_eq!(
        rx.screen_update(Some(cached)).unwrap().regions,
        [Region::full(size)]
    );
    let dirty = rx.screen_update(Some(current)).unwrap();
    assert_eq!(dirty.regions[0].right, size.width());
    assert_eq!(dirty.regions[0].bottom, size.height());
    assert!(dirty.regions[0].pixels() <= 3);
    let mut corrupt = next;
    corrupt[9] ^= 42;
    assert!(rx.apply_with(&corrupt, decode).is_err());
    assert!(rx.screen_update(Some(current)).unwrap().rgb == rgb);
}
