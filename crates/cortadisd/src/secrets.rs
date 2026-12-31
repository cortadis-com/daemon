//! Token storage. The daemon only ever keeps tokens in the OS keychain
//! (Keychain, Secret Service, Credential Manager); tests use [`MemoryStore`].

use std::collections::HashMap;
use std::sync::Mutex;

/// "cortadis", or "cortadis-dev" in a `dev` build.
pub const SERVICE: &str = cortadis_daemon_protocol::paths::keychain_service();

#[derive(Debug)]
pub struct SecretError(pub String);

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub trait SecretStore: Send + Sync {
    /// Backend name for status output.
    fn kind(&self) -> &'static str;
    fn get(&self, key: &str) -> Result<Option<String>, SecretError>;
    fn set(&self, key: &str, value: &str) -> Result<(), SecretError>;
    fn delete(&self, key: &str) -> Result<(), SecretError>;
}

pub fn open(kind: &str) -> Result<Box<dyn SecretStore>, String> {
    match kind {
        "os" => Ok(Box::new(KeyringStore)),
        "memory" => Ok(Box::new(MemoryStore::default())),
        other => Err(format!(
            "unknown keychain {other:?} (expected \"os\" or \"memory\")"
        )),
    }
}

/// The OS keychain, under [`SERVICE`].
pub struct KeyringStore;

impl KeyringStore {
    fn entry(key: &str) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, key).map_err(|e| SecretError(e.to_string()))
    }
}

impl SecretStore for KeyringStore {
    fn kind(&self) -> &'static str {
        "os"
    }

    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        match Self::entry(key)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(SecretError(e.to_string())),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), SecretError> {
        Self::entry(key)?
            .set_password(value)
            .map_err(|e| SecretError(e.to_string()))
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(SecretError(e.to_string())),
        }
    }
}

#[derive(Default)]
pub struct MemoryStore {
    map: Mutex<HashMap<String, String>>,
}

impl SecretStore for MemoryStore {
    fn kind(&self) -> &'static str {
        "memory"
    }

    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        Ok(self.map.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), SecretError> {
        self.map.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.map.lock().unwrap().remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_roundtrip() {
        let s = open("memory").unwrap();
        assert_eq!(s.get("agent:a").unwrap(), None);
        s.set("agent:a", "t").unwrap();
        assert_eq!(s.get("agent:a").unwrap().as_deref(), Some("t"));
        s.delete("agent:a").unwrap();
        s.delete("agent:a").unwrap();
        assert_eq!(s.get("agent:a").unwrap(), None);
        assert!(open("bogus").is_err());
    }

    #[test]
    fn keychain_service_per_flavor() {
        let want = if cfg!(feature = "dev") {
            "cortadis-dev"
        } else {
            "cortadis"
        };
        assert_eq!(SERVICE, want);
    }
}
