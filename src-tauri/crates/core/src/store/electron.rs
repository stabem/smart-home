//! One-time takeover of the setup saved by the Electron build.
//!
//! Electron `safeStorage` on Windows writes `v10` + 12-byte nonce + AES-256-GCM ciphertext +
//! 16-byte tag. The AES key sits in the `Local State` file as `os_crypt.encrypted_key`: base64 of
//! `DPAPI` + the key protected for the Windows user. The app stored the result base64-encoded in
//! `setup.enc`. Old files are only read.

use std::fs;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::Value;

use super::{validate_setup, Protector, SetupStore, StoreError};

const VERSION: &[u8] = b"v10";
const KEY_PREFIX: &[u8] = b"DPAPI";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// The new store already has a setup; nothing was read.
    AlreadyConfigured,
    /// The Electron setup was decrypted and saved in the new store.
    Imported { from: PathBuf },
    /// No Electron `setup.enc` on this PC.
    NothingToImport,
    /// A `setup.enc` exists but could not be taken over. The reason never contains secrets.
    Failed(String),
}

impl ImportOutcome {
    /// One line for the log.
    pub fn describe(&self) -> String {
        match self {
            Self::AlreadyConfigured => "import: skipped, setup already present".into(),
            Self::Imported { .. } => "import: imported the Electron setup".into(),
            Self::NothingToImport => "import: no Electron setup found".into(),
            Self::Failed(why) => format!("import: failed ({why}), falling back to first setup"),
        }
    }
}

/// Decrypts the content of an Electron `setup.enc` with the key found in `local_state`.
pub fn decrypt_safe_storage(
    setup_enc: &str,
    local_state: &str,
    protector: &dyn Protector,
) -> Result<String, StoreError> {
    let state: Value = serde_json::from_str(local_state).map_err(|_| StoreError::Invalid("Local State is not JSON"))?;
    let encoded_key = state
        .pointer("/os_crypt/encrypted_key")
        .and_then(Value::as_str)
        .ok_or(StoreError::Invalid("Local State has no encryption key"))?;
    let wrapped = STANDARD
        .decode(encoded_key)
        .map_err(|_| StoreError::Invalid("encryption key is not base64"))?;
    let wrapped = wrapped
        .strip_prefix(KEY_PREFIX)
        .ok_or(StoreError::Invalid("encryption key is not DPAPI-protected"))?;
    let key = protector.unprotect(wrapped)?;
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|_| StoreError::Invalid("encryption key has the wrong size"))?;

    let data = STANDARD
        .decode(setup_enc.trim())
        .map_err(|_| StoreError::Invalid("setup.enc is not base64"))?;
    let body = data
        .strip_prefix(VERSION)
        .ok_or(StoreError::Invalid("setup.enc is not a v10 safeStorage value"))?;
    if body.len() < NONCE_LEN + TAG_LEN {
        return Err(StoreError::Invalid("setup.enc is too short"));
    }
    let (nonce, ciphertext) = body.split_at(NONCE_LEN);
    let plaintext = cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| StoreError::Invalid("setup.enc does not open with this key"))?;
    String::from_utf8(plaintext).map_err(|_| StoreError::Invalid("setup.enc is not text"))
}

fn read_setup(setup_enc: &str, key_dir: &Path, protector: &dyn Protector) -> Result<Value, StoreError> {
    let local_state = fs::read_to_string(key_dir.join("Local State"))?;
    let plaintext = decrypt_safe_storage(setup_enc, &local_state, protector)?;
    let value: Value = serde_json::from_str(&plaintext).map_err(|_| StoreError::Invalid("not JSON"))?;
    validate_setup(&value)?;
    Ok(value)
}

