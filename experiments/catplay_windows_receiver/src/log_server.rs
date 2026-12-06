//! Structured log record parsing and a bounded in-memory ring.
//! Records are derived from already-redacted emitted lines; this module must
//! never perform redaction or see secrets before Tee::line.
use std::collections::VecDeque;

pub const DEFAULT_CAPACITY: usize = 2000;
pub const MAX_MESSAGE_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
    Launcher,
}

impl Stream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Launcher => "launcher",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "stdout" => Some(Self::Stdout),
            "stderr" => Some(Self::Stderr),
            "launcher" => Some(Self::Launcher),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Normal,
    Diagnostic,
    Trace,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Diagnostic => "Diagnostic",
            Self::Trace => "Trace",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub ts_ms: u128,
    pub stream: Stream,
    pub level: Level,
    pub component: String,
    pub message: String,
    pub truncated: bool,
}

impl Record {
    pub fn to_json_line(&self) -> String {
        let mut obj = serde_json::Map::new();
        obj.insert("ts_ms".into(), serde_json::Value::Number(serde_json::Number::from(self.ts_ms.min(u128::from(u64::MAX)) as u64)));
        obj.insert("stream".into(), serde_json::Value::String(self.stream.as_str().into()));
        obj.insert("level".into(), serde_json::Value::String(self.level.as_str().into()));
        obj.insert("component".into(), serde_json::Value::String(self.component.clone()));
        obj.insert("message".into(), serde_json::Value::String(self.message.clone()));
        obj.insert("truncated".into(), serde_json::Value::Bool(self.truncated));
        serde_json::Value::Object(obj).to_string()
    }

    pub fn from_json_line(line: &str) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let obj = v.as_object()?;
        let ts_ms = obj.get("ts_ms")?.as_u64()? as u128;
        let stream = Stream::parse(obj.get("stream")?.as_str()?)?;
        let level = match obj.get("level")?.as_str()? {
            "Trace" => Level::Trace,
            "Diagnostic" => Level::Diagnostic,
            "Normal" => Level::Normal,
            _ => return None,
        };
        let component = obj.get("component")?.as_str()?.to_owned();
        let message = obj.get("message")?.as_str()?.to_owned();
        let truncated = obj.get("truncated")?.as_bool()?;
        Some(Self { ts_ms, stream, level, component, message, truncated })
    }
}

pub fn classify_level(message: &str) -> Level {
    let trace = ["video_input:", "input_control:", "[catplay-audio]"];
    let diagnostic = [
        "playback:",
        "source:",
        "video_detail:",
        "video_queue:",
        "MIC_SETUP ",
        "MIC_ACCEPT ",
    ];
    if trace.iter().any(|prefix| message.starts_with(prefix)) {
        return Level::Trace;
    }
    if diagnostic.iter().any(|prefix| message.starts_with(prefix)) {
        return Level::Diagnostic;
    }
    Level::Normal
}

fn component_of(message: &str) -> String {
    // Structured Wi-Fi Direct supervisor lines (`WIFI_DIRECT_PHASE=...`,
    // `WIFI_DIRECT_PEER=...`, `WIFI_DIRECT_ERROR ...`,
    // `WIFI_DIRECT_CLEANUP=...`) have no `component:` prefix. Give each
    // category a stable, filterable component instead of `(text)`.
    if let Some(rest) = message.strip_prefix("WIFI_DIRECT_") {
        let category: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !category.is_empty() {
            return format!("wifi_direct.{}", category.to_ascii_lowercase());
        }
    }
    // Prefer the first token before ':' when it looks like a component.
    if let Some((head, _)) = message.split_once(':') {
        if !head.is_empty()
            && head.len() <= 64
            && head.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return head.to_owned();
        }
    }
    // Also recognize known phase/control tokens.
    if message.starts_with("RECEIVER_PHASE=") || message.starts_with("RECEIVER_PROJECTION=") || message.starts_with("RECEIVER_CONTROL=") {
        return "receiver".into();
    }
    "(text)".into()
}

fn truncate_message(message: &str, limit: usize) -> (String, bool) {
    if message.len() <= limit {
        return (message.to_owned(), false);
    }
    let mut end = limit;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = message[..end].to_owned();
    out.push_str(" [truncated]");
    (out, true)
}

/// Parse a redacted emitted line. Accepts either the on-disk format
/// `<ms> [stream] value` or a raw value (treated as launcher/now-less fallback).
pub fn parse_emitted_line(line: &str, fallback_ts_ms: u128, default_stream: Stream) -> Record {
    let (ts_ms, stream, value) = parse_prefix(line).unwrap_or((fallback_ts_ms, default_stream, line));
    let level = classify_level(value);
    let component = component_of(value);
    let (message, truncated) = truncate_message(value, MAX_MESSAGE_BYTES);
    Record { ts_ms, stream, level, component, message, truncated }
}

fn parse_prefix(line: &str) -> Option<(u128, Stream, &str)> {
    let (stamp, rest) = line.split_once(' ')?;
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ts_ms: u128 = stamp.parse().ok()?;
    for (tag, stream) in [("[stdout] ", Stream::Stdout), ("[stderr] ", Stream::Stderr), ("[launcher] ", Stream::Launcher)] {
        if let Some(value) = rest.strip_prefix(tag) {
            return Some((ts_ms, stream, value));
        }
    }
    None
}

