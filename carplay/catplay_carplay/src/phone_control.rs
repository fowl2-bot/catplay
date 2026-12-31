//! File-based phone commands from the firmware settings UI. No listener is
//! involved: the UI atomically replaces a request file in `persist_dir` and the
//! receiver answers in a status file.
//!
//! Request (`phone_control.txt`), every line newline-terminated:
//!
//! ```text
//! v1
//! id=<1..=32 of A-Z a-z 0-9 _ ->
//! command=disconnect_phone|forget_phone|resume_phone_connections|set_phone_priority
//! mac=XX:XX:XX:XX:XX:XX
//! ```
//!
//! `forget_phone` takes exactly one `mac`, `set_phone_priority` takes 0..=16 in
//! priority order (none clears the list) and the others take none. The request
//! file is left in place.
//!
//! The ids of the last 16 handled requests, run or rejected, are not handled
//! again. The status file keeps them in `recent_ids=`, comma-separated and
//! oldest first. It is written after a command runs, so a crash in between, or a
//! missing or unreadable status file, can run the request again after a restart.

use std::{
    io,
    path::{Path, PathBuf},
};

use log::warn;
use macaddr::MacAddr6;

use crate::{
    persist_file,
    phone_priority::{MAX_PRIORITY_PHONES, parse_bluetooth_address, validate_priority_list},
};

pub const PHONE_CONTROL_FILE_NAME: &str = "phone_control.txt";
pub const PHONE_CONTROL_STATUS_FILE_NAME: &str = "phone_control_status.txt";
const MAX_ID_BYTES: usize = 32;
const MAX_RECENT_IDS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneCommand {
    Disconnect,
    Forget(MacAddr6),
    Resume,
    SetPriority(Vec<MacAddr6>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneRequest {
    pub id: String,
    pub command: PhoneCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneControlError {
    Malformed,
    UnsupportedVersion,
    UnknownCommand,
    InvalidAddress,
    /// No car session, so there is no receiver (or Bluetooth) to act on.
    NoReceiver,
    Failed,
}

impl PhoneControlError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::UnsupportedVersion => "unsupported_version",
            Self::UnknownCommand => "unknown_command",
            Self::InvalidAddress => "invalid_address",
            Self::NoReceiver => "no_receiver",
            Self::Failed => "failed",
        }
    }
}

/// A rejected request, with its id when that much could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedPhoneRequest {
    pub id: Option<String>,
    pub error: PhoneControlError,
}

fn valid_id(id: &str) -> bool {
    (1..=MAX_ID_BYTES).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `None` unless the whole list is valid.
fn parse_recent_ids(list: &str) -> Option<Vec<String>> {
    if list.is_empty() {
        return Some(Vec::new());
    }
    let ids: Vec<&str> = list.split(',').collect();
    (ids.len() <= MAX_RECENT_IDS && ids.iter().all(|id| valid_id(id))).then(|| ids.into_iter().map(str::to_owned).collect())
}

fn remember(recent: &mut Vec<String>, id: &str) {
    recent.retain(|known| known != id);
    recent.push(id.to_owned());
    if recent.len() > MAX_RECENT_IDS {
        recent.remove(0);
    }
}

/// Strict parser: any unexpected line rejects the whole request.
pub fn parse_phone_request(text: &str) -> Result<PhoneRequest, RejectedPhoneRequest> {
    let id = text
        .lines()
        .find_map(|line| line.strip_prefix("id="))
        .filter(|id| valid_id(id))
        .map(str::to_owned);
    parse_lines(text).map_err(|error| RejectedPhoneRequest { id, error })
}

fn parse_lines(text: &str) -> Result<PhoneRequest, PhoneControlError> {
    use PhoneControlError::{InvalidAddress, Malformed, UnknownCommand, UnsupportedVersion};

    // A missing final newline means a truncated write.
    let body = text.strip_suffix('\n').ok_or(Malformed)?;
    let mut lines = body.split('\n');
    if lines.next() != Some("v1") {
        return Err(UnsupportedVersion);
    }
    let (mut id, mut command, mut macs) = (None, None, Vec::new());
    for line in lines {
        let (key, value) = line.split_once('=').ok_or(Malformed)?;
        match key {
            "id" if id.is_none() && valid_id(value) => id = Some(value.to_owned()),
            "command" if command.is_none() => command = Some(value),
            "mac" if macs.len() < MAX_PRIORITY_PHONES => macs.push(value),
            _ => return Err(Malformed),
        }
    }
    let id = id.ok_or(Malformed)?;
    let command = match (command.ok_or(Malformed)?, macs.as_slice()) {
        ("disconnect_phone", []) => PhoneCommand::Disconnect,
        ("resume_phone_connections", []) => PhoneCommand::Resume,
        ("forget_phone", [mac]) => PhoneCommand::Forget(parse_bluetooth_address(mac).map_err(|_| InvalidAddress)?),
        ("set_phone_priority", macs) => PhoneCommand::SetPriority(validate_priority_list(macs).map_err(|_| InvalidAddress)?),
        ("disconnect_phone" | "resume_phone_connections" | "forget_phone", _) => return Err(Malformed),
        _ => return Err(UnknownCommand),
    };
    Ok(PhoneRequest { id, command })
}

/// Read-only view of the receiver's phone state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhoneControlStatus {
    pub user_disconnected: bool,
    /// `None` when the priority list cannot be read.
    pub priority_count: Option<usize>,
}

