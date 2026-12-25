use lizi_protocol::Usage;
use serde_json::Value;

const PRICE_TABLE_VERSION: &str = "2026-12-24";
const OPENAI_LONG_INPUT: u64 = 272_000;

#[derive(Clone, Copy)]
pub(super) enum UsageFormat {
    OpenAiCompatible,
    OpenAiResponses,
    Anthropic,
}

#[derive(Default)]
pub(super) struct ProviderUsage {
    reported_input: Option<u64>,
    reported_output: Option<u64>,
    cache_read: u64,
    cache_write: u64,
    long_cache_write: u64,
}

struct Rates {
    input: f64,
    cache_read: f64,
    cache_write: f64,
    long_cache_write: f64,
    output: f64,
}

impl Rates {
    const fn new(
        input: f64,
        cache_read: f64,
        cache_write: f64,
        long_cache_write: f64,
        output: f64,
    ) -> Self {
        Self {
            input,
            cache_read,
            cache_write,
            long_cache_write,
            output,
        }
    }
}

fn matches_model(id: &str, family: &str) -> bool {
    id == family
        || id
            .strip_prefix(family)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|suffix| {
                let bytes = suffix.as_bytes();
                (bytes.len() == 8 && bytes.iter().all(u8::is_ascii_digit))
                    || (bytes.len() == 10
                        && bytes.iter().enumerate().all(|(index, byte)| {
                            if matches!(index, 4 | 7) {
                                *byte == b'-'
                            } else {
                                byte.is_ascii_digit()
                            }
                        }))
            })
}

fn model_rates(model: &str, total_input: u64) -> (Rates, Option<&'static str>, bool) {
    let id = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let is_long = total_input > OPENAI_LONG_INPUT;

    // USD/MTok, standard on-demand rates. DeepSeek uses the published peak tariff.
    // https://developers.openai.com/api/docs/pricing
    if matches_model(&id, "gpt-6.3-astra") {
        let rates = if is_long {
            Rates::new(16.0, 0.8, 20.0, 40.0, 60.0)
        } else {
            Rates::new(8.0, 0.4, 10.0, 20.0, 40.0)
        };
        (rates, Some("api.openai.com"), false)
    } else if matches_model(&id, "gpt-6.2-sol") {
        let rates = if is_long {
            Rates::new(4.0, 0.2, 5.0, 10.0, 15.0)
        } else {
            Rates::new(2.0, 0.1, 2.5, 5.0, 10.0)
        };
        (rates, Some("api.openai.com"), false)
    // Older snapshots may use another tariff. Keep these entries on the current aliases.
    // https://developers.openai.com/api/docs/models/compare?model=gpt-4o
    } else if id == "gpt-4o" {
        (
            Rates::new(2.5, 1.25, 2.5, 2.5, 10.0),
            Some("api.openai.com"),
            false,
        )
    } else if id == "gpt-4o-mini" {
        (
            Rates::new(0.15, 0.075, 0.15, 0.15, 0.6),
            Some("api.openai.com"),
            false,
        )
    // https://api-docs.deepseek.com/quick_start/pricing/
    } else if matches_model(&id, "deepseek-flash") {
        (
            Rates::new(0.3, 0.006, 0.3, 0.3, 1.2),
            Some("api.deepseek.com"),
            true,
        )
    } else if matches_model(&id, "deepseek-v4-pro") {
        (
            Rates::new(1.32, 0.044, 1.32, 1.32, 3.96),
            Some("api.deepseek.com"),
            true,
        )
    // https://platform.claude.com/docs/en/about-claude/pricing
    } else if [
        "claude-sonnet-4.6",
        "claude-sonnet-4-6",
        "claude-sonnet-4-5",
        "claude-sonnet-4",
    ]
    .iter()
    .any(|family| matches_model(&id, family))
    {
        (
            Rates::new(3.0, 0.3, 3.75, 6.0, 15.0),
            Some("api.anthropic.com"),
            false,
        )
    } else if ["claude-opus-4.6", "claude-opus-4-6"]
        .iter()
        .any(|family| matches_model(&id, family))
    {
        (
            Rates::new(5.0, 0.5, 6.25, 10.0, 25.0),
            Some("api.anthropic.com"),
            false,
        )
    } else {
        // Approximation for budgets on unknown and self-hosted models, not a billed tariff.
        (Rates::new(1.5, 0.15, 1.875, 3.0, 6.0), None, true)
    }
}

