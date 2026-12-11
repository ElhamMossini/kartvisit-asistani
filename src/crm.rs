//! PlusClouds CRM bağlantısı: formdaki hesabı PlusClouds'ta gerçekten oluşturur.
//!
//! Akış (tarayıcı → bizim sunucu → PlusClouds):
//!   1. Kullanıcı sayfada "CRM'e gönder"e basar ve onaylar.
//!   2. Tarayıcı bizim sunucuya `POST /api/crm/create` isteği atar (JSON).
//!   3. Bu dosyadaki kod, .env'deki PLUSCLOUDS_API_KEY ile PlusClouds'a
//!      `POST /leo/crm/accounts` isteği atar.
//!   4. PlusClouds'un cevabı (yeni hesabın id'si ya da hata mesajı) tarayıcıya geri döner.
//!
//! Anahtar (token) sadece sunucuda durur; tarayıcıya hiç gitmez ve log'a hiç yazılmaz.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// PlusClouds API'sinin varsayılan adresi (.env'de PLUSCLOUDS_BASE_URL ile değiştirilebilir).
const DEFAULT_BASE_URL: &str = "https://apiv4.plusclouds.com";

/// Hesap türü id'leri (GET /iam/account-types ile bulundu, 2026-12-05).
/// Önce API'den güncel listeyi okumayı deneriz; okuyamazsak bunları kullanırız.
const CORPORATE_TYPE_ID: &str = "1d5db49b-6d5b-40ab-b496-8578faca5a40";
const INDIVIDUAL_TYPE_ID: &str = "9984a2c9-6496-4a80-bb97-df2e9c18a19d";

// ---------------------------------------------------------------------------
// 1) Ayarlar: .env dosyasından okunur
// ---------------------------------------------------------------------------

/// PlusClouds bağlantı ayarları.
pub struct CrmClient {
    /// .env'deki PLUSCLOUDS_API_KEY. Yoksa `None` (buton anlaşılır bir mesaj gösterir).
    api_key: Option<String>,
    /// API'nin taban adresi.
    base_url: String,
    /// HTTP istemcisi (reqwest). Bir kez oluşturulur, her istekte tekrar kullanılır
    /// (bağlantı açık tutulur; ikinci istekten itibaren TLS el sıkışması tekrar yapılmaz).
    http: reqwest::Client,
    /// Hesap türü id'leri (kurumsal, bireysel): ilk başarılı okumadan sonra hafızada tutulur.
    type_cache: std::sync::Mutex<Option<(String, String)>>,
    /// POST bekleme süresi (.env: PLUSCLOUDS_TIMEOUT_SECS, varsayılan 60).
    post_timeout: Duration,
    /// Son tam hesap listesi (zaman, hesaplar): 2 dakika geçerli.
    list_cache: std::sync::Mutex<Option<(Instant, Vec<Value>)>>,
    /// PlusClouds'un yapay zeka servisi (zenginleştirme için). PlusClouds web arayüzünün
    /// config.json'undaki AI_API_URL ile aynı. .env: PLUSCLOUDS_AI_URL.
    pub(crate) ai_base_url: String,
    /// Yedek anahtar: zenginleştirme PLUSCLOUDS_API_KEY ile 401/403 alırsa PC_LLM_API_KEY denenir.
    pub(crate) ai_alt_key: Option<String>,
}

/// PlusClouds yapay zeka servisinin varsayılan adresi (web arayüzünün config.json'undan, 2026-12-11).
const DEFAULT_AI_URL: &str = "https://ai2.plusclouds.com";

/// Bağlantı kurma süresi sınırı.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Hesap oluşturma (POST) için varsayılan bekleme süresi: PlusClouds bazen yavaş, özellikle ilk istekte.
const POST_TIMEOUT_SECS: u64 = 60;
/// Okuma (GET) istekleri için bekleme süresi. GET'ler zaman aşımında bir kez tekrar denenir.
const GET_TIMEOUT: Duration = Duration::from_secs(15);

impl CrmClient {
    /// Ayarları ortam değişkenlerinden (.env) okur.
    pub fn from_env() -> Result<Self, reqwest::Error> {
        let api_key = std::env::var("PLUSCLOUDS_API_KEY")
            .ok()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty());
        let base_url = std::env::var("PLUSCLOUDS_BASE_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let post_timeout = Duration::from_secs(
            std::env::var("PLUSCLOUDS_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|&n: &u64| (5..=300).contains(&n))
                .unwrap_or(POST_TIMEOUT_SECS),
        );
        let http = reqwest::Client::builder()
            .user_agent(concat!("kartvizit-agent/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(post_timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()?;
        let ai_base_url = std::env::var("PLUSCLOUDS_AI_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_AI_URL.to_owned())
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let ai_alt_key = std::env::var("PC_LLM_API_KEY")
            .ok()
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty() && Some(k) != api_key.as_ref());
        Ok(Self {
            api_key,
            base_url,
            http,
            type_cache: std::sync::Mutex::new(None),
            post_timeout,
            list_cache: std::sync::Mutex::new(None),
            ai_base_url,
            ai_alt_key,
        })
    }

    /// Sunucu açılırken bir kez çağrılır: hesap türlerini okur ve PlusClouds bağlantısını ısıtır.
    /// Böylece kullanıcının ilk "CRM'e gönder"i soğuk bağlantı yüzünden yavaşlamaz.
    pub async fn warm_up(&self) {
        let Some(key) = self.api_key.as_deref() else { return };
        let t = Instant::now();
        let _ = self.account_type_id(key, false).await;
        tracing::info!(ms = t.elapsed().as_millis() as u64, "PlusClouds bağlantısı hazırlandı");
    }

    pub(crate) fn key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }
    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }
    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Anahtar .env'de var mı? (Açılışta log'a sadece "var/yok" yazmak için; anahtarın kendisi asla yazılmaz.)
    pub fn is_configured(&self) -> bool {
        self.api_key.is_some()
    }
}


/// Hesap listesinin okunduğu adresler, denenme sırasıyla. `accounts-perspective`,
/// PlusClouds web arayüzünün Müşteriler sayfasında kullandığı liste (hesap adlarını da içerir).
const ACCOUNT_LIST_PATHS: &[&str] = &["/crm/accounts-perspective", "/crm/accounts"];
/// En fazla bu kadar sayfa okunur (sayfa başı 100 hesapsa 6000 hesap).
const MAX_PAGES: u32 = 60;
/// Tarama için toplam süre sınırı.
const SCAN_BUDGET: Duration = Duration::from_secs(25);
/// Tam liste bu kadar süre hafızada tutulur.
const LIST_CACHE_TTL: Duration = Duration::from_secs(120);

/// Okunan hesaplar. `complete = false`: hepsine bakılamadı (sonuca tam güvenilmez).
pub struct AccountList {
    pub items: Vec<Value>,
    pub complete: bool,
}

/// Tek bir sayfanın içeriği.
struct Page {
    items: Vec<Value>,
    /// Cevapta yazıyorsa son sayfa numarası (`meta.last_page` veya `last_page`).
    last_page: Option<u32>,
}

/// Sayfaları paralel istemek için hafif istemci.
struct PageFetcher {
    http: reqwest::Client,
    base_url: String,
}

impl PageFetcher {
    /// Tek sayfa okur; zaman aşımında bir kez tekrar dener (GET güvenle tekrarlanabilir).
    async fn get_page(&self, key: &str, path: &str, search: Option<&str>, page: u32) -> Result<Page, String> {
        let url = format!("{}{}", self.base_url, path);
        let page_s = page.to_string();
        let mut query: Vec<(&str, &str)> = vec![("paginate", "true"), ("page", &page_s), ("per_page", "100"), ("perPage", "100"), ("limit", "100")];
        if let Some(s) = search.filter(|s| !s.trim().is_empty()) {
            query.push(("search", s));
            // PlusClouds'un kendi hesap seçicisi `?name=` ile arıyor (cloud.plusclouds.com JS, 2026-12-11).
            query.push(("name", s));
        }
        let mut last_err = String::new();
        for attempt in 1..=2 {
            let t = Instant::now();
            let resp = self
                .http
                .get(&url)
                .timeout(GET_TIMEOUT)
                .bearer_auth(key)
                .header("Accept", "application/json")
                .query(&query)
                .send()
                .await;
            tracing::debug!(path, page, ms = t.elapsed().as_millis() as u64, attempt, "hesap listesi sayfası (GET)");
            match resp {
                Ok(r) if r.status().is_success() => {
                    let json: Value = r.json().await.unwrap_or(Value::Null);
                    let items = json["data"].as_array().or_else(|| json.as_array()).cloned().unwrap_or_default();
                    let last_page = json["meta"]["last_page"]
                        .as_u64()
                        .or_else(|| json["last_page"].as_u64())
                        .or_else(|| json["data"]["last_page"].as_u64())
                        .map(|n| n as u32);
                    return Ok(Page { items, last_page });
                }
                Ok(r) => return Err(format!("PlusClouds HTTP {} döndü", r.status().as_u16())),
                Err(e) if e.is_timeout() && attempt == 1 => last_err = "zaman aşımı".into(),
                Err(e) => return Err(if e.is_timeout() { "zaman aşımı".into() } else { format!("PlusClouds'a bağlanılamadı: {e}") }),
            }
        }
        Err(last_err)
    }
}

/// Listedeki bir hesabın adı. Liste türüne göre alan adı değişebiliyor.
pub fn account_name(acc: &Value) -> Option<&str> {
    ["name", "account_name", "title", "company_name", "display_name", "legal_name"]
        .iter()
        .find_map(|k| acc[*k].as_str())
        .or_else(|| acc["account"]["name"].as_str())
        .or_else(|| acc["iam_account"]["name"].as_str())
        .filter(|n| !n.trim().is_empty())
}

/// Listedeki bir hesabın id'si.
fn account_id(acc: &Value) -> Option<String> {
    ["id", "uuid", "crm_account_id"].iter().find_map(|k| acc[*k].as_str()).map(str::to_owned)
}

