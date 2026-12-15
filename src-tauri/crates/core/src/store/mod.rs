//! Setup and secrets on disk.
//!
//! One file, `setup.dat`, in one fixed folder derived from [`APP_IDENTIFIER`]. Its content is the
//! setup JSON protected by the operating system ([`Protector`], DPAPI on Windows). Nothing here
//! logs or returns secret values in errors.

mod electron;
mod protect;

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde_json::Value;

pub use electron::{decrypt_safe_storage, import_once, ImportOutcome};
pub use protect::{platform_protector, Protector};

/// The single identifier of the app. `tauri.conf.json` uses the same value, so Tauri's own
/// data folder and this one are the same directory.
pub const APP_IDENTIFIER: &str = "com.stabem.smart-home-tray";
/// Folder name the Electron build used under `%APPDATA%`.
pub const ELECTRON_APP_NAME: &str = "smart-home-tray";

const FILE_NAME: &str = "setup.dat";
const MAGIC: &[u8; 4] = b"SHT1";

#[derive(Debug)]
pub enum StoreError {
    /// The operating system cannot encrypt for this user (or this is not Windows).
    EncryptionUnavailable,
    /// The file exists but is not a setup this user can open.
    Invalid(&'static str),
    Io(std::io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EncryptionUnavailable => f.write_str("OS encryption unavailable"),
            Self::Invalid(why) => write!(f, "Saved setup invalid: {why}"),
            Self::Io(error) => write!(f, "Setup file error: {}", error.kind()),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// `%APPDATA%` (roaming) of the current user. Does not depend on the executable's name, its
/// working directory or how it was started.
pub fn roaming_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "APPDATA" } else { "XDG_DATA_HOME" };
    std::env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The app's data folder inside `roaming`.
pub fn data_dir(roaming: &Path) -> PathBuf {
    roaming.join(APP_IDENTIFIER)
}

/// `%LOCALAPPDATA%` of the current user.
pub fn local_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) {
        "LOCALAPPDATA"
    } else {
        "XDG_CACHE_HOME"
    };
    std::env::var_os(var)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Folders that may hold the Electron build's `setup.enc` and its key, most likely first.
///
/// * `%APPDATA%\smart-home-tray` — where an Electron started from Explorer or a shortcut writes.
/// * `%LOCALAPPDATA%\Packages\<app>\LocalCache\Roaming\smart-home-tray` — Windows gives every
///   Store-packaged app a private copy of `%APPDATA%`. An Electron started from a terminal inside
///   such an app (this is how the setup was first saved on the owner's PC) wrote there, and no
///   program outside that package sees the file under `%APPDATA%`.
/// * `%APPDATA%\Electron` — key location when started as `electron out/main/index.js`.
pub fn electron_dirs(roaming: &Path, local: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![roaming.join(ELECTRON_APP_NAME)];
    if let Some(Ok(packages)) = local.map(|local| fs::read_dir(local.join("Packages"))) {
        let mut private: Vec<PathBuf> = packages
            .flatten()
            .map(|package| {
                package
                    .path()
                    .join("LocalCache")
                    .join("Roaming")
                    .join(ELECTRON_APP_NAME)
            })
            .filter(|dir| dir.is_dir())
            .collect();
        private.sort();
        dirs.extend(private);
    }
    dirs.push(roaming.join("Electron"));
    dirs
}

/// The setup as saved: a JSON object with at least `homes` and `acs` arrays.
pub fn validate_setup(value: &Value) -> Result<(), StoreError> {
    let object = value.as_object().ok_or(StoreError::Invalid("not an object"))?;
    for key in ["homes", "acs"] {
        if !object.get(key).is_some_and(Value::is_array) {
            return Err(StoreError::Invalid("homes and acs must be lists"));
        }
    }
    Ok(())
}

pub struct SetupStore {
    dir: PathBuf,
    protector: Box<dyn Protector>,
    /// One save at a time: they all go through the same temporary file (#87).
    saving: Mutex<()>,
}

impl SetupStore {
    pub fn new(dir: impl Into<PathBuf>, protector: Box<dyn Protector>) -> Self {
        Self {
            dir: dir.into(),
            protector,
            saving: Mutex::default(),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    pub fn exists(&self) -> bool {
        self.path().is_file()
    }

    pub(crate) fn protector(&self) -> &dyn Protector {
        self.protector.as_ref()
    }

    /// `Ok(None)` when nothing was saved yet.
    pub fn load(&self) -> Result<Option<Value>, StoreError> {
        let bytes = match fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let blob = bytes
            .strip_prefix(MAGIC)
            .ok_or(StoreError::Invalid("unknown file format"))?;
        let plaintext = self.protector.unprotect(blob)?;
        let value: Value = serde_json::from_slice(&plaintext).map_err(|_| StoreError::Invalid("not JSON"))?;
        validate_setup(&value)?;
        Ok(Some(value))
    }

    /// Encrypts and replaces the file in one step; a crash never leaves half a file.
    pub fn save(&self, value: &Value) -> Result<(), StoreError> {
        validate_setup(value)?;
        let plaintext = serde_json::to_vec(value).map_err(|_| StoreError::Invalid("not serializable"))?;
        let blob = self.protector.protect(&plaintext)?;
        let _one_at_a_time = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        fs::create_dir_all(&self.dir)?;
        let temporary = self.dir.join(format!("{FILE_NAME}.tmp"));
        {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(MAGIC)?;
            file.write_all(&blob)?;
            file.sync_all()?;
        }
        fs::rename(&temporary, self.path())?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::{Protector, StoreError};

    /// Reversible stand-in for DPAPI: tags and XORs so that plaintext never appears in the output.
    pub struct FakeProtector {
        pub available: bool,
    }

    impl Protector for FakeProtector {
        fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, StoreError> {
            if !self.available {
                return Err(StoreError::EncryptionUnavailable);
            }
            Ok(b"fake:"
                .iter()
                .copied()
                .chain(plaintext.iter().map(|byte| byte ^ 0x5a))
                .collect())
        }

        fn unprotect(&self, blob: &[u8]) -> Result<Vec<u8>, StoreError> {
            if !self.available {
                return Err(StoreError::EncryptionUnavailable);
            }
            let body = blob
                .strip_prefix(b"fake:")
                .ok_or(StoreError::Invalid("not protected by this user"))?;
            Ok(body.iter().map(|byte| byte ^ 0x5a).collect())
        }
    }

    pub fn fake() -> Box<dyn Protector> {
        Box::new(FakeProtector { available: true })
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{fake, FakeProtector};
    use super::*;
    use serde_json::json;

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack.windows(needle.len()).any(|window| window == needle.as_bytes())
    }

    #[test]
    fn the_data_folder_depends_only_on_the_identifier() {
        let roaming = Path::new("/users/someone/AppData/Roaming");
        assert_eq!(data_dir(roaming), roaming.join("com.stabem.smart-home-tray"));
        assert_eq!(
            electron_dirs(roaming, None),
            [roaming.join("smart-home-tray"), roaming.join("Electron")]
        );
    }

    #[test]
    fn finds_the_private_roaming_copies_of_packaged_apps() {
        let root = tempfile::tempdir().unwrap();
        let (roaming, local) = (root.path().join("Roaming"), root.path().join("Local"));
        let private = |package: &str| local.join("Packages").join(package).join("LocalCache").join("Roaming");
        fs::create_dir_all(private("Vendor_b").join("smart-home-tray")).unwrap();
        fs::create_dir_all(private("Vendor_a").join("smart-home-tray")).unwrap();
        fs::create_dir_all(private("Other_c").join("another-app")).unwrap();
        assert_eq!(
            electron_dirs(&roaming, Some(&local)),
            [
                roaming.join("smart-home-tray"),
                private("Vendor_a").join("smart-home-tray"),
                private("Vendor_b").join("smart-home-tray"),
                roaming.join("Electron"),
            ]
        );
        assert_eq!(electron_dirs(&roaming, Some(&root.path().join("absent"))).len(), 2);
    }

    #[test]
    fn nothing_saved_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = SetupStore::new(dir.path().join("missing"), fake());
        assert!(!store.exists());
        assert!(store.load().unwrap().is_none());
    }

    #[test]
    fn round_trips_credentials_without_writing_them_as_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let store = SetupStore::new(dir.path(), fake());
        let setup = json!({
            "homes": [{"id": "h", "name": "Casa", "devices": [{"id": "d", "name": "Luz", "category": "dj", "localKey": "fake-local-key", "homeId": "h"}]}],
            "acs": [], "lgPat": "fake-lg-pat", "lgCountry": "BR", "smartLifeUserCode": "fake-user-code",
            "smartLifeSession": {"endpoint": "https://example.invalid", "accessToken": "fake-access-token",
                "refreshToken": "fake-refresh-token", "expiresAt": 9999999999999u64, "uid": "fake-uid", "terminalId": "fake-terminal"}
        });
        store.save(&setup).unwrap();
        let written = fs::read(store.path()).unwrap();
        assert!(written.starts_with(b"SHT1"));
        for secret in [
            "fake-local-key",
            "fake-lg-pat",
            "fake-user-code",
            "fake-access-token",
            "fake-refresh-token",
        ] {
            assert!(!contains(&written, secret), "{secret} is readable in the file");
        }
        assert_eq!(store.load().unwrap(), Some(setup));
        assert!(!dir.path().join("setup.dat.tmp").exists());
    }

    #[test]
    fn saves_at_the_same_moment_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let store = SetupStore::new(dir.path(), fake());
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..10 {
                        store.save(&json!({"homes": [], "acs": [], "writer": writer})).unwrap();
                    }
                });
            }
        });
        assert!(store.load().unwrap().is_some());
    }

    #[test]
    fn refuses_to_save_or_load_without_os_encryption() {
        let dir = tempfile::tempdir().unwrap();
        SetupStore::new(dir.path(), fake())
            .save(&json!({"homes": [], "acs": []}))
            .unwrap();
        let store = SetupStore::new(dir.path(), Box::new(FakeProtector { available: false }));
        assert!(matches!(
            store.save(&json!({"homes": [], "acs": []})),
            Err(StoreError::EncryptionUnavailable)
        ));
        assert!(matches!(store.load(), Err(StoreError::EncryptionUnavailable)));
    }

    #[test]
    fn rejects_a_setup_without_homes_and_acs() {
        let dir = tempfile::tempdir().unwrap();
        let store = SetupStore::new(dir.path(), fake());
        assert!(matches!(store.save(&json!({"homes": []})), Err(StoreError::Invalid(_))));
        assert!(matches!(store.save(&json!([1, 2])), Err(StoreError::Invalid(_))));
        assert!(!store.exists());
    }

    #[test]
    fn a_foreign_or_damaged_file_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let store = SetupStore::new(dir.path(), fake());
        fs::write(store.path(), b"plain text").unwrap();
        assert!(matches!(store.load(), Err(StoreError::Invalid(_))));
        fs::write(store.path(), b"SHT1garbage").unwrap();
        assert!(matches!(store.load(), Err(StoreError::Invalid(_))));
    }

    #[test]
    fn errors_never_carry_file_content() {
        let message = StoreError::Io(std::io::Error::other("secret path detail")).to_string();
        assert!(!message.contains("secret"));
    }
}
