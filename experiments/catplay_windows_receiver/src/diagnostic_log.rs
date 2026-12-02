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
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(windows)] {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // readers only; active logs cannot be deleted
        }
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        self.file = Some(options.open(&path)?);
        self.bytes = 0;
        let mut logs: Vec<_> = fs::read_dir(&self.dir)?.filter_map(Result::ok).filter(|e| {
            let name = e.file_name();
            let Some(name) = name.to_str() else { return false };
            let Some(body) = name.strip_prefix(PREFIX).and_then(|v| v.strip_suffix(".log")) else { return false };
            let parts: Vec<_> = body.split('-').collect();
            parts.len()==3 && parts[0].len()==20 && parts[2].len()==8
                && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                && fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_file() && safe_entry(&m))
        }).collect();
        logs.sort_unstable_by_key(|e| std::cmp::Reverse(e.file_name()));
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

    fn line(&mut self, stream: &str, value: &str) -> io::Result<()> {
        let line = format!("{} [{stream}] {value}\n",now_ms());
        let replacement = format!("{} [{stream}] [oversize line omitted]\n",now_ms());
        let bytes = if line.len() <= self.limit {line.as_bytes()} else {replacement.as_bytes()};
        if self.bytes + bytes.len() > self.limit { self.rotate()?; }
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("log unavailable"))?;
        file.write_all(bytes)?;
        // No BufWriter: emitted text reaches the OS immediately.
        self.bytes += bytes.len();
        Ok(())
    }
}

struct Tee {
    log: Option<Rotating>,
    secrets: Vec<String>,
}
impl Tee {
    fn line(&mut self, stream: &str, raw: &[u8]) {
        let mut value = String::from_utf8_lossy(raw).into_owned();
        for secret in &self.secrets {
            value = value.replace(secret,"[REDACTED]");
        }
        // Both streams are serialized here in receipt order. Never print the
        // original line before redaction. A broken console must not kill capture.
        let _ = writeln!(io::stdout().lock(),"{value}");
        if let Some(log) = &mut self.log {
            if log.line(stream,&value).is_err() {
                self.log = None;
                let _ = writeln!(io::stderr(),"Diagnostic disk logging failed; continuing on console");
            }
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

pub fn run(args: &[String], dir: &Path) -> io::Result<i32> {
    let log = match Rotating::new(dir,LIMIT,KEEP) {
        Ok(log) => Some(log),
        Err(e) => { eprintln!("Cannot open diagnostic log: {e}; continuing on console"); None }
    };
    let mut secrets: Vec<String> = ["CATPLAY_LAN_WIFI_PASSWORD","CATPLAY_LAB_WIFI_PASSWORD"].iter()
        .filter_map(|key|std::env::var(key).ok()).filter(|v|!v.is_empty()).collect();
    secrets.sort_by_key(|s|std::cmp::Reverse(s.len()));
    let tee=Arc::new(Mutex::new(Tee{log,secrets}));
    // Both parent and child receive console shutdown events. The receiver
    // owns the actual protocol shutdown; the parent waits and drains output.
    catplay_desktop::bootstrap::install_shutdown_handlers()?;
    let mut child=Command::new(std::env::current_exe()?).args(args).env(CHILD,"1")
        .stdin(Stdio::inherit()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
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
    fn rotation_redaction_and_long_lines_are_bounded() {
        let dir=std::env::temp_dir().join(format!("catplay-log-test-{}-{}",std::process::id(),now_ms()));
        let log=Rotating::new(&dir,256,3).unwrap();
        let tee=Arc::new(Mutex::new(Tee{log:Some(log),secrets:vec!["fake-credential".into()]}));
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
