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

use gpui_kit::QuitMode;

fn main() {
    tracing_subscriber::fmt::init();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            cx.set_quit_mode(QuitMode::Explicit);
            if let Err(err) = app::start(cx) {
                tracing::error!("startup failed: {err:#}");
                cx.quit();
            }
        });
}
