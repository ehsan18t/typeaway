#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod autostart;
mod config;
mod history;
mod hotkeys;
mod instance;
mod keys;
mod os_window;
mod paste;
mod pill;
mod provider;
mod session;
mod tray;
mod ui;

use std::borrow::Cow;

use gpui_kit::{AssetSource, QuitMode, SharedString};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        AudioLines,
        Clock,
        House,
        Keyboard,
        ShieldCheck,
        Trash,
        WandSparkles
    ]
);

/// The app icon, for `img`.
const APP_ICON: &str = "app/icon.svg";

/// gpui-kit's own icons, the few extra Lucide icons the window uses, and the app icon.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON {
            return Ok(Some(Cow::Borrowed(include_bytes!("../assets/icon.svg"))));
        }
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

fn init_tracing() {
    let clamp = Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("tungstenite", LevelFilter::INFO)
        .with_target("tokio_tungstenite", LevelFilter::INFO)
        .with_target("reqwest", LevelFilter::INFO)
        .with_target("hyper", LevelFilter::INFO);
    let user_targets = std::env::var("RUST_LOG")
        .ok()
        .filter(|var| !var.is_empty())
        .and_then(|var| var.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO));
    tracing_subscriber::registry()
        .with(fmt::layer().with_filter(clamp))
        .with(user_targets)
        .init();
}

fn main() -> anyhow::Result<()> {
    init_tracing();
    let Some(instance) = instance::claim()? else {
        tracing::info!("already running, so asked that copy to open its window");
        return Ok(());
    };
    // reqwest is built without a crypto provider, so both it and the WebSocket use ring.
    #[allow(
        deprecated,
        reason = "ring lacks post-quantum key exchange; moving to aws-lc-rs is a separate change"
    )]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("nothing installs a crypto provider before this");
    gpui_kit::application().with_assets(Assets).run(|cx| {
        gpui_kit::init(cx);
        ui::init(cx);
        cx.set_quit_mode(QuitMode::Explicit);
        if let Err(err) = app::start(cx, instance) {
            tracing::error!("startup failed: {err:#}");
            cx.quit();
        }
    });
    Ok(())
}
