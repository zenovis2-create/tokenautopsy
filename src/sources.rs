use anyhow::Result;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use crate::pricing::{self, RequestUsage};
use crate::text::printable;

/// One deduplicated Claude API response.
#[derive(Debug, Clone)]
pub struct Response {
    /// Earliest timestamp logged for the response, the closest to its request.
    pub at: Option<Timestamp>,
    pub model: String,
    pub usage: RequestUsage,
    /// Written by a subagent, which has a cache of its own.
    pub sidechain: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileAction {
    /// Requested offset, limit and pages, as one comparable value.
    Read(String),
    /// Edit, MultiEdit, Write or NotebookEdit.
    Change,
}

#[derive(Debug, Clone)]
pub struct FileCall {
    pub path: String,
    pub action: FileAction,
}

/// What a Claude log offers beyond totals. File calls keep log order.
#[derive(Debug, Clone, Default)]
pub struct Detail {
    pub responses: Vec<Response>,
    pub calls: Vec<FileCall>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    /// Log file stem; for Codex without the `rollout-<time>-` part.
    pub id: String,
    pub source: &'static str, // "claude" | "codex"
    pub subagent: bool,
    /// Session that started this subagent, when the log's folder names it.
    #[serde(skip)]
    pub parent: Option<String>,
    /// `None` for Codex, which only logs cumulative totals.
    #[serde(skip)]
    pub detail: Option<Detail>,
    pub started: Option<Timestamp>,
    /// Last filesystem activity observed for the session log.
    pub updated: Option<Timestamp>,
    pub cwd: String,
    pub model: String,
    pub input_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub priced: bool,
    pub unpriced_models: Vec<String>,
    pub unpriced_tokens: u64,
    pub reread_extras: u64,
    pub top_reread_file: String,
    pub top_reread_count: u64,
}

impl Session {
    pub fn cost_label(&self) -> String {
        if self.priced {
            format!("${:.2}", self.cost_usd)
        } else {
            format!("${:.2}+?", self.cost_usd)
        }
    }

    pub fn activity_at(&self) -> Option<Timestamp> {
        self.updated.as_ref().or(self.started.as_ref()).copied()
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens().saturating_add(self.output_tokens)
    }

