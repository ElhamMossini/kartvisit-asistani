//! "Kaydettikten sonra yapay zeka ile zenginleştir" kutusu.
//!
//! CRM'in kendi web arayüzü (enrich-account-*.js ve api-*.js
//! dosyaları, 2026-12-11 okundu) hesap kaydedildikten sonra şunu yapıyor; biz de aynısını yapıyoruz:
//!
//!   1. Hesabı oku (`GET /crm/accounts/{id}`). Ne açıklama ne alan adı varsa → atla.
//!   2. Açıklama yoksa: alan adından açıklama yazdır
//!      `POST {AI}/iam/accounts/extract-domain-information  {"content": "<alan adı>"}`
//!      ve hesaba kaydet (`PATCH /crm/accounts/{id}  {"description": ...}`).
//!   3. Şirketi analiz ettir (CRM'in "company-analyzer" yardımcısı):
//!      `POST {AI}/crm/accounts/analyze-customer  {"content": "<hesap id>"}`
//!      → `{industry[], sector_focus[], is_startup, target_markets[], services[]}`
//!   4. Sadece boş olan profil alanlarını doldurup kaydet:
//!      `PATCH /crm/accounts/{id}  {"company_profile": {..., enriched_at, enriched_by}}`
//!
//! {AI} = .env'deki CRM_AI_URL (CRM arayüzünün config.json'undaki AI_API_URL). Arayüz bu servise
//! de aynı kullanıcı anahtarıyla (Bearer) gidiyor, bu yüzden CRM_API_KEY kullanılır.
//!
//! Zenginleştirme hesap oluşturmayı ASLA engellemez: tarayıcı bunu hesap oluştuktan sonra ayrıca çağırır.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

use crate::crm::{error_chain, error_message, unix_now, CrmClient};

/// Arayüzdeki sabitlerle aynı (profilin "kim doldurdu" bilgisi).
const HELPER: &str = "crm/accounts/analyze-customer";
const MODEL: &str = "company-analyzer";
const EXTRACT_PATH: &str = "/iam/accounts/extract-domain-information";
const PROFILE_FIELDS: [&str; 5] = ["industry", "sector_focus", "is_startup", "target_markets", "services"];
/// Yapay zeka adımları yavaş olabilir (siteyi okuyup analiz ediyor).
const AI_TIMEOUT: Duration = Duration::from_secs(120);
const RW_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize)]
pub struct EnrichRequest {
    /// CRM'deki hesabın id'si (az önce oluşturulan).
    pub id: String,
    /// Formdan: hesap okunamazsa yedek olarak kullanılır.
    #[serde(default)]
    pub domain_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct EnrichResponse {
    /// "done" | "skipped" | "failed"
    pub status: &'static str,
    /// "credit" | "permission" | "no-input" | "insufficient-data" | "unreachable" | "validation" | "unknown" ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// Kullanıcıya gösterilecek Türkçe açıklama.
    pub message: String,
    /// Bulunan profil (sektör, hizmetler...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<Value>,
    /// Alan adından yazılıp hesaba eklenen açıklama (varsa).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_added: Option<String>,
    /// Profil CRM'e kaydedildi mi?
    pub saved: bool,
    /// Doldurulan alanlar (daha önce boş olanlar).
    pub filled: Vec<&'static str>,
}

impl EnrichResponse {
    fn skipped(reason: &'static str, message: impl Into<String>) -> Self {
        Self { status: "skipped", reason: Some(reason), message: message.into(), ..Default::default() }
    }
    fn failed(err: ApiErr) -> Self {
        Self { status: "failed", reason: Some(err.kind()), message: err.turkish(), ..Default::default() }
    }
}

/// CRM'den dönen hata.
#[derive(Debug)]
struct ApiErr {
    /// 0 = hiç cevap gelmedi (ağ / zaman aşımı).
    status: u16,
    message: String,
    step: &'static str,
}

impl ApiErr {
    /// Arayüzdeki sınıflandırmanın aynısı.
    fn kind(&self) -> &'static str {
        let m = self.message.to_lowercase();
        if m.contains("insufficient credit") || m.contains("insufficient fund") || m.contains("insufficient balance") || self.status == 402 {
            "credit"
        } else if self.status == 424 {
            "unreachable"
        } else if self.status == 422 {
            "validation"
        } else if self.status == 401 || self.status == 403 {
            "permission"
        } else if self.status == 0 {
            "network"
        } else {
            "unknown"
        }
    }
    fn turkish(&self) -> String {
        let why = match self.kind() {
            "credit" => "CRM hesabınızda yapay zeka kredisi yok. Kredi ekledikten sonra hesapta \"Enrich with AI\"a basabilirsiniz.".to_owned(),
            "unreachable" => "Şirketin web sitesine ulaşılamadı.".to_owned(),
            "validation" => "CRM gönderilen bilgiyi kabul etmedi (422).".to_owned(),
            "permission" => "Anahtarınızın bu işleme yetkisi yok (401/403).".to_owned(),
            "network" => "CRM'e ulaşılamadı veya zamanında cevap gelmedi.".to_owned(),
            _ => format!("CRM hata döndürdü (HTTP {}).", self.status),
        };
        format!("Zenginleştirme yapılamadı ({}): {why} Ayrıntı: {}", self.step, self.message)
    }
}

