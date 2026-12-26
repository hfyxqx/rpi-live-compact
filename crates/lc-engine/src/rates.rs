// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted for DSH Live Compact.
//! Price catalog and model-id normalization (port of penro-rates.js).

/// Built-in reference cards: standard USD per million text tokens
/// [input, cache read, output]. Host-supplied priceRates or cost always take
/// precedence. DeepSeek uses off-peak rates.
/// https://developers.openai.com/api/docs/pricing
/// https://platform.claude.com/docs/en/about-claude/pricing
/// https://ai.google.dev/gemini-api/docs/pricing
/// https://api-docs.deepseek.com/quick_start/pricing
pub struct PriceCard {
    pub rates: [f64; 3],
    pub pricing_cliff_tokens: Option<u64>,
}

// Strict calendar/preview snapshot suffixes: YYYY-MM-DD, YYYYMMDD,
// preview/exp-MM-DD, or MMDD.
fn snapshot_suffix_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"-(?:20\d{2}-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])|20\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])|(?:preview|exp)-(?:0[1-9]|1[0-2])-(?:0[1-9]|[12]\d|3[01])|(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01]))$",
        )
        .unwrap()
    })
}

pub fn catalog_card(key: &str) -> Option<PriceCard> {
    // Exact cards, transcribed from MODEL_CATALOG.
    const CARDS: &[(&str, [f64; 3], Option<u64>)] = &[
        ("gpt-5.4", [2.5, 0.25, 15.0], Some(272000)),
        ("glm-5.3", [1.4, 0.26, 4.4], None),
        ("glm-5.3-flash", [0.15, 0.03, 0.5], None),
        ("qwen3.8-flash", [0.15, 0.016, 0.47], None),
        ("hy3", [0.14, 0.035, 0.58], None),
        ("hy4-preview", [0.834, 0.042, 2.501], None),
        ("step-3.7-flash", [0.2, 0.04, 1.15], None),
        ("claude-opus-4-6", [5.0, 0.5, 25.0], None),
        ("claude-opus-4-7", [5.0, 0.5, 25.0], None),
        ("gpt-5.4-mini", [0.75, 0.075, 4.5], None),
        ("gpt-4.1-mini", [0.4, 0.1, 1.6], None),
        ("gpt-4o", [2.5, 1.25, 10.0], None),
        ("claude-sonnet-4-5", [3.0, 0.3, 15.0], None),
        ("claude-sonnet-4-6", [3.0, 0.3, 15.0], None),
        ("gemini-2.5-flash-lite", [0.1, 0.01, 0.4], None),
        ("gemini-2.5-flash", [0.3, 0.03, 2.5], None),
        ("gemini-2.5-pro", [1.25, 0.125, 10.0], Some(200000)),
        ("deepseek-flash", [0.15, 0.003, 0.6], None),
        ("deepseek-v4-flash", [0.15, 0.003, 0.6], None),
        ("deepseek-v4.1-flash", [0.15, 0.003, 0.6], None),
        ("deepseek-v4-pro", [0.66, 0.022, 1.98], None),
    ];
    CARDS
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, rates, cliff)| PriceCard {
            rates: *rates,
            pricing_cliff_tokens: *cliff,
        })
}

pub fn normalize_model_id(model: &str) -> String {
    let bare = model
        .to_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    if bare.is_empty() || catalog_card(&bare).is_some() {
        return bare;
    }
    snapshot_suffix_re().replace(&bare, "").to_string()
}

pub fn resolve_pricing_cliff(model: &str) -> Option<u64> {
    catalog_card(&normalize_model_id(model)).and_then(|c| c.pricing_cliff_tokens)
}

#[derive(Clone, Copy)]
pub struct HostCost {
    pub input: f64,
    pub cache_read: f64,
    pub output: f64,
    pub cache_write: f64,
}

fn valid(p: &[f64; 3]) -> bool {
    p.len() == 3 && p.iter().all(|n| n.is_finite() && *n >= 0.0) && p[1] > 0.0 && p[0] >= p[1]
}

pub fn resolve_price_rates(
    model: &str,
    explicit: Option<[f64; 3]>,
    host_cost: Option<HostCost>,
) -> Result<[f64; 3], String> {
    if let Some(p) = explicit {
        if !valid(&p) {
            return Err("Invalid priceRates".into());
        }
        return Ok(p);
    }
    if let Some(cost) = host_cost {
        let host = [cost.input, cost.cache_read, cost.output];
        if valid(&host) {
            return Ok(host);
        }
    }
    let key = normalize_model_id(model);
    // Only for models lacking exact cards. These are family estimates for
    // decisions, never billed rates. Explicit and host prices take precedence.
    let proxy = if regex::Regex::new(r"^step-5\b").unwrap().is_match(&key) {
        Some("step-3.7-flash")
    } else if regex::Regex::new(r"^(?:tencent-)?hy4\b")
        .unwrap()
        .is_match(&key)
    {
        Some("hy4-preview")
    } else {
        None
    };
    let card = catalog_card(&key).or_else(|| proxy.and_then(catalog_card));
    Ok(card.map(|c| c.rates).unwrap_or([10.0, 1.0, 50.0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ids() {
        assert_eq!(normalize_model_id("openai/gpt-5.4"), "gpt-5.4");
        assert_eq!(normalize_model_id("GPT-5.4"), "gpt-5.4");
        assert_eq!(
            normalize_model_id("claude-sonnet-4-5-2025-09-29"),
            "claude-sonnet-4-5"
        );
        assert_eq!(normalize_model_id("hy4-preview-exp-03-15"), "hy4-preview");
        assert_eq!(normalize_model_id("gpt-5.4"), "gpt-5.4");
    }

    #[test]
    fn rates_precedence() {
        assert_eq!(
            resolve_price_rates("x", Some([1.0, 0.5, 2.0]), None).unwrap(),
            [1.0, 0.5, 2.0]
        );
        assert!(resolve_price_rates("x", Some([0.5, 1.0, 2.0]), None).is_err());
        let cost = HostCost {
            input: 2.0,
            cache_read: 0.2,
            output: 8.0,
            cache_write: 0.0,
        };
        assert_eq!(
            resolve_price_rates("x", None, Some(cost)).unwrap(),
            [2.0, 0.2, 8.0]
        );
    }

    #[test]
    fn catalog_and_proxies() {
        assert_eq!(
            resolve_price_rates("deepseek-v4-flash", None, None).unwrap(),
            [0.15, 0.003, 0.6]
        );
        // step-5 proxies to step-3.7-flash; hy4 proxies to hy4-preview.
        assert_eq!(
            resolve_price_rates("step-5", None, None).unwrap(),
            [0.2, 0.04, 1.15]
        );
        assert_eq!(
            resolve_price_rates("hy4", None, None).unwrap(),
            [0.834, 0.042, 2.501]
        );
        assert_eq!(
            resolve_price_rates("unknown-model", None, None).unwrap(),
            [10.0, 1.0, 50.0]
        );
        assert_eq!(resolve_pricing_cliff("gpt-5.4"), Some(272000));
        assert_eq!(resolve_pricing_cliff("gemini-2.5-pro"), Some(200000));
        assert_eq!(resolve_pricing_cliff("deepseek-flash"), None);
    }
}
