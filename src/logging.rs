//! Logging to stderr and to a per-launch file in the config directory,
//! keeping only the newest few files. Panics are logged too, since a panic
//! inside a GTK callback aborts before stderr is usually captured.

use std::borrow::Cow;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::config::config_dir;

/// Log files kept, this launch's included.
const KEEP_LOGS: usize = 10;
const PREFIX: &str = "embyclientplus-";
const SUFFIX: &str = ".log";

/// Sets up logging; returns the log file's path when file logging works
/// (stderr logging works regardless).
pub fn init() -> Option<PathBuf> {
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let file = open_log_file();
    let file_layer = file.as_ref().ok().map(|(file, _)| {
        let writer = RedactingMakeWriter::new(file.try_clone().expect("log file handle"));
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(writer)
            .with_filter(filter())
    });
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(filter()))
        .with(file_layer)
        .init();

    std::panic::set_hook(Box::new(|info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("panic: {info}\n{backtrace}");
    }));

    match file {
        Ok((_, path)) => {
            tracing::info!("logging to {}", path.display());
            log_gtk_environment();
            Some(path)
        }
        Err(e) => {
            tracing::warn!("file logging disabled: {e:#}");
            None
        }
    }
}

/// `text` with Emby access tokens (`api_key=`, `X-Emby-Token=`, `AccessToken=`
/// query values) masked, for anything that may print a stream URL.
pub fn redact(text: &str) -> Cow<'_, str> {
    const KEYS: [&str; 3] = ["api_key=", "x-emby-token=", "accesstoken="];
    // ASCII lowercasing keeps byte offsets, so positions carry over to `text`.
    let lower = text.to_ascii_lowercase();
    let mut out = String::new();
    let mut pos = 0;
    while let Some((at, len)) = KEYS
        .iter()
        .filter_map(|key| lower[pos..].find(key).map(|i| (pos + i, key.len())))
        .min()
    {
        let value = at + len;
        let end = text[value..]
            .find(|c: char| c == '&' || c == '"' || c == '\'' || c.is_whitespace())
            .map_or(text.len(), |i| value + i);
        out.push_str(&text[pos..value]);
        out.push_str("***");
        pos = end;
    }
    if pos == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[pos..]);
    Cow::Owned(out)
}

/// The GTK settings in effect, ours (gamescope.rs) or the user's, so a log
/// shows how the app drew.
fn log_gtk_environment() {
    let vars = ["GDK_BACKEND", "GSK_RENDERER", "GDK_DEBUG"].map(|name| {
        format!(
            "{name}={}",
            std::env::var(name).unwrap_or_else(|_| "-".into())
        )
    });
    tracing::info!("GTK: {}", vars.join(" "));
}

/// Where log files go.
pub fn log_dir() -> Option<PathBuf> {
    config_dir().ok().map(|dir| dir.join("logs"))
}

/// Buffers writes until a newline or flush so secrets split across `write`
/// calls are still redacted before reaching the log file.
struct RedactingWriter<W: Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: Write> RedactingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    fn write_redacted(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let text = String::from_utf8_lossy(bytes);
        let redacted = redact(&text);
        self.inner.write_all(redacted.as_bytes())
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.pending.extend_from_slice(buf);
        if let Some(pos) = self.pending.iter().rposition(|&b| b == b'\n') {
            let lines: Vec<u8> = self.pending.drain(..=pos).collect();
            self.write_redacted(&lines)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.write_redacted(&rest)?;
        }
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

struct RedactingMakeWriter<W: Write>(Arc<Mutex<RedactingWriter<W>>>);

impl<W: Write> RedactingMakeWriter<W> {
    fn new(inner: W) -> Self {
        Self(Arc::new(Mutex::new(RedactingWriter::new(inner))))
    }
}

impl<W: Write> Clone for RedactingMakeWriter<W> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

struct RedactingGuard<'a, W: Write>(std::sync::MutexGuard<'a, RedactingWriter<W>>);

