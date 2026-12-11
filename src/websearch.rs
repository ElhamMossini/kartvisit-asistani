//! Anahtar gerektirmeyen ücretsiz web araması ve sayfa okuma.
//!
//! Gemini 3.x modelleri ücretsiz planda Google aramasını (grounding) desteklemediği için
//! asistan iki "araç" kullanır: `web_search` (DuckDuckGo → Bing → Wikipedia sırasıyla dener)
//! ve `read_webpage` (bir sayfanın metnini okur). Hiçbir API anahtarı gerekmez.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use serde::Serialize;

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";
const MAX_PAGE_BYTES: usize = 1_500_000;
const MAX_PAGE_CHARS: usize = 8000;

/// Arama motorları (DuckDuckGo, DuckDuckGo Lite, Bing, Wikipedia) açık mı?
/// Kapalı (kullanıcı kararı, 2026-12-07): şirket modelleri denenirken dış arama motoru kullanılmaz.
/// Sadece kartvizitteki / şirket adından tahmin edilen sitenin kendisi doğrudan açılır.
pub const SEARCH_ENGINES_ENABLED: bool = false;

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// Alan adı aranan şirket adını içeriyorsa (muhtemel resmi site) true.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub official_site: bool,
}

pub struct WebTools {
    client: reqwest::Client,
    /// Engellenen/cevap vermeyen arama motorları: bu zamana kadar atlanır (ör. DuckDuckGo 403 ya da zaman aşımı).
    cooldown: std::sync::Mutex<std::collections::HashMap<&'static str, tokio::time::Instant>>,
}

/// Bir arama motoru için bekleme sınırı (eskiden 15 sn: DuckDuckGo takılınca her arama çok uzuyordu).
const ENGINE_TIMEOUT: Duration = Duration::from_secs(8);
/// Engelleyen/cevap vermeyen motor bu kadar süre atlanır.
const ENGINE_COOLDOWN: Duration = Duration::from_secs(600);

