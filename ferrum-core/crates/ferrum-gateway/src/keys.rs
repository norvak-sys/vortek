//! Provider key storage. Windows uses the Credential Manager; other systems
//! fall back to a 0600 file under the user profile. Values on disk are base64
//! encoded, never the raw provider key.

use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg_attr(not(windows), allow(dead_code))]
const SERVICE_PREFIX: &str = "ferrum-gateway:";

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid key name '{0}': use 1-64 characters from letters, digits, '.', '_' or '-'")]
    InvalidName(String),
    #[error("the secret must not be empty")]
    EmptySecret,
    #[error("key store is corrupt: {0}")]
    Format(String),
    #[error("credential backend error: {0}")]
    Backend(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInfo {
    pub name: String,
    pub last_four: String,
}

pub trait KeyStore: Send + Sync {
    fn set(&self, name: &str, secret: &str) -> Result<(), KeyError>;
    fn get(&self, name: &str) -> Result<Option<String>, KeyError>;
    fn remove(&self, name: &str) -> Result<bool, KeyError>;
    fn list(&self) -> Result<Vec<KeyInfo>, KeyError>;
    fn backend_name(&self) -> &'static str;
}

/// Return the per-user runtime directory. `FERRUM_RUNTIME_DIR` is useful for
/// tests and portable installs; otherwise `~/.ferrum` is used.
pub fn runtime_dir() -> PathBuf {
    if let Ok(value) = env::var("FERRUM_RUNTIME_DIR") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    if let Ok(home) = env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".ferrum");
        }
    }
    if let Ok(profile) = env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile).join(".ferrum");
        }
    }
    PathBuf::from(".ferrum")
}

pub fn default_usage_file() -> PathBuf {
    runtime_dir().join("usage.json")
}

pub fn validate_name(name: &str) -> Result<(), KeyError> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(())
    } else {
        Err(KeyError::InvalidName(name.to_string()))
    }
}

pub fn last_four(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 4 {
        chars.into_iter().collect()
    } else {
        chars[chars.len() - 4..].iter().collect()
    }
}

/// Fallback store: JSON object `{name: base64(secret)}` in a 0600 file.
pub struct FileKeyStore {
    path: PathBuf,
}

impl FileKeyStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<BTreeMap<String, String>, KeyError> {
        match fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|error| KeyError::Format(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, entries: &BTreeMap<String, String>) -> Result<(), KeyError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let text = serde_json::to_string_pretty(entries)
            .map_err(|error| KeyError::Format(error.to_string()))?;
        let temp = self.path.with_extension(format!("tmp-{}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temp, &self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

impl KeyStore for FileKeyStore {
    fn set(&self, name: &str, secret: &str) -> Result<(), KeyError> {
        validate_name(name)?;
        if secret.trim().is_empty() {
            return Err(KeyError::EmptySecret);
        }
        let mut entries = self.load()?;
        entries.insert(name.to_string(), STANDARD.encode(secret.as_bytes()));
        self.save(&entries)
    }

    fn get(&self, name: &str) -> Result<Option<String>, KeyError> {
        validate_name(name)?;
        let entries = self.load()?;
        match entries.get(name) {
            Some(encoded) => {
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|error| KeyError::Format(error.to_string()))?;
                String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|error| KeyError::Format(error.to_string()))
            }
            None => Ok(None),
        }
    }

    fn remove(&self, name: &str) -> Result<bool, KeyError> {
        validate_name(name)?;
        let mut entries = self.load()?;
        let removed = entries.remove(name).is_some();
        if removed {
            self.save(&entries)?;
        }
        Ok(removed)
    }

    fn list(&self) -> Result<Vec<KeyInfo>, KeyError> {
        let entries = self.load()?;
        let mut result = Vec::new();
        for (name, encoded) in entries {
            let bytes = STANDARD
                .decode(&encoded)
                .map_err(|error| KeyError::Format(error.to_string()))?;
            let secret = String::from_utf8(bytes)
                .map_err(|error| KeyError::Format(error.to_string()))?;
            result.push(KeyInfo {
                name,
                last_four: last_four(&secret),
            });
        }
        Ok(result)
    }

    fn backend_name(&self) -> &'static str {
        "file (0600)"
    }
}

