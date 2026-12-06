pub mod menu;

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod platform;

use tray_icon::menu::MenuId;
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::config::{Config, Formatting};

#[cfg_attr(windows, allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Open,
    Quit,
    ToggleCaptions,
    /// Use this microphone; empty for the system default.
    Microphone(String),
    Model(&'static str),
    Formatting(Formatting),
    /// Toggle a dictation language; empty selects Auto-detect.
    Language(String),
}

pub struct Tray {
    icon: TrayIcon,
    native: platform::NativeMenu,
    waiting: bool,
    captions_active: bool,
}

impl Tray {
    pub const USES_NATIVE_MENU: bool = platform::NativeMenu::USES_NATIVE_MENU;

    pub fn new() -> anyhow::Result<Self> {
        let builder = TrayIconBuilder::new()
            .with_tooltip(TOOLTIP)
            .with_icon(icon(IconState::Idle)?);
        let (builder, native) = platform::NativeMenu::attach(builder)?;
        let icon = builder.build()?;
        Ok(Self {
            icon,
            native,
            waiting: false,
            captions_active: false,
        })
    }

    pub fn action(&self, id: &MenuId) -> Option<Action> {
        self.native.action(id)
    }

    /// Lists `microphones` (`(id, name)` pairs) and models in the native Linux tray menu.
    pub fn show_choices(
        &mut self,
        config: &Config,
        microphones: &[(String, String)],
    ) -> anyhow::Result<()> {
        self.native.show_choices(config, microphones)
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
        // Always sync the native checkbox even when `active` didn't change: `muda` auto-toggles
        // a CheckMenuItem on click before our event runs, so a blocked start must snap it back.
        self.native.set_captions_active(active);
        if active == self.captions_active {
            return Ok(());
        }
        self.captions_active = active;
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

const TOOLTIP: &str = "Typeaway";

#[derive(Clone, Copy)]
enum IconState {
    Idle,
    Waiting,
    Captions,
}

fn icon(state: IconState) -> anyhow::Result<Icon> {
    let png: &[u8] = match state {
        IconState::Idle => include_bytes!("../../assets/icon-64.png"),
        IconState::Waiting => include_bytes!("../../assets/icon-64-waiting.png"),
        IconState::Captions => include_bytes!("../../assets/icon-64-captions.png"),
    };
    let image = image::load_from_memory(png)?.into_rgba8();
    let (width, height) = image.dimensions();
    Ok(Icon::from_rgba(image.into_raw(), width, height)?)
}
