//! Small helpers shared by the plain-text and JSON reports.
use chrono::{DateTime, Utc};
use crossterm::style::Stylize;
use serde::Serialize;
use std::io::{IsTerminal, Write};

/// Widest line `breaks` and `autopsy` may print.
pub const MAX_WIDTH: usize = 100;

/// Restrained colour: only on a terminal, and never when NO_COLOR is set.
#[derive(Clone, Copy)]
pub struct Paint(pub bool);

impl Paint {
    pub fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        #[cfg(windows)]
        let supported = crossterm::ansi_support::supports_ansi();
        #[cfg(not(windows))]
        let supported = std::env::var_os("TERM").is_none_or(|term| term != "dumb");
        Paint(std::io::stdout().is_terminal() && !no_color && supported)
    }

    pub fn bold(self, text: &str) -> String {
        if self.0 {
            text.bold().to_string()
        } else {
            text.to_string()
        }
    }

    pub fn head(self, text: &str) -> String {
        if self.0 {
            text.cyan().bold().to_string()
        } else {
            text.to_string()
        }
    }

    pub fn dim(self, text: &str) -> String {
        if self.0 {
            text.dark_grey().to_string()
        } else {
            text.to_string()
        }
    }
}

/// Terminal columns used by `text` (CJK characters take two).
pub fn width(text: &str) -> usize {
    ratatui::text::Span::raw(text).width()
}

/// Replace characters that could steer the terminal or reorder a line: control
/// characters (escape sequences, line breaks) and bidirectional overrides.
/// Every string taken from a log or a log's file name passes through here.
pub fn printable(text: &str) -> String {
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    text.chars()
        .map(|c| if unsafe_char(c) { '?' } else { c })
        .collect()
}

/// Shorten to `max` columns, marking the cut.
pub fn clip(text: &str, max: usize) -> String {
    let clean = printable(text);
    if width(&clean) <= max {
        return clean;
    }
    let mut out = String::new();
    for c in clean.chars() {
        out.push(c);
        if width(&out) + 1 > max {
            out.pop();
            break;
        }
    }
    out + "…"
}

/// Clip and left-align to exactly `columns`.
pub fn cell(text: &str, columns: usize) -> String {
    let text = clip(text, columns);
    let gap = columns.saturating_sub(width(&text));
    text + &" ".repeat(gap)
}

/// Break `text` at spaces into lines of at most `max` columns.
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().expect("starts with one line");
        if line.is_empty() {
            *line = clip(word, max);
        } else if width(line) + 1 + width(word) <= max {
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(clip(word, max));
        }
    }
    lines
}

/// ASCII bar for a 0..1 share; any positive share shows at least one mark.
pub fn bar(share: f64, columns: usize) -> String {
    let share = share.clamp(0.0, 1.0);
    let marks = (share * columns as f64).round() as usize;
    let marks = if share > 0.0 { marks.max(1) } else { 0 };
    "#".repeat(marks)
}

pub fn percent(share: f64) -> String {
    let value = share * 100.0;
    if value > 0.0 && value < 1.0 {
        "<1%".into()
    } else {
        format!("{value:.0}%")
    }
}

pub fn share(part: f64, whole: f64) -> f64 {
    if whole > 0.0 {
        part / whole
    } else {
        0.0
    }
}

pub fn duration(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m:02}m"),
        (d, h, _) => format!("{d}d {h:02}h"),
    }
}

pub fn dollars(known: f64, complete: bool) -> String {
    format!("${known:.2}{}", if complete { "" } else { "+?" })
}

pub fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

pub fn short_cwd(cwd: &str) -> String {
    let p = std::path::Path::new(cwd);
    p.file_name()
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string())
}

pub fn fmt_date(t: Option<DateTime<Utc>>) -> String {
    t.map(|d| d.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

pub fn human_tok(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    let mut writer = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut writer, value)?;
    writeln!(writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_respects_columns_and_neutralises_control_characters() {
        assert_eq!(clip("checkout", 8), "checkout");
        assert_eq!(clip("checkouts", 8), "checkou…");
        assert_eq!(clip("a\u{1b}[31m", 9), "a?[31m");
        assert_eq!(printable("a\nb\u{202e}c\u{9b}d가"), "a?b?c?d가");
        for columns in 1..12 {
            assert_eq!(width(&cell("한글프로젝트-abc", columns)), columns);
        }
    }

    #[test]
    fn durations_and_shares_are_readable() {
        assert_eq!(duration(-5), "0m");
        assert_eq!(duration(12 * 60), "12m");
        assert_eq!(duration(3_900), "1h 05m");
        assert_eq!(duration(2 * 86_400 + 3 * 3_600), "2d 03h");
        assert_eq!(percent(0.004), "<1%");
        assert_eq!(percent(0.0), "0%");
        assert_eq!(bar(0.001, 20), "#");
        assert_eq!(bar(0.0, 20), "");
        assert_eq!(share(1.0, 0.0), 0.0);
    }
}
