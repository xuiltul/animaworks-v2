//! Credential vault compatible with v1 `core/config/vault.py`.
//!
//! Key file: `{data_dir}/vault.key` (Curve25519 private key, base64, mode 0o600).
//! Vault file: `{data_dir}/vault.json` (SealedBox ciphertext, mode 0o600).
//! Encryption is libsodium/PyNaCl `SealedBox`: X25519 + XSalsa20-Poly1305 with
//! nonce = blake2b(ephemeral_pk || recipient_pk).
use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crypto_box::SecretKey;
use crypto_box::aead::OsRng;
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::rt::state::{JsonWriteOptions, atomic_write_json_opts, serialize_json};

pub const SHARED_VAULT_SECTION: &str = "shared";

/// Port of `resolve_vault_sections` (`core/config/vault.py:57-91`).
pub fn resolve_vault_sections(
    anima_name: Option<&str>,
    section: Option<&str>,
    write: bool,
    operator: bool,
) -> Result<Vec<String>> {
    if let Some(section) = section
        && (section.is_empty() || section != section.trim())
    {
        bail!("section must be a non-empty string without surrounding whitespace");
    }
    let anima_name = anima_name.unwrap_or("");
    if anima_name.is_empty() {
        if !operator {
            bail!("An anima identity is required to access the vault");
        }
        let section = section
            .ok_or_else(|| anyhow!("An explicit vault section is required for operator access"))?;
        return Ok(vec![section.to_string()]);
    }
    let own_section = anima_name.trim();
    if own_section.is_empty() {
        bail!("Anima name must be a non-empty string");
    }
    if own_section == SHARED_VAULT_SECTION {
        bail!("Anima name cannot use the reserved shared vault section");
    }
    let mut allowed_sections = vec![own_section.to_string()];
    if !write {
        allowed_sections.push(SHARED_VAULT_SECTION.to_string());
    }
    match section {
        None => Ok(allowed_sections),
        Some(section) => {
            if !allowed_sections.iter().any(|s| s == section) {
                let operation = if write { "write" } else { "access" };
                let allowed = allowed_sections.join(", ");
                bail!(
                    "Anima '{own_section}' may not {operation} vault section '{section}'; allowed sections: {allowed}"
                );
            }
            Ok(vec![section.to_string()])
        }
    }
}

/// Port of `resolve_vault_references` (`core/config/vault.py:94-124`).
pub fn resolve_vault_references(value: &Value, data_dir: &Path) -> Result<Value> {
    match value {
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(resolve_vault_references(item, data_dir)?);
            }
            Ok(Value::Array(resolved))
        }
        Value::Object(map) => {
            if map.len() == 1 && map.contains_key("$vault") {
                let key = match map.get("$vault") {
                    Some(Value::String(key)) if !key.trim().is_empty() => key,
                    _ => {
                        bail!("A $vault reference must contain a non-empty string key");
                    }
                };
                let resolved = VaultManager::new(data_dir).get(SHARED_VAULT_SECTION, key);
                match resolved {
                    Some(value) => Ok(Value::String(value)),
                    None => bail!("Vault key not found in shared section: {key}"),
                }
            } else {
                let mut resolved = Map::with_capacity(map.len());
                for (key, item) in map {
                    resolved.insert(key.clone(), resolve_vault_references(item, data_dir)?);
                }
                Ok(Value::Object(resolved))
            }
        }
        other => Ok(other.clone()),
    }
}

/// Port of `_base_vault_key` (`core/config/io.py`) used when plaintext
/// credentials are promoted into the shared vault section.
pub fn base_vault_key(name: &str, leaf: &str) -> String {
    let raw = format!("{name}_{leaf}");
    let mut cleaned = String::new();
    let mut last_underscore = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch.to_ascii_uppercase());
            last_underscore = false;
        } else if !last_underscore {
            cleaned.push('_');
            last_underscore = true;
        }
    }
    cleaned.trim_matches('_').to_string()
}

