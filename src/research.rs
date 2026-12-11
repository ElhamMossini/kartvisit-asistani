//! Şirket araştırması: resmi web sitesini bulup DOĞRULAR ve siteden kısa bir Türkçe açıklama yazar.
//!
//! Kartvizit okununca sayfa `POST /api/research` çağırır. Akış:
//!   1. Kartta site/e-posta alan adı varsa onu kullanırız (kart esas alınır).
//!   2. Yoksa web'de ararız; sadece alan adı şirketin adını içeren sonuçlar aday olur
//!      (softonic, wikipedia, linkedin gibi siteler hiç aday olmaz).
//!   3. Adayın ana sayfasını açarız: sayfa başlığında/metninde şirket adı geçmiyorsa reddederiz.
//!   4. Doğrulanan sitenin metninden LLM'e 2-4 cümlelik şirket açıklaması yazdırırız.
//!
//! Doğrulanamayan hiçbir tahmin forma yazılmaz; sebebi kullanıcıya söylenir.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    agent::{truncate, ApiFormat, CardAgent},
    crm::{domain_problem, phone_problem},
    websearch::{distinctive_tokens, fold, name_matches, Hit, WebTools},
};

/// En fazla kaç aday site açılıp kontrol edilsin.
const MAX_CANDIDATES: usize = 4;

/// Tarayıcıdan gelen istek.
#[derive(Debug, Deserialize)]
pub struct ResearchRequest {
    /// Şirket adı (formdaki hesap adı).
    pub name: String,
    /// Kartta yazan alan adı (site ya da kurumsal e-postadan). Varsa araştırma yapılmaz, bu kullanılır.
    #[serde(default)]
    pub card_domain: Option<String>,
    /// Karttaki adres (etiketlerde şehir için).
    #[serde(default)]
    pub address: Option<String>,
    /// `true`: kullanıcı "Yapay zeka ile doldur" kutusuna alan adı yazdı. Şirket adı boşsa ya da
    /// sitedeki şirketle uyuşmuyorsa, ad (ve telefon) siteden bulunur.
    #[serde(default)]
    pub identify: bool,
}

/// Araştırma sonucu.
#[derive(Debug, Serialize, Default)]
pub struct ResearchResponse {
    /// Resmi alan adı (ör. "canva.com"). Doğrulanamadıysa `None`.
    pub domain: Option<String>,
    /// "kart" (kartta yazıyordu) veya "arastirma" (bulundu ve doğrulandı).
    pub domain_source: Option<String>,
    /// Açıklamanın dayandığı sayfa.
    pub site_url: Option<String>,
    /// 2-4 cümlelik Türkçe şirket açıklaması. Yazılamadıysa `None`.
    pub description: Option<String>,
    /// Açıklamanın dayandığı sayfalar.
    pub description_sources: Vec<String>,
    /// Kullanıcıya gösterilecek notlar (ör. neden bulunamadı).
    pub notes: Vec<String>,
    /// 3-6 anlamlı etiket: sektör, hizmetler, şirket türü, şehir (ör. "Otelcilik", "Konaklama", "Ankara").
    pub tags: Vec<String>,
    /// Alan adından bulunan şirket adı (sadece `identify` isteğinde, ad boş/uyuşmuyorsa).
    pub name: Option<String>,
    /// Sitede yazan telefon (sadece `identify` isteğinde).
    pub phone: Option<String>,
    /// Sitedeki şirketin türü: "corporate" veya "individual" (sadece `identify` isteğinde).
    pub account_type: Option<String>,
}

/// Açıklama için toplanan bir kaynak: sayfa adresi, başlık, metin.
struct Doc {
    url: String,
    title: String,
    text: String,
}

/// Site metni bundan kısaysa (JS ile çalışan siteler vb.) açıklama için web'den ek kaynak toplanır.
const MIN_SITE_CHARS: usize = 1500;
/// Web sonuçlarından en fazla kaç sayfa daha okunsun (şube sayfası, haber, rehber...).
const MAX_EXTRA_PAGES: usize = 2;

/// Formdaki ad bu alan adına ait olabilir mi? (ör. "Getir" ↔ getir.com evet, "Getir" ↔ skool.com hayır)
fn name_fits_domain(domain: &str, name: &str) -> bool {
    let t = match_tokens(name);
    !t.is_empty() && domain_fits_name(domain, name, &t)
}

