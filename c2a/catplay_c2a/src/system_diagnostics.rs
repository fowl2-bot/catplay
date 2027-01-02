//! Opt-in Linux system diagnostic sample (independent of strict status-v1).
//!
//! No background collection, HTTP listener, kernel logs or process enumeration.
//! Calling `collect()` reads a few bounded, non-secret `/proc` pseudo-files.
//! `/proc/self/status` deliberately refers to the *calling process* (CatPlay
//! when invoked from c2a), not the firmware WebUI process.
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::{fs::File, io::Read, path::Path, time::SystemTime};

const MAX_MEMINFO: usize = 8192;
const MAX_PROC_STATUS: usize = 8192;
const MAX_LOADAVG: usize = 128;
const MAX_UPTIME: usize = 128;
const MAX_LOAD: f64 = 100000.0;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SystemDiagnosticsV1 {
    pub schema_version: u8,
    pub sampled_at: String,
    pub mem_total_bytes: Option<u64>,
    pub mem_available_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub swap_free_bytes: Option<u64>,
    pub process_rss_bytes: Option<u64>,
    pub process_rss_peak_bytes: Option<u64>,
    pub uptime_seconds: Option<u64>,
    pub load_1: Option<f64>,
    pub load_5: Option<f64>,
    pub load_15: Option<f64>,
}

impl SystemDiagnosticsV1 {
    /// A separate diagnostics contract, never merged into the strict redacted
    /// status-v1 DTO. This contains no arbitrary kernel text or process names.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Bounded file reads, failing closed on unreadable, non-UTF8 or oversized
/// procfs data. Caller can decide whether absent values mean unavailable.
fn bounded_read(path: &Path, max: usize) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut out = Vec::new();
    file.take((max + 1) as u64).read_to_end(&mut out).ok()?;
    (out.len() <= max).then_some(())?;
    String::from_utf8(out).ok()
}

fn kib_value(text: &str, key: &str) -> Option<u64> {
    let mut matched = None;
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name != key {
            continue;
        }
        // Reject duplicated fields rather than accidentally trusting the last.
        if matched.is_some() {
            return None;
        }
        let mut parts = rest.split_whitespace();
        let value = parts.next()?.parse::<u64>().ok()?;
        if parts.next()? != "kB" || parts.next().is_some() {
            return None;
        }
        matched = value.checked_mul(1024);
        if matched.is_none() {
            return None;
        }
    }
    matched
}

fn mem_fields(meminfo: &str) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    (
        kib_value(meminfo, "MemTotal"),
        kib_value(meminfo, "MemAvailable"),
        kib_value(meminfo, "SwapTotal"),
        kib_value(meminfo, "SwapFree"),
    )
}

fn parse_loadavg(text: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    let mut parts = text.split_whitespace();
    let mut read = || {
        parts
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite() && (0.0..=MAX_LOAD).contains(n))
    };
    (read(), read(), read())
}

fn parse_uptime(text: &str) -> Option<u64> {
    // Return uptime in whole seconds; other /proc/uptime fields are irrelevant.
    let seconds = text.split_whitespace().next()?.parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0 && seconds < u64::MAX as f64).then(|| seconds.floor() as u64)
}

/// Explicit on-demand diagnostic sampling. No side effects other than bounded
/// reads. If a procfs field doesn't exist on a particular kernel, it is null.
pub fn collect() -> SystemDiagnosticsV1 {
    collect_from(Path::new("/proc"))
}

