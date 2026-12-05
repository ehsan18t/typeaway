use std::iter;

use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::config::{Config, LIVE_CAPTIONS_SUPPORTED};
use crate::languages;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Open,
    Quit,
    ToggleCaptions,
    /// Use this microphone; empty for the system default.
    Microphone(String),
    Model(&'static str),
    CaptionsTranslate(Option<String>),
    FreeTier,
}

pub struct Tray {
    icon: TrayIcon,
    items: Vec<(MenuId, Action)>,
    captions: Option<CheckMenuItem>,
    microphones: Submenu,
    models: Submenu,
    translate: Option<Submenu>,
    /// The submenus' items, rebuilt with them.
    choices: Vec<(MenuId, Action)>,
    free_tier: CheckMenuItem,
    waiting: bool,
    captions_active: bool,
}

impl Tray {
    pub fn new() -> anyhow::Result<Self> {
        let menu = Menu::new();
        let mut items = Vec::new();
        let open = MenuItem::new("Open Typeaway", true, None);
        items.push((open.id().clone(), Action::Open));
        let captions = LIVE_CAPTIONS_SUPPORTED.then(|| {
            let item = CheckMenuItem::new("Live captions", true, false, None);
            items.push((item.id().clone(), Action::ToggleCaptions));
            item
        });
        let microphones = Submenu::new("Microphone", true);
        let models = Submenu::new("Model", true);
        let translate = LIVE_CAPTIONS_SUPPORTED.then(|| Submenu::new("Translate", true));
        let free_tier = CheckMenuItem::new("Free tier key", true, false, None);
        items.push((free_tier.id().clone(), Action::FreeTier));
        let quit = MenuItem::new("Quit", true, None);
        items.push((quit.id().clone(), Action::Quit));
        menu.append(&open)?;
        menu.append(&PredefinedMenuItem::separator())?;
        if let Some(captions) = &captions {
            menu.append(captions)?;
        }
        menu.append(&microphones)?;
        menu.append(&models)?;
        if let Some(translate) = &translate {
            menu.append(translate)?;
        }
        menu.append(&free_tier)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // Left click opens the window. On right click the app shows its own menu
            // (`tray_menu`); this one stays for Linux, which reports no tray clicks.
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false)
            .with_tooltip(TOOLTIP)
            .with_icon(icon(IconState::Idle)?)
            .build()?;
        Ok(Self {
            icon,
            items,
            captions,
            microphones,
            models,
            translate,
            choices: Vec::new(),
            free_tier,
            waiting: false,
            captions_active: false,
        })
    }

    pub fn action(&self, id: &MenuId) -> Option<Action> {
        self.items
            .iter()
            .chain(&self.choices)
            .find_map(|(item, action)| (item == id).then(|| action.clone()))
    }

    /// Lists `microphones` (`(id, name)` pairs), models, and quick translate targets, ticking the
    /// active choices.
    pub fn show_choices(
        &mut self,
        config: &Config,
        microphones: &[(String, String)],
        captions_active: bool,
    ) -> anyhow::Result<()> {
        // Rebuilt rather than updated, because the microphones come and go.
        while self.microphones.remove_at(0).is_some() {}
        while self.models.remove_at(0).is_some() {}
        if let Some(translate) = &self.translate {
            while translate.remove_at(0).is_some() {}
        }
        self.choices.clear();
        if let Some(captions) = &self.captions {
            captions.set_checked(captions_active);
        }
        let default = (String::new(), "System default".to_owned());
        for (id, name) in iter::once(&default).chain(microphones) {
            let item = CheckMenuItem::new(name, true, *id == config.microphone, None);
            self.microphones.append(&item)?;
            self.choices
                .push((item.id().clone(), Action::Microphone(id.clone())));
        }
        let provider = config.provider();
        let current = provider.model(&config.model).id;
        for model in provider.models() {
            let item = CheckMenuItem::new(model.name, true, model.id == current, None);
            self.models.append(&item)?;
            self.choices
                .push((item.id().clone(), Action::Model(model.id)));
        }
        if let Some(translate) = &self.translate {
            for (code, label) in translate_choices(config.captions_translate_to.as_deref()) {
                let checked = config.captions_translate_to.as_deref() == code.as_deref();
                let item = CheckMenuItem::new(label, true, checked, None);
                translate.append(&item)?;
                self.choices
                    .push((item.id().clone(), Action::CaptionsTranslate(code)));
            }
        }
        self.free_tier.set_checked(config.free_tier);
        Ok(())
    }

    /// Marks the icon with an orange dot while a failed dictation waits for a retry.
    pub fn set_waiting(&mut self, waiting: bool) -> anyhow::Result<()> {
        if waiting == self.waiting {
            return Ok(());
        }
        self.waiting = waiting;
        self.refresh_icon()
    }

    /// Marks the icon active while live captions are running.
    pub fn set_captions_active(&mut self, active: bool) -> anyhow::Result<()> {
        if active == self.captions_active {
            return Ok(());
        }
        self.captions_active = active;
        if let Some(captions) = &self.captions {
            captions.set_checked(active);
        }
        self.refresh_icon()
    }

    fn refresh_icon(&mut self) -> anyhow::Result<()> {
        let (state, tooltip) = if self.captions_active {
            (IconState::Captions, "Typeaway · Live captions active")
        } else if self.waiting {
            (
                IconState::Waiting,
                "Typeaway · A dictation is waiting to be retried",
            )
        } else {
            (IconState::Idle, TOOLTIP)
        };
        self.icon.set_icon(Some(icon(state)?))?;
        self.icon.set_tooltip(Some(tooltip))?;
        Ok(())
    }
}

/// Curated target choices for the tray Translate submenu: `Off`, quick languages, plus the
/// currently selected target if it isn't in the quick list.
pub fn translate_choices(current: Option<&str>) -> Vec<(Option<String>, String)> {
    let mut out = Vec::with_capacity(1 + languages::QUICK_TRANSLATE.len() + 1);
    out.push((None, "Off (original language)".to_owned()));
    for &code in languages::QUICK_TRANSLATE {
        let label = languages::translate_name(code).unwrap_or(code).to_owned();
        out.push((Some(code.to_owned()), label));
    }
    if let Some(code) = current
        && !languages::QUICK_TRANSLATE
            .iter()
            .any(|q| q.eq_ignore_ascii_case(code))
    {
        let label = languages::translate_name(code).unwrap_or(code).to_owned();
        out.push((Some(code.to_owned()), label));
    }
    out
}

const TOOLTIP: &str = "Typeaway";

#[derive(Clone, Copy)]
enum IconState {
    Idle,
    Waiting,
    Captions,
}

fn icon(state: IconState) -> anyhow::Result<Icon> {
    let png: &[u8] = match state {
        IconState::Idle => include_bytes!("../assets/icon-64.png"),
        IconState::Waiting => include_bytes!("../assets/icon-64-waiting.png"),
        IconState::Captions => include_bytes!("../assets/icon-64-captions.png"),
    };
    let image = image::load_from_memory(png)?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Icon::from_rgba(image.into_raw(), width, height)?)
}