impl CardAgent {
    /// Şirketin resmi sitesini bulur/doğrular ve açıklama yazar.
    pub async fn research_company(&self, web: &WebTools, req: ResearchRequest) -> ResearchResponse {
        let mut out = ResearchResponse::default();
        let mut name = req.name.trim().to_owned();

        // 0) Alan adından doldurma: siteyi aç, şirket adını (ve telefonu) siteden öğren.
        if req.identify {
            let Some(d) = req.card_domain.as_deref().map(root_domain).filter(|d| !d.is_empty()) else {
                out.notes.push("Alan adı boş.".into());
                return out;
            };
            match self.identify_site(web, &d).await {
                Ok(found) => {
                    let page_ok = !name.is_empty() && {
                        let t = match_tokens(&name);
                        !t.is_empty() && (domain_fits_name(&d, &name, &t) || found.mentions(&t))
                    };
                    if !page_ok {
                        match found.name.clone() {
                            Some(n) => {
                                if !name.is_empty() {
                                    out.notes.push(format!("Formdaki \"{name}\" bu sitede geçmiyor; ad siteye göre \"{n}\" yapıldı."));
                                }
                                name = n.clone();
                                out.name = Some(n);
                            }
                            // Sitede ad yok ve formdaki ad bu siteyle ilgisiz: eski şirketin adıyla
                            // araştırma YAPILMAZ (yoksa ör. skool.com için Getir yazılır).
                            None => {
                                out.notes.push(format!("{d} sitesinden şirket adı anlaşılamadı. Hesap adını yazıp tekrar deneyin."));
                                return out;
                            }
                        }
                    }
                    out.phone = found.phone;
                    out.account_type = found.account_type;
                }
                Err(e) if name.is_empty() => {
                    out.notes.push(format!("{d} açılamadı ({e}). Alan adını kontrol edin ya da hesap adını yazıp tekrar deneyin."));
                    return out;
                }
                Err(e) if !name_fits_domain(&d, &name) => {
                    out.notes.push(format!("{d} açılamadı ({e}). Formdaki \"{name}\" bu alan adıyla ilgisiz görünüyor; araştırma yapılmadı."));
                    return out;
                }
                Err(e) => out.notes.push(format!("{d} açılamadı ({e}); formdaki adla araştırılıyor.")),
            }
        }

        // Eşleştirmede "Hotel", "Restoran" gibi işletme türü kelimeleri zorunlu tutulmaz:
        // web'de "Mercure Ankara Kızılay" diye geçen sonuçlar da "Mercure Hotel Ankara Kızılay" sayılır.
        let tokens = match_tokens(&name);
        if tokens.is_empty() {
            out.notes.push(format!("\"{name}\" adı çok genel; resmi site güvenle bulunamaz."));
            return out;
        }

        let mut docs: Vec<Doc> = Vec::new(); // açıklama için kaynaklar
        let mut hits: Option<Vec<Hit>> = None; // web sonuçları (bir kez aranır)

        // 1) Kartta alan adı varsa: onu esas al (alan adı için araştırma yapılmaz).
        let card_domain = req
            .card_domain
            .as_deref()
            .map(root_domain)
            .filter(|d| !d.is_empty() && domain_problem(d, &name).is_none());
        if let Some(d) = card_domain {
            out.domain = Some(d.clone());
            out.domain_source = Some("kart".into());
            if let Ok((title, text)) = web.read_page(&format!("https://{d}/")).await {
                docs.push(Doc { url: format!("https://{d}/"), title, text });
            }
        } else {
            // 2) Web'de ara, adayları doğrula.
            match search(web, &name, &tokens, &mut out.notes).await {
                Ok(h) => {
                    match find_official_site(web, &name, &tokens, &h).await {
                        Ok(doc) => {
                            out.domain = Some(root_domain(&doc.url));
                            out.domain_source = Some("arastirma".into());
                            docs.push(doc);
                        }
                        Err(why) => out.notes.push(why),
                    }
                    hits = Some(h);
                }
                Err(why) => {
                    out.notes.push(why);
                    hits = Some(Vec::new()); // arama başarısız: aynı aramayı tekrar deneme
                }
            }
        }

        // 3) Açıklama için yeterli bilgi var mı? Site metni kısaysa ya da kart bir zincirin
        //    şubesine aitse (ör. "Mercure Hotel Ankara Kızılay" ama site mercure.com),
        //    web'den o şubeyle ilgili sonuçları ve sayfaları da kaynak olarak ekle.
        let site_chars = docs.first().map_or(0, |d| d.text.chars().count());
        let branch = out.domain.as_deref().is_some_and(|d| !domain_has_all_tokens(d, &tokens));
        if site_chars < MIN_SITE_CHARS || branch {
            if hits.is_none() {
                match search(web, &name, &tokens, &mut out.notes).await {
                    Ok(h) => hits = Some(h),
                    Err(why) => out.notes.push(why),
                }
            }
            if let Some(h) = &hits {
                // Arama sonuçlarının başlık + özetleri tek bir kaynak olarak.
                let snippets: String = h
                    .iter()
                    .take(8)
                    .map(|x| format!("- {} ({}): {}", x.title, x.url, x.snippet))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !snippets.is_empty() {
                    docs.push(Doc { url: String::new(), title: "Web arama sonuçları".into(), text: snippets });
                }
                // Adı birebir geçen birkaç sayfayı da oku (şube sayfası, haber, rehber sitesi...).
                // Rehber siteleri açıklama için KAYNAK olabilir; alan adı olarak asla kullanılmaz.
                let mut read = 0;
                for x in h {
                    if read >= MAX_EXTRA_PAGES {
                        break;
                    }
                    if docs.iter().any(|d| d.url == x.url) {
                        continue;
                    }
                    if let Ok((title, text)) = web.read_page(&x.url).await {
                        if page_mentions(&title, &text, &tokens) {
                            docs.push(Doc { url: x.url.clone(), title, text });
                            read += 1;
                        }
                    }
                }
            }
        }

        // 4) Açıklama: kaynaklardan; kaynak azsa modelin genel bilgisiyle (sadece iyi bilinen gerçekler).
        if let Some(d) = docs.first() {
            out.site_url = Some(d.url.clone()).filter(|u| !u.is_empty());
        }
        match self.describe_company(&name, &docs).await {
            Ok(Some(d)) => out.description = Some(d),
            Ok(None) => out.notes.push("Bu şirket hakkında hiçbir kaynakta bilgi bulunamadı; açıklama yazılmadı.".into()),
            Err(e) => out.notes.push(format!("Açıklama yazılamadı: {e}")),
        }
        out.description_sources = docs.iter().filter(|d| !d.url.is_empty()).map(|d| d.url.clone()).collect();

        // 5) Etiketler: araştırma bittikten sonra, açıklama + kaynaklar + karttaki adresle.
        match self.suggest_tags(&name, out.description.as_deref(), req.address.as_deref(), &docs).await {
            Ok(t) => out.tags = t,
            Err(e) => tracing::warn!(error = %e, "etiketler yazılamadı"),
        }
        tracing::info!(name = %name, domain = ?out.domain, sources = docs.len(), tags = ?out.tags, "şirket araştırıldı");
        out
    }

