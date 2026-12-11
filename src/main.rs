//! Kartvizit → JSON ajanı: Axum HTTP API sunucusu.

mod agent;
mod chat;
mod crm;
mod enrich;
mod guard;
mod llm;
mod research;
mod models;
mod verify;
mod websearch;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    extract::{multipart::MultipartError, DefaultBodyLimit, Multipart, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use tracing_subscriber::EnvFilter;

use crate::{
    agent::{AgentError, CardAgent, CardImage},
    chat::{ChatAudio, ChatRequest, ChatResponse, HistoryItem},
    crm::{
        AccountSearchResponse, CrmCheckRequest, CrmCheckResponse, CrmClient, CrmCreateRequest, CrmCreateResponse, CrmError,
        OppCreateRequest, OppCreateResponse,
    },
    models::TranscribeResponse,
    models::{BusinessCard, ErrorResponse, HealthResponse},
};

/// Tarayıcı arayüzü (derleme sırasında ikili dosyaya gömülür).
const INDEX_HTML: &str = include_str!("index.html");

/// Tek istekte kabul edilen toplam gövde boyutu (görseller + ses kaydı).
const MAX_BODY_BYTES: usize = 30 * 1024 * 1024;

/// Metin alanları için üst sınır (karakter): çok uzun metin LLM kotasını boşa harcamasın.
const MAX_TEXT_CHARS: usize = 20_000;

/// Metin alanını sınırla; aşarsa anlaşılır bir hata döndür.
fn limit_text(field: &str, text: String) -> Result<String, AppError> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(AppError::BadRequest(format!(
            "'{field}' alanı çok uzun (en fazla {MAX_TEXT_CHARS} karakter)"
        )));
    }
    Ok(text)
}

/// Tek mesaja eklenebilecek en fazla görsel sayısı.
const MAX_CHAT_IMAGES: usize = 10;

#[derive(Clone)]
struct AppState {
    agent: Arc<CardAgent>,
    /// CRM bağlantısı (src/crm.rs).
    crm: Arc<CrmClient>,
    /// Şu anda CRM'e gönderilmekte olan hesap adları (çift tıklama / buton + sohbet aynı anda
    /// gönderirse ikinci POST hiç yapılmaz: çift kayıt koruması).
    in_flight: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// Aynı adla eşzamanlı ikinci gönderimi engelleyen kilit; düşünce (drop) ad listeden silinir.
struct InFlight {
    set: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    key: String,
}

impl InFlight {
    fn acquire(set: &Arc<std::sync::Mutex<std::collections::HashSet<String>>>, name: &str) -> Option<Self> {
        let key = name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(key.clone()) {
            return None;
        }
        Some(Self { set: set.clone(), key })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

/// Uygulama seviyesindeki hatalar; hepsi JSON `ErrorResponse` olarak döner.
#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error("{0}")]
    BadRequest(String),
    #[error("multipart gövdesi okunamadı: {0}")]
    Multipart(#[from] MultipartError),
    #[error(transparent)]
    Agent(#[from] AgentError),
}

impl AppError {
    /// Arayüzde gösterilecek, anlaşılır Türkçe hata mesajı.
    fn user_message(&self) -> String {
        match self {
            AppError::Agent(AgentError::Upstream { status, body, .. }) => {
                let hint = match status {
                    429 => "Yapay zeka modeli istek sınırına ulaşıldı. Bir-iki dakika bekleyip tekrar deneyin.",
                    503 => "Yapay zeka modeli şu an çok yoğun. Birkaç kez otomatik denendi ama olmadı; biraz sonra tekrar deneyin.",
                    401 | 403 => "Yapay zeka modeli anahtarı geçersiz veya yetkisiz. .env dosyasındaki LLM_API_KEY değerini kontrol edin.",
                    404 => "Yapay zeka modeli adresi bulunamadı. .env dosyasındaki LLM_BASE_URL değerini kontrol edin.",
                    _ => "Yapay zeka modeli hata döndürdü.",
                };
                match provider_message(body) {
                    Some(detail) => format!("{hint} (HTTP {status}: {detail})"),
                    None => format!("{hint} (HTTP {status})"),
                }
            }
            AppError::Agent(AgentError::Http(e)) if e.is_timeout() => {
                "Model 2 dakika içinde cevap vermedi; şu an kapalı ya da çok yoğun olabilir. Biraz sonra tekrar deneyin.".to_owned()
            }
            AppError::Agent(AgentError::Http(_)) => {
                "LLM sağlayıcısına bağlanılamadı. İnternet bağlantısını ve LLM_BASE_URL değerini kontrol edin.".to_owned()
            }
            other => other.to_string(),
        }
    }
}

/// Sağlayıcının hata gövdesinden (`{"error":{"message":..}}` veya bunun dizisi) mesajı çıkarır.
fn provider_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = match &value {
        serde_json::Value::Array(items) => items.first()?.get("error")?,
        other => other.get("error")?,
    };
    error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| error.as_str())
        .map(str::to_owned)
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code) = match &self {
            AppError::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            AppError::Multipart(e) => (e.status(), "invalid_multipart"),
            AppError::Agent(e) => match e {
                AgentError::UnsupportedMediaType(_) => {
                    (StatusCode::BAD_REQUEST, "unsupported_media_type")
                }
                AgentError::InvalidImage(_) => (StatusCode::BAD_REQUEST, "invalid_image"),
                AgentError::Http(err) if err.is_timeout() => {
                    (StatusCode::GATEWAY_TIMEOUT, "llm_timeout")
                }
                AgentError::Upstream { status: 429, .. } => {
                    (StatusCode::TOO_MANY_REQUESTS, "llm_rate_limited")
                }
                AgentError::Upstream { status: 503, .. } => {
                    (StatusCode::SERVICE_UNAVAILABLE, "llm_busy")
                }
                AgentError::Http(_) | AgentError::Upstream { .. } => {
                    (StatusCode::BAD_GATEWAY, "llm_upstream_error")
                }
                AgentError::InvalidResponse(_) => (StatusCode::BAD_GATEWAY, "llm_invalid_response"),
                AgentError::SchemaValidation(_) => {
                    (StatusCode::UNPROCESSABLE_ENTITY, "llm_schema_validation_failed")
                }
            },
        };