impl<W: Write> Write for RedactingGuard<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl<'a, W: Write + 'a> tracing_subscriber::fmt::MakeWriter<'a> for RedactingMakeWriter<W> {
    type Writer = RedactingGuard<'a, W>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingGuard(self.0.lock().expect("log writer lock poisoned"))
    }
}

fn open_log_file() -> Result<(File, PathBuf)> {
    let dir = log_dir().context("no config directory")?;
    open_log_file_in(&dir)
}

fn open_log_file_in(dir: &Path) -> Result<(File, PathBuf)> {
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set mode 0700 on {}", dir.display()))?;
    }
    let path = dir.join(format!("{PREFIX}{}{SUFFIX}", timestamp(SystemTime::now())));
    let file =
        create_log_file(&path).with_context(|| format!("failed to create {}", path.display()))?;
    prune(dir, KEEP_LOGS);
    Ok((file, path))
}

#[cfg(unix)]
fn create_log_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_log_file(path: &Path) -> std::io::Result<File> {
    File::create(path)
}

/// Deletes all but the newest `keep` log files. Names sort by time.
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PREFIX) && name.ends_with(SUFFIX))
        })
        .collect();
    logs.sort();
    let excess = logs.len().saturating_sub(keep);
    for old in &logs[..excess] {
        let _ = std::fs::remove_file(old);
    }
}

/// `YYYYMMDD-HHMMSS` in UTC; sorts chronologically as text.
fn timestamp(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (year, month, day) = civil_from_days(days as i64);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
pub(crate) fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tokens_are_redacted() {
        assert_eq!(
            redact("Playing: http://h:8096/stream?static=true&API_KEY=abc123&x=1 ok"),
            "Playing: http://h:8096/stream?static=true&API_KEY=***&x=1 ok"
        );
        assert_eq!(
            redact("GET \"http://h/a?x-emby-token=t1\" and 'http://h/b?AccessToken=t2'"),
            "GET \"http://h/a?x-emby-token=***\" and 'http://h/b?AccessToken=***'"
        );
        assert_eq!(redact("api_key=a api_key=b"), "api_key=*** api_key=***");
        assert_eq!(redact("api_key="), "api_key=***");
        assert!(matches!(redact("nothing secret"), Cow::Borrowed(_)));
    }

    #[test]
    fn timestamps_are_utc_and_sortable() {
        assert_eq!(timestamp(UNIX_EPOCH), "19700101-000000");
        // 2026-10-02 09:38:41 UTC
        let time = UNIX_EPOCH + Duration::from_secs(1_790_933_921);
        assert_eq!(timestamp(time), "20261002-093841");
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn prune_keeps_the_newest_logs_only() {
        let dir = std::env::temp_dir().join(format!("embyclientplus-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for stamp in ["20260101-000000", "20260102-000000", "20260103-000000"] {
            File::create(dir.join(format!("{PREFIX}{stamp}{SUFFIX}"))).unwrap();
        }
        File::create(dir.join("unrelated.txt")).unwrap();
        prune(&dir, 2);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "embyclientplus-20260102-000000.log",
                "embyclientplus-20260103-000000.log",
                "unrelated.txt"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buf lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn redacting_writer_handles_split_writes_and_tracing_events() {
        let buf = SharedBuf::default();
        let make = RedactingMakeWriter::new(buf.clone());
        {
            use tracing_subscriber::fmt::MakeWriter;
            let mut w = make.make_writer();
            w.write_all(b"GET http://h/?api_").unwrap();
            w.write_all(b"key=topsecret&x=1\n").unwrap();
        }
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text, "GET http://h/?api_key=***&x=1\n");

        let buf = SharedBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(RedactingMakeWriter::new(buf.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("streaming http://h:8096/v?api_key=secret42&static=true");
        });
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains("secret42"), "leaked secret: {text}");
        assert!(text.contains("api_key=***"), "missing mask: {text}");
    }

    #[cfg(unix)]
    #[test]
    fn log_dir_and_file_modes_are_restricted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("embyclientplus-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_file, path) = open_log_file_in(&dir).unwrap();
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }
}