/// Hesap aranan adla ilgili mi? (arama filtresinin çalışıp çalışmadığını anlamak için)
fn related(acc: &Value, name: &str) -> bool {
    let n = normalize(account_name(acc).unwrap_or_default());
    let w = normalize(name);
    if n.is_empty() || w.is_empty() {
        return false;
    }
    if n.contains(&w) || w.contains(&n) {
        return true;
    }
    // Adın kelimelerinden biri (en az 3 harf) geçiyorsa da ilgili say.
    name.split_whitespace().map(normalize).filter(|t| t.len() >= 3).any(|t| n.contains(&t))
}

// ---------------------------------------------------------------------------
// 2) Tarayıcıdan gelen istek ve tarayıcıya dönen cevap
// ---------------------------------------------------------------------------

/// Tarayıcının `POST /api/crm/create` ile gönderdiği JSON.
#[derive(Debug, Deserialize)]
pub struct CrmCreateRequest {
    /// Hesap adı (zorunlu).
    pub name: String,
    /// Formdaki hesap türü: "corporate" (Kurumsal) veya "individual" (Bireysel). Boşsa Kurumsal.
    #[serde(default)]
    pub account_type: Option<String>,
    /// "Beni başarı yöneticisi olarak ata" kutusu.
    #[serde(default)]
    pub assign_me_as_success_manager: bool,
    // --- Ek alanlar (DENEYSEL: PlusClouds'un POST'ta bunları kabul ettiği henüz doğrulanmadı) ---
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub phone_number: Option<String>,
    #[serde(default)]
    pub domain_name: Option<String>,
    /// `true` ise ek alanlar hiç gönderilmez, sadece temel alanlar gider.
    #[serde(default)]
    pub only_core: bool,
    /// Etiketler. PlusClouds'un kendi Create Account formu `"tags": ["a", "b"]` gönderiyor
    /// (kullanıcı tarayıcının Network sekmesinden doğruladı, 2026-12-07), bu yüzden temel alanlara dahil.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Etiketleri temizler: boşlukları kırpar, boşları ve tekrarları atar, en fazla 20 etiket, her biri en fazla 50 karakter.
pub fn clean_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
        let t: String = t.chars().take(50).collect();
        if t.is_empty() || out.iter().any(|o| o.to_lowercase() == t.to_lowercase()) {
            continue;
        }
        out.push(t);
        if out.len() == 20 {
            break;
        }
    }
    out
}

/// Başarılı olunca tarayıcıya dönen JSON.
#[derive(Debug, Serialize)]
pub struct CrmCreateResponse {
    /// PlusClouds'taki yeni hesabın id'si.
    pub id: Option<String>,
    /// PlusClouds'a gerçekten gönderilen alanlar.
    pub sent: Value,
    /// Ek alanlar hata verdiği için sadece temel alanlarla tekrar mı denendi?
    pub extras_dropped: bool,
    /// Kullanıcıya gösterilecek kısa not.
    pub note: String,
    /// PlusClouds'un bildirdiği oluşturulma zamanı. Eskiyse hesap aslında zaten vardı demektir.
    pub created_at: Option<String>,
    /// Güvenlik kontrolünden geçemediği için gönderilmeyen alanlar ve sebepleri.
    pub dropped: Vec<String>,
    /// `true`: PlusClouds yeni hesap açmadı, ZATEN VAR OLAN bir hesabı döndürdü
    /// (dönen id göndermeden önce listede vardı ya da oluşturulma tarihi 1 günden eski).
    pub existed: bool,
}

// ---------------------------------------------------------------------------
// 3) Hatalar: her biri anlaşılır Türkçe mesajla tarayıcıya döner
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum CrmError {
    /// .env'de PLUSCLOUDS_API_KEY yok.
    NotConfigured,
    /// Formdan gelen veri eksik (ör. hesap adı boş).
    BadRequest(String),
    /// PlusClouds'a hiç ulaşılamadı (internet yok, zaman aşımı...).
    Network(String),
    /// PlusClouds zamanında (PLUSCLOUDS_TIMEOUT_SECS) cevap vermedi ve hesap listesinde de görünmüyor.
    Timeout { extras_were_sent: bool },
    /// PlusClouds cevap verdi ama hata kodu döndü (401, 422, 500...).
    Upstream { status: u16, message: String, extras_were_sent: bool },
}

impl IntoResponse for CrmError {
    fn into_response(self) -> Response {
        let (status, code, message, extras) = match self {
            CrmError::NotConfigured => (
                StatusCode::SERVICE_UNAVAILABLE,
                "crm_not_configured",
                "PlusClouds anahtarı ayarlı değil. .env dosyasına PLUSCLOUDS_API_KEY=... satırını ekleyip \
                 sunucuyu yeniden başlatın (Ctrl+C, sonra cargo run --release)."
                    .to_owned(),
                false,
            ),
            CrmError::BadRequest(m) => (StatusCode::BAD_REQUEST, "bad_request", m, false),
            CrmError::Timeout { extras_were_sent } => (
                StatusCode::GATEWAY_TIMEOUT,
                "crm_timeout",
                if extras_were_sent {
                    "PlusClouds zamanında cevap vermedi ve hesap listesinde de görünmüyor (yine de oluşmuş olabilir). \
                     Ek alanlar (açıklama, telefon, alan adı) yavaşlatıyor olabilir: PlusClouds'ta Customers sayfasına \
                     bakın; hesap yoksa sadece ad ve türle tekrar deneyin."
                } else {
                    "PlusClouds zamanında cevap vermedi ve hesap listesinde de görünmüyor (yine de oluşmuş olabilir). \
                     Tekrar göndermeden önce PlusClouds'ta Customers sayfasına bakın."
                }
                .to_owned(),
                extras_were_sent,
            ),
            CrmError::Network(m) => (
                StatusCode::BAD_GATEWAY,
                "crm_unreachable",
                format!("PlusClouds'a bağlanılamadı: {m}"),
                false,
            ),
            CrmError::Upstream { status, message, extras_were_sent } => {
                let hint = match status {
                    401 => "Anahtar geçersiz veya süresi dolmuş (401). .env'deki PLUSCLOUDS_API_KEY değerini kontrol edin.",
                    403 => "Bu anahtarın hesap oluşturma yetkisi yok (403).",
                    404 => "Adres bulunamadı (404). PLUSCLOUDS_BASE_URL değerini kontrol edin.",
                    422 => "PlusClouds gönderilen bilgileri kabul etmedi (422).",
                    429 => "Çok fazla istek (429). Biraz bekleyip tekrar deneyin.",
                    s if s >= 500 => "PlusClouds tarafında hata oluştu.",
                    _ => "PlusClouds hata döndürdü.",
                };
                (
                    StatusCode::BAD_GATEWAY,
                    "crm_error",
                    format!("{hint} (HTTP {status}: {message})"),
                    extras_were_sent,
                )
            }
        };
        tracing::warn!(code, "CRM isteği başarısız: {message}");
        // `extras_were_sent`: tarayıcı buna bakıp "Sadece temel alanlarla tekrar dene" butonu gösterir.
        let body = json!({ "error": code, "message": message, "extras_were_sent": extras });
        (status, Json(body)).into_response()
    }
}

// ---------------------------------------------------------------------------
// 4) Asıl iş: PlusClouds'ta hesap oluşturma
// ---------------------------------------------------------------------------

impl CrmClient {
    /// Formdaki hesabı PlusClouds'ta oluşturur.
    pub async fn create_account(&self, req: CrmCreateRequest) -> Result<CrmCreateResponse, CrmError> {
        // a) Anahtar yoksa hiç denemeyiz.
        let key = self.api_key.as_deref().ok_or(CrmError::NotConfigured)?;

        // b) Hesap adı zorunlu.
        let name = req.name.trim().to_owned();
        if name.is_empty() {
            return Err(CrmError::BadRequest("Hesap adı boş olamaz.".into()));
        }

        // c) Hesap türünü PlusClouds id'sine çevir (hafızada varsa istek atılmaz).
        let started = Instant::now();
        let wants_individual = req.account_type.as_deref() == Some("individual");
        let type_id = self.account_type_id(key, wants_individual).await;
        tracing::info!(ms = started.elapsed().as_millis() as u64, "adım: hesap türü");

        // Göndermeden önce aynı adlı mevcut hesapların id'lerini not al (okunamazsa boş).
        // Sonra: dönen id bunlardan biriyse PlusClouds yeni hesap açmamış demektir;
        // zaman aşımında da eski bir hesabı "yeni oluştu" sanmayız.
        let existing: Vec<String> = match self.list_accounts(key, &name).await {
            Ok(list) => list
                .items
                .iter()
                .filter(|a| normalize(account_name(a).unwrap_or_default()) == normalize(&name))
                .filter_map(account_id)
                .collect(),
            Err(_) => Vec::new(),
        };
        let sent_at = unix_now();

        // d) Kesin çalıştığını bildiğimiz temel alanlar (curl ile test edildi; etiketler PlusClouds formundan doğrulandı).
        let mut core = json!({
            "name": name,
            "iam_account_type_id": type_id,
            "assign_me_as_success_manager": req.assign_me_as_success_manager,
        });
        let tags = clean_tags(&req.tags);
        if !tags.is_empty() {
            core["tags"] = json!(tags);
        }

        // e) Güvenlik: yanlış alan adı (softonic, wikipedia...) ve uydurma telefonları göndermeyiz.
        let mut req = req;
        let mut dropped = Vec::new();
        if let Some(problem) = req.domain_name.as_deref().and_then(|d| domain_problem(d, &name)) {
            dropped.push(format!("Alan adı: {problem}"));
            req.domain_name = None;
        }
        if let Some(problem) = req.phone_number.as_deref().and_then(phone_problem) {
            dropped.push(format!("Telefon: {problem}"));
            req.phone_number = None;
        }

        // f) Ek alanlar: sadece dolu olanlar.
        let mut extras = serde_json::Map::new();
        for (field, value) in [
            ("description", &req.description),
            ("phone_number", &req.phone_number),
            ("domain_name", &req.domain_name),
        ] {
            if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                extras.insert(field.to_owned(), json!(v));
            }
        }

