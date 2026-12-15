//! Lights as the app sees them. Port of `TuyaService` in `src/main/tuya/index.ts`.
//!
//! Every light is driven over the LAN when it answers there and through the Smart Life cloud
//! otherwise. A command counts only when a later status read shows it (#62); a device the cloud
//! calls offline is reported as "no power" and not retried on the LAN; LAN failures back off
//! from 5 s to 5 min (#41). After a LAN failure nobody waits for the LAN: reads and commands go
//! to the cloud, and a background read finds out when the LAN works again (#87).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use super::cloud::{
    Channel, CloudError, Command, SharedSession, SmartLifeCloud, SmartLifeDevice, SmartLifeHome, Status,
};
use super::discovery::{
    discover_lan, local_subnets, probe_tcp, system_interfaces, LanAddress, SystemUdp, TcpOpener, DEFAULT_PROBE_TIMEOUT,
    DEFAULT_SCAN,
};
use super::lan::{BoxFuture, Connector, LanClient, LanDevice, LanError};
use super::protocol::{is_lan_ip, Dps, Version};
use crate::model::{LightPatch, LightState};

/// Finding addresses may take this long in total, whatever the network does.
const RESOLVE_BUDGET: Duration = Duration::from_millis(8000);
const FIRST_LAN_BACKOFF_MS: u64 = 5_000;
const MAX_LAN_BACKOFF_MS: u64 = 300_000;
/// Tuya's status often trails an accepted command by a moment.
const CONFIRM_RETRY_DELAY: Duration = Duration::from_millis(800);
const ADDRESS_REFRESH: Duration = Duration::from_secs(5 * 60);
const SESSION_REFRESH: Duration = Duration::from_secs(60);
const LIGHT_CATEGORIES: [&str; 3] = ["dj", "kg", "cz"];

type Result<T> = std::result::Result<T, CloudError>;
type DpMap = BTreeMap<String, u32>;

/// The cloud operations the service needs.
pub trait CloudApi: Send + Sync {
    fn list_homes<'a>(&'a self, session: &'a SharedSession) -> BoxFuture<'a, Result<Vec<SmartLifeHome>>>;
    fn register_homes(&self, homes: &[SmartLifeHome]);
    fn device_status<'a>(&'a self, session: &'a SharedSession, id: &'a str) -> BoxFuture<'a, Result<Status>>;
    fn device_online(&self, id: &str) -> Option<bool>;
    fn send_commands<'a>(
        &'a self,
        session: &'a SharedSession,
        id: &'a str,
        commands: &'a [Command],
    ) -> BoxFuture<'a, Result<()>>;
    fn invalidate_status(&self, id: &str);
    fn is_rate_limited(&self) -> bool;
    fn refresh_if_needed<'a>(&'a self, session: &'a SharedSession) -> BoxFuture<'a, Result<()>>;
}

impl CloudApi for SmartLifeCloud {
    fn list_homes<'a>(&'a self, session: &'a SharedSession) -> BoxFuture<'a, Result<Vec<SmartLifeHome>>> {
        Box::pin(SmartLifeCloud::list_homes(self, session))
    }

    fn register_homes(&self, homes: &[SmartLifeHome]) {
        SmartLifeCloud::register_homes(self, homes);
    }

    fn device_status<'a>(&'a self, session: &'a SharedSession, id: &'a str) -> BoxFuture<'a, Result<Status>> {
        Box::pin(SmartLifeCloud::device_status(self, session, id))
    }

    fn device_online(&self, id: &str) -> Option<bool> {
        SmartLifeCloud::device_online(self, id)
    }

    fn send_commands<'a>(
        &'a self,
        session: &'a SharedSession,
        id: &'a str,
        commands: &'a [Command],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(SmartLifeCloud::send_commands(self, session, id, commands))
    }

    fn invalidate_status(&self, id: &str) {
        SmartLifeCloud::invalidate_status(self, id);
    }

    fn is_rate_limited(&self) -> bool {
        SmartLifeCloud::is_rate_limited(self)
    }

    fn refresh_if_needed<'a>(&'a self, session: &'a SharedSession) -> BoxFuture<'a, Result<()>> {
        Box::pin(SmartLifeCloud::refresh_if_needed(self, session))
    }
}

/// One request to a device on the LAN.
pub trait LanApi: Send + Sync {
    fn request<'a>(
        &'a self,
        device: &'a LanDevice,
        dps: Option<&'a Dps>,
    ) -> BoxFuture<'a, std::result::Result<Dps, LanError>>;
}

impl<C: Connector> LanApi for LanClient<C> {
    fn request<'a>(
        &'a self,
        device: &'a LanDevice,
        dps: Option<&'a Dps>,
    ) -> BoxFuture<'a, std::result::Result<Dps, LanError>> {
        Box::pin(LanClient::request(self, device, dps))
    }
}

/// Finds device addresses on the local network.
pub trait Scanner: Send + Sync {
    /// Device id → address, from UDP announcements.
    fn scan(&self) -> BoxFuture<'_, HashMap<String, LanAddress>>;
    /// Hosts of the local network that accept the Tuya TCP port.
    fn probe(&self, deadline: Instant) -> BoxFuture<'_, Vec<String>>;
}

/// The real network. `log` receives the firewall hints.
pub struct SystemScanner {
    pub log: Logger,
}

impl Scanner for SystemScanner {
    fn scan(&self) -> BoxFuture<'_, HashMap<String, LanAddress>> {
        Box::pin(async move {
            let scan = discover_lan(DEFAULT_SCAN, &SystemUdp, &system_interfaces()).await;
            (self.log)(&scan.summary());
            for line in scan.warnings() {
                (self.log)(&line);
            }
            scan.found
        })
    }

    fn probe(&self, deadline: Instant) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            let subnets = local_subnets(&system_interfaces());
            probe_tcp(&subnets, Arc::new(TcpOpener), DEFAULT_PROBE_TIMEOUT, Some(deadline)).await
        })
    }
}

pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;
type AddressSink = Arc<dyn Fn(&[SmartLifeHome]) + Send + Sync>;

const LEGACY: [(&str, u32); 5] = [
    ("switch_led", 1),
    ("work_mode", 2),
    ("bright_value", 3),
    ("temp_value", 4),
    ("colour_data", 5),
];
const MODERN: [(&str, u32); 5] = [
    ("switch_led", 20),
    ("work_mode", 21),
    ("bright_value_v2", 22),
    ("temp_value_v2", 23),
    ("colour_data_v2", 24),
];

fn base_map(modern: bool) -> DpMap {
    (if modern { MODERN } else { LEGACY })
        .into_iter()
        .map(|(code, dp)| (code.to_string(), dp))
        .collect()
}

