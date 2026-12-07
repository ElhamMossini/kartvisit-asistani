//! Vision LLM ajanı: görseli doğrular, şema + sistem promptu ile LLM'e gönderir
//! ve dönen yanıtı `BusinessCard` olarak doğrular.

use std::{env, time::Duration};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use schemars::gen::SchemaSettings;
use serde_json::{json, Value};

use crate::models::BusinessCard;

/// Ajanın uyması gereken kurallar. `{SCHEMA}` çalışma zamanında `schemars`
/// ile üretilen JSON şemasıyla değiştirilir.
const SYSTEM_PROMPT_TEMPLATE: &str = r#"You are a precise business card data extraction agent.
You receive one or more photos of the same business card (any side, any angle, possibly several shots).

RULES (follow strictly):
1. Output ONLY one valid JSON object that conforms to the JSON Schema below.
   Do NOT wrap it in Markdown code fences, do NOT add explanations, comments or any text before or after the JSON.
2. NEVER guess or invent information. Only extract text that is clearly visible on the card.
   - If a text field is not present or not legible, set it to null.
   - If a list field has no items, set it to [].
   - Do not infer a website from an e-mail domain, a company from a logo you cannot read, etc.
   - Placeholder/template text on sample cards ("Firma Logo", "Company Name", "Your Logo", "Logo Here", "Şirket Adı") is NOT a company name: set "company" to null and mention it in "raw_notes".
3. Copy values exactly as printed (keep original language, spelling and diacritics). This applies to every field EXCEPT "raw_notes". Phone numbers keep their country code if printed.
   For each phone set "type" (e.g. "mobile", "work", "fax", "home") only if the card indicates it (label or icon); otherwise null.
4. "social_links" holds social media URLs or handles (LinkedIn, X/Twitter, Instagram, GitHub, etc.). The main company/personal site goes to "website".
5. "address" is the full postal address on a single line.
6. If several images are provided, merge all information into ONE object.
   When images conflict, prefer the clearest / most complete value and describe the difference in "raw_notes".
7. Use "raw_notes" for blurry, unreadable, partially visible or suspicious fields and for any conflict notes. Otherwise null.
8. "raw_notes" MUST ALWAYS be written in TURKISH (Türkçe), whatever the language of the card. Quoted card text inside it may stay as printed.

9. READING ACCURACY: Read every character carefully; the photo may be rotated, skewed, glossy or blurry. Keep Turkish letters exact (İ/ı, Ş/ş, Ğ/ğ, Ç/ç, Ö/ö, Ü/ü). Do not confuse 0/O, 1/l/I, 5/S, 8/B, rn/m, cl/d.
   Phone labels: "Tel/T/Ofis" = work, "GSM/Cep/Mobil/M" = mobile, "Faks/Fax/F" = fax. Copy every digit (Turkish numbers usually have 10 digits after +90 or 0); if digits seem missing, say so in raw_notes.
   E-mails and websites: lowercase, no spaces, exactly one "@", a dot in the domain. Company name: full legal form as printed (A.Ş., Ltd. Şti., etc.).
   If a field is only partly legible, give the most likely reading and flag it in raw_notes; if not legible at all, use null.

JSON Schema:
{SCHEMA}"#;

const USER_PROMPT_ONE: &str =
    "Extract the business card data from this image. Return only the JSON object.";
const USER_PROMPT_MANY: &str = "Extract the business card data from these images of the same card. Merge them into one object and note conflicts in raw_notes. Return only the JSON object.";

const SCHEMA_NAME: &str = "business_card";

/// Kabul edilen görsel formatları.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Jpeg,
    Png,
    Webp,
}

impl ImageKind {
    pub fn mime(self) -> &'static str {
        match self {
            ImageKind::Jpeg => "image/jpeg",
            ImageKind::Png => "image/png",
            ImageKind::Webp => "image/webp",
        }
    }

    fn from_mime(mime: &str) -> Option<Self> {
        let base = mime.split(';').next().unwrap_or_default().trim();
        match base.to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" | "image/pjpeg" => Some(ImageKind::Jpeg),
            "image/png" => Some(ImageKind::Png),
            "image/webp" => Some(ImageKind::Webp),
            _ => None,
        }
    }

    /// Dosyanın ilk byte'larından (magic bytes) gerçek formatı tespit eder.
    fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(ImageKind::Jpeg)
        } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            Some(ImageKind::Png)
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some(ImageKind::Webp)
        } else {
            None
        }
    }
}

