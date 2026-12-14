//! One request to a device on the local network. Port of `TuyaLanClient` in
//! `src/main/tuya/protocol.ts`: a fresh TCP connection per request, the 3.4 / 3.5 session
//! handshake, one command, one reply, 1.5 s in total.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::protocol::{
    cmd, frame_size, json_payload, mac, pack_frame, parse_dps, same_bytes, session_key, unpack_frame, Dps, Frame,
    ProtocolError, Version,
};

pub const PORT: u16 = 6668;
/// Everything — connect, handshake, command, reply — must fit in this.
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanDevice {
    pub id: String,
    pub ip: String,
    pub local_key: String,
    pub version: Version,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LanError {
    /// No answer in time, connection refused or closed.
    Offline,
    /// The peer dropped an established connection. A 3.5 session is gone; a new request starts a new one.
    Reset,
    AuthenticationFailed,
    InvalidKey,
    Protocol(ProtocolError),
}

impl fmt::Display for LanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offline => f.write_str("Tuya device offline"),
            Self::Reset => f.write_str("Tuya connection reset (ECONNRESET)"),
            Self::AuthenticationFailed => f.write_str("Tuya session authentication failed"),
            Self::InvalidKey => f.write_str("Invalid Tuya local key length"),
            Self::Protocol(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LanError {}

impl From<ProtocolError> for LanError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl From<io::Error> for LanError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted => Self::Reset,
            _ => Self::Offline,
        }
    }
}

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opens the byte stream to a device. Tests pass an in-memory pipe.
pub trait Connector: Send + Sync {
    fn connect<'a>(&'a self, ip: &'a str) -> BoxFuture<'a, io::Result<Box<dyn Stream>>>;
}

pub struct TcpConnector;

impl Connector for TcpConnector {
    fn connect<'a>(&'a self, ip: &'a str) -> BoxFuture<'a, io::Result<Box<dyn Stream>>> {
        Box::pin(async move {
            let stream = TcpStream::connect((ip, PORT)).await?;
            let _ = stream.set_nodelay(true);
            Ok(Box::new(stream) as Box<dyn Stream>)
        })
    }
}

