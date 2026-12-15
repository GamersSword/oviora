// SPDX-License-Identifier: GPL-3.0-only

//! Standalone executable for Oviora's Rust web Remote Play gateway (`oviora-gecit-rs`).
//!
//! Port of `apps/oviora-gecit/main.cpp`:
//! - Same CLI flags: `--hizmet`, `--ayar <gecit.ini>`, `--deneme-kaynak <h264|h265>`, `--yardim`/`-h`/`--help`
//! - Same log file location & format: `<exe_dir>/logs/gecit.log` (20 MiB rotation)
//! - Panic crash log: `<exe_dir>/logs/gecit-cokme.txt` (`OVIORA_GECIT_TEST_COKME=1` test trigger)
//! - Graceful shutdown on Ctrl+C / Windows console event / SCM STOP with 10 s bounded reaper wait.

#![deny(unsafe_code)]

use oviora_gecit::config::{GatewayConfig, GatewayEnv, load_gateway_config};
use oviora_gecit::log;
use oviora_gecit::manager::{GatewaySessionManager, PhpGatewayClient, tls_backend_available};

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Debug, Clone)]
struct CliOptions {
    service_mode: bool,
    show_help: bool,
    ini_path: PathBuf,
    mock_source_path: Option<PathBuf>,
}

fn executable_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn parse_cli<I>(args: I, exe_dir: &Path) -> CliOptions
where
    I: IntoIterator<Item = OsString>,
{
    let mut opts = CliOptions {
        service_mode: false,
        show_help: false,
        ini_path: exe_dir.join("gecit.ini"),
        mock_source_path: None,
    };

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--hizmet" => opts.service_mode = true,
            "--yardim" | "-h" | "--help" => opts.show_help = true,
            "--deneme-kaynak" => {
                if let Some(p) = iter.next() {
                    opts.mock_source_path = Some(PathBuf::from(p));
                }
            }
            "--ayar" => {
                if let Some(p) = iter.next() {
                    opts.ini_path = PathBuf::from(p);
                }
            }
            _ => {}
        }
    }
    opts
}

/// `--deneme-kaynak` plays a file; otherwise a `ps5` build streams from the PS5 (without it the start is refused
/// with "PS5 kaynağı bu derlemede bağlı değil.").
fn new_manager(
    cfg: &GatewayConfig,
    php: Arc<PhpGatewayClient>,
    mock_source_path: Option<&Path>,
) -> GatewaySessionManager {
    #[cfg(feature = "ps5")]
    if mock_source_path.is_none() {
        return GatewaySessionManager::with_source_factory(
            cfg,
            php,
            Some(Arc::new(oviora_gecit::ps5_source::Ps5VideoSourceFactory)),
        );
    }
    GatewaySessionManager::new(cfg, php, mock_source_path)
}

