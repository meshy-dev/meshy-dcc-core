//! The language of the pages Meshy DCC serves to the browser itself: the
//! connect page and the sign-in callback pages. They come in the four
//! languages of the management page, chosen from the browser's
//! `Accept-Language`, and English when it names none of them.

/// A language the browser pages are written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PageLanguage {
    #[default]
    En,
    ZhCn,
    Ja,
    Ko,
}

impl PageLanguage {
    /// Every language, English first.
    pub const ALL: [Self; 4] = [Self::En, Self::ZhCn, Self::Ja, Self::Ko];

    /// The language an `Accept-Language` header prefers: the supported one
    /// with the highest weight, the earliest of equal weights, and English
    /// when there is none. Any `zh` tag reads as Simplified Chinese, the
    /// only Chinese the pages have.
    #[must_use]
    pub fn from_accept_language(header: Option<&str>) -> Self {
        let mut best: Option<(u16, Self)> = None;
        for item in header.unwrap_or_default().split(',') {
            let mut parts = item.split(';');
            let tag = parts.next().unwrap_or_default().trim();
            let Some(language) = Self::of_tag(tag) else {
                continue;
            };
            let weight = parts
                .filter_map(|param| {
                    let (key, value) = param.split_once('=')?;
                    key.trim().eq_ignore_ascii_case("q").then(|| q_value(value))
                })
                .next()
                .unwrap_or(Some(1000));
            let Some(weight) = weight.filter(|weight| *weight > 0) else {
                continue;
            };
            if best.is_none_or(|(best, _)| weight > best) {
                best = Some((weight, language));
            }
        }
        best.map(|(_, language)| language).unwrap_or_default()
    }

    /// The language of a tag (`zh-CN`, `ja`, `en-GB`), by its primary
    /// subtag.
    fn of_tag(tag: &str) -> Option<Self> {
        let primary = tag.split(['-', '_']).next().unwrap_or_default();
        match primary.to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "zh" => Some(Self::ZhCn),
            "ja" => Some(Self::Ja),
            "ko" => Some(Self::Ko),
            _ => None,
        }
    }

    /// The BCP 47 tag of the page (`lang` attribute, `Content-Language`).
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
            Self::Ja => "ja",
            Self::Ko => "ko",
        }
    }
}

/// A `q` value in thousandths: `0` to `1` with up to three decimals.
/// Anything else is not a weight.
fn q_value(raw: &str) -> Option<u16> {
    let raw = raw.trim();
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let thousandths: u16 = format!("{fraction:0<3}").parse().ok()?;
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browsers_preferred_supported_language_is_chosen() {
        for (header, expected) in [
            (None, PageLanguage::En),
            (Some(""), PageLanguage::En),
            (Some("en-US,en;q=0.9"), PageLanguage::En),
            (Some("zh-CN,zh;q=0.9,en;q=0.8"), PageLanguage::ZhCn),
            (Some("zh-TW"), PageLanguage::ZhCn),
            (Some("zh-Hans-CN"), PageLanguage::ZhCn),
            (Some("ja"), PageLanguage::Ja),
            (Some("ja-JP;q=0.5"), PageLanguage::Ja),
            (Some("ko-KR,ko;q=0.9"), PageLanguage::Ko),
            (Some("KO"), PageLanguage::Ko),
            // Unsupported languages are skipped, then the best weight wins.
            (Some("fr-FR,fr;q=0.9,ja;q=0.8,en;q=0.7"), PageLanguage::Ja),
            (Some("en;q=0.5, ko;q=0.8"), PageLanguage::Ko),
            // Equal weights: the earlier one.
            (Some("ko;q=0.8,ja;q=0.8"), PageLanguage::Ko),
            // `q=0` means "not this one".
            (Some("ja;q=0, ko"), PageLanguage::Ko),
            (Some("ja;q=0"), PageLanguage::En),
            // Nothing supported, a wildcard, or a malformed weight: English.
            (Some("fr, de"), PageLanguage::En),
            (Some("*"), PageLanguage::En),
            (Some("ja;q=2"), PageLanguage::En),
            (Some("ja;q=0.12345"), PageLanguage::En),
            (Some("ja;q=abc, ko;q=0.1"), PageLanguage::Ko),
        ] {
            assert_eq!(
                PageLanguage::from_accept_language(header),
                expected,
                "{header:?}"
            );
        }
    }

    #[test]
    fn every_language_has_its_tag() {
        let tags: Vec<_> = PageLanguage::ALL.iter().map(|l| l.tag()).collect();
        assert_eq!(tags, ["en", "zh-CN", "ja", "ko"]);
    }
}
