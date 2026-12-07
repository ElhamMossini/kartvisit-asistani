//! Veri modelleri: kartvizit şeması ve API hata yanıtları.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Kartvizit üzerindeki tek bir telefon numarası.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PhoneItem {
    /// Numara türü: "mobile", "work", "fax", "home" vb. Kartta belirtilmemişse null.
    #[serde(rename = "type", default)]
    pub phone_type: Option<String>,
    /// Kartta göründüğü haliyle telefon numarası (ülke kodu dahil, varsa).
    pub number: String,
}

/// Kartvizitten çıkarılan yapılandırılmış bilgiler.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BusinessCard {
    /// Kişinin tam adı.
    #[serde(default)]
    pub full_name: Option<String>,
    /// Unvan / pozisyon.
    #[serde(default)]
    pub job_title: Option<String>,
    /// Şirket / kurum adı.
    #[serde(default)]
    pub company: Option<String>,
    /// Telefon numaraları.
    #[serde(default)]
    pub phones: Vec<PhoneItem>,
    /// E-posta adresleri.
    #[serde(default)]
    pub emails: Vec<String>,
    /// Web sitesi.
    #[serde(default)]
    pub website: Option<String>,
    /// Posta adresi (tek satır).
    #[serde(default)]
    pub address: Option<String>,
    /// Sosyal medya bağlantıları / kullanıcı adları (LinkedIn, X, Instagram vb.).
    #[serde(default)]
    pub social_links: Vec<String>,
    /// Bulanık, okunamayan veya şüpheli alanlar ile birden fazla görsel arasındaki çakışmalar hakkında notlar. Her zaman Türkçe yazılır (always written in Turkish).
    #[serde(default)]
    pub raw_notes: Option<String>,
}

impl BusinessCard {
    /// Model çıktısını temizler: boşlukları kırpar, boş metinleri `null` yapar,
    /// boş/yinelenen dizi elemanlarını atar.
    pub fn normalize(mut self) -> Self {
        fn clean(v: Option<String>) -> Option<String> {
            v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        }
        fn clean_list(v: Vec<String>) -> Vec<String> {
            let mut out: Vec<String> = Vec::with_capacity(v.len());
            for s in v {
                let s = s.trim().to_owned();
                if !s.is_empty() && !out.iter().any(|e| e.eq_ignore_ascii_case(&s)) {
                    out.push(s);
                }
            }
            out
        }

        self.full_name = clean(self.full_name);
        self.job_title = clean(self.job_title);
        self.company = clean(self.company);
        self.website = clean(self.website);
        self.address = clean(self.address);
        self.raw_notes = clean(self.raw_notes);
        self.emails = clean_list(self.emails);
        self.social_links = clean_list(self.social_links);

        let mut phones: Vec<PhoneItem> = Vec::with_capacity(self.phones.len());
        for p in self.phones {
            let number = p.number.trim().to_owned();
            if number.is_empty() || phones.iter().any(|e| e.number == number) {
                continue;
            }
            phones.push(PhoneItem {
                phone_type: clean(p.phone_type),
                number,
            });
        }
        self.phones = phones;
        self
    }
}

/// Tüm hata durumlarında dönen JSON gövdesi.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ErrorResponse {
    /// Makine tarafından okunabilir hata kodu (ör. "unsupported_media_type").
    pub error: String,
    /// İnsan tarafından okunabilir açıklama.
    pub message: String,
}

/// `GET /health` yanıtı.
#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
}

/// `POST /transcribe` yanıtı.
#[derive(Debug, Serialize)]
pub struct TranscribeResponse {
    pub text: String,
}
