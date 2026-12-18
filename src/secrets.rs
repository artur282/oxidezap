//! Storage for credentials that must not live in `settings.json`.
//!
//! The manual proxy password is kept in the desktop Secret Service keyring.
//! The settings file only retains the endpoint and username; this module
//! migrates a legacy plaintext password once and restores it into memory at
//! startup. A small trait keeps the keyring calls testable without a D-Bus
//! session.

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::settings::{ManualProxy, Settings};

const SECRET_USERNAME: &str = "manual-proxy";

/// The result of loading the proxy password during startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyPasswordLoad {
    None,
    FromKeyring,
    MigratedLegacy,
}

/// A password restored from the keyring together with the username it was
/// stored for. A mismatch means the user changed the username and the old
/// password must not be applied silently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredProxyPassword {
    pub username: String,
    pub password: String,
}

/// Injectable Secret Service backend.
pub trait SecretStore: Send + Sync {
    fn load_proxy_password(&self) -> Result<Option<StoredProxyPassword>, String>;
    fn save_proxy_password(&self, username: &str, password: &str) -> Result<(), String>;
    fn clear_proxy_password(&self) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredCredential {
    username: String,
    password: String,
}

/// Production implementation backed by the desktop Secret Service through
/// the `keyring` crate.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyringSecretStore;

impl KeyringSecretStore {
    pub const fn new() -> Self {
        Self
    }