    pub fn total_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.cache_read_tokens)
    }

    /// Share of input context served from the provider cache (0..1).
    pub fn cache_share(&self) -> f64 {
        let inp = self.total_input_tokens();
        if inp == 0 {
            0.0
        } else {
            self.cache_read_tokens as f64 / inp as f64
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct ScanDiagnostics {
    pub roots_found: usize,
    /// JSONL files selected by filesystem activity, not every historical file.
    pub files_discovered: usize,
    /// Files successfully opened; subsequent read errors are counted separately.
    pub files_opened: usize,
    pub sessions_parsed: usize,
    pub files_without_usage: usize,
    pub io_errors: usize,
    pub malformed_lines: usize,
    /// Claude usage records not counted because the same API response
    /// (message id + request id) was already counted in this scan.
    pub duplicate_usage_records: usize,
    /// Claude files dropped because every record they hold belongs to an
    /// earlier-started file (a resumed or forked copy).
    pub files_fully_duplicated: usize,
}

impl ScanDiagnostics {
    pub fn summary(&self) -> String {
        let label = if self.io_errors > 0 || self.malformed_lines > 0 {
            "Scan (partial input)"
        } else {
            "Scan"
        };
        let mut summary = format!(
            "{label}: {}/2 roots, {}/{} files opened, {} sessions, {} without usage, {} I/O errors, {} malformed lines",
            self.roots_found, self.files_opened, self.files_discovered,
            self.sessions_parsed, self.files_without_usage, self.io_errors, self.malformed_lines
        );
        if self.duplicate_usage_records > 0 {
            summary.push_str(&format!(
                ", {} duplicate usage records skipped",
                self.duplicate_usage_records
            ));
        }
        summary
    }
}

pub struct ScanResult {
    pub sessions: Vec<Session>,
    pub diagnostics: ScanDiagnostics,
}

/// Scan local logs once. Counters describe observed input, not billing coverage.
pub fn scan(since: Timestamp) -> Result<ScanResult> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Home directory unavailable"))?;
    Ok(scan_home(&home, since))
}

fn scan_home(home: &Path, since: Timestamp) -> ScanResult {
    let mut result = ScanResult {
        sessions: Vec::new(),
        diagnostics: ScanDiagnostics::default(),
    };
    let diagnostics = &mut result.diagnostics;
    for (source, root) in [
        ("claude", home.join(".claude").join("projects")),
        ("codex", home.join(".codex").join("sessions")),
    ] {
        match root.try_exists() {
            Ok(false) => continue,
            Err(_) => {
                diagnostics.io_errors += 1;
                continue;
            }
            Ok(true) => diagnostics.roots_found += 1,
        }
        let mut claude_files = Vec::new();
        for file in jsonl_files_touched_since(&root, since, diagnostics) {
            let opened_before = diagnostics.files_opened;
            let has_usage = if source == "claude" {
                let parsed = parse_claude(&file, diagnostics);
                let has_usage = parsed.is_some();
                claude_files.extend(parsed);
                has_usage
            } else if let Some(mut session) = parse_codex(&file.path, diagnostics) {
                session.updated = Some(file.updated);
                diagnostics.sessions_parsed += 1;
                result.sessions.push(session);
                true
            } else {
                false
            };
            if !has_usage && diagnostics.files_opened > opened_before {
                diagnostics.files_without_usage += 1;
            }
        }
        let sessions = resolve_claude(claude_files, diagnostics);
        diagnostics.sessions_parsed += sessions.len();
        result.sessions.extend(sessions);
    }
    result
}

struct LogFile {
    path: PathBuf,
    updated: Timestamp,
}

fn jsonl_files_touched_since(
    root: &Path,
    since: Timestamp,
    diagnostics: &mut ScanDiagnostics,
) -> Vec<LogFile> {
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => {
                diagnostics.io_errors += 1;
                continue;
            }
        };
        for entry in rd {
            let e = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    diagnostics.io_errors += 1;
                    continue;
                }
            };
            let p = e.path();
            let file_type = match e.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    diagnostics.io_errors += 1;
                    continue;
                }
            };
            if file_type.is_dir() {
                stack.push(p);
            } else if file_type.is_file()
                && p.extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x.eq_ignore_ascii_case("jsonl"))
                    .unwrap_or(false)
            {
                let updated = match e
                    .metadata()
                    .and_then(|m| m.modified())
                    .and_then(|time| Timestamp::try_from(time).map_err(std::io::Error::other))
                {
                    Ok(updated) if updated >= since => updated,
                    Ok(_) => continue,
                    Err(_) => {
                        diagnostics.io_errors += 1;
                        continue;
                    }
                };
                diagnostics.files_discovered += 1;
                files.push(LogFile { path: p, updated });
            }
        }
    }
    files
}

fn parse_ts(s: &str) -> Option<Timestamp> {
    s.parse().ok()
}

fn open_log(path: &Path, diagnostics: &mut ScanDiagnostics) -> Option<BufReader<File>> {
    match File::open(path) {
        Ok(file) => {
            diagnostics.files_opened += 1;
            Some(BufReader::new(file))
        }
        Err(_) => {
            diagnostics.io_errors += 1;
            None
        }
    }
}

/// Usage reported by one assistant line.
struct ClaudeRecord {
    /// (message.id, requestId). `None` when the line has no message id.
    key: Option<(String, String)>,
    response: Response,
}

struct ToolCall {
    tool_use_id: Option<String>,
    call: FileCall,
}

/// Session id for a log path: the file stem, minus Codex's `rollout-<time>-`.
pub fn session_id(stem: &str) -> &str {
    const TIME: usize = "2026-12-24T00-00-00-".len();
    stem.strip_prefix("rollout-")
        .and_then(|rest| rest.get(TIME..))
        .filter(|id| !id.is_empty())
        .unwrap_or(stem)
}

fn id_from_path(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    printable(session_id(&stem))
}

/// (is a subagent log, id of the session that started it).
/// Claude Code stores these as `<session id>/subagents/**/agent-*.jsonl`; older
/// versions put `agent-*.jsonl` beside the sessions, which names no parent.
fn subagent_from_path(path: &Path) -> (bool, Option<String>) {
    let parent = path
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "subagents"))
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .map(|name| printable(&name.to_string_lossy()));
    let named = id_from_path(path).starts_with("agent-");
    (named || parent.is_some(), parent)
}

