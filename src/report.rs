use crate::breaks::BreakTotals;
use crate::sources::{ScanDiagnostics, Session};
use crate::text::{self, cell, clip, fmt_date, human_tok, percent, short_cwd, MAX_WIDTH};
use jiff::Timestamp;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

pub fn filter_recent(sessions: Vec<Session>, since: Timestamp) -> Vec<Session> {
    sessions
        .into_iter()
        .filter(|s| s.activity_at().map(|t| t >= since).unwrap_or(true))
        .collect()
}

/// Log values are untrusted, so report totals must saturate rather than wrap.
pub fn saturating_sum(values: impl Iterator<Item = u64>) -> u64 {
    values.fold(0, u64::saturating_add)
}

/// Positions of `sessions` in report order, most expensive first.
pub fn ranked_order(sessions: &[Session]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sessions.len()).collect();
    order.sort_by(|&a, &b| {
        let (a, b) = (&sessions[a], &sessions[b]);
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.total_tokens().cmp(&a.total_tokens()))
            .then_with(|| b.activity_at().cmp(&a.activity_at()))
            .then_with(|| a.cwd.cmp(&b.cwd))
    });
    order
}

fn ranked_sessions(sessions: &[Session]) -> Vec<&Session> {
    let order = ranked_order(sessions);
    order.into_iter().map(|n| &sessions[n]).collect()
}

/// Shortest id prefixes, at least eight characters, that `autopsy` can resolve.
/// Ids of up to twelve characters stay whole. Two logs with the same id cannot
/// be told apart by id; use the rank for those.
pub fn short_ids(sessions: &[Session]) -> Vec<String> {
    let common = |a: &str, b: &str| a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let mut sorted: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    sessions
        .iter()
        .map(|s| {
            let id = s.id.as_str();
            if id.chars().count() <= 12 {
                return id.to_string();
            }
            let place = sorted.partition_point(|other| *other < id);
            let before = place.checked_sub(1).map(|n| sorted[n]);
            let after = sorted.get(place + 1).copied();
            let shared = before
                .into_iter()
                .chain(after)
                .map(|other| common(other, id));
            let least = if id.starts_with("agent-") { 12 } else { 8 };
            let length = shared.max().map_or(least, |n| least.max(n + 1));
            id.chars().take(length).collect()
        })
        .collect()
}

/// Known cost held by the most expensive sessions.
#[derive(Debug, Serialize)]
struct Concentration {
    top_3_share: f64,
    top_10_share: f64,
}

/// ensures: `None` without known cost; otherwise 0 < top 3 <= top 10 <= 1.
fn concentration(sessions: &[Session]) -> Option<Concentration> {
    let mut costs: Vec<f64> = sessions.iter().map(|s| s.cost_usd).collect();
    costs.sort_by(|a, b| b.total_cmp(a));
    let total: f64 = costs.iter().sum();
    let top = |n: usize| (costs.iter().take(n).sum::<f64>() / total).min(1.0);
    (total > 0.0).then(|| Concentration {
        top_3_share: top(3),
        top_10_share: top(10),
    })
}

/// Facts every JSON report repeats: what was read and what the numbers mean.
#[derive(Debug, Serialize)]
pub struct Context<'a> {
    pub generated_at: Timestamp,
    pub window_days: i64,
    window_basis: &'static str,
    cost_basis: &'static str,
    data_source: &'static str,
    billing_status: &'static str,
    quota_status: &'static str,
    scan: Option<&'a ScanDiagnostics>,
}

impl<'a> Context<'a> {
    pub fn new(
        window_days: i64,
        generated_at: Timestamp,
        scan: Option<&'a ScanDiagnostics>,
    ) -> Self {
        Context {
            generated_at,
            window_days,
            window_basis: "full_sessions_with_recent_filesystem_activity",
            cost_basis: "standard_api_rate_known_subtotal",
            data_source: if scan.is_some() {
                "local_logs"
            } else {
                "synthetic"
            },
            billing_status: "not_observed",
            quota_status: "not_observed",
            scan,
        }
    }

