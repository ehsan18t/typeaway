use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PasteLast,
    Retry,
    Settings,
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    items: Vec<(MenuId, Action)>,
}

impl Tray {
    pub fn new() -> anyhow::Result<Self> {
        let menu = Menu::new();
        let mut items = Vec::new();
        for (label, action) in [
            ("Paste last", Action::PasteLast),
            ("Retry last", Action::Retry),
            ("Settings…", Action::Settings),
        ] {
            let item = MenuItem::new(label, true, None);
            menu.append(&item)?;
            items.push((item.id().clone(), action));
        }
        menu.append(&PredefinedMenuItem::separator())?;
        let quit = MenuItem::new("Quit", true, None);
        menu.append(&quit)?;
        items.push((quit.id().clone(), Action::Quit));

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("STT Typer")
            .with_icon(icon()?)
            .build()?;
        Ok(Self { _icon: icon, items })
    }

    pub fn action(&self, id: &MenuId) -> Option<Action> {
        self.items
            .iter()
            .find_map(|(item, action)| (item == id).then_some(*action))
    }
}

/// Placeholder until there is a real icon asset.
fn icon() -> anyhow::Result<Icon> {
    const SIZE: u32 = 32;
    let rgba = [0x4f, 0x8c, 0xff, 0xff].repeat((SIZE * SIZE) as usize);
    Ok(Icon::from_rgba(rgba, SIZE, SIZE)?)
}