    /// Kaynaklardan 2-4 cümlelik Türkçe açıklama yazdırır. Hiç bilgi yoksa `Ok(None)`.
    async fn describe_company(&self, name: &str, docs: &[Doc]) -> Result<Option<String>, String> {
        let cfg = self.config();
        if cfg.api_format != ApiFormat::OpenAi {
            return Err("açıklama şimdilik sadece OpenAI-uyumlu (Gemini dahil) modellerle yazılabiliyor".into());
        }
        let mut sources = String::new();
        for (i, d) in docs.iter().enumerate() {
            let budget = if i == 0 { 5000 } else { 2500 };
            sources.push_str(&format!(
                "\n### Kaynak {} — {} {}\n{}\n",
                i + 1,
                d.title,
                d.url,
                truncate(&d.text, budget)
            ));
        }
        if sources.is_empty() {
            sources.push_str("\n(Hiç kaynak bulunamadı.)\n");
        }
        let prompt = format!(
            "\"{name}\" için CRM'e yazılacak kısa bir şirket açıklaması hazırla.\n\
             Kurallar:\n\
             - 2-4 cümlelik akıcı Türkçe tek paragraf: ne iş yaptığı, sektörü, başlıca ürün/hizmetleri, hedef müşterileri.\n\
             - Ad bir zincirin/markanın belirli bir şubesiyse (ör. bir otelin belirli bir şehirdeki şubesi), önce O ŞUBEYİ \
               anlat (konumu, işletme türü), sonra hangi markaya/gruba bağlı olduğunu söyle.\n\
             - Önce aşağıdaki kaynakları kullan. Kaynaklar yetersizse, sadece bu ad hakkında GENEL OLARAK BİLİNEN ve emin olduğun \
               bilgileri (ör. markanın ne olduğu, adın içindeki şehir/semt) kullanabilirsin.\n\
             - Emin olmadığın hiçbir ayrıntıyı (yıl, oda sayısı, çalışan sayısı, ödül vb.) yazma. Telefon, e-posta, adres yazma. \
               Reklam dili kullanma.\n\
             - Bu ad hakkında gerçekten HİÇBİR şey bilinmiyorsa sadece BILGI_YOK yaz.\n\
             - Sadece paragrafı yaz.\n\nKaynaklar:{sources}"
        );
        let body = json!({
            "model": cfg.model,
            "temperature": 0.2,
            "messages": [{ "role": "user", "content": prompt }]
        });
        let url = format!("{}/chat/completions", cfg.base_url);
        let value: Value = self
            .send_with_retry(|| self.client.post(&url).bearer_auth(&cfg.api_key).json(&body))
            .await
            .map_err(|e| e.to_string())?;
        let answer = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Açıklamaya telefon/e-posta yazılmaz; yazıldıysa ve kaynakta yoksa silinir.
        let known = crate::verify::KnownContacts::from_sources(docs.iter().map(|d| d.text.as_str()));
        Ok(clean_description(answer).map(|d| known.scrub_with(&d, "").0).filter(|d| !d.trim().is_empty()))
    }
}

