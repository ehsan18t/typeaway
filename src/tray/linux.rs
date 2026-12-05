//! Native system tray menu for Linux, where `tray-icon` reports no click events.

use std::iter;

use tray_icon::TrayIconBuilder;
use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};

use super::Action;
use crate::config::Config;
use crate::languages;

pub struct NativeMenu {
    items: Vec<(MenuId, Action)>,
    captions: CheckMenuItem,
    microphones: Submenu,
    models: Submenu,
    languages: Submenu,
    /// The submenus' items, rebuilt with them.
    choices: Vec<(MenuId, Action)>,
    free_tier: CheckMenuItem,
}

impl NativeMenu {
    pub const USES_NATIVE_MENU: bool = true;

    pub fn attach(builder: TrayIconBuilder) -> anyhow::Result<(TrayIconBuilder, Self)> {
        let menu = Menu::new();
        let mut items = Vec::new();
        let open = MenuItem::new("Open Typeaway", true, None);
        items.push((open.id().clone(), Action::Open));
        let captions = CheckMenuItem::new("Live captions", true, false, None);
        items.push((captions.id().clone(), Action::ToggleCaptions));
        let microphones = Submenu::new("Microphone", true);
        let models = Submenu::new("Model", true);
        let languages = Submenu::new("Language", true);
        let free_tier = CheckMenuItem::new("Free tier key", true, false, None);
        items.push((free_tier.id().clone(), Action::FreeTier));
        let quit = MenuItem::new("Quit", true, None);
        items.push((quit.id().clone(), Action::Quit));
        menu.append(&open)?;
        menu.append(&captions)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&microphones)?;
        menu.append(&models)?;
        menu.append(&languages)?;
        menu.append(&free_tier)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;

        let builder = builder
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false);
        Ok((
            builder,
            Self {
                items,
                captions,
                microphones,
                models,
                languages,
                choices: Vec::new(),
                free_tier,
            },
        ))
    }

    pub fn set_captions_active(&self, active: bool) {
        self.captions.set_checked(active);
    }

    pub fn action(&self, id: &MenuId) -> Option<Action> {
        self.items
            .iter()
            .chain(&self.choices)
            .find_map(|(item, action)| (item == id).then(|| action.clone()))
    }

    pub fn show_choices(
        &mut self,
        config: &Config,
        microphones: &[(String, String)],
    ) -> anyhow::Result<()> {
        // Rebuilt rather than updated, because the microphones come and go.
        while self.microphones.remove_at(0).is_some() {}
        while self.models.remove_at(0).is_some() {}
        while self.languages.remove_at(0).is_some() {}
        self.choices.clear();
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
        let auto = CheckMenuItem::new("Auto-detect", true, config.languages.is_empty(), None);
        self.languages.append(&auto)?;
        self.choices
            .push((auto.id().clone(), Action::Language(String::new())));
        let all = languages::dictation_choices(&config.languages);
        let recent: Vec<_> = languages::recent_choices(&all, &config.recent_languages)
            .into_iter()
            .filter(|(code, _)| !code.is_empty())
            .collect();
        if !recent.is_empty() {
            self.languages.append(&PredefinedMenuItem::separator())?;
            for (code, name) in &recent {
                let checked = config.languages.iter().any(|l| l == code.as_ref());
                let item = CheckMenuItem::new(name.as_ref(), true, checked, None);
                self.languages.append(&item)?;
                self.choices
                    .push((item.id().clone(), Action::Language(code.to_string())));
            }
        }
        self.languages.append(&PredefinedMenuItem::separator())?;
        for (code, name) in all.iter().filter(|(code, _)| !code.is_empty()) {
            let checked = config.languages.iter().any(|l| l == code.as_ref());
            let item = CheckMenuItem::new(name.as_ref(), true, checked, None);
            self.languages.append(&item)?;
            self.choices
                .push((item.id().clone(), Action::Language(code.to_string())));
        }
        self.free_tier.set_checked(config.free_tier);
        Ok(())
    }
}
