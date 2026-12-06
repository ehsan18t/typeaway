//! Bundled paired Light/Dark palette families and accent color overrides.

use std::rc::Rc;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Theme, ThemeConfig, ThemeMode, ThemeRegistry, h_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Global, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, rgb,
};

use crate::config::{self, AccentColor, Config, Palette, ThemePreference};

const BUNDLED_THEMES: &str = include_str!("../../assets/theme.json");

#[derive(Clone, Copy, PartialEq, Eq)]
struct AppliedAppearance {
    mode: ThemeMode,
    palette: Palette,
    accent: AccentColor,
}

impl Global for AppliedAppearance {}

#[derive(Clone, Copy)]
struct AccentTokens {
    primary: u32,
    hover: u32,
    active: u32,
    foreground: u32,
    link: u32,
    link_hover: u32,
    link_active: u32,
}

const fn accent_tokens(accent: AccentColor, dark: bool) -> AccentTokens {
    #[allow(clippy::unreadable_literal, reason = "compact 0xRRGGBB colour table")]
    let (primary, hover, active, foreground, link, link_hover, link_active) = match (accent, dark) {
        (AccentColor::Ember, true) => (
            0xf06438, 0xf77850, 0xdc5329, 0x170f0c, 0xf58c6a, 0xf9a488, 0xf06438,
        ),
        (AccentColor::Ember, false) => (
            0xcf3b12, 0xbd350f, 0xa62e0c, 0xffffff, 0xb8320e, 0xcf3b12, 0x96280a,
        ),
        (AccentColor::Amber, true) => (
            0xf0a43c, 0xf6b55b, 0xdb912a, 0x1c1306, 0xf5bc69, 0xf8cd8c, 0xf0a43c,
        ),
        (AccentColor::Amber, false) => (
            0xb45804, 0x9f4d03, 0x874102, 0xffffff, 0x9c4a03, 0xb45804, 0x7d3b02,
        ),
        (AccentColor::Coral, true) => (
            0xf26d6d, 0xf78383, 0xde5858, 0x1f0b0b, 0xf79393, 0xfaadad, 0xf26d6d,
        ),
        (AccentColor::Coral, false) => (
            0xce3737, 0xbb2f2f, 0xa32727, 0xffffff, 0xb52c2c, 0xce3737, 0x942222,
        ),
        (AccentColor::Indigo, true) => (
            0x728dff, 0x88a0ff, 0x5c79f2, 0x0e1326, 0x94aaff, 0xadc0ff, 0x728dff,
        ),
        (AccentColor::Indigo, false) => (
            0x475ee8, 0x3b51d6, 0x3044bf, 0xffffff, 0x384dcf, 0x475ee8, 0x2b3eb0,
        ),
        (AccentColor::Sky, true) => (
            0x47b0f5, 0x66bff8, 0x319ce0, 0x081824, 0x73c6f9, 0x93d4fb, 0x47b0f5,
        ),
        (AccentColor::Sky, false) => (
            0x0375b4, 0x02669e, 0x025685, 0xffffff, 0x02649a, 0x0375b4, 0x02507c,
        ),
        (AccentColor::Emerald, true) => (
            0x3ec995, 0x56d6a6, 0x2eb381, 0x0c1b15, 0x63d9ad, 0x83e3bf, 0x3ec995,
        ),
        (AccentColor::Emerald, false) => (
            0x047c56, 0x036b4a, 0x02593e, 0xffffff, 0x036c4b, 0x047c56, 0x02563c,
        ),
    };
    AccentTokens {
        primary,
        hover,
        active,
        foreground,
        link,
        link_hover,
        link_active,
    }
}

fn hex(color: u32) -> SharedString {
    format!("#{color:06x}").into()
}

fn hex_alpha(color: u32, alpha: u8) -> SharedString {
    format!("#{color:06x}{alpha:02x}").into()
}