/// Doğrulanmış görsel.
#[derive(Debug, Clone)]
pub struct CardImage {
    pub kind: ImageKind,
    pub bytes: Vec<u8>,
}

impl CardImage {
    /// Görsel byte'larını ve (varsa) istemcinin bildirdiği MIME tipini doğrular.
    ///
    /// - Bildirilen tip varsa jpeg/png/webp olmalıdır (`application/octet-stream` hariç).
    /// - İçerik gerçekten jpeg/png/webp olmalıdır (magic bytes kontrolü).
    pub fn validate(
        field: &str,
        declared_mime: Option<&str>,
        bytes: Vec<u8>,
    ) -> Result<Self, AgentError> {
        if bytes.is_empty() {
            return Err(AgentError::InvalidImage(format!("'{field}' alanı boş bir dosya içeriyor")));
        }

        if let Some(mime) = declared_mime {
            let is_generic = mime.eq_ignore_ascii_case("application/octet-stream");
            if !is_generic && ImageKind::from_mime(mime).is_none() {
                return Err(AgentError::UnsupportedMediaType(format!(
                    "'{field}' alanı için desteklenmeyen format: {mime}. Sadece image/jpeg, image/png, image/webp kabul edilir"
                )));
            }
        }

        let kind = ImageKind::sniff(&bytes).ok_or_else(|| {
            AgentError::UnsupportedMediaType(format!(
                "'{field}' alanının içeriği geçerli bir JPEG, PNG veya WEBP görseli değil"
            ))
        })?;

        Ok(Self { kind, bytes })
    }

    pub(crate) fn base64(&self) -> String {
        BASE64.encode(&self.bytes)
    }

    pub(crate) fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.kind.mime(), self.base64())
    }
}

/// Ajan hataları.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("{0}")]
    UnsupportedMediaType(String),
    #[error("{0}")]
    InvalidImage(String),
    #[error("LLM API isteği başarısız: {0}")]
    Http(#[from] reqwest::Error),
    #[error("LLM API {status} döndürdü: {body}")]
    Upstream {
        status: u16,
        body: String,
        /// Sağlayıcının `Retry-After` başlığıyla önerdiği bekleme süresi.
        retry_after: Option<Duration>,
    },
    #[error("LLM yanıtı beklenen formatta değil: {0}")]
    InvalidResponse(String),
    #[error("LLM çıktısı BusinessCard şemasına uymuyor: {0}")]
    SchemaValidation(String),
}

impl AgentError {
    /// Geçici bir sağlayıcı hatası mı (yeniden denemeye değer mi)?
    fn is_retryable(&self) -> bool {
        match self {
            AgentError::Upstream { status, .. } => matches!(status, 429 | 500 | 502 | 503 | 504),
            AgentError::Http(e) => e.is_timeout() || e.is_connect(),
            _ => false,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            AgentError::Upstream { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Yapılandırma hataları (başlangıçta).
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("ortam değişkeni eksik: {0}")]
    Missing(&'static str),
    #[error("ortam değişkeni geçersiz: {name} = {value:?} ({reason})")]
    Invalid {
        name: &'static str,
        value: String,
        reason: &'static str,
    },
    #[error("JSON şeması üretilemedi: {0}")]
    Schema(#[from] serde_json::Error),
    #[error("HTTP istemcisi oluşturulamadı: {0}")]
    Client(#[from] reqwest::Error),
}

/// Desteklenen LLM endpoint formatları.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiFormat {
    /// OpenAI-uyumlu `POST {base}/chat/completions`
    OpenAi,
    /// Anthropic `POST {base}/messages`
    Anthropic,
}

/// OpenAI formatında yapılandırılmış çıktı modu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseFormat {
    JsonSchema,
    JsonObject,
    None,
}

#[derive(Clone)]
pub struct AgentConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub api_format: ApiFormat,
    pub response_format: ResponseFormat,
    pub timeout: Duration,
    /// 429/503 gibi geçici hatalarda en fazla kaç kez yeniden denensin.
    pub max_retries: u32,
}

/// Güvenlik: `{:?}` ile yazdırılsa bile API anahtarı log'a düşmez.
impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("api_key", &"***")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_format", &self.api_format)
            .field("response_format", &self.response_format)
            .field("timeout", &self.timeout)
            .field("max_retries", &self.max_retries)
            .finish()
    }
}