/// One Claude log before duplicates are resolved across the whole scan.
struct ClaudeFile {
    path: PathBuf,
    updated: Option<Timestamp>,
    started: Option<Timestamp>,
    cwd: Option<String>,
    records: Vec<ClaudeRecord>,
    calls: Vec<ToolCall>,
}

fn token_field(object: &Value, name: &str) -> Option<u64> {
    object.get(name).and_then(Value::as_u64)
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The file read or changed by one tool_use block, if it is such a call.
fn file_call(item: &Value) -> Option<FileCall> {
    if item.get("type").and_then(Value::as_str) != Some("tool_use") {
        return None;
    }
    let input = item.get("input")?;
    let (field, action) = match item.get("name").and_then(Value::as_str)? {
        "Read" => {
            let part = |name| input.get(name).map(Value::to_string).unwrap_or_default();
            let range = ["offset", "limit", "pages"].map(part).join("|");
            ("file_path", FileAction::Read(range))
        }
        "Edit" | "MultiEdit" | "Write" => ("file_path", FileAction::Change),
        "NotebookEdit" => ("notebook_path", FileAction::Change),
        _ => return None,
    };
    Some(FileCall {
        path: printable(input.get(field)?.as_str()?),
        action,
    })
}

/// Split cache writes by lifetime. The total field is authoritative; whatever
/// the split does not mark as one-hour is priced at the five-minute rate.
fn claude_usage(u: &Value) -> RequestUsage {
    let split = u.get("cache_creation");
    let split_field = |name| split.and_then(|s| token_field(s, name)).unwrap_or(0);
    let one_hour = split_field("ephemeral_1h_input_tokens");
    let total = token_field(u, "cache_creation_input_tokens")
        .unwrap_or_else(|| one_hour.saturating_add(split_field("ephemeral_5m_input_tokens")));
    let cache_write_long = one_hour.min(total);
    RequestUsage {
        input: token_field(u, "input_tokens").unwrap_or(0),
        cache_write: total - cache_write_long,
        cache_write_long,
        cache_read: token_field(u, "cache_read_input_tokens").unwrap_or(0),
        output: token_field(u, "output_tokens").unwrap_or(0),
    }
}

/// Claude Code: ~/.claude/projects/<proj>/<session>.jsonl
/// Assistant lines carry message.model + message.usage.
///
/// One API response is written as several lines (one per content block), each
/// repeating the same usage, so the records returned here are raw: only
/// `resolve_claude` may turn them into totals.
///
/// requires: any byte content, one JSON value per line; malformed lines allowed.
/// ensures: one record per well-formed assistant line with a model and usage,
///   in file order; `None` when there is no such line or the file cannot open.
/// invariants: malformed lines contribute only to diagnostics; no panic.
fn parse_claude(file: &LogFile, diagnostics: &mut ScanDiagnostics) -> Option<ClaudeFile> {
    let reader = open_log(&file.path, diagnostics)?;
    let mut parsed = parse_claude_lines(reader, file.path.clone(), diagnostics)?;
    parsed.updated = Some(file.updated);
    Some(parsed)
}

fn parse_claude_lines(
    reader: impl BufRead,
    path: PathBuf,
    diagnostics: &mut ScanDiagnostics,
) -> Option<ClaudeFile> {
    let mut file = ClaudeFile {
        path,
        updated: None,
        started: None,
        cwd: None,
        records: Vec::new(),
        calls: Vec::new(),
    };
    for line in reader.lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => {
                diagnostics.io_errors += 1;
                continue;
            }
        };
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                diagnostics.malformed_lines += 1;
                continue;
            }
        };
        if file.cwd.is_none() {
            file.cwd = v.get("cwd").and_then(Value::as_str).map(printable);
        }
        if file.started.is_none() {
            file.started = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_ts);
        }
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        let (Some(model), Some(usage)) =
            (msg.get("model").and_then(Value::as_str), msg.get("usage"))
        else {
            continue;
        };
        let request_id = non_empty_string(v.get("requestId")).unwrap_or_default();
        file.records.push(ClaudeRecord {
            key: non_empty_string(msg.get("id")).map(|id| (id, request_id)),
            response: Response {
                at: v
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(parse_ts),
                model: printable(model),
                usage: claude_usage(usage),
                sidechain: v.get("isSidechain").and_then(Value::as_bool) == Some(true),
            },
        });
        let content = msg.get("content").and_then(Value::as_array);
        for item in content.into_iter().flatten() {
            if let Some(call) = file_call(item) {
                file.calls.push(ToolCall {
                    tool_use_id: non_empty_string(item.get("id")),
                    call,
                });
            }
        }
    }
    (!file.records.is_empty()).then_some(file)
}

