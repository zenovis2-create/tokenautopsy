# tokenautopsy

[![CI](https://github.com/zenovis2-create/tokenautopsy/actions/workflows/ci.yml/badge.svg)](https://github.com/zenovis2-create/tokenautopsy/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/zenovis2-create/tokenautopsy)](https://github.com/zenovis2-create/tokenautopsy/releases/latest)

**Find out where your coding-agent tokens went.** One local Rust binary that
reads your Claude Code and Codex logs and shows what stepping away cost, why one
session got expensive, and which files were read again and again. Unknown pricing
and incomplete input stay visible; these are local estimates, not your bill.

![tokenautopsy breaks and autopsy on sample data](assets/demo.gif)

_Real output of `breaks` and `autopsy` on the built-in synthetic data, replayed
with simulated typing. No user logs are shown._

| | |
|---|---|
| **Install** | `cargo install --git https://github.com/zenovis2-create/tokenautopsy` (or [prebuilt binaries](https://github.com/zenovis2-create/tokenautopsy/releases/latest)) |
| **Privacy** | local-only — no telemetry, no network calls, logs never leave your machine |
| **License** | MIT, zero runtime dependencies |

## Two questions it answers

**What did stepping away cost?** Claude keeps a prompt cache for an hour or five
minutes. Come back later and your history is written again at the write rate
instead of being read at the much cheaper read rate.

```text
$ tokenautopsy --demo breaks
You came back to a cold cache 7 times in sessions active in the last 7 days.
Estimated extra: $4.92 (24% of known Claude cost).

WHEN (UTC)       AWAY  CACHE   REBUILT      EXTRA  SESSION   PROJECT
12-24 06:11   13h 26m     1h      235K      $1.83  7f3c91d2  checkout
12-23 15:24    3h 11m     1h      167K      $1.30  7f3c91d2  checkout
12-23 10:58    1h 14m     1h      104K      $0.81  7f3c91d2  checkout
12-23 06:31       17m     5m      148K      $0.36  b28e60af  dashboard
...
```

**Why did one session get expensive?** Pass a rank or an id prefix from
`tokenautopsy report`, or nothing for the most expensive session.

```text
$ tokenautopsy --demo autopsy
Session 7f3c91d2 (checkout) cost an estimated $14.95, 54% of the known total.
rank 1 of 5 | claude | 168 responses | 23h 17m from first to last activity

WHERE IT WENT           TOKENS        COST  SHARE
cache writes              798K       $6.39    43%  #################
  of which cold cache     505K       $3.94    26%  extra cost of 3 breaks
cache reads              26.1M       $5.22    35%  ##############
output                    167K       $3.34    22%  #########
fresh input                669       $0.00    <1%  #
...
RE-READ FILES                   READS  SAME RANGE, NO EDIT BETWEEN
package-lock.json                  12  11
cart.ts                             9  4
payment.ts                          8  2
...
What drove it: rebuilding an expired cache after 3 breaks added 26% of this session's known cost
($3.94).
```

Both examples are shortened output for synthetic data.

## Install

```sh
cargo install --git https://github.com/zenovis2-create/tokenautopsy
```

Prebuilt macOS, Linux, and Windows binaries are on the
[latest release](https://github.com/zenovis2-create/tokenautopsy/releases/latest).

No Rust toolchain? The demo mode runs on synthetic, privacy-safe data:

```sh
tokenautopsy --demo report
```

## Use

```sh
tokenautopsy report            # sessions ranked by estimated cost
tokenautopsy report --json     # machine-readable report
tokenautopsy breaks            # what coming back to an expired prompt cache cost
tokenautopsy autopsy           # why the most expensive session cost that much
tokenautopsy autopsy 7f3c91d2  # ... or another one, by id prefix or rank
tokenautopsy report --redact   # neutral project, file, session and local model names
tokenautopsy tui               # interactive terminal dashboard
tokenautopsy --days 30         # widen the window
tokenautopsy --demo tui        # try it with synthetic, privacy-safe data
```

`--redact` works with every command, JSON and the TUI. It replaces project, file
and session names with labels such as `project-1` and `file-1.rs`, and model
names without a known price with `model-1`. Names of priced models, times and
amounts stay.

tokenautopsy automatically reads:

- Claude Code: `~/.claude/projects/**/*.jsonl`
- Codex: `~/.codex/sessions/**/*.jsonl`

The `--days` window follows each session log's latest filesystem activity, so a
long-running session is not dropped just because it started before the window.
Totals include that session's entire recorded usage, **not just events inside
the window**. The TUI is a snapshot, not a live watcher; its timestamp shows when
the snapshot was collected. Relaunch it to rescan.

In the TUI, use the arrow keys or `j`/`k` to move, Page Up/Page Down to jump,
Home/End to reach the edges, and `q` or Escape to quit.

### JSON reports

`tokenautopsy report --json` returns the generation time, reporting window,
aggregate totals, per-source totals, and cost-ranked session details. This is
intended for shell scripts, scheduled snapshots, and custom dashboards.

`cost_basis` identifies a standard-API-rate known subtotal. The existing
`total_cost_usd` and per-session `cost_usd` fields retain their numeric shape;
unknown usage is excluded from those subtotals, not priced as free.
`unpriced_sessions`, `unpriced_tokens`, and `unpriced_models` disclose that gap.
`billing_status` and `quota_status` are `not_observed`: local logs are not an
invoice or a provider quota API. `window_basis` describes the activity-based
selection above. `data_source` distinguishes local logs from the synthetic demo.

The `scan` object reports roots found, recently touched JSONL files discovered,
files opened, sessions parsed, opened files without recognized usage, I/O errors,
and malformed JSON lines. Demo reports use `scan: null`, not fake scan counts.
An opened file can still have read errors. Tables and the TUI mark scans with
I/O or JSON errors as `partial input`. No detected errors is **not** a claim
of complete coverage: valid but unsupported event shapes, deleted history,
other devices, and Codex fork duplication are not certified by these counters.

`breaks` and `autopsy` also accept `--json`. The report's `summary` includes
`cold_cache_breaks` (Claude main sessions only) and `concentration`, the share of
known cost held by the top 3 and top 10 sessions.

### How breaks are measured

A break is a gap between two consecutive logged responses of a Claude main
session that is longer than the live cache's lifetime, after which at least
20,000 tokens of the earlier context were written to the cache again. The gap can
include a long-running tool, not only time away. These are not breaks, because
the write was due anyway or never happened:

- the model changed (each model has its own cache)
- less than half of the earlier context is left (after `/compact` or `/clear`)
- the earlier context was still read from the cache

Extra cost = rebuilt tokens x (write rate used - read rate), where rebuilt tokens
are capped by the part of the previous context that was not read from the cache.
Subagent logs are excluded, Codex is not measured, and a break on an unpriced
model is counted with unknown cost. The first rebuild of a resumed or forked log
is not counted, because that log does not hold the response before the gap. Like all totals here, it covers the full session, so some breaks
can be older than the `--days` window.

### What is counted

Claude Code writes one API response as several log lines (one per content
block), each repeating the same usage, and resumed or forked sessions can copy
earlier messages into a new file. tokenautopsy counts each response once per scan,
identified by message id plus request id, across all scanned files:

- if copies disagree, the one with the most output tokens is kept, not summed
- a response found in several files belongs to the earliest-started file; a file
  that only repeats other files is not listed as a session
- lines without a message id cannot be matched and are counted individually
- `Read` calls are counted once per tool-use id

`scan.duplicate_usage_records` reports how many repeated usage records were
skipped, and `scan.files_fully_duplicated` how many files held nothing new.
Version 0.3.0 and earlier (released as `burnrate`) summed every line and
overstated Claude usage.

Codex sessions use the last cumulative total in each rollout file, priced at the
first model the file names. Totals
repeated across forked Codex threads are **not** deduplicated.

## What it shows

- estimated API-rate cost per session and per harness
- input, cached-input, and output token totals
- cache-write token totals when reported by the harness
- cache share (reported separately from waste)
- estimated extra cost of returning to an expired Claude cache
- cost by token bucket, model and context size for one Claude session
- repeated Claude Code `Read` tool calls and the most re-read file (a signal,
  not proof of waste); `autopsy` also counts reads of the same range with no
  logged edit in between, but cannot see files changed by shell commands
  (a separate manual analysis reported **97% of file-read volume as re-reads
  of the same file** in one real Codex session; automatic Codex re-read
  detection is not yet supported, and this is not a general waste rate)
- sessions ranked by known estimated subtotal

## How it compares

[ccusage](https://github.com/ccusage/ccusage) is a broad multi-harness reporter
with daily, weekly, monthly, and session views.
[CodeBurn](https://github.com/getagentseal/codeburn) covers more tools and adds
terminal, desktop, web, and optimization surfaces. tokenautopsy is deliberately
narrower: one native CLI binary and one fast path from session cost to
within-session Claude Code detail.

| | tokenautopsy | ccusage | CodeBurn |
|---|---|---|---|
| Per-session cost reporting | yes | yes | yes |
| Cache metrics | share + tokens per session | cache read/write tokens | cache hit per row |
| Dedicated re-read waste analysis | within-session (Claude Code) | not documented | yes (`optimize`) |
| Interactive TUI | yes | no | yes |
| Default CLI runtime | native Rust binary | `npx` / other package runners | Node.js 22.13+ |
| Sources documented (August 2026) | 2 | 15 | 41 |

Choose the broader tools when source coverage or extra surfaces matter more;
choose tokenautopsy when a small native binary and focused drill-down are the goal.

## Support matrix

| Harness | Spend | Cache | Repeated file reads |
| --- | --- | --- | --- |
| Claude Code | yes | yes | yes |
| Codex | yes | yes | not yet |
| Cursor | planned | planned | planned |
| Gemini CLI | planned | planned | planned |

## Accuracy and privacy

Costs are estimates from a small hardcoded price table, last reviewed on
2026-12-24 against the [Claude](https://platform.claude.com/docs/en/about-claude/pricing)
and [OpenAI](https://developers.openai.com/api/docs/pricing) price pages, not
invoice data. Current prices apply to all recorded usage, including usage from
before a price change. Log
formats and provider prices change; verify important numbers against your bill.
Recognized models use model-specific standard API rates, matched on the exact
family and version; release dates and suffixes such as `[1m]` are ignored.
Unrecognized usage
remains unpriced instead of borrowing another model's rate. Table and TUI rows
use `+?` to mark unknown cost alongside the known subtotal; `$0.00+?` does not
mean free. Malformed records are counted and skipped, never used to infer a
model price. Claude sessions that switch models are priced per model and display the
model responsible for the most tokens. Codex rollout files may repeat
cumulative totals across forked threads.

Claude five-minute and one-hour cache writes are priced separately; writes the
log does not label use the five-minute rate. Haiku 5.5 prompt-size tiers are
decided per request. Codex is priced from cumulative totals at the short-context
rate, so **long-context surcharges (request input above 272,000 tokens) are not
included**, and Codex cache writes use the 30-minute rate.

Parsing happens locally; tokenautopsy has no telemetry and no network client.

## What this is not

- not a memory server
- not an agent development environment
- not an MCP kitchen sink
- not a cloud billing service

## Roadmap

- **Cursor and Gemini CLI parsers** (highest demand — PRs welcome)
- Redundant re-read detection for Codex
- Editable price table (JSON)
- Package-manager installs (brew, cargo-binstall)

If tokenautopsy catches an expensive loop in your logs, a star helps other
builders find it.

## Contributing

Issues: use the [bug report](.github/ISSUE_TEMPLATE/bug_report.yml) or
[feature request](.github/ISSUE_TEMPLATE/feature_request.yml) templates.
For parser bugs, attach a **redacted** snippet of the log line that breaks —
one session's worth is plenty, no need to paste whole logs.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo audit --deny warnings
```

Pull requests run these checks and release builds on Linux, macOS, and Windows.

MIT licensed.
