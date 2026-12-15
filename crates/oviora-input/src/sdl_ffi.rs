//! Narrow hand-written FFI bindings for the static SDL 3.4.14 library
//! (`E:\claude\Project-Oviora\02-derleme\sdl3\lib\SDL3-static.lib`).
//!
//! Only the subset of SDL3 symbols and structs used by `ControllerInput` is declared here.
//! Constants and struct layouts are verified against the SDL 3.4.14 headers in `include/SDL3/`.

#![allow(dead_code)]

use std::ffi::{CStr, c_char, c_int, c_void};

pub type SdlInitFlags = u32;
pub type SdlJoystickId = u32;
pub type SdlAudioDeviceId = u32;
pub type SdlAudioFormat = u32;
pub type SdlGamepadType = c_int;
pub type SdlGamepadButton = c_int;
pub type SdlGamepadAxis = c_int;
pub type SdlSensorType = c_int;
pub type SdlPowerState = c_int;

#[repr(C)]
pub struct SdlGamepad {
    _private: [u8; 0],
}

#[repr(C)]
pub struct SdlAudioStream {
    _private: [u8; 0],
}

// SDL_init.h
pub const SDL_INIT_AUDIO: SdlInitFlags = 0x0000_0010;
pub const SDL_INIT_GAMEPAD: SdlInitFlags = 0x0000_2000;

// SDL_hints.h
pub const SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS: &CStr =
    c"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS";
pub const SDL_HINT_JOYSTICK_DIRECTINPUT: &CStr = c"SDL_JOYSTICK_DIRECTINPUT";
pub const SDL_HINT_JOYSTICK_HIDAPI: &CStr = c"SDL_JOYSTICK_HIDAPI";
pub const SDL_HINT_JOYSTICK_HIDAPI_PS5: &CStr = c"SDL_JOYSTICK_HIDAPI_PS5";
pub const SDL_HINT_JOYSTICK_HIDAPI_PS5_PLAYER_LED: &CStr = c"SDL_JOYSTICK_HIDAPI_PS5_PLAYER_LED";

// SDL_gamepad.h: SDL_GamepadType
pub const SDL_GAMEPAD_TYPE_PS5: SdlGamepadType = 6;

// SDL_gamepad.h: SDL_GamepadButton
pub const SDL_GAMEPAD_BUTTON_SOUTH: SdlGamepadButton = 0;
pub const SDL_GAMEPAD_BUTTON_EAST: SdlGamepadButton = 1;
pub const SDL_GAMEPAD_BUTTON_WEST: SdlGamepadButton = 2;
pub const SDL_GAMEPAD_BUTTON_NORTH: SdlGamepadButton = 3;
pub const SDL_GAMEPAD_BUTTON_BACK: SdlGamepadButton = 4;
pub const SDL_GAMEPAD_BUTTON_GUIDE: SdlGamepadButton = 5;
pub const SDL_GAMEPAD_BUTTON_START: SdlGamepadButton = 6;
pub const SDL_GAMEPAD_BUTTON_LEFT_STICK: SdlGamepadButton = 7;
pub const SDL_GAMEPAD_BUTTON_RIGHT_STICK: SdlGamepadButton = 8;
pub const SDL_GAMEPAD_BUTTON_LEFT_SHOULDER: SdlGamepadButton = 9;
pub const SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER: SdlGamepadButton = 10;
pub const SDL_GAMEPAD_BUTTON_DPAD_UP: SdlGamepadButton = 11;
pub const SDL_GAMEPAD_BUTTON_DPAD_DOWN: SdlGamepadButton = 12;
pub const SDL_GAMEPAD_BUTTON_DPAD_LEFT: SdlGamepadButton = 13;
pub const SDL_GAMEPAD_BUTTON_DPAD_RIGHT: SdlGamepadButton = 14;
pub const SDL_GAMEPAD_BUTTON_TOUCHPAD: SdlGamepadButton = 20;

// SDL_gamepad.h: SDL_GamepadAxis
pub const SDL_GAMEPAD_AXIS_LEFTX: SdlGamepadAxis = 0;
pub const SDL_GAMEPAD_AXIS_LEFTY: SdlGamepadAxis = 1;
pub const SDL_GAMEPAD_AXIS_RIGHTX: SdlGamepadAxis = 2;
pub const SDL_GAMEPAD_AXIS_RIGHTY: SdlGamepadAxis = 3;
pub const SDL_GAMEPAD_AXIS_LEFT_TRIGGER: SdlGamepadAxis = 4;
pub const SDL_GAMEPAD_AXIS_RIGHT_TRIGGER: SdlGamepadAxis = 5;

// SDL_sensor.h: SDL_SensorType
pub const SDL_SENSOR_ACCEL: SdlSensorType = 1;
pub const SDL_SENSOR_GYRO: SdlSensorType = 2;