/// Runs at start-up. If the new store is empty and one of `electron_dirs` holds a `setup.enc`,
/// decrypts it (trying the key of every listed folder) and saves it in `store`.
///
/// Never panics and never changes the old files. Every failure is reported in the outcome so the
/// app can go on to the first-setup screen.
pub fn import_once(store: &SetupStore, electron_dirs: &[PathBuf]) -> ImportOutcome {
    if store.exists() {
        return ImportOutcome::AlreadyConfigured;
    }
    let mut failure = None;
    for dir in electron_dirs {
        let setup_enc = match fs::read_to_string(dir.join("setup.enc")) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                // The file is there but this process may not read it: say so instead of "not found".
                failure = failure.or(Some(format!("setup.enc unreadable: {}", error.kind())));
                continue;
            }
        };
        // The key normally sits next to the file; an Electron started another way keeps it in a
        // sibling folder.
        let key_dirs = std::iter::once(dir).chain(electron_dirs.iter().filter(|other| *other != dir));
        for key_dir in key_dirs {
            match read_setup(&setup_enc, key_dir, store.protector()) {
                Ok(value) => {
                    return match store.save(&value) {
                        Ok(()) => ImportOutcome::Imported { from: dir.clone() },
                        Err(error) => ImportOutcome::Failed(error.to_string()),
                    }
                }
                Err(error) => failure = failure.or(Some(error.to_string())),
            }
        }
    }
    match failure {
        Some(why) => ImportOutcome::Failed(why),
        None => ImportOutcome::NothingToImport,
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{fake, FakeProtector};
    use super::*;

    /// `v10` value produced with Node's `crypto.createCipheriv('aes-256-gcm', KEY, nonce)` — the
    /// layout Electron writes on Windows — and base64-encoded the way the app saved `setup.enc`.
    const SETUP_ENC: &str = "djEwAAECAwQFBgcICQoLt8MaqQD8xM5RwNm+oAwW+vWqQZftUOb8xB/4hqWdrhhKBel9QDtrRAuMKFWE+cMhmvAAJWry5oaHHWzTRTdZpWlj7nY3UzvwhSyuSRmElRZGmSWnpSxmZmVlty4j9NZtXQ++DrUUuSYKCaM/OTUPYK9haTaKRsjS7y1VfmUU1X7vIr3yIjfM5JpfVukwh+X1fmiyYxSmHkkV7/wAC4vv6833HTgDtZfEIHe3/iJNIZAEJITEdM6IW8qeHDK1OYLp0tbBrTUL";
    const KEY_HEX: &str = "030a11181f262d343b424950575e656c737a81888f969da4abb2b9c0c7ced5dc";
    const PLAINTEXT: &str = r#"{"homes":[{"id":"h","name":"Casa","devices":[{"id":"d","name":"Luz","category":"dj","localKey":"fake-local-key","homeId":"h"}]}],"acs":[],"lgPat":"fake-lg-pat","extra":{"kept":true}}"#;

    fn key() -> Vec<u8> {
        (0..KEY_HEX.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&KEY_HEX[i..i + 2], 16).unwrap())
            .collect()
    }

    /// A `Local State` whose key is protected by the fake protector instead of DPAPI.
    fn local_state(key: &[u8]) -> String {
        let protected = FakeProtector { available: true }.protect(key).unwrap();
        let wrapped: Vec<u8> = KEY_PREFIX.iter().copied().chain(protected).collect();
        serde_json::json!({"os_crypt": {"audit_enabled": true, "encrypted_key": STANDARD.encode(wrapped)}}).to_string()
    }

    fn electron_dir(root: &Path, name: &str, setup: Option<&str>, key: Option<&[u8]>) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        if let Some(setup) = setup {
            fs::write(dir.join("setup.enc"), setup).unwrap();
        }
        if let Some(key) = key {
            fs::write(dir.join("Local State"), local_state(key)).unwrap();
        }
        dir
    }

    #[test]
    fn decrypts_a_value_written_by_node_aes_256_gcm() {
        let protector = FakeProtector { available: true };
        assert_eq!(
            decrypt_safe_storage(SETUP_ENC, &local_state(&key()), &protector).unwrap(),
            PLAINTEXT
        );
    }

    #[test]
    fn imports_once_and_leaves_the_old_files_untouched() {
        let root = tempfile::tempdir().unwrap();
        let old = electron_dir(root.path(), "smart-home-tray", Some(SETUP_ENC), Some(&key()));
        let before = (
            fs::read(old.join("setup.enc")).unwrap(),
            fs::read(old.join("Local State")).unwrap(),
        );
        let store = SetupStore::new(root.path().join("new"), fake());

        assert_eq!(
            import_once(&store, std::slice::from_ref(&old)),
            ImportOutcome::Imported { from: old.clone() }
        );
        let expected: Value = serde_json::from_str(PLAINTEXT).unwrap();
        assert_eq!(store.load().unwrap(), Some(expected));
        assert_eq!(
            before,
            (
                fs::read(old.join("setup.enc")).unwrap(),
                fs::read(old.join("Local State")).unwrap()
            )
        );
        let entries = fs::read_dir(&old).unwrap().count();
        assert_eq!(entries, 2, "nothing may be added to the Electron folder");

        assert_eq!(import_once(&store, &[old]), ImportOutcome::AlreadyConfigured);
    }

    #[test]
    fn finds_the_key_in_the_sibling_electron_folder() {
        let root = tempfile::tempdir().unwrap();
        let app = electron_dir(root.path(), "smart-home-tray", Some(SETUP_ENC), Some(&[9u8; 32]));
        let generic = electron_dir(root.path(), "Electron", None, Some(&key()));
        let store = SetupStore::new(root.path().join("new"), fake());
        assert_eq!(
            import_once(&store, &[app.clone(), generic]),
            ImportOutcome::Imported { from: app }
        );
        assert!(store.exists());
    }

    /// The owner's PC: the public folder has only a newer `Local State` (another key); the setup
    /// and the key that opens it sit in a packaged app's private folder.
    #[test]
    fn imports_from_a_private_folder_when_the_public_one_has_only_a_newer_key() {
        let root = tempfile::tempdir().unwrap();
        let public = electron_dir(root.path(), "public", None, Some(&[9u8; 32]));
        let private = electron_dir(root.path(), "private", Some(SETUP_ENC), Some(&key()));
        let store = SetupStore::new(root.path().join("new"), fake());
        assert_eq!(
            import_once(&store, &[public, private.clone()]),
            ImportOutcome::Imported { from: private }
        );
    }

    #[test]
    fn no_electron_setup_means_nothing_to_import() {
        let root = tempfile::tempdir().unwrap();
        let empty = electron_dir(root.path(), "smart-home-tray", None, Some(&key()));
        let store = SetupStore::new(root.path().join("new"), fake());
        assert_eq!(
            import_once(&store, &[empty, root.path().join("absent")]),
            ImportOutcome::NothingToImport
        );
        assert!(!store.exists());
    }

    #[test]
    fn every_broken_input_falls_back_without_panicking_or_saving() {
        let root = tempfile::tempdir().unwrap();
        let truncated = &SETUP_ENC[..40];
        type Case<'a> = (&'a str, Option<&'a str>, Option<Vec<u8>>);
        let cases: [Case; 5] = [
            ("wrong-key", Some(SETUP_ENC), Some(vec![7u8; 32])),
            ("short-key", Some(SETUP_ENC), Some(vec![7u8; 5])),
            ("no-local-state", Some(SETUP_ENC), None),
            ("not-base64", Some("%%% not base64 %%%"), Some(key())),
            ("truncated", Some(truncated), Some(key())),
        ];
        for (name, setup, key) in cases {
            let dir = electron_dir(root.path(), name, setup, key.as_deref());
            let store = SetupStore::new(root.path().join(format!("new-{name}")), fake());
            let outcome = import_once(&store, &[dir]);
            assert!(matches!(outcome, ImportOutcome::Failed(_)), "{name}: {outcome:?}");
            assert!(!store.exists(), "{name} must not create a setup");
        }
    }

    #[test]
    fn a_setup_that_exists_but_cannot_be_read_is_a_failure_not_an_absence() {
        let root = tempfile::tempdir().unwrap();
        let dir = electron_dir(root.path(), "smart-home-tray", None, Some(&key()));
        // A directory in the file's place: it exists, and reading it fails.
        fs::create_dir(dir.join("setup.enc")).unwrap();
        let store = SetupStore::new(root.path().join("new"), fake());
        let outcome = import_once(&store, &[dir]);
        assert!(
            matches!(&outcome, ImportOutcome::Failed(why) if why.starts_with("setup.enc unreadable")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_decrypted_value_that_is_not_a_setup_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = electron_dir(root.path(), "smart-home-tray", Some(SETUP_ENC), Some(&key()));
        fs::write(dir.join("Local State"), "{\"os_crypt\":{}}").unwrap();
        let store = SetupStore::new(root.path().join("new"), fake());
        assert!(matches!(import_once(&store, &[dir]), ImportOutcome::Failed(_)));
    }

    #[test]
    fn the_failure_text_and_log_line_hold_no_secret() {
        let root = tempfile::tempdir().unwrap();
        let dir = electron_dir(root.path(), "smart-home-tray", Some(SETUP_ENC), Some(&[7u8; 32]));
        let store = SetupStore::new(root.path().join("new"), fake());
        let line = import_once(&store, &[dir]).describe();
        assert!(line.starts_with("import: failed"));
        for secret in ["fake-local-key", "fake-lg-pat", KEY_HEX] {
            assert!(!line.contains(secret));
        }
    }

    #[test]
    fn without_os_encryption_the_import_fails_softly() {
        let root = tempfile::tempdir().unwrap();
        let dir = electron_dir(root.path(), "smart-home-tray", Some(SETUP_ENC), Some(&key()));
        let store = SetupStore::new(root.path().join("new"), Box::new(FakeProtector { available: false }));
        assert!(matches!(import_once(&store, &[dir]), ImportOutcome::Failed(_)));
    }
}
