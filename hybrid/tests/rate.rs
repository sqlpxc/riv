use riv_hybrid::{
    rate::{Change, Feedback, RateController},
    Session, Size, Video,
};

fn session(id: u64) -> Session {
    Session::new(id, Size::new(640, 360).unwrap(), 60, Some(Video::Av1)).unwrap()
}

fn feedback(tick: u32, stamp: u64) -> Feedback {
    Feedback {
        tick,
        arrival_us: Some(stamp),
        frames: 0,
        stalled: 0,
    }
}

fn controller() -> RateController {
    RateController::new(session(7), 500, 8000).unwrap()
}

#[test]
fn paced_startup_bridges_a_long_rtt_but_cannot_grow_indefinitely() {
    let mut c = controller();
    let initial = c.window_bytes();
    for tick in 1..=14 {
        assert!(c.admit());
        c.on_sent(tick, 16_666, u64::from(tick - 1) * 16_667)
            .unwrap();
    }
    assert_eq!(c.window_bytes(), 14 * 16_666);
    assert!(!c.admit());
    assert!(!c.on_ack(feedback(15, 0), 225_000).unwrap());
    assert!(!c.admit());
    c.on_ack(feedback(14, 1), 13 * 16_667 + 20_000).unwrap();
    assert_eq!(c.window_bytes(), 3 * 16_666);
    c.path_changed(true);
    assert_eq!(c.window_bytes(), initial);
    c.on_sent(15, 100, 250_000).unwrap();
    c.on_sent(16, 100, 450_000).unwrap();
    assert!(c.window_bytes() > initial);
    c.path_changed(false);
    assert_eq!(c.window_bytes(), initial);
    c.on_ack(feedback(16, 2), 600_000).unwrap();
    assert_eq!(c.window_bytes(), initial);

    // A larger desktop key must not use up the headroom needed to
    // discover that the first ACK is still more than 100 ms away.
    c.on_sent(17, 28_448, 700_000).unwrap();
    assert_eq!(c.window_bytes(), initial);
    for tick in 18..=29 {
        assert!(c.admit());
        c.on_sent(tick, 16_666, 700_000 + u64::from(tick - 17) * 16_667)
            .unwrap();
    }
    assert!(!c.admit());
}

#[test]
fn feedback_is_bounded_and_bound_to_configuration() {
    let s = session(7);
    let ack = Feedback {
        tick: 19,
        frames: 30,
        stalled: 4,
        arrival_us: None,
    };
    let data = ack.encode(s).unwrap();
    assert_eq!(Feedback::decode(s, &data).unwrap(), ack);
    assert!(Feedback::decode(session(1), &data).is_err());
    let different_codec = Session::new(7, s.size(), s.fps(), Some(Video::Hevc)).unwrap();
    assert!(Feedback::decode(different_codec, &data).is_err());
    for n in 0..data.len() {
        assert!(Feedback::decode(s, &data[..n]).is_err());
        let mut corrupt = data;
        corrupt[n] ^= 1;
        assert!(Feedback::decode(s, &corrupt).is_err());
    }
    assert!(feedback(0, 0).encode(s).is_err());
    assert!(feedback(1, u64::MAX).encode(s).is_err());
    let mut invalid = ack;
    invalid.stalled = 31;
    assert!(invalid.encode(s).is_err());
}

#[test]
fn exact_send_ledger_cumulative_credit_and_stale_feedback() {
    let mut c = controller();
    c.on_sent(1, 1000, 1).unwrap();
    c.on_sent(4, 1200, 2).unwrap();
    assert!(c.on_sent(4, 1200, 3).is_err());
    assert!(c.on_sent(5, 0, 3).is_err());
    assert!(c.on_sent(5, 4, 0).is_err());
    assert!(c.on_ack(feedback(1, 0), 1).is_err());
    assert!(!c.on_ack(feedback(2, 10), 100).unwrap()); // HOLD, never sent
    assert!(!c.on_ack(feedback(5, 20), 100).unwrap());
    assert_eq!((c.inflight(), c.inflight_bytes()), (2, 2200));
    assert_eq!(c.oldest_age_us(301), Some(300));
    assert!(c
        .on_feedback(&feedback(4, 20).encode(session(7)).unwrap(), 300)
        .unwrap());
    assert_eq!((c.inflight(), c.inflight_bytes()), (0, 0));
    assert!(!c.on_ack(feedback(4, 20), 301).unwrap());
    assert!(!c.on_ack(feedback(1, 30), 302).unwrap());
}