// SDL_power.h: SDL_PowerState
pub const SDL_POWERSTATE_ON_BATTERY: SdlPowerState = 1;
pub const SDL_POWERSTATE_CHARGING: SdlPowerState = 3;
pub const SDL_POWERSTATE_CHARGED: SdlPowerState = 4;

// SDL_events.h: SDL_EventType
pub const SDL_EVENT_GAMEPAD_BUTTON_DOWN: u32 = 0x651;
pub const SDL_EVENT_GAMEPAD_ADDED: u32 = 0x653;
pub const SDL_EVENT_GAMEPAD_REMOVED: u32 = 0x654;
pub const SDL_EVENT_GAMEPAD_TOUCHPAD_DOWN: u32 = 0x656;
pub const SDL_EVENT_GAMEPAD_TOUCHPAD_MOTION: u32 = 0x657;
pub const SDL_EVENT_GAMEPAD_TOUCHPAD_UP: u32 = 0x658;
pub const SDL_EVENT_GAMEPAD_SENSOR_UPDATE: u32 = 0x659;

// SDL_audio.h: SDL_AudioFormat (little-endian signed 16-bit PCM)
pub const SDL_AUDIO_S16: SdlAudioFormat = 0x8010;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SdlGamepadButtonEvent {
    pub type_: u32,
    pub reserved: u32,
    pub timestamp: u64,
    pub which: SdlJoystickId,
    pub button: u8,
    pub down: bool,
    pub padding1: u8,
    pub padding2: u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SdlGamepadTouchpadEvent {
    pub type_: u32,
    pub reserved: u32,
    pub timestamp: u64,
    pub which: SdlJoystickId,
    pub touchpad: i32,
    pub finger: i32,
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SdlGamepadSensorEvent {
    pub type_: u32,
    pub reserved: u32,
    pub timestamp: u64,
    pub which: SdlJoystickId,
    pub sensor: i32,
    pub data: [f32; 3],
    pub sensor_timestamp: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union SdlEvent {
    pub type_: u32,
    pub gbutton: SdlGamepadButtonEvent,
    pub gtouchpad: SdlGamepadTouchpadEvent,
    pub gsensor: SdlGamepadSensorEvent,
    pub padding: [u8; 128],
}

impl SdlEvent {
    pub const fn zeroed() -> Self {
        Self { padding: [0u8; 128] }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SdlAudioSpec {
    pub format: SdlAudioFormat,
    pub channels: c_int,
    pub freq: c_int,
}

pub type SdlAudioStreamCallback = Option<
    unsafe extern "C" fn(
        userdata: *mut c_void,
        stream: *mut SdlAudioStream,
        additional_amount: c_int,
        total_amount: c_int,
    ),
>;

unsafe extern "C" {
    // SDL_init.h / SDL_hints.h / SDL_error.h / SDL_stdinc.h
    pub fn SDL_SetHint(name: *const c_char, value: *const c_char) -> bool;
    pub fn SDL_InitSubSystem(flags: SdlInitFlags) -> bool;
    pub fn SDL_QuitSubSystem(flags: SdlInitFlags);
    pub fn SDL_GetError() -> *const c_char;
    pub fn SDL_free(mem: *mut c_void);

    // SDL_events.h
    pub fn SDL_PumpEvents();
    pub fn SDL_PollEvent(event: *mut SdlEvent) -> bool;

    // SDL_gamepad.h
    pub fn SDL_UpdateGamepads();
    pub fn SDL_GetGamepads(count: *mut c_int) -> *mut SdlJoystickId;
    pub fn SDL_GetGamepadNameForID(instance_id: SdlJoystickId) -> *const c_char;
    pub fn SDL_GetGamepadTypeForID(instance_id: SdlJoystickId) -> SdlGamepadType;
    pub fn SDL_OpenGamepad(instance_id: SdlJoystickId) -> *mut SdlGamepad;
    pub fn SDL_CloseGamepad(gamepad: *mut SdlGamepad);
    pub fn SDL_GetGamepadID(gamepad: *mut SdlGamepad) -> SdlJoystickId;
    pub fn SDL_GetGamepadName(gamepad: *mut SdlGamepad) -> *const c_char;
    pub fn SDL_GetGamepadType(gamepad: *mut SdlGamepad) -> SdlGamepadType;
    pub fn SDL_GamepadConnected(gamepad: *mut SdlGamepad) -> bool;
    pub fn SDL_GetGamepadButton(gamepad: *mut SdlGamepad, button: SdlGamepadButton) -> bool;
    pub fn SDL_GetGamepadAxis(gamepad: *mut SdlGamepad, axis: SdlGamepadAxis) -> i16;
    pub fn SDL_GetNumGamepadTouchpads(gamepad: *mut SdlGamepad) -> c_int;
    pub fn SDL_GetGamepadTouchpadFinger(
        gamepad: *mut SdlGamepad,
        touchpad: c_int,
        finger: c_int,
        down: *mut bool,
        x: *mut f32,
        y: *mut f32,
        pressure: *mut f32,
    ) -> bool;
    pub fn SDL_GamepadHasSensor(gamepad: *mut SdlGamepad, sensor_type: SdlSensorType) -> bool;
    pub fn SDL_SetGamepadSensorEnabled(
        gamepad: *mut SdlGamepad,
        sensor_type: SdlSensorType,
        enabled: bool,
    ) -> bool;
    pub fn SDL_RumbleGamepad(
        gamepad: *mut SdlGamepad,
        low_frequency_rumble: u16,
        high_frequency_rumble: u16,
        duration_ms: u32,
    ) -> bool;
    pub fn SDL_SetGamepadLED(gamepad: *mut SdlGamepad, red: u8, green: u8, blue: u8) -> bool;
    pub fn SDL_SetGamepadPlayerIndex(gamepad: *mut SdlGamepad, player_index: c_int) -> bool;
    pub fn SDL_SendGamepadEffect(
        gamepad: *mut SdlGamepad,
        data: *const c_void,
        size: c_int,
    ) -> bool;
    pub fn SDL_GetGamepadPowerInfo(gamepad: *mut SdlGamepad, percent: *mut c_int) -> SdlPowerState;

    // SDL_audio.h
    pub fn SDL_GetAudioPlaybackDevices(count: *mut c_int) -> *mut SdlAudioDeviceId;
    pub fn SDL_GetAudioDeviceName(devid: SdlAudioDeviceId) -> *const c_char;
    pub fn SDL_GetAudioDeviceFormat(
        devid: SdlAudioDeviceId,
        spec: *mut SdlAudioSpec,
        sample_frames: *mut c_int,
    ) -> bool;
    pub fn SDL_OpenAudioDeviceStream(
        devid: SdlAudioDeviceId,
        spec: *const SdlAudioSpec,
        callback: SdlAudioStreamCallback,
        userdata: *mut c_void,
    ) -> *mut SdlAudioStream;
    pub fn SDL_ResumeAudioStreamDevice(stream: *mut SdlAudioStream) -> bool;
    pub fn SDL_GetAudioStreamQueued(stream: *mut SdlAudioStream) -> c_int;
    pub fn SDL_ClearAudioStream(stream: *mut SdlAudioStream) -> bool;
    pub fn SDL_PutAudioStreamData(
        stream: *mut SdlAudioStream,
        buf: *const c_void,
        len: c_int,
    ) -> bool;
    pub fn SDL_DestroyAudioStream(stream: *mut SdlAudioStream);
}

/// Reads the last SDL error message as a UTF-8 string.
pub fn last_sdl_error() -> String {
    // SAFETY: SDL_GetError always returns a valid NUL-terminated string for the calling thread.
    let ptr = unsafe { SDL_GetError() };
    cstr_to_string(ptr)
}

/// Converts an optional NUL-terminated C string pointer returned by SDL into a Rust `String`.
pub fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Caller passes a valid NUL-terminated pointer returned by SDL.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, offset_of, size_of};

    use super::*;

    #[test]
    fn sdl_event_and_struct_layouts_match_sdl_3_4_headers() {
        assert_eq!(size_of::<SdlEvent>(), 128);
        assert!(align_of::<SdlEvent>() >= 8);

        assert_eq!(offset_of!(SdlGamepadButtonEvent, type_), 0);
        assert_eq!(offset_of!(SdlGamepadButtonEvent, timestamp), 8);
        assert_eq!(offset_of!(SdlGamepadButtonEvent, which), 16);
        assert_eq!(offset_of!(SdlGamepadButtonEvent, button), 20);
        assert_eq!(offset_of!(SdlGamepadButtonEvent, down), 21);
        assert_eq!(size_of::<SdlGamepadButtonEvent>(), 24);

        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, type_), 0);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, timestamp), 8);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, which), 16);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, touchpad), 20);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, finger), 24);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, x), 28);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, y), 32);
        assert_eq!(offset_of!(SdlGamepadTouchpadEvent, pressure), 36);
        assert_eq!(size_of::<SdlGamepadTouchpadEvent>(), 40);

        assert_eq!(offset_of!(SdlGamepadSensorEvent, type_), 0);
        assert_eq!(offset_of!(SdlGamepadSensorEvent, timestamp), 8);
        assert_eq!(offset_of!(SdlGamepadSensorEvent, which), 16);
        assert_eq!(offset_of!(SdlGamepadSensorEvent, sensor), 20);
        assert_eq!(offset_of!(SdlGamepadSensorEvent, data), 24);
        assert_eq!(offset_of!(SdlGamepadSensorEvent, sensor_timestamp), 40);
        assert_eq!(size_of::<SdlGamepadSensorEvent>(), 48);

        assert_eq!(offset_of!(SdlAudioSpec, format), 0);
        assert_eq!(offset_of!(SdlAudioSpec, channels), 4);
        assert_eq!(offset_of!(SdlAudioSpec, freq), 8);
        assert_eq!(size_of::<SdlAudioSpec>(), 12);
    }
}
