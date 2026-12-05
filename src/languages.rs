//! Built-in BCP-47 language list for transcription language pickers.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    pub code: &'static str,
    pub name: &'static str,
}

const fn lang(code: &'static str, name: &'static str) -> Language {
    Language { code, name }
}

/// Supported transcription languages for Gemini (`languageCodes`), sorted by `name`.
///
/// Covers every unique BCP-47 code from the Gemini 3.5 Transcribe documentation plus common
/// regional locales used with Gemini speech recognition (such as `es-ES` and `ar-SA`).
pub const ALL: &[Language] = &[
    lang("af-ZA", "Afrikaans"),
    lang("sq-AL", "Albanian"),
    lang("am-ET", "Amharic"),
    lang("ar-EG", "Arabic (Egypt)"),
    lang("ar-SA", "Arabic (Saudi Arabia)"),
    lang("hy-AM", "Armenian"),
    lang("rup-BG", "Aromanian (Bulgaria)"),
    lang("as-IN", "Assamese"),
    lang("az-AZ", "Azerbaijani"),
    lang("eu-ES", "Basque"),
    lang("be-BY", "Belarusian"),
    lang("bn-BD", "Bengali (Bangladesh)"),
    lang("bn-IN", "Bengali (India)"),
    lang("bs-BA", "Bosnian"),
    lang("bg-BG", "Bulgarian"),
    lang("my-MM", "Burmese"),
    lang("yue-Hant-HK", "Cantonese (Traditional)"),
    lang("ca-ES", "Catalan"),
    lang("ceb", "Cebuano"),
    lang("hr-HR", "Croatian"),
    lang("cs-CZ", "Czech"),
    lang("da-DK", "Danish"),
    lang("nl-NL", "Dutch"),
    lang("en-AU", "English (Australia)"),
    lang("en-CA", "English (Canada)"),
    lang("en-IN", "English (India)"),
    lang("en-GB", "English (UK)"),
    lang("en-US", "English (US)"),
    lang("et-EE", "Estonian"),
    lang("fil-PH", "Filipino"),
    lang("fi-FI", "Finnish"),
    lang("fr-CA", "French (Canada)"),
    lang("fr-FR", "French (France)"),
    lang("gl-ES", "Galician"),
    lang("ka-GE", "Georgian"),
    lang("de-DE", "German"),
    lang("el-GR", "Greek"),
    lang("gu-IN", "Gujarati"),
    lang("ha-NG", "Hausa"),
    lang("he-IL", "Hebrew"),
    lang("hi-IN", "Hindi"),
    lang("hu-HU", "Hungarian"),
    lang("is-IS", "Icelandic"),
    lang("id-ID", "Indonesian"),
    lang("it-IT", "Italian"),
    lang("ja-JP", "Japanese"),
    lang("jv-ID", "Javanese"),
    lang("kea-CV", "Kabuverdianu"),
    lang("kn-IN", "Kannada"),
    lang("kk-KZ", "Kazakh"),
    lang("km-KH", "Khmer"),
    lang("ko-KR", "Korean"),
    lang("ky-KG", "Kyrgyz"),
    lang("lv-LV", "Latvian"),
    lang("ln-CD", "Lingala"),
    lang("lt-LT", "Lithuanian"),
    lang("mk-MK", "Macedonian"),
    lang("ms-MY", "Malay"),
    lang("ml-IN", "Malayalam"),
    lang("mt-MT", "Maltese"),
    lang("cmn-Hans-CN", "Mandarin Chinese (Simplified)"),
    lang("cmn-Hant-TW", "Mandarin Chinese (Traditional)"),
    lang("mr-IN", "Marathi"),
    lang("mn-MN", "Mongolian"),
    lang("ne-NP", "Nepali"),
    lang("nb-NO", "Norwegian"),
    lang("or-IN", "Odia (Oriya)"),
    lang("fa-IR", "Persian (Farsi)"),
    lang("pl-PL", "Polish"),
    lang("pt-BR", "Portuguese (Brazil)"),
    lang("pt-PT", "Portuguese (Portugal)"),
    lang("pa-IN", "Punjabi"),
    lang("pa-Guru-IN", "Punjabi (Gurmukhi)"),
    lang("ro-RO", "Romanian"),
    lang("ru-RU", "Russian"),
    lang("sr-RS", "Serbian"),
    lang("sd-Arab-IN", "Sindhi (Arabic)"),
    lang("si-LK", "Sinhala"),
    lang("sk-SK", "Slovak"),
    lang("sl-SI", "Slovenian"),
    lang("es-419", "Spanish (Latin America)"),
    lang("es-MX", "Spanish (Mexico)"),
    lang("es-ES", "Spanish (Spain)"),
    lang("es-US", "Spanish (US)"),
    lang("sw-KE", "Swahili (Kenya)"),
    lang("sv-SE", "Swedish"),
    lang("tg-TJ", "Tajik"),
    lang("ta-IN", "Tamil"),
    lang("te-IN", "Telugu"),
    lang("th-TH", "Thai"),
    lang("tr-TR", "Turkish"),
    lang("uk-UA", "Ukrainian"),
    lang("ur-PK", "Urdu"),
    lang("uz-UZ", "Uzbek"),
    lang("vi-VN", "Vietnamese"),
    lang("zu-ZA", "Zulu"),
];

/// Returns the display name for a BCP-47 language code, matched case-insensitively.
#[must_use]
pub fn name(code: &str) -> Option<&'static str> {
    ALL.iter()
        .find(|language| language.code.eq_ignore_ascii_case(code))
        .map(|language| language.name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{ALL, name};

    #[test]
    fn codes_and_names_are_non_empty_and_unique() {
        let mut codes = HashSet::new();
        let mut names = HashSet::new();
        for language in ALL {
            assert!(!language.code.trim().is_empty(), "empty language code");
            assert!(!language.name.trim().is_empty(), "empty language name");
            assert!(
                codes.insert(language.code.to_ascii_lowercase()),
                "duplicate language code: {}",
                language.code
            );
            assert!(
                names.insert(language.name),
                "duplicate language name: {}",
                language.name
            );
        }
    }

    #[test]
    fn sorted_alphabetically_by_name() {
        for pair in ALL.windows(2) {
            assert!(
                pair[0].name < pair[1].name,
                "languages out of order: {:?} before {:?}",
                pair[0].name,
                pair[1].name
            );
        }
    }

    #[test]
    fn lookup_is_case_insensitive() {
        assert_eq!(name("bn-BD"), Some("Bengali (Bangladesh)"));
        assert_eq!(name("en-us"), Some("English (US)"));
        assert_eq!(name("CMN-HANS-CN"), Some("Mandarin Chinese (Simplified)"));
        assert_eq!(name("xx-YY"), None);
    }
}