fn with_accent(base: &ThemeConfig, accent: AccentColor) -> Rc<ThemeConfig> {
    let dark = base.mode.is_dark();
    let tokens = accent_tokens(accent, dark);
    let primary = hex(tokens.primary);
    let foreground = hex(tokens.foreground);
    let link = hex(tokens.link);

    let mut config = base.clone();
    let colors = &mut config.colors;
    colors.primary = Some(primary.clone());
    colors.primary_hover = Some(hex(tokens.hover));
    colors.primary_active = Some(hex(tokens.active));
    colors.primary_foreground = Some(foreground.clone());
    colors.ring = Some(primary.clone());
    colors.caret = Some(primary.clone());
    colors.selection = Some(hex_alpha(tokens.primary, if dark { 0x40 } else { 0x33 }));
    colors.link = Some(link.clone());
    colors.link_hover = Some(hex(tokens.link_hover));
    colors.link_active = Some(hex(tokens.link_active));
    colors.list_active = Some(hex_alpha(tokens.primary, if dark { 0x1f } else { 0x1a }));
    colors.list_active_border = Some(primary.clone());
    colors.list_highlight_foreground = Some(link);
    colors.sidebar_primary = Some(primary.clone());
    colors.sidebar_primary_foreground = Some(foreground);
    colors.slider_bar = Some(primary.clone());
    colors.progress_bar = Some(primary);
    Rc::new(config)
}

/// Loads all bundled Light and Dark palettes into `ThemeRegistry`; `app::start` applies the
/// saved theme via [`sync_theme`] before opening any window.
pub(super) fn init(cx: &mut App) {
    ThemeRegistry::global_mut(cx)
        .load_themes_from_str(BUNDLED_THEMES)
        .expect("the bundled themes are valid");
}

/// Applies the configured theme mode, palette family, and accent across every open window.
pub fn sync_theme(window: Option<&Window>, cx: &mut App) {
    let config = cx.global::<Config>();
    let mode = match config.theme {
        ThemePreference::System => {
            let appearance = window.map_or_else(|| cx.window_appearance(), Window::appearance);
            ThemeMode::from(appearance)
        }
        ThemePreference::Light => ThemeMode::Light,
        ThemePreference::Dark => ThemeMode::Dark,
    };
    let wanted = AppliedAppearance {
        mode,
        palette: config.palette,
        accent: config.accent,
    };
    if cx.try_global::<AppliedAppearance>() == Some(&wanted) {
        return;
    }
    apply_appearance(wanted, cx);
}

/// Syncs the active theme with `window` now and whenever the OS switches light/dark mode.
pub fn observe_system_theme(window: &Window, cx: &mut App) {
    sync_theme(Some(window), cx);
    window
        .observe_window_appearance(|window, cx| {
            if cx.global::<Config>().theme == ThemePreference::System {
                sync_theme(Some(window), cx);
            }
        })
        .detach();
}

fn apply_appearance(wanted: AppliedAppearance, cx: &mut App) {
    let themes = ThemeRegistry::global(cx).themes();
    let light = with_accent(
        &themes[&SharedString::from(wanted.palette.theme_name(false))],
        wanted.accent,
    );
    let dark = with_accent(
        &themes[&SharedString::from(wanted.palette.theme_name(true))],
        wanted.accent,
    );
    Theme::update(cx, |theme| {
        theme.light_theme = light.clone();
        theme.dark_theme = dark.clone();
        let active = if wanted.mode.is_dark() { &dark } else { &light };
        theme.apply_config(active);
    });
    cx.set_global(wanted);
}

/// Representative `(surface, accent_surface)` preview colours for a palette swatch in the active
/// mode (picked to stay distinct against both dark popovers and white light popovers).
pub(super) fn palette_swatches(palette: Palette, dark: bool) -> (Hsla, Hsla) {
    #[allow(clippy::unreadable_literal, reason = "compact 0xRRGGBB colour table")]
    let (a, b) = match (palette, dark) {
        (Palette::Graphite, true) => (0x1c1d21, 0x3a3e49),
        (Palette::Graphite, false) => (0xe8ebf0, 0xcbd1dd),
        (Palette::WarmStone, true) => (0x191816, 0x38342f),
        (Palette::WarmStone, false) => (0xefeae1, 0xd5cdc0),
        (Palette::Neutral, true) => (0x141414, 0x343434),
        (Palette::Neutral, false) => (0xebebeb, 0xcfcfcf),
        (Palette::Slate, true) => (0x12161d, 0x2f3b50),
        (Palette::Slate, false) => (0xe2eaf5, 0xc0cfe4),
        (Palette::Mineral, true) => (0x141918, 0x32413d),
        (Palette::Mineral, false) => (0xe2ede8, 0xbed4cc),
    };
    (rgb(a).into(), rgb(b).into())
}

