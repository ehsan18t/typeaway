use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, SharedString, Styled as _, Task, Window,
};

use crate::app::{self, KeyStoreError};
use crate::config::{self, Config};
use crate::keys::{self, ApiKey};

const KEY_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

struct PendingKey {
    provider_id: String,
    value: String,
}

/// Updates the in-memory API key immediately while debouncing keychain writes.
pub(in crate::ui) struct KeySaver {
    window: AnyWindowHandle,
    pending: Option<PendingKey>,
    committed: HashMap<String, String>,
    timer: Option<Task<()>>,
}

impl KeySaver {
    pub(in crate::ui) fn new(config: &Config, window: AnyWindowHandle) -> Self {
        let mut committed = HashMap::new();
        let key = config
            .key
            .as_ref()
            .map(|k| k.expose().trim().to_owned())
            .unwrap_or_default();
        committed.insert(config.provider.clone(), key);
        Self {
            window,
            pending: None,
            committed,
            timer: None,
        }
    }

    fn on_change(
        &mut self,
        provider_id: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = value.trim();
        config::set_key(
            cx,
            (!trimmed.is_empty()).then(|| ApiKey::new(trimmed.into())),
        );
        self.pending = Some(PendingKey {
            provider_id: provider_id.to_owned(),
            value: trimmed.to_owned(),
        });
        let entity = cx.entity().downgrade();
        self.timer = Some(window.spawn(cx, async move |cx| {
            cx.background_executor().timer(KEY_SAVE_DEBOUNCE).await;
            let _ = cx.update(|window, cx| {
                let _ = entity.update(cx, |saver, cx| saver.flush(Some(window), cx));
            });
        }));
    }

    pub(in crate::ui) fn flush(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.timer = None;
        let Some(pending) = self.pending.take() else {
            return;
        };
        let previous = self
            .committed
            .get(&pending.provider_id)
            .map_or("", String::as_str);
        if pending.value == previous {
            return;
        }
        if let Err(err) = keys::save(&pending.provider_id, &pending.value) {
            tracing::error!("saving the API key failed: {err}");
            cx.set_global(KeyStoreError(Some(app::key_store_setup_message(&err))));
            notify_error(
                window,
                self.window,
                format!("Can't save API key: {err}"),
                cx,
            );
            return;
        }
        if cx.global::<KeyStoreError>().0.is_some() {
            cx.set_global(KeyStoreError(None));
        }
        let is_current_provider = cx.global::<Config>().provider == pending.provider_id;
        let committed_non_empty = !pending.value.is_empty();
        self.committed.insert(pending.provider_id, pending.value);
        if is_current_provider && committed_non_empty {
            config::update(cx, |c| {
                c.free_tier = true;
                c.captions_free_tier_acknowledged = false;
            });
        }
    }
}

fn notify_error(
    window: Option<&mut Window>,
    handle: AnyWindowHandle,
    message: String,
    cx: &mut App,
) {
    if let Some(window) = window {
        window.push_notification(Notification::error(message), cx);
    } else {
        cx.spawn(async move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(message), cx);
            });
        })
        .detach();
    }
}

/// The stock input field can't mask its text, so the key gets its own masked input.
pub(in crate::ui) fn api_key_input(
    key_saver: &Entity<KeySaver>,
    window: &mut Window,
    cx: &mut App,
) -> Input {
    let provider = cx.global::<Config>().provider();
    let id = SharedString::from(format!("api-key-{}", provider.id()));
    let key_saver = key_saver.clone();
    let input = window.use_keyed_state(id, cx, |window, cx| {
        let key = cx
            .global::<Config>()
            .key
            .as_ref()
            .map(|key| key.expose().to_owned());
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .default_value(key.unwrap_or_default())
        });
        let provider_id = provider.id();
        window
            .subscribe(
                &input,
                cx,
                move |input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let value = input.read(cx).value();
                        key_saver.update(cx, |saver, cx| {
                            saver.on_change(provider_id, &value, window, cx);
                        });
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        key_saver.update(cx, |saver, cx| {
                            saver.flush(Some(window), cx);
                        });
                    }
                    InputEvent::Focus => {}
                },
            )
            .detach();
        input
    });
    Input::new(input.read(cx)).mask_toggle().w_full()
}

/// Switches provider, with that provider's stored key and default model.
pub(super) fn set_provider(id: &str, key_saver: &Entity<KeySaver>, cx: &mut App) {
    key_saver.update(cx, |saver, cx| saver.flush(None, cx));
    let key = match keys::load(id) {
        Ok(key) => {
            if cx.global::<KeyStoreError>().0.is_some() {
                cx.set_global(KeyStoreError(None));
            }
            key
        }
        Err(err) => {
            tracing::error!("loading the API key failed: {err}");
            cx.set_global(KeyStoreError(Some(app::key_store_setup_message(&err))));
            None
        }
    };
    let committed = key
        .as_ref()
        .map(|k| k.expose().trim().to_owned())
        .unwrap_or_default();
    key_saver.update(cx, |saver, _| {
        saver.committed.insert(id.to_owned(), committed);
    });
    config::update(cx, |c| {
        c.provider = id.into();
        c.model.clear();
        c.key = key;
    });
}
