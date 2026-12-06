#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod autostart;
mod captions;
mod choice;
mod config;
mod history;
mod hotkeys;
mod instance;
mod keys;
mod languages;
mod logging;
mod os_window;
mod paste;
mod pill;
mod provider;
mod session;
mod tray;
mod ui;

use std::borrow::Cow;

use gpui_kit::{AssetSource, QuitMode, SharedString};

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        AppWindow,
        AudioLines,
        Captions,
        CircleQuestionMark,
        Clock,
        Keyboard,
        Languages,
        List,
        LogOut,
        PointerOff,
        SlidersHorizontal,
        Sparkles,
        Trash
    ]
);

/// The app icon, for `img`.
const APP_ICON: &str = "app/icon.svg";
/// The icon's wave, for `svg`, which the pill shows while the text is on its way.
const WAVE: &str = "app/wave.svg";
/// The same wave drawn large, which Home moves with the voice.
const WAVE_LARGE: &str = "app/wave-large.svg";

/// gpui-kit's own icons, the few extra Lucide icons the window uses, and the app icon.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match path {
            APP_ICON => {
                return Ok(Some(Cow::Borrowed(include_bytes!(
                    "../assets/icon-small.svg"
                ))));
            }
            WAVE => return Ok(Some(Cow::Borrowed(include_bytes!("../assets/wave.svg")))),
            WAVE_LARGE => {
                return Ok(Some(Cow::Borrowed(include_bytes!(
                    "../assets/wave-large.svg"
                ))));
            }
            _ => {}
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

fn main() -> anyhow::Result<()> {
    let instance = match instance::claim() {
        Ok(Some(instance)) => instance,
        Ok(None) => return Ok(()),
        Err(err) => {
            logging::append_direct(
                "ERROR",
                "typeaway::main",
                &format!("failed to claim single-instance lock: {err}"),
            );
            return Err(err.into());
        }
    };
    let _log_guard = logging::init();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        logs_available = logging::dir().is_ok(),
        "starting typeaway"
    );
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
            cx.spawn(async move |cx| {
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    });
    Ok(())
}
