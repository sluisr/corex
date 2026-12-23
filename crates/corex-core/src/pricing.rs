use std::sync::{Arc, Mutex};

use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};

use crate::config::Config;
use crate::types::Usage;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub cache_hit: f64,
    pub cache_miss: f64,
    pub output: f64,
}

impl Rates {
    pub const FREE: Rates = Rates { cache_hit: 0.0, cache_miss: 0.0, output: 0.0 };

    const fn per_million(cache_hit: f64, cache_miss: f64, output: f64) -> Rates {
        Rates { cache_hit: cache_hit / 1_000_000.0, cache_miss: cache_miss / 1_000_000.0, output: output / 1_000_000.0 }
    }

    fn doubled(self) -> Rates {
        Rates { cache_hit: self.cache_hit * 2.0, cache_miss: self.cache_miss * 2.0, output: self.output * 2.0 }
    }

    pub fn cost(&self, usage: &Usage) -> f64 {
        let miss = usage.prompt_tokens.saturating_sub(usage.prompt_cache_hit_tokens);
        usage.prompt_cache_hit_tokens as f64 * self.cache_hit
            + miss as f64 * self.cache_miss
            + usage.completion_tokens as f64 * self.output
    }

    pub fn uncached_cost(&self, usage: &Usage) -> f64 {
        usage.prompt_tokens as f64 * self.cache_miss + usage.completion_tokens as f64 * self.output
    }
}

const DEEPSEEK_FLASH_OFF_PEAK: Rates = Rates::per_million(0.003, 0.15, 0.6);
const DEEPSEEK_PRO_OFF_PEAK: Rates = Rates::per_million(0.022, 0.66, 1.98);

/// Official DeepSeek standalone Tool API fees (`https://api-docs.deepseek.com/`):
/// - `/v1/tools/search`: $0.75 per 1,000 successful calls
/// - `/v1/tools/fetch`:  $0.75 per 1,000 successful calls
/// - `/v1/tools/ocr`:    $0.225 per 1,000 recognized pages
pub const DEEPSEEK_TOOL_SEARCH_COST_PER_CALL: f64 = 0.75 / 1_000.0;
pub const DEEPSEEK_TOOL_FETCH_COST_PER_CALL: f64 = 0.75 / 1_000.0;
pub const DEEPSEEK_TOOL_OCR_COST_PER_PAGE: f64 = 0.225 / 1_000.0;

// Chinese public holidays are off-peak too; they are not tracked, so those days are overestimated.
pub fn is_deepseek_peak(at: DateTime<Utc>) -> bool {
    let weekday = !matches!(at.weekday(), Weekday::Sat | Weekday::Sun);
    weekday && matches!(at.hour(), 1..=3 | 6..=9)
}

pub fn deepseek_rates_at(model: &str, at: DateTime<Utc>) -> Rates {
    let off_peak = if crate::config::is_pro_model(model) || model.to_ascii_lowercase().contains("reasoner") {
        DEEPSEEK_PRO_OFF_PEAK
    } else {
        DEEPSEEK_FLASH_OFF_PEAK
    };
    if is_deepseek_peak(at) {
        off_peak.doubled()
    } else {
        off_peak
    }
}

pub fn deepseek_rates(model: &str) -> Rates {
    deepseek_rates_at(model, Utc::now())
}

