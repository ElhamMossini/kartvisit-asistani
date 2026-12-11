//! Tek model: PlusClouds GLM 5.3 Flash (kullanıcı kararı, 2026-12-11).
//! Sohbet, kart/fotoğraf okuma, ses düzeltme, şirket araştırması, açıklama, etiket ve fırsat doldurma
//! hepsi bu modelle yapılır. Gemini veya başka bir model hiç kullanılmaz (yedek de yok).
//!
//! .env:
//!   PC_LLM_BASE_URL=https://ai2.plusclouds.com/ai/v1   (OpenAI uyumlu adres; yoksa bu varsayılan)
//!   PC_LLM_API_KEY=...                                  (PlusClouds model anahtarı, zorunlu)

use std::time::Duration;

use crate::agent::{AgentConfig, ApiFormat, ConfigError, ResponseFormat};

/// Kullanılan tek model.
pub const MODEL_ID: &str = "plusclouds/glm-5.3-flash";
/// Ekranda gösterilen ad.
pub const MODEL_LABEL: &str = "GLM 5.3 Flash";
/// Varsayılan PlusClouds model adresi.
pub const DEFAULT_BASE_URL: &str = "https://ai2.plusclouds.com/ai/v1";
/// Fiyat: 1 milyon token başına USD (PlusClouds /models, 2026-12-11).
const PRICE_IN: f64 = 0.026;
const PRICE_OUT: f64 = 0.073;

/// Token sayılarından yaklaşık maliyet (USD).
pub fn cost_usd(input_tokens: u64, output_tokens: u64) -> f64 {
    (input_tokens as f64 * PRICE_IN + output_tokens as f64 * PRICE_OUT) / 1_000_000.0
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// .env'den GLM 5.3 Flash ayarlarını okur. `PC_LLM_API_KEY` yoksa açık bir hata döner.
pub fn config_from_env() -> Result<AgentConfig, ConfigError> {
    let api_key = env("PC_LLM_API_KEY").ok_or(ConfigError::Missing("PC_LLM_API_KEY"))?;
    let base_url = env("PC_LLM_BASE_URL")
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    let timeout = env("LLM_TIMEOUT_SECS")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(90);
    let max_retries = env("LLM_MAX_RETRIES")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n <= 10)
        .unwrap_or(3);
    Ok(AgentConfig {
        api_key,
        base_url,
        model: MODEL_ID.to_owned(),
        api_format: ApiFormat::OpenAi,
        response_format: ResponseFormat::JsonObject,
        timeout: Duration::from_secs(timeout),
        max_retries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maliyet_hesaplanir() {
        assert!((cost_usd(1_000_000, 1_000_000) - 0.099).abs() < 1e-9);
    }
}
