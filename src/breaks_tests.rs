//! Contract tests for break detection. The generator builds a conversation in
//! time order and the oracle walks that known order with rates written out
//! again; the implementation only ever sees a shuffled copy.
use super::*;
use crate::pricing::RequestUsage;
use crate::sources::Detail;
use crate::test_rng::Rng;
use std::collections::BTreeMap;

const SEED: u64 = 0xB2EA_2026_1224;
const CASES: usize = 3000;

fn start() -> Timestamp {
    "2026-12-24T00:00:00Z".parse().unwrap()
}

/// Responses in true time order, ties in the documented order of usage.
fn generate(rng: &mut Rng) -> Vec<Response> {
    let mut now = start();
    let mut ordinal = 0;
    let mut model = "claude-opus-5-6";
    (0..rng.below(12))
        .map(|_| {
            let gap = match rng.below(12) {
                0 | 1 => 0,
                2 => 299,
                3 => 300,
                4 => 301,
                5 => 3_599,
                6 => 3_600,
                7 => 3_601,
                8 => 3_600 + rng.below(900_000) as i64,
                _ => 1 + rng.below(240) as i64,
            };
            now += jiff::SignedDuration::from_secs(gap);
            ordinal += 1;
            let written = match rng.below(6) {
                0 => 0,
                1 => 19_999,
                2 => 20_000,
                3 => rng.below(20_000),
                _ => 20_000 + rng.below(300_000),
            };
            let long = match rng.below(5) {
                0 => 0,
                1 => written / 2,
                2 => rng.below(written + 1),
                _ => written,
            };
            let notice = rng.chance(8);
            let usage = RequestUsage {
                // Strictly growing, so equal times still have a known order.
                input: ordinal * 10 + rng.below(10),
                cache_write: written - long,
                cache_write_long: long,
                // Mostly cold; sometimes the prefix is still there.
                cache_read: match rng.below(5) {
                    0..=2 => rng.below(15_000),
                    _ => rng.below(450_000),
                },
                output: rng.below(5_000),
            };
            if rng.chance(20) {
                let models = [
                    "claude-opus-5-6",
                    "claude-opus-5-6-20261101",
                    "claude-haiku-5-5",
                    "unknown-local",
                ];
                model = models[rng.below(4) as usize];
            }
            Response {
                at: (!rng.chance(8)).then_some(now),
                model: if notice {
                    "<synthetic>".into()
                } else {
                    model.into()
                },
                usage: if notice {
                    RequestUsage::default()
                } else {
                    usage
                },
                sidechain: rng.chance(10),
            }
        })
        .collect()
}

/// 5m write, 1h write, read; dollars per million tokens.
fn rates(r: &Response) -> Option<[f64; 3]> {
    let u = r.usage;
    let prompt = u.input + u.cache_write + u.cache_write_long + u.cache_read;
    match r.model.as_str() {
        "claude-opus-5-6" | "claude-opus-5-6-20261101" => Some([5.0, 8.0, 0.2]),
        "claude-haiku-5-5" if prompt <= 100_000 => Some([0.125, 0.2, 0.01]),
        "claude-haiku-5-5" => Some([0.625, 1.0, 0.05]),
        _ => None,
    }
}

/// (seconds since start, away, ttl, rebuilt, extra)
type Found = (i64, i64, i64, u64, Option<f64>);

