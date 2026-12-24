/// Per-million-token standard API prices (USD), reviewed 2026-12-24.
///
/// Sources:
/// - https://platform.claude.com/docs/en/about-claude/pricing
/// - https://developers.openai.com/api/docs/pricing
///
/// An editable price table will replace this later.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    /// Short-lived cache write: 5 minutes on Claude, 30 minutes on OpenAI.
    pub cache_write: f64,
    /// Long-lived cache write: 1 hour on Claude, 12 hours on OpenAI.
    /// `None` when no separate rate was verified for the model.
    pub cache_write_long: Option<f64>,
    pub cache_read: f64,
    pub output: f64,
}

/// Mutually exclusive token buckets of one request.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequestUsage {
    pub input: u64,
    pub cache_write: u64,
    pub cache_write_long: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl RequestUsage {
    pub fn total_cache_write(&self) -> u64 {
        self.cache_write.saturating_add(self.cache_write_long)
    }

    pub fn prompt_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.total_cache_write())
            .saturating_add(self.cache_read)
    }

    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens().saturating_add(self.output)
    }
}

/// Largest prompt Haiku 5.5 bills at its lower tier.
const HAIKU_5_5_TIER_LIMIT: u64 = 100_000;

/// Claude row. Claude bills one-hour cache writes at twice the input rate.
const fn claude(input: f64, output: f64, cache_write: f64, cache_read: f64) -> Price {
    Price {
        input,
        cache_write,
        cache_write_long: Some(input * 2.0),
        cache_read,
        output,
    }
}