pub struct VaultManager {
    data_dir: PathBuf,
    key_path: PathBuf,
    vault_path: PathBuf,
    lock: Mutex<()>,
    private_key: Mutex<Option<SecretKey>>,
}

impl VaultManager {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            key_path: data_dir.join("vault.key"),
            vault_path: data_dir.join("vault.json"),
            lock: Mutex::new(()),
            private_key: Mutex::new(None),
        }
    }

    pub fn has_key(&self) -> bool {
        self.key_path.is_file()
    }
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
    pub fn key_path(&self) -> &Path {
        &self.key_path
    }
    pub fn vault_path(&self) -> &Path {
        &self.vault_path
    }

    /// Generate a new Curve25519 private key and persist it with mode 0o600.
    pub fn generate_key(&self) -> Result<bool> {
        if self.has_key() {
            bail!("Vault key already exists: {}", self.key_path.display());
        }
        let sk = SecretKey::generate(&mut OsRng);
        let encoded = STANDARD.encode(sk.to_bytes());
        if let Some(parent) = self.key_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.key_path)?;
        file.write_all(format!("{encoded}\n").as_bytes())?;
        file.flush()?;
        fs::set_permissions(&self.key_path, fs::Permissions::from_mode(0o600))?;
        *self.private_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(sk);
        Ok(true)
    }

    fn load_key(&self) -> Option<SecretKey> {
        {
            let cached = self.private_key.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sk) = cached.as_ref() {
                return Some(sk.clone());
            }
        }
        if !self.key_path.is_file() {
            return None;
        }
        let text = fs::read_to_string(&self.key_path).ok()?;
        let raw = STANDARD.decode(text.trim()).ok()?;
        let sk = SecretKey::from_slice(&raw).ok()?;
        *self.private_key.lock().unwrap_or_else(|e| e.into_inner()) = Some(sk.clone());
        Some(sk)
    }

    /// Encrypt with SealedBox; plaintext passthrough when no key is present.
    pub fn encrypt(&self, plaintext: &str) -> String {
        if plaintext.is_empty() {
            return plaintext.to_string();
        }
        let Some(sk) = self.load_key() else {
            return plaintext.to_string();
        };
        let recipient = sk.public_key();
        match recipient.seal(&mut OsRng, plaintext.as_bytes()) {
            Ok(ciphertext) => STANDARD.encode(ciphertext),
            Err(_) => plaintext.to_string(),
        }
    }

    /// Decrypt base64 SealedBox ciphertext; plaintext passthrough when there is
    /// no key or decryption fails.
    pub fn decrypt(&self, ciphertext: &str) -> String {
        if ciphertext.is_empty() {
            return ciphertext.to_string();
        }
        let Some(sk) = self.load_key() else {
            return ciphertext.to_string();
        };
        let Ok(raw) = STANDARD.decode(ciphertext.trim()) else {
            return ciphertext.to_string();
        };
        match sk.unseal(&raw).ok().and_then(|b| String::from_utf8(b).ok()) {
            Some(plain) => plain,
            None => ciphertext.to_string(),
        }
    }

    /// Strictly check whether `value` is a decryptable SealedBox ciphertext.
    pub fn is_encrypted_value(&self, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        let Some(sk) = self.load_key() else {
            return false;
        };
        let Ok(raw) = STANDARD.decode(value) else {
            return false;
        };
        sk.unseal(&raw)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .is_some()
    }

    /// Load `vault.json`; missing or malformed files return `{}`.
    pub fn load_vault(&self) -> Map<String, Value> {
        if !self.vault_path.is_file() {
            return Map::new();
        }
        let Ok(text) = fs::read_to_string(&self.vault_path) else {
            return Map::new();
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }

    fn save_vault_unlocked(&self, data: &Map<String, Value>) -> Result<()> {
        let text = format!(
            "{}\n",
            serialize_json(&Value::Object(data.clone()), Some(2), false)
        );
        let opts = JsonWriteOptions {
            mode: Some(0o600),
            ..JsonWriteOptions::default()
        };
        atomic_write_json_opts(&self.vault_path, &Value::Object(data.clone()), &opts)?;
        // Keep temp file behavior and mode identical; `serialize_json` above
        // already validated formatting, reuse text only for parity checks.
        let _ = text;
        Ok(())
    }

    /// Persist vault data with an in-process lock (v1 uses `threading.Lock`).
    pub fn save_vault(&self, data: &Map<String, Value>) -> Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.save_vault_unlocked(data)
    }

    /// Store a single encrypted value in `vault.json`.
    pub fn store(&self, section: &str, key: &str, value: &str) -> Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.load_vault();
        if !data.contains_key(section) {
            data.insert(section.to_string(), Value::Object(Map::new()));
        }
        let Some(section_map) = data.get_mut(section).and_then(Value::as_object_mut) else {
            bail!("vault section '{section}' must be an object");
        };
        section_map.insert(key.to_string(), Value::String(self.encrypt(value)));
        self.save_vault_unlocked(&data)
    }

    /// Retrieve and decrypt a single value; `None` if missing.
    pub fn get(&self, section: &str, key: &str) -> Option<String> {
        let data = self.load_vault();
        let encrypted = data.get(section)?.as_object()?.get(key)?;
        match encrypted {
            Value::String(value) => Some(self.decrypt(value)),
            Value::Null => None,
            other => Some(other.to_string()),
        }
    }

    /// Remove a key; returns whether it existed.
    pub fn delete(&self, section: &str, key: &str) -> Result<bool> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.load_vault();
        let Some(section_map) = data.get_mut(section).and_then(Value::as_object_mut) else {
            return Ok(false);
        };
        if section_map.remove(key).is_none() {
            return Ok(false);
        }
        if section_map.is_empty() {
            data.remove(section);
        }
        self.save_vault_unlocked(&data)?;
        Ok(true)
    }

    /// List sorted key names in one section.
    pub fn list_keys(&self, section: &str) -> Vec<String> {
        let data = self.load_vault();
        let mut keys: Vec<String> = data
            .get(section)
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }
}

