//! Native Rust console tee. The supervisor runs the same executable with
//! redirected output and inherited stdin, so existing library diagnostics,
//! panics, and interactive device selection need no logging-framework migration.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 16 * 1024 * 1024;
const KEEP: usize = 8;
const MAX_LINE: usize = 64 * 1024;
const PREFIX: &str = "catplay-receiver-";
const CHILD: &str = "CATPLAY_NATIVE_LOG_CHILD";

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
}

fn safe_entry(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() { return false; }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 { return false; }
    }
    true
}

fn log_name(name: &str) -> bool {
    let Some(body) = name.strip_prefix(PREFIX).and_then(|v| v.strip_suffix(".log")) else {
        return false;
    };
    let mut parts = body.split('-');
    let (Some(time), Some(pid), Some(sequence), None) =
        (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return false;
        };
    time.len() == 20 && !pid.is_empty() && sequence.len() == 8
        && [time, pid, sequence].iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
}

pub fn validate_log_directory(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || !safe_entry(&meta) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid log directory"));
    }
    Ok(())
}

fn log_entries(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    validate_log_directory(dir)?;
    let mut logs: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).filter(|entry| {
        entry.file_name().to_str().is_some_and(log_name)
            && fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file() && safe_entry(&m))
    }).collect();
    logs.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.file_name()));
    Ok(logs)
}

#[cfg(any(windows, test))]
pub fn recent_text(dir: &Path) -> io::Result<String> {
    use std::io::{Seek, SeekFrom};
    const TAIL: u64 = 32 * 1024;
    let mut logs = log_entries(dir)?;
    logs.truncate(4);
    let mut text = String::new();
    for entry in logs.into_iter().rev() {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)] {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        let mut file = options.open(entry.path())?;
        let meta = file.metadata()?;
        if !meta.is_file() || !safe_entry(&meta) {
            continue;
        }
        let offset = meta.len().saturating_sub(TAIL);
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(TAIL).read_to_end(&mut bytes)?;
        let start = if offset == 0 { 0 } else {
            bytes.iter().position(|&byte| byte == b'\n').map_or(bytes.len(), |index| index + 1)
        };
        let end = bytes.iter().rposition(|&byte| byte == b'\n').map_or(0, |index| index + 1);
        if start < end {
            text.push_str(&String::from_utf8_lossy(&bytes[start..end]));
        }
    }
    Ok(text)
}

#[cfg(any(windows, test))]
fn message(line: &str) -> Option<&str> {
    let (stamp, rest) = line.split_once(' ')?;
    if stamp.is_empty() || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    for stream in ["[stdout] ", "[stderr] ", "[launcher] "] {
        if let Some(value) = rest.strip_prefix(stream) {
            return Some(value);
        }
    }
    None
}

#[cfg(windows)]
pub fn filtered_text(snapshot: &str, level: catplay_desktop::diagnostics::Level) -> String {
    use catplay_desktop::diagnostics::Level;
    snapshot.lines().filter(|line| {
        let Some(value) = message(line) else { return level == Level::Trace };
        let trace = ["video_input:", "input_control:", "[catplay-audio]"];
        let diagnostic = ["playback:", "source:", "video_detail:", "video_queue:", "MIC_SETUP ", "MIC_ACCEPT "];
        if trace.iter().any(|prefix| value.starts_with(prefix)) {
            return level >= Level::Trace;
        }
        if diagnostic.iter().any(|prefix| value.starts_with(prefix)) {
            return level >= Level::Diagnostic;
        }
        true
    }).flat_map(|line| [line, "\r\n"]).collect()
}

#[cfg(any(windows, test))]
fn safe_summary(snapshot: &str) -> serde_json::Value {
    let mut events = std::collections::BTreeMap::new();
    for value in snapshot.lines().filter_map(message) {
        let event = match value {
            "RECEIVER_PHASE=receiving" => "receiver_ready",
            "RECEIVER_PHASE=inviting" => "inviting",
            "RECEIVER_PHASE=error" => "receiver_error",
            "RECEIVER_PROJECTION=active" => "projection_started",
            "RECEIVER_PROJECTION=inactive" => "projection_stopped",
            "MIC_PERMISSION enabled=true" => "microphone_enabled",
            "MIC_PERMISSION enabled=false" => "microphone_disabled",
            "audio device failed; flushing + bounded retry" => "output_retry",
            _ => continue,
        };
        *events.entry(event).or_insert(0u32) += 1;
    }
    serde_json::json!({"schema": 1, "scope": "recent_receiver_events", "events": events})
}

#[cfg(windows)]
pub fn export_summary(dir: &Path, snapshot: &str) -> io::Result<PathBuf> {
    validate_log_directory(dir)?;
    let path = dir.join(format!("catplay-diagnostics-{}-{}.json", now_ms(), std::process::id()));
    let bytes = serde_json::to_vec_pretty(&safe_summary(snapshot))?;
    let mut file = create_private_file(&path)?;
    file.write_all(&bytes)?;
    Ok(path)
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)] {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1); // readers only during writes
    }
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

