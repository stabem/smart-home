//! LG ThinQ air conditioners through the official ThinQ Connect REST API and a personal access
//! token. Port of `src/main/lg/client.ts`.
//!
//! Every control is checked against the device's own profile before anything is sent. Errors and
//! log lines never carry the token or the text of an LG response beyond its error code and
//! message.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::http::{Http, HttpRequest};
use crate::model::{AcState, AirConditioner};

/// LG's published ThinQ Connect client key.
const API_KEY: &str = "v6GFvkweNo7DK7yD3ylIZ9w52aKBU0eJ7wLXkSR3";
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(4000);
const ASIA: [&str; 20] = [
    "AU", "BD", "CN", "HK", "ID", "IN", "JP", "KH", "KR", "LA", "LK", "MM", "MY", "NP", "NZ", "PH", "SG", "TH", "TW",
    "VN",
];
const AMERICAS: [&str; 37] = [
    "AG", "AR", "AW", "BB", "BO", "BR", "BS", "BZ", "CA", "CL", "CO", "CR", "CU", "DM", "DO", "EC", "GD", "GT", "GY",
    "HN", "HT", "JM", "KN", "LC", "MX", "NI", "PA", "PE", "PR", "PY", "SR", "SV", "TT", "US", "UY", "VC", "VE",
];
/// Display name → LG value.
const MODES: [(&str, &str); 4] = [
    ("Resfriar", "COOL"),
    ("Seco", "AIR_DRY"),
    ("Ventilar", "FAN"),
    ("Auto", "AUTO"),
];
const FANS: [(&str, &str); 4] = [("Auto", "AUTO"), ("Baixa", "LOW"), ("Média", "MID"), ("Alta", "HIGH")];
/// LG value → display name.
const MODE_NAMES: [(&str, &str); 8] = [
    ("COOL", "Resfriar"),
    ("AIR_DRY", "Seco"),
    ("DRY", "Seco"),
    ("FAN", "Ventilar"),
    ("AUTO", "Auto"),
    ("AI", "Auto"),
    ("HEAT", "Aquecer"),
    ("JET", "Resfriar"),
];
const FAN_NAMES: [(&str, &str); 8] = [
    ("AUTO", "Auto"),
    ("NATURE", "Auto"),
    ("LOW", "Baixa"),
    ("LOW_MID", "Média-baixa"),
    ("MID", "Média"),
    ("MID_HIGH", "Média-alta"),
    ("HIGH", "Alta"),
    ("POWER", "Turbo"),
];

fn lookup(table: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LgError {
    message: String,
    /// HTTP status of a failed request.
    pub status: Option<u16>,
    /// The request did not finish in time.
    pub timed_out: bool,
}

impl LgError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            timed_out: false,
        }
    }

    /// The request did not finish in time.
    pub fn timeout() -> Self {
        Self {
            message: "LG API request aborted: timeout".into(),
            status: None,
            timed_out: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_message(&mut self, message: String) {
        self.message = message;
    }

    /// LG's own error code (`2304`, …) when the failure came from the API.
    pub fn api_code(&self) -> Option<&str> {
        let detail = self.message.split_once("): ")?.1;
        Some(detail.split(':').next().unwrap_or(detail).trim()).filter(|code| !code.is_empty())
    }

    /// One fixed word for the log; never the message, which could echo an LG response.
    fn reason(&self) -> String {
        if self.timed_out {
            "timeout".into()
        } else if let Some(status) = self.status {
            format!("http-{status}")
        } else if self.message.contains("power state missing") {
            "no-operation".into()
        } else if self.message.contains("target temperature missing") {
            "no-target".into()
        } else {
            "parse".into()
        }
    }
}

impl fmt::Display for LgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LgError {}

type Result<T> = std::result::Result<T, LgError>;

/// What to change on an air conditioner. Absent fields are left alone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AcPatch {
    pub on: Option<bool>,
    pub target_temperature: Option<f64>,
    /// Resfriar, Seco, Ventilar or Auto.
    pub mode: Option<String>,
    /// Auto, Baixa, Média or Alta.
    pub fan: Option<String>,
    pub turbo: Option<bool>,
    pub power_save: Option<bool>,
}

impl AcPatch {
    fn len(&self) -> usize {
        [
            self.on.is_some(),
            self.target_temperature.is_some(),
            self.mode.is_some(),
            self.fan.is_some(),
            self.turbo.is_some(),
            self.power_save.is_some(),
        ]
        .into_iter()
        .filter(|set| *set)
        .count()
    }
}

static EMPTY: Value = Value::Null;

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    value.as_object().and_then(|map| map.get(key)).unwrap_or(&EMPTY)
}

fn property<'a>(value: &'a Value, group: &str, key: &str) -> &'a Value {
    get(get(value, group), key)
}