impl CardAgent {
    /// Şirket için 3-6 anlamlı Türkçe etiket önerir (sektör, hizmetler, tür, şehir).
    async fn suggest_tags(&self, name: &str, description: Option<&str>, address: Option<&str>, docs: &[Doc]) -> Result<Vec<String>, String> {
        let cfg = self.config();
        if cfg.api_format != ApiFormat::OpenAi {
            return Err("etiketler şimdilik sadece OpenAI-uyumlu modellerle yazılabiliyor".into());
        }
        let site = docs.first().map(|d| truncate(&d.text, 1500)).unwrap_or_default();
        let prompt = format!(
            "\"{name}\" adlı hesap için CRM etiketleri öner.\n\
             Açıklama: {desc}\nKarttaki adres: {addr}\nSiteden kısa metin: {site}\n\n\
             Kurallar:\n\
             - 3-6 kısa Türkçe etiket (her biri 1-3 kelime, Baş Harfleri Büyük).\n\
             - 1. etiket SEKTÖR olsun; mümkünse şu listeden seç: {sectors}.\n\
             - Sonra 1-3 alt alan/hizmet (ör. Konaklama, Toplantı & Etkinlik, Mobil Uygulama, Bulut Sunucu, E-Ticaret).\n\
             - Açıkça belliyse şirket türü/ölçeği (ör. Zincir Otel, Şube, KOBİ, Kurumsal, Start-up, Kamu).\n\
             - Şehir biliniyorsa (addan, adresten ya da açıklamadan) şehri ekle (ör. Ankara, İstanbul).\n\
             - ASLA genel etiket yazma: kartvizit, müşteri, şirket, firma, potansiyel, iletişim, işletme.\n\
             - Emin olmadığın şeyi uydurma. Hiç bilgi yoksa boş liste ver.\n\
             Sadece şu JSON'u yaz: {{\"tags\": [\"...\"]}}",
            desc = description.unwrap_or("(yok)"),
            addr = address.unwrap_or("(yok)"),
            sectors = CANONICAL_SECTORS.join(", "),
        );
        let body = json!({
            "model": cfg.model,
            "temperature": 0.1,
            "messages": [{ "role": "user", "content": prompt }]
        });
        let url = format!("{}/chat/completions", cfg.base_url);
        let value: Value = self
            .send_with_retry(|| self.client.post(&url).bearer_auth(&cfg.api_key).json(&body))
            .await
            .map_err(|e| e.to_string())?;
        let answer = value.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or_default();
        Ok(clean_tags(&parse_tag_list(answer)))
    }
}

/// Alan adının ana sayfasından öğrenilenler.
struct SiteIdentity {
    name: Option<String>,
    phone: Option<String>,
    account_type: Option<String>,
    title: String,
    text: String,
}

impl SiteIdentity {
    /// Sayfa bu adı anıyor mu?
    fn mentions(&self, tokens: &[String]) -> bool {
        page_mentions(&self.title, &self.text, tokens)
    }
}

impl CardAgent {
    /// `https://<alan adı>/` sayfasını okur; modelden şirket adını, telefonu ve türü çıkarmasını ister.
    async fn identify_site(&self, web: &WebTools, domain: &str) -> Result<SiteIdentity, String> {
        let (title, text) = match web.read_page(&format!("https://{domain}/")).await {
            Ok(p) => p,
            Err(_) => web.read_page(&format!("https://www.{domain}/")).await?,
        };
        let cfg = self.config();
        if cfg.api_format != ApiFormat::OpenAi {
            return Err("şimdilik sadece OpenAI-uyumlu (Gemini dahil) modellerle".into());
        }
        let prompt = format!(
            "Aşağıda {domain} sitesinin ana sayfası var. Bu sitenin sahibi olan şirketi/kurumu tanımla.\n\
             Sadece şu JSON'u yaz: {{\"name\": \"...\", \"phone\": \"...\", \"account_type\": \"corporate|individual\"}}\n\
             - name: şirketin/markanın sitede geçen resmi adı (ör. \"Mercure Hotel Ankara Kızılay\", \"PlusClouds\"). \
               Slogan, sayfa başlığı süsü (\"Ana Sayfa\", \"Hoş Geldiniz\") ekleme. Anlaşılmıyorsa null.\n\
             - phone: sayfada AÇIKÇA yazan ana iletişim telefonu (yoksa null; uydurma).\n\
             - account_type: kişisel site/serbest çalışan ise individual, değilse corporate.\n\n\
             Başlık: {title}\nMetin:\n{text}",
            text = truncate(&text, 6000)
        );
        let body = json!({
            "model": cfg.model,
            "temperature": 0.0,
            "messages": [{ "role": "user", "content": prompt }]
        });
        let url = format!("{}/chat/completions", cfg.base_url);
        let value: Value = self
            .send_with_retry(|| self.client.post(&url).bearer_auth(&cfg.api_key).json(&body))
            .await
            .map_err(|e| e.to_string())?;
        let answer = value.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or_default();
        let v = parse_json_object(answer);
        let field = |k: &str| v[k].as_str().map(str::trim).filter(|s| !s.is_empty() && *s != "null").map(str::to_owned);
        let name = field("name").filter(|n| n.chars().count() <= 120);
        // Telefon sitenin metninde AYNEN geçmiyorsa (model uydurduysa) kullanılmaz.
        let on_page = crate::verify::KnownContacts::from_sources([title.as_str(), text.as_str()]);
        let phone = field("phone").filter(|p| phone_problem(p).is_none() && on_page.phone_ok(p));
        let account_type = field("account_type").filter(|t| t == "corporate" || t == "individual");
        tracing::info!(domain, name = ?name, phone = phone.is_some(), "alan adından şirket tanımlandı");
        Ok(SiteIdentity { name, phone, account_type, title, text })
    }
}