        // g) Hesabı SADECE temel alanlarla oluştur. Gerçek testlerde (2026-12-05 ve 2026-12-11)
        //    açıklama/alan adı da POST'a eklenince /leo/crm/accounts 60 sn'de cevap vermedi; temel
        //    alanlarla ~2 sn. Ek alanlar hemen ardından PATCH ile eklenir (PlusClouds arayüzü de
        //    açıklamayı böyle günceller).
        let c = self.post_safe(key, &core, &existing, sent_at).await?;
        let mut sent = core.clone();
        let mut note = late_note(c.late, "Hesap PlusClouds'ta oluşturuldu.");
        let mut extras_dropped = false;

        // h) Ek alanları ekle (zaten var olan bir hesabı DEĞİŞTİRMEYİZ).
        if !extras.is_empty() && !req.only_core {
            match (&c.id, c.existed) {
                (Some(id), false) => {
                    let body = Value::Object(extras.clone());
                    match self.patch_account_fields(key, id, &body).await {
                        Ok(stored) => {
                            let missing: Vec<&str> = extras
                                .iter()
                                .filter(|(k, v)| stored[k.as_str()].as_str().map(str::trim) != v.as_str())
                                .map(|(k, _)| field_label(k))
                                .collect();
                            for (k, v) in &extras {
                                sent[k] = v.clone();
                            }
                            if missing.is_empty() {
                                note = late_note(c.late, "Hesap PlusClouds'ta oluşturuldu; açıklama/telefon/alan adı da eklendi.");
                            } else {
                                note = format!(
                                    "{} Ancak şu alanlar PlusClouds'ta görünmüyor: {}. Hesapta kontrol edin.",
                                    late_note(c.late, "Hesap PlusClouds'ta oluşturuldu."),
                                    missing.join(", ")
                                );
                            }
                        }
                        Err(e) => {
                            extras_dropped = true;
                            note = format!(
                                "{} Ama açıklama/telefon/alan adı eklenemedi ({e}); bunları PlusClouds'ta elle ekleyebilirsiniz.",
                                late_note(c.late, "Hesap PlusClouds'ta oluşturuldu.")
                            );
                        }
                    }
                }
                (Some(_), true) => {
                    extras_dropped = true;
                }
                (None, _) => {}
            }
        }

        Ok(CrmCreateResponse {
            id: c.id,
            created_at: c.created_at,
            existed: c.existed,
            dropped,
            sent,
            extras_dropped,
            note,
        })
    }

    /// Yeni hesaba ek alanları yazar: `PATCH /crm/accounts/{id}`. PlusClouds'un kaydettiği hesabı döner.
    async fn patch_account_fields(&self, key: &str, id: &str, body: &Value) -> Result<Value, String> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("geçersiz hesap id'si".into());
        }
        let url = format!("{}/crm/accounts/{id}", self.base_url);
        let t = Instant::now();
        let resp = self
            .http
            .patch(&url)
            .bearer_auth(key)
            .header("Accept", "application/json")
            .json(body)
            .timeout(Duration::from_secs(30))
            .send()
            .await;
        let fields: Vec<&str> = body.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(ms = t.elapsed().as_millis() as u64, "ek alanlar eklenemedi (PATCH): {}", error_chain(&e));
                return Err(if e.is_timeout() { "zaman aşımı".into() } else { "bağlantı hatası".into() });
            }
        };
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        tracing::info!(ms = t.elapsed().as_millis() as u64, status, fields = ?fields, "adım: ek alanları ekleme (PATCH)");
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {status}: {}", error_message(&text)));
        }
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(if json["data"].is_object() { json["data"].clone() } else { json })
    }

    /// POST'u gönderir; zaman aşımı olursa KÖRÜ KÖRÜNE tekrar göndermez (hesap oluşmuş olabilir,
    /// çift kayıt açılır). Önce birkaç saniye bekleyip hesap listesinde bu adı arar:
    /// bulursa "oluşmuş" der, bulamazsa kullanıcıya PlusClouds'a bakmasını söyler.
    async fn post_safe(&self, key: &str, body: &Value, existing: &[String], sent_at: i64) -> Result<Created, CrmError> {
        let t = Instant::now();
        let result = self.post_account(key, body).await;
        tracing::info!(ms = t.elapsed().as_millis() as u64, ok = result.is_ok(), "adım: hesap oluşturma (POST)");
        match result {
            Err(CrmError::Network(m)) if m == "zaman aşımı" => {
                let name = body["name"].as_str().unwrap_or_default();
                tracing::warn!("POST zaman aşımına uğradı; hesap oluşmuş mu diye listeye bakılıyor");
                tokio::time::sleep(Duration::from_secs(3)).await;
                // Göndermeden önce zaten var olan hesapları sayma: sadece YENİ bir id kabul edilir.
                match self.find_new_by_name(key, name, existing).await {
                    Some(id) => Ok(Created { id: Some(id), created_at: None, late: true, existed: false }),
                    None => Err(CrmError::Timeout { extras_were_sent: false }),
                }
            }
            Ok(mut c) => {
                self.forget_list(); // yeni hesap eklendi: hafızadaki liste eskidi
                let old_id = c.id.as_ref().is_some_and(|id| existing.contains(id));
                // Saat dilimi karışıklığına karşı 1 günlük pay bırakılır.
                let old_date = c.created_at.as_deref().and_then(parse_utc).is_some_and(|t| t < sent_at - 86_400);
                c.existed = old_id || old_date;
                Ok(c)
            }
            other => other,
        }
    }

    /// Hesap listesinde adı birebir aynı olan YENİ (göndermeden önce listede olmayan) hesabı arar.
    async fn find_new_by_name(&self, key: &str, name: &str, existing: &[String]) -> Option<String> {
        self.forget_list(); // yeni hesap eklenmiş olabilir: hafızadaki listeye güvenme
        let list = self.list_accounts(key, name).await.ok()?;
        let wanted = normalize(name);
        list.items
            .iter()
            .filter(|a| normalize(account_name(a).unwrap_or_default()) == wanted)
            .filter_map(account_id)
            .find(|id| !existing.iter().any(|e| e == id))
    }

    /// Aynı hesap kontrolü için PlusClouds'taki hesapları okur.
    ///
    /// Gerçek testte (2026-12-05) `GET /crm/accounts?search=` filtrelemedi ve sadece ilk 10 hesabı
    /// döndürdü. Bu yüzden:
    ///   1. Önce aramayı dener (PlusClouds'un web arayüzünün kullandığı `accounts-perspective`
    ///      listesinde, sonra `accounts` listesinde). Dönen hesapların hepsi aranan adla ilgiliyse
    ///      filtre çalışıyor demektir, o sayfa yeter.
    ///   2. Filtre çalışmıyorsa TÜM sayfaları gezer (5'er sayfa aynı anda; en fazla
    ///      `MAX_PAGES` sayfa / `SCAN_BUDGET` süre). Bitiremezse `complete = false` döner.
    ///
    /// Tam liste 2 dakika hafızada tutulur: kontrol + oluşturma art arda iki kez taramasın.
    async fn list_accounts(&self, key: &str, name: &str) -> Result<AccountList, String> {
        let t = Instant::now();
        if let Some(list) = self.cached_full_list() {
            tracing::info!(count = list.items.len(), "adım: hesap listesi (hafızadan)");
            return Ok(list);
        }
        let mut last_err = String::from("hesap listesi okunamadı");
        for path in ACCOUNT_LIST_PATHS {
            // a) İlk sayfa, arama terimiyle.
            let first = match self.get_page(key, path, Some(name), 1).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(path, error = %e, "hesap listesi okunamadı, sıradaki deneniyor");
                    last_err = e;
                    continue;
                }
            };
            if first.items.is_empty() {
                // Arama boş döndüyse filtre çalışıyor olabilir ama emin olamayız: filtresiz bak.
            } else if !first.items.iter().any(|a| account_name(a).is_some()) {
                // Bu listede hesap adı yok (ör. sadece id'ler): ad karşılaştırması yapılamaz.
                let keys: Vec<&str> = first.items[0].as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
                tracing::warn!(path, fields = ?keys, "hesap listesinde ad alanı yok, sıradaki deneniyor");
                last_err = "PlusClouds hesap listesinde hesap adları yok".into();
                continue;
            } else if first.items.iter().all(|a| related(a, name)) {
                tracing::info!(path, count = first.items.len(), ms = t.elapsed().as_millis() as u64, "adım: hesap araması (filtre çalıştı)");
                return Ok(AccountList { items: first.items, complete: true });
            }

            // b) Filtre çalışmıyor: bütün hesapları sayfa sayfa oku.
            let list = self.scan_all(key, path, t).await;
            match list {
                Ok(list) => {
                    tracing::info!(path, count = list.items.len(), complete = list.complete, ms = t.elapsed().as_millis() as u64, "adım: tüm hesaplar tarandı");
                    if list.complete {
                        *self.list_cache.lock().unwrap() = Some((Instant::now(), list.items.clone()));
                    }
                    return Ok(list);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// Hafızadaki tam liste (2 dakikadan eskiyse yok sayılır).
    fn cached_full_list(&self) -> Option<AccountList> {
        let cache = self.list_cache.lock().unwrap();
        let (at, items) = cache.as_ref()?;
        (at.elapsed() < LIST_CACHE_TTL).then(|| AccountList { items: items.clone(), complete: true })
    }

    /// Yeni hesap açıldıktan sonra hafızadaki liste eskidi: sil.
    fn forget_list(&self) {
        *self.list_cache.lock().unwrap() = None;
    }

    /// Filtresiz olarak bütün sayfaları okur.
    async fn scan_all(&self, key: &str, path: &'static str, started: Instant) -> Result<AccountList, String> {
        let first = self.get_page(key, path, None, 1).await?;
        let mut items = first.items;
        let mut seen: std::collections::HashSet<String> = items.iter().filter_map(account_id).collect();
        // Son sayfa biliniyorsa ona kadar, bilinmiyorsa boş/tekrarlayan sayfa gelene kadar.
        let last = first.last_page.unwrap_or(MAX_PAGES).min(MAX_PAGES);
        let mut page = 2;
        let mut complete = first.last_page == Some(1) || items.is_empty();
        'outer: while page <= last && !complete {
            if started.elapsed() > SCAN_BUDGET {
                tracing::warn!(page, "hesap taraması süre sınırına takıldı");
                break;
            }
            // 5 sayfayı aynı anda iste.
            let mut set = tokio::task::JoinSet::new();
            let batch: Vec<u32> = (page..=last).take(5).collect();
            for &p in &batch {
                let (me, key) = (self.clone_light(), key.to_owned());
                set.spawn(async move { (p, me.get_page(&key, path, None, p).await) });
            }
            let mut results: Vec<(u32, Result<Page, String>)> = Vec::new();
            while let Some(r) = set.join_next().await {
                if let Ok(r) = r {
                    results.push(r);
                }
            }
            results.sort_by_key(|(p, _)| *p);
            for (_, r) in results {
                let r = r?;
                let before = seen.len();
                for a in r.items {
                    if let Some(id) = account_id(&a) {
                        if seen.insert(id) {
                            items.push(a);
                        }
                    }
                }
                // Boş sayfa ya da hep aynı hesaplar (sayfa parametresi yok sayılıyor) → bitti.
                if seen.len() == before {
                    complete = true;
                    break 'outer;
                }
            }
            page += batch.len() as u32;
            if page > last && first.last_page.is_some() {
                complete = true;
            }
        }
        Ok(AccountList { items, complete })
    }

    /// Sadece HTTP istemcisini ve adresi taşıyan hafif kopya (sayfaları aynı anda istemek için).
    fn clone_light(&self) -> PageFetcher {
        PageFetcher { http: self.http.clone(), base_url: self.base_url.clone() }
    }

    async fn get_page(&self, key: &str, path: &str, search: Option<&str>, page: u32) -> Result<Page, String> {
        self.clone_light().get_page(key, path, search, page).await
    }

    /// PlusClouds'a tek bir `POST /leo/crm/accounts` isteği atar. Başarılıysa yeni hesabın id'sini döner.
    async fn post_account(&self, key: &str, body: &Value) -> Result<Created, CrmError> {
        let url = format!("{}/leo/crm/accounts", self.base_url);
        let has_extras = ["description", "phone_number", "domain_name"].iter().any(|k| body.get(*k).is_some());
        // Teşhis için: hangi alanlar, kaç bayt gidiyor (anahtar ASLA yazılmaz).
        let fields: Vec<&str> = body.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
        let bytes = serde_json::to_vec(body).map_or(0, |b| b.len());
        tracing::info!(url = %url, fields = ?fields, bytes, "PlusClouds'ta hesap oluşturuluyor (POST)");
        let t = Instant::now();

        // reqwest ile isteği hazırla ve gönder:
        let resp = self
            .http
            .post(&url)
            .bearer_auth(key) // "Authorization: Bearer <token>" başlığı
            .header("Accept", "application/json")
            .json(body) // gövdeyi JSON olarak gönder (Content-Type: application/json)
            .timeout(self.post_timeout) // PlusClouds yavaş olabilir: varsayılan 60 sn bekle
            .send()
            .await
            .map_err(|e| {
                // Hatanın hangi aşamada olduğunu yaz: bağlantı mı kurulamadı, cevap mı gelmedi?
                tracing::warn!(
                    ms = t.elapsed().as_millis() as u64,
                    timeout = e.is_timeout(),
                    connect = e.is_connect(),
                    error = %error_chain(&e),
                    "POST başarısız"
                );
                CrmError::Network(if e.is_timeout() { "zaman aşımı".into() } else { error_chain(&e) })
            })?;
        tracing::info!(
            ms = t.elapsed().as_millis() as u64,
            status = resp.status().as_u16(),
            http = ?resp.version(),
            "POST cevabı geldi"
        );

        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();

        if !(200..300).contains(&status) {
            return Err(CrmError::Upstream {
                status,
                message: error_message(&text),
                extras_were_sent: has_extras,
            });
        }

        // Başarılı cevap: { "data": { "id": "...", ... } }
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let data = if json["data"].is_object() { &json["data"] } else { &json };
        let created = Created {
            id: data["id"].as_str().map(str::to_owned),
            created_at: data["created_at"].as_str().map(str::to_owned),
            late: false,
            existed: false,
        };
        tracing::info!(id = ?created.id, created_at = ?created.created_at, "PlusClouds cevap verdi");
        Ok(created)
    }

    /// Hesap türünün id'sini bulur: önce `GET /iam/account-types` listesinden adına göre arar,
    /// bulamazsa (ya da istek başarısız olursa) yukarıdaki sabit id'leri kullanır.
    async fn account_type_id(&self, key: &str, individual: bool) -> String {
        let pick = |c: &(String, String)| if individual { c.1.clone() } else { c.0.clone() };
        // Hafızada varsa hiç istek atma.
        if let Some(c) = self.type_cache.lock().unwrap().as_ref() {
            return pick(c);
        }

        let url = format!("{}/iam/account-types", self.base_url);
        let resp = self
            .http
            .get(&url)
            .timeout(GET_TIMEOUT)
            .bearer_auth(key)
            .header("Accept", "application/json")
            .send()
            .await;
        let json: Value = match resp {
            Ok(r) if r.status().is_success() => r.json().await.unwrap_or(Value::Null),
            // Okunamazsa sabit id'leri kullan (hafızaya yazma; sonra tekrar denenir).
            _ => return if individual { INDIVIDUAL_TYPE_ID } else { CORPORATE_TYPE_ID }.to_owned(),
        };

        // Liste ya { "data": [...] } ya da doğrudan [...] olabilir.
        let list: Vec<Value> = json["data"].as_array().or_else(|| json.as_array()).cloned().unwrap_or_default();
        let find = |wanted: &str, fallback: &str| {
            list.iter()
                .find(|t| t["name"].as_str().is_some_and(|n| n.to_lowercase().contains(wanted)))
                .and_then(|t| t["id"].as_str())
                .unwrap_or(fallback)
                .to_owned()
        };
        let cache = (find("corporate", CORPORATE_TYPE_ID), find("individual", INDIVIDUAL_TYPE_ID));
        let id = pick(&cache);
        *self.type_cache.lock().unwrap() = Some(cache);
        id
    }
}