pub fn rates_for(cfg: &Config, model: &str) -> Option<Rates> {
    if cfg.local_llm_enabled || model.starts_with("local") {
        Some(Rates::FREE)
    } else if cfg.is_deepseek_endpoint() {
        Some(deepseek_rates(model))
    } else {
        None
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Spend {
    pub usage: Usage,
    pub cost: f64,
    pub saved: f64,
    pub unpriced_tokens: u64,
    pub local_tokens: u64,
}

impl Spend {
    pub fn add(&mut self, usage: &Usage, rates: Option<Rates>) {
        self.usage.prompt_tokens += usage.prompt_tokens;
        self.usage.prompt_cache_hit_tokens += usage.prompt_cache_hit_tokens;
        self.usage.prompt_cache_miss_tokens += usage.prompt_cache_miss_tokens;
        self.usage.completion_tokens += usage.completion_tokens;
        self.usage.total_tokens += usage.total_tokens;
        match rates {
            Some(Rates::FREE) => self.local_tokens += usage.total_tokens,
            Some(rates) => {
                let cost = rates.cost(usage);
                self.cost += cost;
                self.saved += (rates.uncached_cost(usage) - cost).max(0.0);
            }
            None => self.unpriced_tokens += usage.total_tokens,
        }
    }

    pub fn merge_from(&mut self, other: &Spend) {
        self.usage.prompt_tokens += other.usage.prompt_tokens;
        self.usage.prompt_cache_hit_tokens += other.usage.prompt_cache_hit_tokens;
        self.usage.prompt_cache_miss_tokens += other.usage.prompt_cache_miss_tokens;
        self.usage.completion_tokens += other.usage.completion_tokens;
        self.usage.total_tokens += other.usage.total_tokens;
        self.cost += other.cost;
        self.saved += other.saved;
        self.unpriced_tokens += other.unpriced_tokens;
        self.local_tokens += other.local_tokens;
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelSpend {
    pub label: String,
    pub requests: u32,
    pub spend: Spend,
}

#[derive(Debug, Default)]
struct MeterState {
    total: Spend,
    by_model: Vec<ModelSpend>,
}

#[derive(Debug, Clone, Default)]
pub struct UsageMeter(Arc<Mutex<MeterState>>);

impl UsageMeter {
    pub fn record(&self, usage: &Usage, rates: Option<Rates>) {
        if let Ok(mut state) = self.0.lock() {
            state.total.add(usage, rates);
        }
    }

    pub fn record_for(&self, label: &str, usage: &Usage, rates: Option<Rates>) {
        if let Ok(mut state) = self.0.lock() {
            state.total.add(usage, rates);
            if let Some(entry) = state.by_model.iter_mut().find(|m| m.label == label) {
                entry.requests += 1;
                entry.spend.add(usage, rates);
            } else {
                let mut spend = Spend::default();
                spend.add(usage, rates);
                state.by_model.push(ModelSpend {
                    label: label.to_string(),
                    requests: 1,
                    spend,
                });
            }
        }
    }

    pub fn record_fee_for(&self, label: &str, requests: u32, cost: f64) {
        if cost <= 0.0 && requests == 0 {
            return;
        }
        if let Ok(mut state) = self.0.lock() {
            state.total.cost += cost;
            if let Some(entry) = state.by_model.iter_mut().find(|m| m.label == label) {
                entry.requests += requests;
                entry.spend.cost += cost;
            } else {
                let spend = Spend { cost, ..Spend::default() };
                state.by_model.push(ModelSpend {
                    label: label.to_string(),
                    requests,
                    spend,
                });
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.total = Spend::default();
            state.by_model.clear();
        }
    }

    pub fn spend(&self) -> Spend {
        self.0.lock().map(|s| s.total.clone()).unwrap_or_default()
    }

    pub fn model_spends(&self) -> Vec<ModelSpend> {
        self.0.lock().map(|s| s.by_model.clone()).unwrap_or_default()
    }
}

pub fn global_tool_meter() -> &'static UsageMeter {
    static TOOL_METER: std::sync::OnceLock<UsageMeter> = std::sync::OnceLock::new();
    TOOL_METER.get_or_init(UsageMeter::default)
}

pub fn reset_global_tool_meter() {
    global_tool_meter().clear();
}

pub fn record_deepseek_search_call() {
    global_tool_meter().record_fee_for("DeepSeek · Search API", 1, DEEPSEEK_TOOL_SEARCH_COST_PER_CALL);
}

pub fn record_deepseek_fetch_call() {
    global_tool_meter().record_fee_for("DeepSeek · Fetch API", 1, DEEPSEEK_TOOL_FETCH_COST_PER_CALL);
}

pub fn record_deepseek_ocr_pages(pages: u64) {
    if pages == 0 {
        return;
    }
    global_tool_meter().record_fee_for(
        "DeepSeek · OCR API",
        1,
        pages as f64 * DEEPSEEK_TOOL_OCR_COST_PER_PAGE,
    );
}

/// Human-readable `Provider · Model` display label for a config snapshot (used in exit summaries
/// and per-model usage tracking).
pub fn model_display_label(cfg: &Config) -> String {
    let is_local = cfg.local_llm_enabled || cfg.model.starts_with("local");
    let is_deepseek = cfg.is_deepseek_endpoint();
    if is_local {
        if !cfg.local_llm_model.is_empty() {
            format!("Local ({})", cfg.local_llm_model)
        } else {
            "Local".to_string()
        }
    } else if is_deepseek
        && (cfg.model == "deepseek-flash"
            || cfg.model == "deepseek-v4.1-flash"
            || cfg.model == "deepseek-v4.1-flash-1017"
            || cfg.model == "deepseek-v4.1-flash-1214"
            || cfg.model == "deepseek-v4-flash"
            || cfg.model == "deepseek-chat")
    {
        if cfg.model == "deepseek-v4.1-flash-1017" {
            "DeepSeek-V4.1-Flash-1017".to_string()
        } else if cfg.model == "deepseek-v4.1-flash-1214" {
            "DeepSeek-V4.1-Flash-1214".to_string()
        } else {
            "DeepSeek-V4.1-Flash".to_string()
        }
    } else if is_deepseek && (cfg.model == "deepseek-v4-pro" || cfg.model == "deepseek-pro" || cfg.model == "deepseek-reasoner") {
        "DeepSeek-V4-Pro".to_string()
    } else {
        let all = cfg.all_providers();
        let prov = cfg
            .active_provider
            .as_deref()
            .and_then(|p_name| all.iter().find(|p| p.name == p_name));
        if let Some(p) = prov {
            let model_name = p
                .models
                .iter()
                .find(|m| m.id == cfg.model)
                .map(|m| m.display_name().to_string())
                .unwrap_or_else(|| cfg.model.clone());
            format!("{} · {}", p.display_name(), model_name)
        } else {
            cfg.model.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(prompt: u64, hit: u64, out: u64) -> Usage {
        Usage {
            prompt_tokens: prompt,
            prompt_cache_hit_tokens: hit,
            prompt_cache_miss_tokens: prompt - hit,
            completion_tokens: out,
            total_tokens: prompt + out,
        }
    }

    fn at(when: &str) -> DateTime<Utc> {
        when.parse().unwrap()
    }

    fn off_peak() -> DateTime<Utc> {
        at("2026-11-07T12:00:00Z")
    }

    #[test]
    fn each_response_is_priced_at_its_own_model() {
        let mut spend = Spend::default();
        let u = usage(1_000_000, 0, 0);
        spend.add(&u, Some(deepseek_rates_at("deepseek-flash", off_peak())));
        spend.add(&u, Some(deepseek_rates_at("deepseek-v4-pro", off_peak())));
        assert!((spend.cost - (0.15 + 0.66)).abs() < 1e-9, "{}", spend.cost);
        assert_eq!(spend.usage.prompt_tokens, 2_000_000);
    }

    #[test]
    fn peak_hours_cost_double() {
        let u = usage(1_000_000, 0, 1_000_000);
        let peak = deepseek_rates_at("deepseek-flash", at("2026-11-09T07:30:00Z")).cost(&u);
        let off = deepseek_rates_at("deepseek-flash", off_peak()).cost(&u);
        assert!((peak - 1.5).abs() < 1e-9 && (off - 0.75).abs() < 1e-9, "{peak} {off}");
    }

    #[test]
    fn peak_windows_follow_the_weekday_schedule() {
        let peak = |t: &str| is_deepseek_peak(at(t));
        assert!(!peak("2026-11-09T00:59:59Z"));
        assert!(peak("2026-11-09T01:00:00Z"));
        assert!(peak("2026-11-09T03:59:59Z"));
        assert!(!peak("2026-11-09T04:00:00Z"));
        assert!(!peak("2026-11-09T05:59:59Z"));
        assert!(peak("2026-11-13T06:00:00Z"));
        assert!(peak("2026-11-13T09:59:59Z"));
        assert!(!peak("2026-11-13T10:00:00Z"));
        assert!(!peak("2026-11-07T07:00:00Z"));
        assert!(!peak("2026-11-08T02:00:00Z"));
    }

    #[test]
    fn cache_hits_are_counted_as_savings() {
        let mut spend = Spend::default();
        spend.add(&usage(25_881, 11_000, 385), Some(deepseek_rates_at("deepseek-flash", off_peak())));
        assert_eq!(format!("{:.4}", spend.cost), "0.0025");
        assert_eq!(format!("{:.4}", spend.saved), "0.0016");
    }

    #[test]
    fn local_and_unknown_providers_are_kept_apart() {
        let mut spend = Spend::default();
        spend.add(&usage(100, 0, 10), Some(Rates::FREE));
        spend.add(&usage(200, 0, 20), None);
        assert_eq!((spend.local_tokens, spend.unpriced_tokens, spend.cost), (110, 220, 0.0));
    }

    #[test]
    fn clones_share_one_meter() {
        let meter = UsageMeter::default();
        meter.clone().record(&usage(10, 0, 5), None);
        assert_eq!(meter.spend().usage.total_tokens, 15);
    }

    #[test]
    fn tracks_per_model_spend_and_openai_cached_tokens_format() {
        let raw_json = r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300,"prompt_tokens_details":{"cached_tokens":1500}}"#;
        let u: Usage = serde_json::from_str(raw_json).unwrap();
        assert_eq!(u.prompt_cache_hit_tokens, 1500);
        assert_eq!(u.prompt_cache_miss_tokens, 500);

        let meter = UsageMeter::default();
        meter.record_for("DeepSeek-V4.1-Flash", &usage(10_000, 8_000, 500), Some(deepseek_rates_at("deepseek-flash", off_peak())));
        meter.record_for("Azure AI Foundry · DeepSeek V4.1 Flash", &u, None);
        let breakdown = meter.model_spends();
        assert_eq!(breakdown.len(), 2);
        assert_eq!(breakdown[0].label, "DeepSeek-V4.1-Flash");
        assert_eq!(breakdown[0].spend.usage.total_tokens, 10_500);
        assert_eq!(breakdown[1].label, "Azure AI Foundry · DeepSeek V4.1 Flash");
        assert_eq!(breakdown[1].spend.usage.prompt_cache_hit_tokens, 1500);
        assert_eq!(breakdown[1].spend.unpriced_tokens, 2300);
    }
}