impl WebTools {
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .user_agent(UA)
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8))
            // Güvenlik (SSRF): her yönlendirme adımı da yerel/özel adres kontrolünden geçer.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("çok fazla yönlendirme")
                } else if let Err(e) = check_public(attempt.url()) {
                    attempt.error(e)
                } else {
                    attempt.follow()
                }
            }))
            // Güvenlik (SSRF): alan adı yerel/özel bir IP'ye çözülürse (ör. 127.0.0.1.nip.io) bağlanılmaz.
            .dns_resolver(Arc::new(PublicOnlyResolver))
            .build()?;
        Ok(Self { client, cooldown: Default::default() })
    }

    /// Bir arama motorunu çağırır: yakın zamanda engellediyse/cevap vermediyse hiç denemez (10 dk),
    /// 8 sn'de cevap vermezse bırakır; 403/429/zaman aşımında motoru 10 dakikalığına devre dışı bırakır.
    async fn guarded<F>(&self, engine: &'static str, fut: F) -> Result<Vec<Hit>, String>
    where
        F: std::future::Future<Output = Result<Vec<Hit>, String>>,
    {
        let now = tokio::time::Instant::now();
        if let Some(until) = self.cooldown.lock().unwrap_or_else(|e| e.into_inner()).get(engine) {
            if *until > now {
                return Err("geçici olarak atlandı (az önce engelledi/cevap vermedi)".into());
            }
        }
        let res = match tokio::time::timeout(ENGINE_TIMEOUT, fut).await {
            Ok(r) => r,
            Err(_) => Err("zaman aşımı".into()),
        };
        if let Err(e) = &res {
            if e.contains("zaman aşımı") || e.contains("403") || e.contains("429") {
                tracing::warn!(engine, error = %e, "arama motoru 10 dakika atlanacak");
                self.cooldown.lock().unwrap_or_else(|e| e.into_inner()).insert(engine, now + ENGINE_COOLDOWN);
            }
        }
        res
    }

    /// Web'de arar. Sırasıyla DuckDuckGo, Bing ve Wikipedia denenir; ilk sonuç veren kullanılır.
    /// `SEARCH_ENGINES_ENABLED` kapalıyken hiçbir arama motoruna gidilmez, boş liste döner.
    pub async fn search(&self, query: &str) -> Result<Vec<Hit>, String> {
        let query = query.trim();
        if query.is_empty() {
            return Err("boş arama".into());
        }
        if !SEARCH_ENGINES_ENABLED {
            return Ok(Vec::new());
        }
        let mut errors = Vec::new();

        match self.guarded("DuckDuckGo", self.duckduckgo(query)).await {
            Ok(h) if !h.is_empty() => return Ok(h),
            Ok(_) => errors.push("DuckDuckGo: sonuç yok".to_owned()),
            Err(e) => errors.push(format!("DuckDuckGo: {e}")),
        }
        match self.guarded("Bing", self.bing(query)).await {
            Ok(h) if !h.is_empty() => return Ok(h),
            Ok(_) => errors.push("Bing: sonuç yok".to_owned()),
            Err(e) => errors.push(format!("Bing: {e}")),
        }
        for lang in ["tr", "en"] {
            match self.wikipedia(query, lang).await {
                Ok(h) if !h.is_empty() => return Ok(h),
                Ok(_) => errors.push(format!("Wikipedia {lang}: sonuç yok")),
                Err(e) => errors.push(format!("Wikipedia {lang}: {e}")),
            }
        }
        tracing::warn!(query, errors = ?errors, "web araması sonuç vermedi");
        Err(errors.join("; "))
    }

    /// Belirli bir adı (şirket/kişi) arar ve adı tutmayan sonuçları (benzer isimli başka şirketler) eler.
    ///
    /// - Ad boşluk/büyük harf/Türkçe karakterden bağımsız eşleşir: "Plus Clouds" = "PlusClouds" = plusclouds.com.
    /// - Olası siteler doğrudan denenir (bilverasoftware.com, bilvera.com, bilvera.com.tr, ...).
    /// - Birden çok arama motoru (DuckDuckGo, DuckDuckGo Lite, Bing) AYNI ANDA sorgulanır, sonuçlar birleştirilir.
    ///
    /// Dönüş: (eşleşenler, elenen sayısı, eşleşme yoksa aday olabilecek ilk birkaç sonuç).
    pub async fn search_exact(
        &self,
        query: &str,
        exact_name: &str,
    ) -> Result<(Vec<Hit>, usize, Vec<Hit>), String> {
        let tokens = distinctive_tokens(exact_name);
        if tokens.is_empty() {
            return self.search(query).await.map(|h| (h, 0, Vec::new()));
        }
        let name = exact_name.trim().trim_matches('"').to_owned();
        let quoted = if fold(query).contains(&fold(&name)) {
            replace_ci(query, &name, &format!("\"{name}\""))
        } else {
            format!("\"{name}\" {query}")
        };

        // 1) Olası siteleri arka planda dene.
        let mut probes = tokio::task::JoinSet::new();
        for d in candidate_domains(&name) {
            let client = self.client.clone();
            let tokens = tokens.clone();
            probes.spawn(async move { probe_site(client, d, tokens).await });
        }

        // 2) Arama motorlarını aynı anda sorgula: önce tırnaklı tam ad.
        let mut found: Vec<Hit> = Vec::new();
        let mut others: Vec<Hit> = Vec::new();
        let mut dropped = 0usize;
        let mut errors: Vec<String> = Vec::new();
        let queries = [quoted, query.to_owned(), format!("{name} web sitesi")];
        for (i, q) in queries.iter().enumerate() {
            if !SEARCH_ENGINES_ENABLED {
                break;
            }
            let (a, b, c) = tokio::join!(
                self.guarded("DuckDuckGo", self.duckduckgo(q)),
                self.guarded("DuckDuckGo Lite", self.ddg_lite(q)),
                self.guarded("Bing", self.bing(q))
            );
            for (engine, res) in [("DuckDuckGo", a), ("DuckDuckGo Lite", b), ("Bing", c)] {
                match res {
                    Ok(hits) => {
                        let total = hits.len();
                        let (kept, rest) = split_hits(hits, &tokens);
                        dropped += total - kept.len();
                        merge_hits(&mut found, kept);
                        merge_hits(&mut others, rest);
                    }
                    Err(e) => errors.push(format!("{engine}: {e}")),
                }
            }
            // Yeterince eşleşme varsa diğer sorgulara gerek yok.
            if found.len() >= 3 || (i >= 1 && !found.is_empty()) {
                break;
            }
        }

        // 3) Site denemelerini topla (en fazla ~7 sn).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
        while let Ok(Some(res)) = tokio::time::timeout_at(deadline, probes.join_next()).await {
            if let Ok(Some(hit)) = res {
                merge_hits(&mut found, vec![hit]);
            }
        }
        probes.abort_all();

        // 4) Hâlâ yoksa Wikipedia.
        if found.is_empty() && SEARCH_ENGINES_ENABLED {
            for lang in ["tr", "en"] {
                if let Ok(hits) = self.wikipedia(&name, lang).await {
                    let (kept, rest) = split_hits(hits, &tokens);
                    merge_hits(&mut found, kept);
                    merge_hits(&mut others, rest);
                }
            }
        }

        found.sort_by_key(|h| !h.official_site);
        found.truncate(8);
        if found.is_empty() {
            tracing::warn!(name = %name, errors = ?errors, others = others.len(), "tam eşleşme bulunamadı");
            if others.is_empty() && !errors.is_empty() {
                return Err(errors.join("; "));
            }
        }
        let candidates = if found.is_empty() { others.into_iter().take(4).collect() } else { Vec::new() };
        Ok((found, dropped, candidates))
    }

    async fn ddg_lite(&self, query: &str) -> Result<Vec<Hit>, String> {
        let html = self
            .get_text(
                self.client
                    .post("https://lite.duckduckgo.com/lite/")
                    .header("Accept-Language", "tr-TR,tr;q=0.9,en;q=0.8")
                    .form(&[("q", query), ("kl", "tr-tr")]),
            )
            .await?;
        Ok(parse_ddg_lite(&html))
    }

    async fn get_text(&self, req: reqwest::RequestBuilder) -> Result<String, String> {
        fetch_text(req).await
    }

    async fn duckduckgo(&self, query: &str) -> Result<Vec<Hit>, String> {
        let html = self
            .get_text(
                self.client
                    .post("https://html.duckduckgo.com/html/")
                    .header("Accept-Language", "tr-TR,tr;q=0.9,en;q=0.8")
                    .form(&[("q", query), ("kl", "tr-tr")]),
            )
            .await?;
        Ok(parse_duckduckgo(&html))
    }

    async fn bing(&self, query: &str) -> Result<Vec<Hit>, String> {
        let html = self
            .get_text(
                self.client
                    .get("https://www.bing.com/search")
                    .header("Accept-Language", "tr-TR,tr;q=0.9,en;q=0.8")
                    .query(&[("q", query), ("setlang", "tr")]),
            )
            .await?;
        Ok(parse_bing(&html))
    }

    async fn wikipedia(&self, query: &str, lang: &str) -> Result<Vec<Hit>, String> {
        let url = format!("https://{lang}.wikipedia.org/w/api.php");
        let text = self
            .get_text(self.client.get(&url).query(&[
                ("action", "query"),
                ("list", "search"),
                ("srsearch", query),
                ("srlimit", "5"),
                ("format", "json"),
            ]))
            .await?;
        let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let items = v
            .pointer("/query/search")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|it| {
                let title = it.get("title")?.as_str()?.to_owned();
                let snippet = html_to_text(it.get("snippet").and_then(|s| s.as_str()).unwrap_or(""));
                let url = format!(
                    "https://{lang}.wikipedia.org/wiki/{}",
                    title.replace(' ', "_")
                );
                Some(Hit { title, url, snippet, official_site: false })
            })
            .collect())
    }

    /// Bir web sayfasını indirip düz metne çevirir (en fazla ~8000 karakter).
    pub async fn read_page(&self, url: &str) -> Result<(String, String), String> {
        let url = url.trim();
        let url = if url.starts_with("http://") || url.starts_with("https://") {
            url.to_owned()
        } else {
            format!("https://{url}")
        };
        let parsed = reqwest::Url::parse(&url).map_err(|_| "geçersiz adres".to_owned())?;
        check_public(&parsed)?;
        let html = self
            .get_text(
                self.client
                    .get(parsed)
                    .header("Accept-Language", "tr-TR,tr;q=0.9,en;q=0.8"),
            )
            .await?;
        let title = extract_between_ci(&html, "<title", "</title>")
            .map(|t| html_to_text(t.split_once('>').map(|x| x.1).unwrap_or(&t)))
            .unwrap_or_default();
        let mut text = html_to_text(&strip_blocks(&html));
        if text.chars().count() > MAX_PAGE_CHARS {
            text = text.chars().take(MAX_PAGE_CHARS).collect::<String>() + " …";
        }
        Ok((title, text))
    }
}

