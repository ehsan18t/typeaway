//! Built-in BCP-47 language lists for transcription and live translation pickers.

use std::iter;

use gpui_kit::SharedString;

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

/// Supported target languages for Gemini Live Translate (`targetLanguageCode`), sorted by `name`.
///
/// Mirrors the official Gemini 4 Live Translate supported-languages table with distinct BCP-47
/// target codes.
pub const TRANSLATE_TARGETS: &[Language] = &[
    lang("af", "Afrikaans"),
    lang("ak", "Akan"),
    lang("sq", "Albanian"),
    lang("am", "Amharic"),
    lang("ar", "Arabic"),
    lang("hy", "Armenian"),
    lang("az", "Azerbaijani"),
    lang("eu", "Basque"),
    lang("be", "Belarusian"),
    lang("bn", "Bengali"),
    lang("bg", "Bulgarian"),
    lang("my", "Burmese (Myanmar)"),
    lang("ca", "Catalan"),
    lang("zh-Hans", "Chinese (Simplified)"),
    lang("zh-Hant", "Chinese (Traditional)"),
    lang("hr", "Croatian"),
    lang("cs", "Czech"),
    lang("da", "Danish"),
    lang("nl", "Dutch"),
    lang("en", "English"),
    lang("et", "Estonian"),
    lang("fil", "Filipino"),
    lang("fi", "Finnish"),
    lang("fr", "French"),
    lang("gl", "Galician"),
    lang("ka", "Georgian"),
    lang("de", "German"),
    lang("el", "Greek"),
    lang("gu", "Gujarati"),
    lang("ha", "Hausa"),
    lang("he", "Hebrew"),
    lang("hi", "Hindi"),
    lang("hu", "Hungarian"),
    lang("is", "Icelandic"),
    lang("id", "Indonesian"),
    lang("it", "Italian"),
    lang("ja", "Japanese"),
    lang("jv", "Javanese"),
    lang("kn", "Kannada"),
    lang("kk", "Kazakh"),
    lang("km", "Khmer"),
    lang("rw", "Kinyarwanda"),
    lang("ko", "Korean"),
    lang("lo", "Lao"),
    lang("lv", "Latvian"),
    lang("lt", "Lithuanian"),
    lang("mk", "Macedonian"),
    lang("ms", "Malay"),
    lang("ml", "Malayalam"),
    lang("mr", "Marathi"),
    lang("mn", "Mongolian"),
    lang("ne", "Nepali"),
    lang("no", "Norwegian"),
    lang("fa", "Persian"),
    lang("pl", "Polish"),
    lang("pt-BR", "Portuguese (Brazil)"),
    lang("pt-PT", "Portuguese (Portugal)"),
    lang("pa", "Punjabi"),
    lang("ro", "Romanian"),
    lang("ru", "Russian"),
    lang("sr", "Serbian"),
    lang("sd", "Sindhi"),
    lang("si", "Sinhala"),
    lang("sk", "Slovak"),
    lang("sl", "Slovenian"),
    lang("es", "Spanish"),
    lang("su", "Sundanese"),
    lang("sw", "Swahili"),
    lang("sv", "Swedish"),
    lang("ta", "Tamil"),
    lang("te", "Telugu"),
    lang("th", "Thai"),
    lang("tr", "Turkish"),
    lang("uk", "Ukrainian"),
    lang("ur", "Urdu"),
    lang("uz", "Uzbek"),
    lang("vi", "Vietnamese"),
    lang("zu", "Zulu"),
];

/// Curated target language codes shown in the tray `Translate ›` submenu.
pub const QUICK_TRANSLATE: &[&str] = &["en", "bn", "ar", "es", "fr", "de", "hi", "ja"];

/// Returns the display name for a BCP-47 language code, matched case-insensitively.
#[must_use]
pub fn name(code: &str) -> Option<&'static str> {
    ALL.iter()
        .find(|language| language.code.eq_ignore_ascii_case(code))
        .map(|language| language.name)
}

/// Returns the display name for a Live Translate target code, matched case-insensitively.
#[must_use]
pub fn translate_name(code: &str) -> Option<&'static str> {
    TRANSLATE_TARGETS
        .iter()
        .find(|language| language.code.eq_ignore_ascii_case(code))
        .map(|language| language.name)
}