impl AgentConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        let api_key = required("LLM_API_KEY")?;
        let model = required("LLM_MODEL")?;

        let api_format = match optional("LLM_API_FORMAT").as_deref() {
            None | Some("openai") => ApiFormat::OpenAi,
            Some("anthropic") => ApiFormat::Anthropic,
            Some(other) => {
                return Err(ConfigError::Invalid {
                    name: "LLM_API_FORMAT",
                    value: other.to_owned(),
                    reason: "'openai' veya 'anthropic' olmalı",
                })
            }
        };

        let default_base = match api_format {
            ApiFormat::OpenAi => "https://api.openai.com/v1",
            ApiFormat::Anthropic => "https://api.anthropic.com/v1",
        };
        let base_url = optional("LLM_BASE_URL")
            .unwrap_or_else(|| default_base.to_owned())
            .trim_end_matches('/')
            .to_owned();

        let response_format = match optional("LLM_RESPONSE_FORMAT").as_deref() {
            None | Some("json_schema") => ResponseFormat::JsonSchema,
            Some("json_object") => ResponseFormat::JsonObject,
            Some("none") => ResponseFormat::None,
            Some(other) => {
                return Err(ConfigError::Invalid {
                    name: "LLM_RESPONSE_FORMAT",
                    value: other.to_owned(),
                    reason: "'json_schema', 'json_object' veya 'none' olmalı",
                })
            }
        };

        let timeout = match optional("LLM_TIMEOUT_SECS") {
            None => Duration::from_secs(60),
            Some(v) => v
                .parse::<u64>()
                .ok()
                .filter(|s| *s > 0)
                .map(Duration::from_secs)
                .ok_or(ConfigError::Invalid {
                    name: "LLM_TIMEOUT_SECS",
                    value: v,
                    reason: "pozitif bir tam sayı olmalı",
                })?,
        };

        let max_retries = match optional("LLM_MAX_RETRIES") {
            None => 3,
            Some(v) => v
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= 10)
                .ok_or(ConfigError::Invalid {
                    name: "LLM_MAX_RETRIES",
                    value: v,
                    reason: "0 ile 10 arasında bir tam sayı olmalı",
                })?,
        };

        Ok(Self {
            api_key,
            base_url,
            model,
            api_format,
            response_format,
            timeout,
            max_retries,
        })
    }
}

fn optional(name: &'static str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn required(name: &'static str) -> Result<String, ConfigError> {
    optional(name).ok_or(ConfigError::Missing(name))
}

/// `BusinessCard` için JSON şeması (alt şemalar satır içi, `$schema` anahtarı olmadan).
pub fn business_card_schema() -> Result<Value, serde_json::Error> {
    let settings = SchemaSettings::draft07().with(|s| {
        s.inline_subschemas = true;
        s.option_add_null_type = true;
    });
    let root = settings
        .into_generator()
        .into_root_schema_for::<BusinessCard>();
    let mut value = serde_json::to_value(root)?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("$schema");
    }
    Ok(value)
}

/// Kartvizit çıkarım ajanı. Uygulama boyunca tek örnek paylaşılır.
pub struct CardAgent {
    pub(crate) client: reqwest::Client,
    config: AgentConfig,
    schema: Value,
    system_prompt: String,
}

