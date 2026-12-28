//! Ayarlar › Kumandalar (ui/pad.slint): what the controller thread knows of the pad, the gyro calibration, and the
//! button mapping's press. The page asks while it shows; the controller thread starts with the first ask.

use slint::ComponentHandle;

use crate::{AppWindow, Kumanda};

/// The lowest button of `now` that was not held before
#[cfg_attr(not(feature = "engine"), allow(dead_code))]
fn fresh_bit(before: u32, now: u32) -> Option<i32> {
    let fresh = now & !before & 0xffff;
    (fresh != 0).then(|| fresh.trailing_zeros() as i32)
}

#[cfg(not(feature = "engine"))]
pub fn init(app: &AppWindow) {
    let _ = app.global::<Kumanda>();
}

#[cfg(feature = "engine")]
pub fn init(app: &AppWindow) {
    let k = app.global::<Kumanda>();
    k.on_calibrate(crate::stream::calibrate_pad);
    let held = std::cell::Cell::new(0u32);
    let weak = app.as_weak();
    k.on_poll(move || {
        let Some(app) = weak.upgrade() else { return };
        crate::stream::watch_pads();
        let k = app.global::<Kumanda>();
        let pad = crate::stream::pad_info();
        k.set_connected(pad.is_some());
        k.set_about(pad.as_ref().map(about).unwrap_or_default().into());
        k.set_gyro(pad.as_ref().is_some_and(|p| p.gyro));
        k.set_calibrating(pad.as_ref().is_some_and(|p| p.calibrating));
        let now = crate::game_input::pad_pressed();
        let pressed = fresh_bit(held.replace(now), now);
        if let (Some(bit), slot @ 0..) = (pressed, k.get_capturing()) {
            k.set_capturing(-1);
            app.global::<crate::Prefs>().invoke_pad_map_set(slot, bit);
        }
    });
}

/// "DualSense Wireless Controller · Pil %80 · Şarj oluyor"
#[cfg(feature = "engine")]
fn about(p: &oviora_input::controller::Capabilities) -> String {
    let mut out: Vec<String> = Vec::new();
    if !p.name.is_empty() {
        out.push(p.name.clone());
    }
    if p.battery >= 0 {
        out.push(format!("{} {}", crate::i18n::tr("Pil"), crate::i18n::pct(p.battery)));
        if p.charging {
            out.push(crate::i18n::tr("Şarj oluyor").to_string());
        }
    }
    out.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::fresh_bit;

    #[test]
    fn only_a_new_press_counts() {
        assert_eq!(fresh_bit(0, 0), None);
        assert_eq!(fresh_bit(0, 0b100), Some(2));
        assert_eq!(fresh_bit(0b100, 0b100), None);
        assert_eq!(fresh_bit(0b100, 0b1100), Some(3));
        // Letting go is not a press; bits past the PS button are not buttons to map
        assert_eq!(fresh_bit(0b1100, 0b100), None);
        assert_eq!(fresh_bit(0, 1 << 20), None);
    }
}
