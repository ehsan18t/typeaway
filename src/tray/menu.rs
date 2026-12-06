//! The tray's right-click menu, drawn like the rest of the app. Windows' own menus can only be
//! light or dark grey in the system font, so on Windows this replaces it; Linux reports no tray
//! clicks and keeps the system menu.

use std::iter;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::list::{List as ListView, ListDelegate, ListEvent, ListState};
use gpui_kit::component::searchable_list::{
    SearchableGroup, SearchableListItem as _, SearchableListItemElement,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, Div, ElementId, Entity,
    FocusHandle, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    ParentElement as _, Pixels, Render, SharedString, Size, Stateful,
    StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div, point,
    px, size,
};

use crate::app::{CaptionsActive, Event, Events};
use crate::choice::{Choice, language_values, recent_first, resolve_language_selection};
use crate::config::{self, Config, Formatting, LIVE_CAPTIONS_SUPPORTED};
use crate::{languages, os_window, ui};

const MENU_WIDTH: Pixels = px(240.);
/// A language list is this wide, its search box above the languages.
const LANGUAGES_WIDTH: Pixels = px(260.);
const SEARCH: Pixels = px(36.);
/// A list is as wide as its longest option, within these; a longer one is cut short.
const LIST_MIN_WIDTH: Pixels = px(160.);
const LIST_MAX_WIDTH: Pixels = px(340.);
const GAP: Pixels = px(4.);
const PADDING: Pixels = px(4.);
const ROW: Pixels = px(26.);
const DIVIDER: Pixels = px(7.);
/// A longer list scrolls, so new models don't stretch it.
const MOST_ROWS: usize = 8;

/// The lists that open beside the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Translate,
    Microphones,
    Models,
    Formatting,
    Languages,
}

impl List {
    /// How far down the menu its row is.
    fn row_top(self) -> Pixels {
        let after_open = PADDING + ROW + DIVIDER;
        // Live captions and (when supported) Click-through captions sit above Translate captions.
        let translate = after_open
            + ROW
                * if os_window::CLICK_THROUGH_SUPPORTED {
                    2.
                } else {
                    1.
                };
        let microphone = if LIVE_CAPTIONS_SUPPORTED {
            translate + ROW + DIVIDER
        } else {
            after_open
        };
        match self {
            Self::Translate => translate,
            Self::Microphones => microphone,
            Self::Models => microphone + ROW,
            Self::Formatting => microphone + ROW * 2.,
            Self::Languages => microphone + ROW * 3.,
        }
    }

    fn searchable(self) -> bool {
        matches!(self, Self::Languages | Self::Translate)
    }
}

/// The menu and, when one is open, a list beside it, in one window: a second window would take
/// focus from the first, which closes it.
pub struct TrayMenu {
    open: Option<List>,
    /// `(id, name)` pairs, the system default first.
    microphones: Vec<(String, String)>,
    /// The open language list, drawn like a Settings select box's.
    languages: Entity<ListState<LanguageList>>,
    focus: FocusHandle,
}

/// Opens the menu at the mouse pointer, creating its window the first time. `microphones` are
/// `(id, name)` pairs, without the system default.
pub fn show(
    handle: Option<WindowHandle<TrayMenu>>,
    microphones: &[(String, String)],
    cx: &mut App,
) -> anyhow::Result<WindowHandle<TrayMenu>> {
    let microphones: Vec<_> = iter::once((String::new(), "System default".to_owned()))
        .chain(microphones.iter().cloned())
        .collect();
    if let Some(handle) = handle {
        let shown = handle.update(cx, |menu, window, cx| {
            menu.microphones.clone_from(&microphones);
            menu.reveal(window, cx);
        });
        if shown.is_ok() {
            return Ok(handle);
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.), px(0.)),
            area(),
        ))),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    };
    cx.open_window(options, |window, cx| {
        os_window::frameless(window);
        ui::observe_system_theme(window, cx);
        cx.new(|cx| {
            // Like any menu, it goes away when something else is clicked.
            cx.observe_window_activation(window, |_, window, cx| {
                if !window.is_window_active() {
                    os_window::hide(window, cx);
                }
            })
            .detach();
            let languages =
                cx.new(|cx| ListState::new(LanguageList::default(), window, cx).searchable(true));
            cx.subscribe_in(&languages, window, TrayMenu::on_language_event)
                .detach();
            let mut menu = TrayMenu {
                open: None,
                microphones,
                languages,
                focus: cx.focus_handle(),
            };
            menu.reveal(window, cx);
            menu
        })
    })
}