/// The dictation language choices as `(code, name)`: Auto-detect (`""`) first, then the
/// catalog, then any saved code the catalog lacks (say, from an older config) so it isn't dropped.
pub fn dictation_choices(saved: &[String]) -> Vec<(SharedString, SharedString)> {
    let unknown = saved
        .iter()
        .filter(|code| !code.is_empty() && name(code).is_none());
    iter::once(("".into(), "Auto-detect".into()))
        .chain(ALL.iter().map(|l| (l.code.into(), l.name.into())))
        .chain(unknown.map(|code| (code.clone().into(), code.clone().into())))
        .collect()
}

/// The caption translation choices as `(code, name)`: Off (`""`) first, then the catalog, then
/// the saved code if the catalog lacks it.
pub fn translate_choices(saved: Option<&str>) -> Vec<(SharedString, SharedString)> {
    let unknown = saved.filter(|code| !code.is_empty() && translate_name(code).is_none());
    iter::once(("".into(), "Off (original language)".into()))
        .chain(
            TRANSLATE_TARGETS
                .iter()
                .map(|l| (l.code.into(), l.name.into())),
        )
        .chain(unknown.map(|code| (code.to_owned().into(), code.to_owned().into())))
        .collect()
}

/// Of `choices`, the `recent` ones, newest first.
pub fn recent_choices(
    choices: &[(SharedString, SharedString)],
    recent: &[String],
) -> Vec<(SharedString, SharedString)> {
    recent
        .iter()
        .filter_map(|code| choices.iter().find(|(c, _)| c == code).cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        ALL, Language, QUICK_TRANSLATE, TRANSLATE_TARGETS, dictation_choices, name, recent_choices,
        translate_name,
    };

    fn assert_valid_sorted_list(list: &[Language]) {
        let mut codes = HashSet::new();
        let mut names = HashSet::new();
        for language in list {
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
        for pair in list.windows(2) {
            assert!(
                pair[0].name < pair[1].name,
                "languages out of order: {:?} before {:?}",
                pair[0].name,
                pair[1].name
            );
        }
    }

    #[test]
    fn lists_are_unique_non_empty_and_sorted() {
        assert_valid_sorted_list(ALL);
        assert_valid_sorted_list(TRANSLATE_TARGETS);
        assert!(
            TRANSLATE_TARGETS.len() >= 70,
            "expected 70+ translate targets, found {}",
            TRANSLATE_TARGETS.len()
        );
    }

    #[test]
    fn quick_translate_codes_exist_in_translate_targets() {
        let mut seen = HashSet::new();
        for code in QUICK_TRANSLATE {
            assert!(
                seen.insert(code.to_ascii_lowercase()),
                "duplicate quick-translate code: {code}"
            );
            assert!(
                translate_name(code).is_some(),
                "quick-translate code missing from TRANSLATE_TARGETS: {code}"
            );
        }
    }

    #[test]
    fn lookup_is_case_insensitive() {
        assert_eq!(name("bn-BD"), Some("Bengali (Bangladesh)"));
        assert_eq!(name("en-us"), Some("English (US)"));
        assert_eq!(name("CMN-HANS-CN"), Some("Mandarin Chinese (Simplified)"));
        assert_eq!(name("xx-YY"), None);

        assert_eq!(translate_name("en"), Some("English"));
        assert_eq!(translate_name("BN"), Some("Bengali"));
        assert_eq!(translate_name("zh-hans"), Some("Chinese (Simplified)"));
        assert_eq!(translate_name("PT-br"), Some("Portuguese (Brazil)"));
        assert_eq!(translate_name("xx"), None);
    }

    #[test]
    fn choices_keep_unknown_saved_codes_and_recents_keep_their_order() {
        let choices = dictation_choices(&["en".into(), "bn-BD".into()]);
        assert_eq!(choices[0], ("".into(), "Auto-detect".into()));
        assert!(choices.iter().any(|(code, _)| code == "en"));
        assert_eq!(
            choices.iter().filter(|(code, _)| code == "bn-BD").count(),
            1
        );

        let recent = recent_choices(&choices, &["bn-BD".into(), "gone".into(), String::new()]);
        let codes: Vec<_> = recent.iter().map(|(code, _)| code.as_ref()).collect();
        assert_eq!(codes, ["bn-BD", ""]);
    }
}