impl CardAgent {
    pub fn new(config: AgentConfig) -> Result<Self, ConfigError> {
        let schema = business_card_schema()?;
        let system_prompt =
            SYSTEM_PROMPT_TEMPLATE.replace("{SCHEMA}", &serde_json::to_string_pretty(&schema)?);
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            client,
            config,
            schema,
            system_prompt,
        })
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Ön (ve varsa arka) yüz görselinden `BusinessCard` çıkarır.
    pub async fn extract(
        &self,
        images: &[CardImage],
    ) -> Result<BusinessCard, AgentError> {
        let raw = match self.config.api_format {
            ApiFormat::OpenAi => self.call_openai(images).await?,
            ApiFormat::Anthropic => self.call_anthropic(images).await?,
        };
        parse_business_card(&raw)
    }

    async fn call_openai(
        &self,
        images: &[CardImage],
    ) -> Result<String, AgentError> {
        let user_text = if images.len() > 1 { USER_PROMPT_MANY } else { USER_PROMPT_ONE };

        let mut content = vec![json!({ "type": "text", "text": user_text })];
        for img in images {
            content.push(json!({
                "type": "image_url",
                "image_url": { "url": img.data_url(), "detail": "high" }
            }));
        }

        let mut body = json!({
            "model": self.config.model,
            "temperature": 0,
            "messages": [
                { "role": "system", "content": self.system_prompt },
                { "role": "user", "content": content }
            ]
        });

        let response_format = match self.config.response_format {
            ResponseFormat::JsonSchema => Some(json!({
                "type": "json_schema",
                "json_schema": { "name": SCHEMA_NAME, "schema": self.schema, "strict": false }
            })),
            ResponseFormat::JsonObject => Some(json!({ "type": "json_object" })),
            ResponseFormat::None => None,
        };
        if let (Some(rf), Some(obj)) = (response_format, body.as_object_mut()) {
            obj.insert("response_format".to_owned(), rf);
        }

        let url = format!("{}/chat/completions", self.config.base_url);
        let value = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .bearer_auth(&self.config.api_key)
                    .json(&body)
            })
            .await?;

        let content = value
            .pointer("/choices/0/message/content")
            .ok_or_else(|| AgentError::InvalidResponse("choices[0].message.content yok".into()))?;

        match content {
            Value::String(s) => Ok(s.clone()),
            // Bazı sağlayıcılar içeriği parça dizisi olarak döndürür.
            Value::Array(parts) => Ok(parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")),
            Value::Null => {
                let refusal = value
                    .pointer("/choices/0/message/refusal")
                    .and_then(Value::as_str)
                    .unwrap_or("içerik boş");
                Err(AgentError::InvalidResponse(format!("model yanıt vermedi: {refusal}")))
            }
            other => Err(AgentError::InvalidResponse(format!(
                "beklenmeyen content tipi: {other}"
            ))),
        }
    }

    async fn call_anthropic(
        &self,
        images: &[CardImage],
    ) -> Result<String, AgentError> {
        let user_text = if images.len() > 1 { USER_PROMPT_MANY } else { USER_PROMPT_ONE };

        let mut content = Vec::new();
        for img in images {
            content.push(json!({
                "type": "image",
                "source": { "type": "base64", "media_type": img.kind.mime(), "data": img.base64() }
            }));
        }
        content.push(json!({ "type": "text", "text": user_text }));

        let body = json!({
            "model": self.config.model,
            "max_tokens": 2048,
            "temperature": 0,
            "system": self.system_prompt,
            "messages": [ { "role": "user", "content": content } ]
        });

        let url = format!("{}/messages", self.config.base_url);
        let value = self
            .send_with_retry(|| {
                self.client
                    .post(&url)
                    .header("x-api-key", &self.config.api_key)
                    .header("anthropic-version", "2023-06-01")
                    .json(&body)
            })
            .await?;

        let blocks = value
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| AgentError::InvalidResponse("content dizisi yok".into()))?;
        let text: String = blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        if text.trim().is_empty() {
            return Err(AgentError::InvalidResponse("model boş metin döndürdü".into()));
        }
        Ok(text)
    }
}

impl CardAgent {
    /// İsteği gönderir; 429/5xx veya bağlantı/zaman aşımı hatalarında
    /// üstel geri çekilmeyle (1s, 2s, 4s, ... en fazla 30s) yeniden dener.
    pub(crate) async fn send_with_retry<F>(&self, make_request: F) -> Result<Value, AgentError>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        let mut attempt: u32 = 0;
        loop {
            let result = match make_request().send().await {
                Ok(resp) => read_json(resp).await,
                Err(e) => Err(AgentError::Http(e)),
            };

            match result {
                Err(err) if err.is_retryable() && attempt < self.config.max_retries => {
                    let delay = backoff_delay(attempt, err.retry_after());
                    attempt += 1;
                    tracing::warn!(
                        attempt,
                        max = self.config.max_retries,
                        wait_ms = delay.as_millis() as u64,
                        error = %err,
                        "LLM geçici hata verdi, yeniden denenecek"
                    );
                    tokio::time::sleep(delay).await;
                }
                other => return other,
            }
        }
    }
}

