//! SDL-free unit tests for `oviora-input`:
//! - `ControllerState` -> `oviora_proto::feedback::ProtocolControllerState` conversion
//! - `oviora_rp::RpEvent` -> controller feedback mapping & intensity scaling
//! - 4-channel DualSense audio endpoint selection (fail closed)
//! - Device selection, preferred device, 1-second enumeration throttle, follow-last-pressed,
//!   and disconnect promotion rules.

use oviora_input::{
    ConsoleEffectIntensity, ControllerState, DeviceSelector, ENUMERATE_INTERVAL_100NS,
    FeedbackEvent, MotionSample, ProtocolControllerState, SessionControllerMapper, SwitchOutcome,
    Touch, buttons, controller_state_to_protocol, feedback_from_rp_event,
    is_dualsense_haptics_endpoint, select_unique_haptics_endpoint,
};
use oviora_proto::feedback::controller_buttons;
use oviora_remoteplay::controller::{
    LightState, format_dualsense_release_triggers, format_dualsense_triggers, format_haptics_quad,
    scale_rumble,
};
use oviora_rp::RpEvent;

// ---------------------------------------------------------------------------
// State -> ProtocolControllerState conversion tests
// ---------------------------------------------------------------------------

#[test]
fn idle_controller_state_maps_to_idle_protocol_state() {
    let state = ControllerState::default();
    let proto = controller_state_to_protocol(&state);
    assert_eq!(proto, ProtocolControllerState::idle());
    assert_eq!(proto.buttons, 0);
    assert_eq!(proto.l2_state, 0);
    assert_eq!(proto.r2_state, 0);
    assert_eq!(proto.left_x, 0);
    assert_eq!(proto.left_y, 0);
    assert_eq!(proto.right_x, 0);
    assert_eq!(proto.right_y, 0);
    assert_eq!(proto.touches[0].id, -1);
    assert_eq!(proto.touches[1].id, -1);
    assert_eq!(proto.accel_y, 1.0);
    assert_eq!(proto.orient_w, 1.0);
}

#[test]
fn all_16_digital_buttons_map_bit_for_bit() {
    let pairs = [
        (buttons::CROSS, controller_buttons::CROSS),
        (buttons::CIRCLE, controller_buttons::MOON),
        (buttons::SQUARE, controller_buttons::BOX),
        (buttons::TRIANGLE, controller_buttons::PYRAMID),
        (buttons::LEFT, controller_buttons::DPAD_LEFT),
        (buttons::RIGHT, controller_buttons::DPAD_RIGHT),
        (buttons::UP, controller_buttons::DPAD_UP),
        (buttons::DOWN, controller_buttons::DPAD_DOWN),
        (buttons::L1, controller_buttons::L1),
        (buttons::R1, controller_buttons::R1),
        (buttons::L3, controller_buttons::L3),
        (buttons::R3, controller_buttons::R3),
        (buttons::OPTIONS, controller_buttons::OPTIONS),
        (buttons::SHARE, controller_buttons::SHARE),
        (buttons::TOUCHPAD, controller_buttons::TOUCHPAD),
        (buttons::PS, controller_buttons::PS),
    ];

    for (src_bit, dst_bit) in pairs {
        let state = ControllerState {
            input_active: true,
            buttons: src_bit,
            ..ControllerState::default()
        };
        let proto = controller_state_to_protocol(&state);
        assert_eq!(proto.buttons, dst_bit, "button bit 0x{src_bit:x}");
    }

    // Combined mask including ignored upper bits (only lower 16 bits map).
    let state = ControllerState {
        input_active: true,
        buttons: buttons::ALL_MASK | 0xffff_0000,
        ..ControllerState::default()
    };
    let proto = controller_state_to_protocol(&state);
    assert_eq!(proto.buttons, 0xffff);
}

#[test]
fn sticks_triggers_and_touches_map_field_by_field() {
    let state = ControllerState {
        input_active: true,
        left_x: -32768,
        left_y: 32767,
        right_x: -1234,
        right_y: 5678,
        l2: 200,
        r2: 255,
        touches: [
            Touch {
                id: 3,
                x: 960,
                y: 540,
            },
            Touch {
                id: -1,
                x: 0,
                y: 0,
            },
        ],
        ..ControllerState::default()
    };

    let proto = controller_state_to_protocol(&state);
    assert_eq!(proto.left_x, -32768);
    assert_eq!(proto.left_y, 32767);
    assert_eq!(proto.right_x, -1234);
    assert_eq!(proto.right_y, 5678);
    assert_eq!(proto.l2_state, 200);
    assert_eq!(proto.r2_state, 255);
    assert_eq!(proto.touches[0].id, 3);
    assert_eq!(proto.touches[0].x, 960);
    assert_eq!(proto.touches[0].y, 540);
    assert_eq!(proto.touches[1].id, -1);
}