impl CrmClient {
    /// Hesabı yapay zeka ile zenginleştirir. Hiçbir zaman panik/hata fırlatmaz; sonucu JSON olarak döner.
    pub async fn enrich_account(&self, req: EnrichRequest) -> EnrichResponse {
        let Some(key) = self.key() else {
            return EnrichResponse::skipped("not-configured", "CRM anahtarı ayarlı değil (.env: CRM_API_KEY).");
        };
        if self.ai_base_url.is_empty() {
            return EnrichResponse::skipped(
                "not-configured",
                "Zenginleştirme servisinin adresi ayarlı değil (.env: CRM_AI_URL). Hesap oluşturuldu.",
            );
        }
        let id = req.id.trim();
        // id sadece adres içinde kullanılır: harf, rakam ve tire dışında bir şey kabul etme.
        if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return EnrichResponse::skipped("validation", "Geçersiz hesap id'si.");
        }
        let started = Instant::now();

        // 1) Hesabı oku (açıklama, alan adı ve varsa mevcut profil).
        let account = match self.get_account(key, id).await {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!(status = e.status, "zenginleştirme: hesap okunamadı, formdaki bilgiler kullanılacak: {}", e.message);
                None
            }
        };
        let text = |field: &str, fallback: &Option<String>| -> String {
            account
                .as_ref()
                .and_then(|a| a[field].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| fallback.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
                .unwrap_or_default()
        };
        let description = text("description", &req.description);
        let domain = text("domain_name", &req.domain_name);
        let old_profile = account.as_ref().map(|a| a["company_profile"].clone()).filter(|p| p.is_object());

        if description.is_empty() && domain.is_empty() {
            return EnrichResponse::skipped(
                "no-input",
                "Zenginleştirme atlandı: hesapta ne açıklama ne alan adı var. Alan adı veya açıklama ekleyip CRM'de \"Enrich with AI\"a basabilirsiniz.",
            );
        }

        // 2) Açıklama yoksa alan adından yazdır ve hesaba kaydet.
        let mut description_added = None;
        if description.is_empty() {
            match self.ai_post(key, EXTRACT_PATH, &json!({ "content": domain }), "siteden açıklama").await {
                Ok(v) => {
                    let data = if v["data"].is_object() { &v["data"] } else { &v };
                    let d = data["description"].as_str().map(str::trim).unwrap_or_default().to_owned();
                    if d.is_empty() {
                        return EnrichResponse::skipped("insufficient-data", "Zenginleştirme atlandı: şirketin web sitesinden açıklama çıkarılamadı.");
                    }
                    if let Err(e) = self.patch_account(key, id, &json!({ "description": d }), "açıklamayı kaydetme").await {
                        return EnrichResponse::failed(e);
                    }
                    description_added = Some(d);
                }
                // Arayüz de bu üç durumda "atlandı" der (site yok / okunamadı).
                Err(e) if matches!(e.kind(), "unreachable" | "validation") => {
                    return EnrichResponse::skipped(
                        "no-input",
                        format!("Zenginleştirme atlandı: {domain} sitesinden bilgi okunamadı. ({})", e.message),
                    );
                }
                Err(e) => return EnrichResponse::failed(e),
            }
        }

        // 3) Şirket analizi.
        let raw = match self.ai_post(key, &format!("/{HELPER}"), &json!({ "content": id }), "şirket analizi").await {
            Ok(v) => v,
            Err(e) => {
                let mut r = EnrichResponse::failed(e);
                r.description_added = description_added;
                return r;
            }
        };
        let Some(found) = normalize_profile(&raw) else {
            tracing::warn!(cevap = %short(&raw), "zenginleştirme: analizde sektör bilgisi yok");
            return EnrichResponse {
                description_added,
                ..EnrichResponse::skipped("insufficient-data", "Yapay zeka bu şirket için sektör bilgisi bulamadı; profil değiştirilmedi.")
            };
        };

        // 4) Sadece boş alanları doldur, sonra kaydet.
        let old = old_profile.as_ref().and_then(normalize_profile_lenient);
        let mut merged = old.clone().unwrap_or_else(empty_profile);
        let mut filled = Vec::new();
        for f in PROFILE_FIELDS {
            let new = &found[f];
            let before = &merged[f];
            if is_empty(new) || same(before, new) || !is_empty(before) {
                continue;
            }
            merged[f] = new.clone();
            filled.push(f);
        }
        merged["enriched_at"] = json!(iso_now());
        merged["enriched_by"] = json!({ "helper": HELPER, "model": MODEL });

        let saved = match self.patch_account(key, id, &json!({ "company_profile": merged }), "profili kaydetme").await {
            Ok(v) => {
                let data = if v["data"].is_object() { &v["data"] } else { &v };
                if !data["company_profile"].is_null() {
                    true
                } else {
                    // PATCH cevabında yok: hesabı tekrar okuyup gerçekten kaydedilmiş mi bak.
                    let keys: Vec<String> = data.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
                    let again = self.get_account(key, id).await.ok();
                    let stored = again.as_ref().is_some_and(|a| !a["company_profile"].is_null());
                    tracing::warn!(
                        patch_cevabinda_alan_var = data.get("company_profile").is_some(),
                        okumada_alan_var = again.as_ref().is_some_and(|a| a.get("company_profile").is_some()),
                        stored,
                        alanlar = ?keys,
                        "zenginleştirme: company_profile PATCH cevabında yok, hesap tekrar okundu"
                    );
                    stored
                }
            }
            Err(e) => {
                let mut r = EnrichResponse::failed(e);
                r.profile = Some(found);
                r.description_added = description_added;
                return r;
            }
        };
        tracing::info!(ms = started.elapsed().as_millis() as u64, saved, filled = ?filled, "zenginleştirme bitti");

        let message = if !saved {
            "Yapay zeka şirketi analiz etti (aşağıda), ama CRM bu profili hesaba KAYDETMEDİ: \
             hesap bilgilerinde \"company_profile\" alanı tutulmuyor. (CRM'in kendi ekranı da bu durumda \
             profili sadece ekranda gösteriyor.) Açıklama ve etiketler etkilenmedi."
                .to_owned()
        } else if filled.is_empty() {
            "Profil zaten doluydu; değiştirilmedi.".to_owned()
        } else {
            "Hesap yapay zeka ile zenginleştirildi.".to_owned()
        };
        EnrichResponse { status: "done", reason: None, message, profile: Some(found), description_added, saved, filled }
    }

    async fn get_account(&self, key: &str, id: &str) -> Result<Value, ApiErr> {
        let url = format!("{}/crm/accounts/{id}", self.base_url());
        let r = self.http().get(&url).bearer_auth(key).header("Accept", "application/json").timeout(RW_TIMEOUT).send().await;
        let v = read(r, "hesabı okuma").await?;
        Ok(if v["data"].is_object() { v["data"].clone() } else { v })
    }

    async fn patch_account(&self, key: &str, id: &str, body: &Value, step: &'static str) -> Result<Value, ApiErr> {
        let url = format!("{}/crm/accounts/{id}", self.base_url());
        let t = Instant::now();
        let r = self.http().patch(&url).bearer_auth(key).header("Accept", "application/json").json(body).timeout(RW_TIMEOUT).send().await;
        let out = read(r, step).await;
        tracing::info!(ms = t.elapsed().as_millis() as u64, ok = out.is_ok(), "adım: zenginleştirme / {step} (PATCH)");
        out
    }

    /// CRM yapay zeka servisine POST. Anahtar 401/403 alırsa (varsa) LLM_API_KEY ile bir kez daha dener.
    async fn ai_post(&self, key: &str, path: &str, body: &Value, step: &'static str) -> Result<Value, ApiErr> {
        let url = format!("{}{path}", self.ai_base_url);
        let send = |k: String| {
            let req = self.http().post(&url).bearer_auth(k).header("Accept", "application/json").json(body).timeout(AI_TIMEOUT);
            async move { read(req.send().await, step).await }
        };
        let t = Instant::now();
        let mut out = send(key.to_owned()).await;
        if let (Err(e), Some(alt)) = (&out, &self.ai_alt_key) {
            if e.status == 401 || e.status == 403 {
                tracing::warn!("zenginleştirme: CRM_API_KEY reddedildi ({}), LLM_API_KEY deneniyor", e.status);
                out = send(alt.clone()).await;
            }
        }
        tracing::info!(url = %url, ms = t.elapsed().as_millis() as u64, ok = out.is_ok(), "adım: zenginleştirme / {step}");
        out
    }
}