#[test]
fn blocked_window_and_route_change_do_not_reuse_old_samples() {
    let mut c = controller();
    for tick in 1..=32 {
        c.on_sent(tick, 1, tick.into()).unwrap();
    }
    assert!(!c.admit());
    assert!(c.on_sent(33, 1, 33).is_err());
    c.path_changed(false);
    assert!(c.on_ack(feedback(32, 10_000), 60_000).unwrap());
    assert_eq!(c.queue_us(), None);
    let large = c.window_bytes() + 1;
    c.on_sent(33, large, 61_000).unwrap();
    assert!(!c.can_send(1));
    c.path_changed(true);
    assert_eq!(c.inflight_bytes(), 0);
    assert!(!c.on_ack(feedback(33, 200_000), 300_000).unwrap());
    assert!(c.admit());
    c.on_sent(34, 3000, 301_000).unwrap();
    c.on_ack(feedback(34, 1), 330_000).unwrap();
    assert_eq!(c.queue_us(), Some(0));
}

#[test]
fn reacts_to_forward_pressure_then_recovers_only_under_load() {
    let mut c = controller();
    // Growing receiver-side delay; arbitrary receiver clock origin.
    for i in 0..3u32 {
        let us = 100_000 * u64::from(i);
        c.on_sent(i + 1, 16000, us).unwrap();
        c.on_ack(
            feedback(i + 1, 2_000_000 + us + u64::from(i) * 15000),
            us + 50_000,
        )
        .unwrap();
    }
    assert_eq!(c.last_change(), Change::Drain);
    let low = c.bitrate_kbps();
    assert!((500..8000).contains(&low));
    let budget = c.budget(200, 0);
    assert_eq!(budget.refresh, low as usize * 25);
    for i in 3..40u32 {
        let us = 100_000 * u64::from(i);
        c.on_sent(i + 1, 38, us).unwrap();
        c.on_ack(feedback(i + 1, 2_000_000 + us), us + 40_000)
            .unwrap();
    }
    assert_eq!(c.bitrate_kbps(), low);
    for i in 40..150u32 {
        let us = 100_000 * u64::from(i);
        c.on_sent(i + 1, c.bitrate_kbps() as usize * 12, us)
            .unwrap();
        c.on_ack(feedback(i + 1, 2_000_000 + us), us + 40_000)
            .unwrap();
    }
    assert!(c.bitrate_kbps() > low);
    assert_eq!(c.last_change(), Change::Probe);
}

#[test]
fn forward_timestamps_filter_reverse_delay_and_clock_discontinuities() {
    let mut c = controller();
    for i in 0..50u32 {
        let us = 200_000 * u64::from(i);
        c.on_sent(i + 1, 16_000, us).unwrap();
        let stamp = if i == 20 { u64::MAX - 1 } else { us + 500 };
        c.on_ack(feedback(i + 1, stamp), us + 40_000 + 2000 * u64::from(i))
            .unwrap();
    }
    assert_eq!(c.bitrate_kbps(), 8000);
    assert_eq!(c.queue_us(), Some(0));
    let ack = Feedback {
        tick: 51,
        arrival_us: None,
        frames: 0,
        stalled: 0,
    };
    c.on_sent(51, 12_000, 10_000_000).unwrap();
    c.on_ack(ack, 10_060_000).unwrap();
    assert_eq!(c.queue_us(), Some(0));
}

