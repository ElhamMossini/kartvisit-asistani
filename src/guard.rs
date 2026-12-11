//! Sunucuyu dışarıdan gelen kötüye kullanıma karşı koruyan ara katman (middleware).
//!
//! 1. **Host kontrolü (DNS rebinding):** Sadece `localhost`, IP adresleri, `*.local` ve `.env`'deki
//!    `ALLOWED_HOSTS` ile gelen isteklere cevap verilir. Böylece kötü niyetli bir web sitesi kendi alan adını
//!    127.0.0.1'e çözdürerek bu sunucuyu (ve PlusClouds anahtarını) kullanamaz.
//! 2. **Origin kontrolü (CSRF):** Tarayıcıdan gelen POST istekleri sadece bu sayfanın kendisinden gelebilir.
//!    Başka bir sitedeki gizli form, `/chat` veya `/api/crm/create` çağıramaz.
//! 3. **Hız sınırı:** Aynı IP'den dakikada en fazla `RATE_LIMIT_PER_MIN` POST (varsayılan 120). Ücretsiz
//!    Gemini kotasını ve PlusClouds'u yanlışlıkla/kasıtlı aşırı yüke karşı korur.
//! 4. **Güvenlik başlıkları:** nosniff, çerçeveye gömmeyi engelleme, referrer gizleme.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};

use crate::models::ErrorResponse;

fn reject(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(ErrorResponse { error: code.to_owned(), message: message.to_owned() }),
    )
        .into_response()
}

/// `Host` başlığındaki adı (port olmadan, küçük harf) döndürür.
fn host_name(host: &str) -> String {
    let host = host.trim().to_ascii_lowercase();
    if let Some(rest) = host.strip_prefix('[') {
        // [::1]:8000
        return rest.split(']').next().unwrap_or_default().to_owned();
    }
    match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h.to_owned(),
        _ => host,
    }
}

/// Bu sunucuya hangi adla erişilebilir?
pub fn host_allowed(host: &str, extra: &[String]) -> bool {
    let h = host_name(host);
    let h = h.trim_end_matches('.');
    if h.is_empty() {
        return false;
    }
    h == "localhost"
        || h.parse::<IpAddr>().is_ok()
        || h.ends_with(".local")
        || extra.iter().any(|e| e.eq_ignore_ascii_case(h))
}

/// Tarayıcının gönderdiği `Origin`, sayfanın kendi adresiyle aynı mı?
pub fn origin_matches(origin: &str, host: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    match rest {
        Some(r) => r.trim_end_matches('/').eq_ignore_ascii_case(host.trim()),
        None => false,
    }
}

fn extra_hosts() -> &'static [String] {
    static HOSTS: OnceLock<Vec<String>> = OnceLock::new();
    HOSTS.get_or_init(|| {
        std::env::var("ALLOWED_HOSTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// Basit sabit pencereli hız sınırlayıcı (IP başına, dakikalık).
pub struct RateLimiter {
    limit: u32,
    window: Duration,
    hits: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl RateLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self { limit, window, hits: Mutex::new(HashMap::new()) }
    }

    /// İzin verildiyse `true`.
    pub fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        if self.limit == 0 {
            return true; // 0 = sınırsız
        }
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 10_000 {
            let window = self.window;
            map.retain(|_, (start, _)| now.duration_since(*start) < window);
        }
        let entry = map.entry(ip).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        if entry.1 >= self.limit {
            return false;
        }
        entry.1 += 1;
        true
    }
}

fn limiter() -> &'static RateLimiter {
    static LIMITER: OnceLock<RateLimiter> = OnceLock::new();
    LIMITER.get_or_init(|| {
        let limit = std::env::var("RATE_LIMIT_PER_MIN")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(120);
        RateLimiter::new(limit, Duration::from_secs(60))
    })
}

/// Tüm isteklerden önce çalışan koruma katmanı.
pub async fn guard(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !host_allowed(&host, extra_hosts()) {
        tracing::warn!(host = %host, "izin verilmeyen Host başlığı reddedildi");
        return reject(
            StatusCode::MISDIRECTED_REQUEST,
            "host_not_allowed",
            "Bu sunucuya bu adla erişilemez. localhost ya da IP adresiyle açın (veya .env'de ALLOWED_HOSTS ayarlayın).",
        );
    }

    if req.method() != Method::GET && req.method() != Method::HEAD {
        if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            if !origin_matches(origin, &host) {
                tracing::warn!(origin = %origin, "başka siteden gelen istek reddedildi");
                return reject(
                    StatusCode::FORBIDDEN,
                    "cross_origin",
                    "Başka bir siteden gelen istekler kabul edilmez.",
                );
            }
        }
        let ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        if let Some(ip) = ip {
            if !limiter().allow(ip, Instant::now()) {
                tracing::warn!(%ip, "hız sınırı aşıldı");
                return reject(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    "Çok fazla istek gönderildi. Bir dakika bekleyip tekrar deneyin.",
                );
            }
        }
    }

    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(self), microphone=(self), geolocation=()"),
    );
    // Sayfa sadece kendi sunucumuzla konuşur: araya kötü niyetli bir metin sızsa bile
    // başka bir siteye veri gönderemez, dış betik yükleyemez.
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; object-src 'none'; \
             base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostlar() {
        let none: Vec<String> = vec![];
        for ok in ["localhost:8000", "127.0.0.1:8000", "[::1]:8000", "192.168.1.20:8000", "macbook.local:8000", "localhost"] {
            assert!(host_allowed(ok, &none), "{ok}");
        }
        for bad in ["evil.com", "evil.com:8000", "127.0.0.1.nip.io:8000", "", "localhost.evil.com"] {
            assert!(!host_allowed(bad, &none), "{bad}");
        }
        assert!(host_allowed("kartvizit.sirket.lan:8000", &["kartvizit.sirket.lan".to_owned()]));
    }

    #[test]
    fn originler() {
        assert!(origin_matches("http://localhost:8000", "localhost:8000"));
        assert!(origin_matches("http://192.168.1.20:8000", "192.168.1.20:8000"));
        assert!(!origin_matches("https://evil.com", "localhost:8000"));
        assert!(!origin_matches("null", "localhost:8000"));
        assert!(!origin_matches("http://localhost:8000.evil.com", "localhost:8000"));
    }

    #[test]
    fn hiz_siniri() {
        let rl = RateLimiter::new(3, Duration::from_secs(60));
        let ip: IpAddr = "10.0.0.1".parse().expect("ip");
        let other: IpAddr = "10.0.0.2".parse().expect("ip");
        let t = Instant::now();
        assert!(rl.allow(ip, t) && rl.allow(ip, t) && rl.allow(ip, t));
        assert!(!rl.allow(ip, t));
        assert!(rl.allow(other, t));
        assert!(rl.allow(ip, t + Duration::from_secs(61)));
    }
}
