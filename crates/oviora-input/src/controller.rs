//! SDL3 gamepad input and DualSense feedback/haptics backend.
//!
//! Direct port of `src/remoteplay/ControllerInput.cpp` (+ `.h`), delegating all pure mapping,
//! touchpad edge queueing, IMU calibration, gyro aim, and DualSense report formatting to
//! `oviora_remoteplay::controller`, and device selection rules to [`crate::selection::DeviceSelector`].

use std::ffi::c_int;
use std::ptr::{self, NonNull};
use std::time::Instant;

use oviora_proto::feedback::ProtocolControllerState;
use oviora_remoteplay::controller::{
    CalibrationEvent, GamepadButton, GyroAimMode, LightState, MotionProcessor, SensorKind,
    TouchpadEvent, TouchpadEventKind, TouchpadTracker, TouchpadUpdate, apply_gyro_aim,
    buttons_mask, format_dualsense_release_triggers, format_dualsense_triggers,
    format_haptics_quad, normalize_trigger, scale_rumble,
};
use oviora_remoteplay::types::{ControllerFeedback, ControllerState, HostTime};
use oviora_rp::RpEvent;

use crate::convert::{
    ConsoleEffectIntensity, FeedbackEvent, LogFn, LogLevel, SessionControllerMapper,
    feedback_from_rp_event, select_unique_haptics_endpoint,
};
use crate::sdl_ffi::{self as sdl, SdlAudioSpec, SdlAudioStream, SdlEvent, SdlGamepad};
use crate::selection::{DeviceSelector, SwitchOutcome};

/// Static button mapping table matching `ControllerInput.cpp:130-138`.
const SDL_BUTTON_MAP: [(sdl::SdlGamepadButton, GamepadButton); 16] = [
    (sdl::SDL_GAMEPAD_BUTTON_SOUTH, GamepadButton::South),
    (sdl::SDL_GAMEPAD_BUTTON_EAST, GamepadButton::East),
    (sdl::SDL_GAMEPAD_BUTTON_WEST, GamepadButton::West),
    (sdl::SDL_GAMEPAD_BUTTON_NORTH, GamepadButton::North),
    (sdl::SDL_GAMEPAD_BUTTON_DPAD_LEFT, GamepadButton::DpadLeft),
    (sdl::SDL_GAMEPAD_BUTTON_DPAD_RIGHT, GamepadButton::DpadRight),
    (sdl::SDL_GAMEPAD_BUTTON_DPAD_UP, GamepadButton::DpadUp),
    (sdl::SDL_GAMEPAD_BUTTON_DPAD_DOWN, GamepadButton::DpadDown),
    (
        sdl::SDL_GAMEPAD_BUTTON_LEFT_SHOULDER,
        GamepadButton::LeftShoulder,
    ),
    (
        sdl::SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER,
        GamepadButton::RightShoulder,
    ),
    (
        sdl::SDL_GAMEPAD_BUTTON_LEFT_STICK,
        GamepadButton::LeftStick,
    ),
    (
        sdl::SDL_GAMEPAD_BUTTON_RIGHT_STICK,
        GamepadButton::RightStick,
    ),
    (sdl::SDL_GAMEPAD_BUTTON_START, GamepadButton::Start),
    (sdl::SDL_GAMEPAD_BUTTON_BACK, GamepadButton::Back),
    (sdl::SDL_GAMEPAD_BUTTON_GUIDE, GamepadButton::Guide),
    (sdl::SDL_GAMEPAD_BUTTON_TOUCHPAD, GamepadButton::Touchpad),
];

/// Summary of an attached SDL gamepad returned by [`ControllerInput::list_gamepads`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GamepadInfo {
    pub id: u32,
    pub name: String,
    pub is_ps5: bool,
}

/// Active controller capability and battery snapshot (`ControllerInput::Capabilities`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub connected: bool,
    pub gyro: bool,
    pub accel: bool,
    pub touch: bool,
    pub triggers: bool,
    pub haptics: bool,
    pub calibrating: bool,
    pub name: String,
    /// Battery percentage (`0..=100`), or `-1` when unknown or wired without a battery.
    pub battery: i32,
    /// True when plugged in and actively charging.
    pub charging: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            connected: false,
            gyro: false,
            accel: false,
            touch: false,
            triggers: false,
            haptics: false,
            calibrating: false,
            name: String::new(),
            battery: -1,
            charging: false,
        }
    }
}