#[test]
fn motion_mapping_deduplicates_integrates_and_resets() {
    let mut mapper = SessionControllerMapper::new();

    // First snapshot with two motion samples.
    let mut s1 = ControllerState {
        input_active: true,
        motion_valid: true,
        gyro: [0.5, -0.25, 0.1],
        accel: [0.0, 1.0, 0.0],
        motion_timestamp_us: 1_004_000,
        motion_sample_count: 2,
        ..ControllerState::default()
    };
    s1.motion_samples[0] = MotionSample {
        gyro: [0.5, -0.25, 0.1],
        accel: [0.0, 1.0, 0.0],
        timestamp_us: 1_000_000,
    };
    s1.motion_samples[1] = MotionSample {
        gyro: [0.5, -0.25, 0.1],
        accel: [0.0, 1.0, 0.0],
        timestamp_us: 1_004_000,
    };

    let p1 = mapper.map_state(&s1);
    assert_eq!(p1.gyro_x, 0.5);
    assert_eq!(p1.gyro_y, -0.25);
    assert_eq!(p1.gyro_z, 0.1);
    assert_eq!(p1.accel_y, 1.0);
    let norm = (p1.orient_x * p1.orient_x
        + p1.orient_y * p1.orient_y
        + p1.orient_z * p1.orient_z
        + p1.orient_w * p1.orient_w)
        .sqrt();
    assert!((norm - 1.0).abs() < 0.02, "quaternion norm={norm}");

    // Repeating the identical snapshot must NOT integrate twice.
    let p1_dup = mapper.map_state(&s1);
    assert_eq!(p1, p1_dup);

    // Next sample 4 ms later updates orientation further.
    let s2 = ControllerState {
        input_active: true,
        motion_valid: true,
        gyro: [1.5, 0.0, 0.0],
        accel: [0.0, 1.0, 0.0],
        motion_timestamp_us: 1_008_000,
        ..ControllerState::default()
    };
    let p2 = mapper.map_state(&s2);
    assert_eq!(p2.gyro_x, 1.5);
    assert_ne!(
        (p2.orient_x, p2.orient_y, p2.orient_z, p2.orient_w),
        (p1.orient_x, p1.orient_y, p1.orient_z, p1.orient_w)
    );

    // MotionReset resets deduplication so the next sample re-initializes the tracker.
    mapper.reset_motion();
    let s_after_reset = ControllerState {
        input_active: true,
        motion_valid: true,
        gyro: [0.0, 0.0, 0.0],
        accel: [0.0, 1.0, 0.0],
        motion_timestamp_us: 1_012_000,
        ..ControllerState::default()
    };
    let p_reset = mapper.map_state(&s_after_reset);
    // Single sample after reset keeps initial orientation (identity after -90 deg undo).
    assert!(p_reset.orient_x.abs() < 1e-4);
    assert!((p_reset.orient_w - 1.0).abs() < 1e-4);

    // Invalid motion resets tracker and outputs idle IMU fields.
    let s_no_motion = ControllerState {
        input_active: true,
        motion_valid: false,
        ..ControllerState::default()
    };
    let p_idle = mapper.map_state(&s_no_motion);
    assert_eq!(p_idle.accel_y, 1.0);
    assert_eq!(p_idle.orient_w, 1.0);
}

#[test]
fn motion_mapping_ignores_non_finite_samples() {
    let mut mapper = SessionControllerMapper::new();
    let state = ControllerState {
        input_active: true,
        motion_valid: true,
        gyro: [f32::NAN, 0.0, 0.0],
        accel: [0.0, 1.0, 0.0],
        motion_timestamp_us: 1_000_000,
        ..ControllerState::default()
    };
    let proto = mapper.map_state(&state);
    assert!(proto.gyro_x.is_finite());
    assert!(proto.orient_w.is_finite());
}

// ---------------------------------------------------------------------------
// RpEvent -> Feedback mapping tests
// ---------------------------------------------------------------------------

