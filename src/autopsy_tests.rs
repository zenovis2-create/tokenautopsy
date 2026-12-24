//! Contract tests for the autopsy numbers and for choosing a session.
use super::*;
use crate::demo::demo_sessions;
use crate::sources::{claude_session, Response};
use crate::test_rng::Rng;

const SEED: u64 = 0xA070_2026_1224;
const CASES: usize = 2000;

struct Case {
    responses: Vec<Response>,
    /// (path index, range index or `None` for a change), in log order
    calls: Vec<(usize, Option<u64>)>,
}

fn generate(rng: &mut Rng) -> Case {
    let responses = (0..rng.below(30))
        .map(|n| Response {
            at: Some(Timestamp::now() + jiff::SignedDuration::from_secs(n as i64)),
            model: ["claude-opus-5-6", "claude-haiku-5-5", "unknown-local"][rng.below(3) as usize]
                .into(),
            usage: RequestUsage {
                input: rng.below(3) * rng.below(90_000),
                cache_write: rng.below(2) * rng.below(80_000),
                cache_write_long: rng.below(2) * rng.below(80_000),
                cache_read: rng.below(3) * rng.below(150_000),
                output: rng.below(2) * rng.below(9_000),
            },
            sidechain: false,
        })
        .collect();
    let calls = (0..rng.below(25))
        .map(|_| {
            let change = rng.chance(25);
            (rng.below(4) as usize, (!change).then(|| rng.below(2)))
        })
        .collect();
    Case { responses, calls }
}

fn session(case: &Case) -> Session {
    let calls = case.calls.iter().map(|(path, range)| FileCall {
        path: format!("/r/{path}"),
        action: range.map_or(FileAction::Change, |r| FileAction::Read(r.to_string())),
    });
    let detail = Detail {
        responses: case.responses.clone(),
        calls: calls.collect(),
    };
    claude_session("id".into(), "/r".into(), detail)
}

/// [output, cache read, cache write, input] in dollars, rates written out again.
fn expected_costs(r: &Response) -> Option<[f64; 4]> {
    let u = r.usage;
    let prompt = u.input + u.cache_write + u.cache_write_long + u.cache_read;
    let [input, w5, w1h, read, output] = match r.model.as_str() {
        "claude-opus-5-6" => [4.0, 5.0, 8.0, 0.2, 20.0],
        "claude-haiku-5-5" if prompt <= 100_000 => [0.1, 0.125, 0.2, 0.01, 0.5],
        "claude-haiku-5-5" => [0.5, 0.625, 1.0, 0.05, 2.5],
        _ => return None,
    };
    let write = u.cache_write as f64 * w5 + u.cache_write_long as f64 * w1h;
    let buckets = [
        u.output as f64 * output,
        u.cache_read as f64 * read,
        write,
        u.input as f64 * input,
    ];
    Some(buckets.map(|micro| micro / 1e6))
}

type Buckets = fn(&Session) -> Vec<Bucket>;
type Rereads = fn(&[FileCall]) -> Vec<RereadFile>;

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

