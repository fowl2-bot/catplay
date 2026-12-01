use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Public API exists and the required capability is documented.
    Documented,
    /// Public API exists but has important constraints for this use case.
    Conditional,
    /// No public API / not supported for this use case based on public docs.
    Unsupported,
    /// Could not be confirmed from public docs or offline checks alone.
    Unknown,
    /// Live probe observed the capability on this machine.
    Observed,
    /// Live probe observed the capability is unavailable on this machine.
    NotObserved,
    /// Live probe was not run (default, safe).
    NotProbed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Documented => "DOCUMENTED",
            Status::Conditional => "CONDITIONAL",
            Status::Unsupported => "UNSUPPORTED",
            Status::Unknown => "UNKNOWN",
            Status::Observed => "OBSERVED",
            Status::NotObserved => "NOT_OBSERVED",
            Status::NotProbed => "NOT_PROBED",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocRef {
    pub title: &'static str,
    pub url: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: &'static str,
    pub area: &'static str,
    pub title: &'static str,
    pub status: Status,
    pub summary: &'static str,
    pub details: Vec<String>,
    pub docs: Vec<DocRef>,
}

impl Check {
    pub fn new(
        id: &'static str,
        area: &'static str,
        title: &'static str,
        status: Status,
        summary: &'static str,
    ) -> Self {
        Self {
            id,
            area,
            title,
            status,
            summary,
            details: Vec::new(),
            docs: Vec::new(),
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }

    pub fn doc(mut self, title: &'static str, url: &'static str) -> Self {
        self.docs.push(DocRef { title, url });
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub tool: &'static str,
    pub version: &'static str,
    pub mode: ProbeMode,
    pub platform: String,
    pub checks: Vec<Check>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    Offline,
    LiveOptIn,
}

impl ProbeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ProbeMode::Offline => "offline",
            ProbeMode::LiveOptIn => "live-opt-in",
        }
    }
}

impl ProbeReport {
    pub fn new(mode: ProbeMode, platform: impl Into<String>, checks: Vec<Check>) -> Self {
        Self {
            tool: "windows-radio-probe",
            version: env!("CARGO_PKG_VERSION"),
            mode,
            platform: platform.into(),
            checks,
            notes: Vec::new(),
        }
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn counts(&self) -> StatusCounts {
        let mut counts = StatusCounts::default();
        for check in &self.checks {
            match check.status {
                Status::Documented => counts.documented += 1,
                Status::Conditional => counts.conditional += 1,
                Status::Unsupported => counts.unsupported += 1,
                Status::Unknown => counts.unknown += 1,
                Status::Observed => counts.observed += 1,
                Status::NotObserved => counts.not_observed += 1,
                Status::NotProbed => counts.not_probed += 1,
            }
        }
        counts
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub documented: usize,
    pub conditional: usize,
    pub unsupported: usize,
    pub unknown: usize,
    pub observed: usize,
    pub not_observed: usize,
    pub not_probed: usize,
}