#[test]
fn rp_event_rumble_maps_and_scales() {
    let ev = RpEvent::Rumble {
        left: 200,
        right: 50,
    };
    let Some(FeedbackEvent::Feedback(fb)) = feedback_from_rp_event(&ev) else {
        panic!("expected Feedback");
    };
    assert!(fb.rumble);
    assert_eq!(fb.left, 200);
    assert_eq!(fb.right, 50);
    assert!(!fb.triggers);
    assert!(!fb.led);
    assert!(!fb.player);

    assert_eq!(scale_rumble(fb.left, 1.0), 200 * 257);
    assert_eq!(scale_rumble(fb.right, 0.0), 0);
    assert_eq!(scale_rumble(1, 0.2), 512); // minimum motor floor
}

#[test]
fn rp_event_trigger_effects_builds_11_byte_blocks_and_47_byte_report() {
    let left_params = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    let right_params = [11, 12, 13, 14, 15, 16, 17, 18, 19, 20];
    let ev = RpEvent::TriggerEffects {
        type_left: 0x21,
        type_right: 0x26,
        left: left_params,
        right: right_params,
    };

    let Some(FeedbackEvent::Feedback(fb)) = feedback_from_rp_event(&ev) else {
        panic!("expected Feedback");
    };
    assert!(fb.triggers);
    assert_eq!(fb.left_trigger[0], 0x21);
    assert_eq!(&fb.left_trigger[1..], &left_params);
    assert_eq!(fb.right_trigger[0], 0x26);
    assert_eq!(&fb.right_trigger[1..], &right_params);

    let report = format_dualsense_triggers(&fb.left_trigger, &fb.right_trigger);
    assert_eq!(report[0], 0x0c);
    assert_eq!(&report[10..21], &fb.right_trigger);
    assert_eq!(&report[21..32], &fb.left_trigger);

    let release = format_dualsense_release_triggers();
    assert_eq!(release[0], 0x0c);
    assert_eq!(release[10], 5);
    assert_eq!(release[21], 5);
}

#[test]
fn rp_event_led_and_player_index_update_light_state() {
    let mut lights = LightState::default();

    let Some(FeedbackEvent::Feedback(fb_led)) = feedback_from_rp_event(&RpEvent::LedColor([10, 20, 255]))
    else {
        panic!("expected LedColor feedback");
    };
    assert!(lights.apply_feedback(&fb_led));
    assert!(lights.have_led);
    assert_eq!(lights.led_color, [10, 20, 255]);
    assert_eq!(lights.sdl_player_index(), None);

    // Console sends 1-based player index -> SDL expects 0-based.
    let Some(FeedbackEvent::Feedback(fb_player)) = feedback_from_rp_event(&RpEvent::PlayerIndex(2))
    else {
        panic!("expected PlayerIndex feedback");
    };
    assert!(lights.apply_feedback(&fb_player));
    assert_eq!(lights.player_index, 2);
    assert_eq!(lights.sdl_player_index(), Some(1));

    // Player index 0 means unset / none in SDL.
    let Some(FeedbackEvent::Feedback(fb_zero)) = feedback_from_rp_event(&RpEvent::PlayerIndex(0))
    else {
        panic!("expected PlayerIndex(0) feedback");
    };
    assert!(lights.apply_feedback(&fb_zero));
    assert_eq!(lights.sdl_player_index(), None);
}

#[test]
fn rp_event_intensity_and_motion_reset_map_correctly() {
    assert_eq!(
        feedback_from_rp_event(&RpEvent::HapticIntensity(0)),
        Some(FeedbackEvent::HapticIntensity(ConsoleEffectIntensity::Off))
    );
    assert_eq!(
        feedback_from_rp_event(&RpEvent::HapticIntensity(1)),
        Some(FeedbackEvent::HapticIntensity(ConsoleEffectIntensity::Strong))
    );
    assert_eq!(
        feedback_from_rp_event(&RpEvent::HapticIntensity(2)),
        Some(FeedbackEvent::HapticIntensity(ConsoleEffectIntensity::Medium))
    );
    assert_eq!(
        feedback_from_rp_event(&RpEvent::HapticIntensity(3)),
        Some(FeedbackEvent::HapticIntensity(ConsoleEffectIntensity::Weak))
    );
    assert_eq!(
        feedback_from_rp_event(&RpEvent::HapticIntensity(99)),
        Some(FeedbackEvent::HapticIntensity(ConsoleEffectIntensity::Strong))
    );

    assert_eq!(ConsoleEffectIntensity::Off.gain(), 0.0);
    assert_eq!(ConsoleEffectIntensity::Weak.gain(), 0.25);
    assert_eq!(ConsoleEffectIntensity::Medium.gain(), 0.5);
    assert_eq!(ConsoleEffectIntensity::Strong.gain(), 1.0);

    assert_eq!(
        feedback_from_rp_event(&RpEvent::TriggerIntensity(0)),
        Some(FeedbackEvent::TriggerIntensity(ConsoleEffectIntensity::Off))
    );
    assert_eq!(
        feedback_from_rp_event(&RpEvent::TriggerIntensity(2)),
        Some(FeedbackEvent::TriggerIntensity(ConsoleEffectIntensity::Medium))
    );

    let Some(FeedbackEvent::Feedback(fb)) = feedback_from_rp_event(&RpEvent::MotionReset) else {
        panic!("expected MotionReset feedback");
    };
    assert!(fb.motion_reset);
}

