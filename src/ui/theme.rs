//! Bundled light/dark themes, dark surface palettes, and accent color overrides.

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

use crate::config::{self, AccentColor, Config, DarkPalette, ThemePreference};

const LIGHT_THEME: &str = "Typeaway Light";
const BUNDLED_THEMES: &str = include_str!("../../assets/theme.json");

#[derive(Clone, Copy, PartialEq, Eq)]
struct AppliedAppearance {
    mode: ThemeMode,
    dark_palette: DarkPalette,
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
            0xe84a1e, 0xd94116, 0xc23710, 0xffffff, 0xc93b13, 0xe84a1e, 0xa82f0d,
        ),
        (AccentColor::Amber, true) => (
            0xf0a43c, 0xf6b55b, 0xdb912a, 0x1c1306, 0xf5bc69, 0xf8cd8c, 0xf0a43c,
        ),
        (AccentColor::Amber, false) => (
            0xc86a05, 0xb45e04, 0x9a4f03, 0xffffff, 0xb45309, 0xc86a05, 0x92400e,
        ),
        (AccentColor::Coral, true) => (
            0xf26d6d, 0xf78383, 0xde5858, 0x1f0b0b, 0xf79393, 0xfaadad, 0xf26d6d,
        ),
        (AccentColor::Coral, false) => (
            0xdc4646, 0xc93939, 0xb32e2e, 0xffffff, 0xc23535, 0xdc4646, 0xa12828,
        ),
        (AccentColor::Indigo, true) => (
            0x728dff, 0x88a0ff, 0x5c79f2, 0x0e1326, 0x94aaff, 0xadc0ff, 0x728dff,
        ),
        (AccentColor::Indigo, false) => (
            0x4f66f5, 0x4056e3, 0x3448cc, 0xffffff, 0x3f54db, 0x4f66f5, 0x3143b8,
        ),
        (AccentColor::Sky, true) => (
            0x47b0f5, 0x66bff8, 0x319ce0, 0x081824, 0x73c6f9, 0x93d4fb, 0x47b0f5,
        ),
        (AccentColor::Sky, false) => (
            0x0284c7, 0x0374b0, 0x036396, 0xffffff, 0x0369a1, 0x0284c7, 0x075985,
        ),
        (AccentColor::Emerald, true) => (
            0x3ec995, 0x56d6a6, 0x2eb381, 0x0c1b15, 0x63d9ad, 0x83e3bf, 0x3ec995,
        ),
        (AccentColor::Emerald, false) => (
            0x04875e, 0x037350, 0x036043, 0xffffff, 0x047857, 0x04875e, 0x065f46,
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

/// Loads the bundled light and dark palettes into `ThemeRegistry` and applies the defaults.
pub(super) fn init(cx: &mut App) {
    ThemeRegistry::global_mut(cx)
        .load_themes_from_str(BUNDLED_THEMES)
        .expect("the bundled themes are valid");
    let default = AppliedAppearance {
        mode: ThemeMode::from(cx.window_appearance()),
        dark_palette: DarkPalette::default(),
        accent: AccentColor::default(),
    };
    apply_appearance(default, cx);
}

/// Applies the configured theme, dark palette, and accent across every open window.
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
        dark_palette: config.dark_palette,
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
    let light = with_accent(&themes[&SharedString::from(LIGHT_THEME)], wanted.accent);
    let dark = with_accent(
        &themes[&SharedString::from(wanted.dark_palette.label())],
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

/// Representative `(background, surface)` preview colours for a dark palette swatch.
pub(super) fn dark_palette_swatches(palette: DarkPalette) -> (Hsla, Hsla) {
    #[allow(clippy::unreadable_literal, reason = "compact 0xRRGGBB colour table")]
    let (bg, surface) = match palette {
        DarkPalette::SoftGraphite => (0x1c1d21, 0x31343d),
        DarkPalette::WarmCharcoal => (0x191816, 0x2f2c28),
        DarkPalette::ObsidianNeutral => (0x141414, 0x2b2b2b),
        DarkPalette::MidnightSlate => (0x12161d, 0x263042),
        DarkPalette::DeepMineral => (0x141918, 0x293532),
    };
    (rgb(bg).into(), rgb(surface).into())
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
                        config::update(cx, |c| c.accent = accent);
                        sync_theme(Some(window), cx);
                    })
            }),
    )
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::{Theme, ThemeMode, ThemeSet};
    use gpui_kit::{Hsla, rgb};

    use super::{BUNDLED_THEMES, LIGHT_THEME, accent_tokens, with_accent};
    use crate::config::{AccentColor, DarkPalette};

    #[test]
    fn bundled_theme_file_defines_light_and_all_dark_palettes() {
        let set: ThemeSet = serde_json::from_str(BUNDLED_THEMES).expect("theme.json parses");
        let light = set
            .themes
            .iter()
            .find(|t| t.name == LIGHT_THEME)
            .expect("Typeaway Light exists");
        assert_eq!(light.mode, ThemeMode::Light);

        for palette in DarkPalette::ALL {
            let dark = set
                .themes
                .iter()
                .find(|t| t.name == palette.label())
                .unwrap_or_else(|| panic!("dark palette {} exists", palette.label()));
            assert_eq!(dark.mode, ThemeMode::Dark);
        }
    }

    #[test]
    fn accent_overrides_apply_cleanly_to_light_and_dark_themes() {
        let set: ThemeSet = serde_json::from_str(BUNDLED_THEMES).expect("theme.json parses");
        let light = set
            .themes
            .iter()
            .find(|t| t.name == LIGHT_THEME)
            .expect("Typeaway Light exists");
        let dark = set
            .themes
            .iter()
            .find(|t| t.name == DarkPalette::default().label())
            .expect("default dark palette exists");

        for accent in AccentColor::ALL {
            for base in [light, dark] {
                let expected = accent_tokens(accent, base.mode.is_dark());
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
