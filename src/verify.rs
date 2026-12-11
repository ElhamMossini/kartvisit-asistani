//! Uydurma iletişim bilgisi koruması.
//!
//! Modeller şirketlerin telefon numarasını / e-posta adresini sık sık "tahmin ediyor". Bu modül,
//! modelin yazdığı her telefonu ve e-postayı kaynak metinlerde (kullanıcının mesajı, kart, form,
//! okunan web sitesi) arar; kaynakta geçmeyenleri siler. Kural: kaynağı yoksa hiç yazılmasın.

use std::collections::HashSet;

/// Bir telefonun karşılaştırma anahtarı: son 9 rakam (0212… ile +90 212… aynı sayılır).
/// 7'den az rakam varsa telefon sayılmaz.
pub fn phone_key(s: &str) -> Option<String> {
    let digits: Vec<char> = s.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 7 {
        return None;
    }
    let start = digits.len().saturating_sub(9);
    Some(digits[start..].iter().collect())
}

/// Metindeki telefon numarası gibi görünen parçaların bayt aralıkları.
/// Telefon sayılan: `+`, `0` ya da `(` ile başlayan ve en az 7 rakamlı, veya en az 10 rakamlı dizi.
/// (Böylece "1998", "250 çalışan", "1.250.000 TL" gibi sayılar telefon sanılmaz.)
pub fn phone_spans(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let (pos, c) = chars[i];
        let prev_alnum = i > 0 && chars[i - 1].1.is_alphanumeric();
        if prev_alnum || !(c == '+' || c == '(' || c.is_ascii_digit()) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut last_digit = None;
        let mut digits = 0;
        let mut seps = 0;
        while j < chars.len() {
            let ch = chars[j].1;
            if ch.is_ascii_digit() {
                digits += 1;
                seps = 0;
                last_digit = Some(j);
            } else if matches!(ch, ' ' | '-' | '.' | '(' | ')' | '/' | '+' | '\u{a0}') {
                // En fazla 2 ayraç üst üste (ör. ") " ya da " ("); fazlası numaranın bittiğini gösterir.
                seps += 1;
                if seps > 2 {
                    break;
                }
            } else {
                break;
            }
            j += 1;
        }
        let Some(end_idx) = last_digit else {
            i += 1;
            continue;
        };
        let next_alnum = chars.get(end_idx + 1).is_some_and(|(_, ch)| ch.is_alphanumeric());
        let first_digit = chars[i..=end_idx].iter().find(|(_, ch)| ch.is_ascii_digit()).map(|x| x.1);
        let phone_like = c == '+' || c == '(' || first_digit == Some('0') || digits >= 10;
        if (7..=15).contains(&digits) && phone_like && !next_alnum {
            let end = chars[end_idx].0 + chars[end_idx].1.len_utf8();
            out.push((pos, end));
            i = end_idx + 1;
        } else {
            i = end_idx + 1;
        }
    }
    out
}

/// Metindeki e-posta adresleri (bayt aralığı ile).
pub fn email_spans(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@');
    let mut start = None;
    for (pos, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        if is_part(c) {
            start.get_or_insert(pos);
            continue;
        }
        if let Some(s) = start.take() {
            let word = text[s..pos].trim_end_matches(['.', '-', '_']);
            if let Some((user, domain)) = word.split_once('@') {
                if !user.is_empty() && domain.contains('.') && !domain.contains('@') {
                    out.push((s, s + word.len()));
                }
            }
        }
    }
    out
}

/// Sohbette silinen numaranın yerine yazılan not.
pub const CHAT_MARK: &str = "[doğrulanamadı, resmi siteden kontrol edin]";

/// Kaynak metinlerden "bilinen" telefon anahtarları ve e-postalar.
#[derive(Default)]
pub struct KnownContacts {
    phones: HashSet<String>,
    emails: HashSet<String>,
}

impl KnownContacts {
    pub fn from_sources<'a>(sources: impl IntoIterator<Item = &'a str>) -> Self {
        let mut k = Self::default();
        for src in sources {
            for (a, b) in phone_spans(src) {
                if let Some(key) = phone_key(&src[a..b]) {
                    k.phones.insert(key);
                }
            }
            for (a, b) in email_spans(src) {
                k.emails.insert(src[a..b].to_lowercase());
            }
        }
        k
    }

    pub fn phone_ok(&self, phone: &str) -> bool {
        phone_key(phone).is_some_and(|key| self.phones.contains(&key))
    }

    pub fn email_ok(&self, email: &str) -> bool {
        self.emails.contains(&email.trim().to_lowercase())
    }

    /// Kaynakta geçmeyen telefonları ve e-postaları metinden siler. Dönüş: (yeni metin, silinen sayısı).
    pub fn scrub(&self, text: &str) -> (String, usize) {
        self.scrub_with(text, CHAT_MARK)
    }

    /// `scrub` ile aynı, ama silinen yerin yerine `mark` yazılır (boş olabilir; fazla boşluklar toparlanır).
    pub fn scrub_with(&self, text: &str, mark: &str) -> (String, usize) {
        let mut cuts: Vec<(usize, usize)> = phone_spans(text)
            .into_iter()
            .filter(|&(a, b)| !self.phone_ok(&text[a..b]))
            .chain(email_spans(text).into_iter().filter(|&(a, b)| !self.email_ok(&text[a..b])))
            .collect();
        if cuts.is_empty() {
            return (text.to_owned(), 0);
        }
        cuts.sort();
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        let mut n = 0;
        for (a, b) in cuts {
            if a < last {
                continue;
            }
            out.push_str(&text[last..a]);
            out.push_str(mark);
            last = b;
            n += 1;
        }
        out.push_str(&text[last..]);
        if mark.is_empty() {
            out = out.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
            out = out.replace(" ,", ",").replace(" .", ".").replace("()", "").replace("( )", "");
        }
        (out, n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telefonlar_bulunur() {
        let t = "Tel: 0212 555 12 34, GSM +90 (532) 111-22-33. Kuruluş 1998, 250 çalışan, ciro 1.250.000 TL.";
        let spans: Vec<&str> = phone_spans(t).into_iter().map(|(a, b)| &t[a..b]).collect();
        assert_eq!(spans, vec!["0212 555 12 34", "+90 (532) 111-22-33"]);
    }

    #[test]
    fn farkli_yazimlar_ayni_numara() {
        let k = KnownContacts::from_sources(["Ofis: +90 212 555 12 34"]);
        assert!(k.phone_ok("0212 555 1234"));
        assert!(k.phone_ok("(0212) 555-12-34"));
        assert!(!k.phone_ok("0212 444 12 34"));
    }

    #[test]
    fn kaynaksiz_iletisim_silinir() {
        let k = KnownContacts::from_sources(["Kartta: info@bilvera.com, 0312 444 55 66"]);
        let (t, n) = k.scrub("Telefon: 0312 444 55 66 ya da 0850 123 45 00. E-posta info@bilvera.com, satis@bilvera.com.");
        assert_eq!(n, 2);
        assert!(t.contains("0312 444 55 66") && t.contains("info@bilvera.com"));
        assert!(!t.contains("0850") && !t.contains("satis@"));
    }

    #[test]
    fn siradan_sayilar_dokunulmaz() {
        let k = KnownContacts::default();
        let s = "2019'da kuruldu, 1500 müşteri, 12.500.000 TL ciro.";
        assert_eq!(k.scrub(s), (s.to_owned(), 0));
    }
}
