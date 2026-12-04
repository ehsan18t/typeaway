use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    PasteLast,
    Retry,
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
            ("Open STT Typer", Action::Open),
            ("Paste last", Action::PasteLast),
            ("Retry last", Action::Retry),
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
            // Left click opens the window; the menu is on right click.
            .with_menu_on_left_click(false)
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

fn icon() -> anyhow::Result<Icon> {
    let image = image::load_from_memory(include_bytes!("../assets/icon-64.png"))?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Icon::from_rgba(image.into_raw(), width, height)?)
}
