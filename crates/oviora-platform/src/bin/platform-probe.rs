//! `platform-probe <data-dir> [--version <YYYY.MM.DD-HHMM>]`
//!
//! Reads a session from `<data-dir>` (a folder you copied `platform.ini` — and optionally `sunucu.txt` —
//! into yourself; nothing is ever copied from an installed app automatically), asks the server for the
//! account once (`me`, read-only: the data folder is never written, no messaging key is published, no
//! update check) and lists the consoles. The token is never printed.

use std::path::PathBuf;
use std::process::ExitCode;

use oviora_platform::server::presence_text;
use oviora_platform::util::val_str;
use oviora_platform::{PlatformService, ServiceConfig};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut data_dir: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--version" => version = args.next(),
            "-h" | "--help" => {
                eprintln!("usage: platform-probe <data-dir> [--version YYYY.MM.DD-HHMM]");
                return ExitCode::SUCCESS;
            }
            _ => data_dir = Some(PathBuf::from(a)),
        }
    }
    let Some(data_dir) = data_dir else {
        eprintln!("usage: platform-probe <data-dir> [--version YYYY.MM.DD-HHMM]");
        return ExitCode::from(2);
    };
    if !data_dir.join("platform.ini").is_file() {
        eprintln!("no platform.ini in {}", data_dir.display());
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run(data_dir, version))
}

async fn run(data_dir: PathBuf, version: Option<String>) -> ExitCode {
    let mut cfg = ServiceConfig::new(&data_dir);
    cfg.app_dir = Some(data_dir.clone());
    cfg.read_only = true;
    cfg.messaging = false;
    cfg.update_checks = false;
    cfg.discord = false;
    cfg.installed_version = version;
    // The loops would also ask groups/events; the probe asks only `me` itself
    cfg.timing.account = std::time::Duration::from_secs(24 * 3600);
    let service = match PlatformService::start(cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let snap = service.snapshot();
    println!("server:  {}", if snap.configured { snap.server_url.as_str() } else { "(none)" });
    println!("version: win:{}", snap.installed_version);
    println!("user:    {}", snap.user);
    if !snap.signed_in {
        eprintln!("no usable sign-in in this folder (token missing, for another server, or not openable by this Windows user)");
        service.shutdown();
        return ExitCode::from(3);
    }
    let result = service.refresh_account().await;
    let snap = service.snapshot();
    service.shutdown();
    if let Err(e) = result {
        eprintln!("me failed: {e}");
        return ExitCode::FAILURE;
    }
    let Some(account) = snap.account else {
        eprintln!("me: no account in the reply");
        return ExitCode::FAILURE;
    };
    println!("account: {} (psn linked: {}, psn links: {})", account.user, account.psn_linked, account.psn_links.len());
    for l in &account.psn_links {
        println!("  psn #{} {} consoles={} wide={}", l.id, l.name, l.consoles, l.wide);
    }
    println!("consoles ({}):", account.consoles.len());
    for c in &account.consoles {
        println!(
            "  {:<24} duid={} psn={} shared={}",
            val_str(c.get("name")),
            val_str(c.get("duid")),
            val_str(c.get("psn_name")),
            c.get("shared").map(|v| v.to_string()).unwrap_or_default()
        );
    }
    println!("available ({}):", account.available.len());
    for c in &account.available {
        let mine = c.get("mine").and_then(|v| v.as_bool()).unwrap_or(false);
        println!(
            "  {:<24} host={} {} busy={}",
            val_str(c.get("name")),
            val_str(c.get("host")),
            if mine { "mine" } else { "shared" },
            val_str(c.get("busy"))
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    println!("friends ({}):", account.friends.len());
    for f in &account.friends {
        println!("  {:<20} {}", f.name, presence_text(&f.presence, false, now));
    }
    ExitCode::SUCCESS
}
