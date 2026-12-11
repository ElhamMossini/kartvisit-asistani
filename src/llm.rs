//! Yapay zeka modeli ayarları. Sohbet, kart/fotoğraf okuma, ses düzeltme, şirket araştırması,
//! açıklama, etiket ve fırsat doldurma hepsi tek bir OpenAI uyumlu modelle yapılır.
//! Model görsel (fotoğraf) okuyabilmelidir.
//!
//! .env:
//!   LLM_BASE_URL=https://llm.example.com/v1   (OpenAI uyumlu adres, zorunlu)
//!   LLM_API_KEY=...                           (model anahtarı, zorunlu)
//!   LLM_MODEL=saglayici/model-adi             (model adı, zorunlu)
//!   LLM_PRICE_IN / LLM_PRICE_OUT              (isteğe bağlı: 1M token fiyatı, USD; maliyet göstermek için)

use std::sync::OnceLock;
use std::time::Duration;

use crate::agent::{AgentConfig, ApiFormat, ConfigError, ResponseFormat};

static MODEL: OnceLock<String> = OnceLock::new();
static PRICES: OnceLock<Option<(f64, f64)>> = OnceLock::new();

/// Kullanılan modelin adı (ör. log ve ekran için).
pub fn model_id() -> &'static str {
    MODEL.get().map(String::as_str).unwrap_or("model")
}

/// Ekranda gösterilen kısa ad: sağlayıcı öneki atılır ("saglayici/model" → "model").
pub fn model_label() -> &'static str {
    let id = model_id();
    id.rsplit('/').next().unwrap_or(id)
}

/// Token sayılarından yaklaşık maliyet (USD). Fiyat .env'de yoksa `None`.
pub fn cost_usd(input_tokens: u64, output_tokens: u64) -> Option<f64> {
    let (pin, pout) = (*PRICES.get()?)?;
    Some((input_tokens as f64 * pin + output_tokens as f64 * pout) / 1_000_000.0)
}

/// Verilen adlardan ilk dolu olan ortam değişkenini okur.
pub fn env_any(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()))
}

/// .env'den model ayarlarını okur. Zorunlu bir değer yoksa hangi satırın eksik olduğunu söyler.
pub fn config_from_env() -> Result<AgentConfig, ConfigError> {
    let api_key = env_any(&["LLM_API_KEY"]).ok_or(ConfigError::Missing("LLM_API_KEY"))?;
    let base_url = env_any(&["LLM_BASE_URL"])
        .ok_or(ConfigError::Missing("LLM_BASE_URL"))?
        .trim_end_matches('/')
        .to_owned();
    let model = env_any(&["LLM_MODEL"]).ok_or(ConfigError::Missing("LLM_MODEL"))?;
    let timeout = env_any(&["LLM_TIMEOUT_SECS"])
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(90);
    let max_retries = env_any(&["LLM_MAX_RETRIES"])
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n <= 10)
        .unwrap_or(3);
    let price = |n| env_any(&[n]).and_then(|v| v.replace(',', ".").parse::<f64>().ok()).filter(|p| *p >= 0.0);
    let _ = PRICES.set(price("LLM_PRICE_IN").zip(price("LLM_PRICE_OUT")));
    let _ = MODEL.set(model.clone());
    Ok(AgentConfig {
        api_key,
        base_url,
        model,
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
    fn fiyat_yoksa_maliyet_yok() {
        // Testlerde PRICES ayarlanmaz.
        if PRICES.get().is_none() {
            assert!(cost_usd(1_000_000, 1_000_000).is_none());
        }
    }
}