/// Operator convenience: get a decrypted value from `section`.
pub fn vault_get(data_dir: &Path, section: &str, key: &str) -> Result<Option<String>> {
    Ok(VaultManager::new(data_dir).get(section, key))
}

/// Operator convenience: store an encrypted value in `section`.
pub fn vault_store(data_dir: &Path, section: &str, key: &str, value: &str) -> Result<()> {
    VaultManager::new(data_dir).store(section, key, value)
}

/// Operator convenience: sorted keys in `section`.
pub fn vault_list(data_dir: &Path, section: &str) -> Result<Vec<String>> {
    Ok(VaultManager::new(data_dir).list_keys(section))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sections_enforce_v1_permissions_and_messages() {
        assert_eq!(
            resolve_vault_sections(Some("alice"), None, false, false).unwrap(),
            vec!["alice", "shared"]
        );
        assert_eq!(
            resolve_vault_sections(Some("alice"), Some("shared"), false, false).unwrap(),
            vec!["shared"]
        );
        assert_eq!(
            resolve_vault_sections(Some("alice"), Some("alice"), true, false).unwrap(),
            vec!["alice"]
        );
        assert!(resolve_vault_sections(Some("alice"), Some("shared"), true, false).is_err());
        assert!(resolve_vault_sections(Some(" "), None, false, false).is_err());
        assert!(resolve_vault_sections(Some("shared"), None, false, false).is_err());
        assert!(resolve_vault_sections(None, Some("shared"), false, false).is_err());
        assert_eq!(
            resolve_vault_sections(None, Some("shared"), false, true).unwrap(),
            vec!["shared"]
        );
        assert!(resolve_vault_sections(Some("alice"), Some(" shared"), false, false).is_err());
        let err = resolve_vault_sections(Some("alice"), Some("bob"), false, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "Anima 'alice' may not access vault section 'bob'; allowed sections: alice, shared"
        );
    }

    #[test]
    fn key_generation_plaintext_passthrough_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let vault = VaultManager::new(dir.path());
        assert_eq!(vault.data_dir(), dir.path());
        assert_eq!(vault.key_path(), dir.path().join("vault.key"));
        assert_eq!(vault.vault_path(), dir.path().join("vault.json"));
        assert!(!vault.has_key());
        assert_eq!(vault.encrypt("secret"), "secret");
        assert_eq!(vault.decrypt("cipher"), "cipher");
        assert!(!vault.is_encrypted_value("secret"));

        assert!(vault.generate_key().unwrap());
        assert!(vault.has_key());
        assert!(vault.generate_key().is_err());
        assert_eq!(
            fs::metadata(vault.key_path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut direct = Map::new();
        direct.insert("shared".to_string(), json!({"DIRECT": "plain"}));
        vault.save_vault(&direct).unwrap();
        assert_eq!(vault.load_vault()["shared"]["DIRECT"], json!("plain"));
        let cipher = vault.encrypt("日本語 secret");
        assert_ne!(cipher, "日本語 secret");
        assert!(vault.is_encrypted_value(&cipher));
        assert_eq!(vault.decrypt(&cipher), "日本語 secret");
        assert!(!vault.is_encrypted_value("plain"));
        assert_eq!(vault.decrypt("not-a-cipher"), "not-a-cipher");
        assert_eq!(vault.encrypt(""), "");
        assert_eq!(vault.decrypt(""), "");
    }

    #[test]
    fn store_get_delete_list_and_references() {
        let dir = tempfile::tempdir().unwrap();
        let vault = VaultManager::new(dir.path());
        vault.generate_key().unwrap();
        vault_store(dir.path(), "shared", "API_KEY", "s3cr3t").unwrap();
        vault.store("alice", "TOKEN", "tok").unwrap();
        assert_eq!(
            vault_get(dir.path(), "shared", "API_KEY")
                .unwrap()
                .as_deref(),
            Some("s3cr3t")
        );
        assert_eq!(
            vault_get(dir.path(), "alice", "TOKEN").unwrap().as_deref(),
            Some("tok")
        );
        assert_eq!(vault_get(dir.path(), "shared", "missing").unwrap(), None);
        assert_eq!(vault_list(dir.path(), "alice").unwrap(), vec!["TOKEN"]);
        assert_eq!(
            resolve_vault_references(&json!({"x": "y", "k": {"$vault": "API_KEY"}}), dir.path())
                .unwrap(),
            json!({"x": "y", "k": "s3cr3t"})
        );
        assert_eq!(
            resolve_vault_references(&json!([{"$vault": "API_KEY"}]), dir.path()).unwrap(),
            json!(["s3cr3t"])
        );
        assert_eq!(
            resolve_vault_references(&json!(3), dir.path()).unwrap(),
            json!(3)
        );
        assert!(
            resolve_vault_references(&json!({"$vault": "missing"}), dir.path())
                .unwrap_err()
                .to_string()
                .contains("Vault key not found in shared section: missing")
        );
        assert!(resolve_vault_references(&json!({"$vault": " "}), dir.path()).is_err());

        vault_path_checks(dir.path());
        assert!(vault.delete("alice", "TOKEN").unwrap());
        assert!(!vault.delete("alice", "TOKEN").unwrap());
        assert_eq!(
            vault_list(dir.path(), "alice").unwrap(),
            Vec::<String>::new()
        );
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join("vault.json")).unwrap())
                .unwrap();
        assert!(raw.get("alice").is_none());
    }

    fn vault_path_checks(dir: &Path) {
        let vault_json = dir.join("vault.json");
        let raw = fs::read_to_string(&vault_json).unwrap();
        assert!(raw.ends_with("\n"));
        assert!(raw.contains("\"shared\""));
        assert_eq!(
            fs::metadata(&vault_json).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn base_vault_key_normalizes_credentials() {
        assert_eq!(base_vault_key("anthropic", "api_key"), "ANTHROPIC_API_KEY");
        assert_eq!(base_vault_key("my-cred", "api-key"), "MY_CRED_API_KEY");
        assert_eq!(base_vault_key("vertex_ai", "project"), "VERTEX_AI_PROJECT");
    }
}