#[test]
fn rp_event_haptics_validates_alignment_and_cap() {
    // Empty rejected.
    assert_eq!(feedback_from_rp_event(&RpEvent::Haptics(Vec::new())), None);
    // Not a multiple of 4 bytes rejected.
    assert_eq!(feedback_from_rp_event(&RpEvent::Haptics(vec![1, 2])), None);
    assert_eq!(
        feedback_from_rp_event(&RpEvent::Haptics(vec![1, 2, 3, 4, 5, 6])),
        None
    );
    // Exceeds 1200 bytes (600 i16 samples) rejected.
    assert_eq!(
        feedback_from_rp_event(&RpEvent::Haptics(vec![0u8; 1204])),
        None
    );

    // Valid 2 stereo frames (8 bytes LE i16).
    let mut raw = Vec::new();
    for s in [1000i16, -2000, 3000, -4000] {
        raw.extend_from_slice(&s.to_le_bytes());
    }
    let Some(FeedbackEvent::Feedback(fb)) = feedback_from_rp_event(&RpEvent::Haptics(raw)) else {
        panic!("expected valid Haptics feedback");
    };
    assert_eq!(fb.haptics, vec![1000, -2000, 3000, -4000]);

    let quad = format_haptics_quad(&fb.haptics, 0.5);
    assert_eq!(quad, vec![0, 0, 500, -1000, 0, 0, 1500, -2000]);

    // Exact 1200-byte boundary accepted.
    assert!(feedback_from_rp_event(&RpEvent::Haptics(vec![0u8; 1200])).is_some());

    // Non-feedback events return None.
    assert_eq!(feedback_from_rp_event(&RpEvent::Connected), None);
    assert_eq!(
        feedback_from_rp_event(&RpEvent::AudioFormat {
            channels: 2,
            rate: 48_000,
        }),
        None
    );
}

#[test]
fn dualsense_haptics_endpoint_selection_fails_closed() {
    assert!(is_dualsense_haptics_endpoint("Wireless Controller (USB)", 4));
    assert!(is_dualsense_haptics_endpoint("DualSense Wireless Controller", 4));
    assert!(!is_dualsense_haptics_endpoint("Wireless Controller", 2));
    assert!(!is_dualsense_haptics_endpoint("Speakers (Realtek)", 4));

    let single = [
        (1u32, "Speakers (Realtek)", 2),
        (2u32, "Wireless Controller", 4),
    ];
    assert_eq!(select_unique_haptics_endpoint(single, 1), Some(2));
    // More than one gamepad -> fail closed.
    assert_eq!(select_unique_haptics_endpoint(single, 2), None);
    assert_eq!(select_unique_haptics_endpoint(single, 0), None);

    // Two matching 4-channel endpoints -> fail closed.
    let ambiguous = [
        (1u32, "Wireless Controller #1", 4),
        (2u32, "DualSense Edge", 4),
    ];
    assert_eq!(select_unique_haptics_endpoint(ambiguous, 1), None);
}

// ---------------------------------------------------------------------------
// DeviceSelector tests (preferred device, throttle, follow-last-pressed, hotplug)
// ---------------------------------------------------------------------------

#[test]
fn selector_opens_first_available_and_throttles_enumeration() {
    let mut sel: DeviceSelector<u32> = DeviceSelector::new();
    let mut opened_calls = Vec::new();

    let activated = sel.enumerate(1_000, &[10, 20], |id| {
        opened_calls.push(id);
        Some(id * 100)
    });
    assert!(activated);
    assert_eq!(opened_calls, vec![10]);
    assert_eq!(sel.active_id(), Some(10));
    assert!(sel.others().is_empty());
    assert_eq!(sel.enumerate_at(), 1_000 + ENUMERATE_INTERVAL_100NS);

    // Non-follow mode with active pad does not enumerate even after 1 second.
    assert!(!sel.should_enumerate(1_000 + ENUMERATE_INTERVAL_100NS + 1));
}

