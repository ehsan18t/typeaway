use enigo::{Direction, Enigo, Key, Keyboard, Settings};

/// An unassigned virtual key; AHK uses the same one as its menu mask.
const MASK_KEY: u32 = 0xE8;

/// Windows opens the Start menu when Win is released with no other key pressed in between. Sending
/// an unassigned key while Win is held stops that without blocking any real key.
pub fn mask_start_menu() {
    let sent = Enigo::new(&Settings::default())
        .map_err(|err| err.to_string())
        .and_then(|mut enigo| {
            enigo
                .key(Key::Other(MASK_KEY), Direction::Click)
                .map_err(|err| err.to_string())
        });
    if let Err(err) = sent {
        tracing::warn!("masking the Start menu failed: {err}");
    }
}
