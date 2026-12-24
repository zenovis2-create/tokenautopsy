use serde_json::Value;
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tokenautopsy"))
        .arg("--demo")
        .args(args)
        .output()
        .unwrap()
}

fn text(args: &[&str]) -> String {
    let output = run(args);
    assert!(output.status.success(), "{args:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn json(args: &[&str]) -> Value {
    serde_json::from_str(&text(args)).unwrap()
}

/// ASCII apart from the dash of the demo note, so characters are columns.
fn assert_fits(output: &str) {
    for line in output.lines() {
        assert!(line.chars().count() <= 100, "too wide: {line}");
    }
    assert!(!output.contains('\u{1b}'), "colour codes in a pipe");
}

#[test]
fn breaks_table_states_the_estimate_and_its_limits() {
    let out = text(&["breaks"]);
    assert_fits(&out);
    assert!(out.starts_with("You came back to a cold cache 7 times"));
    assert!(out.contains("of known Claude cost)."));
    assert!(out.contains("/compact"));
    assert!(out.contains("it can include a long-running tool"));
    assert_eq!(out.matches("Codex").count(), 1);
    assert!(out.contains("Synthetic demo"));
}

#[test]
fn breaks_json_totals_match_its_rows() {
    let report = json(&["breaks", "--json"]);
    let rows = report["breaks"].as_array().unwrap();
    let summary = &report["summary"];
    assert_eq!(summary["count"], rows.len());
    let sum: f64 = rows
        .iter()
        .map(|row| row["extra_cost_usd"].as_f64().unwrap())
        .sum();
    assert!((summary["extra_cost_usd"].as_f64().unwrap() - sum).abs() < 1e-9);
    assert_eq!(report["codex"], "not_measured");
    assert_eq!(report["data_source"], "synthetic");
    for row in rows {
        assert!(row["away_seconds"].as_i64() > row["cache_ttl_seconds"].as_i64());
    }
}

#[test]
fn autopsy_defaults_to_the_most_expensive_session() {
    let out = text(&["autopsy"]);
    assert_fits(&out);
    assert!(out.contains("rank 1 of 5"));
    assert!(out.contains("What drove it: "));
    assert!(out.contains("of which cold cache"));
    let report = json(&["autopsy", "--json"]);
    let costs = report["buckets"].as_array().unwrap().iter();
    let sum: f64 = costs.map(|b| b["cost_usd"].as_f64().unwrap()).sum();
    assert!((sum - report["session"]["cost_usd"].as_f64().unwrap()).abs() < 1e-6);
    assert_eq!(report["rank"], 1);
}

#[test]
fn autopsy_accepts_the_id_shown_in_the_report() {
    let table = text(&["report"]);
    assert_fits(&table);
    let row = table.lines().find(|l| l.starts_with(" 2 ")).unwrap();
    let id = row.split_whitespace().nth(1).unwrap();
    assert!(row.contains("codex"));
    for wanted in [id, "2"] {
        let out = text(&["autopsy", wanted]);
        assert_fits(&out);
        assert!(out.contains("rank 2 of 5"));
        assert!(out.contains("Per-response detail is not available"));
    }
    let report = json(&["autopsy", id, "--json"]);
    assert_eq!(report["per_response_detail"], "not_available");
    assert!(report["detail"].is_null());
}

#[test]
fn a_bad_session_argument_fails_with_an_explanation() {
    for (wanted, reason) in [
        ("zzz", "no session id starts with that"),
        ("99", "rank is out of range"),
    ] {
        for extra in [&[][..], &["--json"], &["--redact"]] {
            let output = run(&[&["autopsy", wanted], extra].concat());
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            let error = String::from_utf8(output.stderr).unwrap();
            assert!(error.contains(reason), "{error}");
        }
    }
}

#[test]
fn report_adds_concentration_and_the_break_total() {
    let out = text(&["report"]);
    assert!(out.contains("Top 3 sessions: "));
    assert!(out.contains("of known cost. Top 10: 100%."));
    assert!(out.contains("Cold-cache returns: 7, estimated extra $"));
    let summary = &json(&["report", "--json"])["summary"];
    assert_eq!(summary["cold_cache_breaks"]["count"], 7);
    assert_eq!(summary["concentration"]["top_10_share"], 1.0);
}

#[test]
fn redact_hides_names_in_every_command_and_keeps_labels_stable() {
    let full = json(&["report", "--json"]);
    let mut names = Vec::new();
    for session in full["sessions"].as_array().unwrap() {
        let id = session["id"].as_str().unwrap();
        names.push(id[..8].to_string());
        let cwd = session["cwd"].as_str().unwrap();
        // "api" is also part of "standard_api_rate"; "/work" covers that project.
        names.extend(
            cwd.strip_prefix("/work/")
                .filter(|p| *p != "api")
                .map(String::from),
        );
    }
    names.extend(["package-lock", "cart", "payment", "README", "/work"].map(String::from));
    for args in [
        &["report"][..],
        &["report", "--json"],
        &["breaks"],
        &["breaks", "--json"],
        &["autopsy"],
        &["autopsy", "--json"],
        // An original id still works, but is not repeated.
        &["autopsy", "7f3c91d2"],
        &["autopsy", "session-1"],
    ] {
        let out = text(&[args, &["--redact"]].concat());
        for name in &names {
            assert!(!out.contains(name.as_str()), "{name} in {args:?}");
        }
        assert!(out.contains("project-1"), "{args:?}");
        assert!(out.contains("session-1"), "{args:?}");
    }
    assert!(text(&["autopsy", "--redact"]).contains("file-1.json"));
    assert!(text(&["report", "--redact"]).contains("file-1.json"));
}

#[test]
fn options_work_before_and_after_the_command() {
    for args in [&["--days", "30", "breaks"], &["breaks", "--days", "30"]] {
        assert!(text(args).contains("in the last 30 days"));
    }
}
