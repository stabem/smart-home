//! Smart Life cloud through the device-sharing API Home Assistant uses. Port of
//! `src/main/tuya/cloud.ts`: QR login, signed and encrypted requests, batched status with
//! "nothing older than the command may confirm it", commands and home discovery.

mod crypto;
mod https;
mod queue;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::{watch, Mutex as AsyncMutex};

use super::lan::BoxFuture;
pub use https::HttpsClient;
pub use queue::{Lane, RequestQueue};

const LOGIN_URL: &str = "https://apigw.iotbing.com";
const CLIENT_ID: &str = "HA_3y9q4ak7g4ephrvke";
const SCHEMA: &str = "haauthorize";
const RATE_LIMIT_CODE: &str = "-9999999";
/// How long a fetched status may answer further reads.
const STATUS_TTL_MS: i64 = 10_000;
/// Refresh the session this long before it expires.
const REFRESH_MARGIN_MS: i64 = 5 * 60_000;
/// Returned once the cloud has refused the refresh token: only a new QR login helps.
pub const SESSION_EXPIRED: &str = "Smart Life session expired: scan the QR code again";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudError {
    /// Smart Life answered `-9999999` (too many requests). The queue is now paused.
    RateLimited,
    Message(String),
}

impl CloudError {
    pub fn message(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }

    /// Code 2001: the cloud says the device is offline.
    pub fn is_device_offline(&self) -> bool {
        let Self::Message(text) = self else { return false };
        text.split("code=2001")
            .nth(1)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    }
}