/// Total order used to pick one of several disagreeing copies of a response.
fn snapshot_rank(response: &Response) -> (u64, u64, RequestUsage, &str) {
    (
        response.usage.output,
        response.usage.total_tokens(),
        response.usage,
        &response.model,
    )
}

/// Turn the raw records of ONE scan into sessions.
///
/// requires: `files` holds every Claude file of the scan, each once, any order.
/// ensures:
/// - each unique (message.id, requestId) contributes usage exactly once across
///   all files; when copies disagree the one with the most output tokens is
///   kept whole (streaming snapshots), never summed; its time is the earliest
///   time of any copy;
/// - records without message.id are all counted individually;
/// - file calls are counted once per tool_use id; calls without id each count;
/// - a duplicated response or call belongs to the earliest-started file holding
///   it (files without a start time last, ties by path), so the result does not
///   depend on the order of `files`;
/// - a file left owning no response and no `Read` call yields no session.
///
/// invariants: totals never exceed the plain per-line sum; sums saturate instead
///   of overflowing; the session totals sum to the report total.
fn resolve_claude(mut files: Vec<ClaudeFile>, diagnostics: &mut ScanDiagnostics) -> Vec<Session> {
    files.sort_by(|a, b| {
        (a.started.is_none(), a.started, &a.path).cmp(&(b.started.is_none(), b.started, &b.path))
    });

    // Files are in ownership order, so the first sighting of a key owns it.
    let mut kept: Vec<(usize, Response)> = Vec::new();
    let mut by_key: HashMap<&(String, String), usize> = HashMap::new();
    for (owner, file) in files.iter().enumerate() {
        for ClaudeRecord { key, response } in &file.records {
            if let Some(key) = key {
                if let Some(&index) = by_key.get(key) {
                    diagnostics.duplicate_usage_records += 1;
                    let best = &mut kept[index].1;
                    let at = best.at.into_iter().chain(response.at).min();
                    let sidechain = best.sidechain || response.sidechain;
                    if snapshot_rank(response) > snapshot_rank(best) {
                        *best = response.clone();
                    }
                    (best.at, best.sidechain) = (at, sidechain);
                    continue;
                }
                by_key.insert(key, kept.len());
            }
            kept.push((owner, response.clone()));
        }
    }
    let mut owned: Vec<Vec<Response>> = files.iter().map(|_| Vec::new()).collect();
    for (owner, response) in kept {
        owned[owner].push(response);
    }

    let mut seen_tools: HashSet<&str> = HashSet::new();
    let mut sessions = Vec::new();
    for (file, responses) in files.iter().zip(owned) {
        let mut calls: Vec<FileCall> = Vec::new();
        for ToolCall { tool_use_id, call } in &file.calls {
            let first_sighting = match tool_use_id {
                Some(id) => seen_tools.insert(id),
                None => true,
            };
            if first_sighting {
                calls.push(call.clone());
            }
        }
        let reads = calls.iter().any(|c| c.action != FileAction::Change);
        if responses.is_empty() && !reads {
            diagnostics.files_fully_duplicated += 1;
            continue;
        }
        let (subagent, parent) = subagent_from_path(&file.path);
        let mut session = claude_session(
            id_from_path(&file.path),
            file.cwd.clone().unwrap_or_default(),
            Detail { responses, calls },
        );
        session.started = file.started;
        session.updated = file.updated;
        session.subagent = subagent;
        session.parent = parent;
        if session.model.is_empty() {
            // The file owns only read calls, no usage.
            session.model = file.records[0].response.model.clone();
        }
        sessions.push(session);
    }
    sessions
}