#[test]
fn stall_reports_are_consumed_once_and_user_cap_is_hard() {
    let mut c = controller();
    assert!(RateController::new(session(1), 0, 1000).is_err());
    assert!(RateController::new(session(1), 2000, 1000).is_err());
    assert!(c.set_ceiling(200).is_err());
    c.set_ceiling(6000).unwrap();
    assert_eq!(c.bitrate_kbps(), 6000);
    assert_eq!(c.last_change(), Change::Ceiling);
    let ack = Feedback {
        tick: 1,
        arrival_us: Some(51),
        frames: 30,
        stalled: 30,
    };
    c.on_sent(1, 1000, 10).unwrap();
    c.on_ack(ack, 40_000).unwrap();
    assert_eq!(c.bitrate_kbps(), 4800);
    assert_eq!(c.last_change(), Change::Loss);
    assert!(!c.on_ack(ack, 41_000).unwrap());
    c.on_sent(2, 1000, 42_000).unwrap();
    c.on_ack(Feedback { tick: 2, ..ack }, 300_000).unwrap();
    assert_eq!(c.bitrate_kbps(), 4800);
    c.set_ceiling(8000).unwrap();
    assert_eq!(c.bitrate_kbps(), 4800);
    assert_eq!(c.budget(200, 200_000).delta, 0);
}

#[test]
fn merged_receipts_are_not_independent_congestion_evidence() {
    let mut c = controller();
    for i in 1..=4 {
        c.on_sent(i, 11000, u64::from(i) * 16667).unwrap();
    }
    for (i, stamp) in [40_000, 90_000, 90_000, 90_000].into_iter().enumerate() {
        c.on_ack(feedback(i as u32 + 1, stamp), 120_000).unwrap();
    }
    assert_eq!(c.inflight(), 0);
    assert_eq!(c.bitrate_kbps(), 8000);
}

// Four more records were already in the pipe when the third completion
// slowed down. Its first byte still arrived on time.
fn slow_completion() -> RateController {
    let mut c = controller();
    for tick in 1..=5 {
        c.on_sent(tick, 16_000, u64::from(tick - 1) * 16_000)
            .unwrap();
    }
    c.on_ack(feedback(1, 1_000_000), 64_000).unwrap();
    c.on_ack(feedback(2, 1_016_000), 80_000).unwrap();
    c.on_sent(6, 16_000, 80_000).unwrap();
    c.on_sent(7, 16_000, 96_000).unwrap();
    assert!(c.admit());
    c.on_ack(feedback(3, 1_032_000), 118_000).unwrap();
    assert_eq!(c.queue_us(), Some(0));
    assert_eq!(c.bitrate_kbps(), 8000);
    assert_eq!(c.inflight_bytes(), 64_000);
    assert!(!c.admit());
    c
}

#[test]
fn slow_reverse_ack_holds_credit_only_until_a_real_receipt() {
    let mut c = slow_completion();
    assert!(!c.on_ack(feedback(3, 1_032_000), 118_001).unwrap());
    assert!(!c.can_send(1));
    c.on_ack(feedback(4, 1_048_000), 119_000).unwrap();
    assert!(c.admit());
    assert_eq!(c.bitrate_kbps(), 8000);

    let mut c = slow_completion();
    c.on_ack(feedback(4, 1), 119_000).unwrap(); // receiver clock reset
    assert!(c.admit());
    let mut c = slow_completion();
    c.path_changed(false);
    assert!(c.admit());
}

#[test]
fn only_a_second_capacity_drop_can_override_drain_cooldown() {
    for service in [32_000, 64_000] {
        let mut c = slow_completion();
        c.on_ack(feedback(4, 1_064_000), 150_000).unwrap();
        assert_eq!(c.bitrate_kbps(), 3600); // 90% of 4 Mbps
        for i in 1..=2 {
            let elapsed = u64::from(i) * service;
            c.on_ack(feedback(4 + i, 1_064_000 + elapsed), 150_000 + elapsed)
                .unwrap();
            if i == 1 {
                assert_eq!(c.bitrate_kbps(), 3600);
            }
        }
        // All these records predate the cut. A growing queue alone is
        // expected; the slower path also delivers only 2 Mbps.
        assert_eq!(
            c.bitrate_kbps(),
            if service == 64_000 { 1800 } else { 3600 }
        );
    }
}