/// SDL3 gamepad reader and DualSense feedback/haptics controller.
///
/// Mirrors `oviora::remoteplay::ControllerInput`. Not `Send`/`Sync`: keep all SDL calls on the
/// thread that owns the controller loop (the UI thread or a dedicated input thread).
pub struct ControllerInput {
    selector: DeviceSelector<NonNull<SdlGamepad>>,
    initialized: bool,
    legacy_pads: bool,
    gyro_aim_mode: GyroAimMode,
    gyro_aim_sens: f32,
    lights: LightState,
    touchpad: TouchpadTracker,
    motion: MotionProcessor,
    mapper: SessionControllerMapper,
    gyro: bool,
    accel: bool,
    effects_active: bool,
    audio_initialized: bool,
    haptic_attempted: bool,
    haptic_stream: Option<NonNull<SdlAudioStream>>,
    rumble_scale: f32,
    haptic_scale: f32,
    console_haptic_intensity: ConsoleEffectIntensity,
    console_trigger_intensity: ConsoleEffectIntensity,
    clock_epoch: Instant,
    logger: Option<LogFn>,
}

impl Default for ControllerInput {
    fn default() -> Self {
        Self::new()
    }
}

impl ControllerInput {
    pub fn new() -> Self {
        Self {
            selector: DeviceSelector::new(),
            initialized: false,
            legacy_pads: false,
            gyro_aim_mode: GyroAimMode::Off,
            gyro_aim_sens: 1.0,
            lights: LightState::default(),
            touchpad: TouchpadTracker::new(),
            motion: MotionProcessor::default(),
            mapper: SessionControllerMapper::new(),
            gyro: false,
            accel: false,
            effects_active: false,
            audio_initialized: false,
            haptic_attempted: false,
            haptic_stream: None,
            rumble_scale: 1.0,
            haptic_scale: 1.0,
            console_haptic_intensity: ConsoleEffectIntensity::Strong,
            console_trigger_intensity: ConsoleEffectIntensity::Strong,
            clock_epoch: Instant::now(),
            logger: None,
        }
    }

    /// Installs an optional diagnostic logger receiving `(level, tag, message)`.
    pub fn set_logger(&mut self, logger: Option<LogFn>) {
        self.logger = logger;
    }

    fn log(&self, level: LogLevel, tag: &'static str, msg: &str) {
        if let Some(f) = self.logger {
            f(level, tag, msg);
        }
    }

    /// Returns monotonic time in 100 ns units, offset above 0 so `0` remains the sentinel for
    /// "uninitialized timestamp" (matching `CalibrationStart == 0` / `enumerateAt == 0`).
    fn monotonic_100ns(&self) -> HostTime {
        let elapsed_100ns = (self.clock_epoch.elapsed().as_nanos() / 100) as i64;
        elapsed_100ns.saturating_add(1)
    }

    /// Enables or disables SDL's DirectInput backend for legacy generic pads (takes effect on the
    /// next [`Self::warm_up`]). Off by default (~8 ms startup vs ~1.3 s DirectInput scan).
    pub fn set_legacy_pads(&mut self, on: bool) {
        self.legacy_pads = on;
    }

    /// Initializes SDL's gamepad subsystem once and configures HIDAPI/background hints
    /// (`ControllerInput::warmUp`).
    pub fn warm_up(&mut self) -> bool {
        if self.initialized {
            return true;
        }
        let dinput = if self.legacy_pads { c"1" } else { c"0" };
        // SAFETY: All hint names and values are valid NUL-terminated static C strings.
        unsafe {
            // No SDL window is created; the caller's explicit focus gate is authoritative.
            sdl::SDL_SetHint(sdl::SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS.as_ptr(), c"1".as_ptr());
            sdl::SDL_SetHint(sdl::SDL_HINT_JOYSTICK_DIRECTINPUT.as_ptr(), dinput.as_ptr());
            // Keep SDL's HIDAPI DualSense driver and player LEDs enabled.
            sdl::SDL_SetHint(sdl::SDL_HINT_JOYSTICK_HIDAPI.as_ptr(), c"1".as_ptr());
            sdl::SDL_SetHint(sdl::SDL_HINT_JOYSTICK_HIDAPI_PS5.as_ptr(), c"1".as_ptr());
            sdl::SDL_SetHint(
                sdl::SDL_HINT_JOYSTICK_HIDAPI_PS5_PLAYER_LED.as_ptr(),
                c"1".as_ptr(),
            );
            self.initialized = sdl::SDL_InitSubSystem(sdl::SDL_INIT_GAMEPAD);
        }
        self.initialized
    }

    /// Sets the preferred SDL joystick instance ID (`0` = first available) and warms up SDL
    /// (`ControllerInput::start`).
    pub fn start(&mut self, preferred_device: u32) -> bool {
        self.selector.set_preferred_device(preferred_device);
        self.warm_up()
    }