/// Cevabı okur: 2xx → JSON, değilse ApiErr (CRM'in mesajıyla).
async fn read(r: Result<reqwest::Response, reqwest::Error>, step: &'static str) -> Result<Value, ApiErr> {
    let resp = r.map_err(|e| ApiErr {
        status: 0,
        message: if e.is_timeout() { "zaman aşımı".into() } else { error_chain(&e) },
        step,
    })?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        // Arayüz önce "helper" alanındaki mesaja bakıyor (kredi hatası orada).
        let j: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let helper = j["helper"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        return Err(ApiErr { status, message: helper.unwrap_or_else(|| error_message(&text)), step });
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

fn empty_profile() -> Value {
    json!({ "industry": [], "sector_focus": [], "is_startup": null, "target_markets": [], "services": [] })
}

/// Liste: boşlukları kırp, boşları ve tekrarları (büyük/küçük harf fark etmeden) at.
fn str_list(v: &Value) -> Value {
    let items: Vec<&Value> = match v {
        Value::Array(a) => a.iter().collect(),
        Value::String(_) => vec![v],
        _ => vec![],
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for s in items.into_iter().filter_map(Value::as_str) {
        let t = s.trim();
        if !t.is_empty() && seen.insert(t.to_lowercase()) {
            out.push(json!(t));
        }
    }
    Value::Array(out)
}

fn yes_no(v: &Value) -> Value {
    match v {
        Value::Bool(b) => json!(b),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "yes" | "true" | "y" | "1" | "evet" => json!(true),
            "no" | "false" | "n" | "0" | "hayır" => json!(false),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

/// Analiz cevabını bulur: doğrudan, `data` içinde ya da JSON metni olarak gelebilir.
fn unwrap_profile(v: &Value) -> Option<Map<String, Value>> {
    match v {
        Value::String(s) => {
            // Model cevabı ```json ... ``` içinde metin olarak gelirse.
            let s = s.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
            serde_json::from_str::<Value>(s).ok().and_then(|j| if j.is_string() { None } else { unwrap_profile(&j) })
        }
        Value::Object(o) => {
            if o.contains_key("industry") || o.contains_key("sector_focus") {
                return Some(o.clone());
            }
            for k in ["data", "result", "output", "content", "response"] {
                if let Some(inner) = o.get(k).and_then(unwrap_profile) {
                    return Some(inner);
                }
            }
            None
        }
        _ => None,
    }
}

fn build_profile(o: &Map<String, Value>) -> Value {
    let g = |k: &str| o.get(k).cloned().unwrap_or(Value::Null);
    json!({
        "industry": str_list(&g("industry")),
        "sector_focus": str_list(&g("sector_focus")),
        "is_startup": yes_no(&g("is_startup")),
        "target_markets": str_list(&g("target_markets")),
        "services": str_list(&g("services")),
    })
}

/// Arayüzdeki `h()`: sektör ve odak alanı ikisi de boşsa `None`.
pub fn normalize_profile(v: &Value) -> Option<Value> {
    let p = build_profile(&unwrap_profile(v)?);
    if is_empty(&p["industry"]) && is_empty(&p["sector_focus"]) {
        None
    } else {
        Some(p)
    }
}

/// Mevcut profil için: alanlar boş da olsa olduğu gibi al.
fn normalize_profile_lenient(v: &Value) -> Option<Value> {
    v.as_object().map(build_profile)
}

fn is_empty(v: &Value) -> bool {
    v.is_null() || v.as_array().is_some_and(Vec::is_empty)
}

fn same(a: &Value, b: &Value) -> bool {
    match (a.as_array(), b.as_array()) {
        (Some(x), Some(y)) => {
            let lower = |v: &Vec<Value>| v.iter().filter_map(Value::as_str).map(str::to_lowercase).collect::<std::collections::HashSet<_>>();
            x.len() == y.len() && lower(x) == lower(y)
        }
        _ => a == b,
    }
}

fn short(v: &Value) -> String {
    v.to_string().chars().take(300).collect()
}

/// Şu an, "2026-12-11T12:00:00.000Z" biçiminde (JavaScript'in toISOString'i gibi).
fn iso_now() -> String {
    let t = unix_now();
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Gün sayısı → tarih (Howard Hinnant'ın civil_from_days algoritması)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profil_normallestirme() {
        let v = json!({ "data": { "industry": ["Hospitality", " hospitality ", ""], "sector_focus": "Hotels", "is_startup": "no", "services": ["Rooms"] } });
        let p = normalize_profile(&v).unwrap();
        assert_eq!(p["industry"], json!(["Hospitality"]));
        assert_eq!(p["sector_focus"], json!(["Hotels"]));
        assert_eq!(p["is_startup"], json!(false));
        assert_eq!(p["target_markets"], json!([]));
        assert!(normalize_profile(&json!({ "industry": [], "sector_focus": [] })).is_none());
        let s = json!({ "data": "```json\n{\"industry\":[\"IT\"]}\n```" });
        assert_eq!(normalize_profile(&s).unwrap()["industry"], json!(["IT"]));
    }

    #[test]
    fn iso_tarih() {
        let s = iso_now();
        assert_eq!(s.len(), 24);
        assert!(s.starts_with("20") && s.ends_with(".000Z"));
    }
}
