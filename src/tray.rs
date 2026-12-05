use std::iter;

use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::config::Config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Open,
    Quit,
    /// Use this microphone; empty for the system default.
    Microphone(String),
    Model(&'static str),
    FreeTier,
}

pub struct Tray {
    icon: TrayIcon,
    items: Vec<(MenuId, Action)>,
    microphones: Submenu,
    models: Submenu,
    /// The submenus' items, rebuilt with them.
    choices: Vec<(MenuId, Action)>,
    free_tier: CheckMenuItem,
    waiting: bool,
}

impl Tray {
    pub fn new() -> anyhow::Result<Self> {
        let menu = Menu::new();
        let mut items = Vec::new();
        let open = MenuItem::new("Open Typeaway", true, None);
        items.push((open.id().clone(), Action::Open));
        let microphones = Submenu::new("Microphone", true);
        let models = Submenu::new("Model", true);
        let free_tier = CheckMenuItem::new("Free tier key", true, false, None);
        items.push((free_tier.id().clone(), Action::FreeTier));
        let quit = MenuItem::new("Quit", true, None);
        items.push((quit.id().clone(), Action::Quit));
        menu.append_items(&[
            &open,
            &PredefinedMenuItem::separator(),
            &microphones,
            &models,
            &free_tier,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // Left click opens the window. On right click the app shows its own menu
            // (`tray_menu`); this one stays for Linux, which reports no tray clicks.
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false)
            .with_tooltip(TOOLTIP)
            .with_icon(icon(false)?)
            .build()?;
        Ok(Self {
            icon,
            items,
            microphones,
            models,
            choices: Vec::new(),
            free_tier,
            waiting: false,
        })
    }

    pub fn action(&self, id: &MenuId) -> Option<Action> {
        self.items
            .iter()
            .chain(&self.choices)
            .find_map(|(item, action)| (item == id).then(|| action.clone()))
    }

    /// Lists `microphones` (`(id, name)` pairs) and the provider's models, ticking the ones
    /// `config` uses, and ticks Free tier key to match it.
    pub fn show_choices(
        &mut self,
        config: &Config,
        microphones: &[(String, String)],
    ) -> anyhow::Result<()> {
        // Rebuilt rather than updated, because the microphones come and go.
        while self.microphones.remove_at(0).is_some() {}
        while self.models.remove_at(0).is_some() {}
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
        self.free_tier.set_checked(config.free_tier);
        Ok(())
    }

    /// Marks the icon with an orange dot while a failed dictation waits for a retry.
    pub fn set_waiting(&mut self, waiting: bool) -> anyhow::Result<()> {
        if waiting == self.waiting {
            return Ok(());
        }
        self.icon.set_icon(Some(icon(waiting)?))?;
        self.icon.set_tooltip(Some(if waiting {
            "Typeaway · A dictation is waiting to be retried"
        } else {
            TOOLTIP
        }))?;
        self.waiting = waiting;
        Ok(())
    }
}

const TOOLTIP: &str = "Typeaway";

fn icon(waiting: bool) -> anyhow::Result<Icon> {
    let png: &[u8] = if waiting {
        include_bytes!("../assets/icon-64-waiting.png")
    } else {
        include_bytes!("../assets/icon-64.png")
    };
    let image = image::load_from_memory(png)?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Icon::from_rgba(image.into_raw(), width, height)?)
}