    /// Closes all open pads, stops effects and haptics, and disables follow mode while keeping
    /// the SDL gamepad subsystem alive (`ControllerInput::stop`).
    pub fn stop(&mut self) {
        self.release_effects();
        if let Some(stream) = self.haptic_stream.take() {
            // SAFETY: `stream` was returned by SDL_OpenAudioDeviceStream and is owned here.
            unsafe { sdl::SDL_DestroyAudioStream(stream.as_ptr()) };
        }
        if self.audio_initialized {
            // SAFETY: Matches our SDL_InitSubSystem(SDL_INIT_AUDIO).
            unsafe { sdl::SDL_QuitSubSystem(sdl::SDL_INIT_AUDIO) };
            self.audio_initialized = false;
        }
        self.haptic_attempted = false;
        self.touchpad.clear();
        self.motion.set_sensors(false, false);
        self.mapper.reset_motion();
        self.gyro = false;
        self.accel = false;
        self.console_haptic_intensity = ConsoleEffectIntensity::Strong;
        self.console_trigger_intensity = ConsoleEffectIntensity::Strong;

        let (others, active) = self.selector.drain_for_stop();
        for slot in others {
            // SAFETY: Each handle in `selector` was opened with SDL_OpenGamepad and is closed once.
            unsafe { sdl::SDL_CloseGamepad(slot.handle.as_ptr()) };
        }
        if let Some(slot) = active {
            // SAFETY: Active handle was opened with SDL_OpenGamepad and is closed once.
            unsafe { sdl::SDL_CloseGamepad(slot.handle.as_ptr()) };
        }
    }

    /// Shuts down the SDL gamepad subsystem (`ControllerInput::shutdown`).
    pub fn shutdown(&mut self) {
        if self.initialized {
            // SAFETY: Matches our SDL_InitSubSystem(SDL_INIT_GAMEPAD).
            unsafe { sdl::SDL_QuitSubSystem(sdl::SDL_INIT_GAMEPAD) };
            self.initialized = false;
        }
    }

    /// Enables or disables "follow last pressed" mode (`ControllerInput::setFollowLastPressed`).
    pub fn set_follow_last_pressed(&mut self, on: bool) {
        let closed = self.selector.set_follow_last_pressed(on);
        for slot in closed {
            // SAFETY: Closed secondary handles are owned exclusively by `selector`.
            unsafe { sdl::SDL_CloseGamepad(slot.handle.as_ptr()) };
        }
    }

    /// Configures user rumble multiplier (`0.0` off .. `5.0`) and DualSense haptics gain (`1.0` default).
    pub fn set_feedback_scale(&mut self, rumble: f32, haptics: f32) {
        self.rumble_scale = rumble;
        self.haptic_scale = haptics;
    }

    /// Configures gyro-to-right-stick aim mode and sensitivity (`0.2..=4.0`, `1.0` default).
    pub fn set_gyro_aim(&mut self, mode: GyroAimMode, sensitivity: f32) {
        self.gyro_aim_mode = mode;
        self.gyro_aim_sens = sensitivity;
    }

    pub fn connected(&self) -> bool {
        self.selector.active().is_some()
    }

    pub fn active_device_id(&self) -> Option<u32> {
        self.selector.active_id()
    }

    pub const fn console_haptic_intensity(&self) -> ConsoleEffectIntensity {
        self.console_haptic_intensity
    }

    pub const fn console_trigger_intensity(&self) -> ConsoleEffectIntensity {
        self.console_trigger_intensity
    }

    /// Resets the internal Madgwick orientation deduplication stamp (called on `MotionReset`).
    pub fn reset_motion(&mut self) {
        self.mapper.reset_motion();
    }

    /// Converts a polled [`ControllerState`] (optionally modified by UI/keyboard/remapping) into
    /// [`ProtocolControllerState`] using the persistent Madgwick orientation tracker.
    pub fn map_to_protocol(&mut self, state: &ControllerState) -> ProtocolControllerState {
        self.mapper.map_state(state)
    }

