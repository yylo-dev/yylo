use crate::types::{Config, Harness};

/// Resolves a raw model or `:tier` alias for the given harness.
///
/// Resolution order:
/// 1. If `raw` is `None` (or blank), look up `cfg.default_models[harness]`. If still `None`,
///    return `None` so the harness uses its own fresh native default.
/// 2. If the candidate starts with `:`, look up user overrides in `cfg.tiers[harness]`
///    (checking both with and without the leading `:`), then built-in tier defaults for
///    the harness. Unknown `:alias` values pass through untouched so custom harness aliases work.
/// 3. Non-`:` concrete model IDs pass straight through untouched.
pub fn resolve_model(raw: Option<&str>, harness: Harness, cfg: &Config) -> Option<String> {
    let candidate = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.default_models
                .get(harness.as_str())
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })?;

    if !candidate.starts_with(':') {
        return Some(candidate.to_string());
    }

    const MAX_TIER_DEPTH: usize = 8;
    let mut current = candidate.to_string();
    let mut visited: Vec<String> = Vec::new();

    for _ in 0..MAX_TIER_DEPTH {
        if !current.starts_with(':') {
            return Some(current);
        }
        let key_lower = current[1..].to_ascii_lowercase();
        if visited.contains(&key_lower) {
            // Cycle detected (e.g. `:a -> :b -> :a` or `:max -> :max`): stop cleanly.
            return Some(current);
        }
        visited.push(key_lower.clone());

        // 1. User-defined tiers take precedence over built-ins (case-insensitive, with or without `:`).
        if let Some(harness_tiers) = cfg.tiers.get(harness.as_str()) {
            let user_hit = lookup_user_tier_ci(harness_tiers, &current, &key_lower);
            if let Some(mapped) = user_hit {
                let trimmed = mapped.trim();
                if !trimmed.is_empty() {
                    if trimmed.starts_with(':') {
                        current = trimmed.to_string();
                        continue;
                    }
                    return Some(trimmed.to_string());
                }
            }
        }

        // 2. Concise built-in tier defaults per harness.
        if let Some(builtin) = builtin_tier(harness, &key_lower) {
            return Some(builtin.to_string());
        }

        // 3. Pass unknown `:alias` through raw so harness-native or user custom aliases still work.
        return Some(current);
    }

    Some(current)
}

fn lookup_user_tier_ci<'a>(
    harness_tiers: &'a std::collections::BTreeMap<String, String>,
    raw_candidate: &str,
    key_lower: &str,
) -> Option<&'a str> {
    let raw_key = &raw_candidate[1..];
    let with_colon_lower = format!(":{key_lower}");
    // Fast exact lookups first
    if let Some(v) = harness_tiers
        .get(raw_candidate)
        .or_else(|| harness_tiers.get(raw_key))
        .or_else(|| harness_tiers.get(&with_colon_lower))
        .or_else(|| harness_tiers.get(key_lower))
    {
        return Some(v.as_str());
    }
    // Case-insensitive scan for user keys like `MAX = "..."` or `:Fast = "..."`
    for (k, v) in harness_tiers {
        let norm_k = k.strip_prefix(':').unwrap_or(k.as_str());
        if norm_k.eq_ignore_ascii_case(key_lower) {
            return Some(v.as_str());
        }
    }
    None
}