/// reqwest hatasını alt sebepleriyle birlikte tek satır yapar (ör. "error sending request: connection reset").
pub(crate) fn error_chain(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
}

/// Alan adlarının Türkçesi (kullanıcı mesajları için).
fn field_label(k: &str) -> &'static str {
    match k {
        "description" => "açıklama",
        "phone_number" => "telefon",
        "domain_name" => "alan adı",
        _ => "diğer",
    }
}

/// Cevap geç geldiyse nota bunu ekler.
fn late_note(late: bool, note: &str) -> String {
    if late {
        format!("{note} PlusClouds geç cevap verdi ama hesap listede bulundu; tekrar gönderilmedi.")
    } else {
        note.to_owned()
    }
}

/// `POST /leo/crm/accounts` başarılı cevabından aldıklarımız.
struct Created {
    id: Option<String>,
    created_at: Option<String>,
    /// Cevap zaman aşımına uğradı ama hesap sonradan listede bulundu.
    late: bool,
    /// PlusClouds yeni hesap yerine var olan bir hesabı döndürdü.
    existed: bool,
}

/// Şu anki zaman (Unix saniyesi).
pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// "2025-03-05T10:00:00.000000Z" veya "2025-03-05 10:00:00" → Unix saniyesi (saat dilimi yoksa UTC kabul edilir).
fn parse_utc(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| std::str::from_utf8(&b[r]).ok()?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hh, mm, ss) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Tarih → gün sayısı (Howard Hinnant'ın algoritması)
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

// ---------------------------------------------------------------------------
// 5) Göndermeden önce kontrol: aynı hesap var mı, alan adı/telefon güvenilir mi?
// ---------------------------------------------------------------------------

/// Tarayıcının `POST /api/crm/check` ile gönderdiği JSON (onay penceresi açılırken).
#[derive(Debug, Deserialize)]
pub struct CrmCheckRequest {
    pub name: String,
    #[serde(default)]
    pub domain_name: Option<String>,
    #[serde(default)]
    pub phone_number: Option<String>,
    /// "corporate" veya "individual" (kişi adları sadece isim eşleşmesiyle engellenmez).
    #[serde(default)]
    pub account_type: Option<String>,
}

/// Kontrol sonucu. Onay penceresi bunu gösterir.
#[derive(Debug, Serialize, Default)]
pub struct CrmCheckResponse {
    /// PlusClouds'ta kaç hesaba bakıldı.
    pub scanned: usize,
    /// Aynı/benzer ada veya aynı alan adına sahip mevcut hesaplar.
    pub matches: Vec<AccountMatch>,
    /// En az bir güçlü eşleşme var mı? (varsa göndermeden önce kullanıcıya sorulur)
    pub strong_match: bool,
    /// Arama yapılamadıysa sebebi (ör. anahtar yok).
    pub lookup_error: Option<String>,
    /// Arama sadece yavaşlık yüzünden yapılamadıysa `true` (otomatik gönderim bunu engel saymaz).
    pub lookup_timeout: bool,
    /// PlusClouds aramayı filtrelemeden ilgisiz hesaplar da döndürdüyse `true`:
    /// o zaman "benzer hesap yok" sonucuna tam güvenilemez (sadece ilk sayfaya bakılmıştır).
    pub search_unreliable: bool,
    /// Alan adı gönderilemez ise sebebi.
    pub domain_problem: Option<String>,
    /// Alan adı gönderilebilir ama şüpheli ise uyarı (ör. hesap adıyla ilgisiz görünüyor).
    pub domain_warning: Option<String>,
    /// Telefon gönderilemez ise sebebi.
    pub phone_problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AccountMatch {
    pub id: String,
    pub name: String,
    pub domain: Option<String>,
    /// Eşleşme sebebi: "aynı alan adı", "aynı telefon", "aynı şirket adı", "sadece isim aynı", "benzer ad"
    pub reason: String,
    /// `true`: güçlü eşleşme (büyük ihtimalle aynı hesap) → kullanıcıya sorulur.
    /// `false`: zayıf eşleşme (sadece isim benziyor) → engellemez, sadece bilgi verilir.
    pub strong: bool,
}

/// Mevcut bir hesap bizim hesapla eşleşiyor mu, ne kadar güçlü?
/// - Aynı alan adı veya aynı telefon → güçlü.
/// - Aynı şirket adı (kurumsal hesap) ve alan adları çelişmiyor → güçlü.
/// - Sadece isim aynı (kişi adı, ör. "Ahmet Demir") veya benzer ad → zayıf (engellemez).
pub fn classify_match(
    acc: &Value,
    wanted_name: &str,
    wanted_domain: Option<&str>,
    wanted_phone: Option<&str>,
    is_company: bool,
) -> Option<(&'static str, bool)> {
    let n = normalize(account_name(acc).unwrap_or_default());
    let acc_domain = acc["domain_name"].as_str().map(clean_host).filter(|d| !d.is_empty());
    let acc_phone = acc["phone_number"].as_str().map(phone_key).filter(|p| !p.is_empty());
    let wanted = normalize(wanted_name);

    if let (Some(a), Some(w)) = (acc_domain.as_deref(), wanted_domain) {
        if a == w {
            return Some(("aynı alan adı", true));
        }
    }
    if let (Some(a), Some(w)) = (acc_phone.as_deref(), wanted_phone.map(phone_key).filter(|p| !p.is_empty())) {
        if a == w {
            return Some(("aynı telefon", true));
        }
    }
    if !n.is_empty() && n == wanted {
        // İki tarafta da alan adı var ve farklıysa: aynı isimli BAŞKA bir şirket/kişi.
        let conflict = matches!((acc_domain.as_deref(), wanted_domain), (Some(a), Some(w)) if a != w);
        return Some(if is_company && !conflict { ("aynı şirket adı", true) } else { ("sadece isim aynı", false) });
    }
    if n.len() >= 4 && wanted.len() >= 4 && (n.contains(&wanted) || wanted.contains(&n)) {
        return Some(("benzer ad", false));
    }
    None
}

/// Telefonu karşılaştırma için sadeleştirir: sadece son 10 rakam (ülke kodu/0 farkı önemsiz).
fn phone_key(p: &str) -> String {
    let d: String = p.chars().filter(char::is_ascii_digit).collect();
    if d.len() < 7 {
        return String::new();
    }
    d[d.len().saturating_sub(10)..].to_owned()
}

impl CrmClient {
    /// Göndermeden önce kontrol eder. Hiçbir şey oluşturmaz, sadece okur (GET).
    pub async fn check(&self, req: CrmCheckRequest) -> CrmCheckResponse {
        let name = req.name.trim();
        let mut out = CrmCheckResponse {
            domain_problem: req.domain_name.as_deref().and_then(|d| domain_problem(d, name)),
            phone_problem: req.phone_number.as_deref().and_then(phone_problem),
            ..Default::default()
        };
        if out.domain_problem.is_none() {
            out.domain_warning = req.domain_name.as_deref().and_then(|d| domain_warning(d, name));
        }

        let Some(key) = self.api_key.as_deref() else {
            out.lookup_error = Some("PLUSCLOUDS_API_KEY ayarlı değil".into());
            return out;
        };

        // PlusClouds'ta hesapları ara. NOT: `search`/`name` filtrelerinin PlusClouds'ta nasıl çalıştığı
        // henüz doğrulanmadı; filtre çalışmazsa sadece ilk sayfadaki hesaplara bakılmış olur.
        let t = Instant::now();
        let list = match self.list_accounts(key, name).await {
            Ok(l) => l,
            Err(e) => {
                out.lookup_timeout = e == "zaman aşımı";
                out.lookup_error = Some(e);
                return out;
            }
        };
        tracing::info!(ms = t.elapsed().as_millis() as u64, "adım: aynı hesap kontrolü");
        out.scanned = list.items.len();

        // Sorunlu (yasaklı) alan adı ve uydurma telefon karşılaştırmada da kullanılmaz.
        let wanted_domain = req
            .domain_name
            .as_deref()
            .map(clean_host)
            .filter(|d| !d.is_empty() && out.domain_problem.is_none());
        let wanted_phone = req.phone_number.as_deref().filter(|_| out.phone_problem.is_none());
        let is_company = req.account_type.as_deref() != Some("individual");
        for acc in &list.items {
            let Some((reason, strong)) = classify_match(acc, name, wanted_domain.as_deref(), wanted_phone, is_company)
            else {
                continue;
            };
            out.strong_match |= strong;
            out.matches.push(AccountMatch {
                id: account_id(acc).unwrap_or_default(),
                name: account_name(acc).unwrap_or_default().to_owned(),
                domain: acc["domain_name"].as_str().map(clean_host).filter(|d| !d.is_empty()),
                reason: reason.into(),
                strong,
            });
        }
        // Güçlüler önce.
        out.matches.sort_by_key(|m| !m.strong);
        // Bütün hesaplara bakılamadıysa (süre/sayfa sınırı) "benzer yok" sonucu kesin değildir.
        out.search_unreliable = !list.complete;
        out
    }
}

/// Bu sitelerin adresleri bir şirketin KENDİ alan adı olamaz (indirme siteleri, sosyal medya, ansiklopedi...).
/// Asistan internetten araştırırken bazen bunları buluyor (ör. canva-...softonic.com.tr).
const NOT_COMPANY_SITES: &[&str] = &[
    "softonic", "uptodown", "apkpure", "filehippo", "cnet", "download", "malavida", "wikipedia",
    "wikimedia", "linkedin", "facebook", "instagram", "twitter", "youtube", "tiktok", "crunchbase",
    "zoominfo", "glassdoor", "indeed", "kariyer", "sikayetvar", "sahibinden", "trustpilot", "yelp",
    "bloomberg", "google", "apple", "medium", "blogspot", "wordpress", "wixsite", "github", "g2",
    "capterra", "producthunt", "amazon", "yandex", "bing", "duckduckgo", "foursquare", "yellowpages",
];

/// "https://www.Ornek.com/x" → "ornek.com"
fn clean_host(d: &str) -> String {
    let d = d.trim().to_lowercase();
    let d = d.trim_start_matches("https://").trim_start_matches("http://");
    let d = d.split(['/', '?', '#']).next().unwrap_or_default();
    d.trim_start_matches("www.").to_owned()
}

/// Karşılaştırma için adı sadeleştirir: küçük harf, Türkçe harfler → ASCII, harf/rakam dışı atılır.
fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'ı' => 'i', 'ğ' => 'g', 'ü' => 'u', 'ş' => 's', 'ö' => 'o', 'ç' => 'c', 'â' => 'a', 'î' => 'i',
            other => other,
        })
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

