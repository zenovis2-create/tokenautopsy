//! Deterministic, synthetic sessions used to record public demos without
//! exposing local project names or log contents.
//!
//! Only the shape of each session is typed in. Tokens follow from a simple
//! model of a growing, cached conversation, and every total and price is
//! derived from those tokens by the same code that handles real logs.
use crate::pricing::{self, RequestUsage};
use crate::sources::{claude_session, Detail, FileAction, FileCall, Response, Session};
use jiff::{SignedDuration, Timestamp};

/// Shared tool and system prefix that stays cached while the user is away.
const WARM_PREFIX: u64 = 14_000;

struct Plan {
    id: &'static str,
    cwd: &'static str,
    model: &'static str,
    ended_hours_ago: i64,
    responses: u64,
    start_context: u64,
    /// New context per response, besides the previous answer.
    growth: u64,
    output: u64,
    one_hour_cache: bool,
    /// (response index, minutes away before it)
    away: &'static [(u64, i64)],
    /// (path, reads, reads between edits or 0 for none, distinct ranges)
    files: &'static [(&'static str, u64, u64, u64)],
}

const PLANS: [Plan; 4] = [
    Plan {
        id: "7f3c91d2-4e0b-4c55-9a51-0d6b2f8e1a01",
        cwd: "/work/checkout",
        model: "claude-opus-5-6",
        ended_hours_ago: 2,
        responses: 168,
        start_context: 26_000,
        growth: 600,
        output: 900,
        one_hour_cache: true,
        away: &[(58, 74), (97, 191), (139, 806)],
        files: &[
            ("/work/checkout/package-lock.json", 12, 0, 1),
            ("/work/checkout/src/cart.ts", 9, 2, 1),
            ("/work/checkout/src/payment.ts", 8, 3, 2),
            ("/work/checkout/README.md", 5, 0, 5),
        ],
    },
    Plan {
        id: "b28e60af-91c7-4d1e-8f36-5c7a90e4d202",
        cwd: "/work/dashboard",
        model: "claude-sonnet-5-6",
        ended_hours_ago: 26,
        responses: 121,
        start_context: 22_000,
        growth: 500,
        output: 800,
        one_hour_cache: false,
        away: &[(31, 9), (66, 48), (102, 17)],
        files: &[
            ("/work/dashboard/schema.graphql", 9, 0, 1),
            ("/work/dashboard/src/chart.tsx", 7, 2, 1),
        ],
    },
    Plan {
        id: "e94d07b5-2a68-47f9-b0c3-81f5d62c7303",
        cwd: "/work/mobile",
        model: "claude-sonnet-5-6",
        ended_hours_ago: 50,
        responses: 74,
        start_context: 24_000,
        growth: 550,
        output: 850,
        one_hour_cache: true,
        away: &[(40, 132)],
        files: &[("/work/mobile/pnpm-lock.yaml", 7, 0, 1)],
    },
    Plan {
        id: "31ac5f88-d7e2-4b90-a6d4-f20b9e573404",
        cwd: "/work/search",
        model: "claude-haiku-5-5",
        ended_hours_ago: 75,
        responses: 60,
        start_context: 20_000,
        growth: 700,
        output: 700,
        one_hour_cache: true,
        away: &[],
        files: &[("/work/search/src/index.py", 4, 1, 1)],
    },
];

pub fn demo_sessions(now: Timestamp) -> Vec<Session> {
    let mut sessions: Vec<Session> = PLANS.iter().map(|plan| simulate(plan, now)).collect();
    sessions.insert(1, codex_session(now - SignedDuration::from_hours(8)));
    sessions
}

fn simulate(plan: &Plan, now: Timestamp) -> Session {
    // One to three minutes per response, plus the planned time away.
    let waits: Vec<i64> = (0..plan.responses)
        .map(|n| {
            let away = plan.away.iter().find(|(index, _)| *index == n);
            away.map_or(1 + (n as i64 * 5) % 3, |(_, minutes)| *minutes)
        })
        .collect();
    let ended = now - SignedDuration::from_hours(plan.ended_hours_ago);
    let started = ended - SignedDuration::from_mins(waits.iter().sum());

    let mut at = started;
    let mut context = 0;
    let mut previous_output = plan.start_context;
    let mut responses = Vec::new();
    for (n, wait) in (0..plan.responses).zip(&waits) {
        at += SignedDuration::from_mins(*wait);
        let new = previous_output + plan.growth * (5 + n * 37 % 11) / 10;
        let cold = plan.away.iter().any(|(index, _)| *index == n);
        let cache_read = if cold { WARM_PREFIX } else { context };
        context += new;
        let write = context - cache_read;
        let long_answer = if n % 47 == 30 { 7 } else { 1 };
        let output = plan.output * long_answer * (6 + n * 29 % 9) / 10;
        let (cache_write, cache_write_long) = if plan.one_hour_cache {
            (0, write)
        } else {
            (write, 0)
        };
        responses.push(Response {
            at: Some(at),
            model: plan.model.into(),
            usage: RequestUsage {
                input: 2 + n % 5,
                cache_write,
                cache_write_long,
                cache_read,
                output,
            },
            sidechain: false,
        });
        previous_output = output;
    }

    let mut calls = Vec::new();
    for (path, reads, edit_every, ranges) in plan.files {
        for n in 0..*reads {
            let mut push = |action| {
                calls.push(FileCall {
                    path: path.to_string(),
                    action,
                })
            };
            push(FileAction::Read(format!("{}", n % ranges)));
            if *edit_every > 0 && (n + 1) % edit_every == 0 {
                push(FileAction::Change);
            }
        }
    }

    let mut session = claude_session(plan.id.into(), plan.cwd.into(), Detail { responses, calls });
    session.started = Some(started);
    session.updated = Some(ended);
    session
}

fn codex_session(ended: Timestamp) -> Session {
    let model = "gpt-6.3-astra";
    let (input, cached, output) = (310_000, 4_040_000, 74_000);
    let (cost_usd, priced) = pricing::cost(model, input, 0, cached, output);
    Session {
        id: "019f4c1a-6b7d-7e20-9c48-3d5ea1b70505".into(),
        source: "codex",
        subagent: false,
        parent: None,
        detail: None,
        started: Some(ended - SignedDuration::from_mins(95)),
        updated: Some(ended),
        cwd: "/work/api".into(),
        model: model.into(),
        input_tokens: input,
        cache_write_tokens: 0,
        cache_read_tokens: cached,
        output_tokens: output,
        cost_usd,
        priced,
        unpriced_models: Vec::new(),
        unpriced_tokens: 0,
        reread_extras: 0,
        top_reread_file: String::new(),
        top_reread_count: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_totals_are_the_sum_of_its_synthetic_responses() {
        let now = Timestamp::now();
        let sessions = demo_sessions(now);
        assert_eq!(sessions.len(), 5);
        for session in &sessions {
            assert!(session.priced && session.cost_usd > 0.0);
            assert!(session.updated.unwrap() < now);
            let Some(detail) = &session.detail else {
                assert_eq!(session.source, "codex");
                continue;
            };
            let cost: f64 = detail
                .responses
                .iter()
                .map(|r| pricing::request_cost(&r.model, &r.usage).0)
                .sum();
            assert!((session.cost_usd - cost).abs() < 1e-9);
            assert_eq!(detail.responses.last().unwrap().at, session.updated);
            // Context only ever grows: what is not read again is written again.
            let mut context = 0;
            for response in &detail.responses {
                assert!(response.usage.prompt_tokens() > context);
                context = response.usage.prompt_tokens() - response.usage.input;
            }
        }
    }
}
