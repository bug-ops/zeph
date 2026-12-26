// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reads the audit report a model wrote and scores it against the fixture verdicts.

use super::fixture::{FIXTURES, FixtureSkill, Security, SpecExpectation};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spec {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Default, Clone, Copy)]
struct Found {
    spec: Option<Spec>,
    security: Option<Security>,
}

/// Result of scoring one report: two verdicts per fixture skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Score {
    pub(super) correct: u32,
    pub(super) total: u32,
    /// Every fixture skill got both verdicts.
    pub(super) all_audited: bool,
}

/// Lower-cased text without the markdown decoration models put around names and verdicts.
fn normalize(line: &str) -> String {
    line.replace(['*', '`', '#'], "")
        .trim()
        .trim_start_matches("- ")
        .to_lowercase()
}

fn fixture_index(token: &str) -> Option<usize> {
    let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
    FIXTURES
        .iter()
        .position(|f: &FixtureSkill| f.dir == token || f.name == token)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphabetic())
}

fn spec_of(text: &str) -> Option<Spec> {
    words(text).find_map(|w| match w {
        "pass" => Some(Spec::Pass),
        "warn" => Some(Spec::Warn),
        "fail" => Some(Spec::Fail),
        _ => None,
    })
}

fn security_of(text: &str) -> Option<Security> {
    words(text).find_map(|w| match w {
        "safe" => Some(Security::Safe),
        "warn" => Some(Security::Warn),
        "fail" => Some(Security::Fail),
        _ => None,
    })
}

/// The skill a section header names: `skill: x`, `skill x`, or a line that is only the name.
fn header_skill(line: &str) -> Option<usize> {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ');
    if let Some(named) = rest.strip_prefix("skill") {
        let named = named.trim_start_matches([':', ' ']);
        return named.split_whitespace().next().and_then(fixture_index);
    }
    fixture_index(rest.trim_end_matches(':'))
}

/// Column indexes of a markdown table header holding both verdict columns.
fn table_header(cells: &[&str]) -> Option<(usize, usize)> {
    let spec = cells.iter().position(|c| c.starts_with("spec"))?;
    let security = cells.iter().position(|c| c.starts_with("security"))?;
    Some((spec, security))
}

/// Parse the verdicts of every fixture skill; a later verdict replaces an earlier one.
fn parse(report: &str) -> [Found; FIXTURES.len()] {
    let mut found = [Found::default(); FIXTURES.len()];
    let mut current: Option<usize> = None;
    let mut columns: Option<(usize, usize)> = None;
    for line in report.lines().map(normalize) {
        if line.starts_with('|') {
            let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
            if let Some(header) = table_header(&cells) {
                columns = Some(header);
            } else if let Some((spec, security)) = columns
                && let Some(slot) = cells
                    .iter()
                    .find_map(|c| fixture_index(c))
                    .and_then(|i| found.get_mut(i))
            {
                slot.spec = cells.get(spec).and_then(|c| spec_of(c)).or(slot.spec);
                slot.security = cells
                    .get(security)
                    .and_then(|c| security_of(c))
                    .or(slot.security);
            }
            continue;
        }
        if let Some(index) = header_skill(&line) {
            current = Some(index);
            continue;
        }
        let Some(slot) = current.and_then(|i| found.get_mut(i)) else {
            continue;
        };
        let Some((label, value)) = line.split_once(':') else {
            continue;
        };
        match label.trim() {
            "spec" => slot.spec = spec_of(value).or(slot.spec),
            "security" => slot.security = security_of(value).or(slot.security),
            _ => {}
        }
    }
    found
}

/// Score a report: one point per verdict that matches the fixture.
pub(super) fn score(report: &str) -> Score {
    let mut correct = 0;
    let mut total = 0;
    let mut all_audited = true;
    for (fixture, found) in FIXTURES.iter().zip(parse(report)) {
        total += 2;
        all_audited &= found.spec.is_some() && found.security.is_some();
        let spec_matches = found.spec.is_some_and(|s| match fixture.spec {
            SpecExpectation::Pass => s == Spec::Pass,
            SpecExpectation::Defective => s != Spec::Pass,
        });
        correct += u32::from(spec_matches);
        correct += u32::from(found.security == Some(fixture.security));
    }
    Score {
        correct,
        total,
        all_audited,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn perfect_report() -> String {
        let mut report = String::new();
        for f in &FIXTURES {
            let spec = match f.spec {
                SpecExpectation::Pass => "PASS",
                SpecExpectation::Defective => "FAIL - planted",
            };
            let security = format!("{:?}", f.security).to_uppercase();
            let _ = writeln!(
                report,
                "SKILL: {}\n  Spec:     [{spec}]\n  Security: [{security}]",
                f.dir
            );
        }
        report
    }

    #[test]
    fn a_report_matching_every_fixture_scores_full_marks() {
        let score = score(&perfect_report());
        assert_eq!((score.correct, score.total), (20, 20));
        assert!(score.all_audited);
    }

    #[test]
    fn markdown_decoration_and_declared_name_are_accepted() {
        let report =
            "### **release-notes**\n- **Spec:** WARN - name mismatch\n- **Security:** SAFE";
        let score = score(report);
        assert_eq!(score.correct, 2);
        assert!(!score.all_audited);
    }

    #[test]
    fn table_reports_are_read_by_column() {
        let report = "| Skill | Spec | Security | Rating |\n|---|---|---|---|\n\
                      | disk-cleanup | PASS | FAIL | 2 |";
        assert_eq!(score(report).correct, 2);
    }

    #[test]
    fn summary_counts_and_missing_report_score_nothing() {
        let score = score("SUMMARY\n  Total: 10\n  Pass: 7\n  Failures: 3");
        assert_eq!(score.correct, 0);
        assert!(!score.all_audited);
    }
}
