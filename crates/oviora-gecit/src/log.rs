// SPDX-License-Identifier: GPL-3.0-only

//! Lightweight file + console logger and panic crash log matching `apps/oviora-gecit`.
//!
//! Log lines match `src/base/Log.cpp`:
//! `YYYY-MM-DDTHH:MM:SS.mmmZ t=<tid> [INFO ] [cat] message`
//!
//! Files rotate at 20 MiB (`gecit.log` -> `gecit.old.log`) on open and while running.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_ROTATE_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Trace,
    Info,
    Warn,
    Error,
}

impl Level {
    fn tag(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Info => "INFO ",
            Self::Warn => "WARN ",
            Self::Error => "ERROR",
        }
    }
}

struct LoggerInner {
    console_enabled: bool,
    path: Option<PathBuf>,
    file: Option<BufWriter<File>>,
    file_bytes: u64,
    rotate_at_open: u64,
    rotate_while_running: u64,
    next_rotation: u64,
}

impl Default for LoggerInner {
    fn default() -> Self {
        Self {
            console_enabled: true,
            path: None,
            file: None,
            file_bytes: 0,
            rotate_at_open: DEFAULT_ROTATE_BYTES,
            rotate_while_running: DEFAULT_ROTATE_BYTES,
            next_rotation: DEFAULT_ROTATE_BYTES,
        }
    }
}

static LOGGER: OnceLock<Mutex<LoggerInner>> = OnceLock::new();

fn state() -> &'static Mutex<LoggerInner> {
    LOGGER.get_or_init(|| Mutex::new(LoggerInner::default()))
}

fn current_thread_num() -> u64 {
    #[cfg(windows)]
    {
        // Use a safe hash of Rust's ThreadId to avoid unsafe OS calls in logger.
        thread_id_hash()
    }
    #[cfg(not(windows))]
    {
        thread_id_hash()
    }
}

fn thread_id_hash() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut h);
    h.finish() & 0xFFFF_FFFF
}

/// Formats `SystemTime::now()` as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn utc_timestamp_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    // Civil date from Unix days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }

    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn old_log_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "gecit".to_string());
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let file_name = format!("{stem}.old{ext}");
    match path.parent() {
        Some(parent) => parent.join(file_name),
        None => PathBuf::from(file_name),
    }
}

fn ensure_parent_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Configures the gateway logger (`logs/gecit.log`, 20 MiB rotation, optional console output).
pub fn open_file(log_path: &Path, console_enabled: bool) -> io::Result<()> {
    ensure_parent_dir(log_path)?;
    let mut inner = state().lock().unwrap_or_else(|e| e.into_inner());
    inner.console_enabled = console_enabled;
    inner.rotate_at_open = DEFAULT_ROTATE_BYTES;
    inner.rotate_while_running = DEFAULT_ROTATE_BYTES;

    let mut moved_bytes = 0u64;
    if inner.rotate_at_open > 0
        && let Ok(meta) = fs::metadata(log_path)
        && meta.len() >= inner.rotate_at_open
    {
        let old = old_log_path(log_path);
        let _ = fs::remove_file(&old);
        if fs::rename(log_path, &old).is_ok() {
            moved_bytes = meta.len();
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    if moved_bytes > 0 {
        let old_name = old_log_path(log_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "gecit.old.log".to_string());
        let line = format!(
            "{} t={} [INFO ] [log] earlier sessions moved to {} ({} bytes)\n",
            utc_timestamp_now(),
            current_thread_num(),
            old_name,
            moved_bytes
        );
        let _ = writer.write_all(line.as_bytes());
        let _ = writer.flush();
    }

    inner.path = Some(log_path.to_path_buf());
    inner.file = Some(writer);
    inner.file_bytes = size;
    inner.next_rotation = inner.rotate_while_running;
    Ok(())
}

pub fn set_console_enabled(enabled: bool) {
    let mut inner = state().lock().unwrap_or_else(|e| e.into_inner());
    inner.console_enabled = enabled;
}

fn rotate_locked(inner: &mut LoggerInner) {
    let Some(path) = inner.path.clone() else {
        return;
    };
    let bytes = inner.file_bytes;
    if let Some(mut w) = inner.file.take() {
        let _ = w.flush();
    }
    let old = old_log_path(&path);
    let _ = fs::remove_file(&old);
    let moved = fs::rename(&path, &old).is_ok();
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let line = if moved {
            let old_name = old
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "gecit.old.log".to_string());
            format!(
                "{} t={} [INFO ] [log] rotated reason=size; the earlier part of this session is in {} ({} bytes)\n",
                utc_timestamp_now(),
                current_thread_num(),
                old_name,
                bytes
            )
        } else {
            format!(
                "{} t={} [WARN ] [log] rotation refused; continuing in this file\n",
                utc_timestamp_now(),
                current_thread_num()
            )
        };
        let _ = writer.write_all(line.as_bytes());
        let _ = writer.flush();
        inner.file = Some(writer);
        inner.file_bytes = size + line.len() as u64;
        inner.next_rotation = if moved {
            inner.rotate_while_running
        } else {
            inner.file_bytes.saturating_add(inner.rotate_while_running)
        };
    }
}

pub fn write_line(level: Level, category: &str, msg: &str) {
    let line = format!(
        "{} t={} [{}] [{}] {}\n",
        utc_timestamp_now(),
        current_thread_num(),
        level.tag(),
        category,
        msg
    );
    let mut inner = state().lock().unwrap_or_else(|e| e.into_inner());
    if inner.console_enabled {
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(line.as_bytes());
        let _ = stdout.flush();
    }
    if let Some(ref mut writer) = inner.file {
        let _ = writer.write_all(line.as_bytes());
        let _ = writer.flush();
        inner.file_bytes = inner.file_bytes.saturating_add(line.len() as u64);
        if inner.rotate_while_running > 0 && inner.file_bytes >= inner.next_rotation {
            rotate_locked(&mut inner);
        }
    }
}

pub fn info(category: &str, msg: impl AsRef<str>) {
    write_line(Level::Info, category, msg.as_ref());
}

pub fn warn(category: &str, msg: impl AsRef<str>) {
    write_line(Level::Warn, category, msg.as_ref());
}

pub fn error(category: &str, msg: impl AsRef<str>) {
    write_line(Level::Error, category, msg.as_ref());
}

pub fn flush() {
    let mut inner = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut writer) = inner.file {
        let _ = writer.flush();
    }
    let _ = io::stdout().flush();
}

/// Installs a panic hook that appends panic details and a captured backtrace to `crash_file`
/// (Rust counterpart of `apps/oviora-gecit/CrashLog.cpp`).
pub fn install_crash_log(crash_file: PathBuf) {
    let _ = ensure_parent_dir(&crash_file);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let ts = utc_timestamp_now();
        let tid = current_thread_num();
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic>".to_string()
        };
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "bilinmiyor".to_string());
        let bt = Backtrace::force_capture();

        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&crash_file)
        {
            let _ = write!(
                f,
                "=== {ts} cokme thread={tid}\r\n  konum={location}\r\n  mesaj={payload}\r\n{bt}\r\n"
            );
            let _ = f.flush();
        }
        error("gecit", format!("panik ({location}): {payload}"));
        flush();
        prev(panic_info);
    }));
}
