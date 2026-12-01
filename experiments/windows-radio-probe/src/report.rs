use crate::model::{ProbeReport, Status};

pub fn render_markdown(report: &ProbeReport) -> String {
    let mut out = String::new();
    out.push_str("# Windows Radio Feasibility Probe Report\n\n");
    out.push_str(&format!("- Tool: `{}` v{}\n", report.tool, report.version));
    out.push_str(&format!("- Mode: `{}`\n", report.mode.as_str()));
    out.push_str(&format!("- Platform: `{}`\n", report.platform));
    out.push_str("- Scope: public Microsoft documentation review + offline capability model; live checks are explicit opt-in only.\n");
    out.push_str("- Safety: no radio changes, no device pairing, no credentials, no private files.\n\n");

    let counts = report.counts();
    out.push_str("## Summary\n\n");
    out.push_str("| Status | Count |\n|---|---:|\n");
    out.push_str(&format!("| DOCUMENTED | {} |\n", counts.documented));
    out.push_str(&format!("| CONDITIONAL | {} |\n", counts.conditional));
    out.push_str(&format!("| UNSUPPORTED | {} |\n", counts.unsupported));
    out.push_str(&format!("| UNKNOWN | {} |\n", counts.unknown));
    out.push_str(&format!("| OBSERVED | {} |\n", counts.observed));
    out.push_str(&format!("| NOT_OBSERVED | {} |\n", counts.not_observed));
    out.push_str(&format!("| NOT_PROBED | {} |\n", counts.not_probed));
    out.push('\n');

    out.push_str("## Checks\n\n");
    for check in &report.checks {
        out.push_str(&format!(
            "### [{}] {} — {}\n\n",
            check.status, check.id, check.title
        ));
        out.push_str(&format!("- Area: `{}`\n", check.area));
        out.push_str(&format!("- Summary: {}\n", check.summary));
        if !check.details.is_empty() {
            out.push_str("- Details:\n");
            for detail in &check.details {
                out.push_str(&format!("  - {}\n", detail));
            }
        }
        if !check.docs.is_empty() {
            out.push_str("- Public docs:\n");
            for doc in &check.docs {
                out.push_str(&format!("  - [{}]({})\n", doc.title, doc.url));
            }
        }
        out.push('\n');
    }

    if !report.notes.is_empty() {
        out.push_str("## Notes\n\n");
        for note in &report.notes {
            out.push_str(&format!("- {}\n", note));
        }
        out.push('\n');
    }

    out.push_str("## Exact Limitations (public-doc based)\n\n");
    out.push_str(&render_limitations(report));
    out.push('\n');

    out
}

fn render_limitations(report: &ProbeReport) -> String {
    let mut out = String::new();
    let mut any = false;
    for check in &report.checks {
        if matches!(check.status, Status::Conditional | Status::Unsupported | Status::Unknown) {
            any = true;
            out.push_str(&format!("- **{}** (`{}`): {}\n", check.title, check.status, check.summary));
        }
    }
    if !any {
        out.push_str("- No limitations recorded.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Check, ProbeMode, ProbeReport, Status};

    #[test]
    fn renders_summary_and_limitations() {
        let report = ProbeReport::new(
            ProbeMode::Offline,
            "test-os",
            vec![
                Check::new("a", "area", "A", Status::Documented, "ok"),
                Check::new("b", "area", "B", Status::Conditional, "careful").detail("d1"),
            ],
        )
        .note("n1");
        let md = render_markdown(&report);
        assert!(md.contains("# Windows Radio Feasibility Probe Report"));
        assert!(md.contains("| DOCUMENTED | 1 |"));
        assert!(md.contains("| CONDITIONAL | 1 |"));
        assert!(md.contains("### [CONDITIONAL] b — B"));
        assert!(md.contains("## Exact Limitations"));
        assert!(md.contains("**B** (`CONDITIONAL`)"));
        assert!(md.contains("- n1"));
    }
}