fn check(case: &Case, buckets: Buckets, rereads: Rereads) -> Result<(), &'static str> {
    let s = session(case);
    let priced: Vec<(u64, [f64; 4])> = case
        .responses
        .iter()
        .filter_map(|r| Some((r.usage.prompt_tokens(), expected_costs(r)?)))
        .collect();

    let actual = buckets(&s);
    if !close(actual.iter().map(|b| b.cost_usd).sum(), s.cost_usd) {
        return Err("buckets do not add up to the session cost");
    }
    let order = [
        Kind::Output,
        Kind::CacheReads,
        Kind::CacheWrites,
        Kind::FreshInput,
    ];
    for (n, kind) in order.into_iter().enumerate() {
        let expected = priced.iter().map(|(_, costs)| costs[n]).sum();
        let bucket = actual.iter().find(|b| b.kind == kind).unwrap();
        if !close(bucket.cost_usd, expected) {
            return Err("one bucket is wrong");
        }
    }

    let detail = per_response(&s, s.detail.as_ref().unwrap());
    let long = priced.iter().filter(|(context, _)| *context > 200_000);
    let long: f64 = long.map(|(_, costs)| costs.iter().sum::<f64>()).sum();
    if !close(detail.above_long_context.cost_usd, long) {
        return Err("long-context cost is wrong");
    }
    let mut costs: Vec<f64> = priced.iter().map(|(_, c)| c.iter().sum()).collect();
    costs.sort_by(|a, b| b.total_cmp(a));
    let listed = detail.most_expensive.iter().map(|r| r.cost_usd);
    if !listed.zip(&costs).all(|(a, b)| close(a, *b)) {
        return Err("top responses are wrong");
    }
    let models: f64 = detail.models.iter().filter_map(|m| m.cost_usd).sum();
    if !close(models, s.cost_usd) {
        return Err("models do not add up to the session cost");
    }

    // For every read, search backwards for the same range before any change.
    let found = rereads(&s.detail.as_ref().unwrap().calls);
    for path in 0..4 {
        let own: Vec<Option<u64>> = case
            .calls
            .iter()
            .filter(|(p, _)| *p == path)
            .map(|(_, range)| *range)
            .collect();
        let reads = own.iter().flatten().count() as u64;
        let unchanged = (0..own.len())
            .filter(|&n| own[n].is_some())
            .filter(|&n| {
                let earlier = own[..n].iter().rev().take_while(|c| c.is_some());
                earlier.into_iter().any(|c| *c == own[n])
            })
            .count() as u64;
        let name = format!("/r/{path}");
        let actual = found.iter().find(|f| f.path == name);
        let expected = (reads > 1).then_some((reads, unchanged));
        if actual.map(|f| (f.reads, f.same_range_unchanged)) != expected {
            return Err("re-read counts are wrong");
        }
    }
    Ok(())
}

#[test]
fn property_autopsy_numbers_match_the_generated_session() {
    let mut rng = Rng(SEED);
    let mut reached: BTreeMap<&str, usize> = BTreeMap::new();
    for number in 0..CASES {
        let case = generate(&mut rng);
        let s = session(&case);
        let report = build(std::slice::from_ref(&s), 0, 7, Timestamp::now(), None);
        let detail = report.detail.as_ref().unwrap();
        let mut mark = |condition: bool, name| {
            if condition {
                *reached.entry(name).or_default() += 1;
            }
        };
        mark(case.responses.is_empty(), "no responses");
        mark(!s.priced, "unpriced usage");
        mark(detail.models.len() > 1, "several models");
        mark(detail.above_long_context.responses > 0, "long context");
        mark(detail.cold_cache_breaks.count == 0, "no breaks");
        mark(!detail.reread_files.is_empty(), "re-read file");
        let repeated = |f: &RereadFile| f.same_range_unchanged > 0;
        mark(detail.reread_files.iter().any(repeated), "same range");
        mark(report.driver.rule == Rule::NoKnownCost, "rule: no cost");
        mark(report.driver.rule == Rule::FewResponses, "rule: few");
        mark(report.driver.rule == Rule::LongContext, "rule: long");
        mark(report.driver.rule == Rule::LargestBucket, "rule: bucket");
        for line in report.render(Paint(false)).lines() {
            assert!(crate::text::width(line) <= MAX_WIDTH, "{line}");
        }
        if let Err(error) = check(&case, buckets, reread_files) {
            panic!("seed {SEED:#x}, case {number}: {error}");
        }
    }
    println!("seed {SEED:#x}, {CASES} cases, branches reached: {reached:?}");
    assert_eq!(reached.len(), 11, "generator missed a branch: {reached:?}");
    assert!(reached.values().all(|hits| *hits >= 20), "{reached:?}");
}

/// Prices the session totals at once, ignoring per-request tiers and lifetimes.
fn cumulative_buckets(session: &Session) -> Vec<Bucket> {
    let mut session = session.clone();
    session.detail = None;
    buckets(&session)
}

/// Compares ranges but forgets that the file was edited in between.
fn ignoring_edits(calls: &[FileCall]) -> Vec<RereadFile> {
    let reads = calls.iter().filter(|c| c.action != FileAction::Change);
    reread_files(&reads.cloned().collect::<Vec<_>>())
}

#[test]
fn control_cumulative_pricing_or_ignored_edits_violate_the_property() {
    let mut rng = Rng(SEED);
    let cases: Vec<Case> = (0..CASES).map(|_| generate(&mut rng)).collect();
    let failing = |buckets: Buckets, rereads: Rereads, error| {
        let results = cases.iter().map(|c| check(c, buckets, rereads));
        results.filter(|r| *r == Err(error)).count()
    };
    let sum = "buckets do not add up to the session cost";
    let pricing = failing(cumulative_buckets, reread_files, sum);
    let edits = failing(buckets, ignoring_edits, "re-read counts are wrong");
    println!("cumulative pricing fails {pricing}/{CASES}, ignored edits {edits}/{CASES}");
    assert!(pricing > CASES / 20 && edits > CASES / 20);
}