struct Rotating {
    dir: PathBuf,
    limit: usize,
    keep: usize,
    file: Option<File>,
    bytes: usize,
    sequence: u64,
    session: u128,
}

impl Rotating {
    fn new(dir: &Path, limit: usize, keep: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || !safe_entry(&meta) || limit < 128 || keep == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid log directory or limits"));
        }
        let mut out = Self {dir:dir.into(),limit,keep,file:None,bytes:0,sequence:0,session:now_ms()};
        out.rotate()?;
        Ok(out)
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.take();
        let path = self.dir.join(format!("{PREFIX}{:020}-{}-{:08}.log",self.session,std::process::id(),self.sequence));
        self.sequence += 1;
        self.file = Some(create_private_file(&path)?);
        self.bytes = 0;
        let logs = log_entries(&self.dir)?;
        let mut retained = 1;
        for entry in logs {
            if entry.path() == path { continue; }
            if retained < self.keep { retained += 1; continue; }
            if fs::remove_file(entry.path()).is_err() {
                // A second process may still be using this file.
                let _ = writeln!(io::stderr(), "Diagnostic log retention skipped an unavailable old file");
            }
        }
        Ok(())
    }

    fn line(&mut self, stream: &str, value: &str, ts_ms: u128) -> io::Result<bool> {
        let line = format!("{} [{stream}] {value}\n", ts_ms);
        let replacement = format!("{} [{stream}] [oversize line omitted]\n", ts_ms);
        let (bytes, oversized) = if line.len() <= self.limit { (line.as_bytes(), false) } else { (replacement.as_bytes(), true) };
        if self.bytes + bytes.len() > self.limit { self.rotate()?; }
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("log unavailable"))?;
        file.write_all(bytes)?;
        // No BufWriter: emitted text reaches the OS immediately.
        self.bytes += bytes.len();
        Ok(oversized)
    }
}

struct Tee {
    log: Option<Rotating>,
    secrets: Vec<String>,
    framed: bool,
}
impl Tee {
    fn line(&mut self, stream: &str, raw: &[u8]) {
        let mut value = String::from_utf8_lossy(raw).into_owned();
        for secret in &self.secrets {
            value = value.replace(secret,"[REDACTED]");
        }
        let ts_ms = now_ms();
        // Both streams are serialized here in receipt order. Never print the
        // original line before redaction. A broken console must not kill capture.
        let mut file_value = value.clone();
        let mut file_oversized = false;
        if let Some(log) = &mut self.log {
            match log.line(stream, &value, ts_ms) {
                Ok(oversized) => { file_oversized = oversized; }
                Err(_) => {
                    self.log = None;
                    let _ = writeln!(io::stderr().lock(),"Diagnostic disk logging failed; continuing on console");
                }
            }
        }
        if file_oversized {
            file_value = "[oversize line omitted]".into();
        }
        if self.framed {
            let stream_kind = match stream {
                "stdout" => crate::log_server::Stream::Stdout,
                "stderr" => crate::log_server::Stream::Stderr,
                _ => crate::log_server::Stream::Launcher,
            };
            let record = crate::log_server::parse_emitted_line(
                &format!("{} [{}] {}", ts_ms, stream, file_value),
                ts_ms,
                stream_kind,
            );
            let _ = writeln!(io::stdout().lock(), "{}", record.to_json_line());
        } else {
            let _ = writeln!(io::stdout().lock(),"{value}");
        }
    }
}

// Consume lines with a bounded allocation. Do not retain fragments of an
// oversize line (which could otherwise expose part of a redacted credential).
fn drain<R: Read>(reader: R, stream: &str, tee: &Arc<Mutex<Tee>>) -> io::Result<()> {
    let mut input = BufReader::new(reader);
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let data = input.fill_buf()?;
        if data.is_empty() {
            if oversized || !line.is_empty() {
                emit(tee,stream,&line,oversized);
            }
            return Ok(());
        }
        let end = data.iter().position(|&b| b==b'\n');
        let count = end.map_or(data.len(), |i| i+1);
        let content = &data[..end.unwrap_or(count)];
        if !oversized && line.len()+content.len()<=MAX_LINE {
            line.extend_from_slice(content);
        } else { oversized=true; line.clear(); }
        input.consume(count);
        if end.is_some() {
            emit(tee,stream,&line,oversized);
            line.clear();
            oversized=false;
        }
    }
}
fn emit(tee: &Arc<Mutex<Tee>>,stream:&str,line:&[u8],oversized:bool) {
    if let Ok(mut tee)=tee.lock() {
        tee.line(stream,if oversized {b"[oversize line omitted]"} else {line.strip_suffix(b"\r").unwrap_or(line)});
    }
}

pub fn enabled(args: &[String]) -> bool {
    args.first().is_some_and(|a| a=="--live") && std::env::var_os(CHILD).is_none()
        && !args.iter().any(|a| a=="--no-file-log")
}

fn framed_output() -> bool {
    std::env::var_os("CATPLAY_LOG_FRAMED").as_deref() == Some(std::ffi::OsStr::new("1"))
}