impl TrayMenu {
    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_open(None, window, cx);
        os_window::place_menu_and_show(window, area(), cx);
        self.focus.focus(window, cx);
    }

    /// Opens `open` beside the menu, a language list with an empty search box to type into.
    fn set_open(&mut self, open: Option<List>, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == open {
            return;
        }
        self.open = open;
        let config = cx.global::<Config>();
        let (all, recent, ticked) = match open {
            Some(List::Languages) => (
                languages::dictation_choices(&config.languages),
                config.recent_languages.clone(),
                language_values(&config.languages),
            ),
            Some(List::Translate) => {
                let current = config.captions_translate_to.as_deref();
                (
                    languages::translate_choices(current),
                    config.recent_translations.clone(),
                    vec![current.unwrap_or_default().to_owned().into()],
                )
            }
            _ => {
                self.focus.focus(window, cx);
                cx.notify();
                return;
            }
        };
        self.languages.update(cx, |list, cx| {
            let delegate = list.delegate_mut();
            delegate.groups = recent_first(&all, &recent);
            delegate.ticked = ticked;
            list.set_selected_index(None, window, cx);
            list.set_query("", window, cx);
            list.focus(window, cx);
        });
        cx.notify();
    }

    /// Ticks or unticks a dictation language, keeping the list open to pick more; switches the
    /// caption translation and closes the menu. Esc closes it too.
    fn on_language_event(
        &mut self,
        list: &Entity<ListState<LanguageList>>,
        event: &ListEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ListEvent::Confirm(ix) => {
                let Some(code) = list
                    .read(cx)
                    .delegate()
                    .choice(*ix)
                    .map(|c| c.value.to_string())
                else {
                    return;
                };
                match self.open {
                    Some(List::Languages) => {
                        let previous = cx.global::<Config>().languages.clone();
                        let mut next = language_values(&previous);
                        match next.iter().position(|value| *value == code) {
                            Some(at) => _ = next.remove(at),
                            None => next.push(code.into()),
                        }
                        let languages = resolve_language_selection(&previous, &next);
                        let ticked = language_values(&languages);
                        config::update(cx, |c| c.set_languages(languages));
                        list.update(cx, |list, cx| {
                            list.delegate_mut().ticked = ticked;
                            cx.notify();
                        });
                    }
                    Some(List::Translate) => {
                        os_window::hide(window, cx);
                        let to = (!code.is_empty()).then_some(code);
                        config::update(cx, |c| c.set_translate_to(to));
                    }
                    _ => {}
                }
            }
            ListEvent::Cancel => os_window::hide(window, cx),
            ListEvent::Select(_) => {}
        }
    }
}

/// A language list's rows: the recent picks above every language, narrowed by the search.
#[derive(Default)]
struct LanguageList {
    groups: Vec<SearchableGroup<Choice>>,
    /// `groups` narrowed to the search.
    shown: Vec<SearchableGroup<Choice>>,
    ticked: Vec<SharedString>,
    query: SharedString,
}

impl LanguageList {
    fn choice(&self, ix: IndexPath) -> Option<&Choice> {
        self.shown.get(ix.section)?.items.get(ix.row)
    }

    fn filter(&mut self, query: &str) {
        self.query = query.trim().to_owned().into();
        self.shown = self
            .groups
            .iter()
            .filter_map(|group| {
                let items: Vec<_> = group
                    .items
                    .iter()
                    .filter(|c| c.matches(&self.query))
                    .cloned()
                    .collect();
                (!items.is_empty()).then(|| SearchableGroup::new(group.title.clone()).items(items))
            })
            .collect();
    }
}

impl ListDelegate for LanguageList {
    type Item = SearchableListItemElement;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.filter(query);
        Task::ready(())
    }

    fn sections_count(&self, _: &App) -> usize {
        self.shown.len()
    }

    fn items_count(&self, section: usize, _: &App) -> usize {
        self.shown.get(section).map_or(0, |group| group.items.len())
    }

    fn render_section_header(
        &mut self,
        section: usize,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<impl IntoElement> {
        let group = self.shown.get(section)?;
        Some(
            div()
                .py_0p5()
                .px_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(group.title.clone()),
        )
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let choice = self.choice(ix)?;
        let label = choice.render_highlighted(&self.query, window, cx);
        Some(
            SearchableListItemElement::new(ix.row)
                .checked(self.ticked.contains(&choice.value))
                .child(div().min_w_0().truncate().child(label)),
        )
    }

    fn set_selected_index(
        &mut self,
        _: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
    }
}