/// Alan adı gönderilmemeli mi? Gönderilmemeli ise sebebini döner.
pub fn domain_problem(domain: &str, account_name: &str) -> Option<String> {
    let host = clean_host(domain);
    if host.is_empty() {
        return None;
    }
    if !host.contains('.') || host.contains(' ') {
        return Some(format!("\"{host}\" geçerli bir alan adı değil"));
    }
    let name = normalize(account_name);
    for label in host.split('.') {
        // Hesabın kendisi bu siteyse (ör. hesap adı "LinkedIn") sorun yok.
        if NOT_COMPANY_SITES.contains(&label) && !name.contains(label) {
            return Some(format!(
                "\"{host}\" şirketin kendi sitesi değil ({label} sitesine ait bir sayfa)"
            ));
        }
    }
    if host == "x.com" && !name.contains('x') {
        return Some("\"x.com\" şirketin kendi sitesi değil".into());
    }
    None
}

/// Alan adı gönderilebilir ama hesap adıyla ilgisiz görünüyorsa uyarı döner.
fn domain_warning(domain: &str, account_name: &str) -> Option<String> {
    let host = normalize(&clean_host(domain));
    if host.is_empty() {
        return None;
    }
    let related = account_name
        .split(|c: char| !c.is_alphanumeric())
        .map(normalize)
        .filter(|w| w.len() >= 3)
        .any(|w| host.contains(&w));
    (!related).then(|| "alan adı hesap adıyla ilgisiz görünüyor, kontrol edin".to_owned())
}

/// Telefon uydurma/örnek gibi görünüyorsa sebebini döner (ör. +1 800 123 4567, 555 0100, 0000000).
pub fn phone_problem(phone: &str) -> Option<String> {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    if digits.len() < 7 {
        return Some(format!("\"{phone}\" çok kısa"));
    }
    let fake = ["1234567", "7654321", "0123456", "9876543"];
    if fake.iter().any(|f| digits.contains(f)) {
        return Some(format!("\"{phone}\" örnek/uydurma numara gibi görünüyor"));
    }
    // Aynı rakam 6 kez üst üste (ör. 000000, 111111)
    let b = digits.as_bytes();
    if b.windows(6).any(|w| w.iter().all(|&c| c == w[0])) {
        return Some(format!("\"{phone}\" örnek/uydurma numara gibi görünüyor"));
    }
    // ABD'de filmlerde kullanılan sahte numaralar: 555-01xx
    let us = digits.strip_prefix('1').unwrap_or(&digits);
    if us.len() == 10 && &us[3..6] == "555" && &us[6..8] == "01" {
        return Some(format!("\"{phone}\" örnek/uydurma numara gibi görünüyor"));
    }
    None
}