impl fmt::Display for CloudError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited => f.write_str("Smart Life rate limited code=-9999999"),
            Self::Message(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for CloudError {}

type Result<T> = std::result::Result<T, CloudError>;

fn invalid() -> CloudError {
    CloudError::message("Invalid Smart Life response")
}

fn lenient_i64<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<i64, D::Error> {
    let number = serde_json::Number::deserialize(deserializer)?;
    Ok(number.as_i64().unwrap_or_else(|| number.as_f64().unwrap_or(0.0) as i64))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartLifeSession {
    pub endpoint: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix milliseconds.
    #[serde(deserialize_with = "lenient_i64")]
    pub expires_at: i64,
    pub uid: String,
    pub terminal_id: String,
}

/// A session shared between the cloud client (which refreshes it) and whoever stores it.
pub type SharedSession = Arc<Mutex<SmartLifeSession>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub dp: u32,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartLifeDevice {
    pub id: String,
    pub name: String,
    pub category: String,
    #[serde(default)]
    pub local_key: String,
    #[serde(default)]
    pub home_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<Channel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_codes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dp_map: Option<BTreeMap<String, u32>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartLifeHome {
    pub id: String,
    pub name: String,
    pub devices: Vec<SmartLifeDevice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    pub code: String,
    pub value: Value,
}

pub type Status = Map<String, Value>;

pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// The HTTPS transport. The app supplies a real client; tests script the answers.
pub trait Http: Send + Sync {
    /// `Err` is a transport failure (no network, timeout). Its text must not contain the request.
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, std::result::Result<HttpResponse, String>>;
}

/// Sources of time and randomness, replaceable in tests.
#[derive(Clone, Copy)]
pub struct Entropy {
    pub now_ms: fn() -> i64,
    pub request_id: fn() -> String,
    pub nonce: fn() -> [u8; 12],
}

fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

impl Default for Entropy {
    fn default() -> Self {
        Self {
            now_ms: system_now_ms,
            request_id: crypto::random_uuid,
            nonce: crypto::random_nonce,
        }
    }
}

struct CachedStatus {
    status: Status,
    expires_at: i64,
    /// Sequence number of the request that fetched it: data is never newer than its request.
    fetched_at: u64,
}

type BatchResult = Option<Result<()>>;

#[derive(Default)]
struct State {
    device_homes: HashMap<String, String>,
    status_cache: HashMap<String, CachedStatus>,
    /// Sequence number of the last command per device.
    command_at: HashMap<String, u64>,
    batch_started_at: HashMap<String, u64>,
    /// Orders commands against status batches; wall-clock milliseconds can tie.
    seq: u64,
    online: HashMap<String, bool>,
    batches: HashMap<String, watch::Receiver<BatchResult>>,
}

impl State {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn remember_status(&mut self, id: &str, status: Option<&Value>, fetched_at: u64, now: i64) -> Result<()> {
        if let Some(values) = status_entries(status)? {
            self.status_cache.insert(
                id.to_string(),
                CachedStatus {
                    status: values,
                    expires_at: now + STATUS_TTL_MS,
                    fetched_at,
                },
            );
        }
        Ok(())
    }
}

struct Inner {
    http: Box<dyn Http>,
    queue: Arc<RequestQueue>,
    entropy: Entropy,
    state: Mutex<State>,
    refresh_gate: AsyncMutex<()>,
    /// Refresh token the cloud has refused: asking again cannot work until a new login.
    refused_refresh: Mutex<Option<String>>,
    session_changed: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

#[derive(Clone)]
pub struct SmartLifeCloud {
    inner: Arc<Inner>,
}

fn record(value: &Value) -> Result<&Map<String, Value>> {
    value.as_object().ok_or_else(invalid)
}

fn text(value: Option<&Value>) -> Result<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(invalid)
}

/// JavaScript `String(value)` for the scalar shapes the API returns.
fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "null".into(),
        Some(other) => other.to_string(),
    }
}

fn status_entries(status: Option<&Value>) -> Result<Option<Status>> {
    let Some(items) = status.and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut values = Status::new();
    for item in items {
        let item = record(item)?;
        values.insert(
            text(item.get("code"))?.to_string(),
            item.get("value").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(Some(values))
}

/// `switch_<n>` → `n`.
fn switch_number(code: &str) -> Option<u32> {
    let digits = code.strip_prefix("switch_")?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// "Canal 3" and the like: the app's own placeholder, not a name the user chose.
pub(crate) fn is_placeholder_channel(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower
        .strip_prefix("canal ")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

fn positive_integer(value: Option<&Value>) -> Option<u32> {
    let number = value?.as_f64()?;
    (number.fract() == 0.0 && number > 0.0 && number <= f64::from(u32::MAX)).then_some(number as u32)
}

fn codes(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|item| item.get("code"))
        .map(|code| js_string(Some(code)))
        .filter(|code| !code.is_empty())
        .collect()
}

/// Origin of `endpoint` followed by the absolute `path`.
fn join_url(endpoint: &str, path: &str) -> String {
    let after_scheme = endpoint.find("://").map_or(0, |at| at + 3);
    let origin_end = endpoint[after_scheme..]
        .find('/')
        .map_or(endpoint.len(), |at| after_scheme + at);
    format!("{}{path}", &endpoint[..origin_end])
}

impl SmartLifeCloud {
    pub fn new(http: Box<dyn Http>) -> Self {
        Self::with(http, Arc::new(RequestQueue::default()), Entropy::default())
    }

    pub fn with(http: Box<dyn Http>, queue: Arc<RequestQueue>, entropy: Entropy) -> Self {
        Self {
            inner: Arc::new(Inner {
                http,
                queue,
                entropy,
                state: Mutex::default(),
                refresh_gate: AsyncMutex::new(()),
                refused_refresh: Mutex::new(None),
                session_changed: Mutex::new(None),
            }),
        }
    }

    /// Called after a session refresh so the new tokens get saved.
    pub fn on_session_changed(&self, callback: impl Fn() + Send + Sync + 'static) {
        *self.inner.session_changed.lock().unwrap() = Some(Box::new(callback));
    }

    pub fn is_rate_limited(&self) -> bool {
        self.inner.queue.cooling_down()
    }

    fn now(&self) -> i64 {
        (self.inner.entropy.now_ms)()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    pub fn register_homes(&self, homes: &[SmartLifeHome]) {
        let mut state = self.state();
        state.device_homes.clear();
        state.online.clear();
        for home in homes {
            for device in &home.devices {
                state.device_homes.insert(device.id.clone(), home.id.clone());
                if let Some(online) = device.online {
                    state.online.insert(device.id.clone(), online);
                }
            }
        }
    }

    /// What the cloud last said about the device being reachable, if it said anything.
    pub fn device_online(&self, id: &str) -> Option<bool> {
        self.state().online.get(id).copied()
    }

    async fn public_request(&self, path: &str, method: &'static str) -> Result<Value> {
        self.inner
            .queue
            .run(Lane::Read, None, || async {
                let request = HttpRequest {
                    method,
                    url: format!("{LOGIN_URL}{path}"),
                    headers: Vec::new(),
                    body: None,
                };
                let response = self
                    .inner
                    .http
                    .send(request)
                    .await
                    .map_err(|_| CloudError::message("Smart Life login request failed"))?;
                if !(200..300).contains(&response.status) {
                    return Err(CloudError::message("Smart Life login request failed"));
                }
                let result: Value = serde_json::from_str(&response.body).map_err(|_| invalid())?;
                if js_string(record(&result)?.get("code")) == RATE_LIMIT_CODE {
                    return Err(CloudError::RateLimited);
                }
                Ok(result)
            })
            .await
    }

    /// Asks for a QR code. Returns the login token and the text to show as QR.
    pub async fn start_login(&self, user_code: &str) -> Result<(String, String)> {
        if user_code.is_empty() {
            return Err(CloudError::message("Smart Life user code required"));
        }
        let query = crypto::form_encode(&[("clientid", CLIENT_ID), ("usercode", user_code), ("schema", SCHEMA)]);
        let result = self
            .public_request(&format!("/v1.0/m/life/home-assistant/qrcode/tokens?{query}"), "POST")
            .await?;
        if result.get("success") != Some(&Value::Bool(true)) {
            return Err(CloudError::message("Smart Life QR request failed"));
        }
        let token = text(result.get("result").and_then(|inner| inner.get("qrcode")))?.to_string();
        let uri = format!("tuyaSmart--qrLogin?token={}", crypto::encode_uri_component(&token));
        Ok((token, uri))
    }

    /// `Ok(None)` until the QR code has been scanned in the Smart Life app.
    pub async fn poll_login(&self, token: &str, user_code: &str) -> Result<Option<SmartLifeSession>> {
        if user_code.is_empty() {
            return Err(CloudError::message("Smart Life user code required"));
        }
        let query = crypto::form_encode(&[("clientid", CLIENT_ID), ("usercode", user_code)]);
        let path = format!(
            "/v1.0/m/life/home-assistant/qrcode/tokens/{}?{query}",
            crypto::encode_uri_component(token)
        );
        let result = self.public_request(&path, "GET").await?;
        if result.get("success") != Some(&Value::Bool(true)) {
            return Ok(None);
        }
        let info = record(result.get("result").ok_or_else(invalid)?)?;
        let endpoint = text(info.get("endpoint"))?;
        if !endpoint.starts_with("https://") {
            return Err(CloudError::message("Invalid Smart Life endpoint"));
        }
        let number = |value: Option<&Value>| value.and_then(Value::as_f64).ok_or_else(invalid);
        Ok(Some(SmartLifeSession {
            endpoint: endpoint.to_string(),
            access_token: text(info.get("access_token"))?.to_string(),
            refresh_token: text(info.get("refresh_token"))?.to_string(),
            expires_at: (number(result.get("t"))? + number(info.get("expire_time"))? * 1000.0) as i64,
            uid: text(info.get("uid"))?.to_string(),
            terminal_id: text(info.get("terminal_id"))?.to_string(),
        }))
    }

    /// One signed request. `params` go encrypted in the query, `body` encrypted in a POST.
    async fn signed_request(
        &self,
        session: &SharedSession,
        path: &str,
        params: Option<&Value>,
        body: Option<&Value>,
        command_device: Option<&str>,
    ) -> Result<Value> {
        let lane = if command_device.is_some() {
            Lane::Command
        } else {
            Lane::Read
        };
        self.inner
            .queue
            .run(lane, command_device, || async {
                let (endpoint, access_token, refresh_token) = {
                    let session = session.lock().unwrap();
                    (
                        session.endpoint.clone(),
                        session.access_token.clone(),
                        session.refresh_token.clone(),
                    )
                };
                let request_id = (self.inner.entropy.request_id)();
                let keys = crypto::request_keys(&request_id, &refresh_token);
                let seal =
                    |value: &Value| crypto::encrypt(&value.to_string(), &keys.secret, &(self.inner.entropy.nonce)());
                let query_data = params.map(seal).transpose()?.unwrap_or_default();
                let body_data = body.map(seal).transpose()?.unwrap_or_default();
                let time = self.now().to_string();
                let mut headers: Vec<(String, String)> = vec![
                    ("X-appKey".into(), CLIENT_ID.into()),
                    ("X-requestId".into(), request_id),
                    ("X-sid".into(), String::new()),
                    ("X-time".into(), time),
                    ("X-token".into(), access_token),
                ];
                let signed = headers
                    .iter()
                    .filter(|(_, value)| !value.is_empty())
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect::<Vec<_>>()
                    .join("||")
                    + &query_data
                    + &body_data;
                headers.push(("X-sign".into(), crypto::sign(&keys.hash_key, &signed)));
                if body.is_some() {
                    headers.push(("Content-Type".into(), "application/json".into()));
                }
                let mut url = join_url(&endpoint, path);
                if !query_data.is_empty() {
                    url.push_str(&format!("?{}", crypto::form_encode(&[("encdata", &query_data)])));
                }
                let request = HttpRequest {
                    method: if body.is_some() { "POST" } else { "GET" },
                    url,
                    headers,
                    body: body.map(|_| json!({ "encdata": body_data }).to_string()),
                };
                let response = self
                    .inner
                    .http
                    .send(request)
                    .await
                    .map_err(|_| CloudError::message("Smart Life device request failed: no answer"))?;
                let payload: Value = serde_json::from_str(&response.body).map_err(|_| invalid())?;
                let payload = record(&payload)?;
                let succeeded = payload.get("success") == Some(&Value::Bool(true));
                if !succeeded && js_string(payload.get("code")) == RATE_LIMIT_CODE {
                    return Err(CloudError::RateLimited);
                }
                if !(200..300).contains(&response.status) {
                    return Err(CloudError::message(format!(
                        "Smart Life device request failed HTTP {}",
                        response.status
                    )));
                }
                if !succeeded {
                    let code = payload
                        .get("code")
                        .filter(|code| !code.is_null())
                        .map_or("?".to_string(), |code| js_string(Some(code)));
                    let message: String = payload
                        .get("msg")
                        .filter(|msg| !msg.is_null())
                        .map_or(String::new(), |msg| js_string(Some(msg)));
                    let message: String = message.chars().take(80).collect();
                    return Err(CloudError::message(format!(
                        "Smart Life device request rejected code={code} msg={message}"
                    )));
                }
                match payload.get("result") {
                    Some(Value::String(sealed)) if !sealed.is_empty() => crypto::decrypt(sealed, &keys.secret),
                    other => Ok(other.cloned().unwrap_or(Value::Null)),
                }
            })
            .await
    }

    async fn request(
        &self,
        session: &SharedSession,
        path: &str,
        params: Option<&Value>,
        body: Option<&Value>,
        command_device: Option<&str>,
    ) -> Result<Value> {
        self.refresh_if_needed(session).await?;
        self.signed_request(session, path, params, body, command_device).await
    }

    fn refresh_due(&self, session: &SharedSession) -> bool {
        self.now() >= session.lock().unwrap().expires_at - REFRESH_MARGIN_MS
    }

    /// Renews the tokens when the session is within five minutes of expiring. Concurrent callers
    /// share one refresh.
    pub async fn refresh_if_needed(&self, session: &SharedSession) -> Result<()> {
        if !self.refresh_due(session) {
            return Ok(());
        }
        let _one_at_a_time = self.inner.refresh_gate.lock().await;
        if !self.refresh_due(session) {
            return Ok(());
        }
        let refresh_token = session.lock().unwrap().refresh_token.clone();
        if self.inner.refused_refresh.lock().unwrap().as_deref() == Some(refresh_token.as_str()) {
            return Err(CloudError::message(SESSION_EXPIRED));
        }
        let path = format!("/v1.0/m/token/{}", crypto::encode_uri_component(&refresh_token));
        let result = match self.signed_request(session, &path, None, None, None).await {
            Ok(result) => result,
            Err(error) => {
                // A rejection (not a rate limit, not a dead network) is final for this token.
                if matches!(&error, CloudError::Message(text) if text.contains("rejected code=")) {
                    *self.inner.refused_refresh.lock().unwrap() = Some(refresh_token);
                }
                return Err(error);
            }
        };
        let result = record(&result)?;
        let access_token = text(result.get("accessToken"))?.to_string();
        let refresh_token = text(result.get("refreshToken"))?.to_string();
        let now = self.now();
        let expires_at = result
            .get("expireTime")
            .and_then(Value::as_f64)
            .map(|seconds| now + (seconds * 1000.0) as i64);
        let Some(expires_at) = expires_at.filter(|at| *at > now) else {
            return Err(CloudError::message("Invalid Smart Life token expiry"));
        };
        {
            let mut session = session.lock().unwrap();
            session.access_token = access_token;
            session.refresh_token = refresh_token;
            session.expires_at = expires_at;
        }
        if let Some(callback) = self.inner.session_changed.lock().unwrap().as_ref() {
            callback();
        }
        Ok(())
    }

    /// Status of every device of a home in one request, written to the cache as batch `started_at`.
    async fn fetch_home_status(&self, session: &SharedSession, home_id: &str, started_at: u64) -> Result<()> {
        let devices = self
            .request(
                session,
                "/v1.0/m/life/ha/home/devices",
                Some(&json!({ "homeId": home_id })),
                None,
                None,
            )
            .await?;
        let devices = devices
            .as_array()
            .ok_or_else(|| CloudError::message("Invalid Smart Life batched status"))?;
        let now = self.now();
        let mut state = self.state();
        for device in devices {
            let entry = record(device)?;
            let id = text(entry.get("id"))?;
            match entry.get("online").and_then(Value::as_bool) {
                Some(online) => state.online.insert(id.to_string(), online),
                None => state.online.remove(id),
            };
            state.remember_status(id, entry.get("status"), started_at, now)?;
        }
        Ok(())
    }

    /// Current status of a device as `code → value`.
    ///
    /// After a command, only a status fetched by a request that started after that command is
    /// returned; an older answer could show the state from before it.
    pub async fn device_status(&self, session: &SharedSession, id: &str) -> Result<Status> {
        let sent_at = {
            let state = self.state();
            let sent_at = state.command_at.get(id).copied().unwrap_or(0);
            if let Some(cached) = state.status_cache.get(id) {
                if cached.expires_at > self.now() && cached.fetched_at > sent_at {
                    return Ok(cached.status.clone());
                }
            }
            sent_at
        };
        if self.inner.queue.cooling_down() {
            return Err(CloudError::RateLimited);
        }
        let home_id = self
            .state()
            .device_homes
            .get(id)
            .cloned()
            .ok_or_else(|| CloudError::message("Smart Life home for device missing"))?;
        let (mut batch, started_at) = loop {
            let running = {
                let state = self.state();
                state
                    .batches
                    .get(&home_id)
                    .cloned()
                    .map(|batch| (batch, state.batch_started_at.get(&home_id).copied().unwrap_or(0)))
            };
            match running {
                // A batch that started before (or at) the command cannot confirm it: let it end.
                Some((mut batch, started)) if started <= sent_at => {
                    let _ = batch.wait_for(Option::is_some).await;
                }
                Some(found) => break found,
                None => {
                    let (sender, receiver) = watch::channel(None);
                    let started = {
                        let mut state = self.state();
                        if state.batches.contains_key(&home_id) {
                            continue;
                        }
                        let started = state.next_seq();
                        state.batch_started_at.insert(home_id.clone(), started);
                        state.batches.insert(home_id.clone(), receiver.clone());
                        started
                    };
                    let (cloud, session, home) = (self.clone(), session.clone(), home_id.clone());
                    tokio::spawn(async move {
                        let outcome = cloud.fetch_home_status(&session, &home, started).await;
                        cloud.state().batches.remove(&home);
                        let _ = sender.send(Some(outcome));
                    });
                    break (receiver, started);
                }
            }
        };
        let outcome = match batch.wait_for(Option::is_some).await {
            Ok(done) => done.clone().unwrap_or(Ok(())),
            Err(_) => Err(CloudError::message("Smart Life batched status interrupted")),
        };
        outcome?;
        let state = self.state();
        match state.status_cache.get(id) {
            // Only what this batch (or a later one) wrote counts, never a leftover.
            Some(fresh) if fresh.fetched_at >= started_at && fresh.fetched_at > sent_at => Ok(fresh.status.clone()),
            _ => Err(CloudError::message("Smart Life batched status missing device")),
        }
    }

    /// Makes the next [`Self::device_status`] of this device come from a new request.
    pub fn invalidate_status(&self, id: &str) {
        let mut state = self.state();
        state.status_cache.remove(id);
        let seq = state.next_seq();
        state.command_at.insert(id.to_string(), seq);
    }

    pub async fn send_commands(&self, session: &SharedSession, id: &str, commands: &[Command]) -> Result<()> {
        let list: Vec<Value> = commands
            .iter()
            .map(|command| json!({ "code": command.code, "value": command.value }))
            .collect();
        let path = format!("/v1.1/m/thing/{}/commands", crypto::encode_uri_component(id));
        let sent = self
            .request(session, &path, None, Some(&json!({ "commands": list })), Some(id))
            .await;
        let mut state = self.state();
        state.status_cache.remove(id);
        match sent {
            Ok(_) => {
                let seq = state.next_seq();
                state.command_at.insert(id.to_string(), seq);
                Ok(())
            }
            Err(error) => {
                if error.is_device_offline() {
                    state.online.insert(id.to_string(), false);
                }
                Err(error)
            }
        }
    }

    /// Homes, devices, rooms, channel names and the code → data point map of each light.
    pub async fn list_homes(&self, session: &SharedSession) -> Result<Vec<SmartLifeHome>> {
        let homes = self
            .request(session, "/v1.0/m/life/users/homes", None, None, None)
            .await?;
        let homes = homes
            .as_array()
            .ok_or_else(|| CloudError::message("Invalid Smart Life homes"))?;
        let mut mapped_homes = Vec::new();
        for home in homes {
            let home = record(home)?;
            let home_id = js_string(home.get("ownerId"));
            let devices = self
                .request(
                    session,
                    "/v1.0/m/life/ha/home/devices",
                    Some(&json!({ "homeId": home_id })),
                    None,
                    None,
                )
                .await?;
            let devices = devices
                .as_array()
                .ok_or_else(|| CloudError::message("Invalid Smart Life devices"))?;
            {
                let now = self.now();
                let mut state = self.state();
                for value in devices {
                    let entry = record(value)?;
                    let id = text(entry.get("id"))?;
                    if let Some(online) = entry.get("online").and_then(Value::as_bool) {
                        state.online.insert(id.to_string(), online);
                    }
                    let seq = state.next_seq();
                    state.remember_status(id, entry.get("status"), seq, now)?;
                }
            }
            let mut mapped = Vec::new();
            for value in devices {
                mapped.push(self.describe_device(session, record(value)?, &home_id).await?);
            }
            mapped_homes.push(SmartLifeHome {
                id: home_id,
                name: text(home.get("name"))?.to_string(),
                devices: mapped,
            });
        }
        self.register_homes(&mapped_homes);
        Ok(mapped_homes)
    }

    async fn describe_device(
        &self,
        session: &SharedSession,
        device: &Map<String, Value>,
        home_id: &str,
    ) -> Result<SmartLifeDevice> {
        let string_field = |name: &str| device.get(name).and_then(Value::as_str).map(str::to_string);
        let mut result = SmartLifeDevice {
            id: text(device.get("id"))?.to_string(),
            name: text(device.get("name"))?.to_string(),
            category: text(device.get("category"))?.to_string(),
            local_key: text(device.get("local_key"))?.to_string(),
            home_id: home_id.to_string(),
            ip: string_field("ip"),
            version: string_field("version"),
            online: device.get("online").and_then(Value::as_bool),
            ..Default::default()
        };
        // Status reports may include read-only codes. Only functions are writable.
        result.cloud_codes = Some(codes(device.get("functions").filter(|value| value.is_array())));

        // `switch_<n>` entries of status and functions give the channels and their names.
        let mut channels: BTreeMap<u32, String> = BTreeMap::new();
        for source in [device.get("status"), device.get("functions")].into_iter().flatten() {
            let entries: Vec<(String, Option<&Value>)> = match source {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|item| {
                        (
                            item.get("code").map_or(String::new(), |code| js_string(Some(code))),
                            item.get("name"),
                        )
                    })
                    .collect(),
                Value::Object(map) => map
                    .iter()
                    .map(|(code, detail)| (code.clone(), detail.get("name")))
                    .collect(),
                _ => Vec::new(),
            };
            for (code, name) in entries {
                let Some(dp) = switch_number(&code) else { continue };
                let fallback = format!("{} {dp}", result.name);
                let named = name
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty() && !is_placeholder_channel(name));
                let name = named.map_or_else(|| fallback.clone(), str::to_string);
                if channels.get(&dp).is_none_or(|current| *current == fallback) {
                    channels.insert(dp, name);
                }
            }
        }
        if !channels.is_empty() {
            result.channels = Some(channels.into_iter().map(|(dp, name)| Channel { dp, name }).collect());
        }

        // Some devices have no room assignment.
        let room_path = format!("/v1.0/m/thing/ha/{}/room", crypto::encode_uri_component(&result.id));
        if let Ok(Value::Object(room)) = self.request(session, &room_path, None, None, None).await {
            result.room_id = room.get("roomId").map(|id| js_string(Some(id)));
            result.room_name = room.get("name").and_then(Value::as_str).map(str::to_string);
        }

        if ["dj", "kg", "cz"].contains(&result.category.as_str()) {
            // A missing specification leaves the LAN status heuristics available.
            if let Ok(Some(map)) = self.data_point_map(session, &mut result).await {
                result.dp_map = Some(map);
            }
        }
        Ok(result)
    }

    /// Which local data point carries each code. The names alone do not say it on every product.
    async fn data_point_map(
        &self,
        session: &SharedSession,
        device: &mut SmartLifeDevice,
    ) -> Result<Option<BTreeMap<String, u32>>> {
        let id = crypto::encode_uri_component(&device.id);
        // Some sharing accounts expose only the local status strategy.
        let specification = match self
            .request(session, &format!("/v1.1/m/life/{id}/specifications"), None, None, None)
            .await
        {
            Ok(Value::Object(specification)) => specification,
            _ => Map::new(),
        };
        if specification.get("functions").is_some_and(Value::is_array) {
            device.cloud_codes = Some(codes(specification.get("functions")));
        }
        let mut mapped = BTreeMap::new();
        for list in [specification.get("functions"), specification.get("status")] {
            for entry in list
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
            {
                if let (Some(code), Some(dp)) = (
                    entry.get("code").and_then(Value::as_str),
                    positive_integer(entry.get("dp_id")),
                ) {
                    mapped.insert(code.to_string(), dp);
                }
            }
        }
        if mapped.is_empty() {
            let strategy = self
                .request(session, &format!("/v1.0/m/life/devices/{id}/status"), None, None, None)
                .await?;
            let relations = record(&strategy)?.get("dpStatusRelationDTOS").and_then(Value::as_array);
            for entry in relations.into_iter().flatten().filter_map(Value::as_object) {
                if entry.get("supportLocal") == Some(&Value::Bool(false)) {
                    continue;
                }
                if let (Some(code), Some(dp)) = (
                    entry.get("statusCode").and_then(Value::as_str),
                    positive_integer(entry.get("dpId")),
                ) {
                    mapped.insert(code.to_string(), dp);
                }
            }
        }
        Ok((!mapped.is_empty()).then_some(mapped))
    }
}

#[cfg(test)]
mod tests;
