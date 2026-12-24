//! `tokenautopsy autopsy`: where the known cost of one session went.
use crate::breaks::{session_breaks, BreakTotals};
use crate::pricing::{self, BucketCosts, RequestUsage};
use crate::report::{ranked_order, short_ids, Context};
use crate::sources::{session_id, Detail, FileAction, FileCall, ScanDiagnostics, Session};
use crate::text::{
    bar, cell, clip, dollars, duration, fmt_date, human_tok, percent, plural, share, short_cwd,
    wrap, Paint, MAX_WIDTH,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

const LONG_CONTEXT_TOKENS: u64 = 200_000;
const TOP: usize = 5;
/// Digits up to this length are a rank; longer ones are an id prefix.
const MAX_RANK_DIGITS: usize = 7;
const MAX_LISTED_MATCHES: usize = 10;

#[derive(Debug, PartialEq)]
pub enum Miss {
    NoSessions,
    RankOutOfRange,
    NotFound,
    /// Positions of the matching sessions.
    Ambiguous(Vec<usize>),
}

/// Position in `sessions` of the session the user means.
///
/// `None` is the most expensive session. Up to seven digits are a 1-based rank
/// in report order; anything else is an id prefix, where an exact id wins over
/// longer ids that merely start with it.
pub fn select(sessions: &[Session], wanted: Option<&str>) -> Result<usize, Miss> {
    let order = ranked_order(sessions);
    let Some(wanted) = wanted else {
        return order.first().copied().ok_or(Miss::NoSessions);
    };
    if order.is_empty() {
        return Err(Miss::NoSessions);
    }
    let digits = !wanted.is_empty() && wanted.bytes().all(|b| b.is_ascii_digit());
    if digits && wanted.len() <= MAX_RANK_DIGITS {
        let rank: usize = wanted.parse().map_err(|_| Miss::RankOutOfRange)?;
        let index = rank.checked_sub(1).and_then(|n| order.get(n));
        return index.copied().ok_or(Miss::RankOutOfRange);
    }
    let prefix = session_id(wanted.strip_suffix(".jsonl").unwrap_or(wanted));
    if prefix.is_empty() {
        return Err(Miss::NotFound);
    }
    let matching = |test: &dyn Fn(&str) -> bool| -> Vec<usize> {
        let hits = order.iter().copied();
        hits.filter(|&n| test(&sessions[n].id)).collect()
    };
    let mut matches = matching(&|id| id == prefix);
    if matches.is_empty() {
        matches = matching(&|id| id.starts_with(prefix));
    }
    match matches[..] {
        [] => Err(Miss::NotFound),
        [only] => Ok(only),
        _ => Err(Miss::Ambiguous(matches)),
    }
}

/// Error text for a failed selection. It never repeats what the user typed, so
/// it stays safe when `sessions` has been redacted.
pub fn explain(miss: &Miss, sessions: &[Session], days: i64) -> String {
    let count = sessions.len();
    match miss {
        Miss::NoSessions => format!("no sessions active in the last {days} days; try --days"),
        Miss::RankOutOfRange => format!(
            "rank is out of range: the report has {}. An id prefix made only of digits needs at least {} of them",
            plural(count, "session"),
            MAX_RANK_DIGITS + 1
        ),
        Miss::NotFound => format!(
            "no session id starts with that in the last {days} days ({}); see `tokenautopsy report` for ids, or widen --days",
            plural(count, "session")
        ),
        Miss::Ambiguous(matches) => {
            let order = ranked_order(sessions);
            let mut out = format!("{} match; use a longer id or the rank:", matches.len());
            for &index in matches.iter().take(MAX_LISTED_MATCHES) {
                let s = &sessions[index];
                let rank = order.iter().position(|&n| n == index).unwrap_or(0) + 1;
                let _ = write!(
                    out,
                    "\n  rank {rank:<5} {}  {}  {:>10}  {}",
                    clip(&s.id, 40),
                    fmt_date(s.activity_at()),
                    s.cost_label(),
                    clip(&short_cwd(&s.cwd), 24)
                );
            }
            if matches.len() > MAX_LISTED_MATCHES {
                let _ = write!(out, "\n  ... and {} more", matches.len() - MAX_LISTED_MATCHES);
            }
            out
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Output,
    CacheReads,
    CacheWrites,
    FreshInput,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Output => "output",
            Kind::CacheReads => "cache reads",
            Kind::CacheWrites => "cache writes",
            Kind::FreshInput => "fresh input",
        }
    }
}

fn split(costs: &BucketCosts) -> [(Kind, f64); 4] {
    [
        (Kind::Output, costs.output),
        (Kind::CacheReads, costs.cache_read),
        (Kind::CacheWrites, costs.cache_write),
        (Kind::FreshInput, costs.input),
    ]
}

#[derive(Debug, Serialize)]
struct Bucket {
    kind: Kind,
    tokens: u64,
    cost_usd: f64,
    share_of_session: f64,
}

/// Session cost by token bucket, largest first.
/// ensures: the costs add up to `session.cost_usd` within 1e-6 (as far as f64
/// can hold the total); unpriced usage adds tokens but no cost, as in the total.
fn buckets(session: &Session) -> Vec<Bucket> {
    let mut costs = BucketCosts::default();
    let mut add = |part: Option<BucketCosts>| {
        let part = part.unwrap_or_default();
        costs.input += part.input;
        costs.cache_write += part.cache_write;
        costs.cache_read += part.cache_read;
        costs.output += part.output;
    };
    match &session.detail {
        Some(detail) => {
            for r in &detail.responses {
                let prompt = r.usage.prompt_tokens();
                add(pricing::bucket_costs(&r.model, &r.usage, prompt));
            }
        }
        // Same rule as `pricing::cost`: cumulative totals hide prompt sizes.
        None => {
            let usage = RequestUsage {
                input: session.input_tokens,
                cache_write: session.cache_write_tokens,
                cache_write_long: 0,
                cache_read: session.cache_read_tokens,
                output: session.output_tokens,
            };
            add(pricing::bucket_costs(&session.model, &usage, 0));
        }
    }
    let mut rows: Vec<Bucket> = split(&costs)
        .into_iter()
        .map(|(kind, cost_usd)| Bucket {
            kind,
            tokens: match kind {
                Kind::Output => session.output_tokens,
                Kind::CacheReads => session.cache_read_tokens,
                Kind::CacheWrites => session.cache_write_tokens,
                Kind::FreshInput => session.input_tokens,
            },
            cost_usd,
            share_of_session: share(cost_usd, session.cost_usd),
        })
        .collect();
    rows.sort_by(|a, b| b.cost_usd.total_cmp(&a.cost_usd));
    rows
}

#[derive(Debug, Serialize)]
struct ModelShare {
    model: String,
    responses: usize,
    tokens: u64,
    /// `None` when the model has no verified price.
    cost_usd: Option<f64>,
}

#[derive(Debug, Serialize)]
struct ExpensiveResponse {
    at: Option<DateTime<Utc>>,
    model: String,
    cost_usd: f64,
    context_tokens: u64,
    dominant_bucket: Kind,
    dominant_share: f64,
}

#[derive(Debug, PartialEq, Serialize)]
struct RereadFile {
    path: String,
    reads: u64,
    /// Reads repeating a range already read, with no logged change in between.
    same_range_unchanged: u64,
}

/// Most re-read files first. requires: `calls` in log order.
/// ensures: `same_range_unchanged` < `reads`; any logged Edit or Write of the
/// file makes every range of it count as new again.
fn reread_files(calls: &[FileCall]) -> Vec<RereadFile> {
    let mut files: BTreeMap<&str, (u64, u64, HashSet<&str>)> = BTreeMap::new();
    for call in calls {
        let (reads, unchanged, known) = files.entry(&call.path).or_default();
        match &call.action {
            FileAction::Change => known.clear(),
            FileAction::Read(range) => {
                *reads += 1;
                *unchanged += u64::from(!known.insert(range));
            }
        }
    }
    let mut files: Vec<RereadFile> = files
        .into_iter()
        .filter(|(_, (reads, ..))| *reads > 1)
        .map(|(path, (reads, same_range_unchanged, _))| RereadFile {
            path: path.to_string(),
            reads,
            same_range_unchanged,
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse((f.reads, f.same_range_unchanged)));
    files
}

#[derive(Debug, Serialize)]
struct LongContext {
    threshold_tokens: u64,
    responses: usize,
    cost_usd: f64,
}

/// Everything that needs single responses; absent for Codex.
#[derive(Debug, Serialize)]
struct PerResponse {
    responses: usize,
    models: Vec<ModelShare>,
    largest_context_tokens: u64,
    above_long_context: LongContext,
    cold_cache_breaks: BreakTotals,
    most_expensive: Vec<ExpensiveResponse>,
    reread_files: Vec<RereadFile>,
}

fn per_response(session: &Session, detail: &Detail) -> PerResponse {
    let mut models: BTreeMap<&str, ModelShare> = BTreeMap::new();
    let mut expensive = Vec::new();
    let mut long = LongContext {
        threshold_tokens: LONG_CONTEXT_TOKENS,
        responses: 0,
        cost_usd: 0.0,
    };
    let mut largest = 0;
    let mut count = 0;
    // Local notices without any usage are not API responses.
    for r in detail
        .responses
        .iter()
        .filter(|r| r.usage.total_tokens() > 0)
    {
        count += 1;
        let context = r.usage.prompt_tokens();
        let costs = pricing::bucket_costs(&r.model, &r.usage, context);
        let cost = costs.map(|c| split(&c).iter().map(|(_, usd)| usd).sum::<f64>());
        largest = largest.max(context);
        if context > LONG_CONTEXT_TOKENS {
            long.responses += 1;
            long.cost_usd += cost.unwrap_or(0.0);
        }
        let model = models.entry(&r.model).or_insert_with(|| ModelShare {
            model: r.model.clone(),
            responses: 0,
            tokens: 0,
            cost_usd: cost.map(|_| 0.0),
        });
        model.responses += 1;
        model.tokens = model.tokens.saturating_add(r.usage.total_tokens());
        if let (Some(sum), Some(cost)) = (&mut model.cost_usd, cost) {
            *sum += cost;
        }
        if let (Some(costs), Some(cost)) = (costs, cost) {
            let (kind, most) = split(&costs)
                .into_iter()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap_or((Kind::Output, 0.0));
            expensive.push(ExpensiveResponse {
                at: r.at,
                model: r.model.clone(),
                cost_usd: cost,
                context_tokens: context,
                dominant_bucket: kind,
                dominant_share: share(most, cost),
            });
        }
    }
    let mut models: Vec<ModelShare> = models.into_values().collect();
    models.sort_by(|a, b| {
        let cost = |m: &ModelShare| m.cost_usd.unwrap_or(-1.0);
        cost(b).total_cmp(&cost(a))
    });
    expensive.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| a.at.cmp(&b.at))
    });
    expensive.truncate(TOP);
    let mut reread_files = reread_files(&detail.calls);
    reread_files.truncate(TOP);
    PerResponse {
        responses: count,
        models,
        largest_context_tokens: largest,
        above_long_context: long,
        cold_cache_breaks: BreakTotals::of(&session_breaks(session)),
        most_expensive: expensive,
        reread_files,
    }
}