/// Karşılaştırma için sadeleştirir: küçük harf, Türkçe harfler ASCII'ye, harf/rakam dışı boşluk.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = match c {
            'İ' | 'I' | 'ı' => 'i',
            'Ş' | 'ş' => 's',
            'Ğ' | 'ğ' => 'g',
            'Ü' | 'ü' => 'u',
            'Ö' | 'ö' => 'o',
            'Ç' | 'ç' => 'c',
            'Â' | 'â' => 'a',
            'Î' | 'î' => 'i',
            'Û' | 'û' => 'u',
            other => other.to_lowercase().next().unwrap_or(other),
        };
        out.push(if c.is_alphanumeric() { c } else { ' ' });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Şirket adındaki ayırt edici kelimeler ("software", "yazılım", "a.ş." gibi genel kelimeler hariç).
pub fn distinctive_tokens(name: &str) -> Vec<String> {
    const GENERIC: &[&str] = &[
        "software", "yazilim", "teknoloji", "technology", "technologies", "tech", "bilisim", "sirketi",
        "sirket", "firma", "firmasi", "as", "a", "s", "ltd", "sti", "limited", "inc", "llc", "gmbh", "co",
        "corp", "company", "group", "grup", "holding", "sanayi", "ticaret", "san", "tic", "ve", "and",
        "the", "of", "digital", "dijital", "solutions", "cozumleri", "consulting", "danismanlik",
        "hizmetleri", "services", "global", "turkey", "turkiye", "com", "tr", "net", "org", "www",
    ];
    let mut out: Vec<String> = Vec::new();
    for t in fold(name).split(' ') {
        if t.chars().count() >= 3 && !GENERIC.contains(&t) && !out.iter().any(|o| o == t) {
            out.push(t.to_owned());
        }
    }
    out
}