/// Bekleme süresi: sağlayıcı `Retry-After` verdiyse onu, yoksa 2^attempt saniye
/// (+ küçük bir sapma) kullanır; her durumda 30 saniyeyle sınırlıdır.
fn backoff_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    const MAX: Duration = Duration::from_secs(30);
    let base = retry_after.unwrap_or_else(|| {
        let secs = 1u64 << attempt.min(5);
        // Aynı anda gelen isteklerin aynı saniyede tekrar denememesi için sapma.
        let jitter_ms = u64::from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_millis())
                .unwrap_or(0)
                % 500,
        );
        Duration::from_secs(secs) + Duration::from_millis(jitter_ms)
    });
    base.min(MAX)
}

/// HTTP yanıtını okur; 2xx değilse gövdeyle birlikte hata döner.
async fn read_json(resp: reqwest::Response) -> Result<Value, AgentError> {
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let text = resp.text().await?;
    if !status.is_success() {
        return Err(AgentError::Upstream {
            status: status.as_u16(),
            body: truncate(&text, 2000),
            retry_after,
        });
    }
    serde_json::from_str(&text)
        .map_err(|e| AgentError::InvalidResponse(format!("yanıt JSON değil: {e}")))
}

pub(crate) fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_owned(),
    }
}

/// Model metnini `BusinessCard`'a çevirir. Kurallara rağmen kod bloğu veya
/// ek metin dönerse, ilk `{` ile son `}` arasını almayı dener.
pub fn parse_business_card(raw: &str) -> Result<BusinessCard, AgentError> {
    let trimmed = raw.trim();
    let candidate = match (trimmed.find('{'), trimmed.rfind('}')) {
        (Some(start), Some(end)) if start < end => &trimmed[start..=end],
        _ => {
            return Err(AgentError::SchemaValidation(format!(
                "yanıtta JSON nesnesi bulunamadı: {}",
                truncate(trimmed, 300)
            )))
        }
    };

    let card: BusinessCard = serde_json::from_str(candidate)
        .map_err(|e| AgentError::SchemaValidation(e.to_string()))?;
    Ok(card.normalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_cikti_anahtari_gizler() {
        let cfg = AgentConfig {
            api_key: "GIZLI-ANAHTAR-123".into(),
            base_url: "https://example.com".into(),
            model: "m".into(),
            api_format: ApiFormat::OpenAi,
            response_format: ResponseFormat::JsonObject,
            timeout: Duration::from_secs(1),
            max_retries: 0,
        };
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("GIZLI"), "{shown}");
        assert!(shown.contains("***"));
    }

    #[test]
    fn parses_plain_json() -> Result<(), AgentError> {
        let raw = r#"{"full_name":"Ada Lovelace","job_title":null,"company":"","phones":[{"type":"mobile","number":" +90 555 000 00 00 "}],"emails":["ada@example.com","ADA@example.com"],"website":null,"address":null,"social_links":[],"raw_notes":null}"#;
        let card = parse_business_card(raw)?;
        assert_eq!(card.full_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(card.company, None);
        assert_eq!(card.phones.len(), 1);
        assert_eq!(card.phones[0].number, "+90 555 000 00 00");
        assert_eq!(card.emails, vec!["ada@example.com".to_owned()]);
        Ok(())
    }

    #[test]
    fn strips_markdown_fences() -> Result<(), AgentError> {
        let raw = "```json\n{\"full_name\":\"X\"}\n```";
        let card = parse_business_card(raw)?;
        assert_eq!(card.full_name.as_deref(), Some("X"));
        assert!(card.phones.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_non_json() {
        assert!(parse_business_card("sorry, I can't").is_err());
    }

    #[test]
    fn sniffs_formats() {
        assert_eq!(ImageKind::sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(ImageKind::Jpeg));
        assert_eq!(ImageKind::sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageKind::Webp));
        assert_eq!(ImageKind::sniff(b"GIF89a"), None);
    }

    #[test]
    fn rejects_bad_declared_mime() {
        let r = CardImage::validate("image", Some("image/gif"), vec![0xFF, 0xD8, 0xFF]);
        assert!(matches!(r, Err(AgentError::UnsupportedMediaType(_))));
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert!(backoff_delay(0, None) >= Duration::from_secs(1));
        assert!(backoff_delay(2, None) >= Duration::from_secs(4));
        assert_eq!(backoff_delay(9, None), Duration::from_secs(30));
        assert_eq!(
            backoff_delay(0, Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn schema_is_generated() -> Result<(), serde_json::Error> {
        let schema = business_card_schema()?;
        assert!(schema.pointer("/properties/phones/items/properties/type").is_some());
        assert!(schema.get("$schema").is_none());
        Ok(())
    }
}