/// Reads requests and publishes status for one `persist_dir`.
#[derive(Debug)]
pub struct PhoneControlFiles {
    request: PathBuf,
    status: PathBuf,
    seen_request: Option<String>,
    /// Id and outcome of the last handled request.
    last: (String, Option<PhoneControlError>),
    /// Handled ids, oldest first.
    recent: Vec<String>,
    written: Option<String>,
    read_failing: bool,
    write_failing: bool,
}

impl PhoneControlFiles {
    /// The status file of an earlier run keeps its recent requests from running
    /// again. Without a valid `recent_ids=` line only its `id=` is remembered.
    pub fn new(dir: &Path) -> Self {
        let status = dir.join(PHONE_CONTROL_STATUS_FILE_NAME);
        let written = persist_file::read(&status).ok().flatten();
        let field = |key: &str| {
            written
                .as_deref()
                .and_then(|text| text.lines().find_map(|line| line.strip_prefix(key)))
        };
        let id = field("id=")
            .filter(|id| valid_id(id))
            .unwrap_or_default()
            .to_owned();
        let error = field("error=").and_then(|code| {
            use PhoneControlError::*;
            [Malformed, UnsupportedVersion, UnknownCommand, InvalidAddress, NoReceiver, Failed]
                .into_iter()
                .find(|error| error.code() == code)
        });
        let mut recent = field("recent_ids=")
            .and_then(parse_recent_ids)
            .unwrap_or_default();
        if !id.is_empty() && !recent.contains(&id) {
            remember(&mut recent, &id);
        }
        Self {
            request: dir.join(PHONE_CONTROL_FILE_NAME),
            status,
            seen_request: None,
            last: (id, error),
            recent,
            written,
            read_failing: false,
            write_failing: false,
        }
    }

    /// Returns each new request once. Symlinks, non-regular and oversized
    /// files are ignored.
    pub fn poll(&mut self) -> Option<Result<PhoneRequest, RejectedPhoneRequest>> {
        let text = match persist_file::read(&self.request) {
            Ok(text) => {
                self.read_failing = false;
                text?
            }
            Err(err) => {
                if !std::mem::replace(&mut self.read_failing, true) {
                    warn!("Ignoring unsafe phone control request: {err}");
                }
                return None;
            }
        };
        if self.seen_request.as_ref() == Some(&text) {
            return None;
        }
        let request = parse_phone_request(&text);
        self.seen_request = Some(text);
        let id = match &request {
            Ok(request) => Some(&request.id),
            Err(rejected) => rejected.id.as_ref(),
        };
        if id.is_some_and(|id| self.recent.contains(id)) {
            return None;
        }
        Some(request)
    }

    /// A rejection without a readable id changes nothing: the status keeps
    /// describing the last identified request.
    pub fn complete(&mut self, id: Option<&str>, result: Result<(), PhoneControlError>) {
        let Some(id) = id else {
            return;
        };
        remember(&mut self.recent, id);
        self.last = (id.to_owned(), result.err());
    }