/// Metin aranan adı içeriyor mu? Boşluk, büyük/küçük harf ve Türkçe karakterden bağımsız:
/// "Plus Clouds" → "plus clouds", "PlusClouds", "plusclouds.com", "PlusCloud" tutar;
/// "Bilvera" → "Nilvera" tutmaz.
pub fn name_matches(text: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let folded = fold(text);
    let words: Vec<&str> = folded.split(' ').filter(|w| !w.is_empty()).collect();
    if tokens.iter().all(|t| words.iter().any(|w| w.starts_with(t.as_str()))) {
        return true;
    }
    let joined = tokens.concat();
    let stem = joined.strip_suffix('s').filter(|s| s.len() >= 4).unwrap_or(&joined);
    for i in 0..words.len() {
        let mut cat = String::new();
        for w in words.iter().skip(i).take(tokens.len().max(1) + 1) {
            cat.push_str(w);
            if cat.starts_with(stem) {
                return true;
            }
            if cat.len() > joined.len() + 2 {
                break;
            }
        }
    }
    false
}

fn is_official(url: &str, tokens: &[String]) -> bool {
    let host = host_of(url);
    let joined = tokens.concat();
    let stem = joined.strip_suffix('s').filter(|s| s.len() >= 4).unwrap_or(&joined);
    host.contains(stem) || tokens.iter().all(|t| host.contains(t.as_str()))
}

/// Sonuçları ikiye ayırır: adı tutanlar (resmi site önde) ve tutmayanlar.
pub fn split_hits(hits: Vec<Hit>, tokens: &[String]) -> (Vec<Hit>, Vec<Hit>) {
    let (mut kept, rest): (Vec<Hit>, Vec<Hit>) = hits
        .into_iter()
        .partition(|h| name_matches(&format!("{} {} {}", h.title, h.url, h.snippet), tokens));
    for h in &mut kept {
        h.official_site = is_official(&h.url, tokens);
    }
    kept.sort_by_key(|h| !h.official_site);
    (kept, rest)
}

/// Sadece adı tutan sonuçları döndürür.
#[cfg(test)]
pub fn filter_hits(hits: Vec<Hit>, tokens: &[String]) -> Vec<Hit> {
    split_hits(hits, tokens).0
}

fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| fold(h).replace(' ', "")))
        .unwrap_or_default()
}

fn replace_ci(hay: &str, needle: &str, with: &str) -> String {
    match find_ci(hay, needle, 0) {
        Some(i) if hay.is_char_boundary(i + needle.len()) => {
            format!("{}{}{}", &hay[..i], with, &hay[i + needle.len()..])
        }
        _ => format!("{with} {hay}"),
    }
}

/// Bir alan adını doğrudan açmayı dener; sayfa adı içeriyorsa (muhtemel resmi) site olarak döner.
async fn probe_site(client: reqwest::Client, domain: String, tokens: Vec<String>) -> Option<Hit> {
    let url = format!("https://{domain}/");
    let html = fetch_text(client.get(&url).timeout(Duration::from_secs(6))).await.ok()?;
    let title = extract_between_ci(&html, "<title", "</title>")
        .map(|t| html_to_text(t.split_once('>').map(|x| x.1).unwrap_or(&t)))
        .unwrap_or_default();
    let text: String = html_to_text(&strip_blocks(&html)).chars().take(3000).collect();
    // Sayfada da ad geçmeli (park edilmiş/boş alan adlarını ele).
    if !name_matches(&format!("{title} {text}"), &tokens) {
        return None;
    }
    let snippet: String = text.chars().take(240).collect();
    Some(Hit {
        title: if title.is_empty() { domain.clone() } else { title },
        url,
        snippet,
        official_site: true,
    })
}

