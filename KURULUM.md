# Kartvizit Asistanı: Kurulum (Mac)

Bir kez yapılır, yaklaşık 10 dakika sürer.

## 1. Rust'ı kurun

Terminal'i açın (Spotlight → "Terminal") ve şunu yapıştırın:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Soru gelirse Enter'a basın. Bitince Terminal'i kapatıp yeniden açın. Kontrol:

```bash
cargo --version
```

Kurulum her zaman en güncel sürümü getirir.

## 2. Klasörü yerleştirin

`kartvizit-asistani` klasörünü Masaüstüne koyun, sonra:

```bash
cd ~/Desktop/kartvizit-asistani
cp .env.example .env
open -e .env
```

Açılan dosyada iki satırı doldurup kaydedin:

- `LLM_API_KEY=`: Google Gemini anahtarı (https://aistudio.google.com/apikey, ücretsiz)
- `PLUSCLOUDS_API_KEY=`: kendi PlusClouds API token'ınız (profil → API Tokens)

Anahtarları kimseyle paylaşmayın. Hesaplar bu token'ın sahibi adına açılır.

## 3. Çalıştırın

```bash
cargo run --release
```

İlk seferde paketler indirilip derlenir (birkaç dakika). `Cargo.lock` sayesinde herkes birebir aynı paket sürümlerini kullanır. Terminalde sunucunun dinlemeye başladığını gösteren satır çıkınca tarayıcıda açın:

**http://localhost:8000**

Durdurmak için Terminal'de **Ctrl + C**. Sonraki seferlerde sadece 3. adım yeterli.

## Kısa kullanım

1. **+ Hesap Oluştur** düğmesine basın.
2. Asistana kartvizitin fotoğrafını gönderin (kamera ya da galeri).
3. Form dolunca kontrol edin, sonra **Sisteme kaydet** yazın ya da **CRM'e gönder** düğmesine basın.

## Sorun olursa

- `cargo: command not found`: Terminal'i kapatıp açın ya da 1. adımı tekrarlayın.
- "Model şu an çok yoğun": Ücretsiz Gemini yoğun. Biraz bekleyip tekrar deneyin.
- PlusClouds hatası: `.env` içindeki token'ı kontrol edin.