        if status.is_server_error() {
            tracing::error!(error = %self, "istek başarısız");
        } else {
            tracing::warn!(error = %self, "istek reddedildi");
        }

        let body = ErrorResponse {
            error: code.to_owned(),
            message: self.user_message(),
        };
        (status, Json(body)).into_response()
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("hata: {e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // .env dosyası yoksa sorun değil; ortam değişkenleri doğrudan da verilebilir.
    if let Err(e) = dotenvy::dotenv() {
        if !e.not_found() {
            return Err(format!(".env okunamadı: {e}").into());
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = llm::config_from_env().map_err(|e| {
        format!("{e}. .env dosyasında LLM_BASE_URL, LLM_API_KEY ve LLM_MODEL satırları dolu olmalı (örnek: .env.example).")
    })?;
    tracing::info!(
        model = %config.model,
        base_url = %config.base_url,
        format = ?config.api_format,
        "yapay zeka modeli hazır"
    );
    let agent = CardAgent::new(config)?;
    // CRM ayarları: anahtarın kendisini değil, sadece var olup olmadığını log'a yazarız.
    let crm = CrmClient::from_env()?;
    if crm.is_configured() {
        tracing::info!("CRM anahtarı bulundu: \"CRM'e gönder\" butonu çalışır");
    } else {
        tracing::info!("CRM_API_KEY yok: \"CRM'e gönder\" butonu uyarı gösterecek");
    }
    let agent = Arc::new(agent);
    let state = AppState {
        agent,
        crm: Arc::new(crm),
        in_flight: Arc::default(),
    };
    // Arka planda CRM bağlantısını ısıt (hesap türlerini oku); sunucunun açılmasını bekletmez.
    let warm = state.crm.clone();
    tokio::spawn(async move { warm.warm_up().await });

    let app = build_app(state);

    // Güvenlik: varsayılan olarak SADECE bu bilgisayardan erişilir. Telefondan (aynı Wi-Fi) kullanmak için
    // .env'e BIND_ADDR=0.0.0.0:8000 yazın; o zaman aynı ağdaki herkes sayfayı açabilir.
    let addr: SocketAddr = std::env::var("BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8000".to_owned())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("dinleniyor: http://{addr}");
    tracing::info!("tarayıcıda açın: http://localhost:{}", addr.port());
    if addr.ip().is_unspecified() {
        tracing::warn!(
            "BIND_ADDR tüm ağa açık: aynı Wi-Fi'deki herkes bu sayfayı açıp CRM'e hesap ekleyebilir. \
             Sadece güvendiğiniz ağda kullanın."
        );
    }

    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// Tüm adresleri (route) ve güvenlik katmanlarını kurar.
fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/extract-card", post(extract_card))
        .route("/chat", post(chat))
        .route("/transcribe", post(transcribe))
        // Yeni: formdaki hesabı CRM'de oluşturur (sadece butona basılınca çağrılır).
        .route("/api/crm/create", post(crm_create))
        // Onay penceresi açılırken: aynı hesap var mı, alan adı/telefon güvenilir mi? (sadece okur)
        .route("/api/crm/check", post(crm_check))
        // Hesap oluştuktan sonra "yapay zeka ile zenginleştir" (CRM'in Enrich with AI adımları)
        .route("/api/crm/enrich", post(crm_enrich))
        // Kart okununca: resmi siteyi bul/doğrula ve şirket açıklaması yaz (sadece okur, hiçbir yere göndermez)
        .route("/api/research", post(research))
        // Fırsat: CRM'de hesaba bağlı fırsat oluşturur (sadece kullanıcı isteyince çağrılır).
        .route("/api/crm/opportunity", post(crm_opportunity))
        // Fırsat formundaki "Hesap" kutusu: hesapları adla arar (sadece okur).
        .route("/api/crm/accounts/search", post(crm_account_search))
        // Model seçimi (sohbet, araştırma, etiket, ses düzeltme için)
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        // Güvenlik: Host/Origin kontrolü, hız sınırı, güvenlik başlıkları (src/guard.rs).
        .layer(axum::middleware::from_fn(guard::guard))
        .with_state(state)
}

async fn shutdown_signal() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        tracing::error!("Ctrl+C sinyali dinlenemedi: {e}");
        // Sinyal dinlenemiyorsa sunucuyu kapatma; sonsuza dek bekle.
        std::future::pending::<()>().await;
    }
    tracing::info!("kapatılıyor");
}

async fn index() -> Html<&'static str> {
    Html(index_page())
}

/// Sayfaya CRM web arayüzünün adresini (.env: CRM_WEB_URL) yerleştirir; sadece http(s) adresi kabul edilir.
fn index_page() -> &'static str {
    static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PAGE.get_or_init(|| {
        let url = llm::env_any(&["CRM_WEB_URL"])
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .filter(|u| !u.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\\' | '<' | '>')))
            .unwrap_or_default();
        INDEX_HTML.replace("__CRM_WEB_URL__", &url)
    })
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

async fn not_found() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: "not_found".to_owned(),
            message: "endpoint bulunamadı".to_owned(),
        }),
    )
}

