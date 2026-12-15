//! Lists attached SDL3 gamepads, reads the selected controller for 10 seconds, and prints
//! buttons, analog sticks, triggers, touchpad fingers, and IMU readings several times per second.
//!
//! Usage:
//!   cargo run -p oviora-input --example kumanda-probe -- [--rumble] [--device <id>] [--follow] [--seconds <n>]

#[cfg(all(windows, feature = "sdl"))]
fn main() {
    use std::time::{Duration, Instant};

    use oviora_input::{ControllerInput, LogLevel};
    use oviora_rp::RpEvent;

    let mut rumble = false;
    let mut follow = false;
    let mut preferred_device: u32 = 0;
    let mut duration_secs: u64 = 10;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rumble" => rumble = true,
            "--follow" => follow = true,
            "--device" => {
                if let Some(v) = args.next() {
                    preferred_device = v.parse().unwrap_or(0);
                }
            }
            "--seconds" => {
                if let Some(v) = args.next() {
                    duration_secs = v.parse().unwrap_or(10);
                }
            }
            "-h" | "--help" => {
                println!(
                    "Kullanım: kumanda-probe [--rumble] [--device <id>] [--follow] [--seconds <n>]"
                );
                return;
            }
            other => {
                eprintln!("Bilinmeyen argüman: {other}");
            }
        }
    }

    let mut input = ControllerInput::new();
    input.set_logger(Some(|level, tag, msg| {
        let prefix = match level {
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        };
        eprintln!("[{prefix}] {tag}: {msg}");
    }));

    if !input.start(preferred_device) {
        eprintln!("SDL gamepad alt sistemi başlatılamadı");
        return;
    }
    input.set_follow_last_pressed(follow);

    let pads = input.list_gamepads();
    if pads.is_empty() {
        println!("kumanda yok");
        return;
    }

    println!("Takılı kumandalar ({}):", pads.len());
    for pad in &pads {
        println!(
            "  id={} ad=\"{}\" ps5={}",
            pad.id,
            pad.name,
            if pad.is_ps5 { "evet" } else { "hayır" }
        );
    }

    // Open the selected controller with an initial poll.
    let _ = input.poll(true);
    if !input.connected() {
        println!("kumanda yok");
        return;
    }

    let caps = input.capabilities();
    println!(
        "Seçilen: id={:?} ad=\"{}\" gyro={} accel={} touch={} dualsense={} pil={}% şarj={}",
        input.active_device_id(),
        caps.name,
        caps.gyro,
        caps.accel,
        caps.touch,
        caps.triggers,
        caps.battery,
        caps.charging
    );

    if rumble {
        println!("Titreşim başlatılıyor (1 sn)...");
        input.apply_feedback(
            &RpEvent::Rumble {
                left: 180,
                right: 120,
            },
            true,
        );
    }

    let start = Instant::now();
    let total = Duration::from_secs(duration_secs);
    let mut next_print = Instant::now();
    let mut rumble_stopped = !rumble;

    while start.elapsed() < total {
        let state = input.poll(true);
        let proto = input.map_to_protocol(&state);

        if !rumble_stopped && start.elapsed() >= Duration::from_secs(1) {
            input.release_effects();
            rumble_stopped = true;
            println!("Titreşim durduruldu.");
        }

        if Instant::now() >= next_print {
            let t0 = state.touches[0];
            let t1 = state.touches[1];
            println!(
                "t={:4.1}s active={} btn=0x{:04x} L=({:6},{:6}) R=({:6},{:6}) L2={:3} R2={:3} \
                 touch=[{}:({},{}) {}:({},{})] gyro=({:+.2},{:+.2},{:+.2}) orient=({:+.2},{:+.2},{:+.2},{:+.2})",
                start.elapsed().as_secs_f32(),
                u8::from(state.input_active),
                state.buttons,
                state.left_x,
                state.left_y,
                state.right_x,
                state.right_y,
                state.l2,
                state.r2,
                t0.id,
                t0.x,
                t0.y,
                t1.id,
                t1.x,
                t1.y,
                state.gyro[0],
                state.gyro[1],
                state.gyro[2],
                proto.orient_x,
                proto.orient_y,
                proto.orient_z,
                proto.orient_w,
            );
            next_print += Duration::from_millis(200);
        }

        std::thread::sleep(Duration::from_millis(4));
    }

    input.release_effects();
    input.stop();
}

#[cfg(not(all(windows, feature = "sdl")))]
fn main() {
    println!("kumanda-probe yalnızca Windows SDL3 derlemesinde çalışır.");
}