/// PlusClouds'un hata gövdesinden okunabilir mesajı çıkarır.
/// Genelde `{"message": "...", "errors": {"alan": ["..."]}}` şeklindedir.
pub(crate) fn error_message(body: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(body) else {
        // JSON değilse ham metnin başını göster.
        let t = body.trim();
        return if t.is_empty() { "boş cevap".into() } else { t.chars().take(300).collect() };
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = json["message"].as_str().or_else(|| json["error"].as_str()) {
        parts.push(m.to_owned());
    }
    if let Some(errors) = json["errors"].as_object() {
        for (field, msgs) in errors {
            let msg = match msgs {
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
                other => other.to_string(),
            };
            parts.push(format!("{field}: {msg}"));
        }
    }
    if parts.is_empty() {
        body.chars().take(300).collect()
    } else {
        parts.join(" · ")
    }
}

// ---------------------------------------------------------------------------
// 5) Fırsat (opportunity) oluşturma
// ---------------------------------------------------------------------------
//
// PlusClouds'un kendi "Create Opportunity" formu `POST /crm/opportunities` isteği atıyor
// (kullanıcı tarayıcının Network sekmesinden yakaladı ve curl ile denedi, 2026-12-07):
//   {name, crm_account_id, opportunity_stage, type, description, source, deadline, income, probability, tags}
// "Deal Size (USD)" alanı API'de `income` adıyla gidiyor. Tarih "YYYY-AA-GG".

/// Aşama değerleri. "lead" doğrulandı; diğerleri PlusClouds ekranındaki adlardan türetildi.
pub const OPP_STAGES: &[&str] = &["lead", "qualification", "value_proposition", "proposal", "won", "lost"];
/// Tür değerleri. "sales" doğrulandı; "business_development" ekrandaki addan türetildi.
pub const OPP_TYPES: &[&str] = &["sales", "business_development"];

/// Tarayıcının `POST /api/crm/opportunity` ile gönderdiği JSON.
#[derive(Debug, Deserialize)]
pub struct OppCreateRequest {
    /// Fırsatın bağlanacağı PlusClouds hesabının id'si (zorunlu).
    pub crm_account_id: String,
    /// Fırsat adı (zorunlu).
    pub name: String,
    /// Hesabın adı (sadece hesabı listede hızlı bulmak için; PlusClouds'a gönderilmez).
    #[serde(default)]
    pub account_name: Option<String>,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default, rename = "type")]
    pub opp_type: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// "YYYY-AA-GG"
    #[serde(default)]
    pub deadline: Option<String>,
    /// Tahmini tutar (USD).
    #[serde(default)]
    pub income: Option<f64>,
    /// Olasılık (0-100).
    #[serde(default)]
    pub probability: Option<f64>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Başarılı olunca tarayıcıya dönen JSON.
#[derive(Debug, Serialize)]
pub struct OppCreateResponse {
    /// PlusClouds'taki yeni fırsatın id'si.
    pub id: Option<String>,
    /// Fırsatın bağlandığı hesap (sayfada "PlusClouds'ta aç" linki için).
    pub crm_account_id: String,
    /// PlusClouds'a gönderilen alanlar.
    pub sent: Value,
    /// Fırsat hesaba gerçekten bağlandı mı? `Some(true)`: PlusClouds'un kaydında hesap id'si var;
    /// `Some(false)`: kayıtta hesap yok (bağlanamadı); `None`: kontrol edilemedi.
    pub linked: Option<bool>,
}

/// PlusClouds'un fırsat kaydındaki hesap id'si (alan adı sürümden sürüme değişebildiği için birkaç yere bakar).
pub fn opp_account_of(v: &Value) -> Option<String> {
    let d = if v["data"].is_object() { &v["data"] } else { v };
    d["crm_account_id"]
        .as_str()
        .or_else(|| d["crm_account"]["id"].as_str())
        .or_else(|| d["crm_account"].as_str())
        .or_else(|| d["account_id"].as_str())
        .or_else(|| d["account"]["id"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// "2027-1-5", "2027-01-05T00:00" gibi girdileri "2027-01-05" yapar; geçersizse `None`.
pub fn clean_date(d: &str) -> Option<String> {
    let d = d.trim();
    let head = d.split(['T', ' ']).next().unwrap_or("");
    let parts: Vec<&str> = head.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: u32 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    let day: u32 = parts[2].parse().ok()?;
    if !(2000..=2100).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    Some(format!("{y:04}-{m:02}-{day:02}"))
}

/// Fırsat isteğini doğrular ve PlusClouds'a gidecek JSON'u kurar.
pub fn build_opportunity(req: &OppCreateRequest) -> Result<Value, String> {
    let account = req.crm_account_id.trim();
    let id_ok = (8..=64).contains(&account.len()) && account.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !id_ok {
        return Err("Hesap seçilmedi. Önce fırsatın hangi hesaba ait olduğunu seçin.".into());
    }
    let name: String = req.name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("Fırsat adı boş olamaz.".into());
    }
    if name.chars().count() > 200 {
        return Err("Fırsat adı çok uzun (en fazla 200 karakter).".into());
    }
    let stage = req.stage.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("lead").to_lowercase();
    if !OPP_STAGES.contains(&stage.as_str()) {
        return Err(format!("Geçersiz aşama: {stage}"));
    }
    let typ = req.opp_type.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("sales").to_lowercase();
    if !OPP_TYPES.contains(&typ.as_str()) {
        return Err(format!("Geçersiz tür: {typ}"));
    }
    let mut body = json!({
        "name": name,
        "crm_account_id": account,
        "opportunity_stage": stage,
        "type": typ,
    });
    for (field, value, max) in [("description", &req.description, 5000), ("source", &req.source, 200)] {
        if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            body[field] = json!(v.chars().take(max).collect::<String>());
        }
    }
    if let Some(d) = req.deadline.as_deref().filter(|d| !d.trim().is_empty()) {
        body["deadline"] = json!(clean_date(d).ok_or_else(|| format!("Son tarih anlaşılamadı: {d} (YYYY-AA-GG olmalı)"))?);
    }
    if let Some(i) = req.income {
        if !i.is_finite() || i < 0.0 {
            return Err("Tutar 0 veya daha büyük olmalı.".into());
        }
        body["income"] = if i.fract() == 0.0 { json!(i as u64) } else { json!((i * 100.0).round() / 100.0) };
    }
    if let Some(p) = req.probability {
        if !p.is_finite() || !(0.0..=100.0).contains(&p) {
            return Err("Olasılık 0 ile 100 arasında olmalı.".into());
        }
        body["probability"] = json!(p.round() as u64);
    }
    let tags = clean_tags(&req.tags);
    if !tags.is_empty() {
        body["tags"] = json!(tags);
    }
    Ok(body)
}

/// Hesap arama sonucu (fırsat formundaki "Hesap" kutusu için).
#[derive(Debug, Serialize)]
pub struct AccountHit {
    pub id: String,
    pub name: String,
    /// 1.0 = ad aranan kelimeyi içeriyor; daha azı = benzer (konuşma tanıma hatası olabilir).
    pub score: f32,
    /// `true`: adı birebir içermiyor, sadece benziyor ("Bunu mu demek istediniz?").
    pub fuzzy: bool,
}

#[derive(Debug, Serialize)]
pub struct AccountSearchResponse {
    pub items: Vec<AccountHit>,
    /// `false`: hesapların hepsine bakılamadı, aranan hesap listede olmayabilir.
    pub complete: bool,
    pub error: Option<String>,
    /// Birebir eşleşme yokken TEK ve çok güçlü bir benzer hesap varsa onun id'si
    /// (ör. sesli "Softo Diff IQ" → "softodeviq").
    pub best: Option<String>,
}

// ---- Benzer ad eşleştirme (konuşma tanıma hataları için) ----

/// Sesçe iskelet: v/w→f, q→k, y→i, ünlüler tek sese, tekrarlanan harfler teke.
/// "softodeviq" ve "Softo Diff IQ" aynı iskeleti verir: "saftadafak".
fn skeleton(s: &str) -> String {
    let mut out = String::new();
    for c in normalize(s).chars() {
        let c = match c {
            'v' | 'w' => 'f',
            'q' => 'k',
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' => 'a',
            other => other,
        };
        if !out.ends_with(c) {
            out.push(c);
        }
    }
    out
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn similarity(a: &str, b: &str) -> f32 {
    let max = a.chars().count().max(b.chars().count());
    if max == 0 {
        return 0.0;
    }
    1.0 - levenshtein(a, b) as f32 / max as f32
}

/// Aranan ad ile hesap adı ne kadar benziyor (0-1)? Hesap adının ilk 1, 2, 3... kelimesiyle de
/// karşılaştırır ("Softodeviq Bilişim A.Ş." ↔ "softodeviq").
pub fn name_score(query: &str, name: &str) -> f32 {
    let q = normalize(query);
    if q.len() < 3 {
        return 0.0;
    }
    let qs = skeleton(query);
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut best = 0.0f32;
    for k in 1..=words.len().max(1) {
        let part = if words.is_empty() { name.to_owned() } else { words[..k.min(words.len())].join(" ") };
        let n = normalize(&part);
        if n.len() < 2 {
            continue;
        }
        let s1 = similarity(&q, &n);
        let sk = skeleton(&part);
        // İskelet çok kısaysa (ör. "ab") rastgele eşleşir: en az 4 ses.
        let s2 = if qs.len() >= 4 && sk.len() >= 4 { similarity(&qs, &sk) * 0.95 } else { 0.0 };
        best = best.max(s1).max(s2);
    }
    best
}

/// Birebir bulunmayınca listeden en benzer hesapları seçer. Dönüş: (adaylar, tek güçlü aday id'si).
pub fn fuzzy_hits(query: &str, items: &[Value]) -> (Vec<AccountHit>, Option<String>) {
    let mut scored: Vec<AccountHit> = items
        .iter()
        .filter_map(|a| {
            let name = account_name(a)?;
            let score = name_score(query, name);
            if score < 0.6 {
                return None;
            }
            Some(AccountHit { id: account_id(a)?, name: name.to_owned(), score, fuzzy: true })
        })
        .collect();
    scored.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    scored.dedup_by(|a, b| a.id == b.id);
    scored.truncate(5);
    let best = match scored.as_slice() {
        [top, rest @ ..] if top.score >= 0.85 && rest.first().is_none_or(|s| s.score < top.score - 0.08) => Some(top.id.clone()),
        _ => None,
    };
    (scored, best)
}

/// Cümlede geçen ve hafızadaki hesap listesindeki bir hesaba çok benzeyen kelime grupları için
/// doğru yazımları döner (konuşma düzeltmesine ipucu). Ağ isteği yapmaz.
pub fn names_in_text(text: &str, items: &[Value]) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut found: Vec<String> = Vec::new();
    for a in items {
        let Some(name) = account_name(a) else { continue };
        let first = name.split_whitespace().next().unwrap_or("");
        if normalize(first).len() < 4 {
            continue;
        }
        'win: for len in 1..=3 {
            for w in words.windows(len) {
                if name_score(&w.join(" "), name) >= 0.85 {
                    if !found.iter().any(|f| f == name) {
                        found.push(name.to_owned());
                    }
                    break 'win;
                }
            }
        }
        if found.len() >= 8 {
            break;
        }
    }
    found
}

