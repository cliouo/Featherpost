//! Lightweight cross-process startup tracing (`FEATHERPOST_TRACE_FILE` / `FEATHERPOST_LAUNCH_ID`).
//!
//! Zero overhead when `FEATHERPOST_TRACE_FILE` is unset: a single `OnceLock` check returns `None`
//! without allocating, touching the filesystem, or exposing any WebView instrumentation.
//! When enabled, appends atomic `O_APPEND` JSONL milestones matching `launcher` and `agent`:
//! `{"launch_id":"...","proc":"studio","stage":"...","mono_ns":<u64>}` using the same
//! platform monotonic clock (`CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on other Unix).

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;

const TRACE_FILE_ENV: &str = "FEATHERPOST_TRACE_FILE";
const LAUNCH_ID_ENV: &str = "FEATHERPOST_LAUNCH_ID";
const PROC_NAME: &str = "studio";

/// Allowed WebView-originated milestone names (closed allowlist for `ui_trace_milestone`).
pub const WEBVIEW_STAGES: [&str; 3] = ["dom_start", "fcp", "first_inbox_row"];

struct TraceSink {
    path: PathBuf,
    launch_id: String,
}

static SINK: OnceLock<Option<TraceSink>> = OnceLock::new();

fn sink() -> Option<&'static TraceSink> {
    SINK.get_or_init(|| {
        let path = std::env::var_os(TRACE_FILE_ENV).filter(|v| !v.is_empty())?;
        let launch_id = std::env::var(LAUNCH_ID_ENV)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| format!("pid-{}", std::process::id()));
        Some(TraceSink {
            path: PathBuf::from(path),
            launch_id,
        })
    })
    .as_ref()
}

/// `true` only when `FEATHERPOST_TRACE_FILE` is configured in the process environment.
pub fn is_enabled() -> bool {
    sink().is_some()
}

/// Record a Rust-side milestone immediately (no-op when tracing is disabled).
pub fn record(stage: &str) {
    let Some(sink) = sink() else {
        return;
    };
    let _ = record_to_file(&sink.path, &sink.launch_id, stage, mono_ns());
}

/// Record an allowlisted WebView milestone, optionally backdated by `backdate_ms` (e.g., to align
/// a buffered `first-contentful-paint` entry back to its actual paint instant).
pub fn record_webview(stage: &str, backdate_ms: Option<f64>) {
    let Some(sink) = sink() else {
        return;
    };
    if !WEBVIEW_STAGES.contains(&stage) {
        return;
    }
    let now = mono_ns();
    let adjusted = match backdate_ms {
        Some(ms) if ms.is_finite() && ms > 0.0 => {
            let clamped = ms.min(60_000.0);
            now.saturating_sub((clamped * 1_000_000.0) as u64)
        }
        _ => now,
    };
    let _ = record_to_file(&sink.path, &sink.launch_id, stage, adjusted);
}

#[derive(Serialize)]
struct TraceLine<'a> {
    launch_id: &'a str,
    proc: &'static str,
    stage: &'a str,
    mono_ns: u64,
}

pub(crate) fn record_to_file(
    path: &Path,
    launch_id: &str,
    stage: &str,
    mono_ns: u64,
) -> std::io::Result<()> {
    if stage.is_empty()
        || stage.len() > 64
        || !stage
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Ok(());
    }
    let mut line = serde_json::to_string(&TraceLine {
        launch_id,
        proc: PROC_NAME,
        stage,
        mono_ns,
    })
    .map_err(std::io::Error::other)?;
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())
}

/// Platform monotonic clock in nanoseconds matching `featherpost-launcher` and `featherpost-agent`
/// (`CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on other Unix).
pub fn mono_ns() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid aligned `timespec` pointer for `clock_gettime`.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut ts) };
        if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
        0
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid aligned `timespec` pointer for `clock_gettime`.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
            return (ts.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add(ts.tv_nsec as u64);
        }
        0
    }
    #[cfg(not(unix))]
    {
        static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
        let origin = EPOCH.get_or_init(std::time::Instant::now);
        u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_to_file_emits_valid_cross_process_jsonl_and_ignores_invalid_stage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");

        record_to_file(&path, "launch-42", "main", 123_456).unwrap();
        record_to_file(&path, "launch-42", "window_created", 234_567).unwrap();
        // Invalid stage names are ignored without error.
        record_to_file(&path, "launch-42", "bad stage/name", 345_678).unwrap();
        record_to_file(&path, "launch-42", "", 345_678).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["launch_id"], "launch-42");
        assert_eq!(lines[0]["proc"], "studio");
        assert_eq!(lines[0]["stage"], "main");
        assert_eq!(lines[0]["mono_ns"], 123_456);
        assert_eq!(lines[1]["stage"], "window_created");
        assert_eq!(lines[1]["mono_ns"], 234_567);
    }

    #[test]
    fn monotonic_clock_is_non_decreasing() {
        let a = mono_ns();
        let b = mono_ns();
        assert!(b >= a);
    }
}