    /// Lists all currently attached SDL gamepads without changing open handles.
    pub fn list_gamepads(&mut self) -> Vec<GamepadInfo> {
        if !self.warm_up() {
            return Vec::new();
        }
        // SAFETY: SDL gamepad subsystem is initialized.
        unsafe {
            sdl::SDL_PumpEvents();
            sdl::SDL_UpdateGamepads();
        }
        let ids = enumerate_sdl_gamepad_ids();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            // SAFETY: `id` was just returned by SDL_GetGamepads.
            let (name, is_ps5) = unsafe {
                let n = sdl::cstr_to_string(sdl::SDL_GetGamepadNameForID(id));
                let ps5 = sdl::SDL_GetGamepadTypeForID(id) == sdl::SDL_GAMEPAD_TYPE_PS5;
                (n, ps5)
            };
            out.push(GamepadInfo {
                id,
                name: if name.is_empty() { "?".to_owned() } else { name },
                is_ps5,
            });
        }
        out
    }

    /// Polls SDL events and reads the active controller state (`ControllerInput::poll`).
    pub fn poll(&mut self, focused: bool) -> ControllerState {
        let mut state = ControllerState::default();
        if !self.initialized {
            return state;
        }

        // SAFETY: SDL gamepad subsystem is initialized; drain input events each tick.
        unsafe {
            sdl::SDL_PumpEvents();
            sdl::SDL_UpdateGamepads();
        }

        // 1. Evict disconnected pads and promote a secondary pad in follow mode.
        let reconciled = self.selector.reconcile_connected(|pad| {
            // SAFETY: Handle is an open SDL_Gamepad.
            unsafe { sdl::SDL_GamepadConnected(pad.as_ptr()) }
        });
        if let Some(old_active) = reconciled.deactivated_active {
            self.deactivate_pad(old_active.handle.as_ptr());
            // SAFETY: Handle was removed from `selector` and is closed once.
            unsafe { sdl::SDL_CloseGamepad(old_active.handle.as_ptr()) };
        }
        for old_other in reconciled.closed_others {
            // SAFETY: Handle was removed from `selector` and is closed once.
            unsafe { sdl::SDL_CloseGamepad(old_other.handle.as_ptr()) };
        }
        if reconciled.promoted_new_active
            && let Some(active) = self.selector.active()
        {
            let pad = active.handle.as_ptr();
            self.activate_pad(pad);
        }

        // 2. Enumerate new pads (at most once per second unless invalidated).
        let now = self.monotonic_100ns();
        if self.selector.should_enumerate(now) {
            let ids = enumerate_sdl_gamepad_ids();
            let activated = self.selector.enumerate(now, &ids, |id| {
                // SAFETY: `id` was returned by SDL_GetGamepads.
                let ptr = unsafe { sdl::SDL_OpenGamepad(id) };
                NonNull::new(ptr)
            });
            if activated && let Some(active) = self.selector.active() {
                let pad = active.handle.as_ptr();
                self.activate_pad(pad);
            }
        }

        // 3. Check 10-second stationary gyro calibration timeout.
        if self.selector.active().is_some()
            && self.motion.check_calibration_timeout(now, focused) == CalibrationEvent::TimedOut
        {
            self.log(
                LogLevel::Warn,
                "remoteplay-input",
                "Calibration timed out; prior bias retained",
            );
        }

        // 4. Drain SDL event queue (follow-last-pressed switches, touchpad edges, IMU updates).
        let mut event = SdlEvent::zeroed();
        // SAFETY: `event` is properly aligned and 128 bytes as required by SDL_PollEvent.
        while unsafe { sdl::SDL_PollEvent(&mut event) } {
            // SAFETY: `type_` is the shared leading u32 discriminant of SDL_Event.
            let ev_type = unsafe { event.type_ };
            match ev_type {
                sdl::SDL_EVENT_GAMEPAD_ADDED | sdl::SDL_EVENT_GAMEPAD_REMOVED => {
                    self.selector.invalidate_enumeration();
                }
                sdl::SDL_EVENT_GAMEPAD_BUTTON_DOWN => {
                    // SAFETY: Discriminant is SDL_EVENT_GAMEPAD_BUTTON_DOWN.
                    let gbutton = unsafe { event.gbutton };
                    if let SwitchOutcome::Switched { .. } =
                        self.selector.on_button_down(gbutton.which, focused)
                    {
                        if let Some(prev) = self.selector.others().last() {
                            let prev_ptr = prev.handle.as_ptr();
                            self.deactivate_pad(prev_ptr);
                        }
                        if let Some(next) = self.selector.active() {
                            let next_ptr = next.handle.as_ptr();
                            self.activate_pad(next_ptr);
                        }
                    }
                }
                sdl::SDL_EVENT_GAMEPAD_TOUCHPAD_DOWN
                | sdl::SDL_EVENT_GAMEPAD_TOUCHPAD_UP
                | sdl::SDL_EVENT_GAMEPAD_TOUCHPAD_MOTION => {
                    if !focused {
                        continue;
                    }
                    let Some(active_id) = self.selector.active_id() else {
                        continue;
                    };
                    // SAFETY: Discriminant is one of the SDL_GamepadTouchpadEvent types.
                    let touch = unsafe { event.gtouchpad };
                    if touch.which != active_id {
                        continue;
                    }
                    let kind = match ev_type {
                        sdl::SDL_EVENT_GAMEPAD_TOUCHPAD_DOWN => TouchpadEventKind::Down,
                        sdl::SDL_EVENT_GAMEPAD_TOUCHPAD_UP => TouchpadEventKind::Up,
                        _ => TouchpadEventKind::Motion,
                    };
                    let update = self.touchpad.push_event(TouchpadEvent {
                        kind,
                        touchpad: touch.touchpad,
                        finger: touch.finger,
                        x: touch.x,
                        y: touch.y,
                    });
                    if update == TouchpadUpdate::QueueOverflowReleased {
                        self.log(
                            LogLevel::Warn,
                            "remoteplay-input",
                            "Touch edge queue overflow; releasing touches",
                        );
                    }
                }
                sdl::SDL_EVENT_GAMEPAD_SENSOR_UPDATE => {
                    if !focused {
                        continue;
                    }
                    let Some(active_id) = self.selector.active_id() else {
                        continue;
                    };
                    // SAFETY: Discriminant is SDL_EVENT_GAMEPAD_SENSOR_UPDATE.
                    let sample = unsafe { event.gsensor };
                    if sample.which != active_id {
                        continue;
                    }
                    let kind = match sample.sensor {
                        sdl::SDL_SENSOR_ACCEL => SensorKind::Accel,
                        sdl::SDL_SENSOR_GYRO => SensorKind::Gyro,
                        _ => continue,
                    };
                    let cal = self.motion.push_sensor_update(
                        kind,
                        sample.data,
                        sample.timestamp,
                        &mut state,
                    );
                    if cal == CalibrationEvent::Completed {
                        self.log(
                            LogLevel::Info,
                            "remoteplay-input",
                            "Stationary gyro calibration completed",
                        );
                    }
                }
                _ => {}
            }
        }

        // 5. Focus / active pad gate.
        let Some(active) = self.selector.active() else {
            self.touchpad.clear();
            self.motion.clear_reading_flags();
            self.release_effects();
            return state;
        };
        if !focused {
            self.touchpad.clear();
            self.motion.clear_reading_flags();
            self.release_effects();
            return state;
        }
        let pad = active.handle.as_ptr();

        // 6. Read buttons, sticks, triggers, touchpad, IMU, and gyro aim.
        state.input_active = true;
        // SAFETY: `pad` is the currently open active SDL_Gamepad.
        unsafe {
            state.buttons = buttons_mask(SDL_BUTTON_MAP.iter().filter_map(|&(sdl_btn, btn)| {
                sdl::SDL_GetGamepadButton(pad, sdl_btn).then_some(btn)
            }));
            state.left_x = sdl::SDL_GetGamepadAxis(pad, sdl::SDL_GAMEPAD_AXIS_LEFTX);
            state.left_y = sdl::SDL_GetGamepadAxis(pad, sdl::SDL_GAMEPAD_AXIS_LEFTY);
            state.right_x = sdl::SDL_GetGamepadAxis(pad, sdl::SDL_GAMEPAD_AXIS_RIGHTX);
            state.right_y = sdl::SDL_GetGamepadAxis(pad, sdl::SDL_GAMEPAD_AXIS_RIGHTY);
            state.l2 =
                normalize_trigger(sdl::SDL_GetGamepadAxis(pad, sdl::SDL_GAMEPAD_AXIS_LEFT_TRIGGER));
            state.r2 = normalize_trigger(sdl::SDL_GetGamepadAxis(
                pad,
                sdl::SDL_GAMEPAD_AXIS_RIGHT_TRIGGER,
            ));

            let has_touchpad = sdl::SDL_GetNumGamepadTouchpads(pad) > 0;
            let mut polled = [None; 2];
            if has_touchpad {
                for (finger, slot) in polled.iter_mut().enumerate() {
                    let mut down = false;
                    let mut x = 0.0_f32;
                    let mut y = 0.0_f32;
                    let mut pressure = 0.0_f32;
                    if sdl::SDL_GetGamepadTouchpadFinger(
                        pad,
                        0,
                        finger as c_int,
                        &mut down,
                        &mut x,
                        &mut y,
                        &mut pressure,
                    ) && down
                        && x.is_finite()
                        && y.is_finite()
                    {
                        *slot = Some((x, y));
                    }
                }
            }
            state.touches = self.touchpad.poll(polled);
        }

        self.motion.apply_latest(&mut state);
        apply_gyro_aim(&mut state, self.gyro_aim_mode, self.gyro_aim_sens);
        state
    }

    /// Polls the active controller and immediately maps the result to
    /// [`ProtocolControllerState`] ready for `RpSender::send(RpInput::Controller(..))`.
    pub fn poll_protocol(&mut self, focused: bool) -> ProtocolControllerState {
        let state = self.poll(focused);
        self.mapper.map_state(&state)
    }

    /// Applies an incoming session event from `oviora-rp` if it is a controller feedback event
    /// (`Rumble`, `TriggerEffects`, `LedColor`, `PlayerIndex`, `HapticIntensity`,
    /// `TriggerIntensity`, `MotionReset`, `Haptics`).
    ///
    /// Returns `true` when `event` was handled as controller feedback, `false` otherwise.
    pub fn apply_feedback(&mut self, event: &RpEvent, focused: bool) -> bool {
        let Some(mapped) = feedback_from_rp_event(event) else {
            return false;
        };
        match mapped {
            FeedbackEvent::Feedback(fb) => {
                if fb.motion_reset {
                    self.mapper.reset_motion();
                }
                self.feedback(fb, focused);
            }
            FeedbackEvent::HapticIntensity(intensity) => {
                self.console_haptic_intensity = intensity;
                if intensity == ConsoleEffectIntensity::Off {
                    if let Some(stream) = self.haptic_stream {
                        // SAFETY: Owned audio stream.
                        unsafe {
                            let _ = sdl::SDL_ClearAudioStream(stream.as_ptr());
                        }
                    }
                    if self.effects_active
                        && let Some(active) = self.selector.active()
                    {
                        // SAFETY: Owned active gamepad.
                        unsafe {
                            let _ = sdl::SDL_RumbleGamepad(active.handle.as_ptr(), 0, 0, 0);
                        }
                    }
                }
            }
            FeedbackEvent::TriggerIntensity(intensity) => {
                self.console_trigger_intensity = intensity;
                if intensity == ConsoleEffectIntensity::Off
                    && focused
                    && let Some(active) = self.selector.active()
                {
                    let pad = active.handle.as_ptr();
                    // SAFETY: Owned active gamepad.
                    unsafe {
                        if sdl::SDL_GetGamepadType(pad) == sdl::SDL_GAMEPAD_TYPE_PS5 {
                            let release = format_dualsense_release_triggers();
                            if !sdl::SDL_SendGamepadEffect(
                                pad,
                                release.as_ptr().cast(),
                                release.len() as c_int,
                            ) {
                                self.log(
                                    LogLevel::Warn,
                                    "remoteplay-feedback",
                                    &sdl::last_sdl_error(),
                                );
                            }
                        }
                    }
                }
            }
        }
        true
    }

    /// Applies a [`ControllerFeedback`] payload (lights, rumble, DualSense adaptive triggers,
    /// DualSense 4-channel haptics PCM) matching `ControllerInput::feedback`.
    pub fn feedback(&mut self, f: ControllerFeedback, focused: bool) {
        if self.lights.apply_feedback(&f) {
            self.apply_lights();
            let [r, g, b] = self.lights.led_color;
            let msg = format!(
                "lights led={r},{g},{b} player={}",
                self.lights.player_index
            );
            self.log(LogLevel::Info, "remoteplay-feedback", &msg);
        }

        let Some(active) = self.selector.active() else {
            self.release_effects();
            return;
        };
        if !focused {
            self.release_effects();
            return;
        }
        let pad = active.handle.as_ptr();

        if f.rumble {
            let eff_scale = self.rumble_scale * self.console_haptic_intensity.gain();
            let lo = scale_rumble(f.left, eff_scale);
            let hi = scale_rumble(f.right, eff_scale);
            self.effects_active = true;
            // SAFETY: `pad` is the open active gamepad.
            if !unsafe { sdl::SDL_RumbleGamepad(pad, lo, hi, 5000) } {
                self.log(LogLevel::Warn, "remoteplay-feedback", &sdl::last_sdl_error());
            }
        }

        // SAFETY: `pad` is the open active gamepad.
        let is_ps5 = unsafe { sdl::SDL_GetGamepadType(pad) } == sdl::SDL_GAMEPAD_TYPE_PS5;

        if f.triggers && is_ps5 {
            let effect = if self.console_trigger_intensity == ConsoleEffectIntensity::Off {
                format_dualsense_release_triggers()
            } else {
                self.effects_active = true;
                format_dualsense_triggers(&f.left_trigger, &f.right_trigger)
            };
            // SAFETY: `effect` is 47 bytes matching SDL's DualSense effects payload.
            if !unsafe {
                sdl::SDL_SendGamepadEffect(pad, effect.as_ptr().cast(), effect.len() as c_int)
            } {
                self.log(LogLevel::Warn, "remoteplay-feedback", &sdl::last_sdl_error());
            }
        }

        if f.haptics.is_empty()
            || !is_ps5
            || self.console_haptic_intensity == ConsoleEffectIntensity::Off
        {
            return;
        }

        if !self.haptic_attempted {
            self.haptic_attempted = true;
            if !self.audio_initialized {
                // SAFETY: Initializes SDL audio subsystem for dedicated DualSense haptics output.
                self.audio_initialized = unsafe { sdl::SDL_InitSubSystem(sdl::SDL_INIT_AUDIO) };
            }
            if !self.audio_initialized {
                self.log(LogLevel::Error, "remoteplay-haptics", &sdl::last_sdl_error());
                return;
            }
            self.open_haptics_stream();
        }

        let Some(stream) = self.haptic_stream else {
            return;
        };

        let eff_haptic_scale = self.haptic_scale * self.console_haptic_intensity.gain();
        let quad = format_haptics_quad(&f.haptics, eff_haptic_scale);
        // SAFETY: `stream` is owned by `self`.
        unsafe {
            if sdl::SDL_GetAudioStreamQueued(stream.as_ptr()) > 2400 {
                let _ = sdl::SDL_ClearAudioStream(stream.as_ptr());
            }
            self.effects_active = true;
            if !sdl::SDL_PutAudioStreamData(
                stream.as_ptr(),
                quad.as_ptr().cast(),
                (quad.len() * std::mem::size_of::<i16>()) as c_int,
            ) {
                self.log(LogLevel::Warn, "remoteplay-haptics", &sdl::last_sdl_error());
            }
        }
    }

    fn open_haptics_stream(&mut self) {
        // Never use the default speakers or a stereo endpoint. Ambiguity fails closed.
        let mut count: c_int = 0;
        // SAFETY: SDL audio subsystem is initialized; returned buffer freed via SDL_free.
        let devices_ptr = unsafe { sdl::SDL_GetAudioPlaybackDevices(&mut count) };
        let mut endpoints = Vec::new();
        if !devices_ptr.is_null() && count > 0 {
            // SAFETY: SDL returned `count` valid device IDs.
            let slice = unsafe { std::slice::from_raw_parts(devices_ptr, count as usize) };
            for &dev_id in slice {
                // SAFETY: `dev_id` is a valid playback device ID from SDL_GetAudioPlaybackDevices.
                let name = unsafe { sdl::cstr_to_string(sdl::SDL_GetAudioDeviceName(dev_id)) };
                let mut spec = SdlAudioSpec::default();
                let ok =
                    unsafe { sdl::SDL_GetAudioDeviceFormat(dev_id, &mut spec, ptr::null_mut()) };
                if ok {
                    endpoints.push((dev_id, name, spec.channels));
                }
            }
        }
        if !devices_ptr.is_null() {
            // SAFETY: Buffer allocated by SDL_GetAudioPlaybackDevices.
            unsafe { sdl::SDL_free(devices_ptr.cast()) };
        }

        let gamepad_count = enumerate_sdl_gamepad_ids().len();
        let selected = select_unique_haptics_endpoint(
            endpoints
                .iter()
                .map(|(id, name, ch)| (*id, name.as_str(), *ch)),
            gamepad_count,
        );
        let Some(selected_id) = selected else {
            self.log(
                LogLevel::Warn,
                "remoteplay-haptics",
                "No unique four-channel DualSense endpoint/controller pair; haptics not routed",
            );
            return;
        };

        let input_spec = SdlAudioSpec {
            format: sdl::SDL_AUDIO_S16,
            channels: 4,
            freq: 3000,
        };
        // SAFETY: `selected_id` is a verified 4-channel playback device ID.
        let stream_ptr = unsafe {
            sdl::SDL_OpenAudioDeviceStream(selected_id, &input_spec, None, ptr::null_mut())
        };
        let Some(stream) = NonNull::new(stream_ptr) else {
            self.log(LogLevel::Error, "remoteplay-haptics", &sdl::last_sdl_error());
            return;
        };
        // SAFETY: `stream` was just opened by SDL_OpenAudioDeviceStream.
        if !unsafe { sdl::SDL_ResumeAudioStreamDevice(stream.as_ptr()) } {
            self.log(LogLevel::Error, "remoteplay-haptics", &sdl::last_sdl_error());
            unsafe { sdl::SDL_DestroyAudioStream(stream.as_ptr()) };
            return;
        }
        self.haptic_stream = Some(stream);
        self.log(
            LogLevel::Info,
            "remoteplay-haptics",
            "Dedicated four-channel endpoint opened; speaker channels silent",
        );
    }

    /// Stops rumble, releases DualSense trigger resistance, and clears queued haptics audio
    /// (`ControllerInput::releaseEffects`).
    pub fn release_effects(&mut self) {
        let active_ptr = self.selector.active().map(|s| s.handle.as_ptr());
        self.release_effects_on(active_ptr);
    }

    fn release_effects_on(&mut self, pad: Option<*mut SdlGamepad>) {
        if !self.effects_active {
            return;
        }
        if let Some(pad) = pad {
            // SAFETY: `pad` is an open SDL_Gamepad.
            unsafe {
                if !sdl::SDL_RumbleGamepad(pad, 0, 0, 0) {
                    self.log(LogLevel::Warn, "remoteplay-feedback", &sdl::last_sdl_error());
                }
                if sdl::SDL_GetGamepadType(pad) == sdl::SDL_GAMEPAD_TYPE_PS5 {
                    let effect = format_dualsense_release_triggers();
                    if !sdl::SDL_SendGamepadEffect(
                        pad,
                        effect.as_ptr().cast(),
                        effect.len() as c_int,
                    ) {
                        self.log(LogLevel::Warn, "remoteplay-feedback", &sdl::last_sdl_error());
                    }
                }
            }
        }
        if let Some(stream) = self.haptic_stream {
            // SAFETY: `stream` is owned by `self`.
            unsafe {
                let _ = sdl::SDL_ClearAudioStream(stream.as_ptr());
            }
        }
        self.effects_active = false;
    }

    /// Re-applies remembered console LED color and player index to the active pad
    /// (`ControllerInput::applyLights`).
    pub fn apply_lights(&mut self) {
        let Some(active) = self.selector.active() else {
            return;
        };
        let pad = active.handle.as_ptr();
        // SAFETY: `pad` is the open active SDL_Gamepad.
        unsafe {
            if self.lights.have_led {
                let [r, g, b] = self.lights.led_color;
                let _ = sdl::SDL_SetGamepadLED(pad, r, g, b);
            }
            if let Some(sdl_index) = self.lights.sdl_player_index() {
                let _ = sdl::SDL_SetGamepadPlayerIndex(pad, sdl_index);
            }
        }
    }

    /// Starts stationary gyro bias calibration (120 stationary gyro samples, 10 s timeout;
    /// `ControllerInput::calibrate`).
    pub fn calibrate(&mut self) -> bool {
        if self.selector.active().is_none() || !self.gyro || !self.accel {
            return false;
        }
        self.motion.start_calibration()
    }

    /// Returns active controller capabilities and battery status (`ControllerInput::capabilities`).
    pub fn capabilities(&self) -> Capabilities {
        let Some(active) = self.selector.active() else {
            return Capabilities::default();
        };
        let pad = active.handle.as_ptr();
        // SAFETY: `pad` is the open active SDL_Gamepad.
        unsafe {
            let name = sdl::cstr_to_string(sdl::SDL_GetGamepadName(pad));
            let mut percent: c_int = -1;
            let power = sdl::SDL_GetGamepadPowerInfo(pad, &mut percent);
            let battery = match power {
                sdl::SDL_POWERSTATE_ON_BATTERY
                | sdl::SDL_POWERSTATE_CHARGING
                | sdl::SDL_POWERSTATE_CHARGED => percent,
                _ => -1,
            };
            Capabilities {
                connected: true,
                gyro: self.gyro,
                accel: self.accel,
                touch: sdl::SDL_GetNumGamepadTouchpads(pad) > 0,
                triggers: sdl::SDL_GetGamepadType(pad) == sdl::SDL_GAMEPAD_TYPE_PS5,
                haptics: self.haptic_stream.is_some(),
                calibrating: self.motion.is_calibrating(),
                name,
                battery,
                charging: power == sdl::SDL_POWERSTATE_CHARGING,
            }
        }
    }

    fn activate_pad(&mut self, pad: *mut SdlGamepad) {
        self.touchpad.reset_device();
        // SAFETY: `pad` is an open SDL_Gamepad that is now active in `selector`.
        let (gyro, accel, touchpads, name) = unsafe {
            let g = sdl::SDL_GamepadHasSensor(pad, sdl::SDL_SENSOR_GYRO)
                && sdl::SDL_SetGamepadSensorEnabled(pad, sdl::SDL_SENSOR_GYRO, true);
            let a = sdl::SDL_GamepadHasSensor(pad, sdl::SDL_SENSOR_ACCEL)
                && sdl::SDL_SetGamepadSensorEnabled(pad, sdl::SDL_SENSOR_ACCEL, true);
            let tp = sdl::SDL_GetNumGamepadTouchpads(pad);
            let n = sdl::cstr_to_string(sdl::SDL_GetGamepadName(pad));
            (g, a, tp, n)
        };
        self.gyro = gyro;
        self.accel = accel;
        self.motion.set_sensors(gyro, accel);
        self.apply_lights();

        let mut line = format!(
            "device opened gyro={} accel={} touchpads={touchpads}",
            u8::from(gyro),
            u8::from(accel),
        );
        if self.selector.follow_last_pressed() {
            let display_name = if name.is_empty() { "?" } else { name.as_str() };
            line.push_str(&format!(
                " active (follow last pressed, {} open) name={display_name}",
                self.selector.open_count()
            ));
        }
        self.log(LogLevel::Info, "remoteplay-input", &line);
    }

    fn deactivate_pad(&mut self, pad: *mut SdlGamepad) {
        self.release_effects_on(Some(pad));
        if let Some(stream) = self.haptic_stream.take() {
            // SAFETY: `stream` is owned by `self`.
            unsafe { sdl::SDL_DestroyAudioStream(stream.as_ptr()) };
        }
        self.haptic_attempted = false;
        // SAFETY: `pad` is still an open SDL_Gamepad; check connection before toggling sensors.
        unsafe {
            if sdl::SDL_GamepadConnected(pad) {
                if self.gyro {
                    let _ = sdl::SDL_SetGamepadSensorEnabled(pad, sdl::SDL_SENSOR_GYRO, false);
                }
                if self.accel {
                    let _ = sdl::SDL_SetGamepadSensorEnabled(pad, sdl::SDL_SENSOR_ACCEL, false);
                }
            }
        }
    }
}

impl Drop for ControllerInput {
    fn drop(&mut self) {
        self.stop();
        self.shutdown();
    }
}

fn enumerate_sdl_gamepad_ids() -> Vec<u32> {
    let mut count: c_int = 0;
    // SAFETY: SDL gamepad subsystem is initialized; returned buffer freed via SDL_free.
    let ids_ptr = unsafe { sdl::SDL_GetGamepads(&mut count) };
    let ids = if !ids_ptr.is_null() && count > 0 {
        // SAFETY: SDL returned `count` valid joystick instance IDs.
        unsafe { std::slice::from_raw_parts(ids_ptr, count as usize) }.to_vec()
    } else {
        Vec::new()
    };
    if !ids_ptr.is_null() {
        // SAFETY: Buffer allocated by SDL_GetGamepads.
        unsafe { sdl::SDL_free(ids_ptr.cast()) };
    }
    ids
}