impl CrmClient {
    /// Hafızadaki (en çok 2 dk eski) hesap listesinden metinde geçen hesap adları. Liste yoksa
    /// arka planda okunur (bir sonraki konuşmaya yetişir) ve boş döner.
    pub fn known_names_in(self: &std::sync::Arc<Self>, text: &str) -> Vec<String> {
        if let Some(list) = self.cached_full_list() {
            return names_in_text(text, &list.items);
        }
        if let Some(key) = self.api_key.clone() {
            let me = self.clone();
            tokio::spawn(async move {
                let _ = me.list_accounts(&key, "").await;
            });
        }
        Vec::new()
    }

    /// Fırsatı PlusClouds'ta oluşturur. Zaman aşımında tekrar GÖNDERMEZ (çift kayıt olmasın).
    pub async fn create_opportunity(&self, req: OppCreateRequest) -> Result<OppCreateResponse, CrmError> {
        let key = self.api_key.as_deref().ok_or(CrmError::NotConfigured)?;
        let mut body = build_opportunity(&req).map_err(CrmError::BadRequest)?;
        // Hesap oluşturma (/leo/crm/accounts) IAM hesabının id'sini döner; fırsat ise CRM hesabının id'sini
        // ister (PlusClouds bilmediği id'yi sessizce null yapar → fırsat hesaba bağlanmaz). Doğru id'yi bul.
        let account = self.resolve_crm_account_id(key, req.crm_account_id.trim(), req.account_name.as_deref()).await;
        body["crm_account_id"] = json!(account);
        let url = format!("{}/crm/opportunities", self.base_url);
        let t = Instant::now();
        let resp = self
            .http
            .post(&url)
            .timeout(self.post_timeout)
            .bearer_auth(key)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await;
        tracing::info!(ms = t.elapsed().as_millis() as u64, "adım: fırsat oluşturma (POST)");
        let resp = match resp {
            Ok(r) => r,
            Err(e) if e.is_timeout() => {
                return Err(CrmError::Network(
                    "PlusClouds zamanında cevap vermedi. Fırsat yine de oluşmuş olabilir: tekrar göndermeden önce \
                     PlusClouds'ta Opportunities sayfasına bakın."
                        .into(),
                ))
            }
            Err(e) => return Err(CrmError::Network(error_chain(&e))),
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(CrmError::Upstream { status: status.as_u16(), message: error_message(&text), extras_were_sent: false });
        }
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let id = json["data"]["id"].as_str().or_else(|| json["id"].as_str()).map(str::to_owned);
        let linked = match &id {
            Some(opp_id) => self.verify_opp_link(key, opp_id, &account, &json).await,
            None => None,
        };
        // Link için tarayıcının bildiği id kalır (Müşteriler sayfası onu açar).
        Ok(OppCreateResponse { id, crm_account_id: req.crm_account_id.trim().to_owned(), sent: body, linked })
    }

    /// Verilen id'yi CRM hesap id'sine çevirir. PlusClouds'ta iki id var: IAM hesabı (`/leo/crm/accounts`
    /// cevabı, Müşteriler sayfasının linki) ve CRM hesabı (`accounts-perspective` listesindeki `id`;
    /// fırsatın `crm_account_id`'si bu). Listede `id` eşleşirse aynen, `iam_account_id` eşleşirse o satırın
    /// `id`'si kullanılır. Bulunamazsa verilen id aynen döner (sonra bağlantı kontrolü uyarır).
    async fn resolve_crm_account_id(&self, key: &str, id: &str, name: Option<&str>) -> String {
        let pick = |items: &[Value]| -> Option<String> {
            if items.iter().any(|a| account_id(a).as_deref() == Some(id)) {
                return Some(id.to_owned());
            }
            items.iter().find(|a| a["iam_account_id"].as_str() == Some(id)).and_then(account_id)
        };
        // 1) Ada göre (hızlı) — sonra gerekirse tam liste.
        let name = name.map(str::trim).filter(|n| n.len() >= 2).unwrap_or("");
        for attempt in 0..2 {
            if attempt == 1 {
                self.forget_list();   // yeni açılan hesap eski listede olmayabilir
            }
            match self.list_accounts(key, name).await {
                Ok(list) => {
                    if let Some(found) = pick(&list.items) {
                        if found != id {
                            tracing::info!(iam = id, crm = %found, "fırsat: IAM hesap id'si CRM hesap id'sine çevrildi");
                        } else {
                            tracing::info!("fırsat: hesap id'si CRM listesinde doğrulandı");
                        }
                        return found;
                    }
                    let fields: Vec<String> = list.items.first().and_then(|a| a.as_object()).map(|o| o.keys().cloned().collect()).unwrap_or_default();
                    tracing::warn!(count = list.items.len(), complete = list.complete, fields = ?fields, "fırsat: hesap id'si listede bulunamadı");
                }
                Err(e) => tracing::warn!("fırsat: hesap listesi okunamadı: {e}"),
            }
        }
        // 2) Doğrudan filtre (PlusClouds sütun filtresi; çalışmazsa sonuç süzülür).
        for path in ACCOUNT_LIST_PATHS {
            let url = format!("{}{}", self.base_url, path);
            let r = self
                .http
                .get(&url)
                .timeout(GET_TIMEOUT)
                .bearer_auth(key)
                .header("Accept", "application/json")
                .query(&[("iam_account_id", id), ("iamAccountId", id)])
                .send()
                .await;
            if let Ok(r) = r {
                if r.status().is_success() {
                    let json: Value = r.json().await.unwrap_or(Value::Null);
                    let items = json["data"].as_array().cloned().unwrap_or_default();
                    if let Some(found) = pick(&items) {
                        tracing::info!(path, crm = %found, "fırsat: CRM hesap id'si filtreyle bulundu");
                        return found;
                    }
                }
            }
        }
        tracing::warn!(id, "fırsat: CRM hesap id'si bulunamadı, verilen id kullanılıyor");
        id.to_owned()
    }

    /// Fırsatın hesaba bağlandığını doğrular. Önce POST cevabına, sonra `GET /crm/opportunities/{id}`'ye bakar.
    /// Bağlı değilse bir kez `PATCH /crm/opportunities/{id}` ile `crm_account_id` yazmayı dener (yeni fırsat
    /// hiçbir şey kaybetmez) ve tekrar bakar. Yeni kayıt oluşturmaz.
    async fn verify_opp_link(&self, key: &str, opp_id: &str, account: &str, created: &Value) -> Option<bool> {
        if opp_id.is_empty() || !opp_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        if opp_account_of(created).as_deref() == Some(account) {
            tracing::info!("fırsat hesaba bağlı (POST cevabı)");
            return Some(true);
        }
        let url = format!("{}/crm/opportunities/{opp_id}", self.base_url);
        let fetch = || async {
            let r = self.http.get(&url).timeout(GET_TIMEOUT).bearer_auth(key).header("Accept", "application/json").send().await.ok()?;
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            tracing::info!(status, "fırsat bağlantı kontrolü (GET)");
            if !(200..300).contains(&status) {
                return None;
            }
            Some(serde_json::from_str::<Value>(&text).unwrap_or(Value::Null))
        };
        let first = fetch().await;
        match first.as_ref().map(opp_account_of) {
            Some(Some(a)) if a == account => return Some(true),
            Some(Some(other)) => {
                tracing::warn!(other, "fırsat başka bir hesaba bağlı görünüyor");
                return Some(false);
            }
            _ => {}
        }
        // Hesap boş görünüyor: bir kez PATCH ile bağlamayı dene.
        let t = Instant::now();
        let patched = self
            .http
            .patch(&url)
            .timeout(Duration::from_secs(30))
            .bearer_auth(key)
            .header("Accept", "application/json")
            .json(&json!({ "crm_account_id": account }))
            .send()
            .await;
        let (status, text) = match patched {
            Ok(r) => (r.status().as_u16(), r.text().await.unwrap_or_default()),
            Err(e) => {
                tracing::warn!("fırsat hesaba bağlanamadı (PATCH): {}", error_chain(&e));
                return if first.is_some() { Some(false) } else { None };
            }
        };
        tracing::info!(ms = t.elapsed().as_millis() as u64, status, "adım: fırsatı hesaba bağlama (PATCH)");
        if (200..300).contains(&status) {
            let pj: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if opp_account_of(&pj).as_deref() == Some(account) {
                return Some(true);
            }
        }
        match fetch().await.as_ref().map(opp_account_of) {
            Some(Some(a)) => Some(a == account),
            Some(None) => Some(false),
            None => if first.is_some() { Some(false) } else { None },
        }
    }