    pub fn render_partial_input(&self, out: &mut String) {
        if let Some(d) = self.scan {
            if d.io_errors > 0 || d.malformed_lines > 0 {
                let _ = writeln!(
                    out,
                    "Partial input: {} I/O errors, {} malformed lines; totals may be low.",
                    d.io_errors, d.malformed_lines
                );
            }
        }
    }

    pub fn render_demo_note(&self, out: &mut String) {
        if self.scan.is_none() {
            let _ = writeln!(out, "Synthetic demo — no local logs scanned.");
        }
    }
}
#[derive(Debug, Default, Serialize)]
struct ReportSummary {
    session_count: usize,
    total_cost_usd: f64,
    total_tokens: u64,
    unpriced_sessions: usize,
    unpriced_tokens: u64,
    unpriced_models: BTreeSet<String>,
    redundant_reads: u64,
}

impl ReportSummary {
    fn add(&mut self, session: &Session) {
        self.session_count += 1;
        self.total_cost_usd += session.cost_usd;
        self.total_tokens = self.total_tokens.saturating_add(session.total_tokens());
        self.unpriced_sessions += if session.priced { 0 } else { 1 };
        self.unpriced_tokens = self.unpriced_tokens.saturating_add(session.unpriced_tokens);
        self.unpriced_models
            .extend(session.unpriced_models.iter().cloned());
        self.redundant_reads = self.redundant_reads.saturating_add(session.reread_extras);
    }
}

#[derive(Debug, Serialize)]
struct SourceSummary {
    source: &'static str,
    #[serde(flatten)]
    totals: ReportSummary,
}

#[derive(Debug, Serialize)]
struct Summary {
    #[serde(flatten)]
    totals: ReportSummary,
    /// Claude main sessions only; not measured for Codex.
    cold_cache_breaks: BreakTotals,
    concentration: Option<Concentration>,
}

#[derive(Debug, Serialize)]
struct JsonReport<'a> {
    #[serde(flatten)]
    context: Context<'a>,
    summary: Summary,
    sources: Vec<SourceSummary>,
    sessions: Vec<&'a Session>,
}

fn build_json_report<'a>(
    sessions: &'a [Session],
    days: i64,
    generated_at: Timestamp,
    diagnostics: Option<&'a ScanDiagnostics>,
) -> JsonReport<'a> {
    let mut summary = ReportSummary::default();
    let mut by_source: BTreeMap<&'static str, ReportSummary> = BTreeMap::new();
    for session in sessions {
        summary.add(session);
        by_source.entry(session.source).or_default().add(session);
    }

    JsonReport {
        context: Context::new(days, generated_at, diagnostics),
        summary: Summary {
            totals: summary,
            cold_cache_breaks: BreakTotals::of_sessions(sessions),
            concentration: concentration(sessions),
        },
        sources: by_source
            .into_iter()
            .map(|(source, totals)| SourceSummary { source, totals })
            .collect(),
        sessions: ranked_sessions(sessions),
    }
}

pub fn print_json(
    sessions: &[Session],
    days: i64,
    generated_at: Timestamp,
    diagnostics: Option<&ScanDiagnostics>,
) -> anyhow::Result<()> {
    text::print_json(&build_json_report(
        sessions,
        days,
        generated_at,
        diagnostics,
    ))
}
#[cfg(test)]
pub fn json(
    sessions: &[Session],
    days: i64,
    generated_at: Timestamp,
    diagnostics: Option<&ScanDiagnostics>,
) -> serde_json::Result<String> {
    serde_json::to_string(&build_json_report(
        sessions,
        days,
        generated_at,
        diagnostics,
    ))
}

