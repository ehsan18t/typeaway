#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod config;
mod hotkeys;
mod keys;
mod paste;
mod pill;
mod provider;
mod session;
mod settings_ui;
mod tray;

use std::borrow::Cow;

use gpui_kit::{AssetSource, QuitMode, SharedString};

gpui_kit::assets::icon_assets!(ExtraIcons, [AudioLines, Keyboard, WandSparkles]);

/// gpui-kit's own icons plus the few extra Lucide icons Settings uses.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        Ok(paths)
    }
}

fn main() {
    tracing_subscriber::fmt::init();
    gpui_kit::application().with_assets(Assets).run(|cx| {
        gpui_kit::init(cx);
        cx.set_quit_mode(QuitMode::Explicit);
        if let Err(err) = app::start(cx) {
            tracing::error!("startup failed: {err:#}");
            cx.quit();
        }
    });
}
