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
}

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
        Ok(Self { api_key, base_url, http, type_cache: std::sync::Mutex::new(None), post_timeout, list_cache: std::sync::Mutex::new(None) })
    }

    /// Sunucu açılırken bir kez çağrılır: hesap türlerini okur ve PlusClouds bağlantısını ısıtır.
    /// Böylece kullanıcının ilk "CRM'e gönder"i soğuk bağlantı yüzünden yavaşlamaz.
    pub async fn warm_up(&self) {
        let Some(key) = self.api_key.as_deref() else { return };
        let t = Instant::now();
        let _ = self.account_type_id(key, false).await;
        tracing::info!(ms = t.elapsed().as_millis() as u64, "PlusClouds bağlantısı hazırlandı");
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
        if let Some(s) = search {
            query.push(("search", s));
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

        // f) Ek alanlar (deneysel): sadece dolu olanları ekleriz.
        let mut full = core.clone();
        let extras = [
            ("description", &req.description),
            ("phone_number", &req.phone_number),
            ("domain_name", &req.domain_name),
        ];
        for (field, value) in extras {
            if let Some(v) = value.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                full[field] = json!(v);
            }
        }
        let has_extras = full != core;

        // g) Önce (varsa) ek alanlarla dene.
        if has_extras && !req.only_core {
            match self.post_safe(key, &full, &existing, sent_at).await {
                Ok(c) => {
                    return Ok(CrmCreateResponse {
                        id: c.id,
                        sent: full,
                        extras_dropped: false,
                        note: late_note(c.late, "Hesap PlusClouds'ta oluşturuldu (ek alanlar da gönderildi; CRM'de göründüklerini kontrol edin)."),
                        created_at: c.created_at,
                        existed: c.existed,
                        dropped,
                    })
                }
                // 400/422 = "bu veriyi kabul etmiyorum" → hesap oluşmadı, temel alanlarla güvenle tekrar deneyebiliriz.
                Err(CrmError::Upstream { status: 400 | 422, message, .. }) => {
                    tracing::warn!("ek alanlar reddedildi, sadece temel alanlarla tekrar deneniyor: {message}");
                    let c = self.post_safe(key, &core, &existing, sent_at).await?;
                    return Ok(CrmCreateResponse {
                        id: c.id,
                        created_at: c.created_at,
                        existed: c.existed,
                        dropped,
                        sent: core,
                        extras_dropped: true,
                        note: format!(
                            "Hesap oluşturuldu ama ek alanlar (açıklama, telefon, alan adı) kabul edilmedi; \
                             sadece ad ve tür gönderildi. PlusClouds'un cevabı: {message}"
                        ),
                    });
                }
                // Başka hatalarda (ör. 500) otomatik tekrar denemiyoruz: hesap belki oluşmuştur,
                // çift kayıt açmayalım. Tarayıcı kullanıcıya "temel alanlarla tekrar dene" seçeneği sunar.
                Err(e) => return Err(e),
            }
        }

        // h) Sadece temel alanlar.
        let c = self.post_safe(key, &core, &existing, sent_at).await?;
        Ok(CrmCreateResponse {
            id: c.id,
            created_at: c.created_at,
            existed: c.existed,
            dropped,
            sent: core,
            extras_dropped: false,
            note: late_note(c.late, "Hesap PlusClouds'ta oluşturuldu."),
        })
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
                    None => Err(CrmError::Timeout { extras_were_sent: body.as_object().is_some_and(|o| o.len() > 3) }),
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
        let has_extras = body.as_object().is_some_and(|o| o.len() > 3);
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
fn error_chain(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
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
fn unix_now() -> i64 {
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
fn error_message(body: &str) -> String {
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