/// Room for the menu at the bottom left and the tallest list on its right.
fn area() -> Size<Pixels> {
    size(
        MENU_WIDTH + GAP + LIST_MAX_WIDTH,
        menu_height().max(searchable_height()),
    )
}

/// Open, (Live captions, Click-through captions, Translate captions), Microphone, Model, Smart
/// formatting, Dictation languages, and Exit, separated into sections by dividers.
fn menu_height() -> Pixels {
    let (rows, dividers) = if LIVE_CAPTIONS_SUPPORTED {
        if os_window::CLICK_THROUGH_SUPPORTED {
            (9., 3.)
        } else {
            (8., 3.)
        }
    } else {
        (6., 2.)
    };
    PADDING * 2. + ROW * rows + DIVIDER * dividers
}

fn list_height(options: usize) -> Pixels {
    #[allow(clippy::cast_precision_loss, reason = "a menu has a handful of rows")]
    let rows = options.min(MOST_ROWS) as f32;
    PADDING * 2. + ROW * rows
}

/// A language list's height: its search box, and as many rows as the longest other list.
fn searchable_height() -> Pixels {
    list_height(MOST_ROWS) + SEARCH
}

fn models(cx: &App) -> usize {
    cx.global::<Config>().provider().models().len()
}

impl Render for TrayMenu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let height = window.bounds().size.height;
        let menu = panel(cx)
            .absolute()
            .bottom_0()
            .left_0()
            .w(MENU_WIDTH)
            .h(menu_height())
            .children(self.menu(&view, cx));
        let list = self.open.map(|open| {
            let list_height = match open {
                List::Microphones => list_height(self.microphones.len()),
                List::Models => list_height(models(cx)),
                List::Formatting => list_height(Formatting::ALL.len()),
                List::Languages | List::Translate => searchable_height(),
            };
            // Level with its row, like a system submenu, unless that runs off the bottom.
            let top = (height - menu_height() + open.row_top() - PADDING)
                .min(height - list_height)
                .max(px(0.));
            let scroll_id = match open {
                List::Microphones => "options-microphones",
                List::Models => "options-models",
                List::Formatting => "options-formatting",
                List::Languages => "options-languages",
                List::Translate => "options-translate",
            };
            panel(cx)
                .absolute()
                .left(MENU_WIDTH + GAP)
                .top(top)
                .h(list_height)
                .map(|this| {
                    if open.searchable() {
                        this.p_0().w(LANGUAGES_WIDTH).child(
                            ListView::new(&self.languages)
                                .search_placeholder("Search languages…")
                                .p_1(),
                        )
                    } else {
                        this.min_w(LIST_MIN_WIDTH).max_w(LIST_MAX_WIDTH).child(
                            div()
                                .id(scroll_id)
                                .h_full()
                                .overflow_y_scroll()
                                .children(self.options(open, cx)),
                        )
                    }
                })
        });
        div()
            .track_focus(&self.focus)
            .on_key_down(|event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    os_window::hide(window, cx);
                }
            })
            // The window's empty part counts as outside the menu.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                os_window::hide(window, cx);
            })
            .size_full()
            .relative()
            .text_size(px(12.))
            .text_color(cx.theme().foreground)
            .child(menu)
            .children(list)
    }
}

impl TrayMenu {
    fn opener(
        &self,
        id: &'static str,
        icon: Icon,
        label: &'static str,
        list: Option<List>,
        view: &WeakEntity<Self>,
        cx: &App,
    ) -> Stateful<Div> {
        let hover = view.clone();
        row(id, Some(icon), label, cx)
            .when_some(list, |this, target| {
                let click = view.clone();
                this.child(
                    Icon::new(IconName::ChevronRight)
                        .small()
                        .text_color(cx.theme().muted_foreground),
                )
                .when(self.open == Some(target), |this| {
                    this.bg(cx.theme().list_hover)
                })
                .on_click(move |_, window, cx| {
                    let _ = click.update(cx, |menu, cx| menu.set_open(Some(target), window, cx));
                })
            })
            .on_hover(move |&hovered, window, cx| {
                if hovered {
                    let _ = hover.update(cx, |menu, cx| menu.set_open(list, window, cx));
                }
            })
    }