/// Ad için denenecek olası alan adları: tam ad bitişik (bilverasoftware.com) ve ayırt edici kısım
/// (bilvera.com) ile yaygın ekler (.com, .com.tr, .io, .net, yazilim/software/tech).
pub fn candidate_domains(name: &str) -> Vec<String> {
    let full: String = fold(name).replace(' ', "");
    let core: String = distinctive_tokens(name).concat();
    let mut bases: Vec<String> = Vec::new();
    for b in [full, core.clone()] {
        if b.len() >= 3 && !bases.contains(&b) {
            bases.push(b);
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut push = |d: String| {
        if !out.contains(&d) {
            out.push(d);
        }
    };
    for b in &bases {
        for tld in ["com", "com.tr", "io", "net"] {
            push(format!("{b}.{tld}"));
        }
    }
    if !core.is_empty() {
        for suf in ["software", "yazilim", "tech", "teknoloji"] {
            push(format!("{core}{suf}.com"));
        }
        push(format!("{core}yazilim.com.tr"));
    }
    out.truncate(14);
    out
}

fn merge_hits(into: &mut Vec<Hit>, hits: Vec<Hit>) {
    for h in hits {
        if let Some(existing) = into.iter_mut().find(|e| same_page(&e.url, &h.url)) {
            if existing.snippet.is_empty() {
                existing.snippet = h.snippet;
            }
            existing.official_site |= h.official_site;
        } else {
            into.push(h);
        }
    }
}

fn same_page(a: &str, b: &str) -> bool {
    let n = |u: &str| {
        u.trim()
            .trim_end_matches('/')
            .to_ascii_lowercase()
            .replace("https://", "")
            .replace("http://", "")
            .trim_start_matches("www.")
            .to_owned()
    };
    n(a) == n(b)
}

async fn fetch_text(req: reqwest::RequestBuilder) -> Result<String, String> {
    let mut resp = req.send().await.map_err(|e| short_err(&e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| short_err(&e))? {
        buf.extend_from_slice(&chunk);
        if buf.len() > MAX_PAGE_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn short_err(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "zaman aşımı".into()
    } else if e.is_connect() {
        "bağlanılamadı".into()
    } else {
        "istek hatası".into()
    }
}

/// Yerel ağ / bilgisayar adreslerine istek atılmasını engeller (adresin yazılışına bakar).
/// Alan adlarının çözüldüğü IP'ler ayrıca `PublicOnlyResolver` ile kontrol edilir.
fn check_public(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("sadece http/https adresleri okunabilir".into());
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".localhost")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
    {
        return Err("yerel adresler okunamaz".into());
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("yerel ağ adresleri okunamaz".into());
        }
    } else if !host.contains('.') {
        // "intranet", "router" gibi tek kelimelik adlar yerel ağdaki makinelerdir.
        return Err("yerel adresler okunamaz".into());
    }
    Ok(())
}

/// İnternette herkese açık bir IP mi? (özel, loopback, link-local, CGNAT, multicast vb. değil)
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 (CGNAT)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 (ULA)
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 (link-local)
                || (seg0 & 0xffc0) == 0xfec0 // fec0::/10 (eski site-local)
                || (seg0 == 0x2001 && v6.segments()[1] == 0x0db8) // dokümantasyon
                || (seg0 == 0x0064 && v6.segments()[1] == 0xff9b)) // NAT64
        }
    }
}

/// Sadece herkese açık IP'leri döndüren DNS çözücü. Böylece yönlendirmeler veya
/// "DNS rebinding" ile sunucunun kendi bilgisayarına/yerel ağa istek attırılamaz.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| is_public_ip(a.ip()))
                .collect();
            if addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> =
                    format!("{host}: herkese açık bir IP adresi yok (yerel adres engellendi)").into();
                return Err(err);
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

// ---------------- HTML yardımcıları ----------------

fn find_ci(hay: &str, needle: &str, from: usize) -> Option<usize> {
    if from > hay.len() {
        return None;
    }
    let lower = hay.as_bytes()[from..].to_ascii_lowercase();
    let n = needle.to_ascii_lowercase();
    lower
        .windows(n.len().max(1))
        .position(|w| w == n.as_bytes())
        .map(|p| p + from)
}

fn extract_between_ci(hay: &str, start: &str, end: &str) -> Option<String> {
    let s = find_ci(hay, start, 0)?;
    let e = find_ci(hay, end, s + start.len())?;
    hay.get(s + start.len()..e).map(str::to_owned)
}