fn random_nonce() -> [u8; 16] {
    let mut nonce = [0u8; 16];
    // A failing OS generator leaves zeros; the handshake still authenticates both sides.
    let _ = getrandom::getrandom(&mut nonce);
    nonce
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// JSON body of the command, in the field order the TypeScript client sends.
fn command_json(device: &LanDevice, dps: Option<&Dps>, now: u64) -> String {
    let quote = |text: &str| serde_json::Value::from(text).to_string();
    let id = quote(&device.id);
    match (dps, device.version) {
        (Some(dps), Version::V33) => {
            let dps = serde_json::Value::Object(dps.clone());
            format!(r#"{{"devId":{id},"uid":{id},"t":"{now}","dps":{dps}}}"#)
        }
        (Some(dps), _) => {
            let dps = serde_json::Value::Object(dps.clone());
            format!(r#"{{"protocol":5,"t":{now},"data":{{"dps":{dps}}}}}"#)
        }
        (None, Version::V33) => format!(r#"{{"gwId":{id},"devId":{id}}}"#),
        (None, _) => format!(r#"{{"protocol":5,"t":{now},"data":{{}}}}"#),
    }
}

struct Exchange {
    stream: Box<dyn Stream>,
    version: Version,
    session: Vec<u8>,
    seq: u32,
    pending: Vec<u8>,
    frames: Vec<Frame>,
}

impl Exchange {
    async fn send(&mut self, command: u32, plain: &[u8]) -> Result<(), LanError> {
        self.seq += 1;
        let frame = pack_frame(self.version, &self.session, self.seq, command, plain, None)?;
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// The next frame whose command is one of `commands`; other frames wait for a later call.
    async fn receive(&mut self, commands: &[u32]) -> Result<Frame, LanError> {
        loop {
            if let Some(index) = self.frames.iter().position(|frame| commands.contains(&frame.cmd)) {
                return Ok(self.frames.remove(index));
            }
            while let Some(total) = frame_size(&self.pending)? {
                if self.pending.len() < total {
                    break;
                }
                let frame = unpack_frame(self.version, &self.session, &self.pending[..total])?;
                self.pending.drain(..total);
                self.frames.push(frame);
            }
            if self.frames.iter().any(|frame| commands.contains(&frame.cmd)) {
                continue;
            }
            let mut chunk = [0u8; 4096];
            let read = self.stream.read(&mut chunk).await?;
            if read == 0 {
                return Err(LanError::Offline);
            }
            self.pending.extend_from_slice(&chunk[..read]);
        }
    }
}

pub struct LanClient<C = TcpConnector> {
    connector: C,
    nonce: fn() -> [u8; 16],
}

impl Default for LanClient<TcpConnector> {
    fn default() -> Self {
        Self::new(TcpConnector)
    }
}

impl<C: Connector> LanClient<C> {
    pub fn new(connector: C) -> Self {
        Self {
            connector,
            nonce: random_nonce,
        }
    }

    /// Fixed handshake nonce, for reproducible tests.
    pub fn with_nonce(connector: C, nonce: fn() -> [u8; 16]) -> Self {
        Self { connector, nonce }
    }

    /// Reads the data points (`dps: None`) or writes the given ones, and returns what the device
    /// reports back.
    pub async fn request(&self, device: &LanDevice, dps: Option<&Dps>) -> Result<Dps, LanError> {
        let key = device.local_key.as_bytes();
        if key.len() != 16 {
            return Err(LanError::InvalidKey);
        }
        match tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(device, key, dps)).await {
            Ok(result) => result,
            Err(_) => Err(LanError::Offline),
        }
    }

    async fn exchange(&self, device: &LanDevice, key: &[u8], dps: Option<&Dps>) -> Result<Dps, LanError> {
        let stream = self.connector.connect(&device.ip).await?;
        let version = device.version;
        let mut exchange = Exchange {
            stream,
            version,
            session: key.to_vec(),
            seq: 0,
            pending: Vec::new(),
            frames: Vec::new(),
        };
        if version != Version::V33 {
            let local = (self.nonce)();
            exchange.send(cmd::SESSION_START, &local).await?;
            let reply = exchange.receive(&[cmd::SESSION_RESPONSE]).await?.payload;
            // A 3.5 device puts its return code before the nonce.
            let response = if version == Version::V35 && reply.len() == 52 {
                if reply[..4] != [0, 0, 0, 0] {
                    return Err(LanError::AuthenticationFailed);
                }
                &reply[4..]
            } else {
                &reply[..]
            };
            if response.len() < 48 || !same_bytes(&response[16..48], &mac(key, &local)) {
                return Err(LanError::AuthenticationFailed);
            }
            let mut remote = [0u8; 16];
            remote.copy_from_slice(&response[..16]);
            exchange.send(cmd::SESSION_FINISH, &mac(key, &remote)).await?;
            exchange.session = session_key(version, key, &local, &remote)?.to_vec();
        }
        let command = match (dps.is_some(), version == Version::V33) {
            (true, true) => cmd::CONTROL,
            (true, false) => cmd::CONTROL_NEW,
            (false, true) => cmd::QUERY,
            (false, false) => cmd::QUERY_NEW,
        };
        let json = command_json(device, dps, unix_seconds());
        exchange
            .send(command, &json_payload(version, command, json.as_bytes()))
            .await?;
        let reply = exchange.receive(&[command, cmd::STATUS]).await?;
        let _ = exchange.stream.shutdown().await;
        Ok(parse_dps(version, &reply.payload)?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};
    use tokio::io::{duplex, DuplexStream};

    use super::*;

    const KEY: &[u8] = b"0123456789abcdef";
    const LOCAL: [u8; 16] = *b"0123456789abcdef";
    const REMOTE: [u8; 16] = *b"fedcba9876543210";

    fn device(version: Version) -> LanDevice {
        LanDevice {
            id: "light-1".into(),
            ip: "192.168.1.20".into(),
            local_key: "0123456789abcdef".into(),
            version,
        }
    }

    fn dps(value: Value) -> Dps {
        value.as_object().unwrap().clone()
    }

    type Script = Arc<dyn Fn(DuplexStream) -> BoxFuture<'static, ()> + Send + Sync>;

    /// Hands every connection to a fake device running `script`, or fails with `error`.
    struct Fake {
        script: Option<Script>,
        error: Option<io::ErrorKind>,
        connections: Arc<Mutex<u32>>,
    }

    impl Fake {
        fn device<F, Fut>(script: F) -> Self
        where
            F: Fn(DuplexStream) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = ()> + Send + 'static,
        {
            let script: Script = Arc::new(move |stream| Box::pin(script(stream)));
            Self {
                script: Some(script),
                error: None,
                connections: Arc::default(),
            }
        }

        fn failing(kind: io::ErrorKind) -> Self {
            Self {
                script: None,
                error: Some(kind),
                connections: Arc::default(),
            }
        }
    }

    impl Connector for Fake {
        fn connect<'a>(&'a self, _ip: &'a str) -> BoxFuture<'a, io::Result<Box<dyn Stream>>> {
            Box::pin(async move {
                *self.connections.lock().unwrap() += 1;
                if let Some(kind) = self.error {
                    return Err(io::Error::from(kind));
                }
                let (ours, theirs) = duplex(8192);
                tokio::spawn((self.script.as_ref().unwrap())(theirs));
                Ok(Box::new(ours) as Box<dyn Stream>)
            })
        }
    }

    /// Reads exactly one frame from the client side of the pipe.
    async fn read_frame(stream: &mut DuplexStream) -> Vec<u8> {
        let mut buffer = Vec::new();
        loop {
            if let Ok(Some(total)) = frame_size(&buffer) {
                if buffer.len() >= total {
                    return buffer;
                }
            }
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.unwrap();
            buffer.push(byte[0]);
        }
    }

    /// A 55aa frame as a device sends it: return code, then the encrypted payload.
    fn device_reply(version: Version, key: &[u8], command: u32, json: &[u8]) -> Vec<u8> {
        // pack_frame encrypts `json`; splice a zero return code in front of the ciphertext.
        let packed = pack_frame(version, key, 9, command, json, None).unwrap();
        let trailer = if version == Version::V34 { 32 } else { 4 };
        let mut body = vec![0, 0, 0, 0];
        body.extend_from_slice(&packed[16..packed.len() - trailer - 4]);
        let mut frame = packed[..12].to_vec();
        frame.extend_from_slice(&((body.len() + trailer + 4) as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        if version == Version::V34 {
            let signature = mac(key, &frame);
            frame.extend_from_slice(&signature);
        } else {
            let checksum = super::super::protocol::crc32(&frame);
            frame.extend_from_slice(&checksum.to_be_bytes());
        }
        frame.extend_from_slice(&0xaa55u32.to_be_bytes());
        frame
    }

    async fn handshake(stream: &mut DuplexStream, version: Version) -> [u8; 16] {
        let start = read_frame(stream).await;
        let start = if version == Version::V35 {
            unpack_frame(version, KEY, &start).unwrap()
        } else {
            // The client's own 55aa frames carry no return code; read the payload directly.
            let cipher = &start[16..start.len() - 36];
            Frame {
                cmd: u32::from_be_bytes(start[8..12].try_into().unwrap()),
                payload: decrypt_ecb(cipher),
            }
        };
        assert_eq!(start.cmd, cmd::SESSION_START);
        assert_eq!(start.payload, LOCAL);
        let mut answer = Vec::new();
        if version == Version::V35 {
            answer.extend_from_slice(&[0, 0, 0, 0]);
        }
        answer.extend_from_slice(&REMOTE);
        answer.extend_from_slice(&mac(KEY, &LOCAL));
        let frame = if version == Version::V35 {
            pack_frame(version, KEY, 2, cmd::SESSION_RESPONSE, &answer, None).unwrap()
        } else {
            device_reply(version, KEY, cmd::SESSION_RESPONSE, &answer)
        };
        stream.write_all(&frame).await.unwrap();
        let finish = read_frame(stream).await;
        let finish_payload = if version == Version::V35 {
            unpack_frame(version, KEY, &finish).unwrap().payload
        } else {
            decrypt_ecb(&finish[16..finish.len() - 36])
        };
        assert_eq!(finish_payload, mac(KEY, &REMOTE));
        session_key(version, KEY, &LOCAL, &REMOTE).unwrap()
    }

    fn decrypt_ecb_with(cipher: &[u8], key: &[u8]) -> Vec<u8> {
        // Round-trip through a device-style frame to reuse the crate's ECB.
        let mut frame = Vec::new();
        frame.extend_from_slice(&0x55aau32.to_be_bytes());
        frame.extend_from_slice(&[0; 8]);
        frame.extend_from_slice(&((4 + cipher.len() + 8) as u32).to_be_bytes());
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(cipher);
        let checksum = super::super::protocol::crc32(&frame);
        frame.extend_from_slice(&checksum.to_be_bytes());
        frame.extend_from_slice(&0xaa55u32.to_be_bytes());
        unpack_frame(Version::V33, key, &frame).unwrap().payload
    }

    fn decrypt_ecb(cipher: &[u8]) -> Vec<u8> {
        decrypt_ecb_with(cipher, KEY)
    }

    #[tokio::test]
    async fn v35_negotiates_the_session_key_then_reads_and_writes() {
        let seen = Arc::new(Mutex::new(Vec::<(u32, Vec<u8>)>::new()));
        let log = seen.clone();
        let fake = Fake::device(move |mut stream| {
            let log = log.clone();
            async move {
                let session = handshake(&mut stream, Version::V35).await;
                assert_eq!(
                    session.to_vec(),
                    [0x34, 0x16, 0x5b, 0xab, 0x78, 0x34, 0x22, 0x86, 0x0c, 0x0c, 0x23, 0xb2, 0xd4, 0x8c, 0xf7, 0xa5]
                );
                let request = unpack_frame(Version::V35, &session, &read_frame(&mut stream).await).unwrap();
                log.lock().unwrap().push((request.cmd, request.payload.clone()));
                let mut reply = vec![0, 0, 0, 0];
                reply.extend_from_slice(br#"{"data":{"dps":{"1":true}}}"#);
                let frame = pack_frame(Version::V35, &session, 3, request.cmd, &reply, None).unwrap();
                stream.write_all(&frame).await.unwrap();
            }
        });
        let client = LanClient::with_nonce(fake, || LOCAL);
        let target = device(Version::V35);
        assert_eq!(client.request(&target, None).await.unwrap(), dps(json!({"1": true})));
        assert_eq!(
            client.request(&target, Some(&dps(json!({"1": true})))).await.unwrap(),
            dps(json!({"1": true}))
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, cmd::QUERY_NEW);
        assert!(String::from_utf8_lossy(&seen[0].1).contains(r#""protocol":5"#));
        assert_eq!(seen[1].0, cmd::CONTROL_NEW);
        assert_eq!(&seen[1].1[..3], b"3.5");
        assert_eq!(&seen[1].1[3..15], &[0u8; 12]);
        let body: Value = serde_json::from_slice(&seen[1].1[15..]).unwrap();
        assert_eq!(body["protocol"], 5);
        assert_eq!(body["data"]["dps"]["1"], true);
    }

    #[tokio::test]
    async fn v34_negotiates_with_hmac_frames() {
        let fake = Fake::device(|mut stream| async move {
            let session = handshake(&mut stream, Version::V34).await;
            let request = read_frame(&mut stream).await;
            assert_eq!(u32::from_be_bytes(request[8..12].try_into().unwrap()), cmd::QUERY_NEW);
            let plain = decrypt_ecb_with(&request[16..request.len() - 36], &session);
            assert!(String::from_utf8_lossy(&plain).contains(r#""protocol":5"#));
            let frame = device_reply(
                Version::V34,
                &session,
                cmd::QUERY_NEW,
                br#"{"dps":{"20":true,"22":500}}"#,
            );
            stream.write_all(&frame).await.unwrap();
        });
        let client = LanClient::with_nonce(fake, || LOCAL);
        assert_eq!(
            client.request(&device(Version::V34), None).await.unwrap(),
            dps(json!({"20": true, "22": 500}))
        );
    }

    #[tokio::test]
    async fn v33_sends_the_legacy_bodies_without_a_handshake() {
        let fake = Fake::device(|mut stream| async move {
            let request = read_frame(&mut stream).await;
            let command = u32::from_be_bytes(request[8..12].try_into().unwrap());
            let body = &request[16..request.len() - 8];
            if command == cmd::QUERY {
                assert_eq!(decrypt_ecb(body), br#"{"gwId":"light-1","devId":"light-1"}"#);
            } else {
                assert_eq!(command, cmd::CONTROL);
                assert_eq!(&body[..3], b"3.3");
                let sent: Value = serde_json::from_slice(&decrypt_ecb(&body[15..])).unwrap();
                assert_eq!(sent["devId"], "light-1");
                assert_eq!(sent["uid"], "light-1");
                assert!(sent["t"].is_string());
                assert_eq!(sent["dps"], json!({"1": false}));
            }
            // A status push (cmd 8) is accepted as the answer to a control command.
            let answer = if command == cmd::CONTROL { cmd::STATUS } else { command };
            stream
                .write_all(&device_reply(Version::V33, KEY, answer, br#"{"dps":{"1":false}}"#))
                .await
                .unwrap();
        });
        let client = LanClient::new(fake);
        let target = device(Version::V33);
        assert_eq!(client.request(&target, None).await.unwrap(), dps(json!({"1": false})));
        assert_eq!(
            client.request(&target, Some(&dps(json!({"1": false})))).await.unwrap(),
            dps(json!({"1": false}))
        );
    }

    #[tokio::test]
    async fn a_reply_split_across_reads_and_preceded_by_another_frame_is_still_found() {
        let fake = Fake::device(|mut stream| async move {
            let _ = read_frame(&mut stream).await;
            let noise = device_reply(Version::V33, KEY, 9, b"");
            let reply = device_reply(Version::V33, KEY, cmd::QUERY, br#"{"dps":{"1":true}}"#);
            let all = [noise, reply].concat();
            for chunk in all.chunks(7) {
                stream.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        let client = LanClient::new(fake);
        assert_eq!(
            client.request(&device(Version::V33), None).await.unwrap(),
            dps(json!({"1": true}))
        );
    }

    #[tokio::test]
    async fn a_wrong_handshake_hmac_is_an_authentication_failure() {
        let fake = Fake::device(|mut stream| async move {
            let _ = read_frame(&mut stream).await;
            let mut answer = vec![0, 0, 0, 0];
            answer.extend_from_slice(&REMOTE);
            answer.extend_from_slice(&[7u8; 32]);
            let frame = pack_frame(Version::V35, KEY, 2, cmd::SESSION_RESPONSE, &answer, None).unwrap();
            stream.write_all(&frame).await.unwrap();
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest).await;
        });
        let client = LanClient::with_nonce(fake, || LOCAL);
        assert_eq!(
            client.request(&device(Version::V35), None).await,
            Err(LanError::AuthenticationFailed)
        );
    }

    #[tokio::test]
    async fn a_tampered_reply_is_rejected_before_any_data_point_is_read() {
        let fake = Fake::device(|mut stream| async move {
            let _ = read_frame(&mut stream).await;
            let mut frame = device_reply(Version::V33, KEY, cmd::QUERY, br#"{"dps":{"1":true}}"#);
            frame[22] ^= 1;
            stream.write_all(&frame).await.unwrap();
        });
        let client = LanClient::new(fake);
        assert_eq!(
            client.request(&device(Version::V33), None).await,
            Err(LanError::Protocol(ProtocolError::InvalidSignature))
        );
    }

    #[tokio::test]
    async fn a_refused_connection_is_offline_at_once() {
        let client = LanClient::new(Fake::failing(io::ErrorKind::ConnectionRefused));
        assert_eq!(
            client.request(&device(Version::V33), None).await,
            Err(LanError::Offline)
        );
    }

    #[tokio::test]
    async fn a_reset_is_told_apart_from_offline() {
        let client = LanClient::new(Fake::failing(io::ErrorKind::ConnectionReset));
        let error = client.request(&device(Version::V35), None).await.unwrap_err();
        assert_eq!(error, LanError::Reset);
        assert!(error.to_string().contains("ECONNRESET"));
    }

    #[tokio::test]
    async fn a_closed_connection_is_offline() {
        let fake = Fake::device(|mut stream| async move {
            let _ = read_frame(&mut stream).await;
        });
        let client = LanClient::new(fake);
        assert_eq!(
            client.request(&device(Version::V33), None).await,
            Err(LanError::Offline)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_device_is_offline_after_the_request_timeout() {
        let fake = Fake::device(|mut stream| async move {
            let _ = read_frame(&mut stream).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let client = LanClient::new(fake);
        let started = tokio::time::Instant::now();
        assert_eq!(
            client.request(&device(Version::V33), None).await,
            Err(LanError::Offline)
        );
        assert_eq!(started.elapsed(), REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn a_local_key_of_the_wrong_length_never_opens_a_connection() {
        let fake = Fake::failing(io::ErrorKind::Other);
        let connections = fake.connections.clone();
        let client = LanClient::new(fake);
        let mut target = device(Version::V33);
        target.local_key = "short".into();
        assert_eq!(client.request(&target, None).await, Err(LanError::InvalidKey));
        assert_eq!(*connections.lock().unwrap(), 0);
    }

    #[test]
    fn errors_use_the_texts_the_rest_of_the_app_matches_on() {
        assert_eq!(LanError::Offline.to_string(), "Tuya device offline");
        assert_eq!(
            LanError::AuthenticationFailed.to_string(),
            "Tuya session authentication failed"
        );
        assert_eq!(LanError::InvalidKey.to_string(), "Invalid Tuya local key length");
    }
}
