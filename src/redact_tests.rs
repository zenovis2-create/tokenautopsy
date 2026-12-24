//! Contract tests for `--redact`: generated names must not survive anywhere.
use super::*;
use crate::demo::demo_sessions;
use crate::sources::{claude_session, Detail, FileAction, FileCall};
use crate::test_rng::Rng;
use crate::{autopsy, breaks, report, text::Paint};
use jiff::Timestamp;
use std::collections::BTreeMap;

const SEED: u64 = 0x2EDA_2026_1224;
const CASES: usize = 1000;

struct Case {
    sessions: Vec<Session>,
    /// Every generated name part. None of them may be left.
    secrets: Vec<String>,
}

fn generate(rng: &mut Rng, reached: &mut BTreeMap<&'static str, usize>) -> Case {
    let demo = demo_sessions(Timestamp::now());
    let mut secrets = Vec::new();
    let mut secret = |rng: &mut Rng, kind: &str| {
        let name = format!("{kind}zq{:x}", 0x1000_0000 + rng.below(1 << 28));
        secrets.push(name.clone());
        name
    };
    let mut hit = |name| *reached.entry(name).or_default() += 1;
    let shared_project = secret(rng, "shared");
    let mut sessions: Vec<Session> = Vec::new();
    for _ in 0..1 + rng.below(5) {
        let cwd = match rng.below(4) {
            0 => {
                hit("windows path");
                format!(r"C:\{}\{}", secret(rng, "dir"), secret(rng, "project"))
            }
            1 => {
                hit("shared project");
                format!("/{shared_project}")
            }
            2 if rng.chance(30) => {
                hit("no project");
                String::new()
            }
            _ => format!("/{}/{}", secret(rng, "dir"), secret(rng, "project")),
        };
        let id = secret(rng, "id");
        let mut session = if rng.chance(25) {
            hit("codex");
            let mut codex = demo[1].clone();
            (codex.id, codex.cwd) = (id, cwd);
            codex
        } else {
            let paths: Vec<String> = (0..1 + rng.below(3))
                .map(|_| {
                    let name = secret(rng, "file");
                    let name = match rng.below(4) {
                        0 => {
                            hit("dotfile");
                            format!(".{name}")
                        }
                        1 => {
                            hit("secret in extension");
                            format!("{name}.{}", secret(rng, "ext"))
                        }
                        2 => name,
                        _ => {
                            hit("kept extension");
                            format!("{name}.rs")
                        }
                    };
                    format!("{cwd}/{}/{name}", secret(rng, "sub"))
                })
                .collect();
            let calls = (0..rng.below(12)).map(|_| FileCall {
                path: paths[rng.below(paths.len() as u64) as usize].clone(),
                action: if rng.chance(20) {
                    FileAction::Change
                } else {
                    FileAction::Read(String::new())
                },
            });
            let mut detail = Detail {
                calls: calls.collect(),
                ..demo[0].detail.clone().unwrap()
            };
            if rng.chance(40) {
                hit("private model name");
                let name = format!(r"C:\{}\{}", secret(rng, "dir"), secret(rng, "model"));
                for r in detail.responses.iter_mut().skip(rng.below(100) as usize) {
                    r.model = name.clone();
                }
            }
            if rng.chance(20) {
                hit("private prefix on a priced model");
                detail.responses[0].model =
                    format!("{}/anthropic/claude-opus-5-6", secret(rng, "gateway"));
            }
            claude_session(id, cwd, detail)
        };
        if rng.chance(20) {
            hit("subagent");
            session.subagent = true;
            session.parent = Some(match sessions.first() {
                Some(parent) if rng.chance(50) => parent.id.clone(),
                _ => secret(rng, "parent"),
            });
        }
        sessions.push(session);
    }
    Case { sessions, secrets }
}

/// Everything the commands can print, plus the fields the TUI draws from.
fn outputs(sessions: &[Session]) -> String {
    let now = Timestamp::now();
    let mut out = report::render_table(sessions, 7, now, None).unwrap();
    out += &report::json(sessions, 7, now, None).unwrap();
    let found = breaks::build(sessions, 7, now, None);
    out += &found.render(Paint(true));
    out += &serde_json::to_string(&found).unwrap();
    for index in 0..sessions.len() {
        let report = autopsy::build(sessions, index, 7, now, None);
        out += &report.render(Paint(true));
        out += &serde_json::to_string(&report).unwrap();
    }
    let everything = autopsy::Miss::Ambiguous((0..sessions.len()).collect());
    out += &autopsy::explain(&everything, sessions, 7);
    out + &format!("{sessions:?}")
}

