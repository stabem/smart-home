//! Encryption bound to the logged-in user. On Windows this is DPAPI (`CryptProtectData`), the
//! same service Electron's `safeStorage` relies on.

use super::StoreError;

pub trait Protector: Send + Sync {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, StoreError>;
    fn unprotect(&self, blob: &[u8]) -> Result<Vec<u8>, StoreError>;
}

/// The protector of this operating system.
pub fn platform_protector() -> Box<dyn Protector> {
    #[cfg(windows)]
    {
        Box::new(dpapi::Dpapi)
    }
    #[cfg(not(windows))]
    {
        Box::new(Unavailable)
    }
}

/// Platforms without a supported secret service never store anything.
#[cfg(not(windows))]
struct Unavailable;

#[cfg(not(windows))]
impl Protector for Unavailable {
    fn protect(&self, _: &[u8]) -> Result<Vec<u8>, StoreError> {
        Err(StoreError::EncryptionUnavailable)
    }

    fn unprotect(&self, _: &[u8]) -> Result<Vec<u8>, StoreError> {
        Err(StoreError::EncryptionUnavailable)
    }
}

#[cfg(windows)]
mod dpapi {
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    use super::{Protector, StoreError};

    pub struct Dpapi;

    fn blob(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB, StoreError> {
        let size = u32::try_from(bytes.len()).map_err(|_| StoreError::Invalid("too large"))?;
        Ok(CRYPT_INTEGER_BLOB {
            cbData: size,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }

    /// Copies the buffer Windows allocated and frees it.
    fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if output.pbData.is_null() {
            return Vec::new();
        }
        // SAFETY: on success Windows returns `cbData` readable bytes at `pbData`, owned by us
        // until `LocalFree`.
        let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        unsafe { LocalFree(output.pbData.cast()) };
        bytes
    }

    impl Protector for Dpapi {
        fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, StoreError> {
            let input = blob(plaintext)?;
            let mut output = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: null_mut(),
            };
            // SAFETY: `input` points at `plaintext` for the whole call; the optional pointers are
            // null; `output` is a valid out parameter.
            let ok = unsafe {
                CryptProtectData(
                    &input,
                    null(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            };
            if ok == 0 {
                return Err(StoreError::EncryptionUnavailable);
            }
            Ok(take(output))
        }

        fn unprotect(&self, protected: &[u8]) -> Result<Vec<u8>, StoreError> {
            let input = blob(protected)?;
            let mut output = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: null_mut(),
            };
            // SAFETY: as in `protect`.
            let ok = unsafe {
                CryptUnprotectData(
                    &input,
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            };
            if ok == 0 {
                return Err(StoreError::Invalid("not protected by this Windows user"));
            }
            Ok(take(output))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dpapi_round_trips_and_hides_the_plaintext() {
            let secret = b"fake-local-key fake-access-token";
            let protected = Dpapi.protect(secret).unwrap();
            assert!(!protected.windows(secret.len()).any(|window| window == secret));
            assert_eq!(Dpapi.unprotect(&protected).unwrap(), secret);
        }

        #[test]
        fn dpapi_rejects_bytes_it_did_not_produce() {
            assert!(Dpapi.unprotect(b"not a dpapi blob").is_err());
        }
    }
}
