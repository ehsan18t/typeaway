//! The options of a select box or list, found by name or code.

use gpui_kit::SharedString;
use gpui_kit::component::searchable_list::{SearchableGroup, SearchableListItem};

use crate::languages;

/// An option: the value saved, and the label shown.
#[derive(Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: SharedString,
    pub label: SharedString,
}

impl SearchableListItem for Choice {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        self.label.to_lowercase().contains(&q) || self.value.to_lowercase().contains(&q)
    }
}

/// `(value, label)` pairs as options.
pub fn choices(options: &[(SharedString, SharedString)]) -> Vec<Choice> {
    options
        .iter()
        .map(|(value, label)| Choice {
            value: value.clone(),
            label: label.clone(),
        })
        .collect()
}

/// The `recent` picks above every language, or just every language when there are none yet.
pub fn recent_first(
    all: &[(SharedString, SharedString)],
    recent: &[String],
) -> Vec<SearchableGroup<Choice>> {
    let recent = languages::recent_choices(all, recent);
    let mut groups = Vec::with_capacity(2);
    if !recent.is_empty() {
        groups.push(SearchableGroup::new("Recent").items(choices(&recent)));
    }
    groups.push(SearchableGroup::new("All languages").items(choices(all)));
    groups
}

/// The values ticked for the dictation `languages`: Auto-detect (`""`) when there are none.
pub fn language_values(languages: &[String]) -> Vec<SharedString> {
    if languages.is_empty() {
        vec![SharedString::new_static("")]
    } else {
        languages.iter().cloned().map(SharedString::from).collect()
    }
}

/// Keeps `""` ("Auto-detect") mutually exclusive with concrete language codes: selecting any
/// language drops Auto-detect, and selecting Auto-detect (or unselecting the last language)
/// returns `[]`.
pub fn resolve_language_selection(previous: &[String], next: &[SharedString]) -> Vec<String> {
    let was_auto = previous.is_empty();
    let auto_selected = next.iter().any(|v| v.is_empty());
    if auto_selected && !was_auto {
        return Vec::new();
    }
    next.iter()
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use gpui_kit::SharedString;

    use super::resolve_language_selection;

    #[test]
    fn auto_detect_is_mutually_exclusive_with_concrete_languages() {
        let s = |v: &'static str| SharedString::new_static(v);
        // Picking a language while Auto-detect is active drops Auto-detect.
        assert_eq!(
            resolve_language_selection(&[], &[s(""), s("bn-BD")]),
            ["bn-BD"]
        );
        // Picking a second language keeps both.
        assert_eq!(
            resolve_language_selection(&["bn-BD".into()], &[s("bn-BD"), s("en-US")]),
            ["bn-BD", "en-US"]
        );
        // Clicking Auto-detect while concrete languages are active clears all others.
        assert_eq!(
            resolve_language_selection(
                &["bn-BD".into(), "en-US".into()],
                &[s("bn-BD"), s("en-US"), s("")]
            ),
            Vec::<String>::new()
        );
        // Unselecting the last language returns to Auto-detect (`[]`), never `[""]`.
        assert_eq!(
            resolve_language_selection(&["bn-BD".into()], &[]),
            Vec::<String>::new()
        );
        assert_eq!(resolve_language_selection(&[], &[]), Vec::<String>::new());
    }
}