    fn menu(&self, view: &WeakEntity<Self>, cx: &App) -> Vec<AnyElement> {
        let captions_active = cx.global::<CaptionsActive>().0;
        let mut rows = vec![
            self.opener("open", Icon::new(Lucide::AppWindow), "Open", None, view, cx)
                .on_click(closing(|cx| cx.global::<Events>().send(Event::OpenWindow)))
                .into_any_element(),
            divider(cx).into_any_element(),
        ];
        if LIVE_CAPTIONS_SUPPORTED {
            rows.push(
                self.opener(
                    "captions",
                    Icon::new(Lucide::Captions),
                    "Live captions",
                    None,
                    view,
                    cx,
                )
                .child(
                    Switch::new("captions-switch")
                        .xsmall()
                        .checked(captions_active),
                )
                .on_click(closing(|cx| {
                    cx.global::<Events>().send(Event::ToggleCaptions);
                }))
                .into_any_element(),
            );
            if os_window::CLICK_THROUGH_SUPPORTED {
                let click_through = cx.global::<Config>().captions_click_through;
                rows.push(
                    self.opener(
                        "click-through",
                        Icon::new(Lucide::PointerOff),
                        "Click-through captions",
                        None,
                        view,
                        cx,
                    )
                    .child(
                        Switch::new("click-through-switch")
                            .xsmall()
                            .checked(click_through),
                    )
                    .on_click(closing(move |cx| {
                        config::update(cx, |c| c.captions_click_through = !click_through);
                    }))
                    .into_any_element(),
                );
            }
            rows.push(
                self.opener(
                    "translate",
                    Icon::new(Lucide::Languages),
                    "Translate captions",
                    Some(List::Translate),
                    view,
                    cx,
                )
                .into_any_element(),
            );
            rows.push(divider(cx).into_any_element());
        }
        for (id, icon, label, list) in [
            (
                "microphones",
                Icon::new(IconName::Mic),
                "Microphone",
                List::Microphones,
            ),
            (
                "models",
                Icon::new(Lucide::AudioLines),
                "Model",
                List::Models,
            ),
            (
                "formatting",
                Icon::new(Lucide::Sparkles),
                "Smart formatting",
                List::Formatting,
            ),
            (
                "languages",
                Icon::new(IconName::Globe),
                "Dictation languages",
                List::Languages,
            ),
        ] {
            rows.push(
                self.opener(id, icon, label, Some(list), view, cx)
                    .into_any_element(),
            );
        }
        rows.push(divider(cx).into_any_element());
        rows.push(
            self.opener("quit", Icon::new(Lucide::LogOut), "Exit", None, view, cx)
                .on_click(closing(|cx| cx.global::<Events>().send(Event::Quit)))
                .into_any_element(),
        );
        rows
    }

    /// The list's options, the one in use ticked.
    fn options(&self, list: List, cx: &App) -> Vec<AnyElement> {
        let config = cx.global::<Config>();
        match list {
            List::Microphones => self
                .microphones
                .iter()
                .map(|(id, name)| {
                    let id = id.clone();
                    choice(
                        format!("mic-{id}"),
                        name.clone(),
                        id == config.microphone,
                        cx,
                    )
                    .on_click(closing(move |cx| {
                        config::update(cx, |c| c.microphone.clone_from(&id));
                    }))
                    .into_any_element()
                })
                .collect(),
            List::Models => {
                let provider = config.provider();
                let current = provider.model(&config.model).id;
                provider
                    .models()
                    .iter()
                    .map(|model| {
                        let id = model.id;
                        choice(
                            format!("model-{id}"),
                            model.name.to_owned(),
                            id == current,
                            cx,
                        )
                        .when_some(model.note(), |this, note| {
                            this.tooltip(move |window, cx| {
                                Tooltip::new(note.clone()).build(window, cx)
                            })
                        })
                        .on_click(closing(move |cx| {
                            config::update(cx, |c| c.model = id.into());
                        }))
                        .into_any_element()
                    })
                    .collect()
            }
            List::Formatting => Formatting::ALL
                .into_iter()
                .map(|mode| {
                    let tip = (mode == Formatting::Custom)
                        .then(|| config.provider().format_model_for(&config.model))
                        .flatten()
                        .map(|formatter| match formatter.free_limit {
                            Some(limit) => format!("Uses {} ({limit})", formatter.name),
                            None => format!("Uses {}", formatter.name),
                        });
                    choice(
                        format!("formatting-{}", mode.label()),
                        mode.label().to_owned(),
                        mode == config.formatting,
                        cx,
                    )
                    .when_some(tip, |this, tip| {
                        this.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    })
                    .on_click(closing(move |cx| {
                        config::update(cx, |c| c.set_formatting(mode));
                    }))
                    .into_any_element()
                })
                .collect(),
            // Drawn by `LanguageList`.
            List::Languages | List::Translate => Vec::new(),
        }
    }
}