#[derive(Clone, Debug)]
pub struct Ring {
    items: VecDeque<(u64, Record)>,
    capacity: usize,
    next_id: u64,
}

impl Ring {
    pub fn new(capacity: usize) -> Self {
        Self { items: VecDeque::with_capacity(capacity.min(8192)), capacity: capacity.max(1), next_id: 0 }
    }

    pub fn push(&mut self, record: Record) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        if self.items.len() == self.capacity {
            self.items.pop_front();
        }
        self.items.push_back((id, record));
        id
    }

    pub fn len(&self) -> usize { self.items.len() }
    pub fn is_empty(&self) -> bool { self.items.is_empty() }
    pub fn clear(&mut self) { self.items.clear(); }
    pub fn iter(&self) -> impl Iterator<Item = &Record> { self.items.iter().map(|(_, r)| r) }
    pub fn get(&self, index: usize) -> Option<&Record> { self.items.get(index).map(|(_, r)| r) }
    pub fn get_entry(&self, index: usize) -> Option<(u64, &Record)> { self.items.get(index).map(|(id, r)| (*id, r)) }
    /// Stable ID of the oldest retained record, or `next_id` when empty.
    pub fn base_id(&self) -> u64 { self.items.front().map(|(id, _)| *id).unwrap_or(self.next_id) }
    pub fn next_id(&self) -> u64 { self.next_id }
    /// Look up by stable ID. Returns None if evicted or not yet present.
    pub fn get_by_id(&self, id: u64) -> Option<&Record> {
        let base = self.base_id();
        if id < base || id >= self.next_id { return None; }
        let idx = (id - base) as usize;
        self.items.get(idx).and_then(|(rid, r)| if *rid == id { Some(r) } else { None })
    }
    /// Snapshot all entries under one consistent view (caller holds lock).
    pub fn snapshot_entries(&self) -> Vec<(u64, Record)> { self.items.iter().cloned().collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_drops_oldest_and_bounds_capacity() {
        let mut ring = Ring::new(2);
        let id0 = ring.push(parse_emitted_line("1 [stdout] a", 0, Stream::Stdout));
        let id1 = ring.push(parse_emitted_line("2 [stdout] b", 0, Stream::Stdout));
        let id2 = ring.push(parse_emitted_line("3 [stdout] c", 0, Stream::Stdout));
        assert_eq!((id0, id1, id2), (0, 1, 2));
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.base_id(), 1);
        assert_eq!(ring.next_id(), 3);
        assert_eq!(ring.get(0).unwrap().message, "b");
        assert_eq!(ring.get(1).unwrap().message, "c");
        assert!(ring.get_by_id(0).is_none(), "evicted id must not resolve");
        assert_eq!(ring.get_by_id(1).unwrap().message, "b");
        assert_eq!(ring.get_by_id(2).unwrap().message, "c");
    }

    #[test]
    fn ring_saturation_preserves_stable_ids_for_filtered_rows() {
        let mut ring = Ring::new(4);
        // Fill with mixed records; "keep" messages match a filter, others don't.
        for i in 0..4 {
            let msg = if i % 2 == 0 { format!("keep {i}") } else { format!("drop {i}") };
            ring.push(parse_emitted_line(&format!("{i} [stdout] {msg}"), 0, Stream::Stdout));
        }
        // Simulate a filtered view built from stable IDs.
        let mut view: Vec<u64> = ring.snapshot_entries().into_iter()
            .filter(|(_, r)| r.message.starts_with("keep"))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(view, vec![0, 2]);
        // Push more so the ring saturates and evicts id 0,1.
        ring.push(parse_emitted_line("4 [stdout] keep 4", 0, Stream::Stdout));
        ring.push(parse_emitted_line("5 [stdout] drop 5", 0, Stream::Stdout));
        assert_eq!(ring.base_id(), 2);
        assert!(ring.get_by_id(0).is_none());
        assert!(ring.get_by_id(1).is_none());
        // Rebuild filtered view by stable ID: evicted selected IDs are gone,
        // surviving/new matching IDs are present in order.
        view = ring.snapshot_entries().into_iter()
            .filter(|(_, r)| r.message.starts_with("keep"))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(view, vec![2, 4]);
        // The record content for surviving ID is unchanged.
        assert_eq!(ring.get_by_id(2).unwrap().message, "keep 2");
        assert_eq!(ring.get_by_id(4).unwrap().message, "keep 4");
    }

    #[test]
    fn ring_concurrent_arrivals_keep_snapshot_consistent() {
        use std::sync::{Arc, Mutex};
        let ring = Arc::new(Mutex::new(Ring::new(32)));
        let mut threads = Vec::new();
        for t in 0..4 {
            let ring = ring.clone();
            threads.push(std::thread::spawn(move || {
                for i in 0..200u32 {
                    let msg = format!("t{t} i{i} token=secret-{t}");
                    let rec = parse_emitted_line(&format!("{} [stdout] {msg}", i), i as u128, Stream::Stdout);
                    let mut g = ring.lock().unwrap();
                    g.push(rec);
                }
            }));
        }
        // While writers run, take snapshots and verify each snapshot is internally
        // consistent (IDs monotonic, no mixed/missing record for an ID present).
        for _ in 0..100 {
            let g = ring.lock().unwrap();
            let snap = g.snapshot_entries();
            for (idx, (id, rec)) in snap.iter().enumerate() {
                assert_eq!(g.get_by_id(*id).unwrap().message, rec.message);
                if idx > 0 { assert_eq!(*id, snap[idx - 1].0 + 1); }
            }
            drop(g);
        }
        for t in threads { t.join().unwrap(); }
        let g = ring.lock().unwrap();
        let snap = g.snapshot_entries();
        assert!(snap.len() <= 32);
        // IDs are dense and monotonic within the retained window.
        for w in snap.windows(2) { assert_eq!(w[1].0, w[0].0 + 1); }
        // Every retained ID resolves to the same record.
        for (id, rec) in &snap { assert_eq!(g.get_by_id(*id).unwrap(), rec); }
    }

    #[test]
    fn parse_emitted_line_extracts_fields() {
        let r = parse_emitted_line("123 [stderr] video_input: frame", 0, Stream::Launcher);
        assert_eq!(r.ts_ms, 123);
        assert_eq!(r.stream, Stream::Stderr);
        assert_eq!(r.level, Level::Trace);
        assert_eq!(r.component, "video_input");
        assert_eq!(r.message, "video_input: frame");
        assert!(!r.truncated);
    }

    #[test]
    fn truncates_long_messages() {
        let msg = format!("170 [stdout] {}", "x".repeat(MAX_MESSAGE_BYTES + 50));
        let r = parse_emitted_line(&msg, 0, Stream::Launcher);
        assert!(r.truncated);
        assert!(r.message.ends_with(" [truncated]"));
        assert!(r.message.len() <= MAX_MESSAGE_BYTES + " [truncated]".len());
    }

    #[test]
    fn json_round_trip_preserves_record() {
        let r = parse_emitted_line("42 [launcher] RECEIVER_PHASE=receiving", 0, Stream::Launcher);
        let line = r.to_json_line();
        let back = Record::from_json_line(&line).expect("json");
        assert_eq!(r, back);
    }

    #[test]
    fn control_token_message_is_parseable_after_framing() {
        let r = parse_emitted_line("1 [stdout] RECEIVER_CONTROL=show", 0, Stream::Stdout);
        let back = Record::from_json_line(&r.to_json_line()).unwrap();
        assert_eq!(back.message, "RECEIVER_CONTROL=show");
    }

    #[test]
    fn redaction_before_framing_keeps_secret_out_of_json() {
        let secret = "fake-credential";
        let raw = "stdout fake-credential visible";
        let redacted = raw.replace(secret, "[REDACTED]");
        let r = parse_emitted_line(&format!("1 [stdout] {redacted}"), 1, Stream::Stdout);
        let json = r.to_json_line();
        assert!(!json.contains(secret));
        assert!(json.contains("[REDACTED]"));
    }

    #[test]
    fn wifi_direct_lines_get_stable_component_categories() {
        for (line, expected) in [
            ("WIFI_DIRECT_PHASE=starting", "wifi_direct.phase"),
            ("WIFI_DIRECT_PHASE=publisher_started; waiting for virtual interface", "wifi_direct.phase"),
            ("WIFI_DIRECT_PEER=endpoint_correlated", "wifi_direct.peer"),
            ("WIFI_DIRECT_ERROR stage=association status=Failed", "wifi_direct.error"),
            ("WIFI_DIRECT_ERROR stage=peer_ipv4_ownership: access denied", "wifi_direct.error"),
            ("WIFI_DIRECT_CLEANUP=uncertain: close failed", "wifi_direct.cleanup"),
        ] {
            let r = parse_emitted_line(line, 0, Stream::Stderr);
            assert_eq!(r.component, expected, "{line}");
            assert_ne!(r.component, "(text)", "{line}");
        }
        // Unrelated unstructured supervisor text keeps the conservative fallback.
        let plain = parse_emitted_line("plain supervisor note", 0, Stream::Stderr);
        assert_eq!(plain.component, "(text)");
        // The category is derived from a bounded prefix, never the whole line.
        let long = parse_emitted_line(&format!("WIFI_DIRECT_ERROR stage={}", "x".repeat(5000)), 0, Stream::Stderr);
        assert_eq!(long.component, "wifi_direct.error");
    }

    #[test]
    fn filter_matching_is_case_insensitive_and_scoped() {
        let r = parse_emitted_line("1 [stderr] video_input: Frame dropped", 0, Stream::Stderr);
        assert_eq!(r.level, Level::Trace);
        assert!(r.component.eq("video_input"));
        let hay = format!("{} {}", r.component.to_ascii_lowercase(), r.message.to_ascii_lowercase());
        assert!(hay.contains("frame"));
        assert!(!hay.contains("audio"));
    }
}