/// Code → data point of a bulb: the product family's defaults, overridden by what discovery found.
fn light_map(device: &SmartLifeDevice, dps: Option<&Dps>) -> DpMap {
    let known = device.dp_map.as_ref();
    let modern =
        dps.is_some_and(|dps| dps.contains_key("20")) || known.and_then(|map| map.get("switch_led")) == Some(&20);
    let mut map = base_map(modern);
    map.extend(known.into_iter().flatten().map(|(code, dp)| (code.clone(), *dp)));
    map
}

/// The first of `codes` the map has a data point for.
fn point<'a>(map: &DpMap, codes: &[&'a str]) -> Option<(&'a str, u32)> {
    codes
        .iter()
        .find_map(|code| map.get(*code).filter(|dp| **dp > 0).map(|dp| (*code, *dp)))
}

/// JavaScript `Math.round`.
fn js_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

/// Converts between 0–100 and the device range of `code`.
fn scale(value: f64, code: &str, encode: bool) -> i64 {
    let (min, max) = match code {
        "bright_value_v2" => (10.0, 1000.0),
        "bright_value" => (25.0, 255.0),
        "temp_value_v2" => (0.0, 1000.0),
        _ => (0.0, 255.0),
    };
    if encode {
        js_round(min + value.clamp(0.0, 100.0) * (max - min) / 100.0)
    } else {
        js_round((value - min) * 100.0 / (max - min))
    }
}

fn parse_rgb(color: &str) -> Option<[u8; 3]> {
    let hex = color
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
    let part = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some([part(0)?, part(2)?, part(4)?])
}

/// A colour the way bulbs keep it: hue 0–360, saturation and value 0–1000. While a bulb shows a
/// colour its brightness is the value; the white brightness data point would turn it white (#89).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Hsv {
    h: i64,
    s: i64,
    v: i64,
}

impl Hsv {
    fn parse(color: &str) -> Option<Self> {
        let rgb = parse_rgb(color)?.map(|part| f64::from(part) / 255.0);
        let max = rgb.iter().copied().fold(f64::MIN, f64::max);
        let min = rgb.iter().copied().fold(f64::MAX, f64::min);
        let delta = max - min;
        let mut hue = 0.0;
        if delta != 0.0 {
            hue = if rgb[0] == max {
                ((rgb[1] - rgb[2]) / delta) % 6.0
            } else if rgb[1] == max {
                (rgb[2] - rgb[0]) / delta + 2.0
            } else {
                (rgb[0] - rgb[1]) / delta + 4.0
            };
            hue = (hue * 60.0 + 360.0) % 360.0;
        }
        let saturation = if max != 0.0 { delta / max } else { 0.0 };
        Some(Self {
            h: js_round(hue),
            s: js_round(saturation * 1000.0),
            v: js_round(max * 1000.0),
        })
    }

    /// The value of a LAN colour data point, in either format.
    fn from_dp(value: &str) -> Option<Self> {
        if value.len() == 12 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let part = |at: usize| i64::from_str_radix(&value[at..at + 4], 16).ok();
            return Some(Self {
                h: part(0)?,
                s: part(4)?,
                v: part(8)?,
            });
        }
        Self::parse(&decode_hsv(value)?)
    }

    fn at_brightness(self, brightness: i64) -> Self {
        Self {
            // Bulbs refuse a value under 1 %.
            v: (brightness * 10).clamp(10, 1000),
            ..self
        }
    }

    fn brightness(self) -> i64 {
        js_round(self.v as f64 / 10.0)
    }

    fn hex(self) -> String {
        format!("{:04x}{:04x}{:04x}", self.h, self.s, self.v)
    }

    /// `#rrggbb` of the hue and saturation alone; brightness is told separately.
    fn tint(self) -> Option<String> {
        decode_hsv(&Self { v: 1000, ..self }.hex())
    }

    /// Data point value: `hhhhssssvvvv`, or for old bulbs `rrggbb` + `hhhh` + `ss` + `vv`.
    fn dp(self, legacy: bool) -> String {
        if !legacy {
            return self.hex();
        }
        let rgb = decode_hsv(&self.hex()).unwrap_or_default();
        let narrow = |part: i64| js_round(part as f64 * 255.0 / 1000.0);
        format!(
            "{}{:04x}{:02x}{:02x}",
            rgb.trim_start_matches('#'),
            self.h,
            narrow(self.s),
            narrow(self.v)
        )
    }
}

/// The whites the app offers, with the temperature (0 warm, 100 cold) of the white light that makes
/// each. Mixed from red, green and blue they are dim and hardly change with the brightness (#89).
const WHITES: [(&str, i64); 3] = [("#ffe0ae", 0), ("#ffffff", 50), ("#d8e9ff", 100)];

fn white_temperature(color: &str) -> Option<i64> {
    let found = WHITES.iter().find(|(white, _)| white.eq_ignore_ascii_case(color));
    found.map(|(_, temperature)| *temperature)
}

/// The offered white closest to what the white light shows.
fn white_color(temperature: i64) -> String {
    let closest = WHITES.iter().min_by_key(|(_, white)| (white - temperature).abs());
    closest.map_or("#ffffff", |(color, _)| color).to_string()
}

/// What one change sends: `patch` without the colour, which is in `color`.
struct Plan {
    patch: LightPatch,
    color: Option<Hsv>,
    /// Switch the bulb to its white light.
    white: bool,
}

/// Tuya colour value → `#rrggbb`.
fn decode_hsv(value: &str) -> Option<String> {
    if !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    if value.len() == 14 {
        return Some(format!("#{}", value[..6].to_lowercase()));
    }
    if value.len() != 12 {
        return None;
    }
    let part = |at: usize| u32::from_str_radix(&value[at..at + 4], 16).ok().map(f64::from);
    let (h, s, v) = (part(0)? / 60.0, part(4)? / 1000.0, part(8)? / 1000.0);
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h {
        h if h < 1.0 => (c, x, 0.0),
        h if h < 2.0 => (x, c, 0.0),
        h if h < 3.0 => (0.0, c, x),
        h if h < 4.0 => (0.0, x, c),
        h if h < 5.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let byte = |n: f64| js_round((n + m) * 255.0);
    Some(format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b)))
}