/// `ordered` is the generated truth. Also names the branches reached.
fn oracle(ordered: &[Response], hit: &mut Vec<&'static str>) -> Vec<Found> {
    let mut found = Vec::new();
    let mut last: Option<(i64, u64, &str)> = None;
    let mut long_lived = false;
    for r in ordered {
        let Some(at) = r.at else {
            hit.push("no timestamp");
            continue;
        };
        let u = r.usage;
        let [short, long] = [u.cache_write, u.cache_write_long];
        let context = u.input + short + long + u.cache_read;
        if r.sidechain {
            hit.push("subagent line");
            continue;
        }
        if context == 0 {
            hit.push("local notice");
            continue;
        }
        let now = at.duration_since(start()).as_secs();
        let family = &r.model[..r.model.len().min(15)];
        if let Some((before, previous_context, previous_family)) = last {
            let away = now - before;
            let ttl = if long_lived { 3600 } else { 300 };
            if away == 0 {
                hit.push("equal time");
            }
            if away == ttl {
                hit.push("gap equals ttl");
            }
            if away > 300 && away <= 3600 && long_lived {
                hit.push("alive for one hour");
            }
            if away > ttl && short + long < 20_000 {
                hit.push("cold but small write");
            }
            let lost = previous_context - previous_context.min(u.cache_read);
            if away <= ttl || short + long < 20_000 {
            } else if family != previous_family {
                hit.push("model changed");
            } else if context * 2 < previous_context {
                hit.push("context was cut");
            } else if lost < 20_000 {
                hit.push("still served from cache");
            } else {
                let rebuilt = if short + long < lost {
                    hit.push("rebuilt all written");
                    short + long
                } else {
                    hit.push("rebuilt capped by lost context");
                    lost
                };
                hit.push(if long_lived { "1h break" } else { "5m break" });
                let extra = rates(r).map(|[w5, w1h, read]| {
                    let paid = (short as f64 * w5 + long as f64 * w1h) / (short + long) as f64;
                    rebuilt as f64 * (paid - read) / 1e6
                });
                hit.push(match extra {
                    Some(_) if context > 100_000 && r.model.contains("haiku") => "high tier",
                    Some(_) => "priced break",
                    None => "unpriced break",
                });
                found.push((now, away, ttl, rebuilt, extra));
            }
        }
        if short + long > 0 {
            long_lived = long > short;
        }
        last = Some((now, context, family));
    }
    found
}

type Implementation = fn(&[Response]) -> Vec<Break>;

fn check(ordered: &[Response], shuffle: u64, implementation: Implementation) -> Result<(), String> {
    let expected = oracle(ordered, &mut Vec::new());
    let mut rng = Rng(shuffle);
    let mut responses = ordered.to_vec();
    for _ in 0..3 {
        rng.shuffle(&mut responses);
        let actual = implementation(&responses);
        if actual.len() != expected.len() {
            return Err(format!(
                "{} breaks, expected {}",
                actual.len(),
                expected.len()
            ));
        }
        for (b, (at, away, ttl, rebuilt, extra)) in actual.iter().zip(&expected) {
            let seconds = b.at.duration_since(start()).as_secs();
            if (
                seconds,
                b.away_seconds,
                b.cache_ttl_seconds,
                b.rebuilt_tokens,
            ) != (*at, *away, *ttl, *rebuilt)
            {
                return Err(format!("{b:?} differs"));
            }
            match (b.extra_cost_usd, extra) {
                (None, None) => {}
                (Some(a), Some(e)) if (a - e).abs() < 1e-9 && a >= 0.0 => {}
                other => return Err(format!("extra cost {other:?}")),
            }
        }
        let extra: f64 = actual.iter().filter_map(|b| b.extra_cost_usd).sum();
        let writes: f64 = responses
            .iter()
            .filter_map(|r| {
                let u = r.usage;
                let [w5, w1h, _] = rates(r)?;
                Some((u.cache_write as f64 * w5 + u.cache_write_long as f64 * w1h) / 1e6)
            })
            .sum();
        if extra > writes + 1e-9 {
            return Err(format!("extra {extra} above cache-write cost {writes}"));
        }
    }
    Ok(())
}

#[test]
fn property_breaks_match_the_generated_timeline_in_any_order() {
    let mut rng = Rng(SEED);
    let mut reached: BTreeMap<&str, usize> = BTreeMap::new();
    for number in 0..CASES {
        let ordered = generate(&mut rng);
        let mut hit = Vec::new();
        oracle(&ordered, &mut hit);
        for branch in hit {
            *reached.entry(branch).or_default() += 1;
        }
        if let Err(error) = check(&ordered, 1 + number as u64, find_breaks) {
            panic!("seed {SEED:#x}, case {number}: {error}\n{ordered:#?}");
        }
    }
    println!("seed {SEED:#x}, {CASES} cases, branches reached: {reached:?}");
    assert_eq!(reached.len(), 17, "generator missed a branch: {reached:?}");
    assert!(reached.values().all(|hits| *hits >= 20), "{reached:?}");
}

/// Assumes every cache lives for an hour, as a rough estimate would.
fn always_one_hour(responses: &[Response]) -> Vec<Break> {
    let mut breaks = find_breaks(responses);
    breaks.retain(|b| b.away_seconds > LONG_TTL_SECONDS);
    breaks
}

/// The rule before the review: any large write after a long gap is a rebuild,
/// whatever the model, the size of the context or what the cache still served.
fn any_large_write(responses: &[Response]) -> Vec<Break> {
    let mut plain = responses.to_vec();
    for r in &mut plain {
        r.usage.input = r.usage.input.saturating_add(r.usage.cache_read);
        r.usage.cache_read = 0;
        r.model = "claude-opus-5-6".into();
    }
    find_breaks(&plain)
}