/// Model cevabındaki ilk JSON nesnesini okur (``` bloklarını ve çevre metni tolere eder).
fn parse_json_object(answer: &str) -> Value {
    let a = answer.trim();
    serde_json::from_str(a)
        .ok()
        .or_else(|| {
            let (i, j) = (a.find('{')?, a.rfind('}')?);
            serde_json::from_str(&a[i..=j]).ok()
        })
        .unwrap_or(Value::Null)
}

/// Sektör etiketleri her hesapta aynı yazılsın diye kısa bir sabit liste.
pub const CANONICAL_SECTORS: &[&str] = &[
    "Otelcilik", "Turizm", "Yeme-İçme", "Yazılım", "Bilişim", "Telekomünikasyon", "E-Ticaret", "Perakende",
    "Toptan Ticaret", "Üretim", "İnşaat", "Gayrimenkul", "Enerji", "Otomotiv", "Lojistik", "Sağlık",
    "İlaç", "Eğitim", "Finans", "Bankacılık", "Sigorta", "Danışmanlık", "Hukuk", "Muhasebe",
    "Reklam & Pazarlama", "Medya", "Tekstil", "Gıda", "Tarım", "Kimya", "Savunma", "Kamu",
    "Sivil Toplum", "Güzellik & Bakım", "Spor", "Mimarlık", "Güvenlik", "Temizlik", "İnsan Kaynakları",
];

/// Eş anlamlı sektör yazımları → listedeki tek yazım.
const SECTOR_SYNONYMS: &[(&str, &str)] = &[
    ("otel", "Otelcilik"), ("hotel", "Otelcilik"), ("otelcilik", "Otelcilik"), ("konaklama sektoru", "Otelcilik"),
    ("turizm ve otelcilik", "Otelcilik"), ("hospitality", "Otelcilik"), ("software", "Yazılım"),
    ("yazilim gelistirme", "Yazılım"), ("bilgi teknolojileri", "Bilişim"), ("it", "Bilişim"),
    ("teknoloji", "Bilişim"), ("restoran", "Yeme-İçme"), ("yiyecek icecek", "Yeme-İçme"),
    ("e ticaret", "E-Ticaret"), ("eticaret", "E-Ticaret"), ("saglik hizmetleri", "Sağlık"),
    ("lojistik ve tasimacilik", "Lojistik"), ("tasimacilik", "Lojistik"), ("pazarlama", "Reklam & Pazarlama"),
    ("reklam", "Reklam & Pazarlama"), ("dijital pazarlama", "Reklam & Pazarlama"),
];

/// Hiçbir şey anlatmayan etiketler.
const GENERIC_TAGS: &[&str] = &[
    "kartvizit", "musteri", "sirket", "firma", "potansiyel", "potansiyel musteri", "iletisim", "isletme",
    "kurum", "hesap", "lead", "yeni", "diger", "genel", "is", "ticaret",
];