fn builtin_tier(harness: Harness, tier: &str) -> Option<&'static str> {
    match harness {
        Harness::Agy => match tier {
            "fast" => Some("gemini-4-carbon-low"),
            "smart" | "code" => Some("gemini-4-neon-high"),
            "max" => Some("gemini-4-neon-xhigh"),
            "neon" => Some("gemini-4-neon-high"),
            "carbon" => Some("gemini-4-carbon-medium"),
            "hydro" => Some("gemini-4-hydrogen-high"),
            "opus" => Some("claude-opus-5-5-high"),
            "sonnet" => Some("claude-sonnet-5-5-high"),
            _ => None,
        },
        Harness::Pi => match tier {
            "fast" => Some("gemini-4-carbon"),
            "smart" | "code" | "gpt" | "codex" => Some("gpt-6-astra"),
            "max" => Some("gpt-6-astra:xhigh"),
            "opus" => Some("claude-opus-5-5"),
            "sonnet" => Some("claude-sonnet-5-5"),
            "neon" => Some("gemini-4-neon"),
            "carbon" => Some("gemini-4-carbon"),
            _ => None,
        },
        Harness::Codex => match tier {
            "fast" => Some("gpt-5.1-codex-mini"),
            "smart" | "max" | "code" | "codex" | "gpt" => Some("gpt-6.3-astra"),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn none_with_empty_config_returns_none() {
        let cfg = Config::default();
        assert_eq!(resolve_model(None, Harness::Pi, &cfg), None);
        assert_eq!(resolve_model(None, Harness::Codex, &cfg), None);
        assert_eq!(resolve_model(None, Harness::Agy, &cfg), None);
        assert_eq!(resolve_model(Some("   "), Harness::Pi, &cfg), None);
    }

    #[test]
    fn concrete_model_passes_through_untouched() {
        let cfg = Config::default();
        assert_eq!(
            resolve_model(Some("gpt-6-astra:high"), Harness::Pi, &cfg),
            Some("gpt-6-astra:high".to_string())
        );
        assert_eq!(
            resolve_model(Some("claude-opus-5-5-high"), Harness::Agy, &cfg),
            Some("claude-opus-5-5-high".to_string())
        );
    }

    #[test]
    fn builtin_tiers_resolve_per_harness() {
        let cfg = Config::default();
        // Agy
        assert_eq!(
            resolve_model(Some(":fast"), Harness::Agy, &cfg),
            Some("gemini-4-carbon-low".to_string())
        );
        assert_eq!(
            resolve_model(Some(":smart"), Harness::Agy, &cfg),
            Some("gemini-4-neon-high".to_string())
        );
        assert_eq!(
            resolve_model(Some(":max"), Harness::Agy, &cfg),
            Some("gemini-4-neon-xhigh".to_string())
        );
        assert_eq!(
            resolve_model(Some(":hydro"), Harness::Agy, &cfg),
            Some("gemini-4-hydrogen-high".to_string())
        );
        assert_eq!(
            resolve_model(Some(":opus"), Harness::Agy, &cfg),
            Some("claude-opus-5-5-high".to_string())
        );
        assert_eq!(
            resolve_model(Some(":sonnet"), Harness::Agy, &cfg),
            Some("claude-sonnet-5-5-high".to_string())
        );

        // Pi
        assert_eq!(
            resolve_model(Some(":fast"), Harness::Pi, &cfg),
            Some("gemini-4-carbon".to_string())
        );
        assert_eq!(
            resolve_model(Some(":smart"), Harness::Pi, &cfg),
            Some("gpt-6-astra".to_string())
        );
        assert_eq!(
            resolve_model(Some(":max"), Harness::Pi, &cfg),
            Some("gpt-6-astra:xhigh".to_string())
        );

        // Codex
        assert_eq!(
            resolve_model(Some(":fast"), Harness::Codex, &cfg),
            Some("gpt-5.1-codex-mini".to_string())
        );
        assert_eq!(
            resolve_model(Some(":smart"), Harness::Codex, &cfg),
            Some("gpt-6.3-astra".to_string())
        );
        assert_eq!(
            resolve_model(Some(":codex"), Harness::Codex, &cfg),
            Some("gpt-6.3-astra".to_string())
        );
    }

    #[test]
    fn user_tier_overrides_builtin_with_or_without_colon() {
        let mut cfg = Config::default();
        let mut pi_tiers = BTreeMap::new();
        pi_tiers.insert("fast".to_string(), "my-custom-fast".to_string());
        pi_tiers.insert(":max".to_string(), "my-custom-max".to_string());
        cfg.tiers.insert("pi".to_string(), pi_tiers);

        assert_eq!(
            resolve_model(Some(":fast"), Harness::Pi, &cfg),
            Some("my-custom-fast".to_string())
        );
        assert_eq!(
            resolve_model(Some(":max"), Harness::Pi, &cfg),
            Some("my-custom-max".to_string())
        );
        // Built-in still applies to non-overridden tiers
        assert_eq!(
            resolve_model(Some(":smart"), Harness::Pi, &cfg),
            Some("gpt-6-astra".to_string())
        );
    }

    #[test]
    fn default_model_from_config_also_resolves_tiers() {
        let mut cfg = Config::default();
        cfg.default_models
            .insert("codex".to_string(), ":fast".to_string());
        cfg.default_models
            .insert("pi".to_string(), "custom-pi-model".to_string());

        assert_eq!(
            resolve_model(None, Harness::Codex, &cfg),
            Some("gpt-5.1-codex-mini".to_string())
        );
        assert_eq!(
            resolve_model(None, Harness::Pi, &cfg),
            Some("custom-pi-model".to_string())
        );
        assert_eq!(resolve_model(None, Harness::Agy, &cfg), None);
    }

    #[test]
    fn unknown_colon_alias_passes_through_raw() {
        let cfg = Config::default();
        assert_eq!(
            resolve_model(Some(":experimental"), Harness::Pi, &cfg),
            Some(":experimental".to_string())
        );
    }

    #[test]
    fn round2_case_insensitive_tiers_chaining_and_cycle_guard() {
        let mut cfg = Config::default();
        let mut pi_tiers = BTreeMap::new();
        pi_tiers.insert("MAX".to_string(), "my-upper-max".to_string());
        pi_tiers.insert("default".to_string(), ":smart".to_string());
        pi_tiers.insert("loop_a".to_string(), ":loop_b".to_string());
        pi_tiers.insert("loop_b".to_string(), ":loop_a".to_string());
        pi_tiers.insert("self_ref".to_string(), ":self_ref".to_string());
        cfg.tiers.insert("pi".to_string(), pi_tiers);

        // Case-insensitive user key (`MAX`) matches `:max` and `:Max`
        assert_eq!(
            resolve_model(Some(":max"), Harness::Pi, &cfg),
            Some("my-upper-max".to_string())
        );
        assert_eq!(
            resolve_model(Some(":MAX"), Harness::Pi, &cfg),
            Some("my-upper-max".to_string())
        );
        // Case-insensitive built-in `:FAST`
        assert_eq!(
            resolve_model(Some(":FAST"), Harness::Pi, &cfg),
            Some("gemini-4-carbon".to_string())
        );
        // Chained tier `:default -> :smart -> gpt-6-astra`
        assert_eq!(
            resolve_model(Some(":default"), Harness::Pi, &cfg),
            Some("gpt-6-astra".to_string())
        );
        // Cycles terminate cleanly without infinite recursion
        assert_eq!(
            resolve_model(Some(":loop_a"), Harness::Pi, &cfg),
            Some(":loop_a".to_string())
        );
        assert_eq!(
            resolve_model(Some(":self_ref"), Harness::Pi, &cfg),
            Some(":self_ref".to_string())
        );
    }
}
