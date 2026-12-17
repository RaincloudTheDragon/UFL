//! Field-level encryption for sensitive prefs values written beside `prefs.json`.
//!
//! In-memory prefs stay plaintext. On disk, sealed fields use an `ufl1:` prefix so the rest of the JSON remains hand-editable. The AES-256-GCM key lives in `share.key` next to prefs.

use std::fs;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use rand::RngCore;

/// Disk marker for values sealed by this module (legacy plaintext has no prefix).
pub const SEALED_PREFIX: &str = "ufl1:";

const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;

/// Path to the machine-local key file beside prefs (`share.key`).
pub fn share_key_path(prefs_dir: &Path) -> PathBuf {
    prefs_dir.join("share.key")
}

/// Load or create a 32-byte key in `path` (Unix mode 0600 when created).
fn load_or_create_key(path: &Path) -> Result<[u8; KEY_BYTES], String> {
    if path.is_file() {
        let bytes = fs::read(path).map_err(|e| format!("read share key: {e}"))?;
        if bytes.len() != KEY_BYTES {
            return Err(format!(
                "share key at {} must be {KEY_BYTES} bytes (got {})",
                path.display(),
                bytes.len()
            ));
        }
        let mut key = [0u8; KEY_BYTES];
        key.copy_from_slice(&bytes);
        return Ok(key);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create share key dir: {e}"))?;
    }
    let mut key = [0u8; KEY_BYTES];
    rand::thread_rng().fill_bytes(&mut key);
    fs::write(path, key).map_err(|e| format!("write share key: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// Seal plaintext for disk. Empty input stays empty (no ciphertext noise).
pub fn seal(plaintext: &str, key_path: &Path) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    let key = load_or_create_key(key_path)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("aes key: {e}"))?;
    let mut nonce_bytes = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|e| format!("encrypt: {e}"))?;
    let mut packed = Vec::with_capacity(NONCE_BYTES + ciphertext.len());
    packed.extend_from_slice(&nonce_bytes);
    packed.extend_from_slice(&ciphertext);
    Ok(format!(
        "{SEALED_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(packed)
    ))
}

/// Open a sealed value, or return legacy plaintext unchanged when there is no `ufl1:` prefix.
pub fn open(stored: &str, key_path: &Path) -> Result<String, String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    let Some(b64) = stored.strip_prefix(SEALED_PREFIX) else {
        // Pre-encryption prefs: keep as plaintext in memory; next save will seal.
        return Ok(stored.to_string());
    };
    let packed = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| format!("decode sealed secret: {e}"))?;
    if packed.len() <= NONCE_BYTES {
        return Err("sealed secret too short".into());
    }
    let key = load_or_create_key(key_path)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("aes key: {e}"))?;
    let (nonce_bytes, ciphertext) = packed.split_at(NONCE_BYTES);
    let nonce = Nonce::from_slice(nonce_bytes);
    let plain = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| "decrypt share secret failed (wrong key or corrupt value)".to_string())?;
    String::from_utf8(plain).map_err(|e| format!("secret utf-8: {e}"))
}

/// Seal share username/password (global + per-map) on a prefs clone for writing to disk.
pub fn seal_share_creds(prefs: &mut crate::prefs::Prefs, prefs_dir: &Path) -> Result<(), String> {
    let key_path = share_key_path(prefs_dir);
    prefs.global_settings.network_share_username =
        seal(&prefs.global_settings.network_share_username, &key_path)?;
    prefs.global_settings.network_share_password =
        seal(&prefs.global_settings.network_share_password, &key_path)?;
    for map in &mut prefs.global_settings.network_drive_maps {
        map.username = seal(&map.username, &key_path)?;
        map.password = seal(&map.password, &key_path)?;
    }
    Ok(())
}

/// Decrypt share username/password (global + per-map) after reading prefs from disk.
pub fn open_share_creds(prefs: &mut crate::prefs::Prefs, prefs_dir: &Path) -> Result<(), String> {
    let key_path = share_key_path(prefs_dir);
    prefs.global_settings.network_share_username =
        open(&prefs.global_settings.network_share_username, &key_path)?;
    prefs.global_settings.network_share_password =
        open(&prefs.global_settings.network_share_password, &key_path)?;
    for map in &mut prefs.global_settings.network_drive_maps {
        map.username = open(&map.username, &key_path)?;
        map.password = open(&map.password, &key_path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ufl-secret-test-{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp");
        dir
    }

    #[test]
    fn seal_open_round_trip() {
        let dir = temp_dir();
        let key = share_key_path(&dir);
        let sealed = seal("hunter2", &key).expect("seal");
        assert!(sealed.starts_with(SEALED_PREFIX));
        assert_ne!(sealed, "hunter2");
        assert_eq!(open(&sealed, &key).expect("open"), "hunter2");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plaintext_passes_through() {
        let dir = temp_dir();
        let key = share_key_path(&dir);
        assert_eq!(open("legacy-pass", &key).expect("open"), "legacy-pass");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_stays_empty() {
        let dir = temp_dir();
        let key = share_key_path(&dir);
        assert_eq!(seal("", &key).expect("seal"), "");
        assert_eq!(open("", &key).expect("open"), "");
        let _ = fs::remove_dir_all(&dir);
    }
}
