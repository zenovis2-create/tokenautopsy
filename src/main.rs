mod autopsy;
mod breaks;
mod demo;
mod pricing;
mod redact;
mod report;
mod sources;
#[cfg(test)]
mod test_rng;
mod text;
mod tui;

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "tokenautopsy",
    version,
    about = "Find out where your coding-agent tokens went"
)]
struct Cli {
    /// Only include sessions active in the last N days (default 7)
    #[arg(long, global = true, default_value_t = 7)]
    days: u32,

    /// Use synthetic sessions (handy for screenshots and trying the UI)
    #[arg(long, global = true)]
    demo: bool,

    /// Replace project, file and session names with neutral labels, for sharing
    #[arg(long, global = true)]
    redact: bool,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Print a cost report as a table (default action)
    Report {
        /// Emit machine-readable JSON instead of the table
        #[arg(long)]
        json: bool,
    },
    /// Show what coming back to an expired Claude prompt cache cost
    Breaks {
        /// Emit machine-readable JSON instead of the table
        #[arg(long)]
        json: bool,
    },
    /// Show why one session got expensive
    Autopsy {
        /// Session id prefix or rank from the report (default: most expensive)
        session: Option<String>,
        /// Emit machine-readable JSON instead of the table
        #[arg(long)]
        json: bool,
    },
    /// Launch the TUI
    Tui,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let days = cli.days.max(1) as i64;
    let now = jiff::Timestamp::now();
    // A window longer than the calendar means everything.
    let since = now
        .checked_sub(jiff::SignedDuration::from_hours(24 * days))
        .unwrap_or(jiff::Timestamp::MIN);

    let (mut sessions, diagnostics) = if cli.demo {
        (demo::demo_sessions(now), None)
    } else {
        let scan = sources::scan(since)?;
        (
            report::filter_recent(scan.sessions, since),
            Some(scan.diagnostics),
        )
    };
    let snapshot = jiff::Timestamp::now();
    let diagnostics = diagnostics.as_ref();

    // Resolve the original id first: afterwards only the labels are left.
    let mut selected = match &cli.cmd {
        Some(Cmd::Autopsy { session, .. }) => autopsy::select(&sessions, session.as_deref()),
        _ => Ok(0),
    };
    if cli.redact {
        redact::redact(&mut sessions);
        if let (Err(_), Some(Cmd::Autopsy { session, .. })) = (&selected, &cli.cmd) {
            selected = autopsy::select(&sessions, session.as_deref()).or(selected);
        }
    }

    match cli.cmd {
        Some(Cmd::Breaks { json }) => {
            let report = breaks::build(&sessions, days, snapshot, diagnostics);
            if json {
                text::print_json(&report)
            } else {
                print!("{}", report.render(text::Paint::detect()));
                Ok(())
            }
        }
        Some(Cmd::Autopsy { json, .. }) => {
            let index = selected
                .map_err(|miss| anyhow::anyhow!(autopsy::explain(&miss, &sessions, days)))?;
            let report = autopsy::build(&sessions, index, days, snapshot, diagnostics);
            if json {
                text::print_json(&report)
            } else {
                print!("{}", report.render(text::Paint::detect()));
                Ok(())
            }
        }
        Some(Cmd::Tui) => tui::run(sessions, days, snapshot, diagnostics),
        Some(Cmd::Report { json: true }) => {
            report::print_json(&sessions, days, snapshot, diagnostics)
        }
        Some(Cmd::Report { json: false }) | None => {
            let table = report::render_table(&sessions, days, snapshot, diagnostics)?;
            print!("{table}");
            Ok(())
        }
    }
}