#[derive(Debug, Serialize)]
struct Subagents {
    logs: usize,
    known_cost_usd: f64,
    fully_priced: bool,
}

/// Subagent logs whose folder names this session. Only logs inside the window
/// were scanned. `None` when there are none.
fn subagents(session: &Session, sessions: &[Session]) -> Option<Subagents> {
    let children = || {
        let named = |s: &&Session| s.parent.as_ref() == Some(&session.id);
        sessions.iter().filter(named)
    };
    let logs = children().count();
    (logs > 0).then(|| Subagents {
        logs,
        known_cost_usd: children().map(|s| s.cost_usd).sum(),
        fully_priced: children().all(|s| s.priced),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Rule {
    NoKnownCost,
    ColdCache,
    FewResponses,
    LongContext,
    LargestBucket,
}

#[derive(Debug, Serialize)]
struct Driver {
    rule: Rule,
    sentence: String,
}

/// Name what drove the cost. The first rule that holds wins, from the most
/// specific cause to the most general:
/// 1. no known cost: nothing can be said;
/// 2. cold cache: the break extra is at least 25% of the session cost;
/// 3. few responses: the 5 most expensive of at least 20 responses make up at
///    least 50%;
/// 4. long context: at least 50% was spent with more than 200K tokens of context;
/// 5. otherwise the largest token bucket.
fn driver(session: &Session, buckets: &[Bucket], detail: Option<&PerResponse>) -> Driver {
    let cost = session.cost_usd;
    let of_cost = |part: f64| {
        format!(
            "{} of this session's known cost (${part:.2})",
            percent(part / cost)
        )
    };
    if cost <= 0.0 || buckets.is_empty() {
        return Driver {
            rule: Rule::NoKnownCost,
            sentence: "not known, because no usage in this session has a verified price.".into(),
        };
    }
    if let Some(d) = detail {
        let breaks = &d.cold_cache_breaks;
        if breaks.extra_cost_usd >= 0.25 * cost {
            return Driver {
                rule: Rule::ColdCache,
                sentence: format!(
                    "rebuilding an expired cache after {} added {}.",
                    plural(breaks.count, "break"),
                    of_cost(breaks.extra_cost_usd)
                ),
            };
        }
        let top: f64 = d.most_expensive.iter().map(|r| r.cost_usd).sum();
        if d.responses >= 20 && top >= 0.5 * cost {
            return Driver {
                rule: Rule::FewResponses,
                sentence: format!(
                    "{} of {} responses made up {}.",
                    d.most_expensive.len(),
                    d.responses,
                    of_cost(top)
                ),
            };
        }
        let long = &d.above_long_context;
        if long.cost_usd >= 0.5 * cost {
            return Driver {
                rule: Rule::LongContext,
                sentence: format!(
                    "{} was spent while the context was above {} tokens (peak {}).",
                    of_cost(long.cost_usd),
                    human_tok(LONG_CONTEXT_TOKENS),
                    human_tok(d.largest_context_tokens)
                ),
            };
        }
    }
    let largest = &buckets[0];
    let average = match detail {
        Some(d) if d.responses > 0 => format!(
            ", on average {} in each of {}",
            human_tok(largest.tokens / d.responses as u64),
            plural(d.responses, "response")
        ),
        _ => String::new(),
    };
    Driver {
        rule: Rule::LargestBucket,
        sentence: format!(
            "{} were the largest part, {} for {} tokens{average}.",
            match largest.kind {
                Kind::Output => "output tokens",
                Kind::CacheReads => "cache reads",
                Kind::CacheWrites => "cache writes",
                Kind::FreshInput => "fresh input tokens",
            },
            of_cost(largest.cost_usd),
            human_tok(largest.tokens)
        ),
    }
}

#[derive(Serialize)]
pub struct Autopsy<'a> {
    #[serde(flatten)]
    context: Context<'a>,
    rank: usize,
    session_count: usize,
    #[serde(skip)]
    short_id: String,
    share_of_known_total: f64,
    first_activity: Option<DateTime<Utc>>,
    last_activity: Option<DateTime<Utc>>,
    duration_seconds: Option<i64>,
    session: &'a Session,
    buckets: Vec<Bucket>,
    /// "available", or "not_available" for Codex.
    per_response_detail: &'static str,
    detail: Option<PerResponse>,
    subagents: Option<Subagents>,
    driver: Driver,
}

/// requires: `index` is a position in `sessions`, as returned by `select`.
pub fn build<'a>(
    sessions: &'a [Session],
    index: usize,
    days: i64,
    generated_at: DateTime<Utc>,
    diagnostics: Option<&'a ScanDiagnostics>,
) -> Autopsy<'a> {
    let session = &sessions[index];
    let rank = ranked_order(sessions).iter().position(|&n| n == index);
    let total: f64 = sessions.iter().map(|s| s.cost_usd).sum();
    let (first, last) = match &session.detail {
        Some(detail) => {
            let times = || detail.responses.iter().filter_map(|r| r.at);
            (times().min(), times().max())
        }
        None => (session.started, session.updated),
    };
    let detail = session.detail.as_ref().map(|d| per_response(session, d));
    let buckets = buckets(session);
    Autopsy {
        context: Context::new(days, generated_at, diagnostics),
        rank: rank.unwrap_or(0) + 1,
        session_count: sessions.len(),
        short_id: short_ids(sessions).swap_remove(index),
        share_of_known_total: share(session.cost_usd, total),
        first_activity: first,
        last_activity: last,
        duration_seconds: first
            .zip(last)
            .map(|(a, b)| b.signed_duration_since(a).num_seconds().max(0)),
        driver: driver(session, &buckets, detail.as_ref()),
        session,
        buckets,
        per_response_detail: if detail.is_some() {
            "available"
        } else {
            "not_available"
        },
        detail,
        subagents: subagents(session, sessions),
    }
}