fn collect_from(root: &Path) -> SystemDiagnosticsV1 {
    let meminfo = bounded_read(&root.join("meminfo"), MAX_MEMINFO).unwrap_or_default();
    let status = bounded_read(&root.join("self/status"), MAX_PROC_STATUS).unwrap_or_default();
    let load = bounded_read(&root.join("loadavg"), MAX_LOADAVG).unwrap_or_default();
    let uptime = bounded_read(&root.join("uptime"), MAX_UPTIME).unwrap_or_default();
    let (mem_total_bytes, mem_available_bytes, swap_total_bytes, swap_free_bytes) = mem_fields(&meminfo);
    let (load_1, load_5, load_15) = parse_loadavg(&load);
    SystemDiagnosticsV1 {
        schema_version: 1,
        sampled_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true),
        mem_total_bytes,
        mem_available_bytes,
        swap_total_bytes,
        swap_free_bytes,
        process_rss_bytes: kib_value(&status, "VmRSS"),
        process_rss_peak_bytes: kib_value(&status, "VmHWM"),
        uptime_seconds: parse_uptime(&uptime),
        load_1,
        load_5,
        load_15,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::Mutex,
    };
    static COUNTER: Mutex<u64> = Mutex::new(0);

    fn next_counter(counter: &Mutex<u64>) -> u64 {
        let mut counter = counter.lock().unwrap();
        let value = *counter;
        *counter = value.wrapping_add(1);
        value
    }

    fn next_fixture_counter() -> u64 {
        next_counter(&COUNTER)
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "catplay-proc-fixture-{}-{}",
                std::process::id(),
                next_fixture_counter()
            ));
            fs::create_dir_all(p.join("self")).unwrap();
            Self(p)
        }
        fn file(&self, key: &str, contents: &str) {
            fs::write(self.0.join(key), contents).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fixture_counter_advances_and_wraps_like_atomic_fetch_add() {
        let counter = Mutex::new(u64::MAX);
        assert_eq!(next_counter(&counter), u64::MAX);
        assert_eq!(next_counter(&counter), 0);
        assert_eq!(next_counter(&counter), 1);
    }

    #[test]
    fn reports_memory_swap_process_rss_load_and_uptime_exactly() {
        let dir = Fixture::new();
        dir.file(
            "meminfo",
            "MemTotal: 65536 kB\nMemAvailable: 20345 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
        );
        dir.file("self/status", "Name:\tcatplay\nVmRSS:\t8192 kB\nVmHWM: 10240 kB\n");
        dir.file("loadavg", "0.53 1.25 2.50 1/99 123\n");
        dir.file("uptime", "422.95 244.29\n");
        let d = collect_from(&dir.0);
        assert_eq!(d.mem_total_bytes, Some(65536 * 1024));
        assert_eq!(d.mem_available_bytes, Some(20345 * 1024));
        assert_eq!(d.swap_total_bytes, Some(0));
        assert_eq!(d.swap_free_bytes, Some(0));
        assert_eq!(d.process_rss_bytes, Some(8192 * 1024));
        assert_eq!(d.process_rss_peak_bytes, Some(10240 * 1024));
        assert_eq!(d.load_1, Some(0.53));
        assert_eq!(d.load_5, Some(1.25));
        assert_eq!(d.load_15, Some(2.5));
        assert_eq!(d.uptime_seconds, Some(422));
        let json = d.to_json().unwrap();
        assert!(json.len() < 2048);
        assert!(!json.contains("catplay\n"));
        assert!(!json.contains("Name"));
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert!(parsed["sampled_at"].is_string());
    }

    #[test]
    fn missing_files_are_optional_null_not_fabricated_zero() {
        let dir = Fixture::new();
        let d = collect_from(&dir.0);
        assert_eq!(d.mem_total_bytes, None);
        assert_eq!(d.process_rss_bytes, None);
        assert_eq!(d.uptime_seconds, None);
        assert_eq!(d.load_1, None);
        assert!(d.to_json().unwrap().contains("\"mem_total_bytes\":null"));
    }

    #[test]
    fn invalid_numbers_nonfinite_units_duplicates_and_overflows_rejected() {
        assert_eq!(kib_value("MemTotal: 100 MB", "MemTotal"), None);
        assert_eq!(kib_value("MemTotal: -3 kB", "MemTotal"), None);
        assert_eq!(kib_value("MemTotal: 18446744073709551615 kB", "MemTotal"), None);
        assert_eq!(kib_value("MemTotal: 1 kB\nMemTotal: 3 kB", "MemTotal"), None);
        assert_eq!(kib_value("MemTotal: 100 kB trailing", "MemTotal"), None);
        assert_eq!(parse_loadavg("NaN inf -2"), (None, None, None));
        assert_eq!(parse_uptime("NaN 0.0"), None);
        assert_eq!(parse_uptime("-1.0 0.0"), None);
        assert_eq!(parse_uptime("99999999999999999999999"), None);
    }

    #[test]
    fn oversized_or_invalid_utf8_proc_files_are_ignored_not_echoed() {
        let dir = Fixture::new();
        dir.file("meminfo", &format!("MemTotal: 64 kB\n{}", "a".repeat(MAX_MEMINFO)));
        fs::write(dir.0.join("loadavg"), [0xff, 0xfe]).unwrap();
        let d = collect_from(&dir.0);
        assert_eq!(d.mem_total_bytes, None);
        assert_eq!(d.load_1, None);
    }

    #[test]
    fn current_host_proc_sample_serializes_only_expected_fields() {
        let d = collect();
        let json = d.to_json().unwrap();
        assert!(json.len() < 2048);
        let parsed: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.len(), 12);
        assert_eq!(parsed["schema_version"], 1);
        let mut keys: Vec<&str> = parsed.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "load_1",
                "load_15",
                "load_5",
                "mem_available_bytes",
                "mem_total_bytes",
                "process_rss_bytes",
                "process_rss_peak_bytes",
                "sampled_at",
                "schema_version",
                "swap_free_bytes",
                "swap_total_bytes",
                "uptime_seconds",
            ]
        );
    }
}
