/// The day the price table below was last checked against the providers' published rates.
/// Shown beside every dollar figure derived from it; update it whenever a price changes.
pub const PRICES_AS_OF: &str = "9 December 2026";

/// Per-million-token pay-as-you-go API pricing (USD) used to estimate
/// the equivalent API value of subscription usage.
#[derive(Debug, Clone, Copy)]
pub struct ModelPrice {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    pub cache_read_per_mtok: f64,
    pub cache_write_per_mtok: f64,
}

impl ModelPrice {
    pub fn estimate_usd(
        self,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> f64 {
        (input as f64 * self.input_per_mtok
            + output as f64 * self.output_per_mtok
            + cache_read as f64 * self.cache_read_per_mtok
            + cache_write as f64 * self.cache_write_per_mtok)
            / 1_000_000.0
    }
}

/// Best-effort pricing lookup by model name substring.
/// Figures reflect standard public API list pricing as a reference benchmark
/// for comparing flat-rate subscription ROI.
pub fn lookup_price(model: &str) -> ModelPrice {
    known_price(model).unwrap_or(FALLBACK_PRICE)
}

/// The conservative rate for a model no rule below names.
const FALLBACK_PRICE: ModelPrice = ModelPrice {
    input_per_mtok: 2.0,
    output_per_mtok: 10.0,
    cache_read_per_mtok: 0.20,
    cache_write_per_mtok: 2.0,
};

/// The price table's rate for a model one of its rules names, or None when only the fallback
/// would apply. Raw log sources price a turn from the table only when its model is known here.
pub fn known_price(model: &str) -> Option<ModelPrice> {
    let m = model.to_ascii_lowercase();

    // Anthropic Claude family. List prices per million tokens, checked against Anthropic's
    // pricing on 2026-12-09. Cache reads are 0.1x input, except 0.05x on Opus 5.5 and
    // Sonnet 5.5 and 0.025x on Fable/Mythos 5.1 and 5.2. Cache writes here are the 5-minute
    // rate (1.25x input); one-hour writes cost 2x input and are topped up per turn.
    let claude = |input: f64, output: f64, read_mult: f64| ModelPrice {
        input_per_mtok: input,
        output_per_mtok: output,
        cache_read_per_mtok: input * read_mult,
        cache_write_per_mtok: input * 1.25,
    };
    if m.contains("fable") || m.contains("mythos") {
        if m.contains("5-2") {
            return Some(claude(8.0, 40.0, 0.025));
        }
        if m.contains("5-1") {
            return Some(claude(10.0, 50.0, 0.025));
        }
        return Some(claude(10.0, 50.0, 0.1));
    }
    if m.contains("opus") {
        if m.contains("opus-4-0") || m.contains("opus-4-1") || m.contains("claude-3-opus") {
            return Some(claude(15.0, 75.0, 0.1));
        }
        if m.contains("opus-5-5") {
            return Some(claude(4.0, 20.0, 0.05));
        }
        return Some(claude(5.0, 25.0, 0.1));
    }
    if m.contains("sonnet") {
        if m.contains("sonnet-5-5") {
            return Some(claude(2.0, 10.0, 0.05));
        }
        if m.contains("sonnet-5") {
            return Some(claude(2.0, 10.0, 0.1));
        }
        return Some(claude(3.0, 15.0, 0.1));
    }
    if m.contains("haiku") {
        if m.contains("haiku-5-5") {
            return Some(claude(0.10, 0.50, 0.1));
        }
        return Some(claude(1.0, 5.0, 0.1));
    }

    // OpenAI / Codex family
    // Current models first, since their names also match the older rules below. List prices
    // per million tokens from LiteLLM's public price table (the one ccusage uses), read on
    // 2026-12-09. The doubled rates for prompts over 272K tokens are not applied.
    let flat = |input: f64, output: f64, cache_read: f64, cache_write: f64| ModelPrice {
        input_per_mtok: input,
        output_per_mtok: output,
        cache_read_per_mtok: cache_read,
        cache_write_per_mtok: cache_write,
    };
    if m.contains("gpt-6.2-astra") {
        return Some(flat(8.0, 40.0, 0.40, 10.0));
    }
    if m.contains("gpt-6.2-sol") {
        return Some(flat(2.0, 10.0, 0.10, 2.5));
    }
    // Codex logs its automatic review model as "codex-auto-review"; ccusage resolves the same
    // turns to gpt-5.6-luna.
    if m.contains("gpt-5.6-luna") || m.contains("codex-auto-review") {
        return Some(flat(0.20, 1.20, 0.02, 0.25));
    }
    if m.contains("gemini-4-neon") {
        return Some(flat(3.0, 15.0, 0.15, 3.0));
    }
    if m.contains("gemini-4-hydrogen") {
        return Some(flat(1.5, 7.5, 0.075, 1.5));
    }
    if m.contains("gemini-4-carbon") {
        return Some(flat(4.0, 20.0, 0.20, 4.0));
    }
    if m.contains("gpt-5") && m.contains("mini") {
        return Some(ModelPrice {
            input_per_mtok: 0.25,
            output_per_mtok: 2.0,
            cache_read_per_mtok: 0.025,
            cache_write_per_mtok: 0.25,
        });
    }
    if m.contains("gpt-5") || m.contains("codex") {
        return Some(ModelPrice {
            input_per_mtok: 1.25,
            output_per_mtok: 10.0,
            cache_read_per_mtok: 0.125,
            cache_write_per_mtok: 1.25,
        });
    }
    if m.contains("o3-pro") {
        return Some(ModelPrice {
            input_per_mtok: 20.0,
            output_per_mtok: 80.0,
            cache_read_per_mtok: 5.0,
            cache_write_per_mtok: 20.0,
        });
    }
    if m.contains("o3") && !m.contains("mini") {
        return Some(ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: 0.50,
            cache_write_per_mtok: 2.0,
        });
    }
    if m.contains("o4-mini") || m.contains("o3-mini") {
        return Some(ModelPrice {
            input_per_mtok: 1.10,
            output_per_mtok: 4.40,
            cache_read_per_mtok: 0.275,
            cache_write_per_mtok: 1.10,
        });
    }
    if m.contains("gpt-4.1-mini") || m.contains("gpt-4o-mini") {
        return Some(ModelPrice {
            input_per_mtok: 0.40,
            output_per_mtok: 1.60,
            cache_read_per_mtok: 0.10,
            cache_write_per_mtok: 0.40,
        });
    }
    if m.contains("gpt-4") {
        return Some(ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: 0.50,
            cache_write_per_mtok: 2.0,
        });
    }

    // Google Gemini / Antigravity family
    if m.contains("gemini") && (m.contains("flash") || m.contains("hydrogen") || m.contains("argon"))
    {
        return Some(ModelPrice {
            input_per_mtok: 0.30,
            output_per_mtok: 2.50,
            cache_read_per_mtok: 0.075,
            cache_write_per_mtok: 0.30,
        });
    }
    if m.contains("gemini") || m.contains("neon") || m.contains("carbon") {
        return Some(ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 12.0,
            cache_read_per_mtok: 0.50,
            cache_write_per_mtok: 2.0,
        });
    }

    // Conservative fallback: not a known model
    None
}