/// Modelin cevabından etiket listesini çıkarır ({"tags":[...]} ya da düz [...]).
fn parse_tag_list(answer: &str) -> Vec<String> {
    let a = answer.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    let v: Value = serde_json::from_str(a)
        .ok()
        .or_else(|| {
            let (i, j) = (a.find('[')?, a.rfind(']')?);
            serde_json::from_str(&a[i..=j]).ok()
        })
        .unwrap_or(Value::Null);
    let arr = v["tags"].as_array().or_else(|| v.as_array()).cloned().unwrap_or_default();
    arr.iter().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// Karşılaştırma anahtarı: küçük harf, Türkçe harfler sadeleşir, noktalama boşluk olur.
fn tag_key(s: &str) -> String {
    let low: String = s
        .chars()
        .flat_map(|c| match c {
            'İ' | 'I' | 'ı' => vec!['i'],
            other => other.to_lowercase().collect(),
        })
        .map(|c| match c {
            'ğ' => 'g', 'ü' => 'u', 'ş' => 's', 'ö' => 'o', 'ç' => 'c', 'â' => 'a', 'î' => 'i', 'û' => 'u',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    low.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "istanbul" → "İstanbul", "toplantı & etkinlik" → "Toplantı & Etkinlik" (Türkçe i/İ doğru).
fn title_case(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut cs = w.chars();
            let Some(first) = cs.next() else { return String::new() };
            let first: String = match first {
                'i' => "İ".into(),
                'ı' => "I".into(),
                c => c.to_uppercase().collect(),
            };
            // Kısaltmaları (ör. "AVM", "KOBİ") olduğu gibi bırak.
            let rest: String = cs.collect();
            let rest = if w.chars().all(|c| !c.is_lowercase()) { rest } else { rest.replace('I', "ı").to_lowercase() };
            first + &rest
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Etiketleri temizler: genel etiketleri atar, sektör yazımını birleştirir, Baş Harf Büyük yapar,
/// tekrarları atar, en fazla 6 tane bırakır.
pub fn clean_tags(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for t in raw {
        let t = t.trim().trim_start_matches('#').trim();
        let key = tag_key(t);
        if key.is_empty() || key.len() > 32 || key.split(' ').count() > 4 || GENERIC_TAGS.contains(&key.as_str()) {
            continue;
        }
        let canon = CANONICAL_SECTORS
            .iter()
            .find(|c| tag_key(c) == key)
            .map(|c| c.to_string())
            .or_else(|| SECTOR_SYNONYMS.iter().find(|(k, _)| *k == key).map(|(_, c)| c.to_string()))
            .unwrap_or_else(|| title_case(t));
        let ck = tag_key(&canon);
        if !keys.contains(&ck) {
            keys.push(ck);
            out.push(canon);
        }
        if out.len() == 6 {
            break;
        }
    }
    out
}

/// Modelin cevabını temizler; boşsa ya da BILGI_YOK ise `None`.
fn clean_description(answer: &str) -> Option<String> {
    let a = answer.trim().trim_matches('"').trim();
    if a.is_empty() || a.contains("BILGI_YOK") {
        None
    } else {
        Some(a.to_owned())
    }
}

/// Adı birebir arar (benzer isimli başka şirketlerin sonuçları elenir).
async fn search(web: &WebTools, name: &str, tokens: &[String], notes: &mut Vec<String>) -> Result<Vec<Hit>, String> {
    let t = std::time::Instant::now();
    let exact = tokens.join(" ");
    let result = web.search_exact(&format!("{name} resmi web sitesi"), &exact).await;
    match &result {
        Ok((hits, dropped, others)) => {
            tracing::info!(ms = t.elapsed().as_millis() as u64, hits = hits.len(), dropped, others = others.len(), "araştırma: web araması");
            if hits.is_empty() && !crate::websearch::SEARCH_ENGINES_ENABLED {
                notes.push(format!("Web araması kapalı; \"{exact}\" için site adresi tahmin edilerek denendi, bulunamadı."));
            } else if hits.is_empty() {
                notes.push(format!(
                    "Web aramasında \"{exact}\" adını taşıyan sonuç çıkmadı ({dropped} ilgisiz sonuç elendi)."
                ));
            }
        }
        Err(e) => tracing::warn!(ms = t.elapsed().as_millis() as u64, error = %e, "araştırma: web araması başarısız"),
    }
    let (hits, _, _) = result.map_err(|e| {
        // Aynı hata her sorgu için tekrar eder; tekrarları at.
        let mut uniq: Vec<&str> = Vec::new();
        for part in e.split("; ") {
            if !uniq.contains(&part) {
                uniq.push(part);
            }
        }
        format!("Web araması yapılamadı ({}). İnternet bağlantısını kontrol edin.", uniq.join("; "))
    })?;
    Ok(hits)
}

/// Arama sonuçlarından resmi siteyi bulur ve ana sayfasını açarak doğrular.
async fn find_official_site(web: &WebTools, name: &str, tokens: &[String], hits: &[Hit]) -> Result<Doc, String> {
    // Adaylar: alan adı şirket adını içeren, yasaklı olmayan siteler (sıra korunur, tekrarsız).
    let mut candidates: Vec<String> = Vec::new();
    for h in hits {
        let Some(host) = reqwest::Url::parse(&h.url).ok().and_then(|u| u.host_str().map(str::to_owned)) else {
            continue;
        };
        let d = root_domain(&host);
        if domain_fits_name(&d, name, tokens) && !candidates.contains(&d) {
            candidates.push(d);
        }
    }
    // Zincir/şube: tam adı taşıyan site yoksa marka sitesi de olur (ör. "Mercure ..." → mercure.com).
    let mut brand_candidates: Vec<String> = Vec::new();
    for h in hits {
        let Some(host) = reqwest::Url::parse(&h.url).ok().and_then(|u| u.host_str().map(str::to_owned)) else {
            continue;
        };
        let d = root_domain(&host);
        if !candidates.contains(&d) && !brand_candidates.contains(&d) && is_brand_domain(&d, name, tokens) {
            brand_candidates.push(d);
        }
    }
    if candidates.is_empty() && brand_candidates.is_empty() {
        if let Some(brand) = tokens.first().filter(|t| t.len() >= 4) {
            // Arama sonuçlarında yoksa markanın .com / .com.tr adresini doğrudan dene.
            for tld in ["com", "com.tr"] {
                brand_candidates.push(format!("{brand}.{tld}"));
            }
        }
    }
    if candidates.is_empty() && brand_candidates.is_empty() {
        return Err(format!(
            "\"{name}\" için resmi site bulunamadı (adını taşıyan bir alan adı çıkmadı); alan adı boş bırakıldı."
        ));
    }
    // Her adayın ana sayfasını aç: sayfada şirket adı (marka sitesinde marka adı) geçmeli.
    let mut tried = Vec::new();
    let brand_token: Vec<String> = tokens.iter().take(1).cloned().collect();
    let list = candidates
        .into_iter()
        .map(|d| (d, false))
        .chain(brand_candidates.into_iter().map(|d| (d, true)))
        .take(MAX_CANDIDATES + 2);
    for (d, brand) in list {
        let url = format!("https://{d}/");
        let need: &[String] = if brand { &brand_token } else { tokens };
        match web.read_page(&url).await {
            Ok((title, text)) if page_mentions(&title, &text, need) => return Ok(Doc { url, title, text }),
            Ok(_) => tried.push(format!("{d} (sayfada ad geçmiyor)")),
            Err(e) => tried.push(format!("{d} ({e})")),
        }
    }
    Err(format!("Resmi site doğrulanamadı: {}; alan adı boş bırakıldı.", tried.join(", ")))
}

/// İşletme türü kelimeleri: eşleştirmede zorunlu tutulmaz.
const BUSINESS_WORDS: &[&str] = &[
    "hotel", "hotels", "otel", "otelleri", "oteli", "resort", "suites", "suite", "restaurant", "restoran", "cafe",
    "kafe", "magaza", "magazasi", "store", "shop", "klinik", "klinigi", "clinic", "hastane", "hastanesi",
    "hospital", "okul", "okulu", "school", "banka", "bankasi", "bank", "avm", "plaza", "residence", "rezidans",
    "spa", "eczane", "eczanesi", "pharmacy", "ofis", "office", "sube", "subesi", "branch",
];

/// Eşleştirmede kullanılan kelimeler: ayırt edici kelimeler, işletme türü kelimeleri hariç
/// (hepsi işletme türüyse olduğu gibi).
pub fn match_tokens(name: &str) -> Vec<String> {
    let all = distinctive_tokens(name);
    let core: Vec<String> = all.iter().filter(|t| !BUSINESS_WORDS.contains(&t.as_str())).cloned().collect();
    if core.is_empty() { all } else { core }
}

/// Marka alan adı mı? Adın ilk ayırt edici kelimesi (marka) alan adının kendisi ya da başı olmalı:
/// "Mercure Hotel Ankara Kızılay" → mercure.com ✓, mercurehotels.com ✓, ankara.bel.tr ✗.
pub fn is_brand_domain(domain: &str, name: &str, tokens: &[String]) -> bool {
    let Some(brand) = tokens.first().filter(|t| t.len() >= 4) else { return false };
    if tokens.len() < 2 || domain_problem(domain, name).is_some() {
        return false;
    }
    let base = fold(domain.split('.').next().unwrap_or_default()).replace(' ', "");
    base == *brand || base.starts_with(brand.as_str())
}

/// Alan adı adın TÜM ayırt edici kelimelerini içeriyor mu? İçermiyorsa kart büyük ihtimalle
/// bir markanın şubesine ait (ör. mercure.com ↔ "Mercure Hotel Ankara Kızılay").
pub fn domain_has_all_tokens(domain: &str, tokens: &[String]) -> bool {
    let base = fold(domain.split('.').next().unwrap_or_default()).replace(' ', "");
    tokens.iter().all(|t| base.contains(t.as_str()))
}

/// "www.tr.canva.com" → "canva.com", "shop.firma.com.tr" → "firma.com.tr".
pub fn root_domain(host: &str) -> String {
    let h = host.trim().to_lowercase();
    let h = h.trim_start_matches("https://").trim_start_matches("http://");
    let h = h.split(['/', '?', '#', ':']).next().unwrap_or_default().trim_end_matches('.');
    let labels: Vec<&str> = h.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() < 2 {
        return labels.join(".");
    }
    // ".com.tr", ".co.uk" gibi iki parçalı uzantılarda son 3 parçayı al.
    const SECOND_LEVEL: &[&str] = &["com", "net", "org", "gov", "edu", "gen", "co", "ac", "bel", "biz", "info", "web"];
    let n = labels.len();
    let take = if n >= 3 && labels[n - 1].len() == 2 && SECOND_LEVEL.contains(&labels[n - 2]) { 3 } else { 2 };
    labels[n - take..].join(".")
}

/// Alan adı bu şirkete ait olabilir mi? (yasaklı site değil ve adın ayırt edici kısmını içeriyor)
pub fn domain_fits_name(domain: &str, name: &str, tokens: &[String]) -> bool {
    if domain.is_empty() || domain_problem(domain, name).is_some() {
        return false;
    }
    // Alan adının ilk parçası: "bilverasoftware.com" → "bilverasoftware"
    let base = fold(domain.split('.').next().unwrap_or_default()).replace(' ', "");
    let joined = tokens.concat();
    let stem = joined.strip_suffix('s').filter(|s| s.len() >= 4).unwrap_or(&joined);
    !stem.is_empty() && (base.contains(stem) || tokens.iter().all(|t| base.contains(t.as_str())))
}

/// Sayfanın başlığında ya da ilk kısmında şirket adı geçiyor mu? (park edilmiş/başka sitelere karşı)
pub fn page_mentions(title: &str, text: &str, tokens: &[String]) -> bool {
    let head: String = text.chars().take(4000).collect();
    name_matches(&format!("{title} {head}"), tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eski_ad_yeni_alan_adina_uymaz() {
        assert!(name_fits_domain("getir.com", "Getir"));
        assert!(!name_fits_domain("skool.com", "Getir"));
        assert!(!name_fits_domain("skool.com", ""));
    }

    fn fits(domain: &str, name: &str) -> bool {
        domain_fits_name(domain, name, &distinctive_tokens(name))
    }

    #[test]
    fn kok_alan_adi() {
        assert_eq!(root_domain("www.canva.com"), "canva.com");
        assert_eq!(root_domain("https://tr.canva.com/tr_tr/"), "canva.com");
        assert_eq!(root_domain("shop.firma.com.tr"), "firma.com.tr");
        assert_eq!(root_domain("plusclouds.com"), "plusclouds.com");
        assert_eq!(root_domain("canva-graphic-design-creator.softonic.com.tr"), "softonic.com.tr");
    }

    #[test]
    fn dogru_siteler_kabul() {
        assert!(fits("bilverasoftware.com", "Bilvera Software"));
        assert!(fits("bilvera.com", "Bilvera Yazılım A.Ş."));
        assert!(fits("plusclouds.com", "PlusClouds"));
        assert!(fits("plusclouds.com", "Plus Clouds Bilişim"));
        assert!(fits("canva.com", "Canva"));
        assert!(fits("turktelekom.com.tr", "Türk Telekom"));
    }

    #[test]
    fn yanlis_siteler_red() {
        // Benzer isimli başka şirketler
        assert!(!fits("nilvera.com", "Bilvera Software"));
        assert!(!fits("bilgera.com", "Bilvera Software"));
        // İndirme/ansiklopedi/sosyal medya siteleri
        assert!(!fits(&root_domain("canva-graphic-design-creator.softonic.com.tr"), "Canva"));
        assert!(!fits("wikipedia.org", "Canva"));
        assert!(!fits("linkedin.com", "PlusClouds"));
        // İlgisiz site
        assert!(!fits("example.com", "Canva"));
    }

    #[test]
    fn marka_ve_isletme_kelimeleri() {
        let t = match_tokens("Mercure Hotel Ankara Kızılay");
        assert_eq!(t, vec!["mercure", "ankara", "kizilay"]);
        assert!(is_brand_domain("mercure.com", "Mercure Hotel Ankara Kızılay", &t));
        assert!(!is_brand_domain("ankara.bel.tr", "Mercure Hotel Ankara Kızılay", &t));
        assert!(!is_brand_domain("accor.com", "Mercure Hotel Ankara Kızılay", &t));
        // Tek kelimelik adlarda marka kuralı uygulanmaz (tam eşleşme zaten gerekir)
        assert!(!is_brand_domain("canvas.com", "Canva", &match_tokens("Canva")));
        // Sonuç başlığında "Hotel" geçmese de eşleşir
        assert!(name_matches("Mercure Ankara Kizilay - Booking", &t));
        // Sadece işletme türünden oluşan ad olduğu gibi kalır
        assert_eq!(match_tokens("Hotel"), vec!["hotel"]);
    }

    #[test]
    fn zincir_sube_algilama() {
        let t = distinctive_tokens("Mercure Hotel Ankara Kızılay");
        assert!(!domain_has_all_tokens("mercure.com", &t)); // şube: web'den de kaynak toplanır
        let c = distinctive_tokens("Canva");
        assert!(domain_has_all_tokens("canva.com", &c));
        let p = distinctive_tokens("Plus Clouds");
        assert!(domain_has_all_tokens("plusclouds.com", &p));
    }

    #[test]
    fn aciklama_temizleme() {
        assert_eq!(clean_description("  \"Mercure Ankara Kızılay bir oteldir.\" "), Some("Mercure Ankara Kızılay bir oteldir.".into()));
        assert_eq!(clean_description("BILGI_YOK"), None);
        assert_eq!(clean_description("   "), None);
    }

    #[test]
    fn sayfa_adi_kontrolu() {
        let t = distinctive_tokens("PlusClouds");
        assert!(page_mentions("PlusClouds | Infrastructure for SaaS", "", &t));
        assert!(page_mentions("Ana sayfa", "Plus Clouds ile bulut altyapınız hazır", &t));
        assert!(!page_mentions("This domain is for sale", "Buy this domain today", &t));
        let b = distinctive_tokens("Bilvera Software");
        assert!(!page_mentions("Nilvera e-Fatura", "Nilvera ile e-dönüşüm", &b));
    }

    #[test]
    fn etiketler_temizlenir() {
        let raw: Vec<String> = ["kartvizit", "otel", "konaklama", "toplantı & etkinlik", "zincir otel", "ankara", "Konaklama", "#Müşteri", "istanbul"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(clean_tags(&raw), vec!["Otelcilik", "Konaklama", "Toplantı & Etkinlik", "Zincir Otel", "Ankara", "İstanbul"]);
        assert_eq!(clean_tags(&["KOBİ".into(), "yazılım".into()]), vec!["KOBİ", "Yazılım"]);
        assert_eq!(parse_tag_list("```json\n{\"tags\":[\"Yazılım\",\"SaaS\"]}\n```"), vec!["Yazılım", "SaaS"]);
        assert_eq!(parse_tag_list("Etiketler: [\"A\", \"B\"]"), vec!["A", "B"]);
    }

    #[test]
    fn site_kimligi_json_okunur() {
        let v = parse_json_object("```json\n{\"name\":\"Bilvera\",\"phone\":null}\n```");
        assert_eq!(v["name"], "Bilvera");
        assert!(parse_json_object("cevap yok").is_null());
    }
}