/// True when `state` is a live reading that shows everything `patch` asked for. Brightness and
/// temperature may be one step off and a colour one unit per channel: devices quantize.
pub fn confirms(state: &LightState, patch: &LightPatch) -> bool {
    if !state.online || state.stale || state.unconfirmed {
        return false;
    }
    let near = |actual: Option<i64>, wanted: Option<i64>| match (actual, wanted) {
        (_, None) => true,
        (Some(actual), Some(wanted)) => (actual - wanted).abs() <= 1,
        (None, Some(_)) => false,
    };
    let color_matches = match (&state.color, &patch.color) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(actual), Some(wanted)) => {
            let tint = |color: &str| Hsv::parse(color).and_then(Hsv::tint).and_then(|tint| parse_rgb(&tint));
            match (tint(wanted), tint(actual)) {
                (Some(wanted), Some(actual)) => wanted.iter().zip(actual).all(|(a, b)| a.abs_diff(b) <= 1),
                _ => false,
            }
        }
    };
    patch.on.is_none_or(|on| on == state.on)
        && near(state.brightness, patch.brightness)
        && near(state.temperature, patch.temperature)
        && color_matches
}

/// `device::3` → (`device`, 3); a plain id is channel 1.
fn channel(id: &str) -> (&str, u32) {
    if let Some((device, dp)) = id.rsplit_once("::") {
        if !dp.is_empty() && dp.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(dp) = dp.parse() {
                return (device, dp);
            }
        }
    }
    (id, 1)
}

fn light_id(device: &str, dp: u32) -> String {
    if dp == 1 {
        device.to_string()
    } else {
        format!("{device}::{dp}")
    }
}

fn known_version(text: Option<&str>) -> Version {
    text.and_then(Version::parse).unwrap_or(Version::V33)
}

fn nullish<'a>(status: &'a Status, first: &str, second: &str) -> Option<&'a Value> {
    status
        .get(first)
        .filter(|value| !value.is_null())
        .or_else(|| status.get(second).filter(|value| !value.is_null()))
}

#[derive(Clone)]
struct LanEntry {
    device: LanDevice,
    category: String,
}

struct LanFailure {
    count: u32,
    retry_at: Instant,
}

#[derive(Default)]
struct State {
    session: Option<SharedSession>,
    homes: Vec<SmartLifeHome>,
    devices: HashMap<String, LanEntry>,
    last_states: HashMap<String, LightState>,
    /// Bulbs showing a colour (not white), with that colour.
    colors: HashMap<String, Hsv>,
    /// Changes asked of each bulb so far; a reading that began before the latest is outdated.
    changes: HashMap<String, u64>,
    observed_maps: HashMap<String, DpMap>,
    working_versions: HashMap<String, Version>,
    lan_failures: HashMap<String, LanFailure>,
    offline_ids: HashSet<String>,
    lan_gates: HashMap<String, Arc<AsyncMutex<()>>>,
    /// Devices whose LAN is being tried again in the background.
    lan_retries: HashSet<String>,
    address_sink: Option<AddressSink>,
    refreshing: bool,
    background: Vec<tokio::task::JoinHandle<()>>,
}

impl State {
    fn device(&self, id: &str) -> Option<&SmartLifeDevice> {
        self.homes
            .iter()
            .flat_map(|home| &home.devices)
            .find(|device| device.id == id)
    }

    fn device_mut(&mut self, id: &str) -> Option<&mut SmartLifeDevice> {
        self.homes
            .iter_mut()
            .flat_map(|home| &mut home.devices)
            .find(|device| device.id == id)
    }

    fn can_try_lan(&self, id: &str) -> bool {
        self.lan_failures
            .get(id)
            .is_none_or(|failure| Instant::now() >= failure.retry_at)
            && !self.offline_ids.contains(id)
    }

    /// True when a caller may wait for the LAN: it has not failed since it last answered, or
    /// there is no cloud to use instead.
    fn lan_first(&self, id: &str) -> bool {
        self.can_try_lan(id) && (self.session.is_none() || !self.lan_failures.contains_key(id))
    }
}

struct Inner {
    cloud: Arc<dyn CloudApi>,
    lan: Arc<dyn LanApi>,
    scanner: Arc<dyn Scanner>,
    log: Logger,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct TuyaService {
    inner: Arc<Inner>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for task in self
            .state
            .get_mut()
            .map(|state| std::mem::take(&mut state.background))
            .unwrap_or_default()
        {
            task.abort();
        }
    }
}

