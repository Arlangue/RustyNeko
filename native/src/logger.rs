use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, Once, OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// Maximum log file size in bytes (512 KiB).
pub const MAX_LOG_BYTES: usize = 512 * 1024;

static LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static PANIC_HOOK_ONCE: Once = Once::new();
static LOG_ENABLED: AtomicBool = AtomicBool::new(false);

fn log_lock() -> &'static Mutex<()> {
    LOG_LOCK.get_or_init(|| Mutex::new(()))
}

/// Returns `$RUSTYNEKO_DATA_DIR/rustyneko.log` in containers, otherwise the
/// writable application data folder (usually
/// `%LOCALAPPDATA%\RustyNeko\rustyneko.log` on Windows, or a `userdata`
/// fallback when the profile is read-only).
pub fn log_file_path() -> PathBuf {
    LOG_PATH
        .get_or_init(|| {
            #[cfg(not(test))]
            if let Some(directory) = std::env::var_os("RUSTYNEKO_DATA_DIR") {
                return PathBuf::from(directory).join("rustyneko.log");
            }
            crate::storage::data_root().join("rustyneko.log")
        })
        .clone()
}

/// Enables or disables writing log records to `rustyneko.log`.
pub fn set_enabled(enabled: bool) {
    LOG_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Returns whether file logging is currently enabled.
pub fn is_enabled() -> bool {
    LOG_ENABLED.load(Ordering::Relaxed)
}

/// Installs a panic hook so unexpected panics are captured in `rustyneko.log`
/// when file logging is enabled, and logs startup if already enabled.
pub fn init(mode: &str) {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let location = info
                .location()
                .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
                .unwrap_or_else(|| "unknown".to_owned());
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_owned()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_owned()
            };
            error(format!("PANIC at {location}: {payload}"));
            prev(info);
        }));
    });

    info(format!(
        "RustyNeko v{} started (mode={mode}, log={})",
        env!("CARGO_PKG_VERSION"),
        log_file_path().display()
    ));
}

pub fn info(message: impl AsRef<str>) {
    write_record("INFO", message.as_ref());
}

pub fn error(message: impl AsRef<str>) {
    write_record("ERROR", message.as_ref());
}

/// Writes a line to stderr without panicking if the handle is detached or denied
/// (for example in Windows GUI subsystem builds or restricted environments).
pub fn write_stderr(message: impl AsRef<str>) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{}", message.as_ref());
}

fn write_record(level: &str, message: &str) {
    if cfg!(test) || !is_enabled() {
        return;
    }
    let timestamp = format_utc_timestamp(SystemTime::now());
    let cleaned = message.replace(['\r', '\n'], " ");
    let line = format!("[{timestamp}] [{level}] {cleaned}\n");
    let path = log_file_path();
    let _guard = log_lock().lock();
    let _ = append_line_capped(&path, MAX_LOG_BYTES, &line);
}

fn append_line_capped(path: &Path, max_bytes: usize, line: &str) -> std::io::Result<()> {
    if max_bytes == 0 {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let line_bytes = truncate_line_to_fit(line, max_bytes);
    let current_len = fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0);

    if current_len.saturating_add(line_bytes.len()) <= max_bytes {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(&line_bytes)?;
        return Ok(());
    }

    let existing = fs::read(path).unwrap_or_default();
    let keep_budget = max_bytes.saturating_sub(line_bytes.len());
    let start = if existing.len() <= keep_budget {
        0
    } else {
        let min_start = existing.len() - keep_budget;
        match existing[min_start..].iter().position(|&b| b == b'\n') {
            Some(rel) => min_start + rel + 1,
            None => existing.len(),
        }
    };

    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    if start < existing.len() {
        file.write_all(&existing[start..])?;
    }
    file.write_all(&line_bytes)?;
    Ok(())
}

fn truncate_line_to_fit(line: &str, max_bytes: usize) -> Vec<u8> {
    let normalized = if line.ends_with('\n') {
        line.to_owned()
    } else {
        format!("{line}\n")
    };
    if normalized.len() <= max_bytes {
        return normalized.into_bytes();
    }
    if max_bytes == 1 {
        return vec![b'\n'];
    }
    let mut end = max_bytes - 1;
    while end > 0 && !normalized.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = normalized.as_bytes()[..end].to_vec();
    out.push(b'\n');
    out
}

fn format_utc_timestamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_path_stays_inside_the_isolated_test_data_dir() {
        let path = log_file_path();
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some("rustyneko.log")
        );
        assert!(path.starts_with(crate::test_support::data_root()));
    }

    #[test]
    fn append_line_capped_never_exceeds_max_bytes_and_keeps_newest_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rustyneko.log");
        let cap = 256;

        for i in 0..40 {
            let line = format!("[2026-12-07 00:00:{i:02}Z] [INFO] entry number {i:02}\n");
            append_line_capped(&path, cap, &line).expect("append");
            let len = fs::metadata(&path).expect("metadata").len() as usize;
            assert!(len <= cap, "log size {len} exceeded cap {cap}");
        }

        let content = fs::read_to_string(&path).expect("read");
        assert!(content.contains("entry number 39"));
        assert!(!content.contains("entry number 00"));
    }

    #[test]
    fn append_line_capped_truncates_oversized_single_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rustyneko.log");
        let huge = format!("{}\n", "é".repeat(400));
        append_line_capped(&path, 128, &huge).expect("append");
        let bytes = fs::read(&path).expect("read");
        assert!(bytes.len() <= 128);
        assert!(bytes.ends_with(b"\n"));
        assert!(std::str::from_utf8(&bytes).is_ok());
    }

    #[test]
    fn format_utc_timestamp_matches_epoch_and_known_date() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01 00:00:00Z");
        let ts = UNIX_EPOCH + std::time::Duration::from_secs(1_765_065_600);
        assert_eq!(format_utc_timestamp(ts), "2025-12-07 00:00:00Z");
    }
}
