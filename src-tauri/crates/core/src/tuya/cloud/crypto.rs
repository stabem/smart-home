//! Request signing and payload encryption of the Smart Life sharing API, as in
//! `tuya-device-sharing-sdk`'s `CustomerApi`.

use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::Aes128Gcm;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde_json::Value;
use sha2::Sha256;

use super::CloudError;

const NONCE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTWXYZabcdefhijkmnprstwxyz2345678";

pub struct RequestKeys {
    /// Signs the request.
    pub hash_key: String,
    /// Encrypts and decrypts its payloads.
    pub secret: [u8; 16],
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac_hex(key: &[u8], data: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    hex(&mac.finalize().into_bytes())
}

/// Keys of one request, derived from its id and the session's refresh token.
pub fn request_keys(request_id: &str, refresh_token: &str) -> RequestKeys {
    let hash_key = hex(&Md5::digest(format!("{request_id}{refresh_token}").as_bytes()));
    let derived = hmac_hex(request_id.as_bytes(), hash_key.as_bytes());
    let mut secret = [0u8; 16];
    secret.copy_from_slice(&derived.as_bytes()[..16]);
    RequestKeys { hash_key, secret }
}

pub fn sign(hash_key: &str, text: &str) -> String {
    hmac_hex(hash_key.as_bytes(), text.as_bytes())
}

/// Twelve characters of the SDK's alphabet.
pub fn random_nonce() -> [u8; 12] {
    let mut random = [0u8; 12];
    let _ = getrandom::getrandom(&mut random);
    random.map(|byte| NONCE_ALPHABET[usize::from(byte) % NONCE_ALPHABET.len()])
}

pub fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let text = hex(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &text[..8],
        &text[8..12],
        &text[12..16],
        &text[16..20],
        &text[20..]
    )
}

/// base64(nonce) directly followed by base64(ciphertext + tag).
pub fn encrypt(plain: &str, secret: &[u8; 16], nonce: &[u8; 12]) -> Result<String, CloudError> {
    let cipher = Aes128Gcm::new(GenericArray::from_slice(secret));
    let sealed = cipher
        .encrypt(GenericArray::from_slice(nonce), plain.as_bytes())
        .map_err(|_| CloudError::message("Smart Life request could not be encrypted"))?;
    Ok(STANDARD.encode(nonce) + &STANDARD.encode(sealed))
}

/// The decrypted answer as JSON, or as a JSON string when it is not JSON.
pub fn decrypt(value: &str, secret: &[u8; 16]) -> Result<Value, CloudError> {
    let bad = || CloudError::message("Invalid Smart Life encrypted response");
    let bytes = STANDARD.decode(value).map_err(|_| bad())?;
    if bytes.len() < 29 {
        return Err(bad());
    }
    let cipher = Aes128Gcm::new(GenericArray::from_slice(secret));
    let plain = cipher
        .decrypt(GenericArray::from_slice(&bytes[..12]), &bytes[12..])
        .map_err(|_| bad())?;
    let plain = String::from_utf8_lossy(&plain).into_owned();
    Ok(serde_json::from_str(&plain).unwrap_or(Value::String(plain)))
}

fn percent_encode(text: &str, keep: &[u8], space_as_plus: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || keep.contains(&byte) {
            out.push(char::from(byte));
        } else if byte == b' ' && space_as_plus {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// JavaScript `encodeURIComponent`.
pub fn encode_uri_component(text: &str) -> String {
    percent_encode(text, b"-_.!~*'()", false)
}

/// JavaScript `URLSearchParams.toString()`.
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| {
            format!(
                "{}={}",
                percent_encode(name, b"*-._", true),
                percent_encode(value, b"*-._", true)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_the_request_keys_the_same_way_as_the_typescript() {
        // node: md5('rid-1' + 'fixture-refresh'), then hmac-sha256(key 'rid-1', hashKey).slice(0, 16)
        let keys = request_keys("rid-1", "fixture-refresh");
        assert_eq!(keys.hash_key, EXPECTED_HASH_KEY);
        assert_eq!(std::str::from_utf8(&keys.secret).unwrap(), EXPECTED_SECRET);
        assert_eq!(sign(&keys.hash_key, "X-appKey=a||X-time=1"), EXPECTED_SIGNATURE);
    }

    #[test]
    fn encrypts_to_the_bytes_node_produces_and_reads_them_back() {
        let keys = request_keys("rid-1", "fixture-refresh");
        let sealed = encrypt(
            r#"{"commands":[{"code":"switch_led","value":true}]}"#,
            &keys.secret,
            b"ABCDEFGHJKMN",
        )
        .unwrap();
        assert_eq!(sealed, EXPECTED_SEALED);
        assert_eq!(
            decrypt(&sealed, &keys.secret).unwrap()["commands"][0]["code"],
            "switch_led"
        );
    }

    #[test]
    fn a_non_json_answer_comes_back_as_text_and_garbage_is_refused() {
        let secret = *b"0123456789abcdef";
        let sealed = encrypt("plain words", &secret, b"ABCDEFGHJKMN").unwrap();
        assert_eq!(decrypt(&sealed, &secret).unwrap(), Value::String("plain words".into()));
        assert!(decrypt("AAAA", &secret).is_err());
        assert!(decrypt("not base64 !!!", &secret).is_err());
        assert!(decrypt(&sealed, b"fedcba9876543210").is_err());
    }

    #[test]
    fn random_values_have_the_expected_shape() {
        assert!(random_nonce().iter().all(|byte| NONCE_ALPHABET.contains(byte)));
        let uuid = random_uuid();
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.as_bytes()[14], b'4');
        assert_ne!(uuid, random_uuid());
    }

    #[test]
    fn url_encoding_matches_javascript() {
        assert_eq!(encode_uri_component("a b/c+d=é(x)"), "a%20b%2Fc%2Bd%3D%C3%A9(x)");
        assert_eq!(
            form_encode(&[("encdata", "ab+/=="), ("q", "a b")]),
            "encdata=ab%2B%2F%3D%3D&q=a+b"
        );
    }

    const EXPECTED_HASH_KEY: &str = "1c03a6cd0869f22104dcb71968dd1013";
    const EXPECTED_SECRET: &str = "9e13a3154271e2f6";
    const EXPECTED_SIGNATURE: &str = "a71e730a315b3a8a7a15d9402f27826fbc33cd055ad9a74cbb5b395996f07894";
    const EXPECTED_SEALED: &str =
        "QUJDREVGR0hKS01O1qtvPcxsr2GTm9iyo4YvCNVODlzYjW1fCRAcR2Iqlm8SWpAu/PnpwKfQOjJYvhfA/dwoyz7zgqzwSEzCchPBadA=";
}