    /// Hesapları adla arar (fırsat formunda hesap seçmek için). Sadece okur.
    pub async fn search_accounts(&self, q: &str) -> AccountSearchResponse {
        let Some(key) = self.api_key.as_deref() else {
            return AccountSearchResponse { items: vec![], complete: false, error: Some("PlusClouds anahtarı ayarlı değil.".into()), best: None };
        };
        let needle = normalize(q);
        if needle.len() < 2 {
            return AccountSearchResponse { items: vec![], complete: true, error: None, best: None };
        }
        match self.list_accounts(key, q.trim()).await {
            Ok(list) => {
                let mut items: Vec<(bool, AccountHit)> = list
                    .items
                    .iter()
                    .filter_map(|a| {
                        let name = account_name(a)?;
                        let n = normalize(name);
                        if !n.contains(&needle) {
                            return None;
                        }
                        Some((n.starts_with(&needle), AccountHit { id: account_id(a)?, name: name.to_owned(), score: 1.0, fuzzy: false }))
                    })
                    .collect();
                // Önce adı aranan kelimeyle başlayanlar.
                items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.len().cmp(&b.1.name.len())));
                items.dedup_by(|a, b| a.1.id == b.1.id);
                if items.is_empty() {
                    // Birebir yok: konuşma tanıma adı farklı yazmış olabilir → benzer adlar.
                    let (hits, best) = fuzzy_hits(q, &list.items);
                    tracing::info!(q, count = hits.len(), strong = best.is_some(), top = ?hits.first().map(|h| (&h.name, h.score)), "hesap araması: benzer adlar");
                    return AccountSearchResponse { items: hits, complete: list.complete, error: None, best };
                }
                AccountSearchResponse { items: items.into_iter().take(15).map(|x| x.1).collect(), complete: list.complete, error: None, best: None }
            }
            Err(e) => AccountSearchResponse { items: vec![], complete: false, error: Some(e), best: None },
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn etiketler_temizlenir() {
        let raw = vec!["  Otel ".to_owned(), "otel".to_owned(), "".to_owned(), "Zincir   Otel".to_owned()];
        assert_eq!(super::clean_tags(&raw), vec!["Otel".to_owned(), "Zincir Otel".to_owned()]);
        let many: Vec<String> = (0..30).map(|i| format!("e{i}")).collect();
        assert_eq!(super::clean_tags(&many).len(), 20);
    }

    use super::*;

    #[test]
    fn firsat_govdesi_kurulur() {
        let req = OppCreateRequest {
            crm_account_id: "546a574b-c7c0-4cc4-96a2-f50f52453cc3".into(),
            name: "  Mercure   20 sunucu ".into(),
            account_name: None,
            stage: Some("Proposal".into()),
            opp_type: None,
            description: Some("açıklama".into()),
            source: Some(" ".into()),
            deadline: Some("2027-1-5".into()),
            income: Some(50000.0),
            probability: Some(70.4),
            tags: vec!["Otel".into(), "otel".into()],
        };
        let b = build_opportunity(&req).unwrap();
        assert_eq!(b["name"], "Mercure 20 sunucu");
        assert_eq!(b["opportunity_stage"], "proposal");
        assert_eq!(b["type"], "sales");
        assert_eq!(b["deadline"], "2027-01-05");
        assert_eq!(b["income"], 50000);
        assert_eq!(b["probability"], 70);
        assert_eq!(b["tags"], json!(["Otel"]));
        assert!(b.get("source").is_none());
    }

    #[test]
    fn konusma_hatali_ad_eslesir() {
        let items = vec![
            json!({"id": "a1", "name": "softodeviq"}),
            json!({"id": "a2", "name": "Bilvera Software"}),
            json!({"id": "a3", "name": "Mercure Hotel Ankara"}),
            json!({"id": "a4", "name": "Soft Medya"}),
        ];
        let (hits, best) = fuzzy_hits("Softo Diff IQ", &items);
        assert_eq!(best.as_deref(), Some("a1"));
        assert_eq!(hits[0].name, "softodeviq");
        assert!(fuzzy_hits("Bil vera", &items).1.as_deref() == Some("a2"));
        // Alakasız ad güçlü eşleşme vermez.
        assert!(fuzzy_hits("Getir", &items).1.is_none());
        assert_eq!(names_in_text("Softo Diff IQ ile konuştum", &items), vec!["softodeviq".to_owned()]);
    }

    #[test]
    fn firsat_hesap_id_okunur() {
        assert_eq!(opp_account_of(&json!({"data": {"crm_account_id": "abc-1"}})).as_deref(), Some("abc-1"));
        assert_eq!(opp_account_of(&json!({"crm_account": {"id": "abc-2"}})).as_deref(), Some("abc-2"));
        assert_eq!(opp_account_of(&json!({"data": {"crm_account_id": null}})), None);
        assert_eq!(opp_account_of(&json!({"data": {"crm_account_id": ""}})), None);
    }

    #[test]
    fn firsat_hatalari_yakalanir() {
        let base = || OppCreateRequest {
            crm_account_id: "546a574b-c7c0-4cc4-96a2-f50f52453cc3".into(),
            name: "X".into(), account_name: None, stage: None, opp_type: None, description: None, source: None,
            deadline: None, income: None, probability: None, tags: vec![],
        };
        assert!(build_opportunity(&OppCreateRequest { crm_account_id: "".into(), ..base() }).is_err());
        assert!(build_opportunity(&OppCreateRequest { name: " ".into(), ..base() }).is_err());
        assert!(build_opportunity(&OppCreateRequest { stage: Some("kazanıldı".into()), ..base() }).is_err());
        assert!(build_opportunity(&OppCreateRequest { probability: Some(150.0), ..base() }).is_err());
        assert!(build_opportunity(&OppCreateRequest { income: Some(-1.0), ..base() }).is_err());
        assert!(build_opportunity(&OppCreateRequest { deadline: Some("ay sonu".into()), ..base() }).is_err());
        assert_eq!(clean_date("2027-03-13T00:00:00Z").as_deref(), Some("2027-03-13"));
    }

    #[test]
    fn hata_mesaji_laravel_bicimi() {
        let body = r#"{"message":"The given data was invalid.","errors":{"name":["The name field is required."]}}"#;
        assert_eq!(
            error_message(body),
            "The given data was invalid. · name: The name field is required."
        );
    }

    #[test]
    fn yanlis_alan_adlari() {
        assert!(domain_problem("canva-graphic-design-creator.softonic.com.tr", "Canva").is_some());
        assert!(domain_problem("https://tr.linkedin.com/company/acme", "Acme").is_some());
        assert!(domain_problem("en.wikipedia.org", "Canva").is_some());
        assert!(domain_problem("canva.com", "Canva").is_none());
        assert!(domain_problem("www.linkedin.com", "LinkedIn").is_none());
        assert!(domain_warning("canva.com", "Canva").is_none());
        assert!(domain_warning("plusclouds.com", "Plus Clouds A.Ş.").is_none());
        assert!(domain_warning("ornek.com", "Canva").is_some());
    }

    #[test]
    fn tarih_okuma() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2025-03-05T10:00:00.000000Z"), Some(1_741_168_800));
        assert_eq!(parse_utc("2025-03-05 10:00:00"), Some(1_741_168_800));
        assert_eq!(parse_utc("bozuk"), None);
    }

    #[test]
    fn mukerrer_siniflandirma() {
        let acc = |name: &str, domain: Option<&str>, phone: Option<&str>| {
            json!({ "id": "x", "name": name, "domain_name": domain, "phone_number": phone })
        };
        // Sadece kişi adı aynı → zayıf (engellemez)
        assert_eq!(classify_match(&acc("Ahmet Demir", None, None), "Ahmet Demir", None, None, false), Some(("sadece isim aynı", false)));
        // Aynı ad ama farklı alan adları → başka şirket → zayıf
        assert_eq!(
            classify_match(&acc("Acme", Some("acme.com.tr"), None), "Acme", Some("acme.io"), None, true),
            Some(("sadece isim aynı", false))
        );
        // Aynı şirket adı, çelişki yok → güçlü
        assert_eq!(classify_match(&acc("Canva", None, None), "Canva", Some("canva.com"), None, true), Some(("aynı şirket adı", true)));
        // Aynı alan adı → güçlü (ad farklı olsa bile)
        assert_eq!(classify_match(&acc("Canva Pty", Some("www.canva.com"), None), "Canva", Some("canva.com"), None, true), Some(("aynı alan adı", true)));
        // Aynı telefon (biçim farklı) → güçlü
        assert_eq!(
            classify_match(&acc("Ahmet Demir", None, Some("0532 418 27 93")), "Ahmet Demir", None, Some("+90 532 418 27 93"), false),
            Some(("aynı telefon", true))
        );
        // İlgisiz
        assert_eq!(classify_match(&acc("Başka", None, None), "Canva", None, None, true), None);
    }

    #[test]
    fn uydurma_telefonlar() {
        assert!(phone_problem("+1 800 123 4567").is_some());
        assert!(phone_problem("+1 (212) 555-0123").is_some());
        assert!(phone_problem("0000000").is_some());
        assert!(phone_problem("+90 555 000 00 00").is_some());
        assert!(phone_problem("12345").is_some());
        assert!(phone_problem("+90 532 418 27 93").is_none());
        assert!(phone_problem("+90 (216) 444 7 587").is_none());
    }

    #[test]
    fn hata_mesaji_json_degil() {
        assert_eq!(error_message("Server Error"), "Server Error");
        assert_eq!(error_message(""), "boş cevap");
    }
}
