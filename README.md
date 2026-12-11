# Kartvizit Asistanı

Kartvizit Asistanı, satış ekipleri için hazırlanmış bir yardımcıdır. Fuarda, toplantıda ya da ziyarette aldığınız bir kartvizitin fotoğrafını çekersiniz; asistan kartı okur, şirketi araştırır ve müşteriyi CRM'e sizin yerinize kaydeder. Görüşmeden sonra da konuşarak o müşteri için bir satış fırsatı açabilirsiniz.

## Amacı

- Kartvizitteki bilgileri elle yazma zahmetini ortadan kaldırmak.
- Her müşteri kaydının açıklamasıyla, etiketleriyle ve doğru bilgilerle eksiksiz açılmasını sağlamak.
- Aynı müşterinin CRM'de ikinci kez açılmasını önlemek.
- Görüşme notlarını hızla, sesle, bir satış fırsatına dönüştürmek.

## Neler yapar?

- **Kartvizit okuma:** Fotoğraftan şirket adı, kişi, unvan, telefon, e-posta, web sitesi ve adresi okur. Birden fazla fotoğraf (örneğin ön ve arka yüz) birlikte gönderilebilir.
- **Şirket araştırması:** Şirketin resmi web sitesini bulup okur, Türkçe kısa bir açıklama ve sektörüne uygun etiketler yazar.
- **Alan adından doldurma:** Sadece şirketin alan adını (ör. `ornek.com`) yazmanız yeterlidir; asistan siteyi açar ve formu doldurur.
- **Müşteri (hesap) oluşturma:** CRM'deki "Create Account" (hesap oluştur) formunun aynısını doldurur. Siz kontrol edip onaylayınca hesabı CRM'de açar.
- **Mükerrer kontrolü:** Aynı alan adı, telefon ya da şirket adıyla bir hesap zaten varsa durur ve size sorar.
- **Yapay zeka ile zenginleştirme:** İsterseniz yeni hesabı CRM'in yapay zeka servisiyle ek bilgilerle zenginleştirir.
- **Fırsat oluşturma:** Görüşmeyi konuşarak anlatırsınız; asistan fırsat formunu (ad, aşama, tutar, olasılık, son tarih, açıklama) doldurur.
- **Akıllı müşteri eşleştirme:** Müşteri adı yanlış duyulsa ya da eksik yazılsa bile doğru hesabı bulur; yazarken öneriler gösterir.
- **Sohbet asistanı:** Yazarak ya da konuşarak soru sorabilirsiniz: şirketi araştır, rakipleri kimler, toplantı notu hazırla, tanışma e-postası yaz gibi.

Kartı okutmak tek başına hiçbir şeyi CRM'e göndermez. Kayıt sadece siz istediğinizde yapılır.

## Nasıl kullanılır?

### Yeni müşteri eklemek

1. Sayfada **+ Hesap Oluştur** düğmesine basın. Solda asistan, sağda form açılır.
2. Kamera simgesiyle kartvizitin fotoğrafını çekin ya da galeriden seçin ve gönderin.
3. Asistan kartı okur, şirketi araştırır ve formu doldurur. Alanları kontrol edin, gerekirse düzeltin.
4. Kartvizit yoksa **Şirket alan adı** kutusuna şirketin web adresini yazıp Enter'a basın.
5. Hazır olunca **Hesabı oluştur** yazın, söyleyin ya da **CRM'e gönder** düğmesine basın.
6. Aynı müşteri zaten varsa asistan sorar; "evet" derseniz yine de oluşturur.
7. Sonuç sohbette görünür; bağlantıya tıklayıp hesabı CRM'de açabilirsiniz.

### Fırsat eklemek