    fn entry() -> Result<keyring::Entry, String> {
        keyring::Entry::new(crate::paths::APP_ID, SECRET_USERNAME)
            .map_err(|error| error.to_string())
    }
}

impl SecretStore for KeyringSecretStore {
    fn load_proxy_password(&self) -> Result<Option<StoredProxyPassword>, String> {
        let entry = Self::entry()?;
        let secret = match entry.get_password() {
            Ok(secret) => secret,
            Err(keyring::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let credential: StoredCredential = serde_json::from_str(&secret)
            .map_err(|_| "the stored proxy credential is not valid".to_string())?;
        Ok(Some(StoredProxyPassword {
            username: credential.username,
            password: credential.password,
        }))
    }

    fn save_proxy_password(&self, username: &str, password: &str) -> Result<(), String> {
        let entry = Self::entry()?;
        let credential = StoredCredential {
            username: username.to_string(),
            password: password.to_string(),
        };
        let secret = serde_json::to_string(&credential).map_err(|error| error.to_string())?;
        entry
            .set_password(&secret)
            .map_err(|error| error.to_string())
    }

    fn clear_proxy_password(&self) -> Result<(), String> {
        let entry = Self::entry()?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Restores the manual proxy password into memory. A legacy plaintext
/// password already present in the loaded settings is written to the keyring
/// and reported as [`ProxyPasswordLoad::MigratedLegacy`] so the caller can
/// immediately rewrite the settings file without the secret.
pub fn load_proxy_password(
    settings: &mut Settings,
    store: &dyn SecretStore,
) -> Result<ProxyPasswordLoad, String> {
    let manual = &mut settings.network.proxy.manual;
    if manual.username.trim().is_empty() {
        manual.password.clear();
        return Ok(ProxyPasswordLoad::None);
    }
    if !manual.password.is_empty() {
        let password = manual.password.clone();
        store.save_proxy_password(manual.username.trim(), &password)?;
        return Ok(ProxyPasswordLoad::MigratedLegacy);
    }
    match store.load_proxy_password()? {
        Some(stored) if stored.username == manual.username.trim() => {
            manual.password = stored.password;
            Ok(ProxyPasswordLoad::FromKeyring)
        }
        _ => Ok(ProxyPasswordLoad::None),
    }
}

/// Persists the credentials for a proxy configuration that is about to be
/// applied. Empty passwords clear the stored entry best-effort so a proxy
/// without authentication remains usable even when no keyring is available.
pub fn persist_proxy_credentials(
    manual: &ManualProxy,
    store: &dyn SecretStore,
) -> Result<(), String> {
    if manual.password.is_empty() {
        if let Err(error) = store.clear_proxy_password() {
            warn!(%error, "could not clear the stored proxy password");
        }
        return Ok(());
    }
    let username = manual.username.trim();
    if username.is_empty() {
        return Err("Enter a proxy username when a password is set.".to_string());
    }
    store.save_proxy_password(username, &manual.password)
}

/// Persists a proxy configuration using the production keyring.
pub fn persist_keyring_proxy_credentials(manual: &ManualProxy) -> Result<(), String> {
    persist_proxy_credentials(manual, &KeyringSecretStore::new())
}

/// Removes the production keyring entry, ignoring a missing entry.
pub fn clear_keyring_proxy_password() -> Result<(), String> {
    KeyringSecretStore::new().clear_proxy_password()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::settings::{ProxyMode, ProxyProtocol, ProxySettings};

    #[derive(Default)]
    struct MemorySecretStore {
        stored: Mutex<Option<String>>,
        fail_load: Mutex<bool>,
        fail_save: Mutex<bool>,
        fail_clear: Mutex<bool>,
    }

    impl MemorySecretStore {
        fn with_secret(username: &str, password: &str) -> Self {
            let store = Self::default();
            store
                .save_proxy_password(username, password)
                .expect("seed memory store");
            store
        }

        fn stored(&self) -> Option<StoredCredential> {
            self.stored
                .lock()
                .unwrap()
                .as_ref()
                .map(|value| serde_json::from_str(value).expect("valid stored credential"))
        }
    }

    impl SecretStore for MemorySecretStore {
        fn load_proxy_password(&self) -> Result<Option<StoredProxyPassword>, String> {
            if *self.fail_load.lock().unwrap() {
                return Err("keyring unavailable".to_string());
            }
            Ok(self.stored().map(|credential| StoredProxyPassword {
                username: credential.username,
                password: credential.password,
            }))
        }

        fn save_proxy_password(&self, username: &str, password: &str) -> Result<(), String> {
            if *self.fail_save.lock().unwrap() {
                return Err("keyring locked".to_string());
            }
            let credential = StoredCredential {
                username: username.to_string(),
                password: password.to_string(),
            };
            *self.stored.lock().unwrap() = Some(serde_json::to_string(&credential).unwrap());
            Ok(())
        }

        fn clear_proxy_password(&self) -> Result<(), String> {
            if *self.fail_clear.lock().unwrap() {
                return Err("keyring unavailable".to_string());
            }
            *self.stored.lock().unwrap() = None;
            Ok(())
        }
    }

    fn manual(username: &str, password: &str) -> ManualProxy {
        ManualProxy {
            protocol: ProxyProtocol::Http,
            host: "proxy.example".to_string(),
            port: 3128,
            username: username.to_string(),
            password: password.to_string(),
        }
    }

    fn settings_with_proxy(manual: ManualProxy) -> Settings {
        let mut settings = Settings::default();
        settings.ensure_first_account();
        settings.network.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            manual,
        };
        settings
    }

    #[test]
    fn legacy_plaintext_password_is_migrated_to_the_store() {
        let store = MemorySecretStore::default();
        let mut settings = settings_with_proxy(manual("alice", "s3cret"));

        let loaded = load_proxy_password(&mut settings, &store).unwrap();

        assert_eq!(loaded, ProxyPasswordLoad::MigratedLegacy);
        assert_eq!(settings.network.proxy.manual.password, "s3cret");
        assert_eq!(
            store.stored(),
            Some(StoredCredential {
                username: "alice".to_string(),
                password: "s3cret".to_string(),
            })
        );
    }

    #[test]
    fn keyring_password_is_restored_for_the_matching_username() {
        let store = MemorySecretStore::with_secret("alice", "s3cret");
        let mut settings = settings_with_proxy(manual("alice", ""));

        let loaded = load_proxy_password(&mut settings, &store).unwrap();

        assert_eq!(loaded, ProxyPasswordLoad::FromKeyring);
        assert_eq!(settings.network.proxy.manual.password, "s3cret");
    }

    #[test]
    fn a_password_for_another_username_is_not_restored() {
        let store = MemorySecretStore::with_secret("alice", "s3cret");
        let mut settings = settings_with_proxy(manual("bob", ""));

        let loaded = load_proxy_password(&mut settings, &store).unwrap();

        assert_eq!(loaded, ProxyPasswordLoad::None);
        assert!(settings.network.proxy.manual.password.is_empty());
    }

    #[test]
    fn empty_username_never_loads_or_keeps_a_password() {
        let store = MemorySecretStore::with_secret("alice", "s3cret");
        let mut settings = settings_with_proxy(manual("", "legacy"));

        let loaded = load_proxy_password(&mut settings, &store).unwrap();

        assert_eq!(loaded, ProxyPasswordLoad::None);
        assert!(settings.network.proxy.manual.password.is_empty());
        assert_eq!(store.stored().unwrap().username, "alice");
    }

    #[test]
    fn a_failed_migration_keeps_the_password_in_memory_and_reports_the_error() {
        let store = MemorySecretStore::default();
        *store.fail_save.lock().unwrap() = true;
        let mut settings = settings_with_proxy(manual("alice", "s3cret"));

        let error = load_proxy_password(&mut settings, &store).unwrap_err();

        assert!(error.contains("keyring locked"), "{error}");
        assert_eq!(settings.network.proxy.manual.password, "s3cret");
        let json = serde_json::to_string(&settings).unwrap();
        assert!(!json.contains("s3cret"), "{json}");
    }

    #[test]
    fn a_failed_load_reports_the_error_without_a_password() {
        let store = MemorySecretStore::default();
        *store.fail_load.lock().unwrap() = true;
        let mut settings = settings_with_proxy(manual("alice", ""));

        let error = load_proxy_password(&mut settings, &store).unwrap_err();

        assert!(error.contains("keyring unavailable"), "{error}");
        assert!(settings.network.proxy.manual.password.is_empty());
    }

    #[test]
    fn persisting_a_password_saves_it_with_the_username() {
        let store = MemorySecretStore::default();

        persist_proxy_credentials(&manual("alice", "s3cret"), &store).unwrap();

        assert_eq!(
            store.stored(),
            Some(StoredCredential {
                username: "alice".to_string(),
                password: "s3cret".to_string(),
            })
        );
    }

    #[test]
    fn persisting_an_empty_password_clears_the_entry() {
        let store = MemorySecretStore::with_secret("alice", "s3cret");

        persist_proxy_credentials(&manual("alice", ""), &store).unwrap();

        assert!(store.stored().is_none());
    }

    #[test]
    fn clearing_is_best_effort_when_no_keyring_is_available() {
        let store = MemorySecretStore::with_secret("alice", "s3cret");
        *store.fail_clear.lock().unwrap() = true;

        persist_proxy_credentials(&manual("alice", ""), &store).unwrap();

        assert!(store.stored().is_some());
    }

    #[test]
    fn saving_failures_are_returned_and_do_not_store_the_password() {
        let store = MemorySecretStore::default();
        *store.fail_save.lock().unwrap() = true;

        let error = persist_proxy_credentials(&manual("alice", "s3cret"), &store).unwrap_err();

        assert!(error.contains("keyring locked"), "{error}");
        assert!(store.stored().is_none());
    }

    #[test]
    fn a_password_without_a_username_is_rejected() {
        let store = MemorySecretStore::default();

        assert!(persist_proxy_credentials(&manual("", "s3cret"), &store).is_err());
    }
}
