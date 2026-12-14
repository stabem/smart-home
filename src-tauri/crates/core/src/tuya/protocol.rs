//! Tuya local protocol frames. Port of `src/main/tuya/protocol.ts`; `tests/tuya_vectors.rs`
//! checks it byte for byte against frames produced by that TypeScript.
//!
//! * 3.3 — `55aa` frame, AES-128-ECB payload, CRC32 trailer.
//! * 3.4 — `55aa` frame, AES-128-ECB payload, HMAC-SHA256 trailer, negotiated session key.
//! * 3.5 — `6699` frame, AES-128-GCM with the header as associated data, negotiated session key.

use std::fmt;
use std::net::Ipv4Addr;

use aes_gcm::aead::generic_array::GenericArray;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::aes::cipher::{BlockDecrypt, BlockEncrypt};
use aes_gcm::aes::Aes128;
use aes_gcm::Aes128Gcm;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;

pub type Dps = Map<String, Value>;

const PREFIX_55: u32 = 0x55aa;
const PREFIX_66: u32 = 0x6699;
const FOOTER_55: u32 = 0xaa55;
const FOOTER_66: u32 = 0x9966;
const MAX_FRAME: u32 = 65536;
const BLOCK: usize = 16;
const GCM_NONCE: usize = 12;
const GCM_TAG: usize = 16;

/// Commands used by this app.
pub mod cmd {
    pub const SESSION_START: u32 = 3;
    pub const SESSION_RESPONSE: u32 = 4;
    pub const SESSION_FINISH: u32 = 5;
    pub const CONTROL: u32 = 7;
    pub const STATUS: u32 = 8;
    pub const QUERY: u32 = 10;
    pub const CONTROL_NEW: u32 = 13;
    pub const QUERY_NEW: u32 = 16;
}

/// MD5 of `yGAdlopoPVldABfn`: the fixed key of LAN announcements.
pub const UDP_KEY: [u8; 16] = [
    0x6c, 0x1e, 0xc8, 0xe2, 0xbb, 0x9b, 0xb5, 0x9a, 0xb5, 0x0b, 0x0d, 0xaf, 0x64, 0x9b, 0x41, 0x0a,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Version {
    V33,
    V34,
    V35,
}

impl Version {
    pub const ALL: [Version; 3] = [Version::V33, Version::V34, Version::V35];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::V33 => "3.3",
            Self::V34 => "3.4",
            Self::V35 => "3.5",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|version| version.as_str() == text)
    }

    /// The version string followed by twelve zero bytes.
    fn header(self) -> [u8; 15] {
        let mut header = [0u8; 15];
        header[..3].copy_from_slice(self.as_str().as_bytes());
        header
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    InvalidFrame,
    InvalidLength,
    InvalidFooter,
    InvalidSignature,
    /// The device answered with a non-zero return code.
    Rejected,
    InvalidKey,
    InvalidNonce,
    InvalidStatus,
    /// The payload did not decrypt or authenticate.
    Crypto,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidFrame => "Invalid Tuya frame",
            Self::InvalidLength => "Invalid Tuya frame length",
            Self::InvalidFooter => "Invalid Tuya footer",
            Self::InvalidSignature => "Invalid Tuya signature",
            Self::Rejected => "Tuya device rejected command",
            Self::InvalidKey => "Invalid Tuya local key length",
            Self::InvalidNonce => "Invalid Tuya GCM nonce",
            Self::InvalidStatus => "Invalid Tuya status",
            Self::Crypto => "Tuya payload could not be decrypted",
        })
    }
}

impl std::error::Error for ProtocolError {}

type Result<T> = std::result::Result<T, ProtocolError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub cmd: u32,
    pub payload: Vec<u8>,
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn aes(key: &[u8]) -> Result<Aes128> {
    Aes128::new_from_slice(key).map_err(|_| ProtocolError::InvalidKey)
}

/// AES-128-ECB with PKCS#7 padding.
fn ecb_encrypt(data: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    let cipher = aes(key)?;
    let pad = BLOCK - data.len() % BLOCK;
    let mut out = Vec::with_capacity(data.len() + pad);
    out.extend_from_slice(data);
    out.resize(data.len() + pad, pad as u8);
    for block in out.chunks_exact_mut(BLOCK) {
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
    }
    Ok(out)
}