/// OpenAI row, short context.
const fn openai(
    input: f64,
    cache_read: f64,
    output: f64,
    cache_write: f64,
    cache_write_long: Option<f64>,
) -> Price {
    Price {
        input,
        cache_write,
        cache_write_long,
        cache_read,
        output,
    }
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Remove one trailing `-YYYYMMDD`, `@YYYYMMDD` or `-YYYY-MM-DD` release date.
fn strip_date(id: &str) -> &str {
    if let Some((head, tail)) = id.rsplit_once(['-', '@']) {
        if tail.len() == 8 && tail.starts_with("20") && all_digits(tail) {
            return head;
        }
    }
    let mut parts = id.rsplitn(4, '-');
    if let (Some(day), Some(month), Some(year), Some(head)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        if (day.len(), month.len(), year.len()) == (2, 2, 4)
            && year.starts_with("20")
            && [day, month, year].into_iter().all(all_digits)
        {
            return head;
        }
    }
    id
}

/// Reduce a model id to family + version.
/// ensures: only decorations that never change the price are removed (case,
/// Anthropic provider prefix, bracket suffix, Bedrock revision, `-latest`, release date);
/// every other difference survives, so an unknown variant cannot match a row.
pub fn canonical_id(model: &str) -> String {
    let lower = model.trim().to_lowercase();
    let mut id = lower.as_str();
    for prefix in ["anthropic/", "anthropic."] {
        if let Some((_, tail)) = id.split_once(prefix) {
            id = tail;
        }
    }
    if id.ends_with(']') {
        if let Some((head, _)) = id.rsplit_once('[') {
            id = head;
        }
    }
    if let Some((head, revision)) = id.rsplit_once("-v") {
        if revision.split(':').all(all_digits) {
            id = head;
        }
    }
    id = id.strip_suffix("-latest").unwrap_or(id);
    strip_date(id).to_string()
}

/// Whether two logged names mean the same model (aliases, dates and suffixes aside).
pub fn same_model(a: &str, b: &str) -> bool {
    a == b || canonical_id(a) == canonical_id(b)
}

/// Standard rate for one request with `prompt_tokens` of total input.
/// ensures: exact family + version match only; an unverified model is `None`,
/// never a neighbour's rate. OpenAI rows are always the short-context rate.
pub fn price_for(model: &str, prompt_tokens: u64) -> Option<Price> {
    let id = canonical_id(model);
    let price = match id.strip_prefix("claude-").unwrap_or(&id) {
        "fable-5-2" | "mythos-5-2" => claude(8.0, 40.0, 10.0, 0.2),
        "fable-5-1" | "mythos-5-1" => claude(10.0, 50.0, 12.5, 0.25),
        "fable-5" | "mythos-5" => claude(10.0, 50.0, 12.5, 1.0),
        "opus-5-6" | "opus-5-5" => claude(4.0, 20.0, 5.0, 0.2),
        "opus-5" | "opus-4-8" | "opus-4-7" | "opus-4-6" | "opus-4-5" => {
            claude(5.0, 25.0, 6.25, 0.5)
        }
        "opus-4-1" | "opus-4-0" | "opus-4" | "3-opus" => claude(15.0, 75.0, 18.75, 1.5),
        "sonnet-5-6" | "sonnet-5-5" => claude(2.0, 10.0, 2.5, 0.1),
        "sonnet-5" => claude(2.0, 10.0, 2.5, 0.2),
        "sonnet-4-6" | "sonnet-4-5" | "sonnet-4-0" | "sonnet-4" | "sonnet-3-7" | "sonnet-3-5"
        | "sonnet-3" | "3-7-sonnet" | "3-5-sonnet" | "3-sonnet" => claude(3.0, 15.0, 3.75, 0.3),
        "haiku-5-5" if prompt_tokens <= HAIKU_5_5_TIER_LIMIT => claude(0.1, 0.5, 0.125, 0.01),
        "haiku-5-5" => claude(0.5, 2.5, 0.625, 0.05),
        "haiku-4-5" => claude(1.0, 5.0, 1.25, 0.1),
        "haiku-3-5" | "3-5-haiku" => claude(0.8, 4.0, 1.0, 0.08),

        "gpt-6.3-astra" => openai(8.0, 0.4, 40.0, 10.0, Some(20.0)),
        "gpt-6.2-sol" => openai(2.0, 0.1, 10.0, 2.5, Some(5.0)),
        "gpt-6.1-terra" => openai(1.0, 0.05, 5.0, 1.25, Some(2.5)),
        "gpt-6-luna" => openai(0.1, 0.01, 0.5, 0.125, Some(0.25)),
        "gpt-5.6-luna" => openai(0.2, 0.02, 1.2, 0.25, None),
        "gpt-5.6-terra" => openai(2.0, 0.2, 12.0, 2.5, None),
        "gpt-5.6" | "gpt-5.6-sol" => openai(5.0, 0.5, 30.0, 6.25, None),
        "gpt-5.5-pro" => openai(30.0, 30.0, 180.0, 0.0, None),
        "gpt-5.5" => openai(5.0, 0.5, 30.0, 0.0, None),
        "gpt-5.4-mini" => openai(0.75, 0.075, 4.5, 0.0, None),
        "gpt-5.4-nano" => openai(0.2, 0.02, 1.25, 0.0, None),
        "gpt-5.4" => openai(2.5, 0.25, 15.0, 0.0, None),
        "gpt-5.3-codex" | "gpt-5.2-codex" | "gpt-5.2" => openai(1.75, 0.175, 14.0, 0.0, None),
        "gpt-5.1-codex-mini" => openai(0.25, 0.025, 2.0, 0.0, None),
        "gpt-5.1-codex-max" | "gpt-5.1-codex" | "gpt-5.1" | "gpt-5-codex" | "gpt-5" => {
            openai(1.25, 0.125, 10.0, 0.0, None)
        }
        _ => return None,
    };
    Some(price)
}

fn apply(price: Price, usage: &RequestUsage) -> f64 {
    (usage.input as f64 * price.input
        + usage.cache_write as f64 * price.cache_write
        + usage.cache_write_long as f64 * price.cache_write_long.unwrap_or(price.cache_write)
        + usage.cache_read as f64 * price.cache_read
        + usage.output as f64 * price.output)
        / 1_000_000.0
}

/// Price one request, choosing prompt-size tiers from that request alone.
/// Returns (cost_usd, was_model_priced).
pub fn request_cost(model: &str, usage: &RequestUsage) -> (f64, bool) {
    match price_for(model, usage.prompt_tokens()) {
        Some(price) => (apply(price, usage), true),
        None => (0.0, false),
    }
}

/// Known cost of one request or session, split by token bucket.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct BucketCosts {
    pub input: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub output: f64,
}

/// Split the cost of `usage` at the rates for a prompt of `prompt_tokens`.
/// ensures: the four buckets add up to `request_cost` (or to `cost`, when
/// called with 0 prompt tokens and no long writes) up to float rounding.
pub fn bucket_costs(model: &str, usage: &RequestUsage, prompt_tokens: u64) -> Option<BucketCosts> {
    let price = price_for(model, prompt_tokens)?;
    let only = |part: RequestUsage| apply(price, &part);
    let none = RequestUsage::default();
    Some(BucketCosts {
        input: only(RequestUsage {
            input: usage.input,
            ..none
        }),
        cache_write: only(RequestUsage {
            cache_write: usage.cache_write,
            cache_write_long: usage.cache_write_long,
            ..none
        }),
        cache_read: only(RequestUsage {
            cache_read: usage.cache_read,
            ..none
        }),
        output: only(RequestUsage {
            output: usage.output,
            ..none
        }),
    })
}