    /// Writes the status file only when its content changes, to spare flash.
    pub fn publish(&mut self, status: PhoneControlStatus) -> io::Result<()> {
        let (id, error) = &self.last;
        let result = match (id.is_empty(), error) {
            (_, Some(_)) => "error",
            (false, None) => "ok",
            (true, None) => "none",
        };
        let content = format!(
            "v1\nid={id}\nresult={result}\nerror={}\nuser_disconnected={}\npriority_count={}\nrecent_ids={}\n",
            error.map_or("", PhoneControlError::code),
            u8::from(status.user_disconnected),
            status
                .priority_count
                .map_or_else(|| "unknown".into(), |count| count.to_string()),
            self.recent.join(","),
        );
        if self.written.as_ref() == Some(&content) {
            return Ok(());
        }
        match persist_file::write_atomic(&self.status, &content) {
            Ok(()) => {
                self.written = Some(content);
                self.write_failing = false;
            }
            // Retried on every call; reported once.
            Err(err) if !std::mem::replace(&mut self.write_failing, true) => return Err(err),
            Err(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const MAC: &str = "02:11:22:33:44:01";
    const IDLE: PhoneControlStatus = PhoneControlStatus {
        user_disconnected: false,
        priority_count: Some(0),
    };

    fn request(id: &str, rest: &str) -> String {
        format!("v1\nid={id}\n{rest}")
    }

    #[test]
    fn parses_every_command() {
        let mac: MacAddr6 = MAC.parse().unwrap();
        for (body, command) in [
            ("command=disconnect_phone\n".to_string(), PhoneCommand::Disconnect),
            ("command=resume_phone_connections\n".to_string(), PhoneCommand::Resume),
            (format!("command=forget_phone\nmac={MAC}\n"), PhoneCommand::Forget(mac)),
            (
                format!("command=set_phone_priority\nmac={MAC}\n"),
                PhoneCommand::SetPriority(vec![mac]),
            ),
            ("command=set_phone_priority\n".to_string(), PhoneCommand::SetPriority(vec![])),
        ] {
            assert_eq!(
                parse_phone_request(&request("a-1", &body)),
                Ok(PhoneRequest { id: "a-1".into(), command }),
                "{body}"
            );
        }
    }

    #[test]
    fn rejects_malformed_requests() {
        use PhoneControlError::*;
        for (text, error) in [
            (String::new(), Malformed),
            ("v1\nid=1\ncommand=disconnect_phone".into(), Malformed),
            ("v2\nid=1\ncommand=disconnect_phone\n".into(), UnsupportedVersion),
            ("v1\ncommand=disconnect_phone\n".into(), Malformed),
            (request("../x", "command=disconnect_phone\n"), Malformed),
            (request(&"a".repeat(33), "command=disconnect_phone\n"), Malformed),
            (request("1", ""), Malformed),
            (request("1", "command=reboot\n"), UnknownCommand),
            (request("1", "command=disconnect_phone\n\n"), Malformed),
            (request("1", "command=disconnect_phone\nextra=1\n"), Malformed),
            (request("1", "command=disconnect_phone\ncommand=disconnect_phone\n"), Malformed),
            (request("1", "id=2\ncommand=disconnect_phone\n"), Malformed),
            (request("1", &format!("command=disconnect_phone\nmac={MAC}\n")), Malformed),
            (request("1", "command=forget_phone\n"), Malformed),
            (request("1", "command=forget_phone\nmac=00:00:00:00:00:00\n"), InvalidAddress),
            (request("1", "command=forget_phone\nmac=$(reboot)\n"), InvalidAddress),
            (
                request("1", &format!("command=set_phone_priority\nmac={MAC}\nmac={MAC}\n")),
                InvalidAddress,
            ),
            (
                request("1", &format!("command=set_phone_priority\n{}", format!("mac={MAC}\n").repeat(17))),
                Malformed,
            ),
        ] {
            assert_eq!(parse_phone_request(&text).map_err(|r| r.error), Err(error), "{text:?}");
        }
    }

    #[test]
    fn handles_each_id_once_also_after_restart() {
        let dir = persist_file::test_dir("control-replay");
        let path = dir.join(PHONE_CONTROL_FILE_NAME);
        let mut files = PhoneControlFiles::new(&dir);
        assert!(files.poll().is_none());

        fs::write(&path, request("1", "command=disconnect_phone\n")).unwrap();
        assert_eq!(files.poll().unwrap().unwrap().command, PhoneCommand::Disconnect);
        assert!(files.poll().is_none());
        files.complete(Some("1"), Err(PhoneControlError::NoReceiver));
        files.publish(IDLE).unwrap();
        let status = "v1\nid=1\nresult=error\nerror=no_receiver\nuser_disconnected=0\npriority_count=0\nrecent_ids=1\n";
        assert_eq!(fs::read_to_string(dir.join(PHONE_CONTROL_STATUS_FILE_NAME)).unwrap(), status);

        let mut restarted = PhoneControlFiles::new(&dir);
        assert!(restarted.poll().is_none());
        restarted.publish(IDLE).unwrap();
        assert_eq!(fs::read_to_string(dir.join(PHONE_CONTROL_STATUS_FILE_NAME)).unwrap(), status);

        fs::write(&path, request("2", "command=resume_phone_connections\n")).unwrap();
        assert_eq!(restarted.poll().unwrap().unwrap().id, "2");
        fs::remove_dir_all(dir).unwrap();
    }

    /// Writes a request and handles it the way the receiver does. Returns
    /// whether a command would run.
    fn handle(files: &mut PhoneControlFiles, dir: &Path, text: &str) -> bool {
        fs::write(dir.join(PHONE_CONTROL_FILE_NAME), text).unwrap();
        let ran = match files.poll() {
            Some(Ok(request)) => {
                files.complete(Some(&request.id), Ok(()));
                true
            }
            Some(Err(rejected)) => {
                files.complete(rejected.id.as_deref(), Err(rejected.error));
                false
            }
            None => false,
        };
        files.publish(IDLE).unwrap();
        ran
    }

    fn disconnect(id: &str) -> String {
        request(id, "command=disconnect_phone\n")
    }

    fn status_text(dir: &Path) -> String {
        fs::read_to_string(dir.join(PHONE_CONTROL_STATUS_FILE_NAME)).unwrap()
    }

    #[test]
    fn intervening_requests_do_not_allow_a_replay() {
        for (tag, between) in [("valid", disconnect("6")), ("malformed", request("6", "command=reboot\n"))] {
            let dir = persist_file::test_dir(&format!("control-between-{tag}"));
            let mut files = PhoneControlFiles::new(&dir);
            assert!(handle(&mut files, &dir, &disconnect("5")));
            handle(&mut files, &dir, &between);
            assert!(!handle(&mut files, &dir, &disconnect("5")), "{tag}");
            assert!(status_text(&dir).ends_with("recent_ids=5,6\n"), "{tag}");

            let mut restarted = PhoneControlFiles::new(&dir);
            assert!(!handle(&mut restarted, &dir, &disconnect("5")), "{tag}");
            assert!(!handle(&mut restarted, &dir, &disconnect("6")), "{tag}");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn rejection_without_an_id_keeps_remembered_ids() {
        let dir = persist_file::test_dir("control-idless");
        let mut files = PhoneControlFiles::new(&dir);
        assert!(handle(&mut files, &dir, &disconnect("5")));
        let status = status_text(&dir);
        assert!(!handle(&mut files, &dir, "v1\ncommand=disconnect_phone\n"));
        assert_eq!(status_text(&dir), status);
        assert!(!handle(&mut files, &dir, &disconnect("5")));

        assert!(!handle(&mut files, &dir, "garbage"));
        let mut restarted = PhoneControlFiles::new(&dir);
        assert!(!handle(&mut restarted, &dir, "garbage"));
        assert!(!handle(&mut restarted, &dir, &disconnect("5")));
        assert_eq!(status_text(&dir), status);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remembers_only_the_last_sixteen_ids_across_restarts() {
        let dir = persist_file::test_dir("control-bound");
        let mut files = PhoneControlFiles::new(&dir);
        for id in 1..=17 {
            assert!(handle(&mut files, &dir, &disconnect(&id.to_string())));
        }
        let kept: Vec<String> = (2..=17).map(|id| id.to_string()).collect();
        assert!(status_text(&dir).ends_with(&format!("recent_ids={}\n", kept.join(","))));

        let mut restarted = PhoneControlFiles::new(&dir);
        for id in &kept {
            assert!(!handle(&mut restarted, &dir, &disconnect(id)), "{id}");
        }
        assert!(handle(&mut restarted, &dir, &disconnect("1")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_or_invalid_recent_ids_fall_back_to_the_last_id() {
        let too_many = vec!["4"; MAX_RECENT_IDS + 1].join(",");
        for (index, line) in [
            String::new(),
            "recent_ids=4,../x\n".into(),
            "recent_ids=4,,5\n".into(),
            format!("recent_ids={too_many}\n"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = persist_file::test_dir(&format!("control-fallback-{index}"));
            let status = format!("v1\nid=5\nresult=ok\nerror=\n{line}");
            fs::write(dir.join(PHONE_CONTROL_STATUS_FILE_NAME), status).unwrap();
            let mut files = PhoneControlFiles::new(&dir);
            assert!(!handle(&mut files, &dir, &disconnect("5")), "{line:?}");
            assert!(status_text(&dir).ends_with("recent_ids=5\n"), "{line:?}");
            assert!(handle(&mut files, &dir, &disconnect("4")), "{line:?}");
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn ignores_symlinked_and_oversized_requests_and_keeps_symlink_targets() {
        let dir = persist_file::test_dir("control-unsafe");
        let path = dir.join(PHONE_CONTROL_FILE_NAME);
        let victim = dir.join("victim");
        fs::write(&victim, request("1", "command=disconnect_phone\n")).unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        let mut files = PhoneControlFiles::new(&dir);
        assert!(files.poll().is_none());

        fs::remove_file(&path).unwrap();
        fs::write(&path, "x".repeat(9000)).unwrap();
        assert!(files.poll().is_none());

        std::os::unix::fs::symlink(&victim, dir.join(PHONE_CONTROL_STATUS_FILE_NAME)).unwrap();
        assert!(files.publish(IDLE).is_err());
        assert!(files.publish(IDLE).is_ok(), "reported once");
        assert_eq!(fs::read_to_string(&victim).unwrap(), request("1", "command=disconnect_phone\n"));
        fs::remove_dir_all(dir).unwrap();
    }
}