#[test]
fn selector_respects_preferred_device() {
    let mut sel: DeviceSelector<u32> = DeviceSelector::new();
    sel.set_preferred_device(42);

    // Device 42 not yet present -> nothing opened, throttled for 1 s.
    assert!(!sel.enumerate(5_000, &[10, 20], Some));
    assert_eq!(sel.active_id(), None);
    assert!(!sel.should_enumerate(5_000 + ENUMERATE_INTERVAL_100NS - 1));

    // After 1 s, device 42 appears -> opened.
    let now = 5_000 + ENUMERATE_INTERVAL_100NS;
    assert!(sel.should_enumerate(now));
    assert!(sel.enumerate(now, &[10, 42, 99], Some));
    assert_eq!(sel.active_id(), Some(42));
}

#[test]
fn selector_follow_mode_opens_all_and_switches_on_focused_button_down() {
    let mut sel: DeviceSelector<u32> = DeviceSelector::new();
    sel.set_follow_last_pressed(true);

    // Opens pad 1 as active and pads 2, 3 as others.
    assert!(sel.enumerate(100, &[1, 2, 3], Some));
    assert_eq!(sel.active_id(), Some(1));
    assert_eq!(sel.others().len(), 2);
    assert_eq!(sel.open_count(), 3);

    // Unfocused button down does NOT switch.
    assert_eq!(sel.on_button_down(2, false), SwitchOutcome::Unchanged);
    assert_eq!(sel.active_id(), Some(1));

    // Active pad button down does NOT switch.
    assert_eq!(sel.on_button_down(1, true), SwitchOutcome::Unchanged);

    // Unknown pad button down does NOT switch.
    assert_eq!(sel.on_button_down(99, true), SwitchOutcome::Unchanged);

    // Focused button down on pad 2 switches active to 2 and moves 1 to the back of others.
    assert_eq!(
        sel.on_button_down(2, true),
        SwitchOutcome::Switched {
            previous_id: 1,
            new_id: 2,
        }
    );
    assert_eq!(sel.active_id(), Some(2));
    assert_eq!(sel.others().last().map(|s| s.id), Some(1));

    // Follow mode keeps enumerating after 1 s (e.g. virtual pad 4 joins later), without re-opening 1..3.
    let mut new_opens = Vec::new();
    let later = 100 + ENUMERATE_INTERVAL_100NS;
    assert!(sel.should_enumerate(later));
    assert!(!sel.enumerate(later, &[1, 2, 3, 4], |id| {
        new_opens.push(id);
        Some(id)
    }));
    assert_eq!(new_opens, vec![4]);
    assert_eq!(sel.open_count(), 4);

    // Turning follow mode off returns all secondary pads to be closed and resets enumerate_at.
    let closed = sel.set_follow_last_pressed(false);
    assert_eq!(closed.len(), 3);
    assert_eq!(sel.active_id(), Some(2));
    assert!(sel.others().is_empty());
    assert_eq!(sel.enumerate_at(), 0);
}

#[test]
fn selector_reconcile_evicts_disconnected_and_promotes_in_follow_mode() {
    let mut sel: DeviceSelector<u32> = DeviceSelector::new();
    sel.set_follow_last_pressed(true);
    sel.enumerate(100, &[1, 2, 3], Some);

    // Pads 1 (active) and 2 (first other) disconnect; pad 3 stays connected -> promoted to active.
    let outcome = sel.reconcile_connected(|&h| h == 3);
    assert_eq!(outcome.deactivated_active.as_ref().map(|s| s.id), Some(1));
    assert_eq!(outcome.closed_others.len(), 1);
    assert_eq!(outcome.closed_others[0].id, 2);
    assert!(outcome.promoted_new_active);
    assert_eq!(sel.active_id(), Some(3));
    assert!(sel.others().is_empty());
    assert_eq!(sel.enumerate_at(), 0);
}

#[test]
fn selector_drain_for_stop_clears_everything() {
    let mut sel: DeviceSelector<u32> = DeviceSelector::new();
    sel.set_follow_last_pressed(true);
    sel.enumerate(100, &[1, 2], Some);

    let (others, active) = sel.drain_for_stop();
    assert_eq!(others.len(), 1);
    assert_eq!(active.as_ref().map(|s| s.id), Some(1));
    assert_eq!(sel.active_id(), None);
    assert!(sel.others().is_empty());
    assert!(!sel.follow_last_pressed());
    assert_eq!(sel.enumerate_at(), 0);
}
