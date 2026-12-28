// paket: the app's half of the updater (OvioraServer's updateReady -> applyUpdate in apps/oviora-qml/main.cpp).
// The platform service checks GitHub (then the server), verifies the signed list and stages the changed files in
// <exe>\_guncelleme (oviora-platform: update_check.rs, update_install.rs). Here: the chip while that runs, the
// install as soon as it is staged and no game runs (old files renamed to .eski, the program started again), the
// .eski files removed at the next start and "Bu sürümde" shown once.
//
// Installing is on only in the shipped program, as OVIORA_PLATFORM_UPDATES is for the Qt one: the cargo feature
// `updates` (cmake -DOVIORA_RUST_APP_UPDATES=ON, the package build), and even then never in a test copy
// (test-kurulumu.txt beside the exe), without the package's surum.txt, with --read-only or with
// YAKAMOZ_TEST_GUNCELLEME_YOK set. Elsewhere the check only names the release ("bu derlemede güncelleme kapalı").

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use oviora_platform::PlatformEvent;
use oviora_platform::service::ApplyOutcome;
use oviora_platform::update_check::UpdateStatus;
use slint::ComponentHandle;

use crate::i18n::{tr, tr_args};
use crate::{AppWindow, Guncelleme};

/// Lets the package script see that this exe was built with installing on (paketle_rs.ps1 looks for it).
#[cfg(feature = "updates")]
static UPDATES_BUILD_MARK: [u8; 22] = *b"OVIORA-GUNCELLEME-ACIK";

#[cfg(feature = "updates")]
fn built_with_updates() -> bool {
    // Read through black_box: the mark stays in the exe (the linker drops what nothing reads)
    std::hint::black_box(&UPDATES_BUILD_MARK).len() == 22
}

#[cfg(not(feature = "updates"))]
fn built_with_updates() -> bool {
    false
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("."))
}

/// Whether this program may download and install releases.
pub fn install_enabled(read_only: bool) -> bool {
    let dir = exe_dir();
    built_with_updates()
        && !read_only
        && !dir.join("test-kurulumu.txt").is_file()
        && dir.join("surum.txt").is_file()
        && std::env::var_os("YAKAMOZ_TEST_GUNCELLEME_YOK").is_none()
}

pub struct UpdateUi {
    _retry: slint::Timer,
}

/// Binds the chip and "Bu sürümde", follows the service's update events and installs a staged release.
pub fn start(app: &AppWindow, binder: &Rc<crate::live::Binder>, read_only: bool) -> Rc<UpdateUi> {
    let enabled = install_enabled(read_only);
    if enabled {
        let removed = oviora_platform::update_install::cleanup_old_files(&exe_dir());
        if removed > 0 {
            eprintln!("update: removed {removed} old files");
        }
    }
    let ui = Rc::new(UpdateUi { _retry: slint::Timer::default() });
    let g = app.global::<Guncelleme>();
    {
        let weak = app.as_weak();
        g.on_close_whats_new(move || {
            if let Some(app) = weak.upgrade() {
                app.global::<Guncelleme>().set_whats_new_open(false);
            }
        });
    }
    let Some(service) = binder.service().cloned() else { return ui };
    if !read_only && let Some((notes, count)) = service.take_whats_new() {
        g.set_whats_new_title(
            if count > 1 {
                tr_args("Son %1 sürümde", &[&count.to_string()])
            } else {
                tr("Bu sürümde")
            }
            .into(),
        );
        g.set_whats_new_notes(notes.into());
        g.set_whats_new_open(true);
    }
    if !enabled {
        return ui;
    }

    // Staged: installed now, or (a game runs) checked again every 15 s until the game is over
    {
        let (weak, service) = (app.as_weak(), service.clone());
        INSTALL.with(|i| {
            *i.borrow_mut() = Some(Box::new(move || {
                let Some(app) = weak.upgrade() else { return };
                if !matches!(service.snapshot().update, UpdateStatus::Ready { .. }) {
                    return;
                }
                let playing = app.get_page() == "stream";
                if let ApplyOutcome::Installed { version, restart, .. } = service.apply_update(playing) {
                    let g = app.global::<Guncelleme>();
                    g.set_state("installing".into());
                    g.set_text(tr_args("Sürüm %1 kuruldu, Oviora yeniden açılıyor…", &[&version]).into());
                    // An update may bring the program under its new name: that one is started (applyUpdate)
                    if let Err(e) = std::process::Command::new(&restart).current_dir(exe_dir()).spawn() {
                        eprintln!("update: could not start {}: {e}", restart.display());
                    }
                    let _ = slint::quit_event_loop();
                }
            }));
        });
    }
    let retry = slint::Timer::default();
    retry.start(slint::TimerMode::Repeated, Duration::from_secs(15), try_install);

    // The service's events come on its runtime: the UI is told on the event loop; Ready installs at once
    let mut rx = service.subscribe();
    let weak = app.as_weak();
    binder.runtime().spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match rx.recv().await {
                Ok(PlatformEvent::UpdateChanged(status)) => {
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(app) = weak.upgrade() {
                            show(&app, &status);
                        }
                        if matches!(status, UpdateStatus::Ready { .. }) {
                            try_install();
                        }
                    });
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
    Rc::new(UpdateUi { _retry: retry })
}

fn try_install() {
    INSTALL.with(|i| {
        if let Some(f) = i.borrow().as_ref() {
            f();
        }
    });
}

thread_local! {
    static INSTALL: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

fn show(app: &AppWindow, status: &UpdateStatus) {
    let g = app.global::<Guncelleme>();
    match status {
        UpdateStatus::Downloading { text, done, total, .. } => {
            g.set_state("downloading".into());
            g.set_text(tr(text).into());
            g.set_progress(if *total > 0 { *done as f32 / *total as f32 } else { 0.0 });
        }
        UpdateStatus::Ready { text, .. } => {
            g.set_state("ready".into());
            g.set_text(tr(text).into());
            g.set_progress(1.0);
        }
        // A failed download says when it tries again; a failed check stays quiet (as the QML app's banner)
        UpdateStatus::Error { text } if g.get_state() == "downloading" => {
            g.set_state("error".into());
            g.set_text(tr(text).into());
        }
        UpdateStatus::Error { .. } | UpdateStatus::Checking => {}
        _ => {
            g.set_state("".into());
            g.set_text("".into());
        }
    }
}