pub fn render_table(
    sessions: &[Session],
    days: i64,
    generated_at: Timestamp,
    diagnostics: Option<&ScanDiagnostics>,
) -> Result<String, std::fmt::Error> {
    let mut out = String::new();
    let total_cost: f64 = sessions.iter().map(|s| s.cost_usd).sum();
    let total_tokens = saturating_sum(sessions.iter().map(Session::total_tokens));
    let unpriced = sessions.iter().filter(|s| !s.priced).count();

    writeln!(
        out,
        "tokenautopsy — active in last {} days — {} sessions, ${:.2} known subtotal, {} tokens",
        days,
        sessions.len(),
        total_cost,
        human_tok(total_tokens)
    )?;
    writeln!(
        out,
        "Snapshot: {} — full-session totals, not period-only spend",
        generated_at
    )?;
    writeln!(
        out,
        "Estimates at standard API rates; actual bill and provider quota not observed."
    )?;
    if let Some(diagnostics) = diagnostics {
        writeln!(out, "{}", diagnostics.summary())?;
    } else {
        writeln!(out, "Synthetic demo — no local logs scanned.")?;
    }
    if unpriced > 0 {
        let tokens = saturating_sum(sessions.iter().map(|s| s.unpriced_tokens));
        let models: BTreeSet<&str> = sessions
            .iter()
            .flat_map(|s| s.unpriced_models.iter().map(String::as_str))
            .collect();
        writeln!(out, "Pricing incomplete: {unpriced} sessions / {tokens} tokens unpriced (+? means unknown, not free).")?;
        writeln!(
            out,
            "Unpriced models: {}",
            models.into_iter().collect::<Vec<_>>().join(", ")
        )?;
    }

    let by_source: Vec<(&'static str, f64, u64)> = {
        let mut acc: Vec<(&'static str, f64, u64)> = vec![("claude", 0.0, 0), ("codex", 0.0, 0)];
        for s in sessions {
            let e = acc.iter_mut().find(|x| x.0 == s.source);
            if let Some(e) = e {
                e.1 += s.cost_usd;
                e.2 = e.2.saturating_add(s.total_tokens());
            }
        }
        acc
    };
    for (src, cost, tok) in by_source {
        if tok > 0 || cost > 0.0 {
            writeln!(
                out,
                "  {:<8} ${:>8.2} known subtotal   {:>10} tok",
                src,
                cost,
                human_tok(tok)
            )?;
        }
    }

    if let (Some(top), true) = (concentration(sessions), sessions.len() > 3) {
        writeln!(
            out,
            "Top 3 sessions: {} of known cost. Top 10: {}.",
            percent(top.top_3_share),
            percent(top.top_10_share)
        )?;
    }
    let breaks = BreakTotals::of_sessions(sessions);
    if breaks.count > 0 {
        writeln!(
            out,
            "Cold-cache returns: {}, estimated extra {} (details: tokenautopsy breaks)",
            breaks.count,
            breaks.cost_label()
        )?;
    }

    let mut waste: Vec<&Session> = sessions.iter().filter(|s| s.reread_extras > 0).collect();
    waste.sort_by_key(|s| std::cmp::Reverse(s.reread_extras));
    if !waste.is_empty() {
        writeln!(
            out,
            "\nrepeat-read signals (same path; not proof of waste):"
        )?;
        for s in waste.iter().take(5) {
            writeln!(
                out,
                "  {} {:<6} {:<16} {} repeated reads  top: {} x{}  ({})",
                fmt_date(s.activity_at()),
                s.source,
                s.model.chars().take(16).collect::<String>(),
                s.reread_extras,
                short_cwd(&s.top_reread_file)
                    .chars()
                    .take(30)
                    .collect::<String>(),
                s.top_reread_count,
                s.cost_label()
            )?;
        }
    }

    let ids = short_ids(sessions);
    let order = ranked_order(sessions);
    let shown = &order[..order.len().min(15)];
    let id_width = shown.iter().map(|&n| text::width(&ids[n])).max();
    let id_width = id_width.unwrap_or(0).max("SESSION".len());
    writeln!(out)?;
    writeln!(
        out,
        "{:>2} {} {:<11} {:<6} {:<17} {:>10} {:>6} {:>6} {:>7}  CWD",
        "#",
        cell("SESSION", id_width),
        "ACTIVE",
        "SRC",
        "MODEL",
        "EST. COST",
        "TOKENS",
        "CACHE%",
        "RE-READ"
    )?;
    let cwd_width = MAX_WIDTH.saturating_sub(75 + id_width).max(12);
    for (rank, &n) in shown.iter().enumerate() {
        let s = &sessions[n];
        writeln!(
            out,
            "{:>2} {} {:<11} {:<6} {} {:>10} {:>6} {:>5.0}% {:>7}  {}",
            rank + 1,
            cell(&ids[n], id_width),
            fmt_date(s.activity_at()),
            s.source,
            cell(&s.model, 17),
            s.cost_label(),
            human_tok(s.total_tokens()),
            s.cache_share() * 100.0,
            s.reread_extras,
            clip(&short_cwd(&s.cwd), cwd_width)
        )?;
    }
    writeln!(
        out,
        "\nWhy one session cost that much: tokenautopsy autopsy <SESSION or #>"
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_filter_uses_last_activity_instead_of_start_time() {
        let now = Timestamp::now();
        let since = now - jiff::SignedDuration::from_hours(24 * 7);
        let mut sessions = crate::demo::demo_sessions(now);
        sessions[0].started = Some(now - jiff::SignedDuration::from_hours(24 * 30));
        sessions[0].updated = Some(now - jiff::SignedDuration::from_hours(1));
        sessions[1].started = Some(now - jiff::SignedDuration::from_hours(24 * 30));
        sessions[1].updated = Some(now - jiff::SignedDuration::from_hours(24 * 8));

        let filtered = filter_recent(sessions, since);

        assert_eq!(filtered.len(), 4);
        assert!(filtered.iter().any(|s| s.cwd == "/work/checkout"));
        assert!(!filtered.iter().any(|s| s.cwd == "/work/api"));
    }

    #[test]
    fn json_report_has_deterministic_totals_and_cost_ranking() {
        let now = Timestamp::now();
        let sessions = crate::demo::demo_sessions(now);

        let value = serde_json::to_value(build_json_report(&sessions, 7, now, None)).unwrap();

        assert_eq!(value["window_days"], 7);
        assert_eq!(value["summary"]["session_count"], 5);
        let extras: u64 = sessions.iter().map(|s| s.reread_extras).sum();
        assert!(extras > 0);
        assert_eq!(value["summary"]["redundant_reads"], extras);
        assert_eq!(value["sessions"][0]["cwd"], "/work/checkout");
        assert_eq!(value["sources"][0]["source"], "claude");
        assert_eq!(value["sources"][1]["source"], "codex");
        assert_eq!(value["data_source"], "synthetic");
        assert!(value["scan"].is_null());
    }

    #[test]
    fn json_report_discloses_unknown_prices_and_scan_errors() {
        let now = Timestamp::now();
        let mut sessions = crate::demo::demo_sessions(now);
        sessions[0].priced = false;
        sessions[0].unpriced_models = vec!["unknown-model".into()];
        sessions[0].unpriced_tokens = 120;
        let diagnostics = ScanDiagnostics {
            malformed_lines: 2,
            io_errors: 1,
            duplicate_usage_records: 3,
            ..Default::default()
        };
        let value =
            serde_json::to_value(build_json_report(&sessions, 7, now, Some(&diagnostics))).unwrap();
        assert_eq!(value["cost_basis"], "standard_api_rate_known_subtotal");
        assert_eq!(
            value["window_basis"],
            "full_sessions_with_recent_filesystem_activity"
        );
        assert_eq!(value["billing_status"], "not_observed");
        assert_eq!(value["quota_status"], "not_observed");
        assert_eq!(value["summary"]["unpriced_sessions"], 1);
        assert_eq!(value["summary"]["unpriced_tokens"], 120);
        assert_eq!(value["summary"]["unpriced_models"][0], "unknown-model");
        assert_eq!(value["scan"]["malformed_lines"], 2);
        assert_eq!(value["scan"]["io_errors"], 1);
        assert_eq!(value["scan"]["duplicate_usage_records"], 3);
        assert!(diagnostics
            .summary()
            .ends_with(", 3 duplicate usage records skipped"));
        assert!(!ScanDiagnostics::default().summary().contains("duplicate"));
    }

    #[test]
    fn report_totals_saturate_instead_of_overflowing() {
        let now = Timestamp::now();
        let mut sessions = crate::demo::demo_sessions(now);
        for session in &mut sessions {
            session.input_tokens = u64::MAX;
            session.unpriced_tokens = u64::MAX;
        }
        let report = build_json_report(&sessions, 7, now, None);
        assert_eq!(report.summary.totals.total_tokens, u64::MAX);
        assert_eq!(report.summary.totals.unpriced_tokens, u64::MAX);
    }
}
