//! Windows uses the custom GPUI menu in `tray::menu`, so the native tray menu is a no-op here.

use tray_icon::TrayIconBuilder;
use tray_icon::menu::MenuId;

use super::Action;
use crate::config::Config;

pub struct NativeMenu;

#[allow(
    clippy::unnecessary_wraps,
    clippy::unused_self,
    reason = "no-op matching tray/linux.rs"
)]
impl NativeMenu {
    pub const USES_NATIVE_MENU: bool = false;

    pub fn attach(builder: TrayIconBuilder) -> anyhow::Result<(TrayIconBuilder, Self)> {
        Ok((builder, Self))
    }

    pub fn action(&self, _id: &MenuId) -> Option<Action> {
        None
    }

    pub fn show_choices(
        &mut self,
        _config: &Config,
        _microphones: &[(String, String)],
    ) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn set_captions_active(&self, _active: bool) {}
}