/// Totals of one Claude session, derived from its deduplicated detail.
/// Times and subagent links are left for the caller to fill in.
pub fn claude_session(id: String, cwd: String, detail: Detail) -> Session {
    let mut reads: BTreeMap<&str, u64> = BTreeMap::new();
    for call in &detail.calls {
        if call.action != FileAction::Change {
            let count = reads.entry(&call.path).or_insert(0);
            *count = count.saturating_add(1);
        }
    }
    let mut total = RequestUsage::default();
    let mut model_tokens: BTreeMap<&str, u64> = BTreeMap::new();
    let mut unpriced: BTreeMap<&str, u64> = BTreeMap::new();
    let mut cost_usd = 0.0;
    for record in &detail.responses {
        let usage = &record.usage;
        total.input = total.input.saturating_add(usage.input);
        total.cache_write = total.cache_write.saturating_add(usage.cache_write);
        total.cache_write_long = total
            .cache_write_long
            .saturating_add(usage.cache_write_long);
        total.cache_read = total.cache_read.saturating_add(usage.cache_read);
        total.output = total.output.saturating_add(usage.output);

        let tokens = usage.total_tokens();
        let sum = model_tokens.entry(&record.model).or_insert(0);
        *sum = sum.saturating_add(tokens);

        // Prompt-size tiers are per request, so price before aggregating.
        let (cost, priced) = pricing::request_cost(&record.model, usage);
        cost_usd += cost;
        // Claude Code writes local notices as "<synthetic>" with zero usage;
        // nothing was billed, so there is no unknown price to disclose.
        if !priced && !(record.model == "<synthetic>" && tokens == 0) {
            let sum = unpriced.entry(&record.model).or_insert(0);
            *sum = sum.saturating_add(tokens);
        }
    }
    // Claude Code can switch models inside one session: display the model
    // responsible for most tokens.
    let model = model_tokens
        .iter()
        .max_by_key(|(_, tokens)| **tokens)
        .map(|(model, _)| model.to_string())
        .unwrap_or_default();

    let mut reread_extras: u64 = 0;
    let mut top_reread_file = "";
    let mut top_reread_count: u64 = 0;
    for (path, count) in &reads {
        reread_extras = reread_extras.saturating_add(count - 1);
        if *count > top_reread_count {
            top_reread_count = *count;
            top_reread_file = path;
        }
    }
    let top_reread_file = top_reread_file.to_string();
    Session {
        id,
        source: "claude",
        subagent: false,
        parent: None,
        started: None,
        updated: None,
        cwd,
        model,
        input_tokens: total.input,
        cache_write_tokens: total.total_cache_write(),
        cache_read_tokens: total.cache_read,
        output_tokens: total.output,
        cost_usd,
        priced: unpriced.is_empty(),
        unpriced_models: unpriced.keys().map(|model| model.to_string()).collect(),
        unpriced_tokens: unpriced
            .values()
            .fold(0, |sum, tokens| sum.saturating_add(*tokens)),
        reread_extras,
        top_reread_file,
        top_reread_count,
        detail: Some(detail),
    }
}