impl ProviderUsage {
    pub(super) fn update(&mut self, format: UsageFormat, value: &Value) {
        match format {
            UsageFormat::OpenAiCompatible => {
                let details = &value["prompt_tokens_details"];
                self.reported_input = value["prompt_tokens"].as_u64().or(self.reported_input);
                self.reported_output = value["completion_tokens"].as_u64().or(self.reported_output);
                self.cache_read = details["cached_tokens"]
                    .as_u64()
                    .or_else(|| value["prompt_cache_hit_tokens"].as_u64())
                    .unwrap_or(self.cache_read);
                self.cache_write = details["cache_write_tokens"]
                    .as_u64()
                    .unwrap_or(self.cache_write);
                self.long_cache_write = details["cache_write_tokens_details"]["ttl_12h_tokens"]
                    .as_u64()
                    .unwrap_or(self.long_cache_write);
            }
            UsageFormat::OpenAiResponses => {
                self.reported_input = value["input_tokens"].as_u64().or(self.reported_input);
                self.reported_output = value["output_tokens"].as_u64().or(self.reported_output);
                self.cache_read = value["input_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(self.cache_read);
                self.cache_write = value["input_tokens_details"]["cache_write_tokens"]
                    .as_u64()
                    .unwrap_or(self.cache_write);
                self.long_cache_write = value["input_tokens_details"]["cache_write_tokens_details"]
                    ["ttl_12h_tokens"]
                    .as_u64()
                    .unwrap_or(self.long_cache_write);
            }
            UsageFormat::Anthropic => {
                self.reported_input = value["input_tokens"].as_u64().or(self.reported_input);
                self.reported_output = value["output_tokens"].as_u64().or(self.reported_output);
                self.cache_read = value["cache_read_input_tokens"]
                    .as_u64()
                    .unwrap_or(self.cache_read);
                self.cache_write = value["cache_creation_input_tokens"]
                    .as_u64()
                    .unwrap_or(self.cache_write);
                self.long_cache_write = value["cache_creation"]["ephemeral_1h_input_tokens"]
                    .as_u64()
                    .unwrap_or(self.long_cache_write);
            }
        }
    }

    pub(super) fn finish(
        self,
        format: UsageFormat,
        model: &str,
        api_base: &str,
        approximate_input: usize,
        approximate_output: u64,
    ) -> Usage {
        let cached = self.cache_read.saturating_add(self.cache_write);
        let input_tokens = match (format, self.reported_input) {
            (UsageFormat::Anthropic, Some(uncached)) => uncached,
            (_, total) => total
                .unwrap_or(approximate_input as u64)
                .saturating_sub(cached),
        };
        let total_input = self
            .reported_input
            .filter(|_| {
                matches!(
                    format,
                    UsageFormat::OpenAiCompatible | UsageFormat::OpenAiResponses
                )
            })
            .unwrap_or_else(|| input_tokens.saturating_add(cached));
        let output_tokens = self.reported_output.unwrap_or(approximate_output);
        let (rates, listed_host, approximate_tariff) = model_rates(model, total_input);
        let endpoint = reqwest::Url::parse(api_base).ok();
        let host = endpoint.as_ref().and_then(reqwest::Url::host_str);
        let long_write = self.long_cache_write.min(self.cache_write);
        let short_write = self.cache_write - long_write;

        Usage {
            raw_input_tokens: self.reported_input.unwrap_or(0),
            input_tokens,
            output_tokens,
            cache_read_tokens: self.cache_read,
            cache_write_tokens: self.cache_write,
            estimated_cost_usd: (input_tokens as f64 * rates.input
                + self.cache_read as f64 * rates.cache_read
                + short_write as f64 * rates.cache_write
                + long_write as f64 * rates.long_cache_write
                + output_tokens as f64 * rates.output)
                / 1_000_000.0,
            price_table_version: Some(PRICE_TABLE_VERSION.to_string()),
            estimated: approximate_tariff
                || listed_host != host
                || self.reported_input.is_none()
                || self.reported_output.is_none()
                || cached > total_input
                || self.long_cache_write > self.cache_write,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assert_cost(usage: &Usage, amount: f64) {
        assert!((usage.estimated_cost_usd - amount).abs() < 1e-12);
    }

    #[test]
    fn openai_and_deepseek_subtract_cache_reads_from_raw_prompt() {
        for (model, base, detail, amount, estimated) in [
            (
                "gpt-6.2-sol",
                "https://api.openai.com/v1",
                json!({"prompt_tokens_details":{"cached_tokens":600}}),
                0.00186,
                false,
            ),
            (
                "deepseek-flash",
                "https://api.deepseek.com",
                json!({"prompt_cache_hit_tokens":600,"prompt_cache_miss_tokens":400}),
                0.0002436,
                true,
            ),
        ] {
            let format = UsageFormat::OpenAiCompatible;
            let mut usage = ProviderUsage::default();
            usage.update(
                format,
                &json!({"prompt_tokens":1000,"completion_tokens":100}),
            );
            usage.update(format, &detail);
            let usage = usage.finish(format, model, base, 0, 0);
            assert_eq!(usage.raw_input_tokens, 1000);
            assert_eq!(usage.input_tokens, 400);
            assert_eq!(usage.cache_hit_ratio(), 0.6);
            assert_eq!(usage.estimated, estimated);
            assert_cost(&usage, amount);
        }
    }

    #[test]
    fn openai_long_prices_include_cached_input_and_cache_writes() {
        let format = UsageFormat::OpenAiCompatible;
        let mut usage = ProviderUsage::default();
        usage.update(
            format,
            &json!({
                "prompt_tokens": 272001, "completion_tokens": 100,
                "prompt_tokens_details": {"cached_tokens": 270000, "cache_write_tokens": 1000},
            }),
        );
        let usage = usage.finish(format, "gpt-6.3-astra", "https://api.openai.com/v1", 0, 0);
        assert_eq!((usage.input_tokens, usage.cache_write_tokens), (1001, 1000));
        assert_cost(&usage, 0.258016);
    }

    #[test]
    fn anthropic_zero_input_and_cache_write_lifetimes_are_charged_separately() {
        let format = UsageFormat::Anthropic;
        let mut usage = ProviderUsage::default();
        usage.update(
            format,
            &json!({
                "input_tokens": 0, "cache_read_input_tokens": 600, "cache_creation_input_tokens": 400,
                "cache_creation": {"ephemeral_5m_input_tokens": 300, "ephemeral_1h_input_tokens": 100},
                "output_tokens": 100,
            }),
        );
        let usage = usage.finish(
            format,
            "claude-sonnet-4-6",
            "https://api.anthropic.com",
            1800,
            999,
        );
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.cache_hit_ratio(), 0.6);
        assert!(!usage.estimated);
        assert_cost(&usage, 0.003405);
    }

    #[test]
    fn unknown_model_and_missing_provider_counts_are_estimated() {
        let usage = ProviderUsage::default().finish(
            UsageFormat::OpenAiCompatible,
            "unknown",
            "https://api.openai.com/v1",
            300,
            50,
        );
        assert_eq!(
            (
                usage.raw_input_tokens,
                usage.input_tokens,
                usage.output_tokens
            ),
            (0, 300, 50)
        );
        assert_eq!(
            usage.price_table_version.as_deref(),
            Some(PRICE_TABLE_VERSION)
        );
        assert!(usage.estimated);
        assert_cost(&usage, 0.00075);
    }
}