impl Autopsy<'_> {
    /// ensures: no line is wider than `MAX_WIDTH` columns (without colour codes).
    pub fn render(&self, paint: Paint) -> String {
        let s = self.session;
        let mut out = String::new();
        let title = format!(
            "Session {} ({}) cost an estimated {}, {} of the known total.",
            clip(&self.short_id, 36),
            clip(&short_cwd(&s.cwd), 20),
            s.cost_label(),
            percent(self.share_of_known_total)
        );
        let _ = writeln!(out, "{}", paint.bold(&clip(&title, MAX_WIDTH)));
        let mut facts = vec![format!("rank {} of {}", self.rank, self.session_count)];
        facts.push(if s.subagent {
            "claude subagent".into()
        } else {
            s.source.into()
        });
        if let Some(detail) = &self.detail {
            facts.push(plural(detail.responses, "response"));
        }
        if let Some(seconds) = self.duration_seconds {
            facts.push(format!("{} from first to last activity", duration(seconds)));
        }
        let _ = writeln!(out, "{}", facts.join(" | "));
        if !s.priced {
            let line = format!(
                "Unpriced: {} tokens of {} (+? means unknown, not free).",
                human_tok(s.unpriced_tokens),
                s.unpriced_models.join(", ")
            );
            let _ = writeln!(out, "{}", clip(&line, MAX_WIDTH));
        }
        self.context.render_partial_input(&mut out);

        self.render_buckets(&mut out, paint);
        match &self.detail {
            Some(detail) => self.render_detail(detail, &mut out, paint),
            None => {
                let _ = writeln!(
                    out,
                    "\nPer-response detail is not available: Codex logs only give cumulative totals."
                );
            }
        }
        if let Some(sub) = &self.subagents {
            let _ = writeln!(
                out,
                "\nSubagents started by this session: {}, {} (not included above).",
                plural(sub.logs, "log"),
                dollars(sub.known_cost_usd, sub.fully_priced)
            );
        }
        let sentence = format!("What drove it: {}", self.driver.sentence);
        let _ = writeln!(out);
        for line in wrap(&sentence, MAX_WIDTH) {
            let _ = writeln!(out, "{}", paint.bold(&line));
        }
        let note = "Estimate at standard API rates, not a bill. Full session, not only the window.";
        let _ = writeln!(out, "\n{}", paint.dim(note));
        self.context.render_demo_note(&mut out);
        out
    }

    fn render_buckets(&self, out: &mut String, paint: Paint) {
        let header = format!(
            "{:<22}{:>8}  {:>10}  {:>5}",
            "WHERE IT WENT", "TOKENS", "COST", "SHARE"
        );
        let _ = writeln!(out, "\n{}", paint.head(&header));
        for b in &self.buckets {
            let line = format!(
                "{:<22}{:>8}  {:>10}  {:>5}  {}",
                b.kind.name(),
                human_tok(b.tokens),
                dollars(b.cost_usd, true),
                percent(b.share_of_session),
                bar(b.share_of_session, 40)
            );
            let _ = writeln!(out, "{}", line.trim_end());
            let Some(detail) = &self.detail else {
                continue;
            };
            let breaks = &detail.cold_cache_breaks;
            if b.kind == Kind::CacheWrites && breaks.count > 0 {
                let _ = writeln!(
                    out,
                    "{:<22}{:>8}  {:>10}  {:>5}  extra cost of {}",
                    "  of which cold cache",
                    human_tok(breaks.rebuilt_tokens),
                    breaks.cost_label(),
                    percent(share(breaks.extra_cost_usd, self.session.cost_usd)),
                    plural(breaks.count, "break")
                );
            }
        }
    }

    fn render_detail(&self, detail: &PerResponse, out: &mut String, paint: Paint) {
        let header = format!(
            "{:<22}{:>8}  {:>10}  {:>9}",
            "MODELS", "TOKENS", "COST", "RESPONSES"
        );
        let _ = writeln!(out, "\n{}", paint.head(&header));
        for m in &detail.models {
            let cost = m.cost_usd.map_or("unknown".into(), |c| dollars(c, true));
            let _ = writeln!(
                out,
                "{}  {:>8}  {:>10}  {:>9}",
                cell(&m.model, 20),
                human_tok(m.tokens),
                cost,
                m.responses
            );
        }

        let long = &detail.above_long_context;
        let _ = write!(
            out,
            "\nLargest context: {} tokens.",
            human_tok(detail.largest_context_tokens)
        );
        let _ = if long.responses == 0 {
            writeln!(out, " Never above {}.", human_tok(long.threshold_tokens))
        } else {
            writeln!(
                out,
                " Above {}: {}, ${:.2} ({}).",
                human_tok(long.threshold_tokens),
                plural(long.responses, "response"),
                long.cost_usd,
                percent(share(long.cost_usd, self.session.cost_usd))
            )
        };

        if !detail.most_expensive.is_empty() {
            let header = format!(
                "{:<22}{:>8}  {:>10}  MOSTLY",
                "TOP RESPONSES (UTC)", "CONTEXT", "COST"
            );
            let _ = writeln!(out, "\n{}", paint.head(&header));
            for r in &detail.most_expensive {
                let _ = writeln!(
                    out,
                    "{:<22}{:>8}  {:>10}  {} {}",
                    fmt_date(r.at),
                    human_tok(r.context_tokens),
                    dollars(r.cost_usd, true),
                    r.dominant_bucket.name(),
                    percent(r.dominant_share)
                );
            }
        }

        if !detail.reread_files.is_empty() {
            let header = format!(
                "{:<30}  {:>5}  SAME RANGE, NO EDIT BETWEEN",
                "RE-READ FILES", "READS"
            );
            let _ = writeln!(out, "\n{}", paint.head(&header));
            for f in &detail.reread_files {
                let _ = writeln!(
                    out,
                    "{}  {:>5}  {}",
                    cell(&short_cwd(&f.path), 30),
                    f.reads,
                    f.same_range_unchanged
                );
            }
            let note = "Only logged Edit/Write calls count as edits; changes made by commands are not seen.";
            let _ = writeln!(out, "{}", paint.dim(note));
        }
    }
}

#[cfg(test)]
#[path = "autopsy_tests.rs"]
mod tests;