fn leaks(case: &Case, implementation: fn(&mut [Session])) -> usize {
    let mut sessions = case.sessions.clone();
    implementation(&mut sessions);
    let text = outputs(&sessions);
    let leaked = case.secrets.iter().filter(|s| text.contains(s.as_str()));
    leaked.count()
}

#[test]
fn property_no_original_name_survives_redaction() {
    let mut rng = Rng(SEED);
    let mut reached = BTreeMap::new();
    for number in 0..CASES {
        let case = generate(&mut rng, &mut reached);
        assert_eq!(leaks(&case, redact), 0, "seed {SEED:#x}, case {number}");

        // Labels are one-to-one, and amounts are untouched.
        let mut redacted = case.sessions.clone();
        redact(&mut redacted);
        for (a, ra) in case.sessions.iter().zip(&redacted) {
            assert_eq!(a.cost_usd, ra.cost_usd);
            for (b, rb) in case.sessions.iter().zip(&redacted) {
                assert_eq!(a.id == b.id, ra.id == rb.id);
                assert_eq!(a.cwd == b.cwd, ra.cwd == rb.cwd);
            }
        }
        let mut again = case.sessions.clone();
        redact(&mut again);
        assert_eq!(format!("{again:?}"), format!("{redacted:?}"));
    }
    println!("seed {SEED:#x}, {CASES} cases, branches reached: {reached:?}");
    assert_eq!(reached.len(), 10, "generator missed a branch: {reached:?}");
    assert!(reached.values().all(|hits| *hits >= 20), "{reached:?}");
}

/// Redacts what the report table shows but forgets the autopsy's file list.
fn only_visible_columns(sessions: &mut [Session]) {
    let detail: Vec<_> = sessions.iter().map(|s| s.detail.clone()).collect();
    redact(sessions);
    for (session, detail) in sessions.iter_mut().zip(detail) {
        session.detail = detail;
    }
}

/// Leaves the model names of the log in place, as before the review.
fn model_names_kept(sessions: &mut [Session]) {
    let kept: Vec<_> = sessions
        .iter()
        .map(|s| (s.model.clone(), s.unpriced_models.clone()))
        .collect();
    redact(sessions);
    for (session, kept) in sessions.iter_mut().zip(kept) {
        (session.model, session.unpriced_models) = kept;
    }
}

#[test]
fn control_partial_redaction_is_caught() {
    for (name, wrong) in [
        (
            "only visible columns",
            only_visible_columns as fn(&mut [Session]),
        ),
        ("model names kept", model_names_kept),
    ] {
        let mut rng = Rng(SEED);
        let failing = (0..CASES)
            .filter(|_| {
                let case = generate(&mut rng, &mut BTreeMap::new());
                leaks(&case, wrong) > 0
            })
            .count();
        println!("{name} fails {failing}/{CASES} cases (seed {SEED:#x})");
        assert!(failing > CASES / 4, "{name}: {failing}");
    }
}

#[test]
fn labels_are_neutral_and_follow_the_report_order() {
    let mut sessions = demo_sessions(Timestamp::now());
    redact(&mut sessions);
    assert_eq!(sessions[0].id, "session-1");
    assert_eq!(sessions[0].cwd, "project-1");
    assert_eq!(sessions[0].top_reread_file, "file-1.json");
    assert_eq!(sessions[1].id, "session-2");
    assert_eq!(sessions[1].top_reread_file, "");
    let mut files = Labels::default();
    assert_eq!(files.file(r"C:\a\main.rs"), "file-1.rs");
    assert_eq!(files.file("/a/.env"), "file-2");
    assert_eq!(files.file("/a.b/Makefile"), "file-3");
    assert_eq!(files.file("/a/x.confidential"), "file-4");
    assert_eq!(files.file(r"C:\a\main.rs"), "file-1.rs");
}