1. Pencerenin üstünden **Fırsatlar** sekmesine geçin (ya da **Fırsat Oluştur** düğmesine basın).
2. Mikrofona basıp görüşmeyi anlatın, örneğin: "Örnek A.Ş. ile 10 bin dolarlık bulut paketi konuştuk, olasılık yüzde 60, ay sonuna kadar teklif vereceğiz."
3. Asistan müşteriyi bulur ve formu doldurur. Kontrol edip **Fırsatı oluştur** düğmesine basın.

### İpuçları

- **Sıfırla** düğmesi sohbeti ve formları temizler; yeni bir müşteriye geçerken kullanın.
- Hızlı düğmeler (Formu doldur, Şirketi araştır, Rakipleri kimler?, Toplantı notu hazırla, Tanışma e-postası) sık sorulan işleri tek tıkla yapar.
- Telefondan kullanırken **Telefonun kamerasını kullan** ile telefonun kendi kamerası açılır.

## Gereksinimler

- **Google Chrome** (sesli kullanım için gerekir; konuşmayı Chrome yazıya çevirir).
- Mac ya da Windows bilgisayar ve internet bağlantısı.
- Bir **CRM hesabı**, CRM API adresi ve bu hesabın **API anahtarı**.
- OpenAI uyumlu bir **yapay zeka modeli** (fotoğraf okuyabilen): adresi, anahtarı ve model adı (yöneticinizden alınır).

## Kurulum (bir kez)

1. Rust'ı kurun (Terminal'e yapıştırın, sorulara Enter deyin):
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```
   Bitince Terminal'i kapatıp yeniden açın.
2. Proje klasörüne girin ve ayar dosyasını oluşturun:
   ```bash
   cd kartvisit-asistani
   cp .env.example .env
   open -e .env
   ```
3. Açılan dosyada örnek değerlerin yerine kendi bilgilerinizi yazıp kaydedin:
   - `LLM_BASE_URL`, `LLM_API_KEY`, `LLM_MODEL` : yapay zeka modelinin adresi, anahtarı ve adı
   - `CRM_API_URL`, `CRM_API_KEY` : CRM API adresi ve API anahtarınız
   - İsterseniz `CRM_WEB_URL` ("CRM'de aç" bağlantıları için) ve `CRM_AI_URL` (zenginleştirme için)
4. Uygulamayı başlatın:
   ```bash
   cargo run --release
   ```
   İlk açılış birkaç dakika sürer. Sonraki seferlerde sadece bu komut yeterlidir.
5. Chrome'da şu adresi açın: **http://127.0.0.1:8000**

Durdurmak için Terminal'de **Ctrl + C** tuşlarına basın.

## Gizlilik ve güvenlik

- Anahtarlarınız sadece kendi bilgisayarınızdaki `.env` dosyasında durur. Bu dosyayı kimseyle paylaşmayın.
- Uygulama varsayılan olarak sadece sizin bilgisayarınızdan açılır.
- Fotoğraflar ve sohbet bilgisayarınıza kaydedilmez; tek kalıcı kayıt yeri CRM'dir.
- Hesaplar ve fırsatlar, API anahtarı kime aitse onun adına açılır.

## Sorun olursa

- **`cargo: command not found`:** Terminal'i kapatıp açın ya da kurulumun 1. adımını tekrarlayın.
- **Sayfa açılmıyor ("Cannot GET /"):** Adresi tam olarak `http://127.0.0.1:8000` yazın. Olmazsa `.env` dosyasına `BIND_ADDR=127.0.0.1:8001` ekleyip `http://127.0.0.1:8001` adresini açın.
- **Mikrofon çalışmıyor:** Sayfayı Google Chrome ile açın ve mikrofon iznini verin.
- **"Model çok yoğun" uyarısı:** Biraz bekleyip tekrar deneyin.
- **CRM hatası:** `.env` içindeki `CRM_API_URL` ve `CRM_API_KEY` değerlerini kontrol edin.
- **Uygulama açılırken "ortam değişkeni eksik" hatası:** Hatada adı geçen satırı `.env` dosyasına ekleyin (örnek: `.env.example`).
