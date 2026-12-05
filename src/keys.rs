use std::fmt;

use keyring_core::{Entry, Error};

const SERVICE: &str = "typeaway";

/// An API key that never shows up in logs or debug output.
#[derive(Clone, PartialEq)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: String) -> Self {
        Self(key)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(***)")
    }
}

/// Selects the OS credential store. Call once at startup.
pub fn init() -> keyring_core::Result<()> {
    #[cfg(windows)]
    keyring_core::set_default_store(windows_native_keyring_store::Store::new()?);
    #[cfg(target_os = "linux")]
    keyring_core::set_default_store(dbus_secret_service_keyring_store::Store::new()?);
    Ok(())
}

/// Keys are stored per provider, under the provider's id.
pub fn load(provider: &str) -> keyring_core::Result<Option<ApiKey>> {
    match entry(provider)?.get_password() {
        Ok(key) => Ok(Some(ApiKey(key))),
        Err(Error::NoEntry) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Stores the provider's key, or removes it when `key` is empty.
pub fn save(provider: &str, key: &str) -> keyring_core::Result<()> {
    let entry = entry(provider)?;
    if !key.is_empty() {
        return entry.set_password(key);
    }
    match entry.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(err) => Err(err),
    }
}

fn entry(provider: &str) -> keyring_core::Result<Entry> {
    match Entry::new(SERVICE, provider) {
        Err(Error::NoDefaultStore) => {
            // Startup init can fail when Secret Service isn't running yet; retry once lazily.
            init()?;
            Entry::new(SERVICE, provider)
        }
        result => result,
    }
}