/// Row of 4 px-grid circular accent swatches shared by Home's popover and Settings.
pub(super) fn accent_swatches(id: &'static str, cx: &App) -> impl IntoElement + use<> {
    let current = cx.global::<Config>().accent;
    let dark = cx.theme().is_dark();
    h_flex().flex_none().items_center().gap_2().children(
        AccentColor::ALL
            .into_iter()
            .enumerate()
            .map(|(ix, accent)| {
                let selected = accent == current;
                let tokens = accent_tokens(accent, dark);
                let fill: Hsla = rgb(tokens.primary).into();
                let hover: Hsla = rgb(tokens.hover).into();
                let check: Hsla = rgb(tokens.foreground).into();
                div()
                    .id((id, ix))
                    .size_6()
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(fill)
                    .hover(move |s| s.bg(hover))
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(accent.label()).build(window, cx))
                    .when(selected, |this| {
                        this.child(Icon::new(IconName::Check).size_4().text_color(check))
                    })
                    .on_click(move |_, window, cx| {
                        if !selected {
                            config::update(cx, |c| c.accent = accent);
                            sync_theme(Some(window), cx);
                        }
                    })
            }),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use gpui_kit::component::{Theme, ThemeMode, ThemeSet};
    use gpui_kit::{Hsla, rgb};

    use super::{BUNDLED_THEMES, accent_tokens, with_accent};
    use crate::config::{AccentColor, Palette};

    #[test]
    fn bundled_theme_file_defines_light_and_dark_for_every_palette() {
        let set: ThemeSet = serde_json::from_str(BUNDLED_THEMES).expect("theme.json parses");
        for palette in Palette::ALL {
            for (dark, expected_mode) in [(false, ThemeMode::Light), (true, ThemeMode::Dark)] {
                let name = palette.theme_name(dark);
                let found = set
                    .themes
                    .iter()
                    .find(|t| t.name == name)
                    .unwrap_or_else(|| panic!("theme {name} exists"));
                assert_eq!(found.mode, expected_mode);
            }
        }
    }

    #[test]
    fn bundled_theme_file_has_no_unknown_color_keys() {
        let raw: serde_json::Value = serde_json::from_str(BUNDLED_THEMES).expect("valid JSON");
        let parsed: ThemeSet = serde_json::from_str(BUNDLED_THEMES).expect("theme.json parses");
        let raw_themes = raw["themes"].as_array().expect("themes array");
        assert_eq!(raw_themes.len(), parsed.themes.len());

        for (raw_theme, parsed_theme) in raw_themes.iter().zip(&parsed.themes) {
            let raw_keys: BTreeSet<&str> = raw_theme["colors"]
                .as_object()
                .expect("colors object")
                .keys()
                .map(String::as_str)
                .collect();
            let round_tripped = serde_json::to_value(&parsed_theme.colors).expect("serializes");
            let parsed_keys: BTreeSet<&str> = round_tripped
                .as_object()
                .expect("serialized colors object")
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, _)| k.as_str())
                .collect();
            let dropped: Vec<&str> = raw_keys.difference(&parsed_keys).copied().collect();
            assert!(
                dropped.is_empty(),
                "theme {} has unknown color keys dropped by ThemeConfigColors: {dropped:?}",
                parsed_theme.name
            );
        }
    }

    #[test]
    fn accent_overrides_apply_cleanly_to_all_palettes() {
        let set: ThemeSet = serde_json::from_str(BUNDLED_THEMES).expect("theme.json parses");
        for palette in Palette::ALL {
            for dark in [false, true] {
                let base = set
                    .themes
                    .iter()
                    .find(|t| t.name == palette.theme_name(dark))
                    .expect("palette theme exists");
                for accent in AccentColor::ALL {
                    let expected = accent_tokens(accent, dark);
                    let patched = with_accent(base, accent);
                    let mut theme = Theme::default();
                    theme.apply_config(&patched);
                    assert_eq!(theme.primary, Hsla::from(rgb(expected.primary)));
                    assert_eq!(
                        theme.primary_foreground,
                        Hsla::from(rgb(expected.foreground))
                    );
                    assert_eq!(theme.link, Hsla::from(rgb(expected.link)));
                    assert_eq!(theme.ring, Hsla::from(rgb(expected.primary)));
                }
            }
        }
    }
}
