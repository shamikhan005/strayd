use super::parser::Tokens;

// Standard USD per million: uncached input, output, cache read, cache write.
// Assume 5m Claude / 30m OpenAI writes where the log omits retention.
// https://platform.claude.com/docs/en/about-claude/pricing
// https://developers.openai.com/api/docs/pricing and individual model pages.
// https://ai.google.dev/gemini-api/docs/pricing (standard text rates, December 2026)
// https://docs.x.ai/developers/pricing
// More specific variants precede their families.
const RATES: &[(&str, [f64; 4])] = &[
    ("claude-opus-5-5", [4., 20., 0.2, 5.]),
    ("claude-opus-5", [5., 25., 0.5, 6.25]),
    ("claude-opus-4-8", [5., 25., 0.5, 6.25]),
    ("claude-opus-4-7", [5., 25., 0.5, 6.25]),
    ("claude-opus-4-6", [5., 25., 0.5, 6.25]),
    ("claude-opus-4-5", [5., 25., 0.5, 6.25]),
    ("claude-opus-4-1", [15., 75., 1.5, 18.75]),
    ("claude-opus-4", [15., 75., 1.5, 18.75]),
    ("claude-3-opus", [15., 75., 1.5, 18.75]),
    ("claude-sonnet-5-5", [2., 10., 0.1, 2.5]),
    ("claude-sonnet-5", [2., 10., 0.2, 2.5]),
    ("claude-sonnet-4-6", [3., 15., 0.3, 3.75]),
    ("claude-sonnet-4-5", [3., 15., 0.3, 3.75]),
    ("claude-sonnet-4", [3., 15., 0.3, 3.75]),
    ("claude-3-7-sonnet", [3., 15., 0.3, 3.75]),
    ("claude-3-5-sonnet", [3., 15., 0.3, 3.75]),
    ("claude-3-sonnet", [3., 15., 0.3, 3.75]),
    ("claude-haiku-5-5", [0.1, 0.5, 0.01, 0.125]),
    ("claude-haiku-4-5", [1., 5., 0.1, 1.25]),
    ("claude-3-5-haiku", [0.8, 4., 0.08, 1.]),
    ("claude-3-haiku", [0.25, 1.25, 0.025, 0.3125]),
    ("gpt-6-3-astra", [8., 40., 0.4, 10.]),
    ("gpt-6-2-astra", [8., 40., 0.4, 10.]),
    ("gpt-6-2-sol", [2., 10., 0.1, 2.5]),
    ("gpt-6-1-sol", [2., 10., 0.1, 2.5]),
    ("gpt-6-1-terra", [1., 5., 0.05, 1.25]),
    ("gpt-6-astra", [10., 50., 1., 12.5]),
    ("gpt-6-sol", [2., 10., 0.2, 2.5]),
    ("gpt-6-luna", [0.1, 0.5, 0.01, 0.125]),
    ("gpt-5-5-pro", [30., 180., 0., 0.]),
    ("gpt-5-5", [5., 30., 0.5, 5.]),
    ("gpt-5-4-mini", [0.75, 4.5, 0.075, 0.75]),
    ("gpt-5-4-nano", [0.2, 1.25, 0.02, 0.2]),
    ("gpt-5-4-pro", [30., 180., 0., 0.]),
    ("gpt-5-4", [2.5, 15., 0.25, 2.5]),
    ("gpt-5-3-codex", [1.75, 14., 0.175, 1.75]),
    ("gpt-5-2-pro", [21., 168., 0., 0.]),
    ("gpt-5-2-codex", [1.75, 14., 0.175, 1.75]),
    ("gpt-5-2", [1.75, 14., 0.175, 1.75]),
    ("gpt-5-1-codex-mini", [0.25, 2., 0.025, 0.25]),
    ("gpt-5-1-codex-max", [1.25, 10., 0.125, 1.25]),
    ("gpt-5-1-codex", [1.25, 10., 0.125, 1.25]),
    ("gpt-5-1", [1.25, 10., 0.125, 1.25]),
    ("gpt-5-codex", [1.25, 10., 0.125, 1.25]),
    ("gpt-5-mini", [0.25, 2., 0.025, 0.25]),
    ("gpt-5-nano", [0.05, 0.4, 0.005, 0.05]),
    ("gpt-5-pro", [15., 120., 0., 0.]),
    ("gpt-5", [1.25, 10., 0.125, 1.25]),
    ("codex-mini", [1.5, 6., 0.375, 1.5]),
    ("gpt-4-1-mini", [0.4, 1.6, 0.1, 0.4]),
    ("gpt-4-1", [2., 8., 0.5, 2.]),
    ("gpt-4o-mini", [0.15, 0.6, 0.075, 0.15]),
    ("gpt-4o", [2.5, 10., 1.25, 2.5]),
    ("o3", [2., 8., 0.5, 2.]),
    ("o4-mini", [1.1, 4.4, 0.275, 1.1]),
    ("gemini-2-5-flash-lite", [0.10, 0.40, 0.01, 0.10]),
    ("gemini-2-5-flash", [0.30, 2.50, 0.03, 0.30]),
    ("gemini-2-5-pro", [1.25, 10., 0.125, 1.25]),
    ("gemini-3-pro", [2., 12., 0.20, 2.]),
    ("gemini-3-flash", [0.50, 3., 0.05, 0.50]),
    ("gemini-3-1-pro", [2., 12., 0.20, 2.]),
    ("gemini-3-1-flash-lite", [0.25, 1.50, 0.025, 0.25]),
    ("gemini-3-5-flash-lite", [0.30, 2.50, 0.03, 0.30]),
    ("gemini-3-5-flash", [1.50, 9., 0.15, 1.50]),
    ("gemini-3-6-flash", [0.75, 3.75, 0.075, 0.75]),
    ("gemini-3-8-flash", [0.75, 3.75, 0.075, 0.75]),
    ("gemini-4-carbon", [4., 20., 0.20, 4.]),
    ("gemini-4-neon", [3., 15., 0.15, 3.]),
    ("gemini-4-hydrogen", [1.50, 7.50, 0.075, 1.50]),
    ("grok-build-0-1", [1., 2., 0.20, 1.]),
    ("grok-4-7-fast", [4., 12., 1., 4.]),
    ("grok-4-7", [2., 6., 0.50, 2.]),
    ("grok-4-6", [2., 6., 0.50, 2.]),
    ("grok-4-5", [2., 6., 0.30, 2.]),
    ("grok-4-3", [1.25, 2.50, 0.20, 1.25]),
    ("grok-4-20", [1.25, 2.50, 0.20, 1.25]),
    ("grok-4-1-fast", [0.20, 0.50, 0.05, 0.20]),
    ("grok-4-fast", [0.20, 0.50, 0.05, 0.20]),
    ("grok-code-fast-1", [0.20, 1.50, 0.02, 0.20]),
    ("grok-4", [3., 15., 0.75, 3.]),
    ("grok-3-mini", [0.30, 0.50, 0.075, 0.30]),
    ("grok-3", [3., 15., 0.75, 3.]),
];