/// Select the platform backend. `FERRUM_KEY_STORE=file` selects the isolated
/// file store even on Windows (used by tests and portable installs).
pub fn system_store() -> Result<Box<dyn KeyStore>, KeyError> {
    let force_file = env::var("FERRUM_KEY_STORE")
        .map(|value| value.trim().eq_ignore_ascii_case("file"))
        .unwrap_or(false);
    if force_file {
        return Ok(Box::new(FileKeyStore::new(runtime_dir().join("keys.json"))));
    }
    #[cfg(windows)]
    {
        Ok(Box::new(windows_store::WindowsKeyStore::new(
            runtime_dir().join("key-names.json"),
        )))
    }
    #[cfg(not(windows))]
    {
        Ok(Box::new(FileKeyStore::new(runtime_dir().join("keys.json"))))
    }
}

#[cfg(windows)]
mod windows_store {
    use super::*;

    /// Windows Credential Manager backend. A small name index is kept on disk
    /// so `key list` can enumerate entries; it contains no secret values.
    pub struct WindowsKeyStore {
        index_path: PathBuf,
    }

    impl WindowsKeyStore {
        pub fn new(index_path: PathBuf) -> Self {
            Self { index_path }
        }

        fn service(name: &str) -> String {
            format!("{SERVICE_PREFIX}{name}")
        }

        fn load_index(&self) -> Result<Vec<String>, KeyError> {
            match fs::read_to_string(&self.index_path) {
                Ok(text) => serde_json::from_str(&text)
                    .map_err(|error| KeyError::Format(error.to_string())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(error) => Err(error.into()),
            }
        }

        fn save_index(&self, names: &[String]) -> Result<(), KeyError> {
            if let Some(parent) = self.index_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let text = serde_json::to_string_pretty(names)
                .map_err(|error| KeyError::Format(error.to_string()))?;
            fs::write(&self.index_path, text)?;
            Ok(())
        }
    }

    impl KeyStore for WindowsKeyStore {
        fn set(&self, name: &str, secret: &str) -> Result<(), KeyError> {
            validate_name(name)?;
            if secret.trim().is_empty() {
                return Err(KeyError::EmptySecret);
            }
            let entry = keyring::Entry::new(&Self::service(name), name)
                .map_err(|error| KeyError::Backend(error.to_string()))?;
            entry
                .set_password(secret)
                .map_err(|error| KeyError::Backend(error.to_string()))?;
            let mut names = self.load_index()?;
            if !names.iter().any(|item| item == name) {
                names.push(name.to_string());
                names.sort();
                self.save_index(&names)?;
            }
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<String>, KeyError> {
            validate_name(name)?;
            let entry = keyring::Entry::new(&Self::service(name), name)
                .map_err(|error| KeyError::Backend(error.to_string()))?;
            match entry.get_password() {
                Ok(secret) => Ok(Some(secret)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(error) => Err(KeyError::Backend(error.to_string())),
            }
        }

        fn remove(&self, name: &str) -> Result<bool, KeyError> {
            validate_name(name)?;
            let entry = keyring::Entry::new(&Self::service(name), name)
                .map_err(|error| KeyError::Backend(error.to_string()))?;
            let removed = match entry.delete_credential() {
                Ok(()) => true,
                Err(keyring::Error::NoEntry) => false,
                Err(error) => return Err(KeyError::Backend(error.to_string())),
            };
            let mut names = self.load_index()?;
            let before = names.len();
            names.retain(|item| item != name);
            if names.len() != before {
                self.save_index(&names)?;
            }
            Ok(removed)
        }

        fn list(&self) -> Result<Vec<KeyInfo>, KeyError> {
            let mut result = Vec::new();
            for name in self.load_index()? {
                if let Some(secret) = self.get(&name)? {
                    result.push(KeyInfo {
                        name,
                        last_four: last_four(&secret),
                    });
                }
            }
            Ok(result)
        }

        fn backend_name(&self) -> &'static str {
            "Windows Credential Manager"
        }
    }
}