fn run_gateway(
    opts: &CliOptions,
    exe_dir: &Path,
    stop_signal: Arc<Notify>,
    on_running: Option<Box<dyn FnOnce() + Send>>,
) -> i32 {
    let logs_dir = exe_dir.join("logs");
    let log_path = logs_dir.join("gecit.log");
    let crash_path = logs_dir.join("gecit-cokme.txt");

    log::set_console_enabled(!opts.service_mode);
    if let Err(e) = log::open_file(&log_path, !opts.service_mode) {
        eprintln!("gunluk dosyasi acilamadi ({}): {e}", log_path.display());
    }
    log::install_crash_log(crash_path);

    let env = GatewayEnv::from_env();
    if env.test_crash {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(1));
            panic!("OVIORA_GECIT_TEST_COKME");
        });
    }

    let mut cfg = match load_gateway_config(&opts.ini_path, exe_dir, true) {
        Ok(c) => c,
        Err(e) => {
            log::error("gecit", format!("yapilandirma hatasi: {e}"));
            log::flush();
            return 2;
        }
    };

    // The PS5 library (ps5 builds without --deneme-kaynak, like the C++ gateway); its C++ side logs to a file of
    // its own next to gecit.log
    #[cfg(feature = "ps5")]
    if opts.mock_source_path.is_none()
        && let Err(code) = oviora_gecit::ps5_source::global_init(
            &logs_dir.join("gecit-ps5.log"),
            !opts.service_mode,
        )
    {
        log::error("gecit", format!("chiaki_lib_init basarisiz code={code}"));
        cfg.wipe_key();
        log::flush();
        return 3;
    }

    if cfg.api_uses_tls() {
        if !tls_backend_available() {
            log::error("gecit", "api https ama TLS destegi baslatilamadi");
            cfg.wipe_key();
            log::flush();
            return 5;
        }
        log::info("gecit", "TLS arka ucu: rustls-platform-verifier");
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log::error("gecit", format!("tokio calisma zamani hatasi: {e}"));
            cfg.wipe_key();
            log::flush();
            return 3;
        }
    };

    let rc = rt.block_on(async move {
        let php = match PhpGatewayClient::new(&cfg) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                log::error("gecit", format!("PHP istemcisi baslatilamadi: {e}"));
                cfg.wipe_key();
                return 5;
            }
        };

        let manager = Arc::new(new_manager(
            &cfg,
            Arc::clone(&php),
            opts.mock_source_path.as_deref(),
        ));

        let public_addr = if cfg.public_address.is_empty() {
            "-".to_string()
        } else {
            cfg.public_address.clone()
        };
        let https = cfg.api_uses_tls();
        let node_name = cfg.node_name.clone();
        let udp_begin = cfg.udp_begin;
        let udp_end = cfg.udp_end;
        let max_sessions = cfg.max_sessions;
        let uplink_kbps = cfg.uplink_kbps;

        // PhpGatewayClient owns its own zeroizing copy; wipe config copy now.
        cfg.wipe_key();

        let mgr_jobs = Arc::clone(&manager);
        php.start_polling(move |jobs| {
            mgr_jobs.handle_jobs(jobs);
        });

        log::info(
            "gecit",
            format!(
                "baslatildi hizmet={} dugum={node_name} genelAdres={public_addr} https={https} udp={udp_begin}-{udp_end} maxOturum={max_sessions} uplinkKbps={uplink_kbps} deneme={}",
                opts.service_mode,
                opts.mock_source_path.is_some()
            ),
        );

        if let Some(cb) = on_running {
            cb();
        }

        // Wait until Ctrl+C / SIGTERM or Windows SCM stop signal.
        tokio::select! {
            _ = stop_signal.notified() => {}
            _ = tokio::signal::ctrl_c() => {}
        }

        log::info("gecit", "kapatiliyor...");
        php.stop_polling();

        // Wait bounded 10 s for background reapers (matches C++ main.cpp:194-199).
        let mgr_shutdown = Arc::clone(&manager);
        let stopped_cleanly = tokio::task::spawn_blocking(move || {
            mgr_shutdown.shutdown_all(Duration::from_secs(10))
        })
        .await
        .unwrap_or(false);

        if !stopped_cleanly {
            log::error(
                "gecit",
                "bazi oturumlar 10 sn icinde durmadi, surec sonlandiriliyor",
            );
            log::flush();
            return 4;
        }
        0
    });

    log::flush();
    rc
}

