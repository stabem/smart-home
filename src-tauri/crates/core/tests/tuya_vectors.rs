//! The Rust protocol against `tests/data/tuya_vectors.json`. The vectors were written from the
//! TypeScript implementation this crate replaced (`src/main/tuya/protocol.ts`, removed in #81) and
//! are frozen: they are the reference, not something to regenerate.

use serde_json::Value;
use smart_home_core::tuya::protocol::{
    decode_broadcast, is_lan_ip, mac, pack_frame, session_key, unpack_frame, ProtocolError, Version, UDP_KEY,
};

fn vectors() -> Value {
    serde_json::from_str(include_str!("data/tuya_vectors.json")).unwrap()
}

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} missing in {value}"))
}

fn version(value: &Value) -> Version {
    Version::parse(text(value, "version")).unwrap()
}

fn items<'a>(all: &'a Value, key: &str) -> &'a Vec<Value> {
    all[key].as_array().unwrap()
}

/// Compares an unpack result with what the TypeScript produced for the same bytes. Where the
/// TypeScript failed with a generic runtime error ("other"), any error is accepted.
fn assert_same_unpack(context: &str, expected: &Value, actual: Result<(u32, Vec<u8>), ProtocolError>) {
    match (expected.get("error").and_then(Value::as_str), actual) {
        (None, Ok((cmd, payload))) => {
            assert_eq!(u64::from(cmd), expected["cmd"].as_u64().unwrap(), "{context}: cmd");
            assert_eq!(to_hex(&payload), text(expected, "payload"), "{context}: payload");
        }
        (Some("other"), Err(_)) => {}
        (Some(message), Err(error)) => assert_eq!(error.to_string(), message, "{context}"),
        (expected, actual) => panic!("{context}: TypeScript gave {expected:?}, Rust gave {actual:?}"),
    }
}

fn unpack(version: Version, key: &[u8], frame: &[u8]) -> Result<(u32, Vec<u8>), ProtocolError> {
    unpack_frame(version, key, frame).map(|frame| (frame.cmd, frame.payload))
}

#[test]
fn the_udp_key_is_the_same() {
    assert_eq!(to_hex(&UDP_KEY), text(&vectors(), "udpKey"));
}

#[test]
fn packs_every_frame_byte_for_byte() {
    let all = vectors();
    let (key, nonce) = (hex(text(&all, "key")), hex(text(&all, "nonce")));
    let cases = items(&all, "pack");
    assert_eq!(cases.len(), 120);
    for case in cases {
        let (version, cmd, seq) = (
            version(case),
            case["cmd"].as_u64().unwrap() as u32,
            case["seq"].as_u64().unwrap() as u32,
        );
        let context = format!("{} cmd {cmd} seq {seq}", version.as_str());
        let frame = pack_frame(version, &key, seq, cmd, &hex(text(case, "plain")), Some(&nonce)).unwrap();
        assert_eq!(to_hex(&frame), text(case, "frame"), "{context}");
        assert_same_unpack(&context, &case["unpacked"], unpack(version, &key, &frame));
    }
}

#[test]
fn opens_device_replies_and_reports_rejections_the_same_way() {
    let all = vectors();
    for (index, case) in items(&all, "replies").iter().enumerate() {
        let frame = hex(text(case, "frame"));
        let result = unpack(version(case), &hex(text(case, "key")), &frame);
        assert_same_unpack(&format!("reply {index}"), &case["unpacked"], result);
    }
}

#[test]
fn rejects_tampered_and_truncated_frames_with_the_same_error() {
    let all = vectors();
    let key = hex(text(&all, "key"));
    for kind in ["tampered", "truncated"] {
        for (index, case) in items(&all, kind).iter().enumerate() {
            assert!(
                case["unpacked"].get("error").is_some(),
                "{kind} {index} must be an error case"
            );
            let result = unpack(version(case), &key, &hex(text(case, "frame")));
            assert_same_unpack(&format!("{kind} {index}"), &case["unpacked"], result);
        }
    }
}

#[test]
fn decodes_lan_announcements_the_same_way() {
    let all = vectors();
    let cases = items(&all, "broadcasts");
    assert_eq!(cases.len(), 19);
    for (index, case) in cases.iter().enumerate() {
        let decoded = decode_broadcast(&hex(text(case, "data")));
        let expected = &case["decoded"];
        match (decoded, expected.is_null()) {
            (None, true) => {}
            (Some(found), false) => {
                assert_eq!(found.id, text(expected, "id"), "broadcast {index}");
                assert_eq!(found.ip, text(expected, "ip"), "broadcast {index}");
                assert_eq!(
                    found.version.map(Version::as_str),
                    expected["version"].as_str(),
                    "broadcast {index}"
                );
            }
            (found, _) => panic!("broadcast {index}: TypeScript gave {expected}, Rust gave {found:?}"),
        }
    }
}

#[test]
fn derives_the_same_session_keys_and_handshake_hmacs() {
    let all = vectors();
    let session = &all["session"];
    let key = hex(text(session, "key"));
    let local: [u8; 16] = hex(text(session, "localNonce")).try_into().unwrap();
    let remote: [u8; 16] = hex(text(session, "remoteNonce")).try_into().unwrap();
    assert_eq!(to_hex(&mac(&key, &local)), text(session, "responseHmac"));
    assert_eq!(to_hex(&mac(&key, &remote)), text(session, "finishHmac"));
    assert_eq!(
        to_hex(&session_key(Version::V34, &key, &local, &remote).unwrap()),
        text(session, "v34")
    );
    assert_eq!(
        to_hex(&session_key(Version::V35, &key, &local, &remote).unwrap()),
        text(session, "v35")
    );
}

#[test]
fn packs_the_tinytuya_3_5_control_vector() {
    // Fixed bytes from tuya.test.ts, calculated there with Python `cryptography` AESGCM.
    let mut plain = b"3.5".to_vec();
    plain.extend_from_slice(&[0; 12]);
    plain.extend_from_slice(br#"{"protocol":5,"t":1,"data":{"dps":{"1":true}}}"#);
    let frame = pack_frame(Version::V35, b"0123456789abcdef", 7, 13, &plain, Some(&[0; 12])).unwrap();
    assert_eq!(to_hex(&frame), "000066990000000000070000000d0000005900000000000000000000000071cc1f45f98a8cc38f5691b0a5ac38f99c99ccd14744d62183b17e08757cabe93f81d8a1250291be283d1b61ff940868da8d239255c08965d162d9a89fce91ff6d33845b6fcd620ed1e68d15e700009966");
}

#[test]
fn classifies_lan_addresses_the_same_way() {
    for case in items(&vectors(), "lanIps") {
        assert_eq!(
            is_lan_ip(text(case, "ip")),
            case["lan"].as_bool().unwrap(),
            "{}",
            text(case, "ip")
        );
    }
}