/// Trusts the order of the log instead of the timestamps.
fn log_order(responses: &[Response]) -> Vec<Break> {
    responses.windows(2).flat_map(find_breaks).collect()
}

#[test]
fn control_ignoring_the_lifetime_or_the_order_violates_the_property() {
    let mut rng = Rng(SEED);
    let cases: Vec<_> = (0..CASES).map(|_| generate(&mut rng)).collect();
    for (name, wrong) in [
        ("fixed one-hour lifetime", always_one_hour as Implementation),
        ("any large write", any_large_write),
        ("log order", log_order),
    ] {
        let failing = cases.iter().filter(|c| check(c, 1, wrong).is_err());
        let failing = failing.count();
        println!("{name} fails {failing}/{CASES} cases (seed {SEED:#x})");
        assert!(failing > CASES / 20, "{name}: {failing}");
    }
}

fn response(at: &str, write: u64) -> Response {
    Response {
        at: at.parse().ok(),
        model: "claude-opus-5-6".into(),
        usage: RequestUsage {
            cache_write_long: write,
            ..Default::default()
        },
        sidechain: false,
    }
}

/// The three false alarms and the compaction found in review, one by one.
#[test]
fn a_write_that_was_due_anyway_is_not_a_break() {
    let first = response("2026-12-24T00:00:00Z", 100_000);
    let later = |write: u64, read: u64| {
        let mut r = response("2026-12-24T02:00:00Z", write);
        r.usage.cache_read = read;
        r
    };
    let real = find_breaks(&[first.clone(), later(90_000, 14_000)]);
    assert_eq!((real.len(), real[0].rebuilt_tokens), (1, 86_000));

    let mut switched = later(100_000, 0);
    switched.model = "claude-sonnet-5-6".into();
    let served = later(25_000, 100_000);
    let compacted = later(30_000, 0);
    for due in [switched, served, compacted] {
        assert!(find_breaks(&[first.clone(), due]).is_empty());
    }

    // One-hour prefix still alive behind a short-lived five-minute write.
    let mut short = response("2026-12-24T00:02:00Z", 0);
    (short.usage.cache_write, short.usage.cache_read) = (30_000, 100_000);
    let mut back = response("2026-12-24T00:10:00Z", 0);
    (back.usage.cache_write, back.usage.cache_read) = (25_000, 130_000);
    assert!(find_breaks(&[first, short, back]).is_empty());
}

#[test]
fn extreme_values_do_not_overflow_or_panic() {
    let mut first = response("0001-01-01T00:00:00Z", u64::MAX);
    first.usage.cache_write = u64::MAX;
    first.usage.input = u64::MAX;
    let mut last = first.clone();
    last.at = "9999-12-30T00:00:00Z".parse().ok();
    let found = find_breaks(&[last, first.clone(), first]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].rebuilt_tokens, u64::MAX);
    assert!(found[0].extra_cost_usd.unwrap().is_finite());
    assert!(find_breaks(&[]).is_empty());
}

#[test]
fn subagent_logs_and_codex_have_no_breaks() {
    let mut session = crate::demo::demo_sessions(Timestamp::now()).remove(0);
    assert_eq!(session_breaks(&session).len(), 3);
    session.subagent = true;
    assert!(session_breaks(&session).is_empty());
    session.subagent = false;
    session.detail = None;
    assert!(session_breaks(&session).is_empty());
}

#[test]
fn unknown_prices_and_an_empty_window_are_stated() {
    let mut session = crate::demo::demo_sessions(Timestamp::now()).remove(0);
    let mut returning = response("2026-12-24T09:00:00Z", 50_000);
    returning.model = "unknown-local".into();
    let mut before = returning.clone();
    before.at = "2026-12-24T00:00:00Z".parse().ok();
    session.detail = Some(Detail {
        responses: vec![before, returning],
        calls: Vec::new(),
    });
    let sessions = [session];
    let text = build(&sessions, 7, Timestamp::now(), None).render(Paint(false));
    assert!(text.contains("cold cache 1 time in"), "{text}");
    assert!(text.contains("$0.00+?"), "{text}");
    assert!(text.contains("1 break used a model without a verified price"));
    assert!(text.contains("  unknown  "), "{text}");
    assert!(!text.contains("Codex"), "{text}");
    let text = build(&[], 7, Timestamp::now(), None).render(Paint(false));
    assert!(text.starts_with("No cold-cache returns found"), "{text}");
}