fn ecb_decrypt(data: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() || !data.len().is_multiple_of(BLOCK) {
        return Err(ProtocolError::Crypto);
    }
    let cipher = aes(key)?;
    let mut out = data.to_vec();
    for block in out.chunks_exact_mut(BLOCK) {
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
    }
    let pad = usize::from(*out.last().ok_or(ProtocolError::Crypto)?);
    if pad == 0 || pad > BLOCK || out[out.len() - pad..].iter().any(|byte| usize::from(*byte) != pad) {
        return Err(ProtocolError::Crypto);
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// Ciphertext followed by the 16-byte tag.
fn gcm_encrypt(data: &[u8], key: &[u8], nonce: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes128Gcm::new_from_slice(key).map_err(|_| ProtocolError::InvalidKey)?;
    cipher
        .encrypt(GenericArray::from_slice(nonce), Payload { msg: data, aad })
        .map_err(|_| ProtocolError::Crypto)
}

fn gcm_decrypt(data: &[u8], key: &[u8], nonce: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes128Gcm::new_from_slice(key).map_err(|_| ProtocolError::InvalidKey)?;
    cipher
        .decrypt(GenericArray::from_slice(nonce), Payload { msg: data, aad })
        .map_err(|_| ProtocolError::Crypto)
}

/// HMAC-SHA256.
pub fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut hmac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    hmac.update(data);
    hmac.finalize().into_bytes().into()
}

/// Comparison whose duration does not depend on where the inputs differ.
pub fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_nonce() -> Result<[u8; GCM_NONCE]> {
    let mut nonce = [0u8; GCM_NONCE];
    getrandom::getrandom(&mut nonce).map_err(|_| ProtocolError::Crypto)?;
    Ok(nonce)
}

/// Builds one frame. `nonce` is only used by 3.5; `None` draws a random one.
pub fn pack_frame(
    version: Version,
    key: &[u8],
    seq: u32,
    cmd: u32,
    plain: &[u8],
    nonce: Option<&[u8]>,
) -> Result<Vec<u8>> {
    if version == Version::V35 {
        let random;
        let iv = match nonce {
            Some(iv) => iv,
            None => {
                random = random_nonce()?;
                &random[..]
            }
        };
        if iv.len() != GCM_NONCE {
            return Err(ProtocolError::InvalidNonce);
        }
        let mut frame = Vec::with_capacity(18 + GCM_NONCE + plain.len() + GCM_TAG + 4);
        frame.extend_from_slice(&PREFIX_66.to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&seq.to_be_bytes());
        frame.extend_from_slice(&cmd.to_be_bytes());
        frame.extend_from_slice(&((GCM_NONCE + plain.len() + GCM_TAG) as u32).to_be_bytes());
        let body = gcm_encrypt(plain, key, iv, &frame[4..18])?;
        frame.extend_from_slice(iv);
        frame.extend_from_slice(&body);
        frame.extend_from_slice(&FOOTER_66.to_be_bytes());
        return Ok(frame);
    }
    let encrypted = ecb_encrypt(plain, key)?;
    let with_header = version == Version::V33 && ![10, 16, 3, 5].contains(&cmd);
    let trailer_size = if version == Version::V34 { 32 } else { 4 };
    let payload_len = encrypted.len() + if with_header { 15 } else { 0 };
    let mut frame = Vec::with_capacity(16 + payload_len + trailer_size + 4);
    frame.extend_from_slice(&PREFIX_55.to_be_bytes());
    frame.extend_from_slice(&seq.to_be_bytes());
    frame.extend_from_slice(&cmd.to_be_bytes());
    frame.extend_from_slice(&((payload_len + trailer_size + 4) as u32).to_be_bytes());
    if with_header {
        frame.extend_from_slice(&version.header());
    }
    frame.extend_from_slice(&encrypted);
    if version == Version::V34 {
        let signature = mac(key, &frame);
        frame.extend_from_slice(&signature);
    } else {
        let checksum = crc32(&frame);
        frame.extend_from_slice(&checksum.to_be_bytes());
    }
    frame.extend_from_slice(&FOOTER_55.to_be_bytes());
    Ok(frame)
}

/// Checks and opens one complete frame.
///
/// For 3.3 and 3.4 the four-byte return code a device puts before its payload is checked and
/// removed. For 3.5 the code is inside the encrypted payload and is left for [`parse_dps`].
pub fn unpack_frame(version: Version, key: &[u8], frame: &[u8]) -> Result<Frame> {
    let v35 = version == Version::V35;
    let prefix = be32(frame, 0).ok_or(ProtocolError::InvalidFrame)?;
    if prefix != if v35 { PREFIX_66 } else { PREFIX_55 } {
        return Err(ProtocolError::InvalidFrame);
    }
    let base = if v35 { 18 } else { 16 };
    let length = be32(frame, base - 4).ok_or(ProtocolError::InvalidFrame)?;
    if length > MAX_FRAME || frame.len() != base + length as usize + if v35 { 4 } else { 0 } {
        return Err(ProtocolError::InvalidLength);
    }
    let cmd = be32(frame, base - 8).ok_or(ProtocolError::InvalidFrame)?;
    let footer = be32(frame, frame.len() - 4).ok_or(ProtocolError::InvalidFrame)?;
    if v35 {
        if footer != FOOTER_66 {
            return Err(ProtocolError::InvalidFooter);
        }
        if (length as usize) < GCM_NONCE + GCM_TAG {
            return Err(ProtocolError::Crypto);
        }
        let payload = gcm_decrypt(&frame[30..frame.len() - 4], key, &frame[18..30], &frame[4..18])?;
        return Ok(Frame { cmd, payload });
    }
    if footer != FOOTER_55 {
        return Err(ProtocolError::InvalidFooter);
    }
    let trailer_size = if version == Version::V34 { 32 } else { 4 };
    if (length as usize) < trailer_size + 4 {
        return Err(ProtocolError::InvalidSignature);
    }
    let signed_end = frame.len() - trailer_size - 4;
    let (signed, signature) = (&frame[..signed_end], &frame[signed_end..frame.len() - 4]);
    let valid = if version == Version::V34 {
        same_bytes(signature, &mac(key, signed))
    } else {
        same_bytes(signature, &crc32(signed).to_be_bytes())
    };
    if !valid {
        return Err(ProtocolError::InvalidSignature);
    }
    let body = &signed[16..];
    if be32(body, 0).unwrap_or(0) != 0 {
        return Err(ProtocolError::Rejected);
    }
    let mut payload = body.get(4..).unwrap_or(&[]);
    if version == Version::V33 && payload.starts_with(b"3.3") {
        payload = payload.get(15..).unwrap_or(&[]);
    }
    let payload = if payload.is_empty() {
        Vec::new()
    } else {
        ecb_decrypt(payload, key)?
    };
    Ok(Frame { cmd, payload })
}

/// Total size of the frame that starts `pending`, once enough bytes are there to know it.
/// `Ok(None)` means "read more".
pub fn frame_size(pending: &[u8]) -> Result<Option<usize>> {
    if pending.len() < 18 {
        return Ok(None);
    }
    let base = match be32(pending, 0) {
        Some(PREFIX_66) => 18,
        Some(PREFIX_55) => 16,
        _ => return Err(ProtocolError::InvalidFrame),
    };
    let length = be32(pending, base - 4).ok_or(ProtocolError::InvalidFrame)?;
    if length > MAX_FRAME {
        return Err(ProtocolError::InvalidLength);
    }
    Ok(Some(base + length as usize + if base == 18 { 4 } else { 0 }))
}

/// The plaintext of a JSON command: 3.4 and 3.5 put the version header inside the encryption.
pub fn json_payload(version: Version, cmd: u32, json: &[u8]) -> Vec<u8> {
    if version != Version::V33 && ![3, 5, 10, 16].contains(&cmd) {
        [&version.header()[..], json].concat()
    } else {
        json.to_vec()
    }
}

/// Data points from a decrypted reply.
pub fn parse_dps(version: Version, payload: &[u8]) -> Result<Dps> {
    let mut data = payload;
    if version == Version::V35 {
        if be32(data, 0) != Some(0) {
            return Err(ProtocolError::Rejected);
        }
        data = &data[4..];
    }
    if data.starts_with(version.as_str().as_bytes()) {
        data = data.get(15..).unwrap_or(&[]);
    }
    if data.is_empty() {
        return Ok(Dps::new());
    }
    let value: Value = serde_json::from_slice(data).map_err(|_| ProtocolError::InvalidStatus)?;
    let dps = |value: &Value| value.get("dps").filter(|dps| !dps.is_null()).cloned();
    match &value {
        Value::Object(_) | Value::Array(_) => {}
        _ => return Err(ProtocolError::InvalidStatus),
    }
    let found = dps(&value).or_else(|| value.get("data").and_then(dps));
    match found {
        Some(Value::Object(map)) => Ok(map),
        _ => Ok(Dps::new()),
    }
}

/// Session key of 3.4 and 3.5 after both nonces are known.
pub fn session_key(version: Version, key: &[u8], local_nonce: &[u8; 16], remote_nonce: &[u8; 16]) -> Result<[u8; 16]> {
    let mut xor = [0u8; 16];
    for (out, (a, b)) in xor.iter_mut().zip(local_nonce.iter().zip(remote_nonce)) {
        *out = a ^ b;
    }
    match version {
        Version::V33 => Err(ProtocolError::InvalidFrame),
        Version::V34 => {
            aes(key)?.encrypt_block(GenericArray::from_mut_slice(&mut xor));
            Ok(xor)
        }
        Version::V35 => {
            let sealed = gcm_encrypt(&xor, key, &local_nonce[..GCM_NONCE], &[])?;
            let mut session = [0u8; 16];
            session.copy_from_slice(&sealed[..16]);
            Ok(session)
        }
    }
}

/// Private IPv4 ranges only: a device is never reached through a public address.
pub fn is_lan_ip(ip: &str) -> bool {
    let Ok(address) = ip.parse::<Ipv4Addr>() else {
        return false;
    };
    let [a, b, ..] = address.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    pub id: String,
    pub ip: String,
    pub version: Option<Version>,
}

fn starts_with_version(payload: &[u8]) -> bool {
    payload.starts_with(b"3.")
}

/// Reads a UDP announcement in any of the formats devices use. `None` for anything else,
/// including a well-formed packet that names a non-LAN address.
pub fn decode_broadcast(data: &[u8]) -> Option<Announcement> {
    let mut payload: Vec<u8>;
    if data.len() >= 18 && be32(data, 0) == Some(PREFIX_66) {
        payload = unpack_frame(Version::V35, &UDP_KEY, data).ok()?.payload;
    } else if data.len() >= 16 && be32(data, 0) == Some(PREFIX_55) {
        payload = match unpack_frame(Version::V33, &UDP_KEY, data) {
            Ok(frame) => frame.payload,
            Err(_) => {
                // Older firmware: no return code, checksum over everything before it.
                if data.len() < 24 || be32(data, data.len() - 8) != Some(crc32(&data[..data.len() - 8])) {
                    return None;
                }
                let mut inner = &data[16..data.len() - 8];
                if starts_with_version(inner) {
                    inner = inner.get(15..).unwrap_or(&[]);
                }
                if be32(inner, 0) == Some(0) {
                    inner = &inner[4..];
                }
                ecb_decrypt(inner, &UDP_KEY).unwrap_or_else(|_| inner.to_vec())
            }
        };
    } else if data.first() != Some(&b'{') {
        payload = ecb_decrypt(data, &UDP_KEY).ok()?;
    } else {
        payload = data.to_vec();
    }
    if payload.len() >= 4 && payload[..3] == [0, 0, 0] {
        payload.drain(..4);
    }
    if starts_with_version(&payload) {
        payload.drain(..payload.len().min(15));
    }
    let text = String::from_utf8_lossy(&payload);
    let entry: Value = serde_json::from_str(text.trim_end_matches('\0')).ok()?;
    let text_field = |name: &str| entry.get(name).and_then(Value::as_str);
    let ip = text_field("ip").filter(|ip| is_lan_ip(ip))?;
    let (gw, dev) = (text_field("gwId"), text_field("devId"));
    if gw.unwrap_or("").is_empty() && dev.unwrap_or("").is_empty() {
        return None;
    }
    Some(Announcement {
        id: gw.or(dev)?.to_string(),
        ip: ip.to_string(),
        version: text_field("version").and_then(Version::parse),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &[u8] = b"abcdefghijklmnop";

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn a_random_nonce_is_used_when_none_is_given() {
        let a = pack_frame(Version::V35, KEY, 1, 13, b"{}", None).unwrap();
        let b = pack_frame(Version::V35, KEY, 1, 13, b"{}", None).unwrap();
        assert_ne!(a, b);
        assert_eq!(unpack_frame(Version::V35, KEY, &a).unwrap().payload, b"{}");
        assert_eq!(
            pack_frame(Version::V35, KEY, 1, 13, b"{}", Some(&[0; 11])),
            Err(ProtocolError::InvalidNonce)
        );
    }

    #[test]
    fn a_key_of_the_wrong_size_is_refused() {
        for version in Version::ALL {
            assert_eq!(
                pack_frame(version, b"short", 1, 7, b"{}", Some(&[0; 12])),
                Err(ProtocolError::InvalidKey)
            );
        }
    }

    #[test]
    fn json_payload_adds_the_version_header_only_where_the_protocol_wants_it() {
        assert_eq!(json_payload(Version::V33, 7, b"{}"), b"{}");
        assert_eq!(json_payload(Version::V34, 16, b"{}"), b"{}");
        assert_eq!(json_payload(Version::V35, 10, b"{}"), b"{}");
        let framed = json_payload(Version::V35, 13, b"{}");
        assert_eq!(&framed[..3], b"3.5");
        assert_eq!(&framed[3..15], &[0u8; 12]);
        assert_eq!(&framed[15..], b"{}");
        assert_eq!(&json_payload(Version::V34, 13, b"{}")[..3], b"3.4");
    }

    #[test]
    fn parse_dps_reads_every_reply_shape() {
        let dps = json!({"1": true}).as_object().unwrap().clone();
        assert_eq!(parse_dps(Version::V33, br#"{"dps":{"1":true}}"#).unwrap(), dps);
        assert_eq!(parse_dps(Version::V34, br#"{"data":{"dps":{"1":true}}}"#).unwrap(), dps);
        assert_eq!(
            parse_dps(Version::V34, br#"{"dps":null,"data":{"dps":{"1":true}}}"#).unwrap(),
            dps
        );
        let mut with_header = Version::V34.header().to_vec();
        with_header.extend_from_slice(br#"{"dps":{"1":true}}"#);
        assert_eq!(parse_dps(Version::V34, &with_header).unwrap(), dps);
        let mut v35 = vec![0, 0, 0, 0];
        v35.extend_from_slice(br#"{"data":{"dps":{"1":true}}}"#);
        assert_eq!(parse_dps(Version::V35, &v35).unwrap(), dps);
        assert!(parse_dps(Version::V33, b"").unwrap().is_empty());
        assert!(parse_dps(Version::V33, br#"{"other":1}"#).unwrap().is_empty());
        assert!(parse_dps(Version::V33, b"[]").unwrap().is_empty());
        assert!(parse_dps(Version::V35, &[0, 0, 0, 0]).unwrap().is_empty());
    }

    #[test]
    fn parse_dps_refuses_rejections_and_non_objects() {
        assert_eq!(
            parse_dps(Version::V35, &[0, 0, 0, 1, b'{', b'}']),
            Err(ProtocolError::Rejected)
        );
        assert_eq!(parse_dps(Version::V35, b"{}"), Err(ProtocolError::Rejected));
        assert_eq!(parse_dps(Version::V33, b"12"), Err(ProtocolError::InvalidStatus));
        assert_eq!(parse_dps(Version::V33, b"null"), Err(ProtocolError::InvalidStatus));
        assert_eq!(parse_dps(Version::V33, b"not json"), Err(ProtocolError::InvalidStatus));
    }

    #[test]
    fn frame_size_waits_for_a_whole_header_and_rejects_noise() {
        let frame = pack_frame(Version::V34, KEY, 1, 13, b"{}", None).unwrap();
        assert_eq!(frame_size(&frame[..17]), Ok(None));
        assert_eq!(frame_size(&frame), Ok(Some(frame.len())));
        let v35 = pack_frame(Version::V35, KEY, 1, 13, b"{}", None).unwrap();
        assert_eq!(frame_size(&v35[..20]), Ok(Some(v35.len())));
        assert_eq!(frame_size(&[9u8; 18]), Err(ProtocolError::InvalidFrame));
        let mut huge = frame.clone();
        huge[12..16].copy_from_slice(&70000u32.to_be_bytes());
        assert_eq!(frame_size(&huge), Err(ProtocolError::InvalidLength));
    }

    #[test]
    fn error_texts_are_the_ones_the_ui_and_logs_already_use() {
        assert_eq!(ProtocolError::InvalidSignature.to_string(), "Invalid Tuya signature");
        assert_eq!(ProtocolError::Rejected.to_string(), "Tuya device rejected command");
        assert_eq!(ProtocolError::InvalidKey.to_string(), "Invalid Tuya local key length");
    }
}