/// The profile's property table: under `property` in real answers, the profile itself otherwise.
fn properties(profile: &Value) -> &Value {
    match get(profile, "property") {
        Value::Null => profile,
        found => found,
    }
}

fn writable(entry: &Value) -> bool {
    get(entry, "mode")
        .as_array()
        .is_some_and(|modes| modes.iter().any(|mode| mode == "w"))
}

fn capability<'a>(profile: &'a Value, group: &str, key: &str) -> Result<&'a Value> {
    let entry = property(properties(profile), group, key);
    if writable(entry) {
        Ok(entry)
    } else {
        Err(LgError::new(format!("LG AC control unavailable: {group}.{key}")))
    }
}

/// Newer models report fan speed as `windStrengthDetail`.
fn fan_key(profile: &Value) -> &'static str {
    if get(properties(profile), "airFlow")
        .as_object()
        .is_some_and(|air| air.contains_key("windStrengthDetail"))
    {
        "windStrengthDetail"
    } else {
        "windStrength"
    }
}

/// Refuses a value the profile does not list or that falls outside its range and step.
fn validate(entry: &Value, value: &Value) -> Result<()> {
    let unsupported = || LgError::new("LG AC value unsupported by profile");
    match get(get(entry, "value"), "w") {
        Value::Array(allowed) => {
            if !allowed.contains(value) {
                return Err(unsupported());
            }
        }
        Value::Object(range) => {
            if let Some(number) = value.as_f64() {
                let bound = |name: &str| {
                    range
                        .get(name)
                        .and_then(Value::as_f64)
                        .filter(|bound| bound.is_finite())
                };
                let (min, max, step) = (bound("min"), bound("max"), bound("step"));
                let off_step = match (min, step) {
                    (Some(min), Some(step)) => {
                        let steps = (number - min) / step;
                        (steps - steps.round()).abs() > 1e-8
                    }
                    _ => false,
                };
                if min.is_some_and(|min| number < min) || max.is_some_and(|max| number > max) || off_step {
                    return Err(unsupported());
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// `{group: {key: value}}` once the profile allows writing that value.
fn control(profile: &Value, group: &str, key: &str, value: Value) -> Result<Value> {
    validate(capability(profile, group, key)?, &value)?;
    let mut inner = Map::new();
    inner.insert(key.to_string(), value);
    let mut outer = Map::new();
    outer.insert(group.to_string(), Value::Object(inner));
    Ok(Value::Object(outer))
}

/// A whole number is written without a fraction, as JavaScript does.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn random_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    let _ = getrandom::getrandom(&mut bytes);
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for a Unix time in milliseconds.
pub fn iso_time(unix_ms: u64) -> String {
    let (days, ms_of_day) = (unix_ms / 86_400_000, unix_ms % 86_400_000);
    // Civil-from-days (Howard Hinnant), valid for the whole Unix era.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let (hours, minutes, seconds, millis) = (
        ms_of_day / 3_600_000,
        ms_of_day / 60_000 % 60,
        ms_of_day / 1000 % 60,
        ms_of_day % 1000,
    );
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{millis:03}Z")
}

fn now_iso() -> String {
    iso_time(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
    )
}

fn encode_path(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// Region of the API host for an ISO country code.
fn region(country: &str) -> Result<&'static str> {
    if ASIA.contains(&country) {
        Ok("kic")
    } else if AMERICAS.contains(&country) {
        Ok("aic")
    } else if country.len() == 2 && country.bytes().all(|byte| byte.is_ascii_uppercase()) {
        Ok("eic")
    } else {
        Err(LgError::new("Invalid LG_COUNTRY"))
    }
}

pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;

pub struct LgClient {
    http: Arc<dyn Http>,
    token: String,
    country: String,
    base_url: String,
    client_id: String,
    log: Logger,
}

impl LgClient {
    pub fn new(token: &str, country: &str, http: Arc<dyn Http>, log: Logger) -> Result<Self> {
        if token.is_empty() {
            return Err(LgError::new("LG_PAT is required"));
        }
        let random = hex(&random_bytes());
        Ok(Self {
            http,
            token: token.to_string(),
            country: country.to_string(),
            base_url: format!("https://api-{}.lgthinq.com", region(country)?),
            client_id: format!(
                "smart-home-tray-{}-{}-{}-{}-{}",
                &random[..8],
                &random[8..12],
                &random[12..16],
                &random[16..20],
                &random[20..]
            ),
            log,
        })
    }

    /// `Ok(None)` is a control request LG accepted without a body.
    async fn request(&self, path: &str, body: Option<&Value>) -> Result<Option<Value>> {
        let mut headers: Vec<(String, String)> = [
            ("authorization", format!("Bearer {}", self.token)),
            ("x-country", self.country.clone()),
            ("x-message-id", URL_SAFE_NO_PAD.encode(random_bytes())),
            ("x-client-id", self.client_id.clone()),
            ("x-api-key", API_KEY.to_string()),
            ("x-service-phase", "OP".to_string()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect();
        if body.is_some() {
            headers.push(("content-type".into(), "application/json".into()));
            headers.push(("x-conditional-control".into(), "true".into()));
        }
        let request = HttpRequest {
            method: if body.is_some() { "POST" } else { "GET" },
            url: format!("{}/{path}", self.base_url),
            headers,
            body: body.map(Value::to_string),
        };
        let timed_out = || LgError {
            message: "LG API request aborted: timeout".into(),
            status: None,
            timed_out: true,
        };
        let response = match tokio::time::timeout(REQUEST_TIMEOUT, self.http.send(request)).await {
            Err(_) => return Err(timed_out()),
            Ok(Err(kind)) if kind == "timeout" => return Err(timed_out()),
            Ok(Err(_)) => return Err(LgError::new("LG API request failed: no answer")),
            Ok(Ok(response)) => response,
        };
        let payload: Value = serde_json::from_str(&response.body)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let error = get(&payload, "error");
        let failed = !(200..300).contains(&response.status);
        let truthy = !matches!(error, Value::Null | Value::Bool(false)) && error != &json!(0) && error != &json!("");
        if failed || truthy {
            let detail: Vec<&str> = ["code", "message"]
                .iter()
                .filter_map(|key| get(error, key).as_str())
                .filter(|text| !text.is_empty())
                .collect();
            let detail: String = detail
                .join(": ")
                .replace(&self.token, "[redacted]")
                .chars()
                .take(240)
                .collect();
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            return Err(LgError {
                message: format!("LG API request failed ({}){suffix}", response.status),
                status: Some(response.status),
                timed_out: false,
            });
        }
        match payload.as_object().and_then(|map| map.get("response")) {
            Some(found) => Ok(Some(found.clone())),
            None if body.is_some() => Ok(None),
            None => Err(LgError::new("LG API response missing")),
        }
    }

    pub async fn ac_profile(&self, id: &str) -> Result<Value> {
        let profile = self
            .request(&format!("devices/{}/profile", encode_path(id)), None)
            .await?;
        Ok(profile.filter(Value::is_object).unwrap_or_else(|| json!({})))
    }

    /// Current state. A failure is logged with a fixed reason and the first characters of the id.
    pub async fn ac_state(&self, id: &str) -> Result<AcState> {
        let short: String = id.chars().take(8).collect();
        match self.read_ac_state(id, &short).await {
            Ok(state) => Ok(state),
            Err(error) => {
                (self.log)(&format!("LG state id={short} result=failed reason={}", error.reason()));
                Err(error)
            }
        }
    }

    async fn read_ac_state(&self, id: &str, short: &str) -> Result<AcState> {
        let report = self
            .request(&format!("devices/{}/state", encode_path(id)), None)
            .await?
            .unwrap_or(Value::Null);
        let celsius = get(&report, "temperatureInUnits")
            .as_array()
            .and_then(|units| units.iter().find(|item| get(item, "unit") == "C"));
        let temperature = celsius.unwrap_or_else(|| get(&report, "temperature"));
        let reading = |with_unit: &str, plain: &str| {
            let value = match get(temperature, with_unit) {
                Value::Null => get(temperature, plain),
                found => found,
            };
            value.as_f64().filter(|number| number.is_finite())
        };
        let operation = property(&report, "operation", "airConOperationMode").as_str();
        let on = match operation {
            Some("POWER_ON") => true,
            Some("POWER_OFF") => false,
            _ => return Err(LgError::new("LG AC power state missing")),
        };
        let target = reading("targetTemperatureC", "targetTemperature")
            .ok_or_else(|| LgError::new("LG AC target temperature missing"))?;
        let mode = property(&report, "airConJobMode", "currentJobMode").as_str();
        let air_flow = get(&report, "airFlow");
        let has_air_flow =
            !matches!(air_flow, Value::Null | Value::Bool(false)) && air_flow != &json!(0) && air_flow != &json!("");
        let profile = if has_air_flow {
            self.ac_profile(id).await.ok()
        } else {
            None
        };
        let wind = profile
            .as_ref()
            .and_then(|profile| property(&report, "airFlow", fan_key(profile)).as_str());
        // Only known enum values reach the log: an unexpected one could be anything.
        let known = |table: &[(&'static str, &'static str)], value: Option<&str>| {
            value
                .filter(|value| lookup(table, value).is_some())
                .map_or("other".to_string(), str::to_string)
        };
        (self.log)(&format!(
            "LG state id={short} result=ok operation={} mode={} fan={}",
            operation.unwrap_or_default(),
            known(&MODE_NAMES, mode),
            known(&FAN_NAMES, wind)
        ));
        Ok(AcState {
            on,
            current_temperature: reading("currentTemperatureC", "currentTemperature"),
            target_temperature: target,
            mode: mode.map(|mode| lookup(&MODE_NAMES, mode).unwrap_or("Outro modo").to_string()),
            fan: wind.map(|wind| lookup(&FAN_NAMES, wind).unwrap_or("Outra velocidade").to_string()),
            turbo: mode.map(|mode| mode == "JET"),
            power_save: property(&report, "powerSave", "powerSaveEnabled").as_bool(),
            online: true,
            updated_at: Some(now_iso()),
        })
    }

    /// Every air conditioner of the account. One that cannot be read is listed as offline.
    pub async fn list_acs(&self) -> Result<Vec<AirConditioner>> {
        let devices = self.request("devices", None).await?.unwrap_or(Value::Null);
        let devices = devices
            .as_array()
            .ok_or_else(|| LgError::new("LG device list invalid"))?;
        let mut acs = Vec::new();
        for device in devices
            .iter()
            .filter(|device| property(device, "deviceInfo", "deviceType") == "DEVICE_AIR_CONDITIONER")
        {
            let id = get(device, "deviceId")
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| LgError::new("LG AC id missing"))?;
            let info = get(device, "deviceInfo");
            let name = get(info, "alias")
                .as_str()
                .or_else(|| get(info, "modelName").as_str())
                .unwrap_or("LG AC");
            let state = self.ac_state(id).await.unwrap_or_else(|_| AcState::offline());
            acs.push(AirConditioner {
                id: id.to_string(),
                name: name.to_string(),
                state,
            });
        }
        Ok(acs)
    }

    /// Applies `patch`, one control request per field, after checking each against the profile.
    pub async fn set_ac(&self, id: &str, patch: &AcPatch) -> Result<()> {
        if patch.len() == 0 {
            return Err(LgError::new("LG AC patch empty"));
        }
        if patch.target_temperature.is_some_and(|value| !value.is_finite()) {
            return Err(LgError::new("LG AC patch value invalid"));
        }
        let profile = self.ac_profile(id).await?;
        let mut controls: Vec<Value> = Vec::new();
        if let Some(on) = patch.on {
            let value = json!(if on { "POWER_ON" } else { "POWER_OFF" });
            controls.push(control(&profile, "operation", "airConOperationMode", value)?);
        }
        if let Some(target) = patch.target_temperature {
            let table = properties(&profile);
            let temperature = get(table, "temperature");
            let has_celsius = temperature
                .as_object()
                .is_some_and(|map| map.contains_key("targetTemperatureC"));
            let plain = get(
                temperature,
                if has_celsius {
                    "targetTemperatureC"
                } else {
                    "targetTemperature"
                },
            );
            let in_units = get(table, "temperatureInUnits")
                .as_array()
                .and_then(|units| units.iter().find(|item| get(item, "unit") == "C"));
            let unit_entry = in_units.map(|celsius| get(celsius, "targetTemperature"));
            // Real profiles list targetTemperature twice; the plain one is the writable control.
            if writable(plain) {
                validate(plain, &number(target))?;
            } else if let Some(entry) = unit_entry.filter(|entry| writable(entry)) {
                validate(entry, &number(target))?;
            } else {
                return Err(LgError::new("LG AC control unavailable: temperature.targetTemperature"));
            }
            controls.push(json!({"temperature": {"targetTemperature": number(target), "unit": "C"}}));
        }
        if let Some(mode) = &patch.mode {
            let value = lookup(&MODES, mode).ok_or_else(|| LgError::new("LG AC mode invalid"))?;
            controls.push(control(&profile, "airConJobMode", "currentJobMode", json!(value))?);
        }
        if let Some(fan) = &patch.fan {
            let mut value = lookup(&FANS, fan).ok_or_else(|| LgError::new("LG AC fan invalid"))?;
            let key = fan_key(&profile);
            let supported = get(get(capability(&profile, "airFlow", key)?, "value"), "w").as_array();
            let lists = |name: &str| supported.is_some_and(|list| list.iter().any(|item| item == name));
            if fan == "Auto" && supported.is_some() && !lists("AUTO") && lists("NATURE") {
                value = "NATURE";
            }
            controls.push(control(&profile, "airFlow", key, json!(value))?);
        }
        if let Some(turbo) = patch.turbo {
            if patch.mode.is_some() {
                return Err(LgError::new("LG AC mode and turbo cannot be set together"));
            }
            let value = json!(if turbo { "JET" } else { "COOL" });
            controls.push(control(&profile, "airConJobMode", "currentJobMode", value)?);
        }
        if let Some(power_save) = patch.power_save {
            controls.push(control(&profile, "powerSave", "powerSaveEnabled", json!(power_save))?);
        }
        for control in &controls {
            self.request(&format!("devices/{}/control", encode_path(id)), Some(control))
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