/// Codex: ~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl
/// Cumulative token_count events; last one in the file is the session total.
fn parse_codex(path: &Path, diagnostics: &mut ScanDiagnostics) -> Option<Session> {
    let mut cwd: Option<String> = None;
    let mut started: Option<Timestamp> = None;
    let mut model = String::new();
    // Codex input_tokens includes cached and cache-write tokens. Normalize the
    // final tuple into mutually exclusive buckets before pricing it.
    let mut total: Option<(u64, u64, u64, u64)> = None;

    let reader = open_log(path, diagnostics)?;
    for line in reader.lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => {
                diagnostics.io_errors += 1;
                continue;
            }
        };
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            let obj = match v.as_object() {
                Some(o) => o,
                None => continue,
            };
            if let Some(ts) = obj.get("timestamp").and_then(|x| x.as_str()) {
                if started.is_none() {
                    started = parse_ts(ts);
                }
            }
            if let Some(payload) = obj.get("payload") {
                if let Some(c) = payload.get("cwd").and_then(|x| x.as_str()) {
                    if cwd.is_none() {
                        cwd = Some(printable(c));
                    }
                }
                if model.is_empty() {
                    if let Some(m) = payload.get("model").and_then(|x| x.as_str()) {
                        model = printable(m);
                    }
                }
                if payload.get("type").and_then(|x| x.as_str()) == Some("token_count") {
                    if let Some(info) = payload.get("info") {
                        if let Some(t) = info.get("total_token_usage") {
                            let i = t.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            let c = t
                                .get("cached_input_tokens")
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0);
                            let cw = t
                                .get("cache_write_input_tokens")
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0);
                            let o = t.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            total = Some((i, c, cw, o));
                        }
                    }
                }
            }
            if model.is_empty() {
                if let Some(m) = obj.get("model").and_then(|x| x.as_str()) {
                    model = printable(m);
                }
            }
        } else {
            diagnostics.malformed_lines += 1;
        }
    }

    // The input total includes both cache fields, so together they cannot exceed it.
    let (input_total, cached, cache_write, output) = total?;
    let cached = cached.min(input_total);
    let cache_write = cache_write.min(input_total - cached);
    let input = input_total - cached - cache_write;
    let (cost_usd, priced) = pricing::cost(&model, input, cache_write, cached, output);
    let model = if model.is_empty() {
        String::from("codex")
    } else {
        model
    };
    let unpriced_models = if priced {
        Vec::new()
    } else {
        vec![model.clone()]
    };
    let unpriced_tokens = if priced {
        0
    } else {
        input_total.saturating_add(output)
    };
    Some(Session {
        id: id_from_path(path),
        source: "codex",
        subagent: false,
        parent: None,
        detail: None,
        started,
        updated: None,
        cwd: cwd.unwrap_or_default(),
        model,
        input_tokens: input,
        cache_write_tokens: cache_write,
        cache_read_tokens: cached,
        output_tokens: output,
        cost_usd,
        priced,
        unpriced_models,
        unpriced_tokens,
        reread_extras: 0,
        top_reread_file: String::new(),
        top_reread_count: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn parse_claude(path: &Path) -> Option<Session> {
        parse_claude_with(path, &mut ScanDiagnostics::default())
    }

    fn parse_claude_with(path: &Path, diagnostics: &mut ScanDiagnostics) -> Option<Session> {
        let file = LogFile {
            path: path.to_path_buf(),
            updated: Timestamp::now(),
        };
        let parsed = super::parse_claude(&file, diagnostics)?;
        resolve_claude(vec![parsed], diagnostics).pop()
    }

    fn parse_codex(path: &Path) -> Option<Session> {
        super::parse_codex(path, &mut ScanDiagnostics::default())
    }

    fn temp_jsonl(name: &str, contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tokenautopsy-{name}-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = File::create(&path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        path
    }

    #[test]
    fn parses_claude_usage_and_repeated_reads() {
        let line1 = r#"{"type":"assistant","cwd":"/work/app","timestamp":"2026-08-19T00:00:00Z","message":{"model":"claude-sonnet-4","usage":{"input_tokens":100,"cache_creation_input_tokens":50,"cache_read_input_tokens":200,"output_tokens":20},"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/work/app/package-lock.json"}}]}}"#;
        let line2 = r#"{"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":20,"output_tokens":5},"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/work/app/package-lock.json"}}]}}"#;
        let path = temp_jsonl("claude", &format!("{line1}\n{line2}\n"));

        let session = parse_claude(&path).unwrap();
        std::fs::remove_file(path).unwrap();

        assert_eq!(session.cwd, "/work/app");
        assert_eq!(session.input_tokens, 110);
        assert_eq!(session.cache_read_tokens, 220);
        assert_eq!(session.reread_extras, 1);
        assert_eq!(session.top_reread_count, 2);
        assert!(session.priced);
    }

    #[test]
    fn parses_latest_codex_cumulative_total() {
        let contents = concat!(
            r#"{"timestamp":"2026-08-19T00:00:00Z","payload":{"cwd":"/work/api","model":"gpt-5-codex","type":"session_meta"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-19T00:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100}}}}"#,
            "\n",
            r#"{"timestamp":"2026-08-19T00:02:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1800,"cached_input_tokens":700,"cache_write_input_tokens":300,"output_tokens":220}}}}"#,
            "\n"
        );
        let path = temp_jsonl("codex", contents);

        let session = parse_codex(&path).unwrap();
        std::fs::remove_file(path).unwrap();

        assert_eq!(session.cwd, "/work/api");
        assert_eq!(session.model, "gpt-5-codex");
        assert_eq!(session.input_tokens, 800);
        assert_eq!(session.cache_read_tokens, 700);
        assert_eq!(session.cache_write_tokens, 300);
        assert_eq!(session.output_tokens, 220);
        assert!(session.priced);
    }

    #[test]
    fn log_text_cannot_steer_the_terminal() {
        let line = r#"{"type":"assistant","cwd":"/work/a\u001b[2Jpp","message":{"model":"local\u001b[31m\n1 FAKE","usage":{"input_tokens":1},"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/work/a\rb\u202e.ts"}},{"type":"tool_use","name":"Read","input":{"file_path":"/work/a\rb\u202e.ts"}}]}}"#;
        let path = temp_jsonl("claude-escapes", line);
        let session = parse_claude(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(session.cwd, "/work/a?[2Jpp");
        assert_eq!(session.unpriced_models, ["local?[31m?1 FAKE"]);
        assert_eq!(session.top_reread_file, "/work/a?b?.ts");
    }

    #[test]
    fn codex_cache_fields_never_exceed_the_input_total() {
        let line = r#"{"payload":{"model":"gpt-5-codex","type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":80,"cache_write_input_tokens":50,"output_tokens":10}}}}"#;
        let path = temp_jsonl("codex-overlap", line);
        let session = parse_codex(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(session.cache_read_tokens, 80);
        assert_eq!(session.cache_write_tokens, 20);
        assert_eq!(session.total_tokens(), 110);
    }

    #[test]
    fn prices_each_model_in_a_mixed_claude_session() {
        let opus = r#"{"type":"assistant","message":{"model":"claude-opus-4-1","usage":{"input_tokens":1000000,"output_tokens":0}}}"#;
        let sonnet = r#"{"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":0,"output_tokens":2000000}}}"#;
        let path = temp_jsonl("claude-mixed-model", &format!("{opus}\n{sonnet}\n"));

        let session = parse_claude(&path).unwrap();
        std::fs::remove_file(path).unwrap();

        assert_eq!(session.model, "claude-sonnet-4");
        assert!((session.cost_usd - 45.0).abs() < f64::EPSILON);
        assert!(session.priced);
    }

    #[test]
    fn skips_claude_logs_without_assistant_usage() {
        let path = temp_jsonl(
            "claude-no-usage",
            r#"{"type":"user","cwd":"/work/app","message":{"content":"hello"}}"#,
        );

        let session = parse_claude(&path);
        std::fs::remove_file(path).unwrap();

        assert!(session.is_none());
    }

    #[test]
    fn diagnostics_distinguish_missing_roots_and_unreadable_roots() {
        let home = temp_jsonl("scan-home", "");
        std::fs::remove_file(&home).unwrap();
        let since = Timestamp::now() - jiff::SignedDuration::from_hours(24);
        let empty = scan_home(&home, since);
        assert_eq!(empty.diagnostics.roots_found, 0);
        assert_eq!(empty.diagnostics.io_errors, 0);

        let claude = home.join(".claude/projects");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(claude.join("usage.jsonl"), concat!(
            "{broken}\n",
            r#"{"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":10}}}"#
        )).unwrap();
        std::fs::write(claude.join("no-usage.jsonl"), r#"{"type":"user"}"#).unwrap();
        std::fs::write(claude.join("broken.jsonl"), "{unfinished").unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        // A regular file where a log directory should be reliably produces an I/O error.
        std::fs::write(home.join(".codex/sessions"), "not a directory").unwrap();
        let scan = scan_home(&home, since);
        std::fs::remove_dir_all(home).unwrap();
        assert_eq!(scan.sessions.len(), 1);
        assert_eq!(scan.diagnostics.roots_found, 2);
        assert_eq!(scan.diagnostics.files_discovered, 3);
        assert_eq!(scan.diagnostics.files_opened, 3);
        assert_eq!(scan.diagnostics.sessions_parsed, 1);
        assert_eq!(scan.diagnostics.files_without_usage, 2);
        assert_eq!(scan.diagnostics.io_errors, 1);
        assert_eq!(scan.diagnostics.malformed_lines, 2);
        assert!(scan
            .diagnostics
            .summary()
            .starts_with("Scan (partial input):"));
    }

    #[test]
    fn scan_counters_only_include_files_in_the_activity_window() {
        let home = temp_jsonl("scan-window", "");
        std::fs::remove_file(&home).unwrap();
        let root = home.join(".claude/projects");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("old.jsonl"), "malformed").unwrap();
        let scan = scan_home(
            &home,
            Timestamp::now() + jiff::SignedDuration::from_hours(24),
        );
        std::fs::remove_dir_all(home).unwrap();
        assert_eq!(scan.diagnostics.roots_found, 1);
        assert_eq!(scan.diagnostics.files_discovered, 0);
        assert_eq!(scan.diagnostics.files_opened, 0);
        assert_eq!(scan.diagnostics.malformed_lines, 0);
    }

    #[test]
    fn known_zero_and_unpriced_zero_have_different_labels() {
        let mut session = crate::demo::demo_sessions(Timestamp::now()).remove(0);
        session.cost_usd = 0.0;
        assert_eq!(session.cost_label(), "$0.00");
        session.priced = false;
        assert_eq!(session.cost_label(), "$0.00+?");
    }

    #[test]
    fn failed_open_is_not_reported_as_an_empty_log() {
        let path = temp_jsonl("deleted", "");
        std::fs::remove_file(&path).unwrap();
        let mut diagnostics = ScanDiagnostics::default();
        assert!(parse_claude_with(&path, &mut diagnostics).is_none());
        assert_eq!(diagnostics.files_opened, 0);
        assert_eq!(diagnostics.io_errors, 1);
        assert_eq!(diagnostics.files_without_usage, 0);
    }

    #[test]
    fn codex_does_not_price_from_a_malformed_model_record() {
        let path = temp_jsonl(
            "codex-malformed",
            concat!(
                r#"{"model":"gpt-5-codex","broken":"#,
                "\n",
                r#"{"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":20}}}}"#,
                "\n{truncated"
            ),
        );
        let mut diagnostics = ScanDiagnostics::default();
        let session = super::parse_codex(&path, &mut diagnostics).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(diagnostics.malformed_lines, 2);
        assert!(!session.priced);
        assert_eq!(session.unpriced_tokens, 120);
        assert_eq!(session.cost_label(), "$0.00+?");
    }

    #[test]
    fn mixed_unknown_usage_keeps_its_identity_and_known_subtotal() {
        let path = temp_jsonl(
            "unknown-model",
            concat!(
                r#"{"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":1000000}}}"#,
                "\n",
                r#"{"type":"assistant","message":{"model":"unknown-local","usage":{"input_tokens":100,"output_tokens":20}}}"#
            ),
        );
        let session = parse_claude(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(session.model, "claude-sonnet-4");
        assert!(!session.priced);
        assert_eq!(session.unpriced_models, vec!["unknown-local"]);
        assert_eq!(session.unpriced_tokens, 120);
        assert_eq!(session.cost_label(), "$3.00+?");
    }

    #[test]
    fn invalid_utf8_is_a_read_error_not_silent_zero_usage() {
        let path = temp_jsonl("invalid-utf8", "");
        let mut bytes = vec![0xff, b'\n'];
        bytes.extend_from_slice(br#"{"type":"assistant","message":{"model":"claude-sonnet-4","usage":{"input_tokens":10}}}"#);
        std::fs::write(&path, bytes).unwrap();
        let mut diagnostics = ScanDiagnostics::default();
        let session = parse_claude_with(&path, &mut diagnostics).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(session.input_tokens, 10);
        assert_eq!(diagnostics.io_errors, 1);
    }

    #[test]
    fn cache_share_counts_cache_writes_as_uncached_input() {
        let session = &crate::demo::demo_sessions(Timestamp::now())[0];
        let uncached = session.input_tokens + session.cache_write_tokens;
        let cached = session.cache_read_tokens;
        assert!(uncached > 0 && cached > 0);
        let expected = cached as f64 / (uncached + cached) as f64;

        assert!((session.cache_share() - expected).abs() < f64::EPSILON);
    }
}

#[cfg(test)]
#[path = "claude_dedup_tests.rs"]
mod claude_dedup_tests;
