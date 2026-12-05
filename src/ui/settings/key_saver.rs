use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, SharedString, Styled as _, Task, Window,
};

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
            notify_error(
                window,
                self.window,
                format!("Can't save API key: {err}"),
                cx,
            );
            return;
        }
        let is_current_provider = cx.global::<Config>().provider == pending.provider_id;
        let reset_free_tier =
            should_reset_free_tier(previous, &pending.value, cx.global::<Config>().free_tier)
                && is_current_provider;
        let reset_captions_ack =
            should_reset_captions_ack(previous, &pending.value) && is_current_provider;
        self.committed.insert(pending.provider_id, pending.value);
        if reset_free_tier || reset_captions_ack {
            config::update(cx, |c| {
                if reset_free_tier {
                    c.free_tier = true;
                }
                if reset_captions_ack {
                    c.captions_free_tier_acknowledged = false;
                }
            });
        }
    }
}

fn should_reset_free_tier(previous: &str, new_trimmed: &str, free_tier: bool) -> bool {
    !free_tier && !new_trimmed.is_empty() && new_trimmed != previous
}

fn should_reset_captions_ack(previous: &str, new_trimmed: &str) -> bool {
    !new_trimmed.is_empty() && new_trimmed != previous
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
    let key = keys::load(id).unwrap_or_else(|err| {
        tracing::error!("loading the API key failed: {err}");
        None
    });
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

#[cfg(test)]
mod tests {
    use super::{should_reset_captions_ack, should_reset_free_tier};

    #[test]
    fn free_tier_and_captions_ack_reset_when_committing_new_non_empty_key() {
        assert!(should_reset_free_tier("", "AIzaNew", false));
        assert!(should_reset_free_tier("AIzaOld", "AIzaNew", false));
        assert!(!should_reset_free_tier("AIzaOld", "AIzaOld", false));
        assert!(!should_reset_free_tier("AIzaOld", "", false));
        assert!(!should_reset_free_tier("", "AIzaNew", true));

        assert!(should_reset_captions_ack("", "AIzaNew"));
        assert!(should_reset_captions_ack("AIzaOld", "AIzaNew"));
        assert!(!should_reset_captions_ack("AIzaOld", "AIzaOld"));
        assert!(!should_reset_captions_ack("AIzaOld", ""));
    }
}