/// Extra cost of having written `tokens` of this request's cache writes instead
/// of reading them, at the request's own mix of write rates.
/// requires: `tokens` <= the request's cache writes.
/// ensures: `None` for an unpriced model; otherwise between 0 and the request's
/// cache-write cost.
pub fn write_over_read(model: &str, usage: &RequestUsage, tokens: u64) -> Option<f64> {
    let price = price_for(model, usage.prompt_tokens())?;
    let written = usage.total_cache_write();
    if written == 0 {
        return Some(0.0);
    }
    let long = usage.cache_write_long as f64 / written as f64;
    let write_rate = long * price.cache_write_long.unwrap_or(price.cache_write)
        + (1.0 - long) * price.cache_write;
    Some((tokens as f64 * (write_rate - price.cache_read) / 1_000_000.0).max(0.0))
}
/// Price cumulative totals, where individual prompt sizes are unknown: always
/// the lowest prompt-size tier and the short cache-write rate.
/// Returns (cost_usd, was_model_priced).
pub fn cost(
    model: &str,
    input: u64,
    cache_write: u64,
    cache_read: u64,
    output: u64,
) -> (f64, bool) {
    let usage = RequestUsage {
        input,
        cache_write,
        cache_write_long: 0,
        cache_read,
        output,
    };
    match price_for(model, 0) {
        Some(price) => (apply(price, &usage), true),
        None => (0.0, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// input, output, short write, long write, cache read
    fn row(model: &str, prompt: u64) -> Option<[f64; 5]> {
        price_for(model, prompt).map(|p| {
            [
                p.input,
                p.output,
                p.cache_write,
                p.cache_write_long.unwrap_or(-1.0),
                p.cache_read,
            ]
        })
    }

    #[test]
    fn every_reviewed_claude_row_matches_the_published_rate() {
        let rows: &[(&[&str], [f64; 5])] = &[
            (&["fable-5-2", "mythos-5-2"], [8.0, 40.0, 10.0, 16.0, 0.20]),
            (&["fable-5-1", "mythos-5-1"], [10.0, 50.0, 12.5, 20.0, 0.25]),
            (&["fable-5", "mythos-5"], [10.0, 50.0, 12.5, 20.0, 1.0]),
            (&["opus-5-6", "opus-5-5"], [4.0, 20.0, 5.0, 8.0, 0.20]),
            (
                &["opus-5", "opus-4-8", "opus-4-7", "opus-4-6", "opus-4-5"],
                [5.0, 25.0, 6.25, 10.0, 0.50],
            ),
            (&["opus-4-1", "opus-4"], [15.0, 75.0, 18.75, 30.0, 1.50]),
            (&["sonnet-5-6", "sonnet-5-5"], [2.0, 10.0, 2.5, 4.0, 0.10]),
            (&["sonnet-5"], [2.0, 10.0, 2.5, 4.0, 0.20]),
            (
                &["sonnet-4-6", "sonnet-4-5", "sonnet-4"],
                [3.0, 15.0, 3.75, 6.0, 0.30],
            ),
            (&["haiku-5-5"], [0.10, 0.50, 0.125, 0.20, 0.01]),
            (&["haiku-4-5"], [1.0, 5.0, 1.25, 2.0, 0.10]),
        ];
        for (names, expected) in rows {
            for name in *names {
                for id in [
                    format!("claude-{name}"),
                    format!("claude-{name}-20261201"),
                    format!("claude-{name}[1m]"),
                    format!("claude-{name}-20261201[1m]"),
                    format!("us.anthropic.claude-{name}-20261201-v1:0"),
                ] {
                    assert_eq!(row(&id, 0), Some(*expected), "{id}");
                }
            }
        }
    }

    #[test]
    fn every_reviewed_openai_row_matches_the_published_short_context_rate() {
        for (id, expected) in [
            ("gpt-6.3-astra", [8.0, 40.0, 10.0, 20.0, 0.40]),
            ("gpt-6.2-sol", [2.0, 10.0, 2.5, 5.0, 0.10]),
            ("gpt-6.1-terra", [1.0, 5.0, 1.25, 2.5, 0.05]),
            ("gpt-6-luna", [0.10, 0.50, 0.125, 0.25, 0.01]),
        ] {
            assert_eq!(row(id, 0), Some(expected), "{id}");
            assert_eq!(row(&format!("{id}-2026-12-01"), 0), Some(expected), "{id}");
        }
    }

    #[test]
    fn haiku_5_5_tier_changes_just_above_100k_prompt_tokens() {
        let low = Some([0.10, 0.50, 0.125, 0.20, 0.01]);
        let high = Some([0.50, 2.50, 0.625, 1.0, 0.05]);
        assert_eq!(row("claude-haiku-5-5", 100_000), low);
        assert_eq!(row("claude-haiku-5-5", 100_001), high);

        // Every prompt bucket counts toward the tier; output does not.
        let mut usage = RequestUsage {
            input: 25_000,
            cache_write: 25_000,
            cache_write_long: 25_000,
            cache_read: 25_000,
            output: 1_000_000,
        };
        let (cost, _) = request_cost("claude-haiku-5-5", &usage);
        assert!((cost - 0.510875).abs() < 1e-12);
        usage.cache_read += 1;
        let (cost, _) = request_cost("claude-haiku-5-5", &usage);
        assert!((cost - 2.55437505).abs() < 1e-12);
    }

    #[test]
    fn unverified_models_and_variants_stay_unpriced() {
        for id in [
            "",
            "<synthetic>",
            "gpt-4o",
            "gpt-6",
            "gpt-6.1-sol",
            "gpt-6.2-astra",
            "gpt-6.3-astra-pro",
            "gpt-5.4-pro",
            "gemini-2.5-pro",
            "gemini-helium-high",
            "claude-opus-5-7",
            "claude-opus-5-60",
            "claude-opus-6",
            "claude-sonnet-5-7",
            "claude-haiku-5",
            "claude-fable-5-3",
            "my-claude-opus-5-6",
            "unknown-local-model",
        ] {
            assert!(price_for(id, 0).is_none(), "{id}");
        }
    }

    #[test]
    fn older_rows_are_kept() {
        for (id, input, output) in [
            ("claude-3-opus-20240229", 15.0, 75.0),
            ("claude-opus-4-20250514", 15.0, 75.0),
            ("claude-opus-4-0", 15.0, 75.0),
            ("claude-3-7-sonnet-20250219", 3.0, 15.0),
            ("claude-3-5-sonnet-latest", 3.0, 15.0),
            ("claude-3-sonnet-20240229", 3.0, 15.0),
            ("claude-3-5-haiku-20241022", 0.8, 4.0),
            ("gpt-5.6", 5.0, 30.0),
            ("gpt-5.6-sol", 5.0, 30.0),
            ("gpt-5.6-terra", 2.0, 12.0),
            ("gpt-5.6-luna", 0.2, 1.2),
            ("gpt-5.5-pro", 30.0, 180.0),
            ("gpt-5.5", 5.0, 30.0),
            ("gpt-5.4", 2.5, 15.0),
            ("gpt-5.4-mini", 0.75, 4.5),
            ("gpt-5.4-nano", 0.2, 1.25),
            ("gpt-5.3-codex", 1.75, 14.0),
            ("gpt-5.2-codex", 1.75, 14.0),
            ("gpt-5.1-codex-max", 1.25, 10.0),
            ("gpt-5.1-codex-mini", 0.25, 2.0),
            ("gpt-5-codex", 1.25, 10.0),
            ("gpt-5", 1.25, 10.0),
        ] {
            let price = price_for(id, 0).unwrap_or_else(|| panic!("{id} lost its price"));
            assert_eq!((price.input, price.output), (input, output), "{id}");
        }
    }

    #[test]
    fn cache_write_lifetimes_are_priced_separately() {
        let usage = RequestUsage {
            cache_write: 1_000_000,
            cache_write_long: 1_000_000,
            ..Default::default()
        };
        assert_eq!(request_cost("claude-opus-5-6", &usage), (13.0, true));
        // No verified long rate: fall back to the short one.
        assert_eq!(request_cost("gpt-5.6-terra", &usage), (5.0, true));
    }

    #[test]
    fn computes_per_million_token_cost() {
        let (cost, priced) = cost("gpt-5-codex", 1_000_000, 0, 1_000_000, 1_000_000);
        assert!(priced);
        assert!((cost - 11.375).abs() < f64::EPSILON);
    }
}
