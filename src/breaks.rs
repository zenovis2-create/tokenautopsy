//! `tokenautopsy breaks`: what coming back to an expired Claude prompt cache cost.
use crate::pricing;
use crate::report::{short_ids, Context};
use crate::sources::{Response, ScanDiagnostics, Session};
use crate::text::{
    self, cell, dollars, duration, fmt_date, human_tok, percent, plural, short_cwd, Paint,
    MAX_WIDTH,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::fmt::Write;

const SHORT_TTL_SECONDS: i64 = 5 * 60;
const LONG_TTL_SECONDS: i64 = 60 * 60;
/// Smaller writes are ordinary new context, not a rebuilt history.
const MIN_REBUILD_TOKENS: u64 = 20_000;
const ROWS: usize = 10;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Break {
    /// When the returning response was logged.
    pub at: DateTime<Utc>,
    pub away_seconds: i64,
    pub cache_ttl_seconds: i64,
    pub model: String,
    pub rebuilt_tokens: u64,
    /// `None` when the model has no verified price.
    pub extra_cost_usd: Option<f64>,
}

/// Find returns to an expired cache in one conversation.
///
/// requires: deduplicated responses of one session, in any order.
/// ensures:
/// - the result does not depend on the order of `responses`;
/// - a break is a gap between consecutive responses longer than the lifetime of
///   the live cache (one hour if the latest cache-writing response wrote mostly
///   one-hour tokens, otherwise five minutes), after which at least
///   `MIN_REBUILD_TOKENS` of the earlier context were written again;
/// - context still served from the cache, a changed model and a context cut to
///   less than half (compacted or cleared) are not rebuilds, see `rebuilt`;
/// - rebuilt tokens never exceed what the returning response wrote or what the
///   previous one had in context, so per session 0 <= extra cost <= cache-write
///   cost;
/// - missing, equal or backwards timestamps never create a break: undated
///   responses cannot be placed and are left out, the rest are sorted.
///
/// invariants: no panic, no overflow. Subagent responses inside the log and
///   local notices without any prompt use no part of this cache: skipped.
///
/// A gap is measured between logged responses, so it can include a tool that ran
/// for a long time. A resumed log starts without a previous response, so the
/// rebuild at its very start is not counted.
pub fn find_breaks(responses: &[Response]) -> Vec<Break> {
    let mut timeline: Vec<(DateTime<Utc>, &Response)> = responses
        .iter()
        .filter(|r| !r.sidechain && r.usage.prompt_tokens() > 0)
        .filter_map(|r| Some((r.at?, r)))
        .collect();
    timeline.sort_by_key(|(at, r)| (*at, r.usage, r.model.as_str()));

    let mut breaks = Vec::new();
    let mut ttl = SHORT_TTL_SECONDS;
    for (n, (at, response)) in timeline.iter().enumerate() {
        let usage = &response.usage;
        if let Some((previous_at, previous)) = n.checked_sub(1).map(|p| &timeline[p]) {
            let away = at.signed_duration_since(previous_at);
            let rebuilt = rebuilt(previous, response);
            if away > chrono::Duration::seconds(ttl) && rebuilt >= MIN_REBUILD_TOKENS {
                breaks.push(Break {
                    at: *at,
                    away_seconds: away.num_seconds(),
                    cache_ttl_seconds: ttl,
                    model: response.model.clone(),
                    rebuilt_tokens: rebuilt,
                    extra_cost_usd: pricing::write_over_read(&response.model, usage, rebuilt),
                });
            }
        }
        if usage.total_cache_write() > 0 {
            ttl = if usage.cache_write_long > usage.cache_write {
                LONG_TTL_SECONDS
            } else {
                SHORT_TTL_SECONDS
            };
        }
    }
    breaks
}

/// Tokens of the previous context that `response` had to write to the cache again.
///
/// ensures: 0 when the model changed (each model has its own cache, so the write
///   was due anyway) or when less than half of the previous context is left (new
///   history after /compact or /clear); otherwise at most what was written and at
///   most the part of the previous context that was not read from the cache.
fn rebuilt(previous: &Response, response: &Response) -> u64 {
    let before = previous.usage.prompt_tokens();
    let now = response.usage.prompt_tokens();
    if !pricing::same_model(&previous.model, &response.model) || now.saturating_mul(2) < before {
        return 0;
    }
    let not_served = before.saturating_sub(response.usage.cache_read);
    response.usage.total_cache_write().min(not_served)
}

/// Breaks of a Claude main session; none for subagent logs and Codex.
pub fn session_breaks(session: &Session) -> Vec<Break> {
    match &session.detail {
        Some(detail) if !session.subagent => find_breaks(&detail.responses),
        _ => Vec::new(),
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct BreakTotals {
    pub count: usize,
    pub unpriced_count: usize,
    pub rebuilt_tokens: u64,
    pub extra_cost_usd: f64,
}

impl BreakTotals {
    pub fn of<'a>(breaks: impl IntoIterator<Item = &'a Break>) -> Self {
        let mut totals = Self::default();
        for b in breaks {
            totals.count += 1;
            totals.unpriced_count += usize::from(b.extra_cost_usd.is_none());
            totals.rebuilt_tokens = totals.rebuilt_tokens.saturating_add(b.rebuilt_tokens);
            totals.extra_cost_usd += b.extra_cost_usd.unwrap_or(0.0);
        }
        totals
    }

    pub fn of_sessions(sessions: &[Session]) -> Self {
        Self::of(&sessions.iter().flat_map(session_breaks).collect::<Vec<_>>())
    }

    pub fn cost_label(&self) -> String {
        dollars(self.extra_cost_usd, self.unpriced_count == 0)
    }
}

#[derive(Serialize)]
struct Row<'a> {
    session_id: &'a str,
    #[serde(skip)]
    short_id: String,
    cwd: &'a str,
    #[serde(flatten)]
    found: Break,
}

#[derive(Serialize)]
pub struct BreaksReport<'a> {
    #[serde(flatten)]
    context: Context<'a>,
    summary: BreakTotals,
    sessions_with_breaks: usize,
    known_claude_cost_usd: f64,
    share_of_known_claude_cost: f64,
    gap_basis: &'static str,
    /// "not_measured" when Codex sessions are in the window.
    codex: Option<&'static str>,
    breaks: Vec<Row<'a>>,
}