#[cfg(windows)]
mod win_service {
    use super::{CliOptions, run_gateway};
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, OnceLock};
    use tokio::sync::Notify;
    use windows_sys::Win32::Foundation::{
        ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
        ERROR_SERVICE_SPECIFIC_ERROR, GetLastError, NO_ERROR,
    };
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE,
        SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
        SetServiceStatus, StartServiceCtrlDispatcherW,
    };

    struct ServiceGlobals {
        opts: CliOptions,
        exe_dir: PathBuf,
        stop_notify: Arc<Notify>,
        status_handle: Mutex<usize>,
    }

    static SERVICE_STATE: OnceLock<ServiceGlobals> = OnceLock::new();

    #[allow(unsafe_code)]
    fn report_status(current_state: u32, win32_exit_code: u32, wait_hint_ms: u32) {
        let Some(g) = SERVICE_STATE.get() else {
            return;
        };
        let handle = *g.status_handle.lock().unwrap_or_else(|e| e.into_inner());
        if handle == 0 {
            return;
        }
        let controls = if current_state == SERVICE_START_PENDING || current_state == SERVICE_STOPPED
        {
            0
        } else {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: current_state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: win32_exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint_ms,
        };
        // SAFETY: `handle` is the valid `SERVICE_STATUS_HANDLE` returned by
        // `RegisterServiceCtrlHandlerExW` for this service process.
        unsafe {
            SetServiceStatus(handle as SERVICE_STATUS_HANDLE, &status);
        }
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                report_status(SERVICE_STOP_PENDING, NO_ERROR, 5000);
                if let Some(g) = SERVICE_STATE.get() {
                    g.stop_notify.notify_waiters();
                }
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    #[allow(unsafe_code)]
    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let Some(g) = SERVICE_STATE.get() else {
            return;
        };
        let name: Vec<u16> = "OvioraGecit\0".encode_utf16().collect();
        // SAFETY: `name` is NUL-terminated UTF-16 and `service_ctrl_handler` matches the Win32 ABI.
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                name.as_ptr(),
                Some(service_ctrl_handler),
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() {
            return;
        }
        *g.status_handle.lock().unwrap_or_else(|e| e.into_inner()) = handle as usize;
        report_status(SERVICE_START_PENDING, NO_ERROR, 5000);
        let rc = run_gateway(
            &g.opts,
            &g.exe_dir,
            Arc::clone(&g.stop_notify),
            Some(Box::new(|| report_status(SERVICE_RUNNING, NO_ERROR, 0))),
        );
        report_status(
            SERVICE_STOPPED,
            if rc == 0 {
                NO_ERROR
            } else {
                ERROR_SERVICE_SPECIFIC_ERROR
            },
            0,
        );
        if rc == 4 {
            std::process::exit(4);
        }
    }

    #[allow(unsafe_code)]
    pub fn run_as_service(opts: CliOptions, exe_dir: PathBuf) -> i32 {
        let _ = SERVICE_STATE.set(ServiceGlobals {
            opts,
            exe_dir,
            stop_notify: Arc::new(Notify::new()),
            status_handle: Mutex::new(0),
        });
        let mut name: Vec<u16> = "OvioraGecit\0".encode_utf16().collect();
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_mut_ptr(),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: std::ptr::null_mut(),
                lpServiceProc: None,
            },
        ];
        // SAFETY: `table` is properly NUL-terminated per Win32 `StartServiceCtrlDispatcherW` spec.
        let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT {
                eprintln!(
                    "Hizmet denetleyicisi baglantisi yok; Windows hizmeti olarak SCM uzerinden baslatilmali."
                );
            }
            return 1;
        }
        0
    }
}

fn main() -> ExitCode {
    let exe_dir = executable_dir();
    let opts = parse_cli(std::env::args_os(), &exe_dir);

    if opts.show_help {
        println!(
            "Kullanim: oviora-gecit-rs.exe [--hizmet] [--ayar <gecit.ini>] [--deneme-kaynak <h264>]"
        );
        return ExitCode::SUCCESS;
    }

    if opts.service_mode {
        #[cfg(windows)]
        {
            let rc = win_service::run_as_service(opts, exe_dir);
            return ExitCode::from(rc as u8);
        }
        #[cfg(not(windows))]
        {
            eprintln!("--hizmet yalnizca Windows uzerinde desteklenir.");
            return ExitCode::from(1);
        }
    }

    let rc = run_gateway(&opts, &exe_dir, Arc::new(Notify::new()), None);
    if rc == 4 {
        std::process::exit(4);
    }
    ExitCode::from(rc as u8)
}