#[test]
fn batched_ack_does_not_hold_credit_and_merge_reserve_expires() {
    let mut c = controller();
    for tick in 1..=6 {
        c.on_sent(tick, 16_000, u64::from(tick - 1) * 16_000)
            .unwrap();
    }
    c.on_ack(feedback(1, 80_000), 80_000).unwrap();
    c.on_ack(feedback(2, 96_000), 96_000).unwrap();
    let normal = c.window_bytes();
    c.on_ack(feedback(4, 128_000), 160_000).unwrap();
    assert_eq!(c.window_bytes(), normal);
    c.on_ack(feedback(5, 128_000), 160_000).unwrap();
    assert!(c.window_bytes() > normal + 32_000);
    c.on_ack(feedback(6, 160_000), 160_000).unwrap();
    c.on_sent(7, 100, 2_200_000).unwrap();
    assert_eq!(c.window_bytes(), normal);
    assert_eq!(c.bitrate_kbps(), 8000);
}

#[test]
fn isolated_forward_and_reverse_jitter_do_not_signal_a_capacity_step() {
    let mut c = controller();
    for i in 0..5u32 {
        c.on_sent(i + 1, 16_666, u64::from(i) * 16_667).unwrap();
    }
    // Both paths stretch by 12 ms on the same record. Arrival spacing
    // alone would suggest a fall to 4.65 Mbps, despite no standing queue.
    let mut now = 0;
    for i in 0..5u32 {
        let sent = u64::from(i) * 16_667;
        let jitter = if i == 2 { 12_000 } else { 0 };
        now = now.max(sent + 110_000 + 2 * jitter);
        c.on_ack(feedback(i + 1, sent + 60_000 + jitter), now)
            .unwrap();
        assert_eq!(c.bitrate_kbps(), 8000);
    }
    assert_eq!(c.queue_us(), Some(0));
}

// 52 ms completed RTT at 60 Hz: four ordinary frames outstanding, five
// whole frames of byte credit. A merged pair can lend more for repairs.
fn train_flight(count: u32, merge: bool, bytes: usize) -> RateController {
    let mut c = controller();
    for i in 0..count {
        if i >= 4 {
            let j = i - 4;
            let sent = u64::from(j) * 16_667;
            let stamp = sent + if merge && j == 1 { 16_667 } else { 0 };
            c.on_ack(feedback(j + 1, stamp + 20_000), sent + 52_000)
                .unwrap();
        }
        assert!(c.admit());
        c.on_sent(i + 1, bytes, u64::from(i) * 16_667).unwrap();
    }
    c
}

#[test]
fn preflight_does_not_strand_an_encoded_frame_or_throttle_sparse_ui() {
    let mut c = train_flight(20, false, 16_666);
    assert_eq!(c.inflight(), 4);
    assert!(!c.admit());
    assert!(c.can_send(16_666));
    c.on_sent(21, 16_666, 340_000).unwrap();
    assert!(!c.can_start());
    assert!(!c.on_ack(feedback(99, 123), 341_000).unwrap());
    assert!(!c.can_start());
    c.on_ack(feedback(19, 320_006), 352_006).unwrap();
    assert!(c.can_start());
    assert_eq!(c.bitrate_kbps(), 8000);
    assert!(train_flight(20, false, 240).admit());
}

#[test]
fn repair_credit_only_temporarily_changes_the_next_encoder_target() {
    let fresh = train_flight(13, true, 16_666);
    assert_eq!(fresh.encoder_kbps(), 8000);
    let mut c = train_flight(30, true, 16_666);
    assert!(c.can_start());
    assert_eq!(c.encoder_kbps(), 8000 * 2 / 3);
    assert_eq!(c.bitrate_kbps(), 8000);
    assert_eq!(c.last_change(), Change::Initial);
    c.on_ack(feedback(27, 453_342), 485_342).unwrap();
    assert_eq!(c.encoder_kbps(), 8000);
    let mut c = train_flight(30, true, 16_666);
    c.path_changed(false);
    assert_eq!(c.encoder_kbps(), 8000);
}