fn rates_for(model: &str) -> Option<&'static (&'static str, [f64; 4])> {
    let name = model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .replace(['.', '_', ' '], "-");
    RATES.iter().find(|(prefix, _)| {
        name.strip_prefix(prefix).is_some_and(|rest| {
            // Permit dated snapshots and deployment aliases, without accidentally
            // billing an unknown generation or variant at its family's base price.
            rest.is_empty()
                || rest.starts_with([':', '[', '@'])
                || (rest.starts_with("-20")
                    && rest.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
                || (prefix.starts_with("gemini-")
                    && (rest.starts_with("-preview-") || rest == "-001"))
                || (prefix.starts_with("grok-")
                    && matches!(
                        rest,
                        "-reasoning"
                            | "-non-reasoning"
                            | "-0309-reasoning"
                            | "-0309-non-reasoning"
                            | "-multi-agent-0309"
                            | "-0709"
                    ))
                || matches!(
                    rest,
                    "-latest" | "-preview" | "-high" | "-low" | "-medium" | "-xhigh"
                )
        })
    })
}

pub fn is_priced(model: &str) -> bool {
    rates_for(model).is_some()
}

/// Parsers supply disjoint buckets. Subtracting cache reads again here
/// would undercharge Codex and incorrectly discount Claude input.
pub fn estimate(model: &str, tokens: Tokens) -> f64 {
    let Some((prefix, rates)) = rates_for(model) else {
        return 0.0;
    };
    let prompt = tokens.input + tokens.cache_read + tokens.cache_creation;
    let [input, output, read, write] = match *prefix {
        "claude-haiku-5-5" if prompt > 100_000 => [0.5, 2.5, 0.05, 0.625],
        "gemini-2-5-pro" if prompt > 200_000 => [2.50, 15., 0.25, 2.50],
        "gemini-3-pro" | "gemini-3-1-pro" if prompt > 200_000 => [4., 18., 0.40, 4.],
        "grok-4-7-fast" if prompt >= 200_000 => rates.map(|rate| rate * 1.5),
        "grok-build-0-1" | "grok-4-7" | "grok-4-6" | "grok-4-5" | "grok-4-3" | "grok-4-20"
            if prompt >= 200_000 =>
        {
            rates.map(|rate| rate * 2.)
        }
        _ => *rates,
    };
    (tokens.input as f64 * input
        + tokens.output as f64 * output
        + tokens.cache_read as f64 * read
        + tokens.cache_creation as f64 * write)
        / 1_000_000.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::{claude, codex, gemini};
    use serde_json::json;

    #[test]
    fn gemini_and_codex_include_reads_in_input_while_claude_excludes_them() {
        let codex = codex::parse(
            &json!({
                "type":"token_usage_record", "payload":{
                    "thread_id":"s", "response_id":"r",
                    "usage":{"input_tokens":1_000_000,"cached_input_tokens":800_000}
                }
            }),
            &mut codex::State::default(),
        )
        .unwrap()
        .usage
        .unwrap()
        .tokens;
        let claude = claude::parse(&json!({
            "type":"assistant","sessionId":"s","message":{"id":"m",
                "usage":{"input_tokens":1_000_000,"cache_read_input_tokens":800_000}
            }
        }))
        .unwrap()
        .usage
        .unwrap()
        .tokens;
        assert_eq!((codex.input, codex.cache_read), (200_000, 800_000));
        let gemini = gemini::tokens(&json!({"input":1_000_000,"cached":800_000}));
        assert_eq!(gemini, codex);
        assert_eq!(estimate("gemini-2.5-flash", gemini), 0.084);
        assert_eq!(estimate("gemini-3-pro-preview", gemini), 1.12);
        assert_eq!(estimate("gemini-4-carbon", gemini), 0.96);
        assert_eq!(estimate("xai/grok-4.7-fast", gemini), 2.40);
        assert_eq!(estimate("grok-4.1-fast-reasoning", gemini), 0.08);
        assert_eq!((claude.input, claude.cache_read), (1_000_000, 800_000));
        assert_eq!(estimate("gpt-5", codex), 0.35); // 0.2 × 1.25 + 0.8 × 0.125
        assert_eq!(estimate("claude-sonnet-4-6", claude), 3.24); // 1 × 3 + 0.8 × 0.30
    }

    #[test]
    fn normalized_specific_prefixes_and_unknowns() {
        let all = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_creation: 1_000_000,
        };
        assert_eq!(estimate(" Anthropic/Claude_Opus_4.5-20251101 ", all), 36.75);
        assert_eq!(estimate("claude-sonnet-4-6", all), 22.05);
        assert_eq!(estimate("gpt-5.1-codex-mini", all), 2.525);
        assert_eq!(estimate("gpt-6.3-astra", all), 58.4);
        for model in [
            "",
            "unknown",
            "gpt-50",
            "gpt-5.9",
            "gpt-5-unknown",
            "claude-sonnet-400",
        ] {
            assert_eq!(estimate(model, all), 0.);
        }
    }
}