#[test]
fn cold_cache_is_named_only_when_it_is_a_quarter_of_the_cost() {
    let sessions = demo_sessions(Timestamp::now());
    for index in 0..sessions.len() {
        let report = build(&sessions, index, 7, Timestamp::now(), None);
        let cold = report
            .detail
            .as_ref()
            .is_some_and(|d| d.cold_cache_breaks.extra_cost_usd >= 0.25 * sessions[index].cost_usd);
        assert_eq!(report.driver.rule == Rule::ColdCache, cold);
    }
}

#[test]
fn sessions_are_chosen_by_rank_exact_id_or_unique_prefix() {
    let mut sessions = demo_sessions(Timestamp::now());
    let order = ranked_order(&sessions);
    let pick = |s: &[Session], wanted: &str| select(s, Some(wanted));
    assert_eq!(select(&sessions, None), Ok(order[0]));
    assert_eq!(pick(&sessions, "2"), Ok(order[1]));
    assert_eq!(pick(&sessions, "0"), Err(Miss::RankOutOfRange));
    assert_eq!(pick(&sessions, "6"), Err(Miss::RankOutOfRange));
    assert_eq!(pick(&sessions, "7f3c91d2"), Ok(0));
    assert_eq!(pick(&sessions, ""), Err(Miss::NotFound));
    assert_eq!(pick(&sessions, "nope"), Err(Miss::NotFound));
    let rollout = format!("rollout-2026-12-24T01-02-03-{}.jsonl", sessions[1].id);
    assert_eq!(pick(&sessions, &rollout), Ok(1));

    for (session, id) in
        sessions
            .iter_mut()
            .zip(["session-1", "session-10", "12345678-a", "x", "x"])
    {
        session.id = id.into();
    }
    assert_eq!(pick(&sessions, "session-1"), Ok(0));
    assert_eq!(pick(&sessions, "12345678"), Ok(2));
    let miss = pick(&sessions, "session").unwrap_err();
    let text = explain(&miss, &sessions, 7);
    assert!(text.starts_with("2 match;"), "{text}");
    assert!(text.contains("session-1 ") && text.contains("session-10 "));
    assert!(matches!(pick(&sessions, "x"), Err(Miss::Ambiguous(_))));
    assert_eq!(select(&[], None), Err(Miss::NoSessions));
}

#[test]
fn property_every_short_id_finds_its_own_session() {
    let mut rng = Rng(SEED);
    let template = demo_sessions(Timestamp::now()).remove(1);
    let mut longer = 0;
    for _ in 0..1000 {
        let mut ids: Vec<String> = (0..1 + rng.below(12))
            .map(|n| {
                let shared = [
                    "019f4c1a-6b7d",
                    "agent-a1b2c3d",
                    "세션아이디세션아이디세션",
                    "",
                ];
                let head = shared[rng.below(4) as usize];
                format!("{head}{:x}-{n}-tail", rng.below(1 << 20))
            })
            .collect();
        ids.sort();
        let sessions: Vec<Session> = ids
            .iter()
            .map(|id| Session {
                id: id.clone(),
                ..template.clone()
            })
            .collect();
        for (index, short) in short_ids(&sessions).iter().enumerate() {
            longer += usize::from(short.chars().count() > 12);
            assert_eq!(select(&sessions, Some(short)), Ok(index), "{ids:?}");
        }
    }
    assert!(longer > 100);
}

#[test]
fn only_logs_in_the_sessions_own_folder_are_attached() {
    let mut sessions = demo_sessions(Timestamp::now());
    assert!(subagents(&sessions[0], &sessions).is_none());
    sessions[2].parent = Some(sessions[0].id.clone());
    sessions[3].parent = Some("another session".into());
    let attached = subagents(&sessions[0], &sessions).unwrap();
    assert_eq!(attached.logs, 1);
    assert_eq!(attached.known_cost_usd, sessions[2].cost_usd);
    let text = build(&sessions, 0, 7, Timestamp::now(), None).render(Paint(false));
    assert!(text.contains("Subagents started by this session: 1 log,"));
}