impl TuyaService {
    pub fn new(cloud: Arc<dyn CloudApi>, lan: Arc<dyn LanApi>, scanner: Arc<dyn Scanner>, log: Logger) -> Self {
        Self {
            inner: Arc::new(Inner {
                cloud,
                lan,
                scanner,
                log,
                state: Mutex::default(),
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    /// Called with the homes whenever an address or protocol version changed and should be saved.
    pub fn on_addresses_changed(&self, sink: impl Fn(&[SmartLifeHome]) + Send + Sync + 'static) {
        self.state().address_sink = Some(Arc::new(sink));
    }

    /// The homes as currently known, with addresses and channels filled in.
    pub fn homes(&self) -> Vec<SmartLifeHome> {
        self.state().homes.clone()
    }

    /// True when the device has a LAN address.
    pub fn has_lan(&self, id: &str) -> bool {
        self.state().devices.contains_key(channel(id).0)
    }

    fn notify_addresses(&self) {
        let (sink, homes) = {
            let state = self.state();
            (state.address_sink.clone(), state.homes.clone())
        };
        if let Some(sink) = sink {
            sink(&homes);
        }
    }

    fn adopt(&self, homes: Vec<SmartLifeHome>, session: Option<SharedSession>) {
        let mut state = self.state();
        state.session = session;
        state.observed_maps.clear();
        state.offline_ids = homes
            .iter()
            .flat_map(|home| &home.devices)
            .filter(|device| device.online == Some(false))
            .map(|device| device.id.clone())
            .collect();
        state.homes = homes;
    }

    /// Reads the homes from the cloud and finds each device on the LAN.
    pub async fn discover(&self, session: SharedSession) -> Result<Vec<SmartLifeHome>> {
        let mut homes = self.inner.cloud.list_homes(&session).await?;
        // The address the cloud reports is the router's public one.
        homes
            .iter_mut()
            .flat_map(|home| &mut home.devices)
            .for_each(|device| device.ip = None);
        self.adopt(homes, Some(session));
        self.resolve_addresses().await;
        Ok(self.homes())
    }

    /// Starts from a saved setup.
    pub async fn restore(&self, mut homes: Vec<SmartLifeHome>, session: Option<SharedSession>) {
        let mut scrubbed = false;
        for device in homes.iter_mut().flat_map(|home| &mut home.devices) {
            if device.ip.as_deref().is_some_and(|ip| !is_lan_ip(ip)) {
                device.ip = None;
                scrubbed = true;
            }
        }
        self.inner.cloud.register_homes(&homes);
        self.adopt(homes, session);
        self.resolve_addresses().await;
        if scrubbed {
            self.notify_addresses();
        }
    }

    /// Keeps addresses (every 5 min) and the cloud session (every minute) fresh until the service
    /// is dropped.
    pub fn start_background(&self) {
        let spawn = |period: Duration, addresses: bool, weak: Weak<Inner>| {
            tokio::spawn(async move {
                let mut last_failure = String::new();
                let mut ticks = tokio::time::interval(period);
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                ticks.tick().await;
                loop {
                    if !addresses {
                        let Some(inner) = weak.upgrade() else { break };
                        let service = TuyaService { inner };
                        let session = service.state().session.clone();
                        if let Some(session) = session {
                            // The same failure every minute is written once.
                            let failure = service
                                .inner
                                .cloud
                                .refresh_if_needed(&session)
                                .await
                                .err()
                                .map_or(String::new(), |error| error.to_string());
                            if !failure.is_empty() && failure != last_failure {
                                service.log_failure("session", None, &failure);
                            }
                            last_failure = failure;
                        }
                    }
                    ticks.tick().await;
                    if addresses {
                        let Some(inner) = weak.upgrade() else { break };
                        TuyaService { inner }.resolve_addresses().await;
                    }
                }
            })
        };
        let tasks = vec![
            spawn(ADDRESS_REFRESH, true, Arc::downgrade(&self.inner)),
            spawn(SESSION_REFRESH, false, Arc::downgrade(&self.inner)),
        ];
        for old in std::mem::replace(&mut self.state().background, tasks) {
            old.abort();
        }
    }

    /// Writes a failure to the log with every key and token removed.
    fn log_failure(&self, id: &str, device: Option<&LanDevice>, error: &str) {
        let mut secrets: Vec<String> = Vec::new();
        {
            let state = self.state();
            secrets.extend(device.map(|device| device.local_key.clone()));
            if let Some(session) = &state.session {
                let session = session.lock().unwrap();
                secrets.push(session.access_token.clone());
                secrets.push(session.refresh_token.clone());
            }
            secrets.extend(
                state
                    .homes
                    .iter()
                    .flat_map(|home| &home.devices)
                    .map(|device| device.local_key.clone()),
            );
        }
        let mut safe = error.to_string();
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            safe = safe.replace(secret.as_str(), "[redacted]");
        }
        let safe = safe.replace(['\r', '\n'], " ");
        let ip = device.map_or("unknown", |device| device.ip.as_str());
        let version = device.map_or("unknown", |device| device.version.as_str());
        (self.inner.log)(&format!("Tuya id={id} ip={ip} v={version} err={safe}"));
    }

    fn failed_lan(&self, id: &str) {
        let mut state = self.state();
        let count = state.lan_failures.get(id).map_or(0, |failure| failure.count) + 1;
        let backoff = FIRST_LAN_BACKOFF_MS
            .saturating_mul(1u64 << (count - 1).min(20))
            .min(MAX_LAN_BACKOFF_MS);
        state.lan_failures.insert(
            id.to_string(),
            LanFailure {
                count,
                retry_at: Instant::now() + Duration::from_millis(backoff),
            },
        );
    }

    fn succeeded_lan(&self, id: &str, version: Version) {
        let mut state = self.state();
        state.working_versions.insert(id.to_string(), version);
        state.lan_failures.remove(id);
    }

    fn can_try_lan(&self, id: &str) -> bool {
        self.state().can_try_lan(id)
    }

    fn lan_first(&self, id: &str) -> bool {
        self.state().lan_first(id)
    }

    /// Tries a failed LAN again without making anyone wait, once its back-off has passed.
    fn retry_lan_in_background(&self, device: &LanDevice) {
        {
            let mut state = self.state();
            if !state.lan_failures.contains_key(&device.id)
                || !state.can_try_lan(&device.id)
                || !state.lan_retries.insert(device.id.clone())
            {
                return;
            }
        }
        let (service, device) = (self.clone(), device.clone());
        tokio::spawn(async move {
            // A failure is already in the log, with its version, and extends the back-off.
            if service.request_with_fallback(&device, None).await.is_ok() {
                (service.inner.log)(&format!("Tuya id={} LAN answers again", device.id));
            }
            service.state().lan_retries.remove(&device.id);
        });
    }

    fn note_online(&self, id: &str, online: Option<bool>) {
        let mut state = self.state();
        match online {
            Some(false) => {
                state.offline_ids.insert(id.to_string());
            }
            Some(true) => {
                state.offline_ids.remove(id);
            }
            None => {}
        }
    }

    /// What the cloud says about the device being reachable: `Some(false)` is authoritative,
    /// `None` means it could not say.
    async fn cloud_online(&self, id: &str) -> Option<bool> {
        let session = self.state().session.clone();
        let known_offline = |service: &Self| service.state().offline_ids.contains(id).then_some(false);
        let Some(session) = session else {
            let offline = self.state().offline_ids.contains(id) || self.inner.cloud.device_online(id) == Some(false);
            return offline.then_some(false);
        };
        match self.inner.cloud.device_status(&session, id).await {
            Ok(_) => {
                let online = self.inner.cloud.device_online(id);
                self.note_online(id, online);
                if let (Some(online), Some(stored)) = (online, self.state().device_mut(id)) {
                    stored.online = Some(online);
                }
                online.or_else(|| known_offline(self))
            }
            Err(error) => {
                if error.is_device_offline() || self.inner.cloud.device_online(id) == Some(false) {
                    self.note_online(id, Some(false));
                }
                known_offline(self)
            }
        }
    }

    /// One LAN request at a time per device: a second connection makes most devices drop both.
    async fn lan_request(&self, device: &LanDevice, dps: Option<&Dps>) -> std::result::Result<Dps, LanError> {
        let gate = self.state().lan_gates.entry(device.id.clone()).or_default().clone();
        let _one_at_a_time = gate.lock().await;
        self.inner.lan.request(device, dps).await
    }

    /// Tries the version that worked before, or all three starting with the announced one.
    async fn request_with_fallback(&self, device: &LanDevice, dps: Option<&Dps>) -> std::result::Result<Dps, LanError> {
        if !self.can_try_lan(&device.id) {
            return Err(LanError::Offline);
        }
        let known = self.state().working_versions.get(&device.id).copied();
        let order: Vec<Version> = match known {
            Some(version) => vec![version],
            None => std::iter::once(device.version)
                .chain(Version::ALL.into_iter().filter(|v| *v != device.version))
                .collect(),
        };
        let mut last = LanError::Offline;
        for version in order {
            if !self.can_try_lan(&device.id) {
                return Err(LanError::Offline);
            }
            let attempt = LanDevice {
                version,
                ..device.clone()
            };
            match self.lan_request(&attempt, dps).await {
                Ok(result) => {
                    if let Some(entry) = self.state().devices.get_mut(&device.id) {
                        entry.device.version = version;
                    }
                    self.succeeded_lan(&device.id, version);
                    return Ok(result);
                }
                Err(error) => {
                    self.log_failure(&device.id, Some(&attempt), &error.to_string());
                    last = error;
                }
            }
        }
        self.failed_lan(&device.id);
        Err(last)
    }

    /// Finds the LAN address of every device: announcements first, then a probe of the local
    /// network for the ones that stayed silent. Bounded by [`RESOLVE_BUDGET`].
    async fn resolve_addresses(&self) {
        {
            let mut state = self.state();
            if state.refreshing {
                return;
            }
            state.refreshing = true;
        }
        self.resolve_addresses_once().await;
        self.state().refreshing = false;
    }

    async fn resolve_addresses_once(&self) {
        let offline: Vec<String> = {
            let state = self.state();
            state
                .homes
                .iter()
                .flat_map(|home| &home.devices)
                .filter(|d| d.online == Some(false))
                .map(|d| d.id.clone())
                .collect()
        };
        for id in offline {
            self.cloud_online(&id).await;
        }
        let deadline = Instant::now() + RESOLVE_BUDGET;
        let mut addresses = tokio::time::timeout_at(deadline, self.inner.scanner.scan())
            .await
            .unwrap_or_default();

        let snapshot: Vec<SmartLifeDevice> = self
            .state()
            .homes
            .iter()
            .flat_map(|home| home.devices.clone())
            .collect();
        let mut missing: Vec<SmartLifeDevice> = snapshot
            .iter()
            .filter(|device| {
                !device.local_key.is_empty()
                    && device.online != Some(false)
                    && self.can_try_lan(&device.id)
                    && !addresses.get(&device.id).is_some_and(|found| is_lan_ip(&found.ip))
                    && !device.ip.as_deref().is_some_and(is_lan_ip)
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            let candidates = tokio::time::timeout_at(deadline, self.inner.scanner.probe(deadline))
                .await
                .unwrap_or_default();
            'candidates: for ip in candidates {
                for device in missing.clone() {
                    if Instant::now() >= deadline {
                        break 'candidates;
                    }
                    let known = known_version(device.version.as_deref());
                    let working = self.state().working_versions.get(&device.id).copied();
                    let order: Vec<Version> = match working {
                        Some(version) => vec![version],
                        None => std::iter::once(known)
                            .chain(Version::ALL.into_iter().filter(|v| *v != known))
                            .collect(),
                    };
                    for version in order {
                        if Instant::now() >= deadline {
                            break;
                        }
                        let attempt = LanDevice {
                            id: device.id.clone(),
                            ip: ip.clone(),
                            local_key: device.local_key.clone(),
                            version,
                        };
                        // Another device, or another protocol version, simply does not answer.
                        let Ok(Ok(dps)) = tokio::time::timeout_at(deadline, self.lan_request(&attempt, None)).await
                        else {
                            continue;
                        };
                        if !dps.values().any(Value::is_boolean) {
                            continue;
                        }
                        self.succeeded_lan(&device.id, version);
                        addresses.insert(
                            device.id.clone(),
                            LanAddress {
                                id: device.id.clone(),
                                ip: ip.clone(),
                                version: Some(version),
                            },
                        );
                        missing.retain(|other| other.id != device.id);
                        break;
                    }
                }
                if missing.is_empty() {
                    break;
                }
            }
        }

        let mut changed = false;
        self.state().devices.clear();
        for device in snapshot {
            let lan = addresses.get(&device.id).filter(|found| is_lan_ip(&found.ip));
            let ip = lan
                .map(|found| found.ip.clone())
                .or_else(|| device.ip.clone().filter(|ip| is_lan_ip(ip)));
            let working = self.state().working_versions.get(&device.id).copied();
            let version = working
                .or(lan.and_then(|found| found.version))
                .map(|version| version.as_str().to_string())
                .or_else(|| device.version.clone());
            changed |= device.ip != ip || device.version != version;
            if let Some(stored) = self.state().device_mut(&device.id) {
                stored.ip = ip.clone();
                stored.version = version.clone();
            }
            (self.inner.log)(&format!(
                "Tuya id={} LAN {}",
                device.id,
                ip.as_deref().unwrap_or("not found on LAN")
            ));
            let Some(ip) = ip.filter(|_| !device.local_key.is_empty()) else {
                continue;
            };
            let entry = LanDevice {
                id: device.id.clone(),
                ip,
                local_key: device.local_key.clone(),
                version: known_version(version.as_deref()),
            };
            self.state().devices.insert(
                device.id.clone(),
                LanEntry {
                    device: entry.clone(),
                    category: device.category.clone(),
                },
            );
            if device.online != Some(false) && self.can_try_lan(&device.id) && Instant::now() < deadline {
                let _ = tokio::time::timeout_at(deadline, self.populate_channels(&device, &entry)).await;
            }
        }
        if changed {
            self.notify_addresses();
        }
    }

    /// A switch reports one boolean per gang; names missing from the cloud get a numbered one.
    async fn populate_channels(&self, device: &SmartLifeDevice, entry: &LanDevice) {
        if device.category == "dj" {
            return;
        }
        // On failure the device stays listed and reads report it offline.
        let Ok(dps) = self.request_with_fallback(entry, None).await else {
            return;
        };
        let mut names: BTreeMap<u32, String> = device
            .channels
            .iter()
            .flatten()
            .map(|channel| (channel.dp, channel.name.clone()))
            .collect();
        let mut dp = 1;
        while dps.get(&dp.to_string()).is_some_and(Value::is_boolean) {
            names.entry(dp).or_insert_with(|| format!("{} {dp}", device.name));
            dp += 1;
        }
        if !names.is_empty() {
            if let Some(stored) = self.state().device_mut(&device.id) {
                stored.channels = Some(names.into_iter().map(|(dp, name)| Channel { dp, name }).collect());
            }
        }
    }

    fn to_state(category: &str, dps: &Dps, dp: u32, map: Option<&DpMap>) -> LightState {
        let legacy = base_map(false);
        let map = map.unwrap_or(&legacy);
        let switch = if category == "dj" {
            point(map, &["switch_led"]).map_or(dp, |found| found.1)
        } else {
            dp
        };
        let Some(on) = dps.get(&switch.to_string()).and_then(Value::as_bool) else {
            return LightState::unknown();
        };
        let mut state = LightState::lit(on);
        if category == "dj" {
            let number = |found: Option<(&str, u32)>| {
                found.and_then(|(code, dp)| {
                    dps.get(&dp.to_string())
                        .and_then(Value::as_f64)
                        .map(|value| scale(value, code, false))
                })
            };
            state.brightness = number(point(map, &["bright_value_v2", "bright_value"]));
            state.temperature = number(point(map, &["temp_value_v2", "temp_value"]));
            if let Some(hsv) = Self::lan_color(dps, map) {
                state.color = hsv.tint();
                if Self::lan_shows_color(dps, map) {
                    state.brightness = Some(hsv.brightness());
                } else if Self::lan_mode(dps, map) == Some("white") {
                    state.color = state.temperature.map(white_color).or(state.color);
                }
            }
        }
        state
    }

    fn lan_color(dps: &Dps, map: &DpMap) -> Option<Hsv> {
        point(map, &["colour_data_v2", "colour_data"])
            .and_then(|(_, dp)| dps.get(&dp.to_string()).and_then(Value::as_str))
            .and_then(Hsv::from_dp)
    }

    fn lan_mode<'a>(dps: &'a Dps, map: &DpMap) -> Option<&'a str> {
        point(map, &["work_mode"]).and_then(|(_, dp)| dps.get(&dp.to_string()).and_then(Value::as_str))
    }

    fn lan_shows_color(dps: &Dps, map: &DpMap) -> bool {
        Self::lan_mode(dps, map) == Some("colour")
    }

    /// Remembers what a status read said about the bulb showing a colour.
    /// `seen` is [`Self::changes`] from before the read: one that a change overtook is ignored.
    fn note_color(&self, id: &str, color: Option<Hsv>, seen: u64) {
        let mut state = self.state();
        if state.changes.get(id).copied().unwrap_or(0) != seen {
            return;
        }
        match color {
            Some(color) => state.colors.insert(id.to_string(), color),
            None => state.colors.remove(id),
        };
    }

    fn changes(&self, id: &str) -> u64 {
        self.state().changes.get(id).copied().unwrap_or(0)
    }

    /// The colour to send for `patch`, or `None` when it concerns the white light. A new colour
    /// keeps the brightness and a new brightness keeps the colour. The plan is remembered at
    /// once, so that a second command on its heels builds on it.
    fn plan_color(&self, key: &str, id: &str, patch: &LightPatch) -> Result<Option<Hsv>> {
        let mut state = self.state();
        *state.changes.entry(id.to_string()).or_insert(0) += 1;
        let brightness = patch
            .brightness
            .or_else(|| state.colors.get(id).map(|shown| shown.brightness()))
            .or_else(|| state.last_states.get(key).and_then(|last| last.brightness));
        let planned = if let Some(color) = &patch.color {
            let hsv = Hsv::parse(color).ok_or_else(|| CloudError::message("Color must be #RRGGBB"))?;
            Some(brightness.map_or(hsv, |brightness| hsv.at_brightness(brightness)))
        } else if patch.temperature.is_some() {
            state.colors.remove(id);
            None
        } else {
            patch
                .brightness
                .and_then(|brightness| state.colors.get(id).map(|color| color.at_brightness(brightness)))
        };
        if let Some(color) = planned {
            state.colors.insert(id.to_string(), color);
        }
        if let (Some(brightness), Some(last)) = (patch.brightness, state.last_states.get_mut(key)) {
            last.brightness = Some(brightness);
        }
        Ok(planned)
    }

    /// Turns an offered white into its temperature when the bulb has a white light (`can_white`).
    /// A bulb leaving a colour takes the brightness of that colour along.
    fn plan(&self, key: &str, id: &str, patch: &LightPatch, can_white: bool) -> Result<Plan> {
        let offered = patch.color.as_deref().and_then(white_temperature).filter(|_| can_white);
        let mut patch = patch.clone();
        if offered.is_some() {
            patch.color = None;
            patch.temperature = offered;
        }
        let leaving = {
            let state = self.state();
            state
                .colors
                .get(id)
                .filter(|_| patch.color.is_none())
                .map(|shown| shown.brightness())
        };
        let white = offered.is_some() || (patch.temperature.is_some() && leaving.is_some());
        if white {
            patch.brightness = patch.brightness.or(leaving);
        }
        let color = self.plan_color(key, id, &patch)?;
        Ok(Plan { patch, color, white })
    }

    /// Whether `state`, just read, shows what was planned, in the planned kind of light.
    fn shows_plan(&self, id: &str, state: &LightState, plan: &Plan) -> bool {
        confirms(state, &plan.patch) && !(plan.white && self.state().colors.contains_key(id))
    }

    /// Current state of a light (`device` or `device::channel`).
    pub async fn get_state(&self, id: &str) -> LightState {
        let (device_id, dp) = channel(id);
        let seen = self.changes(device_id);
        let entry = self.state().devices.get(device_id).cloned();
        if let Some(entry) = &entry {
            if self.cloud_online(device_id).await == Some(false) {
                return LightState::no_power();
            }
            if !self.lan_first(device_id) {
                self.retry_lan_in_background(&entry.device);
            } else if let Ok(dps) = self.request_with_fallback(&entry.device, None).await {
                let map = {
                    let mut state = self.state();
                    let map = state
                        .device(device_id)
                        .filter(|device| device.category == "dj")
                        .map(|device| light_map(device, Some(&dps)));
                    if let Some(map) = &map {
                        state.observed_maps.insert(device_id.to_string(), map.clone());
                    }
                    map
                };
                if let Some(map) = &map {
                    let color = Self::lan_color(&dps, map).filter(|_| Self::lan_shows_color(&dps, map));
                    self.note_color(device_id, color, seen);
                }
                let result = Self::to_state(&entry.category, &dps, dp, map.as_ref());
                if result.online {
                    self.state().last_states.insert(id.to_string(), result.clone());
                }
                return result;
            }
        }
        self.cloud_state(device_id, dp).await
    }

    async fn cloud_state(&self, id: &str, dp: u32) -> LightState {
        let (session, device, lan) = {
            let state = self.state();
            (
                state.session.clone(),
                state.device(id).cloned(),
                state.devices.get(id).map(|entry| entry.device.clone()),
            )
        };
        let Some(session) = session else {
            self.log_failure(id, lan.as_ref(), "no-session");
            return LightState::unknown();
        };
        let Some(device) = device else {
            return LightState::unknown();
        };
        let key = light_id(id, dp);
        let seen = self.changes(id);
        let status = match self.inner.cloud.device_status(&session, id).await {
            Ok(status) => status,
            Err(error) => {
                self.log_failure(&format!("{id} step=cloud-read"), lan.as_ref(), &error.to_string());
                if error.is_device_offline() {
                    self.note_online(id, Some(false));
                    return LightState::no_power();
                }
                if self.state().offline_ids.contains(id) || self.inner.cloud.device_online(id) == Some(false) {
                    return LightState::no_power();
                }
                if error == CloudError::RateLimited || self.inner.cloud.is_rate_limited() {
                    let cached = self.state().last_states.get(&key).cloned().unwrap_or_default();
                    return LightState { stale: true, ..cached };
                }
                return LightState::unknown();
            }
        };
        let online = self.inner.cloud.device_online(id);
        self.note_online(id, online);
        if online == Some(false) || self.state().offline_ids.contains(id) {
            return LightState::no_power();
        }
        let switch = if device.category == "dj" {
            nullish(&status, "switch_led", "switch_1")
        } else {
            nullish(&status, &format!("switch_{dp}"), "switch")
        };
        let Some(on) = switch.and_then(Value::as_bool) else {
            return LightState::unknown();
        };
        let mut state = LightState {
            via_cloud: true,
            ..LightState::lit(on)
        };
        let scaled = |modern: &str, legacy: &str| {
            let code = if status.contains_key(modern) { modern } else { legacy };
            nullish(&status, modern, legacy)
                .and_then(Value::as_f64)
                .map(|value| scale(value, code, false))
        };
        state.brightness = scaled("bright_value_v2", "bright_value");
        state.temperature = scaled("temp_value_v2", "temp_value");
        let colour = nullish(&status, "colour_data_v2", "colour_data").map(|value| match value {
            // The cloud sends the colour as JSON text; a broken one is ignored.
            Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
            other => other.clone(),
        });
        let mut shown_color = None;
        if let Some(Value::Object(hsv)) = colour {
            let part = |name: &str| hsv.get(name).and_then(Value::as_f64);
            if let (Some(h), Some(s), Some(v)) = (part("h"), part("s"), part("v")) {
                let factor = if status.contains_key("colour_data_v2") {
                    1.0
                } else {
                    1000.0 / 255.0
                };
                let color = Hsv {
                    h: js_round(h),
                    s: js_round(s * factor),
                    v: js_round(v * factor),
                };
                state.color = color.tint();
                match status.get("work_mode").and_then(Value::as_str) {
                    Some("colour") => {
                        state.brightness = Some(color.brightness());
                        shown_color = Some(color);
                    }
                    Some("white") => state.color = state.temperature.map(white_color).or(state.color),
                    _ => {}
                }
            }
        }
        self.note_color(id, shown_color, seen);
        self.state().last_states.insert(key, state.clone());
        state
    }

    /// The cloud commands for `patch`, limited to what the device says it supports.
    fn cloud_commands(device: &SmartLifeDevice, dp: u32, Plan { patch, color, white }: &Plan) -> Result<Vec<Command>> {
        let supported: HashSet<&str> = device.cloud_codes.iter().flatten().map(String::as_str).collect();
        let choose = |codes: &[String]| -> Result<String> {
            if let Some(found) = codes.iter().find(|code| supported.contains(code.as_str())) {
                return Ok(found.clone());
            }
            if !supported.is_empty() {
                return Err(CloudError::message(format!(
                    "Smart Life function unavailable: {}",
                    codes.join("/")
                )));
            }
            Ok(codes[0].clone())
        };
        let pair = |a: &str, b: &str| [a.to_string(), b.to_string()];
        let mut commands = Vec::new();
        if let Some(on) = patch.on {
            let code = if device.category == "dj" {
                choose(&pair("switch_led", "switch_1"))?
            } else {
                choose(&[format!("switch_{dp}"), "switch".to_string()])?
            };
            commands.push(Command { code, value: json!(on) });
        }
        let has_mode = supported.is_empty() || supported.contains("work_mode");
        if *white && has_mode {
            commands.push(Command {
                code: "work_mode".into(),
                value: json!("white"),
            });
        }
        if let Some(brightness) = patch.brightness.filter(|_| color.is_none()) {
            let code = choose(&pair("bright_value_v2", "bright_value"))?;
            let value = scale(brightness as f64, &code, true);
            commands.push(Command {
                code,
                value: json!(value),
            });
        }
        if let Some(temperature) = patch.temperature {
            let code = choose(&pair("temp_value_v2", "temp_value"))?;
            let value = scale(temperature as f64, &code, true);
            commands.push(Command {
                code,
                value: json!(value),
            });
        }
        if let Some(color) = color {
            let code = choose(&pair("colour_data_v2", "colour_data"))?;
            let factor = if code == "colour_data_v2" { 1.0 } else { 255.0 / 1000.0 };
            if has_mode {
                commands.push(Command {
                    code: "work_mode".into(),
                    value: json!("colour"),
                });
            }
            let narrow = |part: i64| js_round(part as f64 * factor);
            let (h, s, v) = (color.h, narrow(color.s), narrow(color.v));
            commands.push(Command {
                code,
                value: Value::String(format!(r#"{{"h":{h},"s":{s},"v":{v}}}"#)),
            });
        }
        Ok(commands)
    }

    /// Changes a light and returns the state a later read confirmed.
    ///
    /// `online: false` means the change could not be made or verified; `unconfirmed: true` means
    /// the cloud accepted it but its status had not caught up. Errors are requests the device
    /// cannot honour (a switch asked for brightness) and the cloud's rate limit.
    pub async fn set_light(&self, id: &str, patch: &LightPatch) -> Result<LightState> {
        let off = LightPatch {
            on: Some(false),
            ..LightPatch::default()
        };
        let patch = if patch.on == Some(false) { &off } else { patch };
        let (device_id, dp) = channel(id);
        let (entry, cloud_device) = {
            let state = self.state();
            (state.devices.get(device_id).cloned(), state.device(device_id).cloned())
        };
        let Some(cloud_device) = cloud_device else {
            return Ok(LightState::unknown());
        };
        // A light the cloud last called online, and that goes through the cloud anyway, is commanded
        // at once: the answer to the command says whether it is still there.
        let straight_to_cloud = !(entry.is_some() && self.lan_first(device_id))
            && self.inner.cloud.device_online(device_id) == Some(true)
            && !self.state().offline_ids.contains(device_id);
        if !straight_to_cloud && self.cloud_online(device_id).await == Some(false) {
            return Ok(LightState::no_power());
        }
        let light = cloud_device.category == "dj";
        if !LIGHT_CATEGORIES.contains(&cloud_device.category.as_str()) {
            return Err(CloudError::message("Unsupported Tuya light category"));
        }
        let observed = self.state().observed_maps.get(device_id).cloned();
        let mut map = observed.clone().unwrap_or_else(|| light_map(&cloud_device, None));
        if let Some(entry) = &entry {
            if self.lan_first(device_id) && light && cloud_device.dp_map.is_none() && observed.is_none() {
                // Ask the bulb which family of data points it speaks before writing to it.
                if let Ok(current) = self.request_with_fallback(&entry.device, None).await {
                    map = light_map(&cloud_device, Some(&current));
                    self.state().observed_maps.insert(device_id.to_string(), map.clone());
                }
            }
        }
        let mut dps = Dps::new();
        if let Some(on) = patch.on {
            let switch = if light {
                point(&map, &["switch_led"]).map_or(dp, |found| found.1)
            } else {
                dp
            };
            dps.insert(switch.to_string(), json!(on));
        }
        let unsupported = |what: &str| CloudError::message(format!("{what} unsupported by switch"));
        let unavailable = |what: &str| CloudError::message(format!("{what} DP unavailable"));
        if !light && patch.brightness.is_some() {
            return Err(unsupported("Brightness"));
        }
        if !light && patch.color.is_some() {
            return Err(unsupported("Color"));
        }
        let codes = cloud_device.cloud_codes.as_deref().unwrap_or_default();
        let has = |names: &[&str]| {
            point(&map, names).is_some()
                && (codes.is_empty() || names.iter().any(|name| codes.iter().any(|code| code == name)))
        };
        let can_white = light && has(&["temp_value_v2", "temp_value"]) && has(&["bright_value_v2", "bright_value"]);
        let plan = self.plan(&light_id(device_id, dp), device_id, patch, can_white)?;
        let (patch, color) = (&plan.patch, plan.color);
        if let Some((_, mode)) = point(&map, &["work_mode"]).filter(|_| plan.white) {
            dps.insert(mode.to_string(), json!("white"));
        }
        if let Some(brightness) = patch.brightness.filter(|_| color.is_none()) {
            let (code, target) =
                point(&map, &["bright_value_v2", "bright_value"]).ok_or_else(|| unavailable("Brightness"))?;
            dps.insert(target.to_string(), json!(scale(brightness as f64, code, true)));
        }
        if let Some(temperature) = patch.temperature {
            if !light {
                return Err(unsupported("Temperature"));
            }
            let (code, target) =
                point(&map, &["temp_value_v2", "temp_value"]).ok_or_else(|| unavailable("Temperature"))?;
            dps.insert(target.to_string(), json!(scale(temperature as f64, code, true)));
        }
        if let Some(color) = color {
            let (code, target) = point(&map, &["colour_data_v2", "colour_data"]).ok_or_else(|| unavailable("Color"))?;
            dps.insert(target.to_string(), json!(color.dp(code == "colour_data")));
            if let Some((_, mode)) = point(&map, &["work_mode"]) {
                dps.insert(mode.to_string(), json!("colour"));
            }
        }
        if dps.is_empty() {
            return Ok(self.get_state(id).await);
        }

        if let Some(entry) = entry.filter(|_| self.lan_first(device_id)) {
            // The version may have been corrected by a read since `entry` was copied.
            let device = self
                .state()
                .devices
                .get(device_id)
                .map_or(entry.device, |current| current.device.clone());
            let mut sent = self.lan_request(&device, Some(&dps)).await;
            if device.version == Version::V35 && sent == Err(LanError::Reset) {
                // A reset ends the negotiated 3.5 session; a new request negotiates a new one.
                sent = self.lan_request(&device, Some(&dps)).await;
            }
            let failure = match sent {
                Ok(_) => {
                    self.succeeded_lan(&device.id, device.version);
                    let state = self.get_state(id).await;
                    if self.shows_plan(device_id, &state, &plan) {
                        return Ok(state);
                    }
                    "LAN set was not confirmed by status".to_string()
                }
                Err(error) => error.to_string(),
            };
            self.failed_lan(device_id);
            self.log_failure(&format!("{device_id} step=lan-set"), Some(&device), &failure);
        }

        let lan = self.state().devices.get(device_id).map(|entry| entry.device.clone());
        let Some(session) = self.state().session.clone() else {
            self.log_failure(&format!("{device_id} step=cloud-set"), lan.as_ref(), "no-session");
            return Ok(LightState::unknown());
        };
        match self
            .set_through_cloud(&session, &cloud_device, (device_id, dp), &plan, lan.as_ref())
            .await
        {
            Ok(state) => Ok(state),
            Err(error) => {
                self.log_failure(&format!("{device_id} step=cloud-set"), lan.as_ref(), &error.to_string());
                if error.is_device_offline() {
                    self.note_online(device_id, Some(false));
                    return Ok(LightState::no_power());
                }
                if error == CloudError::RateLimited {
                    return Err(error);
                }
                Ok(LightState::unknown())
            }
        }
    }

    async fn set_through_cloud(
        &self,
        session: &SharedSession,
        device: &SmartLifeDevice,
        (id, dp): (&str, u32),
        plan: &Plan,
        lan: Option<&LanDevice>,
    ) -> Result<LightState> {
        let seen = self.changes(id);
        let (patch, color) = (&plan.patch, plan.color);
        let commands = Self::cloud_commands(device, dp, plan)?;
        if let Err(error) = self.inner.cloud.send_commands(session, id, &commands).await {
            if commands.len() < 2 || error.is_device_offline() {
                return Err(error);
            }
            // Some devices refuse a bundle but take the same commands one by one.
            self.log_failure(&format!("{id} step=cloud-bundle"), lan, &error.to_string());
            for command in &commands {
                self.inner
                    .cloud
                    .send_commands(session, id, std::slice::from_ref(command))
                    .await?;
            }
        }
        let mut state = self.cloud_state(id, dp).await;
        if !self.shows_plan(id, &state, plan) {
            tokio::time::sleep(CONFIRM_RETRY_DELAY).await;
            self.inner.cloud.invalidate_status(id);
            state = self.cloud_state(id, dp).await;
        }
        if self.shows_plan(id, &state, plan) {
            return Ok(state);
        }
        // Status could not be read at all: nothing is known, so nothing is claimed.
        if !state.online {
            return Ok(LightState::unknown());
        }
        // Keep what was sent, not the trailing reading, for the next change to build on.
        if color.is_some() || patch.temperature.is_some() || patch.brightness.is_some() {
            self.note_color(id, color, seen);
        }
        if let (Some(brightness), true) = (patch.brightness, self.changes(id) == seen) {
            if let Some(last) = self.state().last_states.get_mut(&light_id(id, dp)) {
                last.brightness = Some(brightness);
            }
        }
        // Status reads fine but still trails the accepted command: report what was asked, flagged.
        (self.inner.log)(&format!("Tuya id={id} step=cloud-confirm result=lag"));
        Ok(LightState {
            on: patch.on.unwrap_or(state.on),
            brightness: patch.brightness.or(state.brightness),
            temperature: patch.temperature.or(state.temperature),
            color: match patch.temperature.filter(|_| plan.white) {
                Some(temperature) => state.color.map(|_| white_color(temperature)),
                None => patch.color.clone().or(state.color),
            },
            online: true,
            via_cloud: true,
            unconfirmed: true,
            stale: state.stale,
            reason: state.reason,
        })
    }
}

#[cfg(test)]
mod tests;