pub fn build<'a>(
    sessions: &'a [Session],
    days: i64,
    generated_at: DateTime<Utc>,
    diagnostics: Option<&'a ScanDiagnostics>,
) -> BreaksReport<'a> {
    let ids = short_ids(sessions);
    let mut sessions_with_breaks = 0;
    let mut breaks = Vec::new();
    for (session, short_id) in sessions.iter().zip(ids) {
        let found = session_breaks(session);
        sessions_with_breaks += usize::from(!found.is_empty());
        breaks.extend(found.into_iter().map(|found| Row {
            session_id: &session.id,
            short_id: short_id.clone(),
            cwd: &session.cwd,
            found,
        }));
    }
    // Unknown cost sorts last; time and id make the order reproducible.
    breaks.sort_by(|a, b| {
        let cost = |row: &Row| row.found.extra_cost_usd.unwrap_or(-1.0);
        cost(b)
            .total_cmp(&cost(a))
            .then_with(|| a.found.at.cmp(&b.found.at))
            .then_with(|| a.session_id.cmp(b.session_id))
    });
    let summary = BreakTotals::of(breaks.iter().map(|row| &row.found));
    let known_claude_cost_usd = sessions
        .iter()
        .filter(|s| s.source == "claude")
        .map(|s| s.cost_usd)
        .sum();
    BreaksReport {
        context: Context::new(days, generated_at, diagnostics),
        sessions_with_breaks,
        known_claude_cost_usd,
        share_of_known_claude_cost: text::share(summary.extra_cost_usd, known_claude_cost_usd),
        summary,
        gap_basis: "between_logged_responses_may_include_long_running_tools",
        codex: sessions
            .iter()
            .any(|s| s.source == "codex")
            .then_some("not_measured"),
        breaks,
    }
}