/// `POST /extract-card` — multipart: bir veya daha fazla görsel (alan adı fark etmez, ör. `image`).
/// Aynı kartvizitin tüm görselleri tek bir sonuçta birleştirilir.
async fn extract_card(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<BusinessCard>, AppError> {
    let mut images: Vec<CardImage> = Vec::new();
    while let Some(field) = multipart.next_field().await? {
        let name = field.name().unwrap_or_default().to_owned();
        // Görsel olmayan alanları yok say.
        if field.file_name().is_none() && !field.content_type().is_some_and(|c| c.starts_with("image/")) {
            continue;
        }
        if images.len() >= MAX_CHAT_IMAGES {
            return Err(AppError::BadRequest(format!(
                "en fazla {MAX_CHAT_IMAGES} görsel gönderilebilir"
            )));
        }
        let declared = field.content_type().map(str::to_owned);
        let bytes = field.bytes().await?;
        images.push(CardImage::validate(&name, declared.as_deref(), bytes.to_vec())?);
    }
    if images.is_empty() {
        return Err(AppError::BadRequest("en az bir görsel gerekli".to_owned()));
    }

    tracing::info!(images = images.len(), "kartvizit işleniyor");

    let started = std::time::Instant::now();
    let card = state.agent.extract(&images).await?;
    tracing::info!(model = llm::model_id(), ms = started.elapsed().as_millis() as u64, "kart okundu");
    Ok(Json(card))
}

/// `POST /chat` — multipart: `message` (metin), `history` (JSON dizi), `web_search` (yok sayılır, web araması kapalı),
/// `image` (0-4 adet), `audio` (0-1 adet, tercihen WAV).
async fn chat(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<ChatResponse>, AppError> {
    // Web araması kapalı (kullanıcı kararı): model sadece kendi bilgisiyle cevap verir.
    let mut req = ChatRequest {
        web_search: false,
        ..Default::default()
    };

    while let Some(field) = multipart.next_field().await? {
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "message" => req.message = limit_text("message", field.text().await?)?,
            "form" => req.form_state = Some(limit_text("form", field.text().await?)?),
            "history" => {
                let text = field.text().await?;
                if text.chars().count() > MAX_TEXT_CHARS * 4 {
                    return Err(AppError::BadRequest("'history' alanı çok uzun".into()));
                }
                if !text.trim().is_empty() {
                    req.history = serde_json::from_str::<Vec<HistoryItem>>(&text).map_err(|e| {
                        AppError::BadRequest(format!("'history' geçerli JSON değil: {e}"))
                    })?;
                }
            }
            // Web araması kapalı; sayfadan gelen alan yok sayılır.
            "web_search" => {
                let _ = field.text().await?;
            }
            "image" => {
                if req.images.len() >= MAX_CHAT_IMAGES {
                    return Err(AppError::BadRequest(format!(
                        "bir mesaja en fazla {MAX_CHAT_IMAGES} fotoğraf eklenebilir"
                    )));
                }
                let declared = field.content_type().map(str::to_owned);
                let bytes = field.bytes().await?;
                req.images
                    .push(CardImage::validate("image", declared.as_deref(), bytes.to_vec())?);
            }
            "audio" => {
                if req.audio.is_some() {
                    return Err(AppError::BadRequest("en fazla bir ses kaydı gönderilebilir".into()));
                }
                let declared = field.content_type().map(str::to_owned);
                let bytes = field.bytes().await?;
                req.audio = Some(ChatAudio::validate(declared.as_deref(), bytes.to_vec())?);
            }
            _ => continue,
        }
    }

    if req.message.trim().is_empty() && req.images.is_empty() && req.audio.is_none() {
        return Err(AppError::BadRequest(
            "Boş mesaj: bir şey yazın, fotoğraf ekleyin veya ses kaydedin.".into(),
        ));
    }

    tracing::info!(
        chars = req.message.chars().count(),
        history = req.history.len(),
        images = req.images.len(),
        audio_bytes = req.audio.as_ref().map(|a| a.bytes.len()),
        web_search = req.web_search,
        "sohbet mesajı işleniyor"
    );

    // Her şey yapay zeka modeli ile (fotoğraf dahil). Ham ses dosyası desteklenmiyor: konuşmayı tarayıcı yazıya çevirir.
    if req.audio.is_some() {
        return Err(AppError::BadRequest(
            "Ses dosyası işlenemiyor (Yapay zeka modeli ses dinleyemiyor). Mikrofona basıp konuşun; Chrome yazıya çevirir.".into(),
        ));
    }
    let started = std::time::Instant::now();
    let mut resp = state.agent.chat(req).await?;
    resp.model = Some(llm::model_label().to_owned());
    resp.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    resp.cost_usd = llm::cost_usd(resp.tokens_in.unwrap_or(0), resp.tokens_out.unwrap_or(0));
    tracing::info!(model = llm::model_id(), ms = resp.elapsed_ms, tokens_in = resp.tokens_in, tokens_out = resp.tokens_out, "sohbet cevabı");
    Ok(Json(resp))
}

/// `POST /transcribe` — multipart: `audio` (opsiyonel, tercihen WAV), `hint` (tarayıcının canlı yazısı),
/// `context` (bağlam). Sesi/yazıyı düzeltilmiş metne çevirir, `{ "text": ... }` döner.
async fn transcribe(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<TranscribeResponse>, AppError> {
    let mut audio: Option<ChatAudio> = None;
    let mut hint = String::new();
    let mut context = String::new();
    while let Some(field) = multipart.next_field().await? {
        match field.name() {
            Some("audio") => {
                let declared = field.content_type().map(str::to_owned);
                let bytes = field.bytes().await?;
                audio = Some(ChatAudio::validate(declared.as_deref(), bytes.to_vec())?);
            }
            Some("hint") => hint = limit_text("hint", field.text().await?)?,
            Some("context") => context = limit_text("context", field.text().await?)?,
            _ => continue,
        }
    }
    if audio.is_none() && hint.trim().is_empty() {
        return Err(AppError::BadRequest("'audio' veya 'hint' alanı gerekli".into()));
    }
    tracing::info!(
        audio_bytes = audio.as_ref().map(|a| a.bytes.len()),
        hint_chars = hint.chars().count(),
        "konuşma yazıya çevriliyor/düzeltiliyor"
    );
    if hint.trim().is_empty() {
        return Err(AppError::BadRequest(
            "Konuşma yazıya çevrilemedi. Mikrofona tekrar basıp yeniden konuşun.".into(),
        ));
    }
    // CRM'deki hesap adlarından bu konuşmada geçenlere benzeyenler: model doğru yazımı kullansın
    // (ör. "Softo Diff IQ" → "softodeviq"). Sadece hafızadaki listeye bakar, beklemez.
    let known = state.crm.known_names_in(&hint);
    if !known.is_empty() {
        tracing::info!(names = ?known, "konuşmada bilinen hesap adı geçiyor olabilir");
        context.push_str(&format!(
            "\nCRM'deki müşteri adları (konuşmada bunlardan biri farklı duyulmuş olabilir; benzer duyulan adı TAM bu yazımla yaz): {}",
            known.join(", ")
        ));
    }
    let started = std::time::Instant::now();
    // Tarayıcının yazıya döktüğü metni yapay zeka modeli düzeltir (ses dosyası kullanılmaz).
    let text = state.agent.transcribe(None, &hint, &context).await?;
    tracing::info!(model = llm::model_id(), ms = started.elapsed().as_millis() as u64, "konuşma düzeltildi");
    Ok(Json(TranscribeResponse { text }))
}

/// `POST /api/crm/create` — JSON gövde: `{ "name": ..., "account_type": "corporate"|"individual", ... }`.
/// Asıl iş `src/crm.rs` içinde; burası sadece isteği oraya iletir.
async fn crm_create(
    State(state): State<AppState>,
    Json(req): Json<CrmCreateRequest>,
) -> Result<Json<CrmCreateResponse>, CrmError> {
    let Some(_lock) = InFlight::acquire(&state.in_flight, &req.name) else {
        return Err(CrmError::BadRequest(
            "Bu hesap şu anda zaten CRM'e gönderiliyor. Çift kayıt olmasın diye ikinci gönderim yapılmadı; sonucu bekleyin.".into(),
        ));
    };
    let created = state.crm.create_account(req).await?;
    Ok(Json(created))
}

/// `POST /api/crm/opportunity` — `{ "crm_account_id": ..., "name": ..., "stage": "lead", ... }`.
async fn crm_opportunity(
    State(state): State<AppState>,
    Json(req): Json<OppCreateRequest>,
) -> Result<Json<OppCreateResponse>, CrmError> {
    let lock_key = format!("fırsat:{}:{}", req.crm_account_id.trim(), req.name);
    let Some(_lock) = InFlight::acquire(&state.in_flight, &lock_key) else {
        return Err(CrmError::BadRequest(
            "Bu fırsat şu anda zaten CRM'e gönderiliyor. Çift kayıt olmasın diye ikinci gönderim yapılmadı; sonucu bekleyin.".into(),
        ));
    };
    Ok(Json(state.crm.create_opportunity(req).await?))
}

#[derive(serde::Deserialize)]
struct AccountSearchRequest {
    q: String,
}

/// `POST /api/crm/accounts/search` — `{ "q": "merc" }` → `{ "items": [{id, name}], ... }`.
async fn crm_account_search(
    State(state): State<AppState>,
    Json(req): Json<AccountSearchRequest>,
) -> Json<AccountSearchResponse> {
    let q: String = req.q.chars().take(100).collect();
    Json(state.crm.search_accounts(&q).await)
}

/// `POST /api/crm/enrich` — `{ "id": "<hesap id>", "domain_name": ..., "description": ... }`.
/// Hesap oluştuktan sonra tarayıcı ayrıca çağırır; başarısız olsa da hesap yerinde kalır.
async fn crm_enrich(
    State(state): State<AppState>,
    Json(req): Json<enrich::EnrichRequest>,
) -> Json<enrich::EnrichResponse> {
    let lock_key = format!("zenginleştirme:{}", req.id.trim());
    let Some(_lock) = InFlight::acquire(&state.in_flight, &lock_key) else {
        return Json(enrich::EnrichResponse {
            status: "skipped",
            reason: Some("busy"),
            message: "Bu hesap şu anda zaten zenginleştiriliyor.".into(),
            ..Default::default()
        });
    };
    Json(state.crm.enrich_account(req).await)
}

/// `POST /api/crm/check` — göndermeden önce kontrol (CRM'de hiçbir şey oluşturmaz).
async fn crm_check(
    State(state): State<AppState>,
    Json(req): Json<CrmCheckRequest>,
) -> Json<CrmCheckResponse> {
    Json(state.crm.check(req).await)
}

/// `POST /api/research` — `{ "name": "Canva", "card_domain": null }` → resmi site + açıklama.
async fn research(
    State(state): State<AppState>,
    Json(req): Json<research::ResearchRequest>,
) -> Json<serde_json::Value> {
    if req.name.chars().count() > 200 || req.card_domain.as_deref().is_some_and(|d| d.len() > 253) {
        return Json(serde_json::to_value(research::ResearchResponse {
            notes: vec!["Şirket adı veya alan adı çok uzun; araştırma yapılmadı.".into()],
            ..Default::default()
        }).unwrap_or_default());
    }
    let Some(web) = chat::web_tools() else {
        return Json(serde_json::to_value(research::ResearchResponse {
            notes: vec!["Web araçları başlatılamadı.".into()],
            ..Default::default()
        }).unwrap_or_default());
    };
    let started = std::time::Instant::now();
    let resp = state.agent.research_company(web, req).await;
    let mut value = serde_json::to_value(&resp).unwrap_or_default();
    value["model"] = serde_json::json!(llm::model_label());
    value["elapsed_ms"] = serde_json::json!(started.elapsed().as_millis() as u64);
    Json(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// LLM'e ve CRM'e ASLA gitmeyen test uygulaması (anahtar yok, LLM adresi kapalı bir port).
    fn test_app() -> Router {
        std::env::remove_var("CRM_API_KEY");
        let cfg = crate::agent::AgentConfig {
            api_key: "test".into(),
            base_url: "http://127.0.0.1:9".into(),
            model: "test-model".into(),
            api_format: crate::agent::ApiFormat::OpenAi,
            response_format: crate::agent::ResponseFormat::JsonObject,
            timeout: std::time::Duration::from_secs(1),
            max_retries: 0,
        };
        std::env::remove_var("LLM_API_KEY");
        let agent = Arc::new(CardAgent::new(cfg).expect("agent"));
        let state = AppState {
            agent,
            crm: Arc::new(CrmClient::from_env().expect("crm")),
            in_flight: Arc::default(),
        };
        build_app(state)
    }

    async fn call(req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
        let resp = test_app().oneshot(req).await.expect("cevap");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024).await.expect("gövde");
        (status, headers, String::from_utf8_lossy(&bytes).into_owned())
    }

    fn multipart(parts: &[(&str, &str, &str, &[u8])]) -> (String, Vec<u8>) {
        let boundary = "XBOUNDARYX";
        let mut body = Vec::new();
        for (name, filename, ctype, data) in parts {
            body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {ctype}\r\n\r\n").as_bytes());
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        (format!("multipart/form-data; boundary={boundary}"), body)
    }

    #[tokio::test]
    async fn ana_sayfa_ve_guvenlik_basliklari() {
        let (st, h, body) = call(Request::get("/").header("host", "localhost:8000").body(Body::empty()).unwrap()).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body.contains("<html"));
        assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(h.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(h.get("referrer-policy").unwrap(), "no-referrer");
        // Sayfada hiçbir anahtar yok.
        assert!(!body.contains("CRM_API_KEY=") && !body.to_lowercase().contains("bearer "));
    }

    #[tokio::test]
    async fn health_calisir() {
        let (st, _, body) = call(Request::get("/health").header("host", "127.0.0.1:8000").body(Body::empty()).unwrap()).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body.contains("\"ok\""));
    }

    #[tokio::test]
    async fn yabanci_host_reddedilir() {
        let (st, _, body) = call(Request::get("/health").header("host", "evil.example:8000").body(Body::empty()).unwrap()).await;
        assert_eq!(st, StatusCode::MISDIRECTED_REQUEST);
        assert!(body.contains("host_not_allowed"));
    }

    #[tokio::test]
    async fn baska_siteden_post_reddedilir() {
        let req = Request::post("/api/crm/create")
            .header("host", "localhost:8000")
            .header("origin", "https://evil.example")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"X"}"#))
            .unwrap();
        let (st, _, body) = call(req).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert!(body.contains("cross_origin"));
    }

    #[tokio::test]
    async fn crm_anahtarsiz_anlasilir_hata() {
        let req = Request::post("/api/crm/create")
            .header("host", "localhost:8000")
            .header("origin", "http://localhost:8000")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"Deneme A.Ş."}"#))
            .unwrap();
        let (st, _, body) = call(req).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("crm_not_configured"));
    }

    #[tokio::test]
    async fn bos_kart_istegi_400() {
        let (ct, body) = multipart(&[]);
        let req = Request::post("/extract-card").header("host", "localhost").header("content-type", ct).body(Body::from(body)).unwrap();
        let (st, _, body) = call(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body.contains("bad_request"));
    }

    #[tokio::test]
    async fn sahte_gorsel_reddedilir() {
        let (ct, body) = multipart(&[("image", "kart.jpg", "image/jpeg", b"<script>alert(1)</script>")]);
        let req = Request::post("/extract-card").header("host", "localhost").header("content-type", ct).body(Body::from(body)).unwrap();
        let (st, _, body) = call(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body.contains("unsupported_media_type"));
    }

    #[tokio::test]
    async fn gif_reddedilir() {
        let (ct, body) = multipart(&[("image", "logo.gif", "image/gif", b"GIF89a....")]);
        let req = Request::post("/extract-card").header("host", "localhost").header("content-type", ct).body(Body::from(body)).unwrap();
        let (st, _, _) = call(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn cok_fazla_gorsel_reddedilir() {
        let png: &[u8] = b"\x89PNG\r\n\x1a\n0000";
        let parts: Vec<(&str, &str, &str, &[u8])> = (0..11).map(|_| ("image", "a.png", "image/png", png)).collect();
        let (ct, body) = multipart(&parts);
        let req = Request::post("/extract-card").header("host", "localhost").header("content-type", ct).body(Body::from(body)).unwrap();
        let (st, _, body) = call(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body.contains("en fazla"));
    }

    #[tokio::test]
    async fn buyuk_gonderi_reddedilir() {
        let big = vec![b'a'; MAX_BODY_BYTES + 1024];
        let (ct, body) = multipart(&[("image", "a.png", "image/png", &big)]);
        let req = Request::post("/extract-card").header("host", "localhost").header("content-type", ct).body(Body::from(body)).unwrap();
        let (st, _, _) = call(req).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn bos_sohbet_400() {
        let (ct, body) = multipart(&[]);
        let req = Request::post("/chat").header("host", "localhost").header("content-type", ct).body(Body::from(body)).unwrap();
        let (st, _, _) = call(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn cok_uzun_mesaj_reddedilir() {
        let long = "a".repeat(MAX_TEXT_CHARS + 1);
        let boundary = "XB";
        let body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"message\"\r\n\r\n{long}\r\n--{boundary}--\r\n");
        let req = Request::post("/chat").header("host", "localhost").header("content-type", format!("multipart/form-data; boundary={boundary}")).body(Body::from(body)).unwrap();
        let (st, _, body) = call(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body.contains("çok uzun"));
    }

    #[tokio::test]
    async fn bilinmeyen_adres_404_json() {
        let (st, _, body) = call(Request::get("/yok").header("host", "localhost").body(Body::empty()).unwrap()).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert!(body.contains("not_found"));
    }

    #[test]
    fn ayni_ad_ayni_anda_iki_kez_gonderilemez() {
        let set = Arc::default();
        let first = InFlight::acquire(&set, "Mercure  Hotel");
        assert!(first.is_some());
        assert!(InFlight::acquire(&set, "mercure hotel").is_none());
        assert!(InFlight::acquire(&set, "Başka Firma").is_some());
        drop(first);
        assert!(InFlight::acquire(&set, "Mercure Hotel").is_some());
    }

    #[test]
    fn saglayici_hata_mesaji() {
        assert_eq!(provider_message(r#"{"error":{"message":"quota"}}"#).as_deref(), Some("quota"));
        assert_eq!(provider_message(r#"[{"error":{"message":"busy"}}]"#).as_deref(), Some("busy"));
        assert_eq!(provider_message("not json"), None);
    }
}