/// Provider-aware monthly USD price inference from detected plan / rate-limit tier strings.
pub fn infer_monthly_price(provider: crate::model::Provider, tier: &str) -> Option<f64> {
    let p = tier.trim().to_ascii_lowercase();
    if p.is_empty() {
        return None;
    }
    if p == "free" {
        return Some(0.0);
    }
    match provider {
        crate::model::Provider::Claude => {
            if p.contains("ultra") || p.contains("20x") {
                Some(200.0)
            } else if p.contains("5x") || p == "claude_max" || p == "max" || p.contains("claude max")
            {
                Some(100.0)
            } else if p.contains("team") {
                Some(30.0)
            } else if p.contains("pro") {
                Some(20.0)
            } else {
                None
            }
        }
        crate::model::Provider::Codex => {
            if p == "pro" || p.contains("chatgpt pro") || p.contains("codex pro") {
                Some(200.0)
            } else if p.contains("team") {
                Some(30.0)
            } else if p.contains("plus") {
                Some(20.0)
            } else {
                None
            }
        }
        crate::model::Provider::Agy => {
            if p.contains("ultra") {
                Some(250.0)
            } else if p.contains("pro") {
                Some(20.0)
            } else {
                None
            }
        }
        // Billed per token, or your own hardware: no plan to infer a price from.
        crate::model::Provider::Api | crate::model::Provider::Local => None,
    }
}

/// Default monthly USD price suggestions for common subscription tiers.
pub fn suggested_monthly_price(plan: &str) -> Option<f64> {
    let p = plan.trim().to_ascii_lowercase();
    match p.as_str() {
        "free" => Some(0.0),
        "claude pro" => Some(20.0),
        "claude ultra" | "ultra" => Some(200.0),
        "claude max 5x" | "max 5x" | "max_5x" => Some(100.0),
        "claude max 20x" | "max 20x" | "max_20x" | "claude max" => Some(200.0),
        "chatgpt plus" | "plus" => Some(20.0),
        "chatgpt pro" | "codex pro" => Some(200.0),
        "chatgpt team" | "team" => Some(30.0),
        "google ai pro" | "ai pro" | "agy pro" => Some(20.0),
        "google ai ultra" | "ai ultra" | "agy ultra" => Some(250.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_estimates_sonnet_and_codex() {
        let sonnet = lookup_price("claude-sonnet-4-6");
        let cost = sonnet.estimate_usd(1_000_000, 100_000, 1_000_000, 0);
        assert!((cost - (3.0 + 1.5 + 0.3)).abs() < 1e-6);

        // Fable 5.2: $8 in, $40 out, cache reads at 0.025x.
        let fable = lookup_price("claude-fable-5-2");
        let cost = fable.estimate_usd(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        assert!((cost - (8.0 + 40.0 + 0.20 + 10.0)).abs() < 1e-6);
        // Opus 5.5 by any suffix: $4 in, $20 out, cache reads at 0.05x.
        let opus = lookup_price("claude-opus-5-5-high");
        assert!((opus.estimate_usd(0, 0, 1_000_000, 0) - 0.20).abs() < 1e-6);
        assert!((lookup_price("claude-opus-4-8").input_per_mtok - 5.0).abs() < 1e-6);

        let astra = lookup_price("gpt-6.2-astra");
        assert!((astra.estimate_usd(1_000_000, 1_000_000, 1_000_000, 0) - 48.40).abs() < 1e-6);
        let review = lookup_price("codex-auto-review");
        assert!((review.estimate_usd(1_000_000, 1_000_000, 1_000_000, 0) - 1.42).abs() < 1e-6);
        let neon = lookup_price("gemini-4-neon");
        assert!((neon.estimate_usd(1_000_000, 1_000_000, 1_000_000, 0) - 18.15).abs() < 1e-6);
        let hydrogen = lookup_price("gemini-4-hydrogen-tiered-high");
        assert!((hydrogen.input_per_mtok - 1.5).abs() < 1e-6);

        let codex = lookup_price("gpt-5-codex");
        let cost2 = codex.estimate_usd(1_000_000, 1_000_000, 0, 0);
        assert!((cost2 - 11.25).abs() < 1e-6);
    }
}