impl BreaksReport<'_> {
    /// ensures: no line is wider than `MAX_WIDTH` columns (without colour codes).
    pub fn render(&self, paint: Paint) -> String {
        let mut out = String::new();
        let days = self.context.window_days;
        let total = &self.summary;
        if total.count == 0 {
            let line =
                format!("No cold-cache returns found in sessions active in the last {days} days.");
            let _ = writeln!(out, "{}", paint.bold(&line));
        } else {
            let line = format!(
                "You came back to a cold cache {} in sessions active in the last {days} days.",
                plural(total.count, "time")
            );
            let _ = writeln!(out, "{}", paint.bold(&line));
            let line = format!(
                "Estimated extra: {} ({} of known Claude cost).",
                total.cost_label(),
                percent(self.share_of_known_claude_cost)
            );
            let _ = writeln!(out, "{}", paint.bold(&line));
        }
        if total.unpriced_count > 0 {
            let _ = writeln!(
                out,
                "{} used a model without a verified price (+? means unknown, not free).",
                plural(total.unpriced_count, "break")
            );
        }
        self.context.render_partial_input(&mut out);

        if total.count > 0 {
            let shown = &self.breaks[..self.breaks.len().min(ROWS)];
            let id_width = shown.iter().map(|r| text::width(&r.short_id)).max();
            let id_width = id_width.unwrap_or(0).max("SESSION".len());
            let header = format!(
                "{:<11}  {:>8}  {:>5}  {:>8}  {:>9}  {}  PROJECT",
                "WHEN (UTC)",
                "AWAY",
                "CACHE",
                "REBUILT",
                "EXTRA",
                cell("SESSION", id_width),
            );
            let project_width = MAX_WIDTH.saturating_sub(53 + id_width);
            let _ = writeln!(out, "\n{}", paint.head(&header));
            for row in shown {
                let b = &row.found;
                let extra = b
                    .extra_cost_usd
                    .map_or("unknown".into(), |cost| format!("${cost:.2}"));
                let _ = writeln!(
                    out,
                    "{:<11}  {:>8}  {:>5}  {:>8}  {:>9}  {}  {}",
                    fmt_date(Some(b.at)),
                    duration(b.away_seconds),
                    if b.cache_ttl_seconds == LONG_TTL_SECONDS {
                        "1h"
                    } else {
                        "5m"
                    },
                    human_tok(b.rebuilt_tokens),
                    extra,
                    cell(&row.short_id, id_width),
                    text::clip(&short_cwd(row.cwd), project_width),
                );
            }
            let hidden = self.breaks.len() - shown.len();
            if hidden > 0 {
                let _ = writeln!(out, "... and {hidden} more (--json lists all)");
            }
            let _ = writeln!(
                out,
                "\nBefore a long break, finish the task or run /compact; or come back in a fresh session."
            );
        }

        let _ = writeln!(out);
        let mut note = |line: &str| {
            let _ = writeln!(out, "{}", paint.dim(line));
        };
        note(
            "Extra = rebuilt tokens x (cache write rate - cache read rate). Estimate, not a bill.",
        );
        note("Away = gap between logged responses; it can include a long-running tool.");
        note("Main Claude sessions only, full history of each session.");
        if self.codex.is_some() {
            note("Codex sessions are not measured: their logs only give cumulative totals.");
        }
        self.context.render_demo_note(&mut out);
        out
    }
}

#[cfg(test)]
#[path = "breaks_tests.rs"]
mod tests;