#[test]
fn two_moderately_late_arrivals_are_not_by_themselves_a_new_bottleneck() {
    let mut c = controller();
    for i in 0..4u32 {
        c.on_sent(i + 1, 16_666, u64::from(i) * 16_667).unwrap();
    }
    for (i, jitter) in [0, 11_000, 14_000, 0].into_iter().enumerate() {
        let sent = i as u64 * 16_667;
        c.on_ack(
            feedback(i as u32 + 1, 50_000 + sent + jitter),
            sent + 80_000 + jitter,
        )
        .unwrap();
        assert_eq!(c.bitrate_kbps(), 8000);
    }
}

#[test]
fn a_short_send_interval_cannot_turn_jitter_into_a_fresh_drain() {
    let mut c = controller();
    let sent = [0, 20_000, 30_000, 47_000, 64_000];
    for (i, t) in sent.into_iter().enumerate() {
        c.on_sent(i as u32 + 1, 16_000, t).unwrap();
    }
    for (i, q) in [0, 11_000, 17_000, 22_000, 30_000].into_iter().enumerate() {
        let stamp = sent[i] + q;
        c.on_ack(feedback(i as u32 + 1, 90_000 + stamp), 80_000 + stamp)
            .unwrap();
        if i == 2 {
            assert_eq!(c.bitrate_kbps(), 8000);
        }
    }
    assert!(c.bitrate_kbps() < 8000, "persistent pressure still cuts");
}

#[test]
fn two_consecutive_repair_delays_do_not_look_like_a_slow_link() {
    let mut c = controller();
    for i in 0..3 {
        c.on_sent(i + 1, 16_000, u64::from(i) * 16_667).unwrap();
    }
    // The first repaired picture waited an extra 74 ms. The following
    // first-byte timestamp advances 84 ms but its ACK only advances 23 ms.
    c.on_ack(feedback(1, 0), 80_000).unwrap();
    c.on_ack(feedback(2, 16_667), 171_000).unwrap();
    c.on_ack(feedback(3, 100_667), 194_000).unwrap();
    assert_eq!(c.inflight(), 0);
    assert_eq!(c.bitrate_kbps(), 8000);
}

#[test]
fn clear_paths_keep_capture_cadence_across_desktop_and_game_rates() {
    use std::collections::VecDeque;
    for fps in [24u16, 30, 60, 90, 120, 144, 165, 240] {
        let s = Session::new(101, Size::new(3840, 2160).unwrap(), fps, Some(Video::Av1)).unwrap();
        for kbps in [64u32, 1500, 8000, 60_000] {
            let mut c = RateController::new(s, 64, kbps).unwrap();
            let mut acks = VecDeque::<(u64, Feedback)>::new();
            for slot in 0..4 * u32::from(fps) {
                let us = (u64::from(slot) * 1_000_000).div_ceil(u64::from(fps));
                while acks.front().is_some_and(|&(t, _)| t <= us) {
                    let (t, ack) = acks.pop_front().unwrap();
                    assert!(c.on_ack(ack, t).unwrap());
                }
                assert!(c.admit(), "{fps} Hz, {kbps} kbps at slot {slot}");
                assert_eq!(c.encoder_kbps(), kbps);
                if slot % 31 == 13 {
                    continue; // source HOLD, no receipt
                }
                let nominal = kbps as usize * 125 / usize::from(fps);
                let bytes = nominal * if slot % 2 == 0 { 11 } else { 9 } / 10;
                c.on_sent(slot + 1, bytes, us).unwrap();
                acks.push_back((us + 44_000, feedback(slot + 1, us + 20_000)));
            }
            for (time, ack) in acks {
                assert!(c.on_ack(ack, time).unwrap());
            }
            assert_eq!(c.inflight_bytes(), 0);
        }
    }
}
