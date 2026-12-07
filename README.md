# Kartvizit Asistanı

PlusClouds satış ekibi için iç araç. Kartvizitin fotoğrafı çekilir, yapay zeka kartı okur, şirketi internetten araştırır ve PlusClouds’taki **Create Account** formunun aynısı olan formu doldurur. Satışçı “Sisteme kaydet” deyince hesap mükerrer kontrolünden geçip PlusClouds CRM’de açılır.

Kurulum adımları için: **[KURULUM.md](KURULUM.md)**

## Akış

1. **Fotoğraf:** Kamerayla çekilir ya da galeriden seçilir (mesaj başına en fazla 10 görsel).
2. **Okuma:** Gemini kartı okur: ad, unvan, şirket, telefonlar, e-postalar, web sitesi, adres, sosyal medya, notlar.
3. **Araştırma:** Şirketin resmi sitesi doğrulanır, Türkçe açıklama ve 3-6 etiket yazılır.
4. **Form:** Hesap Oluştur formu dolar. Her alan elle düzeltilebilir.
5. **Kayıt:** “Sisteme kaydet” (yazarak ya da sesle) ya da **CRM’e gönder** düğmesi. Önce mükerrer kontrolü yapılır, sonra hesap PlusClouds’ta açılır.

Kart okumak tek başına hiçbir şey göndermez. Kayıt sadece kullanıcı isteyince yapılır.

## Arayüz

Sayfa **+ Hesap Oluştur** düğmesiyle açılır. Pencerede solda asistan, sağda form bulunur.

| Alan | Ne işe yarar |
|---|---|
| Fotoğraf ekle / Kamerayla çek | Kartvizit görseli ekler. Arka kamera, 4K’ya kadar çözünürlük |
| Mikrofon | Türkçe konuşarak yazdırır. Gemini yanlış duyulan kelimeleri düzeltir |
| Hızlı düğmeler | Formu doldur, Şirketi araştır, Rakipleri kimler?, Toplantı notu, Tanışma e-postası |
| Yapay zeka ile doldur | Alan adı yazılınca site açılır, şirket bilgileri forma gelir |
| Hesap türü / Hesap adı / Açıklama / Telefon / Alan adı / Etiketler | PlusClouds Create Account alanları |
| Beni başarı yöneticisi olarak ata | Hesapta size başarı yöneticisi rolü verir |
| CRM’e gönder | Mükerrer kontrolünden sonra hesabı PlusClouds’ta açar |

## Kullanılan servisler ve modeller

| Ne | Ne için |
|---|---|
| **Google Gemini 3.5 Flash-Lite** (ücretsiz katman) | Kart okuma, sohbet, şirket açıklaması, etiketler, siteden şirket tanıma, ses düzeltme |
| Tarayıcının ses tanıması (tr-TR) | Konuşmayı anında yazıya döker |
| DuckDuckGo, Bing, Wikipedia | Şirket araştırması (ücretsiz, API anahtarı yok; ücretsiz Gemini’de Google araması kapalı) |
| **PlusClouds API v4** | Hesap türleri, mükerrer kontrolü, hesap oluşturma |

Model `.env` içindeki `LLM_MODEL` ile değiştirilebilir, kod değişikliği gerekmez.

## Mimari

Tek bir Rust (axum) sunucusu, satışçının bilgisayarında çalışır. Tarayıcı sadece bu sunucuyla konuşur. Gemini ve PlusClouds anahtarları sadece `.env` dosyasında ve sunucu belleğinde durur.

| Dosya | Görev |
|---|---|
| `src/index.html` | Arayüz: sohbet, form, kamera, mikrofon (harici kütüphane yok) |
| `src/main.rs` | Sunucu, adresler, gövde sınırları |
| `src/guard.rs` | Güvenlik: Host/Origin kontrolü, hız sınırı, güvenlik başlıkları |
| `src/agent.rs` | Kartvizit okuma, yeniden deneme |
| `src/chat.rs` | Asistan sohbeti, ses düzeltme, web arama araçları |
| `src/research.rs` | Resmi site doğrulama, açıklama, etiketler |
| `src/websearch.rs` | Web arama ve sayfa okuma (sadece herkese açık adresler) |
| `src/crm.rs` | PlusClouds: hesap türleri, mükerrer kontrolü, hesap oluşturma |
| `src/models.rs` | Kartvizit veri modeli |

### Sunucu adresleri

| Adres | Görev |
|---|---|
| `GET /` | Arayüz |
| `GET /health` | Sağlık kontrolü |
| `POST /extract-card` | 1-10 görselden kartvizit JSON’u |
| `POST /chat` | Asistan sohbeti (metin, görsel, ses) |
| `POST /transcribe` | Ses / konuşma metnini düzeltme |
| `POST /api/research` | Şirket araştırması (site, açıklama, etiket) |
| `POST /api/crm/check` | PlusClouds’ta mükerrer kontrolü |
| `POST /api/crm/create` | PlusClouds’ta hesap oluşturma |

## Veri ve güvenlik

- **Veritabanı yok.** Fotoğraflar ve okunan bilgiler sadece işlem sırasında bellekte tutulur, diske yazılmaz. Sohbet sadece açık sayfada durur.
- Tek kalıcı kayıt yeri PlusClouds CRM’dir.
- Sunucu varsayılan olarak sadece bu bilgisayardan açılır (`127.0.0.1:8000`).
- Web sayfalarındaki metinler asistana kayıt yaptıramaz. Kayıt sadece kullanıcının kendi isteğiyle olur.
- Mükerrer kontrolünde aynı alan adı, telefon ya da şirket adı bulunursa sistem durup sorar.
- Uydurma telefonlar ve rehber siteleri (softonic, linkedin vb.) alan adı olarak kabul edilmez.

## Ayarlar (.env)

| Değişken | Zorunlu | Açıklama |
|---|---|---|
| `LLM_API_KEY` | Evet | Google Gemini API anahtarı |
| `LLM_BASE_URL` | Evet | `https://generativelanguage.googleapis.com/v1beta/openai` |
| `LLM_MODEL` | Evet | `gemini-3.5-flash-lite` |
| `PLUSCLOUDS_API_KEY` | Evet | PlusClouds API token’ı (hesaplar bu kullanıcı adına açılır) |
| `LLM_RESPONSE_FORMAT` | Hayır | `json_object` (Gemini için) |
| `LLM_MAX_RETRIES` | Hayır | Model yoğunken tekrar sayısı (varsayılan 3) |
| `PLUSCLOUDS_TIMEOUT_SECS` | Hayır | PlusClouds zaman aşımı (varsayılan 60) |
| `TRANSCRIBE_MODEL` | Hayır | Ses düzeltme için ayrı model |
| `BIND_ADDR` | Hayır | `0.0.0.0:8000` telefondan erişim açar (ağdaki herkes erişebilir) |
| `RATE_LIMIT_PER_MIN` | Hayır | Dakikada en fazla istek (varsayılan 120) |

## Testler

```bash
cargo test
```

62 otomatik test (kart okuma, sohbet blokları, güvenlik, CRM mantığı).

## Bilinen eksikler

- Etiketler ve “yapay zeka ile zenginleştir” PlusClouds’a henüz gönderilmiyor.
- Telefondan canlı kamera için güvenli (https) adres gerekiyor. http ile açıldığında telefonun kendi kamerası açılır.
- Ücretsiz Gemini yoğun saatlerde gecikebilir.