/// The menu's and the lists' surface. It keeps clicks from reaching the window's empty part.
fn panel(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .p(PADDING)
        .rounded(px(8.))
        .bg(theme.popover)
        .border_1()
        .border_color(theme.border)
}

/// A click handler that closes the menu, then does `action`.
fn closing(
    action: impl Fn(&mut App) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    move |_, window, cx| {
        os_window::hide(window, cx);
        action(cx);
    }
}

/// A line that highlights under the pointer.
fn row(
    id: impl Into<SharedString>,
    icon: Option<Icon>,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let hover = theme.list_hover;
    let muted = theme.muted_foreground;
    h_flex()
        .id(ElementId::Name(id.into()))
        .flex_none()
        .h(ROW)
        .px_2()
        .gap_2()
        .rounded(px(5.))
        .cursor_pointer()
        .hover(move |this| this.bg(hover))
        .when_some(icon, |this, icon| {
            this.child(icon.small().flex_none().text_color(muted))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(label.into()),
        )
}

/// One of a list's options, ticked when it's the one in use.
fn choice(id: String, label: String, current: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    row(id, None, label, cx)
        .pl_6()
        .relative()
        .when(current, |this| {
            this.child(
                div().absolute().left_2().child(
                    Icon::new(IconName::Check)
                        .xsmall()
                        .text_color(theme.primary),
                ),
            )
        })
}

fn divider(cx: &App) -> impl IntoElement {
    div()
        .flex_none()
        .h(DIVIDER)
        .flex()
        .items_center()
        .child(div().w_full().h_px().bg(cx.theme().border))
}

#[cfg(test)]
mod tests {
    use gpui_kit::SharedString;
    use gpui_kit::component::IndexPath;

    use super::{DIVIDER, LIVE_CAPTIONS_SUPPORTED, LanguageList, List, PADDING, ROW, menu_height};
    use crate::choice::recent_first;

    fn sample_languages() -> LanguageList {
        let s = SharedString::new_static;
        let all = [
            (s(""), s("Auto-detect")),
            (s("bn-BD"), s("Bengali (Bangladesh)")),
            (s("en-US"), s("English (US)")),
            (s("ja-JP"), s("Japanese")),
        ];
        let recent = vec!["en-US".to_owned()];
        LanguageList {
            groups: recent_first(&all, &recent),
            ..LanguageList::default()
        }
    }

    #[test]
    fn search_drops_empty_recent_group_so_first_index_resolves() {
        let mut list = sample_languages();
        list.filter("bengali");
        assert_eq!(list.shown.len(), 1);
        assert_eq!(list.shown[0].title, "All languages");
        assert_eq!(
            list.choice(IndexPath::default()).map(|c| c.value.as_ref()),
            Some("bn-BD"),
        );

        list.filter("  english ");
        assert_eq!(list.shown.len(), 2);
        assert_eq!(list.shown[0].title, "Recent");
        assert_eq!(
            list.choice(IndexPath::default()).map(|c| c.value.as_ref()),
            Some("en-US"),
        );

        list.filter("klingon");
        assert!(list.shown.is_empty());
        assert!(list.choice(IndexPath::default()).is_none());

        list.filter("");
        assert_eq!(list.shown.len(), 2);
        assert_eq!(list.shown[0].items.len(), 1);
        assert_eq!(list.shown[1].items.len(), 4);
    }

    #[test]
    fn menu_height_matches_submenu_row_offsets() {
        if LIVE_CAPTIONS_SUPPORTED {
            assert_eq!(
                List::Translate.row_top() + ROW + DIVIDER,
                List::Microphones.row_top(),
            );
        }
        assert_eq!(
            List::Languages.row_top() + ROW + DIVIDER + ROW + PADDING,
            menu_height(),
        );
    }
}
