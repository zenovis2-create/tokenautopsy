//! Contract tests for `parse_claude` + `resolve_claude`.
//!
//! The property test generates abstract API responses, computes the expected
//! totals from them, and only then renders them to JSONL. The oracle never calls
//! the parser or the price table.
use super::*;
use crate::test_rng::Rng;
use serde_json::json;

const SEED: u64 = 0x5EED_2026_1224;
const CASES: usize = 3000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Split {
    Absent,
    Exact,
    /// The split leaves this many written tokens unlabelled.
    Partial(u64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Tokens {
    input: u64,
    write_5m: u64,
    write_1h: u64,
    read: u64,
    output: u64,
    split: Split,
}

/// One JSONL line repeating the response.
#[derive(Clone, Debug)]
struct Copy {
    file: usize,
    tokens: Tokens,
    /// (tool_use id, path index)
    tool: Option<(Option<String>, usize)>,
}

#[derive(Clone, Debug)]
struct Message {
    id: Option<String>,
    request: Option<String>,
    model: &'static str,
    copies: Vec<Copy>,
}

#[derive(Clone, Debug)]
struct Case {
    /// Start minute per file; `None` means no timestamp anywhere in the file.
    starts: Vec<Option<u32>>,
    messages: Vec<Message>,
    malformed: Vec<usize>,
    shuffle: u64,
}

const READ_PATHS: [&str; 3] = ["/r/a", "/r/b", "/r/c"];
const MODELS: [&str; 5] = [
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-haiku-5-5",
    "unknown-local",
    "<synthetic>",
];

fn generate(rng: &mut Rng) -> Case {
    let file_count = 1 + rng.below(4) as usize;
    let starts = (0..file_count)
        .map(|_| (!rng.chance(15)).then(|| rng.below(3) as u32))
        .collect();
    let messages = (0..rng.below(7))
        .map(|n| {
            let model = MODELS[rng.below(5) as usize];
            // Two responses may share a message id but not the request id.
            let shares_id = rng.chance(15);
            let id = (!rng.chance(20)).then(|| format!("m{}", if shares_id { 0 } else { n }));
            let request = (shares_id || !rng.chance(25)).then(|| format!("r{n}"));
            let zero = model == "<synthetic>";
            let amount = |rng: &mut Rng, max| if zero { 0 } else { rng.below(max) };
            let base = Tokens {
                input: amount(rng, 60_000),
                write_5m: amount(rng, 40_000),
                write_1h: amount(rng, 40_000),
                read: amount(rng, 60_000),
                output: amount(rng, 5_000),
                split: Split::Exact,
            };
            let split = match rng.below(4) {
                0 => Split::Absent,
                1 => Split::Partial(rng.below(base.write_5m + 1)),
                _ => Split::Exact,
            };
            let base = Tokens { split, ..base };
            let snapshots = !zero && rng.chance(30);
            let copies = (0..1 + rng.below(4))
                .map(|k| {
                    let mut tokens = base;
                    if snapshots {
                        // Distinct outputs, so the largest is unambiguous.
                        tokens.output = base.output + (k * 7 + n) % 5 * 100 + k;
                        tokens.input = base.input + rng.below(50);
                    }
                    let tool = rng.chance(50).then(|| {
                        let slot = rng.below(2);
                        let tool_id = (!rng.chance(25)).then(|| format!("t{n}-{slot}"));
                        (tool_id, ((n + slot) % 3) as usize)
                    });
                    Copy {
                        file: rng.below(file_count as u64) as usize,
                        tokens,
                        tool,
                    }
                })
                .collect();
            Message {
                id,
                request,
                model,
                copies,
            }
        })
        .collect();
    let malformed = (0..rng.below(4))
        .map(|_| rng.below(file_count as u64) as usize)
        .collect();
    Case {
        starts,
        messages,
        malformed,
        shuffle: 1 + rng.below(1 << 30),
    }
}

fn file_path(index: usize) -> PathBuf {
    PathBuf::from(format!("/logs/{index}.jsonl"))
}

fn render(case: &Case) -> Vec<(PathBuf, String)> {
    let mut lines: Vec<Vec<String>> = vec![Vec::new(); case.starts.len()];
    for message in &case.messages {
        for copy in &message.copies {
            let t = copy.tokens;
            let mut usage = json!({
                "input_tokens": t.input,
                "cache_creation_input_tokens": t.write_5m + t.write_1h,
                "cache_read_input_tokens": t.read,
                "output_tokens": t.output,
            });
            let unlabelled = match t.split {
                Split::Absent => None,
                Split::Exact => Some(0),
                Split::Partial(n) => Some(n),
            };
            if let Some(unlabelled) = unlabelled {
                usage["cache_creation"] = json!({
                    "ephemeral_5m_input_tokens": t.write_5m - unlabelled,
                    "ephemeral_1h_input_tokens": t.write_1h,
                });
            }
            let mut content = vec![json!({"type": "text", "text": "x"})];
            if let Some((id, path)) = &copy.tool {
                let mut tool = json!({
                    "type": "tool_use", "name": "Read",
                    "input": {"file_path": READ_PATHS[*path]},
                });
                if let Some(id) = id {
                    tool["id"] = json!(id);
                }
                content.push(tool);
            }
            let mut line = json!({
                "type": "assistant",
                "message": {"model": message.model, "usage": usage, "content": content},
            });
            if let Some(id) = &message.id {
                line["message"]["id"] = json!(id);
            }
            if let Some(request) = &message.request {
                line["requestId"] = json!(request);
            }
            lines[copy.file].push(line.to_string());
        }
    }
    for (n, file) in case.malformed.iter().enumerate() {
        // Truncated copy of a plausible usage record: must never be counted.
        let broken = [
            r#"{"type":"assistant","message":{"id":"m0","model":"claude-opus-5-6","usage":{"input_tokens":999999}"#,
            "not json",
            "",
        ][n % 3];
        lines[*file].push(broken.to_string());
    }
    let mut rng = Rng(case.shuffle);
    lines
        .into_iter()
        .enumerate()
        .map(|(index, mut body)| {
            rng.shuffle(&mut body);
            let header = match case.starts[index] {
                Some(minute) => {
                    json!({"type": "user", "timestamp": format!("2026-12-24T00:{minute:02}:00Z")})
                }
                None => json!({"type": "user"}),
            };
            body.insert(0, header.to_string());
            // Terminate the last line too, or a trailing blank line would vanish.
            (file_path(index), body.join("\n") + "\n")
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Totals {
    /// input, cache write, cache read, output
    tokens: [u64; 4],
    unpriced_tokens: u64,
    priced: bool,
    rereads: u64,
    top_reread: u64,
}

#[derive(Clone, Debug, Default)]
struct Outcome {
    sessions: BTreeMap<PathBuf, Totals>,
    cost: BTreeMap<PathBuf, f64>,
    duplicates: usize,
    malformed: usize,
}

type Implementation = fn(&[(PathBuf, String)]) -> Outcome;

/// Rates written out again so that the oracle does not trust the price table.
fn expected_cost(model: &str, t: Tokens) -> Option<f64> {
    let prompt = t.input + t.write_5m + t.write_1h + t.read;
    let [input, w5m, w1h, read, output] = match model {
        "claude-opus-5-6" => [4.0, 5.0, 8.0, 0.2, 20.0],
        "claude-sonnet-5-6" => [2.0, 2.5, 4.0, 0.1, 10.0],
        "claude-haiku-5-5" if prompt <= 100_000 => [0.1, 0.125, 0.2, 0.01, 0.5],
        "claude-haiku-5-5" => [0.5, 0.625, 1.0, 0.05, 2.5],
        _ => return None,
    };
    // Without a split all writes fall back to the five-minute rate.
    let (short, long) = match t.split {
        Split::Absent => (t.write_5m + t.write_1h, 0),
        _ => (t.write_5m, t.write_1h),
    };
    let micro = t.input as f64 * input
        + short as f64 * w5m
        + long as f64 * w1h
        + t.read as f64 * read
        + t.output as f64 * output;
    Some(micro / 1e6)
}

/// Expected result, computed from the generated messages only.
fn oracle(case: &Case) -> Outcome {
    let mut expected = Outcome {
        malformed: case.malformed.len(),
        ..Default::default()
    };
    let start_order = |file: &usize| (case.starts[*file].unwrap_or(u32::MAX), *file);
    let mut reads: BTreeMap<usize, [u64; 3]> = BTreeMap::new();
    let mut tool_files: BTreeMap<&str, (usize, Vec<usize>)> = BTreeMap::new();

    for message in &case.messages {
        let copies = &message.copies;
        let mut counted: Vec<(usize, Tokens)> = copies.iter().map(|c| (c.file, c.tokens)).collect();
        if message.id.is_some() && !copies.is_empty() {
            let owner = copies.iter().map(|c| c.file).min_by_key(start_order);
            let largest = copies.iter().map(|c| c.tokens).max_by_key(|t| t.output);
            expected.duplicates += copies.len() - 1;
            counted = vec![(owner.unwrap(), largest.unwrap())];
        }
        for (file, t) in counted {
            let path = file_path(file);
            let session = expected.sessions.entry(path.clone()).or_insert(Totals {
                priced: true,
                ..Default::default()
            });
            let buckets = [t.input, t.write_5m + t.write_1h, t.read, t.output];
            for (sum, tokens) in session.tokens.iter_mut().zip(buckets) {
                *sum += tokens;
            }
            let cost = expected_cost(message.model, t);
            *expected.cost.entry(path).or_insert(0.0) += cost.unwrap_or(0.0);
            if cost.is_none() && message.model != "<synthetic>" {
                session.priced = false;
                session.unpriced_tokens += buckets.iter().sum::<u64>();
            }
        }
        for copy in copies {
            match &copy.tool {
                Some((Some(id), path)) => tool_files
                    .entry(id)
                    .or_insert((*path, Vec::new()))
                    .1
                    .push(copy.file),
                Some((None, path)) => reads.entry(copy.file).or_default()[*path] += 1,
                None => {}
            }
        }
    }
    for (path, files) in tool_files.into_values() {
        let owner = files.into_iter().min_by_key(start_order).unwrap();
        reads.entry(owner).or_default()[path] += 1;
    }
    for (file, counts) in reads {
        let path = file_path(file);
        expected.cost.entry(path.clone()).or_insert(0.0);
        let session = expected.sessions.entry(path).or_insert(Totals {
            priced: true,
            ..Default::default()
        });
        session.rereads = counts.iter().map(|c| c.saturating_sub(1)).sum();
        session.top_reread = counts.into_iter().max().unwrap();
    }
    expected
}

fn parse_all(files: &[(PathBuf, String)], diagnostics: &mut ScanDiagnostics) -> Vec<ClaudeFile> {
    files
        .iter()
        .filter_map(|(path, text)| parse_claude_lines(text.as_bytes(), path.clone(), diagnostics))
        .collect()
}

fn current(files: &[(PathBuf, String)]) -> Outcome {
    let mut diagnostics = ScanDiagnostics::default();
    let mut parsed = parse_all(files, &mut diagnostics);
    // `Session` has no log path: carry it through `cwd`.
    for file in &mut parsed {
        file.cwd = Some(file.path.to_string_lossy().into_owned());
    }
    let sessions = resolve_claude(parsed, &mut diagnostics);
    let mut outcome = Outcome {
        duplicates: diagnostics.duplicate_usage_records,
        malformed: diagnostics.malformed_lines,
        ..Default::default()
    };
    for s in sessions {
        let path = PathBuf::from(&s.cwd);
        outcome.cost.insert(path.clone(), s.cost_usd);
        outcome.sessions.insert(
            path,
            Totals {
                tokens: [
                    s.input_tokens,
                    s.cache_write_tokens,
                    s.cache_read_tokens,
                    s.output_tokens,
                ],
                unpriced_tokens: s.unpriced_tokens,
                priced: s.priced,
                rereads: s.reread_extras,
                top_reread: s.top_reread_count,
            },
        );
    }
    outcome
}

/// The behaviour before deduplication: every usage line and tool call is added.
/// Implemented by erasing the identities that v0.3.0 ignored.
fn per_line_sum(files: &[(PathBuf, String)]) -> Outcome {
    let erase = |line: &str| {
        let Ok(mut v) = serde_json::from_str::<Value>(line) else {
            return line.to_string();
        };
        if let Some(message) = v.get_mut("message").and_then(Value::as_object_mut) {
            message.remove("id");
            let content = message.get_mut("content").and_then(Value::as_array_mut);
            for item in content.into_iter().flatten() {
                item.as_object_mut().unwrap().remove("id");
            }
        }
        v.to_string()
    };
    let erased: Vec<_> = files
        .iter()
        .map(|(path, text)| {
            let body: String = text.lines().map(|line| erase(line) + "\n").collect();
            (path.clone(), body)
        })
        .collect();
    current(&erased)
}

fn sum_tokens(outcome: &Outcome) -> u64 {
    outcome.sessions.values().flat_map(|s| s.tokens).sum()
}

fn check(case: &Case, implementation: Implementation) -> Result<(), String> {
    let expected = oracle(case);
    let mut files = render(case);
    let naive = sum_tokens(&per_line_sum(&files));
    // Every rotation and its reverse stands for a directory iteration order.
    for order in 0..files.len() * 2 {
        if order == files.len() {
            files.reverse();
        }
        files.rotate_left(1);
        let actual = implementation(&files);
        if actual.sessions != expected.sessions {
            return Err(format!(
                "sessions differ\n expected {:?}\n actual   {:?}",
                expected.sessions, actual.sessions
            ));
        }
        for (path, cost) in &expected.cost {
            if (actual.cost[path] - cost).abs() > 1e-9 {
                return Err(format!("cost {} != expected {cost}", actual.cost[path]));
            }
        }
        if (actual.duplicates, actual.malformed) != (expected.duplicates, expected.malformed) {
            return Err("diagnostic counters differ".into());
        }
        if sum_tokens(&actual) > naive {
            return Err("total exceeds the plain per-line sum".into());
        }
    }
    Ok(())
}

/// Greedily drop messages, copies, tools and malformed lines while it still fails.
fn shrink(mut case: Case, implementation: Implementation) -> Case {
    loop {
        let mut candidates = Vec::new();
        for m in 0..case.messages.len() {
            let mut smaller = case.clone();
            smaller.messages.remove(m);
            candidates.push(smaller);
            for c in 0..case.messages[m].copies.len() {
                let mut smaller = case.clone();
                smaller.messages[m].copies.remove(c);
                candidates.push(smaller);
                if case.messages[m].copies[c].tool.is_some() {
                    let mut smaller = case.clone();
                    smaller.messages[m].copies[c].tool = None;
                    candidates.push(smaller);
                }
            }
        }
        for i in 0..case.malformed.len() {
            let mut smaller = case.clone();
            smaller.malformed.remove(i);
            candidates.push(smaller);
        }
        match candidates
            .into_iter()
            .find(|c| check(c, implementation).is_err())
        {
            Some(smaller) => case = smaller,
            None => return case,
        }
    }
}

/// Branches of the contract a generated case exercises.
fn branches(case: &Case) -> Vec<&'static str> {
    let mut hit = Vec::new();
    let mut mark = |condition: bool, name| {
        if condition {
            hit.push(name);
        }
    };
    mark(!case.malformed.is_empty(), "malformed line");
    for (n, m) in case.messages.iter().enumerate() {
        let files: HashSet<usize> = m.copies.iter().map(|c| c.file).collect();
        let starts: HashSet<_> = files.iter().map(|f| case.starts[*f]).collect();
        let identified = m.id.is_some();
        let repeated = m.copies.len() > 1;
        let crosses = identified && files.len() > 1;
        mark(identified && repeated && files.len() == 1, "same-file dup");
        mark(crosses, "cross-file dup");
        mark(crosses && starts.len() == 1, "start tie by path");
        mark(
            crosses && starts.len() > 1 && starts.contains(&None),
            "copy in file without start",
        );
        mark(!identified && repeated, "repeated line without message id");
        mark(identified && m.request.is_none(), "missing request id");
        mark(
            identified && case.messages[..n].iter().any(|o| o.id == m.id),
            "one message id, two requests",
        );
        let first_output = m.copies[0].tokens.output;
        mark(
            identified && m.copies.iter().any(|c| c.tokens.output != first_output),
            "disagreeing copies",
        );
        mark(m.model == "unknown-local", "unpriced model");
        mark(m.model == "<synthetic>", "synthetic zero");
        for (k, c) in m.copies.iter().enumerate() {
            let t = c.tokens;
            let prompt = t.input + t.write_5m + t.write_1h + t.read;
            if m.model == "claude-haiku-5-5" {
                mark(prompt <= 100_000, "haiku low tier");
                mark(prompt > 100_000, "haiku high tier");
            }
            mark(t.split == Split::Absent, "split absent");
            mark(
                matches!(t.split, Split::Partial(n) if n > 0),
                "split partial",
            );
            if let Some((id, _)) = &c.tool {
                mark(id.is_none(), "tool without id");
                let twin = |o: &&Copy| matches!(&o.tool, Some((other, _)) if other == id);
                if let (Some(_), Some(o)) = (id, m.copies[..k].iter().find(twin)) {
                    mark(o.file == c.file, "same-file tool dup");
                    mark(o.file != c.file, "cross-file tool dup");
                }
            }
        }
    }
    hit
}

#[test]
fn property_each_response_counts_once_in_any_layout() {
    let mut rng = Rng(SEED);
    let mut reached: BTreeMap<&str, usize> = BTreeMap::new();
    for number in 0..CASES {
        let case = generate(&mut rng);
        for branch in branches(&case) {
            *reached.entry(branch).or_default() += 1;
        }
        if check(&case, current).is_err() {
            let small = shrink(case, current);
            panic!(
                "seed {SEED:#x}, case {number}: {}\nsmallest failing case: {small:#?}",
                check(&small, current).unwrap_err()
            );
        }
    }
    println!("seed {SEED:#x}, {CASES} cases, branches reached: {reached:?}");
    assert_eq!(reached.len(), 18, "generator missed a branch: {reached:?}");
    assert!(reached.values().all(|hits| *hits >= 20), "{reached:?}");
}

#[test]
fn control_old_per_line_sum_violates_the_property() {
    let mut rng = Rng(SEED);
    let cases: Vec<Case> = (0..CASES).map(|_| generate(&mut rng)).collect();
    let failing: Vec<&Case> = cases
        .iter()
        .filter(|case| check(case, per_line_sum).is_err())
        .collect();
    assert!(
        !failing.is_empty(),
        "the property cannot detect the old bug"
    );
    let small = shrink(failing[0].clone(), per_line_sum);
    println!(
        "old per-line sum fails {}/{CASES} cases (seed {SEED:#x}); smallest: {small:?}",
        failing.len()
    );
    // It must fail on the totals themselves, not merely on the new counters.
    let error = check(&small, per_line_sum).unwrap_err();
    assert!(error.starts_with("sessions differ"), "{error}");
    assert_eq!(small.messages.len(), 1);
    assert_eq!(small.messages[0].copies.len(), 2);
}

fn resolve(files: &[(&str, &str)]) -> (Vec<Session>, ScanDiagnostics) {
    let files: Vec<_> = files
        .iter()
        .map(|(path, text)| (PathBuf::from(path), text.to_string()))
        .collect();
    let mut diagnostics = ScanDiagnostics::default();
    let parsed = parse_all(&files, &mut diagnostics);
    let sessions = resolve_claude(parsed, &mut diagnostics);
    (sessions, diagnostics)
}

#[test]
fn equal_output_snapshots_resolve_the_same_way_in_either_order() {
    let line = |input: u64, model: &str| {
        json!({"type": "assistant", "requestId": "r", "message": {
            "id": "m", "model": model, "usage": {"input_tokens": input, "output_tokens": 5}}})
        .to_string()
    };
    let (a, b) = (line(10, "claude-opus-5-6"), line(20, "claude-sonnet-5-6"));
    for text in [format!("{a}\n{b}"), format!("{b}\n{a}")] {
        let (sessions, diagnostics) = resolve(&[("a", &text)]);
        assert_eq!(sessions[0].input_tokens, 20);
        assert_eq!(sessions[0].model, "claude-sonnet-5-6");
        assert_eq!(diagnostics.duplicate_usage_records, 1);
    }
}

#[test]
fn extreme_and_odd_values_do_not_overflow_or_panic() {
    let max = u64::MAX;
    let line = json!({"type": "assistant", "message": {"model": "claude-opus-5-6", "usage": {
        "input_tokens": max, "cache_creation_input_tokens": max,
        "cache_read_input_tokens": max, "output_tokens": max,
        "cache_creation": {"ephemeral_1h_input_tokens": max, "ephemeral_5m_input_tokens": max}}}})
    .to_string();
    let odd = r#"[1]
null
{"type":"assistant","message":7}
{"type":"assistant","message":{"id":3,"model":"claude-opus-5-6","usage":null,"content":{}}}
{"type":"assistant","message":{"id":"","model":"claude-opus-5-6","usage":{"input_tokens":-4,"cache_creation":[]},"content":[1,{"type":"tool_use","name":"Read"}]}}"#;
    let text = format!("{line}\n{odd}\n{line}");
    let (sessions, diagnostics) = resolve(&[("a", &text)]);
    assert_eq!(sessions[0].total_tokens(), max);
    assert!(sessions[0].cost_usd.is_finite());
    assert_eq!(diagnostics.duplicate_usage_records, 0);
}

#[test]
fn split_larger_than_the_total_is_clamped_and_missing_total_uses_the_split() {
    let usage = |v: Value| claude_usage(&v);
    let clamped = usage(json!({"cache_creation_input_tokens": 10,
        "cache_creation": {"ephemeral_1h_input_tokens": 30, "ephemeral_5m_input_tokens": 5}}));
    assert_eq!((clamped.cache_write, clamped.cache_write_long), (0, 10));
    let split_only = usage(json!({
        "cache_creation": {"ephemeral_1h_input_tokens": 30, "ephemeral_5m_input_tokens": 5}}));
    assert_eq!(
        (split_only.cache_write, split_only.cache_write_long),
        (5, 30)
    );
}

#[test]
fn scan_drops_a_fork_that_only_repeats_an_earlier_file() {
    let home = std::env::temp_dir().join(format!("tokenautopsy-fork-{}", std::process::id()));
    let root = home.join(".claude/projects/p");
    std::fs::create_dir_all(&root).unwrap();
    let line = |cwd: &str, minute: u32| {
        json!({"type": "assistant", "cwd": cwd, "requestId": "r",
            "timestamp": format!("2026-12-24T00:{minute:02}:00Z"),
            "message": {"id": "m", "model": "claude-opus-5-6",
                "usage": {"input_tokens": 1_000_000}}})
        .to_string()
    };
    let original = line("/original", 1);
    std::fs::write(root.join("z.jsonl"), format!("{original}\n{original}")).unwrap();
    std::fs::write(root.join("a.jsonl"), line("/fork", 2)).unwrap();
    let scan = scan_home(
        &home,
        Timestamp::now() - jiff::SignedDuration::from_hours(24),
    );
    std::fs::remove_dir_all(home).unwrap();

    assert_eq!(scan.sessions.len(), 1);
    assert_eq!(scan.sessions[0].cwd, "/original");
    assert_eq!(scan.sessions[0].cost_usd, 4.0);
    assert!(scan.sessions[0].updated.is_some());
    let d = &scan.diagnostics;
    assert_eq!((d.files_opened, d.sessions_parsed), (2, 1));
    assert_eq!((d.files_without_usage, d.files_fully_duplicated), (0, 1));
    assert_eq!(d.duplicate_usage_records, 2);
}

#[test]
fn synthetic_zero_usage_is_priced_but_synthetic_tokens_are_not() {
    let line = |model: &str, tokens: u64| {
        json!({"type": "assistant", "message": {"model": model,
            "usage": {"input_tokens": tokens}}})
        .to_string()
    };
    let paid = line("claude-opus-5-6", 1_000_000);
    let (sessions, _) = resolve(&[("a", &format!("{paid}\n{}", line("<synthetic>", 0)))]);
    assert!(sessions[0].priced);
    assert_eq!(sessions[0].cost_label(), "$4.00");
    let (sessions, _) = resolve(&[("a", &format!("{paid}\n{}", line("<synthetic>", 7)))]);
    assert_eq!(sessions[0].unpriced_models, ["<synthetic>"]);
    assert_eq!(sessions[0].unpriced_tokens, 7);
}

#[test]
fn detail_keeps_the_earliest_time_the_file_calls_and_the_subagent_link() {
    let line = |second: u32, output: u64, tool: Value| {
        json!({"type": "assistant", "requestId": "r",
            "timestamp": format!("2026-12-24T00:00:{second:02}Z"),
            "message": {"id": "m", "model": "claude-opus-5-6",
                "usage": {"output_tokens": output}, "content": [tool]}})
        .to_string()
    };
    let tool = |id: &str, name: &str, input: Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let text = [
        line(
            9,
            5,
            tool("a", "Read", json!({"file_path": "/f", "offset": 3})),
        ),
        line(4, 1, tool("b", "Edit", json!({"file_path": "/f"}))),
        line(
            6,
            1,
            tool("c", "NotebookEdit", json!({"notebook_path": "/n"})),
        ),
        line(7, 1, tool("d", "Bash", json!({"command": "x"}))),
        line(
            8,
            1,
            tool("a", "Read", json!({"file_path": "/f", "offset": 3})),
        ),
    ]
    .join("\n");
    let (sessions, _) = resolve(&[("/p/parent-id/subagents/x/agent-1.jsonl", &text)]);
    let session = &sessions[0];
    assert_eq!(session.id, "agent-1");
    assert!(session.subagent);
    assert_eq!(session.parent.as_deref(), Some("parent-id"));
    let detail = session.detail.as_ref().unwrap();
    assert_eq!(detail.responses.len(), 1);
    assert_eq!(detail.responses[0].at, parse_ts("2026-12-24T00:00:04Z"));
    assert_eq!(detail.responses[0].usage.output, 5);
    let calls: Vec<_> = detail
        .calls
        .iter()
        .map(|c| (c.path.as_str(), &c.action))
        .collect();
    let read = FileAction::Read("3||".into());
    assert_eq!(
        calls,
        [
            ("/f", &read),
            ("/f", &FileAction::Change),
            ("/n", &FileAction::Change)
        ]
    );

    let named = |path: &str| subagent_from_path(Path::new(path));
    assert_eq!(named("/p/agent-1.jsonl"), (true, None));
    assert_eq!(named("/p/session.jsonl"), (false, None));
    let rollout = "/s/rollout-2026-12-24T01-02-03-019f4c1a-6b7d.jsonl";
    assert_eq!(id_from_path(Path::new(rollout)), "019f4c1a-6b7d");
    assert_eq!(session_id("rollout-short"), "rollout-short");
}