fn log_secrets() -> Vec<String> {
    let mut secrets: Vec<String> = ["CATPLAY_LAN_WIFI_PASSWORD","CATPLAY_LAB_WIFI_PASSWORD"].iter()
        .filter_map(|key|std::env::var(key).ok()).filter(|v|!v.is_empty()).collect();
    secrets.sort_by_key(|s|std::cmp::Reverse(s.len()));
    secrets
}

/// Report a supervisor failure through the framed console contract when the
/// GUI launched us with structured logging. In GUI-subsystem mode stderr is
/// routed to NUL, so a plain eprintln! would otherwise be lost.
pub fn report_supervisor_failure(error: &dyn std::error::Error) {
    if !framed_output() {
        crate::report_error(error);
        return;
    }
    let mut tee = Tee { log: None, secrets: log_secrets(), framed: true };
    tee.line("launcher", format!("Receiver supervisor failed: {error}").as_bytes());
}

pub fn run(args: &[String], dir: &Path) -> io::Result<i32> {
    let log = match Rotating::new(dir,LIMIT,KEEP) {
        Ok(log) => Some(log),
        Err(e) => { eprintln!("Cannot open diagnostic log: {e}; continuing on console"); None }
    };
    let framed = framed_output();
    let tee=Arc::new(Mutex::new(Tee{log,secrets:log_secrets(),framed}));
    // Both parent and child receive console shutdown events. The receiver
    // owns the actual protocol shutdown; the parent waits and drains output.
    catplay_desktop::bootstrap::install_shutdown_handlers()?;
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let mut cmd=Command::new(std::env::current_exe()?);
    cmd.args(args).env(CHILD,"1")
        .stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(crate::launcher::CREATE_NO_WINDOW);
    let mut child=cmd.spawn()?;
    tee.lock().unwrap().line("launcher",format!("Receiver started pid={} (native logging)",child.id()).as_bytes());
    let stdout=child.stdout.take().ok_or_else(||io::Error::other("missing stdout pipe"))?;
    let stderr=child.stderr.take().ok_or_else(||io::Error::other("missing stderr pipe"))?;
    let a=tee.clone();
    let b=tee.clone();
    let out=std::thread::spawn(move||drain(stdout,"stdout",&a));
    let err=std::thread::spawn(move||drain(stderr,"stderr",&b));
    let status=child.wait()?;
    for result in [out.join(),err.join()] {
        if !matches!(result,Ok(Ok(()))) {
            tee.lock().unwrap().line("launcher",b"Diagnostic output drain failed");
        }
    }
    let code=status.code().unwrap_or(1);
    tee.lock().unwrap().line("launcher",format!("Receiver exit: {code}").as_bytes());
    catplay_desktop::bootstrap::mark_shutdown_complete();
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recent_snapshot_and_summary_exclude_untrusted_export_content() {
        let dir = std::env::temp_dir().join(format!("catplay-export-test-{}-{}", std::process::id(), now_ms()));
        let mut log = Rotating::new(&dir, LIMIT, KEEP).unwrap();
        log.line("stderr", "RECEIVER_PHASE=receiving", now_ms()).unwrap();
        log.line("stderr", "RECEIVER_PHASE=receiving private-suffix", now_ms()).unwrap();
        log.line("stderr", "network=private-ssid key=private-key lat=-34.9876", now_ms()).unwrap();
        std::fs::write(dir.join("credentials.txt"), "private-file").unwrap();
        let snapshot = recent_text(&dir).unwrap();
        assert!(snapshot.contains("private-key"));
        assert!(!snapshot.contains("private-file"));
        let summary = safe_summary(&snapshot);
        assert_eq!(summary["events"]["receiver_ready"], 1);
        let exported = summary.to_string();
        assert!(!exported.contains("private"));
        assert!(!exported.contains("34.9876"));
        drop(log);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotation_redaction_and_long_lines_are_bounded() {
        let dir=std::env::temp_dir().join(format!("catplay-log-test-{}-{}",std::process::id(),now_ms()));
        let log=Rotating::new(&dir,256,3).unwrap();
        let tee=Arc::new(Mutex::new(Tee{log:Some(log),secrets:vec!["fake-credential".into()],framed:false}));
        drain(&b"stdout fake-credential\r\n"[..],"stdout",&tee).unwrap();
        drain(&b"stderr fake-credential"[..],"stderr",&tee).unwrap();
        let first=fs::read_to_string(fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path()).unwrap();
        assert!(first.contains("[stdout] stdout [REDACTED]")&&first.contains("[stderr] stderr [REDACTED]"));
        assert!(!first.contains("fake-credential"));
        drain(&vec![b'x';MAX_LINE+1][..],"stderr",&tee).unwrap();
        for _ in 0..30 { tee.lock().unwrap().line("stdout",&[b'x';100]); }
        drop(tee);
        let logs:Vec<_>=fs::read_dir(&dir).unwrap().collect::<io::Result<_>>().unwrap();
        assert_eq!(logs.len(),3);
        assert!(logs.iter().all(|e|e.metadata().unwrap().len()<=256));
        fs::remove_dir_all(dir).unwrap();
    }
}