/// script/style/noscript/svg/head bloklarını atar.
fn strip_blocks(html: &str) -> String {
    let mut out = html.to_owned();
    for tag in ["script", "style", "noscript", "svg", "template", "iframe"] {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut guard = 0;
        while let Some(s) = find_ci(&out, &open, 0) {
            guard += 1;
            if guard > 2000 {
                break;
            }
            let e = find_ci(&out, &close, s).map(|e| e + close.len()).unwrap_or(out.len());
            out.replace_range(s..e, " ");
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest.as_bytes().iter().take(12).position(|b| *b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" | "#x27" => Some('\''),
            "nbsp" => Some(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Etiketleri kaldırır, varlıkları çözer, boşlukları sadeleştirir.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    decode_entities(&out).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn attr(tag: &str, name: &str) -> Option<String> {
    for q in ['"', '\x27'] {
        let key = format!("{name}={q}");
        if let Some(i) = find_ci(tag, &key, 0) {
            let s = i + key.len();
            let e = tag[s..].find(q)? + s;
            return Some(decode_entities(&tag[s..e]));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| v.to_owned())
    })
}

/// DuckDuckGo HTML sonuç sayfasını ayrıştırır.
pub fn parse_duckduckgo(html: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut pos = 0;
    while let Some(a) = find_ci(html, "class=\"result__a\"", pos) {
        let tag_start = html[..a].rfind('<').unwrap_or(a);
        let Some(tag_end) = html[a..].find('>').map(|e| e + a) else { break };
        let Some(close) = find_ci(html, "</a>", tag_end) else { break };
        let tag = &html[tag_start..=tag_end];
        let title = html_to_text(&html[tag_end + 1..close]);
        let mut url = attr(tag, "href").unwrap_or_default();
        if let Some(u) = query_param(&url, "uddg") {
            url = percent_decode(&u);
        }
        if url.starts_with("//") {
            url = format!("https:{url}");
        }
        pos = close;
        let next = find_ci(html, "class=\"result__a\"", pos).unwrap_or(html.len());
        let snippet = find_ci(html, "class=\"result__snippet\"", pos)
            .filter(|s| *s < next)
            .and_then(|s| {
                let gt = html[s..].find('>')? + s + 1;
                let end = find_ci(html, "</a>", gt).or_else(|| find_ci(html, "</div>", gt))?;
                Some(html_to_text(&html[gt..end]))
            })
            .unwrap_or_default();
        // Reklamları atla.
        if url.contains("duckduckgo.com/y.js") || url.is_empty() || title.is_empty() {
            continue;
        }
        hits.push(Hit { title, url, snippet, official_site: false });
        if hits.len() >= 6 {
            break;
        }
    }
    hits
}

/// DuckDuckGo Lite sonuç sayfasını ayrıştırır (bağlantılar `result-link`, özetler `result-snippet`).
pub fn parse_ddg_lite(html: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut pos = 0;
    while let Some(i) = find_ci(html, "result-link", pos) {
        let tag_start = html[..i].rfind('<').unwrap_or(i);
        let Some(tag_end) = html[i..].find('>').map(|e| e + i) else { break };
        let Some(close) = find_ci(html, "</a>", tag_end) else { break };
        pos = close;
        let tag = &html[tag_start..=tag_end];
        if !tag.to_ascii_lowercase().starts_with("<a") {
            continue;
        }
        let mut url = attr(tag, "href").unwrap_or_default();
        if let Some(u) = query_param(&url, "uddg") {
            url = percent_decode(&u);
        }
        if url.starts_with("//") {
            url = format!("https:{url}");
        }
        let title = html_to_text(&html[tag_end + 1..close]);
        let next = find_ci(html, "result-link", pos).unwrap_or(html.len());
        let snippet = find_ci(html, "result-snippet", pos)
            .filter(|s| *s < next)
            .and_then(|s| {
                let gt = html[s..].find('>')? + s + 1;
                let end = find_ci(html, "</td>", gt)?;
                Some(html_to_text(&html[gt..end]))
            })
            .unwrap_or_default();
        if url.starts_with("http") && !title.is_empty() && !url.contains("duckduckgo.com/y.js") {
            hits.push(Hit { title, url, snippet, official_site: false });
        }
        if hits.len() >= 8 {
            break;
        }
    }
    hits
}

/// Bing sonuç sayfasını ayrıştırır.
pub fn parse_bing(html: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    let mut pos = 0;
    while let Some(li) = find_ci(html, "class=\"b_algo", pos) {
        let end = find_ci(html, "class=\"b_algo", li + 10).unwrap_or(html.len());
        let block = &html[li..end];
        pos = li + 10;
        let Some(h2) = find_ci(block, "<h2", 0) else { continue };
        let Some(a) = find_ci(block, "<a ", h2) else { continue };
        let Some(a_end) = block[a..].find('>').map(|e| e + a) else { continue };
        let Some(close) = find_ci(block, "</a>", a_end) else { continue };
        let mut url = attr(&block[a..=a_end], "href").unwrap_or_default();
        if url.contains("bing.com/ck/a") {
            if let Some(u) = query_param(&url, "u") {
                if let Some(b64) = u.strip_prefix("a1") {
                    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
                    if let Ok(bytes) = URL_SAFE_NO_PAD.decode(b64.trim_end_matches('=')) {
                        url = String::from_utf8_lossy(&bytes).into_owned();
                    }
                }
            }
        }
        let title = html_to_text(&block[a_end + 1..close]);
        let snippet = find_ci(block, "<p", close)
            .and_then(|p| {
                let gt = block[p..].find('>')? + p + 1;
                let e = find_ci(block, "</p>", gt)?;
                Some(html_to_text(&block[gt..e]))
            })
            .unwrap_or_default();
        if url.starts_with("http") && !title.is_empty() {
            hits.push(Hit { title, url, snippet, official_site: false });
        }
        if hits.len() >= 6 {
            break;
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ddg() {
        let html = r#"<div class="result"><h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.bilvera.com%2F&amp;rut=abc">Bilvera <b>Software</b></a></h2>
<a class="result__snippet" href="x">Özel yazılım &amp; danışmanlık</a></div>
<div class="result"><a rel="nofollow" class="result__a" href="https://ornek.com/">Örnek</a></div>"#;
        let h = parse_duckduckgo(html);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].url, "https://www.bilvera.com/");
        assert_eq!(h[0].title, "Bilvera Software");
        assert_eq!(h[0].snippet, "Özel yazılım & danışmanlık");
        assert_eq!(h[1].snippet, "");
    }

    #[test]
    fn parses_bing() {
        let html = r#"<li class="b_algo"><h2><a href="https://ornek.com/a" h="x">Örnek <strong>Şirket</strong></a></h2><div class="b_caption"><p>Kısa açıklama.</p></div></li><li class="b_algo"><h2><a href="https://www.bing.com/ck/a?!&&p=1&u=a1aHR0cHM6Ly9iaWx2ZXJhLmNvbS8&ntb=1">B</a></h2></li>"#;
        let h = parse_bing(html);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].title, "Örnek Şirket");
        assert_eq!(h[0].snippet, "Kısa açıklama.");
        assert_eq!(h[1].url, "https://bilvera.com/");
    }

    #[test]
    fn strips_html() {
        let t = html_to_text(&strip_blocks("<html><head><script>var x=1;</script><style>a{}</style></head><body><h1>Merhaba&nbsp;dünya</h1><p>A &#252; B</p></body></html>"));
        assert_eq!(t, "Merhaba dünya A ü B");
    }

    #[test]
    fn blocks_private() {
        for u in [
            "http://localhost:8000",
            "http://127.0.0.1/",
            "http://192.168.1.5/",
            "file:///etc/passwd",
            "http://[::1]/",
            "http://10.0.0.1/",
            "http://172.16.5.4/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.1.1/",
            "http://0.0.0.0/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://router/",
            "http://nas.local/",
            "http://LOCALHOST./",
            "http://2130706433/",
            "http://0x7f000001/",
            "ftp://example.com/",
        ] {
            let p = reqwest::Url::parse(u).expect("url");
            assert!(check_public(&p).is_err(), "{u}");
        }
        assert!(check_public(&reqwest::Url::parse("https://bilvera.com").expect("url")).is_ok());
        assert!(check_public(&reqwest::Url::parse("http://8.8.8.8/").expect("url")).is_ok());
    }

    #[test]
    fn public_ip_rules() {
        let ip = |s: &str| s.parse::<IpAddr>().expect("ip");
        assert!(is_public_ip(ip("1.1.1.1")));
        assert!(is_public_ip(ip("2606:4700::1111")));
        for p in ["127.0.0.5", "10.1.2.3", "192.168.0.1", "169.254.1.1", "100.100.0.1", "224.0.0.1", "::1", "fe80::2", "::ffff:10.0.0.1", "64:ff9b::7f00:1"] {
            assert!(!is_public_ip(ip(p)), "{p}");
        }
    }

    #[tokio::test]
    async fn resolver_rejects_loopback_names() {
        use reqwest::dns::Resolve;
        let name: reqwest::dns::Name = "localhost".parse().expect("name");
        assert!(PublicOnlyResolver.resolve(name).await.is_err());
    }

    #[tokio::test]
    async fn read_page_refuses_local_targets() {
        let web = WebTools::new().expect("client");
        for u in ["http://127.0.0.1:8000/health", "http://localhost:8000/", "http://[::1]:8000/"] {
            assert!(web.read_page(u).await.is_err(), "{u}");
        }
    }

    fn hit(title: &str, url: &str, snippet: &str) -> Hit {
        Hit { title: title.into(), url: url.into(), snippet: snippet.into(), official_site: false }
    }

    #[test]
    fn filters_similar_companies() {
        let tokens = distinctive_tokens("Bilvera Software");
        assert_eq!(tokens, vec!["bilvera".to_owned()]);
        let hits = vec![
            hit("Bilgera Yazılım", "http://bilgera.com.tr/", "Yazılım çözümleri"),
            hit("Nilvera | e-Fatura", "https://www.nilvera.com/", "e-Dönüşüm"),
            hit("Bilvera hakkında haber", "https://haber.com/x", "Bilvera Software yeni ofis"),
            hit("Bilvera Software — Web, Mobil", "https://bilverasoftware.com/", "Web ve mobil"),
        ];
        let kept = filter_hits(hits, &tokens);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].url, "https://bilverasoftware.com/");
        assert!(kept[0].official_site);
        assert!(!kept[1].official_site);
    }

    #[test]
    fn matches_spacing_variants() {
        let t = distinctive_tokens("Plus Clouds");
        assert_eq!(t, vec!["plus".to_owned(), "clouds".to_owned()]);
        assert!(name_matches("PlusClouds | Cloud CRM", &t));
        assert!(name_matches("https://plusclouds.com/", &t));
        assert!(name_matches("Plus Clouds Bilişim", &t));
        assert!(name_matches("pluscloud", &t));
        assert!(!name_matches("PlayStation Plus", &t));
        assert!(!name_matches("TV+ yayın", &t));
        let hits = vec![
            hit("PlayStation Plus", "https://playstation.com/plus", "oyun"),
            hit("PlusClouds", "https://plusclouds.com/", "Bulut ve CRM"),
        ];
        let (kept, rest) = split_hits(hits, &t);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].official_site);
        assert_eq!(rest.len(), 1);
        let b = distinctive_tokens("Bilvera");
        assert!(!name_matches("Nilvera e-Fatura", &b));
    }

    /// Gerileme testi: "Bilvera Software" bilverasoftware.com'u bulmalı, Nilvera/Bilgera'yı elemeli.
    #[test]
    fn bilvera_regression() {
        let t = distinctive_tokens("Bilvera Software");
        let d = candidate_domains("Bilvera Software");
        assert!(d.contains(&"bilverasoftware.com".to_owned()), "{d:?}");
        assert!(d.contains(&"bilvera.com".to_owned()));
        assert!(d.contains(&"bilvera.com.tr".to_owned()));
        let hits = vec![
            hit("Nilvera | e-Fatura ve e-Dönüşüm Çözümleri", "https://www.nilvera.com/", "e-Fatura"),
            hit("Bilgera Yazılım", "http://bilgera.com.tr/", ""),
            hit("Bilvera Software — Web, Mobil Uygulama & Özel Yazılım Çözümleri", "https://bilverasoftware.com/", ""),
            hit("Ana Sayfa", "https://bilverasoftware.com/hakkimizda", "Hakkımızda"),
        ];
        let (kept, rest) = split_hits(hits, &t);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept.iter().all(|h| h.official_site));
        assert_eq!(rest.len(), 2);
        let d2 = candidate_domains("Plus Clouds");
        assert_eq!(d2[0], "plusclouds.com");
    }

    #[test]
    fn parses_ddg_lite() {
        let html = r#"<tr><td><a rel="nofollow" href="https://bilverasoftware.com/" class='result-link'>Bilvera Software</a></td></tr>
<tr><td class='result-snippet'>Web ve <b>mobil</b> uygulama.</td></tr>"#;
        let h = parse_ddg_lite(html);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].url, "https://bilverasoftware.com/");
        assert_eq!(h[0].snippet, "Web ve mobil uygulama.");
    }

    #[test]
    fn folds_turkish() {
        assert_eq!(fold("İSTANBUL Şişecam A.Ş."), "istanbul sisecam a s");
        assert_eq!(distinctive_tokens("Şişecam Sanayi A.Ş."), vec!["sisecam".to_owned()]);
    }

    #[test]
    fn decodes_percent() {
        assert_eq!(percent_decode("https%3A%2F%2Fa.com%2F%C3%BC"), "https://a.com/ü");
    }
}
