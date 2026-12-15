//! The house behind `window.api`. Port of `HomeController` in `src/main/home.ts`: rooms with live
//! state, first setup and discovery, room / name / group edits, and commands for lights, groups
//! and air conditioners.
//!
//! Error texts are the ones the renderer already shows. Nothing returned to the renderer or
//! written to the log or the inventory carries a key or a token.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::OnceCell;
use tokio::time::Instant;

use crate::groups::{apply_light_groups, suggest_light_groups, validate_light_groups};
use crate::house::{gang_default, matching_house_room, matching_room, normalized, room_name, HOUSE_ROOMS};
use crate::http::BoxFuture;
use crate::lg::{AcPatch, LgClient, LgError};
use crate::model::{AcState, AirConditioner, Light, LightGroup, LightPatch, LightState, Room, SetupStatus};
use crate::store::SetupStore;
use crate::tuya::cloud::{
    is_placeholder_channel, CloudError, SharedSession, SmartLifeCloud, SmartLifeHome, SmartLifeSession,
};
use crate::tuya::service::{confirms, TuyaService};

/// Right after LG said OFF, a read saying ON is probably stale.
/// A command that has not ended by then is reported as failed instead of hanging the popup.
const COMMAND_LIMIT: Duration = Duration::from_millis(45_000);
const STALE_WINDOW: Duration = Duration::from_millis(15_000);
/// Safety cap only: the confirmation loop releases the marker itself.
const PENDING_ON: Duration = Duration::from_millis(90_000);
/// A POWER ON command answers the renderer within this, confirmed or not.
const POWER_ON_DEADLINE: Duration = Duration::from_millis(6000);
const POWER_ON_POLL: Duration = Duration::from_millis(2000);
const CONFIRM_POLL: Duration = Duration::from_millis(3000);
const CONFIRM_ATTEMPTS: u32 = 8;
const NO_ROOM: &str = "Sem cômodo";
const LIGHT_CATEGORIES: [&str; 3] = ["dj", "kg", "cz"];
const AC_SILENT: &str = "Ar não respondeu. Tente novamente.";
const AC_IS_OFF: &str = "O ar está desligado. Ligue primeiro.";

type Result<T> = std::result::Result<T, String>;
type Names = BTreeMap<String, String>;

/// Where the setup is kept.
pub trait SetupStorage: Send + Sync {
    fn load(&self) -> Result<Option<Value>>;
    fn save(&self, setup: &Value) -> Result<()>;
}

impl SetupStorage for SetupStore {
    fn load(&self) -> Result<Option<Value>> {
        SetupStore::load(self).map_err(|error| error.to_string())
    }

    fn save(&self, setup: &Value) -> Result<()> {
        SetupStore::save(self, setup).map_err(|error| error.to_string())
    }
}

/// The lights of the house.
pub trait Lights: Send + Sync {
    fn discover(&self, session: SharedSession) -> BoxFuture<'_, std::result::Result<Vec<SmartLifeHome>, CloudError>>;
    fn restore(&self, homes: Vec<SmartLifeHome>, session: Option<SharedSession>) -> BoxFuture<'_, ()>;
    fn get_state<'a>(&'a self, id: &'a str) -> BoxFuture<'a, LightState>;
    fn set_light<'a>(
        &'a self,
        id: &'a str,
        patch: &'a LightPatch,
    ) -> BoxFuture<'a, std::result::Result<LightState, CloudError>>;
    fn has_lan(&self, id: &str) -> bool;
}

impl Lights for TuyaService {
    fn discover(&self, session: SharedSession) -> BoxFuture<'_, std::result::Result<Vec<SmartLifeHome>, CloudError>> {
        Box::pin(TuyaService::discover(self, session))
    }

    fn restore(&self, homes: Vec<SmartLifeHome>, session: Option<SharedSession>) -> BoxFuture<'_, ()> {
        Box::pin(TuyaService::restore(self, homes, session))
    }

    fn get_state<'a>(&'a self, id: &'a str) -> BoxFuture<'a, LightState> {
        Box::pin(TuyaService::get_state(self, id))
    }

    fn set_light<'a>(
        &'a self,
        id: &'a str,
        patch: &'a LightPatch,
    ) -> BoxFuture<'a, std::result::Result<LightState, CloudError>> {
        Box::pin(TuyaService::set_light(self, id, patch))
    }

    fn has_lan(&self, id: &str) -> bool {
        TuyaService::has_lan(self, id)
    }
}

/// Smart Life QR login.
pub trait Login: Send + Sync {
    /// Token and the text to show as a QR code.
    fn start_login<'a>(
        &'a self,
        user_code: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(String, String), CloudError>>;
    fn poll_login<'a>(
        &'a self,
        token: &'a str,
        user_code: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<SmartLifeSession>, CloudError>>;
}

impl Login for SmartLifeCloud {
    fn start_login<'a>(
        &'a self,
        user_code: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(String, String), CloudError>> {
        Box::pin(SmartLifeCloud::start_login(self, user_code))
    }

    fn poll_login<'a>(
        &'a self,
        token: &'a str,
        user_code: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<SmartLifeSession>, CloudError>> {
        Box::pin(SmartLifeCloud::poll_login(self, token, user_code))
    }
}

/// The air conditioners.
pub trait Climate: Send + Sync {
    fn list_acs(&self) -> BoxFuture<'_, std::result::Result<Vec<AirConditioner>, LgError>>;
    fn ac_state<'a>(&'a self, id: &'a str) -> BoxFuture<'a, std::result::Result<AcState, LgError>>;
    fn set_ac<'a>(&'a self, id: &'a str, patch: &'a AcPatch) -> BoxFuture<'a, std::result::Result<(), LgError>>;
}

impl Climate for LgClient {
    fn list_acs(&self) -> BoxFuture<'_, std::result::Result<Vec<AirConditioner>, LgError>> {
        Box::pin(LgClient::list_acs(self))
    }

    fn ac_state<'a>(&'a self, id: &'a str) -> BoxFuture<'a, std::result::Result<AcState, LgError>> {
        Box::pin(LgClient::ac_state(self, id))
    }

    fn set_ac<'a>(&'a self, id: &'a str, patch: &'a AcPatch) -> BoxFuture<'a, std::result::Result<(), LgError>> {
        Box::pin(LgClient::set_ac(self, id, patch))
    }
}

/// Values of the `.env` file, used only when the saved setup does not have them.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    pub lg_pat: Option<String>,
    pub lg_country: Option<String>,
    pub smart_life_user_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedAc {
    pub id: String,
    pub name: String,
}

/// What a group was last asked to be; re-applied to members that drift.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GroupTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<i64>,
}

/// The setup as stored. Field names are the ones the Electron build wrote.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedSetup {
    pub homes: Vec<SmartLifeHome>,
    pub acs: Vec<SavedAc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_room_ids: Option<Names>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_room_ids: Option<Names>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_names: Option<Names>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_groups: Option<Vec<LightGroup>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_last_state: Option<BTreeMap<String, GroupTarget>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_guard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lg_pat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lg_country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_life_user_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_life_session: Option<SmartLifeSession>,
    /// Anything a newer or older version wrote that this one does not know.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Answer to an air conditioner command.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AcOutcome {
    pub ok: bool,
    pub state: AcState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Command {
    Light {
        id: String,
        patch: LightPatch,
    },
    Ac {
        id: String,
        kind: &'static str,
        patch: AcPatch,
    },
}

/// Checks a command from the renderer and turns it into a typed one.
fn parse_command(value: &Value) -> Option<Command> {
    let object = value.as_object()?;
    let id = object
        .get("deviceId")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?
        .to_string();
    let flag = |name: &str| object.get(name).and_then(Value::as_bool);
    let integer = |name: &str, min: i64, max: i64| {
        let number = object.get(name)?.as_f64()?;
        (number.fract() == 0.0 && number >= min as f64 && number <= max as f64).then_some(number as i64)
    };
    let one_of = |name: &str, allowed: &[&str]| {
        object
            .get(name)?
            .as_str()
            .filter(|text| allowed.contains(text))
            .map(str::to_string)
    };
    let light = |patch: LightPatch| Some(Command::Light { id: id.clone(), patch });
    let ac = |kind: &'static str, patch: AcPatch| {
        Some(Command::Ac {
            id: id.clone(),
            kind,
            patch,
        })
    };
    match object.get("kind")?.as_str()? {
        "light.power" => light(LightPatch {
            on: Some(flag("on")?),
            ..Default::default()
        }),
        "light.brightness" => light(LightPatch {
            brightness: Some(integer("brightness", 1, 100)?),
            ..Default::default()
        }),
        "light.temperature" => light(LightPatch {
            temperature: Some(integer("temperature", 0, 100)?),
            ..Default::default()
        }),
        "light.color" => {
            let color = object.get("color")?.as_str()?;
            let hex = color
                .strip_prefix('#')
                .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
            light(LightPatch {
                color: Some(format!("#{hex}")),
                ..Default::default()
            })
        }
        "ac.power" => ac(
            "ac.power",
            AcPatch {
                on: Some(flag("on")?),
                ..Default::default()
            },
        ),
        "ac.temperature" => ac(
            "ac.temperature",
            AcPatch {
                target_temperature: Some(integer("temperature", 16, 30)? as f64),
                ..Default::default()
            },
        ),
        "ac.mode" => ac(
            "ac.mode",
            AcPatch {
                mode: Some(one_of("mode", &["Resfriar", "Seco", "Ventilar", "Auto"])?),
                ..Default::default()
            },
        ),
        "ac.fan" => ac(
            "ac.fan",
            AcPatch {
                fan: Some(one_of("fan", &["Auto", "Baixa", "Média", "Alta"])?),
                ..Default::default()
            },
        ),
        "ac.turbo" => ac(
            "ac.turbo",
            AcPatch {
                turbo: Some(flag("on")?),
                ..Default::default()
            },
        ),
        _ => None,
    }
}

fn is_light(category: &str) -> bool {
    LIGHT_CATEGORIES.contains(&category)
}

fn has_text(value: Option<&String>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

/// Rooms the devices of `home` may be matched to: the house's own plus the ones Smart Life names.
fn available_rooms(home: &SmartLifeHome) -> Vec<String> {
    HOUSE_ROOMS
        .iter()
        .map(|room| room.to_string())
        .chain(
            home.devices
                .iter()
                .filter(|device| has_text(device.room_name.as_ref()))
                .map(|device| room_name(device.room_name.as_deref().unwrap_or(""))),
        )
        .collect()
}

fn device_room(name: &str, smart_life_room: Option<&String>, home: &SmartLifeHome) -> String {
    match smart_life_room.filter(|room| !room.trim().is_empty()) {
        Some(room) => room_name(room),
        None => matching_room(name, &available_rooms(home)).unwrap_or_else(|| NO_ROOM.to_string()),
    }
}

fn device_room_id(home: &SmartLifeHome, room: &str, room_id: Option<&String>) -> String {
    let known = |id: &&String| !id.is_empty();
    let matching = home.devices.iter().find(|device| {
        device.room_id.as_ref().is_some_and(|id| !id.is_empty())
            && device
                .room_name
                .as_ref()
                .is_some_and(|name| !name.is_empty() && normalized(&room_name(name)) == normalized(room))
    });
    let id = room_id
        .filter(known)
        .or_else(|| matching.and_then(|device| device.room_id.as_ref()))
        .map_or(room, String::as_str);
    format!("{}:{id}", home.id)
}

/// The data points a device shows as lights: `(light id, data point, name)`.
fn device_lights(device: &crate::tuya::cloud::SmartLifeDevice) -> Vec<(String, u32, String)> {
    if device.category == "dj" {
        return vec![(device.id.clone(), 1, device.name.clone())];
    }
    match device.channels.as_ref().filter(|channels| !channels.is_empty()) {
        None => vec![(device.id.clone(), 1, device.name.clone())],
        Some(channels) => channels
            .iter()
            .map(|channel| {
                let id = if channel.dp == 1 {
                    device.id.clone()
                } else {
                    format!("{}::{}", device.id, channel.dp)
                };
                let name = if is_placeholder_channel(&channel.name) {
                    format!("{} {}", device.name, channel.dp)
                } else {
                    channel.name.clone()
                };
                (id, channel.dp, name)
            })
            .collect(),
    }
}

#[derive(Default)]
struct RoomOptions<'a> {
    ac_room_ids: Option<&'a Names>,
    light_room_ids: Option<&'a Names>,
    light_names: Option<&'a Names>,
    include_empty: bool,
}

impl<'a> RoomOptions<'a> {
    fn of(setup: &'a SavedSetup) -> Self {
        Self {
            ac_room_ids: setup.ac_room_ids.as_ref(),
            light_room_ids: setup.light_room_ids.as_ref(),
            light_names: setup.light_names.as_ref(),
            include_empty: false,
        }
    }

    fn with_empty(mut self) -> Self {
        self.include_empty = true;
        self
    }
}

/// Rooms in display order with their lights and air conditioners, every state "not read yet".
fn room_list(homes: &[SmartLifeHome], acs: &[SavedAc], options: &RoomOptions) -> Vec<Room> {
    let mut rooms: Vec<Room> = Vec::new();
    let ensure = |rooms: &mut Vec<Room>, id: String, name: &str| {
        if !rooms.iter().any(|room| room.id == id) {
            rooms.push(Room {
                id,
                name: name.to_string(),
                lights: Vec::new(),
                acs: Vec::new(),
            });
        }
    };
    let lookup = |map: Option<&Names>, key: &str| {
        map.and_then(|map| map.get(key))
            .filter(|value| !value.is_empty())
            .cloned()
    };
    let usable =
        |device: &&crate::tuya::cloud::SmartLifeDevice| is_light(&device.category) && !device.local_key.is_empty();

    for home in homes {
        for device in home.devices.iter().filter(usable) {
            let name = device_room(&device.name, device.room_name.as_ref(), home);
            ensure(&mut rooms, device_room_id(home, &name, device.room_id.as_ref()), &name);
        }
    }
    // Rooms that only exist because a switch gang belongs there.
    for home in homes {
        for device in &home.devices {
            let points: Vec<u32> = if device.category == "dj" {
                vec![1]
            } else {
                device.channels.iter().flatten().map(|channel| channel.dp).collect()
            };
            for dp in points {
                let Some(name) = gang_default(&device.name, dp, &device.category).and_then(|gang| gang.room) else {
                    continue;
                };
                let prefix = format!("{}:", home.id);
                if !rooms
                    .iter()
                    .any(|room| room.id.starts_with(&prefix) && normalized(&room.name) == normalized(name))
                {
                    ensure(&mut rooms, format!("{}:{name}", home.id), name);
                }
            }
        }
    }
    let ac_room = |ac: &SavedAc| matching_house_room(&ac.name).unwrap_or_else(|| NO_ROOM.to_string());
    for ac in acs {
        let name = ac_room(ac);
        if !rooms.iter().any(|room| normalized(&room.name) == normalized(&name)) {
            ensure(&mut rooms, format!("lg:{name}"), &name);
        }
    }
    for home in homes {
        for device in home.devices.iter().filter(usable) {
            let name = device_room(&device.name, device.room_name.as_ref(), home);
            let own = device_room_id(home, &name, device.room_id.as_ref());
            for (id, dp, light_name) in device_lights(device) {
                let fallback = gang_default(&device.name, dp, &device.category);
                let prefix = format!("{}:", home.id);
                let preferred = fallback.and_then(|gang| gang.room).and_then(|room| {
                    rooms
                        .iter()
                        .position(|item| item.id.starts_with(&prefix) && normalized(&item.name) == normalized(room))
                });
                let chosen = lookup(options.light_room_ids, &id)
                    .and_then(|room_id| rooms.iter().position(|room| room.id == room_id));
                let Some(target) = chosen
                    .or(preferred)
                    .or_else(|| rooms.iter().position(|room| room.id == own))
                else {
                    continue;
                };
                let name = lookup(options.light_names, &id)
                    .or_else(|| fallback.and_then(|gang| gang.name).map(str::to_string))
                    .unwrap_or(light_name);
                rooms[target].lights.push(Light {
                    id,
                    name,
                    switch_only: device.category != "dj",
                    member_ids: None,
                    partial_failure: None,
                    state: LightState::unknown(),
                });
            }
        }
    }
    for ac in acs {
        let name = ac_room(ac);
        let chosen =
            lookup(options.ac_room_ids, &ac.id).and_then(|room_id| rooms.iter().position(|room| room.id == room_id));
        let Some(target) = chosen.or_else(|| {
            rooms
                .iter()
                .position(|room| normalized(&room.name) == normalized(&name))
        }) else {
            continue;
        };
        rooms[target].acs.push(AirConditioner {
            id: ac.id.clone(),
            name: ac.name.clone(),
            state: AcState::offline(),
        });
    }
    rooms.retain(|room| options.include_empty || !room.lights.is_empty() || !room.acs.is_empty());
    rooms
}

/// Pins the house defaults (gang names, gang rooms, rooms guessed from names) into the setup so
/// they survive a later rename in Smart Life. Values the owner already chose are kept.
fn fill_house_defaults(setup: &mut SavedSetup) -> bool {
    let rooms = room_list(&setup.homes, &setup.acs, &RoomOptions::of(setup).with_empty());
    let locations: HashMap<&str, &str> = rooms
        .iter()
        .flat_map(|room| {
            room.lights
                .iter()
                .map(move |light| (light.id.as_str(), room.id.as_str()))
        })
        .collect();
    let mut room_ids = setup.light_room_ids.clone().unwrap_or_default();
    let mut names = setup.light_names.clone().unwrap_or_default();
    let mut changed = false;
    for home in &setup.homes {
        let known_rooms = available_rooms(home);
        for device in home
            .devices
            .iter()
            .filter(|device| is_light(&device.category) && !device.local_key.is_empty())
        {
            for (id, dp, _) in device_lights(device) {
                let Some(location) = locations.get(id.as_str()) else {
                    continue;
                };
                let gang = gang_default(&device.name, dp, &device.category);
                if let Some(name) = gang.and_then(|gang| gang.name) {
                    if !has_text(names.get(&id)) {
                        names.insert(id.clone(), name.to_string());
                        changed = true;
                    }
                }
                let guessed =
                    !has_text(device.room_name.as_ref()) && matching_room(&device.name, &known_rooms).is_some();
                if (gang.and_then(|gang| gang.room).is_some() || guessed) && !has_text(room_ids.get(&id)) {
                    room_ids.insert(id.clone(), location.to_string());
                    changed = true;
                }
            }
        }
    }
    if changed {
        setup.light_room_ids = Some(room_ids);
        setup.light_names = Some(names);
    }
    changed
}

fn target_patch(target: &GroupTarget) -> LightPatch {
    if target.on == Some(false) {
        return LightPatch {
            on: Some(false),
            ..Default::default()
        };
    }
    LightPatch {
        on: target.on,
        brightness: target.brightness,
        color: target.color.clone(),
        // A bulb shows a colour or a white temperature, never both (#89).
        temperature: target.temperature.filter(|_| target.color.is_none()),
    }
}

fn merge_target(target: &mut GroupTarget, patch: &LightPatch) {
    target.on = patch.on.or(target.on);
    target.brightness = patch.brightness.or(target.brightness);
    if patch.color.is_some() {
        target.color = patch.color.clone();
        target.temperature = None;
    } else if patch.temperature.is_some() {
        target.color = None;
        target.temperature = patch.temperature;
    }
}

fn string_map(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;
/// Builds the LG client for a token and a country; `None` when it cannot be built.
pub type ClimateFactory = Box<dyn Fn(&str, &str) -> Option<Arc<dyn Climate>> + Send + Sync>;

#[derive(Default)]
struct State {
    saved: Option<SavedSetup>,
    draft: Option<SavedSetup>,
    qr_token: Option<String>,
    login_user_code: Option<String>,
    session: Option<SharedSession>,
    /// True while the light service holds the homes of `saved` (not those of a discovery draft).
    lights_hold_saved: bool,
    group_failures: HashMap<String, Vec<String>>,
    /// Group id → commands still running. The sync guard leaves such a group alone (#89).
    group_commands: HashMap<String, usize>,
    /// AC id → when LG last said it is off (2304 or a confirmed OFF).
    authoritative_off: HashMap<String, Instant>,
    /// AC id → until when an optimistic ON is still being confirmed.
    pending_on: HashMap<String, Instant>,
    /// Per AC: a superseded background confirmation must not touch state.
    confirm_generation: HashMap<String, u64>,
}

struct Inner {
    store: Arc<dyn SetupStorage>,
    login: Arc<dyn Login>,
    lights: Arc<dyn Lights>,
    lg: Option<Arc<dyn Climate>>,
    lg_pat: Option<String>,
    lg_country: String,
    environment: Environment,
    log: Logger,
    /// Receives the text of the house inventory after every room read.
    inventory: Box<dyn Fn(String) + Send + Sync>,
    state: Mutex<State>,
    ready: OnceCell<()>,
}

#[derive(Clone)]
pub struct HomeController {
    inner: Arc<Inner>,
}

fn share(session: &SmartLifeSession) -> SharedSession {
    Arc::new(Mutex::new(session.clone()))
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

impl HomeController {
    /// Loads the saved setup. A setup that cannot be read is an error; none at all is first run.
    pub fn new(
        store: Arc<dyn SetupStorage>,
        login: Arc<dyn Login>,
        lights: Arc<dyn Lights>,
        climate: ClimateFactory,
        environment: Environment,
        log: Logger,
        inventory: Box<dyn Fn(String) + Send + Sync>,
    ) -> Result<Self> {
        let mut saved: Option<SavedSetup> = match store.load()? {
            Some(value) => Some(serde_json::from_value(value).map_err(|_| "Saved setup invalid".to_string())?),
            None => None,
        };
        if let Some(setup) = saved.as_mut() {
            if fill_house_defaults(setup) {
                store.save(&serde_json::to_value(&*setup).map_err(|_| "Saved setup invalid".to_string())?)?;
            }
        }
        let filled = |value: Option<&String>| value.filter(|text| !text.is_empty()).cloned();
        let lg_pat = filled(saved.as_ref().and_then(|setup| setup.lg_pat.as_ref()))
            .or_else(|| filled(environment.lg_pat.as_ref()));
        let lg_country = filled(saved.as_ref().and_then(|setup| setup.lg_country.as_ref()))
            .or_else(|| filled(environment.lg_country.as_ref()))
            .unwrap_or_else(|| "BR".to_string());
        let lg = lg_pat.as_deref().and_then(|pat| climate(pat, &lg_country));
        let session = saved
            .as_ref()
            .and_then(|setup| setup.smart_life_session.as_ref())
            .map(share);
        let state = State {
            saved,
            session,
            ..State::default()
        };
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                login,
                lights,
                lg,
                lg_pat,
                lg_country,
                environment,
                log,
                inventory,
                state: Mutex::new(state),
                ready: OnceCell::new(),
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap()
    }

    fn persist(&self, setup: &SavedSetup) -> Result<()> {
        self.inner
            .store
            .save(&serde_json::to_value(setup).map_err(|_| "Saved setup invalid".to_string())?)
    }

    /// Hands the saved homes to the light service, once. Reads and commands wait for it.
    pub async fn ready(&self) {
        self.inner
            .ready
            .get_or_init(|| async {
                let start = {
                    let mut state = self.state();
                    let homes = state.saved.as_ref().map(|setup| setup.homes.clone());
                    state.lights_hold_saved = homes.is_some();
                    homes.map(|homes| (homes, state.session.clone()))
                };
                if let Some((homes, session)) = start {
                    self.inner.lights.restore(homes, session).await;
                }
            })
            .await;
    }

    /// The light service found new addresses or protocol versions: keep them.
    pub fn addresses_changed(&self, homes: &[SmartLifeHome]) {
        let saved = {
            let mut state = self.state();
            if !state.lights_hold_saved {
                return;
            }
            let Some(setup) = state.saved.as_mut() else { return };
            setup.homes = homes.to_vec();
            setup.clone()
        };
        if let Err(error) = self.persist(&saved) {
            (self.inner.log)(&format!("Setup save after address change failed: {error}"));
        }
    }

    /// The cloud refreshed the session tokens: keep them.
    pub fn session_changed(&self) {
        let saved = {
            let mut state = self.state();
            let Some(current) = state.session.as_ref().map(|session| session.lock().unwrap().clone()) else {
                return;
            };
            let Some(setup) = state.saved.as_mut().filter(|setup| setup.smart_life_session.is_some()) else {
                return;
            };
            setup.smart_life_session = Some(current);
            setup.clone()
        };
        if let Err(error) = self.persist(&saved) {
            (self.inner.log)(&format!("Setup save after session refresh failed: {error}"));
        }
    }

    fn user_code(&self, saved: Option<&SavedSetup>) -> Option<String> {
        saved
            .and_then(|setup| setup.smart_life_user_code.clone())
            .filter(|code| !code.is_empty())
            .or_else(|| {
                self.inner
                    .environment
                    .smart_life_user_code
                    .clone()
                    .filter(|code| !code.is_empty())
            })
    }

    pub fn status(&self) -> SetupStatus {
        let state = self.state();
        let saved = state.saved.as_ref();
        SetupStatus {
            configured: saved.is_some(),
            lg_token_configured: self.inner.lg.is_some(),
            tuya_keys_configured: saved.is_some_and(|setup| {
                setup
                    .homes
                    .iter()
                    .any(|home| home.devices.iter().any(|device| !device.local_key.is_empty()))
            }),
            smart_life_user_code_configured: self.user_code(saved).is_some(),
            smart_life_connected: saved
                .and_then(|setup| setup.smart_life_session.as_ref())
                .is_some_and(|session| session.expires_at > unix_ms()),
            sync_guard: saved.and_then(|setup| setup.sync_guard) != Some(false),
        }
    }

    /// Starts the Smart Life QR login and returns the text to show as a QR code.
    pub async fn begin_login(&self, user_code: Option<&str>) -> Result<String> {
        let typed = user_code
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .map(str::to_string);
        let code = typed
            .or_else(|| self.user_code(self.state().saved.as_ref()))
            .ok_or("Smart Life user code required")?;
        let (token, qr) = self
            .inner
            .login
            .start_login(&code)
            .await
            .map_err(|error| error.to_string())?;
        let mut state = self.state();
        state.qr_token = Some(token);
        state.login_user_code = Some(code);
        state.session = None;
        Ok(qr)
    }

    /// Finishes a pending login, if any, and returns the session to use.
    async fn finish_login(&self) -> Result<Option<SmartLifeSession>> {
        let (token, code) = {
            let state = self.state();
            (state.qr_token.clone(), state.login_user_code.clone())
        };
        let token = token.ok_or("Leia o QR code primeiro")?;
        let code = code
            .or_else(|| self.user_code(self.state().saved.as_ref()))
            .unwrap_or_default();
        let session = self
            .inner
            .login
            .poll_login(&token, &code)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Some(session.ok_or("Aguardando leitura do QR code no Smart Life")?))
    }

    /// Reads homes, lights and air conditioners from both clouds into a draft, for the setup screen.
    pub async fn discover(&self) -> Result<Vec<Room>> {
        let lg = self.inner.lg.clone().ok_or("Token LG não configurado")?;
        let existing = self.state().session.clone();
        let session = match existing {
            Some(session) => session,
            None => {
                let fresh = self
                    .finish_login()
                    .await?
                    .map(|session| share(&session))
                    .ok_or("Leia o QR code primeiro")?;
                let mut state = self.state();
                state.session = Some(fresh.clone());
                state.qr_token = None;
                fresh
            }
        };
        self.ready().await;
        self.state().lights_hold_saved = false;
        let lights = self.inner.lights.clone();
        let found = {
            let session = session.clone();
            tokio::join!(async move { lights.discover(session).await }, lg.list_acs())
        };
        let homes = found.0.map_err(|error| error.to_string())?;
        let acs = found.1.map_err(|error| error.to_string())?;
        let mut state = self.state();
        let mut draft = state.saved.clone().unwrap_or_default();
        draft.homes = homes;
        draft.acs = acs
            .into_iter()
            .map(|ac| SavedAc {
                id: ac.id,
                name: ac.name,
            })
            .collect();
        draft.smart_life_session = Some(session.lock().unwrap().clone());
        draft.smart_life_user_code = state
            .login_user_code
            .clone()
            .or_else(|| draft.smart_life_user_code.take());
        fill_house_defaults(&mut draft);
        let rooms = room_list(&draft.homes, &draft.acs, &RoomOptions::of(&draft));
        state.draft = Some(draft);
        Ok(rooms)
    }

    /// Replaces a missing or expired Smart Life session after a new QR login, keeping everything else.
    pub async fn reconnect_smart_life(&self) -> Result<()> {
        if self.state().saved.is_none() || self.state().qr_token.is_none() {
            return Err("Leia o QR code primeiro".into());
        }
        let session = self.finish_login().await?.ok_or("Leia o QR code primeiro")?;
        self.ready().await;
        let (updated, shared) = {
            let mut state = self.state();
            let code = state.login_user_code.clone();
            let Some(setup) = state.saved.as_mut() else {
                return Err("Leia o QR code primeiro".into());
            };
            setup.smart_life_session = Some(session.clone());
            setup.smart_life_user_code = code.or_else(|| setup.smart_life_user_code.take());
            let updated = setup.clone();
            let shared = share(&session);
            state.session = Some(shared.clone());
            state.qr_token = None;
            state.lights_hold_saved = true;
            (updated, shared)
        };
        self.persist(&updated)?;
        self.inner.lights.restore(updated.homes, Some(shared)).await;
        Ok(())
    }

    /// Saves the discovery draft with the rooms chosen for lights and air conditioners.
    pub fn save(&self, assignments: &Value, groups: Option<&Value>) -> Result<()> {
        let mut state = self.state();
        let mut draft = state.draft.clone().ok_or("Busque dispositivos antes de salvar")?;
        let mapping = string_map(assignments).ok_or("Invalid room mapping")?;
        let plain = room_list(&draft.homes, &draft.acs, &RoomOptions::default());
        let rooms: HashSet<&str> = plain.iter().map(|room| room.id.as_str()).collect();
        let acs: HashSet<&str> = draft.acs.iter().map(|ac| ac.id.as_str()).collect();
        let lights: HashSet<&str> = plain
            .iter()
            .flat_map(|room| room.lights.iter().map(|light| light.id.as_str()))
            .collect();
        let mut ac_rooms = draft.ac_room_ids.clone().unwrap_or_default();
        let mut light_rooms = draft.light_room_ids.clone().unwrap_or_default();
        for (device, room) in mapping {
            let room = room
                .as_str()
                .filter(|room| rooms.contains(room))
                .ok_or("Invalid room mapping")?;
            if acs.contains(device.as_str()) {
                ac_rooms.insert(device.clone(), room.to_string());
            } else if lights.contains(device.as_str()) {
                light_rooms.insert(device.clone(), room.to_string());
            } else {
                return Err("Invalid room mapping".into());
            }
        }
        draft.ac_room_ids = Some(ac_rooms);
        draft.light_room_ids = Some(light_rooms);
        let options = RoomOptions {
            ac_room_ids: draft.ac_room_ids.as_ref(),
            light_room_ids: draft.light_room_ids.as_ref(),
            ..Default::default()
        };
        let assigned = room_list(&draft.homes, &draft.acs, &options);
        draft.light_groups = Some(match groups.filter(|value| !value.is_null()) {
            Some(value) => validate_light_groups(value, &assigned)?,
            None => suggest_light_groups(&assigned),
        });
        draft.group_last_state = Some(BTreeMap::new());
        draft.sync_guard = Some(true);
        draft.lg_pat = self.inner.lg_pat.clone();
        draft.lg_country = Some(self.inner.lg_country.clone());
        draft.smart_life_user_code = state
            .login_user_code
            .clone()
            .or_else(|| self.user_code(state.saved.as_ref()));
        draft.smart_life_session = state.session.as_ref().map(|session| session.lock().unwrap().clone());
        self.persist(&draft)?;
        state.saved = Some(draft);
        state.draft = None;
        state.lights_hold_saved = true;
        Ok(())
    }

    fn groups_of(setup: &SavedSetup, rooms: &[Room]) -> Vec<LightGroup> {
        setup
            .light_groups
            .clone()
            .unwrap_or_else(|| suggest_light_groups(rooms))
    }

    /// Runs one future per item, all at once, and returns the results in order.
    async fn all<T, I, F>(items: I) -> Vec<T>
    where
        T: Send + 'static,
        I: IntoIterator<Item = F>,
        F: std::future::Future<Output = T> + Send + 'static,
    {
        let mut tasks = tokio::task::JoinSet::new();
        let mut count = 0;
        for (index, future) in items.into_iter().enumerate() {
            tasks.spawn(async move { (index, future.await) });
            count += 1;
        }
        let mut results: Vec<Option<T>> = (0..count).map(|_| None).collect();
        while let Some(done) = tasks.join_next().await {
            if let Ok((index, value)) = done {
                results[index] = Some(value);
            }
        }
        results.into_iter().flatten().collect()
    }

    /// Every room with the current state of its lights, groups and air conditioners.
    pub async fn rooms(&self) -> Result<Vec<Room>> {
        let Some(saved) = self.state().saved.clone() else {
            return Ok(Vec::new());
        };
        self.ready().await;
        let mut rooms = room_list(&saved.homes, &saved.acs, &RoomOptions::of(&saved));
        let light_ids: Vec<String> = rooms
            .iter()
            .flat_map(|room| room.lights.iter().map(|light| light.id.clone()))
            .collect();
        let ac_ids: Vec<String> = rooms
            .iter()
            .flat_map(|room| room.acs.iter().map(|ac| ac.id.clone()))
            .collect();
        let lights = light_ids.iter().cloned().map(|id| {
            let service = self.inner.lights.clone();
            async move { service.get_state(&id).await }
        });
        let acs = ac_ids.iter().cloned().map(|id| {
            let controller = self.clone();
            async move { controller.ac_state(&id).await }
        });
        let (light_states, ac_states) = tokio::join!(Self::all(lights), Self::all(acs));
        let count = |test: fn(&LightState) -> bool| light_states.iter().filter(|state| test(state)).count();
        (self.inner.log)(&format!(
            "rooms lights={} online={} stale={} no_power={}",
            light_states.len(),
            count(|state| state.online),
            count(|state| state.stale),
            count(|state| state.reason.is_some()),
        ));
        let mut light_states: HashMap<String, LightState> = light_ids.into_iter().zip(light_states).collect();
        let mut ac_states: HashMap<String, Option<AcState>> = ac_ids.into_iter().zip(ac_states).collect();
        for room in &mut rooms {
            for light in &mut room.lights {
                light.state = light_states.remove(&light.id).unwrap_or_default();
            }
            for ac in &mut room.acs {
                if let Some(state) = ac_states.remove(&ac.id).flatten() {
                    ac.state = state;
                }
            }
        }
        let groups = Self::groups_of(&saved, &rooms);
        if saved.sync_guard != Some(false) {
            self.reapply_drift(&mut rooms, &groups, &saved).await;
        }
        let singles: Vec<Light> = rooms.iter().flat_map(|room| room.lights.clone()).collect();
        let failures = self.state().group_failures.clone();
        apply_light_groups(&mut rooms, &groups, &failures);
        (self.inner.inventory)(inventory_text(&rooms, &groups, &singles, &saved));
        Ok(rooms)
    }

    /// Sends `patch` to one member of a group: twice at most, a cloud "accepted" counts.
    async fn set_group_member(&self, id: &str, patch: &LightPatch) -> std::result::Result<LightState, String> {
        let mut last = String::from("unknown");
        for attempt in 1..=2 {
            match self.inner.lights.set_light(id, patch).await {
                Ok(state) if confirms(&state, patch) || state.unconfirmed => return Ok(state),
                Ok(state) if state.reason.is_some() => return Err("Sem energia".into()),
                Ok(_) => last = "offline after LAN and cloud control".into(),
                Err(error) => last = error.to_string(),
            }
            (self.inner.log)(&format!(
                "Group member id={id} attempt={attempt} failed: {}",
                self.redact(&last)
            ));
        }
        Err(last)
    }

    /// Removes every key and token of the saved setup from `text`.
    fn redact(&self, text: &str) -> String {
        let mut secrets: Vec<String> = Vec::new();
        {
            let state = self.state();
            if let Some(setup) = &state.saved {
                secrets.extend(setup.lg_pat.clone());
                if let Some(session) = &setup.smart_life_session {
                    secrets.push(session.access_token.clone());
                    secrets.push(session.refresh_token.clone());
                }
                secrets.extend(
                    setup
                        .homes
                        .iter()
                        .flat_map(|home| home.devices.iter().map(|device| device.local_key.clone())),
                );
            }
        }
        let mut safe = text.to_string();
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            safe = safe.replace(secret.as_str(), "[redacted]");
        }
        safe.replace(['\r', '\n'], " ")
    }

    /// Starts `patch` on all `members` together, the ones with a LAN address first in the list.
    async fn drive_members(
        &self,
        members: &[Light],
        patch: &LightPatch,
    ) -> Vec<std::result::Result<LightState, String>> {
        let work = members.iter().map(|member| {
            let (controller, id, patch) = (self.clone(), member.id.clone(), patch.clone());
            async move { controller.set_group_member(&id, &patch).await }
        });
        Self::all(work.collect::<Vec<_>>()).await
    }

    fn lan_first(&self, mut members: Vec<Light>) -> Vec<Light> {
        members.sort_by_key(|member| !self.inner.lights.has_lan(&member.id));
        members
    }

    /// Brings members that no longer match the group's last command back in line.
    async fn reapply_drift(&self, rooms: &mut [Room], groups: &[LightGroup], saved: &SavedSetup) {
        for group in groups {
            let Some(target) = saved
                .group_last_state
                .as_ref()
                .and_then(|targets| targets.get(&group.id))
            else {
                continue;
            };
            let patch = target_patch(target);
            let drifted: Vec<Light> = rooms
                .iter()
                .flat_map(|room| room.lights.iter())
                .filter(|light| group.member_ids.contains(&light.id))
                .filter(|light| {
                    light.state.online
                        && !light.state.stale
                        && !light.state.unconfirmed
                        && !confirms(&light.state, &patch)
                })
                .cloned()
                .collect();
            if drifted.is_empty() || !self.target_stands(&group.id, target) {
                if drifted.is_empty() {
                    self.state().group_failures.insert(group.id.clone(), Vec::new());
                }
                continue;
            }
            for light in &drifted {
                (self.inner.log)(&format!(
                    "group drift {} brightness={:?} color={:?} temperature={:?} reapplied={}",
                    light.name,
                    light.state.brightness,
                    light.state.color,
                    light.state.temperature,
                    serde_json::to_string(&patch).unwrap_or_default()
                ));
            }
            let drifted = self.lan_first(drifted);
            let results = self.drive_members(&drifted, &patch).await;
            let reached =
                |result: &std::result::Result<LightState, String>| result.as_ref().is_ok_and(|state| state.online);
            let failed: Vec<String> = drifted
                .iter()
                .zip(&results)
                .filter(|(_, result)| !reached(result))
                .map(|(light, _)| light.name.clone())
                .collect();
            self.state().group_failures.insert(group.id.clone(), failed);
            for (light, result) in drifted.iter().zip(results) {
                let Ok(state) = result
                    .map_err(drop)
                    .and_then(|state| if state.online { Ok(state) } else { Err(()) })
                else {
                    continue;
                };
                if let Some(shown) = rooms
                    .iter_mut()
                    .flat_map(|room| room.lights.iter_mut())
                    .find(|item| item.id == light.id)
                {
                    shown.state = state;
                }
            }
        }
    }

    pub fn set_sync_guard(&self, enabled: bool) -> Result<()> {
        let updated = {
            let mut state = self.state();
            let setup = state.saved.as_mut().ok_or("Invalid sync guard")?;
            setup.sync_guard = Some(enabled);
            setup.clone()
        };
        self.persist(&updated)
    }

    /// Rooms (empty ones included) and groups, for the edit screen.
    pub fn group_setup(&self) -> Result<(Vec<Room>, Vec<LightGroup>)> {
        let state = self.state();
        if state.saved.is_none() {
            return Err("Configure devices first".into());
        }
        let source = state
            .draft
            .as_ref()
            .or(state.saved.as_ref())
            .ok_or("Configure devices first")?;
        let rooms = room_list(&source.homes, &source.acs, &RoomOptions::of(source).with_empty());
        let ids: HashSet<&str> = rooms
            .iter()
            .flat_map(|room| room.lights.iter().map(|light| light.id.as_str()))
            .collect();
        let groups = Self::groups_of(source, &rooms)
            .into_iter()
            .filter(|group| group.member_ids.iter().all(|id| ids.contains(id.as_str())))
            .collect();
        Ok((rooms, groups))
    }

    /// Saves room assignments, light names and groups edited on the home screen.
    pub fn save_home_edits(&self, assignments: &Value, names: &Value, groups: &Value) -> Result<()> {
        let mut state = self.state();
        if state.saved.is_none() {
            return Err("Configure devices first".into());
        }
        let (Some(mapping), Some(labels)) = (string_map(assignments), string_map(names)) else {
            return Err("Invalid home edits".into());
        };
        let mut next = state
            .draft
            .clone()
            .or_else(|| state.saved.clone())
            .ok_or("Configure devices first")?;
        let base = room_list(
            &next.homes,
            &next.acs,
            &RoomOptions {
                include_empty: true,
                ..Default::default()
            },
        );
        let rooms: HashSet<&str> = base.iter().map(|room| room.id.as_str()).collect();
        let lights: HashSet<&str> = base
            .iter()
            .flat_map(|room| room.lights.iter().map(|light| light.id.as_str()))
            .collect();
        let acs: HashSet<String> = next.acs.iter().map(|ac| ac.id.clone()).collect();
        let (mut ac_rooms, mut light_rooms, mut light_names) = (Names::new(), Names::new(), Names::new());
        for (id, room) in mapping {
            let room = room
                .as_str()
                .filter(|room| rooms.contains(room))
                .ok_or("Invalid room mapping")?;
            if acs.contains(id) {
                ac_rooms.insert(id.clone(), room.to_string());
            } else if lights.contains(id.as_str()) {
                light_rooms.insert(id.clone(), room.to_string());
            } else {
                return Err("Invalid room mapping".into());
            }
        }
        for (id, name) in labels {
            let name = name
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty() && name.chars().count() <= 80);
            let name = name
                .filter(|_| lights.contains(id.as_str()))
                .ok_or("Invalid light name")?;
            light_names.insert(id.clone(), name.to_string());
        }
        next.ac_room_ids = Some(ac_rooms);
        next.light_room_ids = Some(light_rooms);
        next.light_names = Some(light_names);
        let shown = room_list(&next.homes, &next.acs, &RoomOptions::of(&next));
        let valid = validate_light_groups(groups, &shown)?;
        let kept: HashSet<&str> = valid.iter().map(|group| group.id.as_str()).collect();
        if let Some(targets) = next.group_last_state.as_mut() {
            targets.retain(|id, _| kept.contains(id.as_str()));
        } else {
            next.group_last_state = Some(BTreeMap::new());
        }
        next.light_groups = Some(valid);
        self.persist(&next)?;
        state.saved = Some(next);
        state.draft = None;
        Ok(())
    }

    pub fn save_light_groups(&self, value: &Value) -> Result<()> {
        let mut state = self.state();
        let mut next = state.saved.clone().ok_or("Configure devices first")?;
        let rooms = room_list(&next.homes, &next.acs, &RoomOptions::of(&next));
        let groups = validate_light_groups(value, &rooms)?;
        let kept: HashSet<&str> = groups.iter().map(|group| group.id.as_str()).collect();
        let mut targets = next.group_last_state.take().unwrap_or_default();
        targets.retain(|id, _| kept.contains(id.as_str()));
        next.group_last_state = Some(targets);
        next.light_groups = Some(groups);
        self.persist(&next)?;
        state.saved = Some(next);
        Ok(())
    }

    fn superseded(&self, id: &str, generation: u64) -> bool {
        self.state().confirm_generation.get(id).copied().unwrap_or(0) != generation
    }

    /// After a POWER ON that LG had not reported within the deadline: reads every 3 s, up to eight
    /// times. Only a final, explicit OFF marks the air conditioner off.
    async fn confirm_power_on_later(&self, id: String, generation: u64) {
        let Some(lg) = self.inner.lg.clone() else { return };
        let mut last: Option<AcState> = None;
        for _ in 0..CONFIRM_ATTEMPTS {
            tokio::time::sleep(CONFIRM_POLL).await;
            if self.superseded(&id, generation) {
                return;
            }
            last = lg.ac_state(&id).await.ok();
            if self.superseded(&id, generation) {
                return;
            }
            if last.as_ref().is_some_and(|state| state.on) {
                let mut state = self.state();
                state.authoritative_off.remove(&id);
                state.pending_on.remove(&id);
                drop(state);
                (self.inner.log)("LG confirm result=on");
                return;
            }
        }
        if self.superseded(&id, generation) {
            return;
        }
        let mut state = self.state();
        state.pending_on.remove(&id);
        let result = match last {
            Some(_) => {
                state.authoritative_off.insert(id, Instant::now());
                "off"
            }
            None => "unknown",
        };
        drop(state);
        (self.inner.log)(&format!("LG confirm result={result}"));
    }

    /// State of an air conditioner as shown: the cloud's reading, corrected for what this app knows
    /// better (an ON still being confirmed, an OFF LG reported a moment ago).
    async fn ac_state(&self, id: &str) -> Option<AcState> {
        let lg = self.inner.lg.clone()?;
        let mut shown = lg.ac_state(id).await.unwrap_or_else(|_| AcState::offline());
        let mut state = self.state();
        let now = Instant::now();
        if state.pending_on.get(id).is_some_and(|until| now < *until) && shown.online && !shown.on {
            shown.on = true;
        }
        if let Some(since) = state.authoritative_off.get(id).copied() {
            if now.duration_since(since) < STALE_WINDOW || !(shown.online && shown.on) {
                shown.on = false;
            } else {
                // Later, an ON read (turned on from the LG app, say) is the truth again.
                state.authoritative_off.remove(id);
            }
        }
        Some(shown)
    }

    /// Runs a command from the renderer. `Ok(None)` for lights and groups, an outcome for an air
    /// conditioner.
    pub async fn command(&self, command: &Value) -> Result<Option<AcOutcome>> {
        // Every command leaves its start and its end in the log; one that never ends is cut off.
        let text = |name: &str| command.get(name).and_then(Value::as_str).unwrap_or("?");
        let label = format!(
            "kind={} id={}",
            text("kind"),
            text("deviceId").chars().take(6).collect::<String>()
        );
        (self.inner.log)(&format!("command {label} start"));
        let started = Instant::now();
        let result = match tokio::time::timeout(COMMAND_LIMIT, self.run_command(command)).await {
            Ok(result) => result,
            Err(_) => Err("Dispositivo não respondeu a tempo".to_string()),
        };
        let outcome = match &result {
            Ok(Some(ac)) if !ac.ok => format!("refused {}", ac.error.as_deref().unwrap_or("")),
            Ok(_) => "ok".to_string(),
            Err(error) => format!("failed {error}"),
        };
        (self.inner.log)(&format!(
            "command {label} {outcome} ms={}",
            started.elapsed().as_millis()
        ));
        result
    }

    async fn run_command(&self, command: &Value) -> Result<Option<AcOutcome>> {
        let command = parse_command(command).ok_or("Invalid device command")?;
        let saved = self
            .state()
            .saved
            .clone()
            .ok_or("Configure devices before sending commands")?;
        self.ready().await;
        let rooms = room_list(&saved.homes, &saved.acs, &RoomOptions::of(&saved));
        match command {
            Command::Light { id, patch } => {
                if rooms.iter().flat_map(|room| &room.lights).any(|light| light.id == id) {
                    let state = self
                        .inner
                        .lights
                        .set_light(&id, &patch)
                        .await
                        .map_err(|error| error.to_string())?;
                    if !state.online {
                        return Err(if state.reason.is_some() {
                            "Sem energia"
                        } else {
                            "Device offline"
                        }
                        .into());
                    }
                    return Ok(None);
                }
                let group = Self::groups_of(&saved, &rooms)
                    .into_iter()
                    .find(|group| group.id == id)
                    .ok_or("Device not found")?;
                self.command_group(&group, &rooms, &patch).await.map(|()| None)
            }
            Command::Ac { id, kind, patch } => {
                let known = rooms.iter().flat_map(|room| &room.acs).any(|ac| ac.id == id);
                let lg = self.inner.lg.clone().filter(|_| known).ok_or("Device not found")?;
                Ok(Some(self.command_ac(lg, &id, kind, &patch).await))
            }
        }
    }

    /// True when the sync guard may act on what a reading showed: nobody is commanding the group
    /// and nobody has since the reading began, when its target was `target`.
    fn target_stands(&self, group: &str, target: &GroupTarget) -> bool {
        let state = self.state();
        let current = state
            .saved
            .as_ref()
            .and_then(|setup| setup.group_last_state.as_ref())
            .and_then(|targets| targets.get(group));
        current == Some(target) && state.group_commands.get(group).copied().unwrap_or(0) == 0
    }

    async fn command_group(&self, group: &LightGroup, rooms: &[Room], patch: &LightPatch) -> Result<()> {
        // The new target counts from the start: a reading under way must not bring the old one back.
        {
            let mut state = self.state();
            let setup = state
                .saved
                .as_mut()
                .ok_or("Configure devices before sending commands")?;
            merge_target(
                setup
                    .group_last_state
                    .get_or_insert_with(BTreeMap::new)
                    .entry(group.id.clone())
                    .or_default(),
                patch,
            );
        }
        let _running = GroupCommand::start(self, &group.id);
        let wanted = serde_json::to_string(patch).unwrap_or_default();
        (self.inner.log)(&format!("group command {wanted}"));
        let members: Vec<Light> = rooms
            .iter()
            .flat_map(|room| &room.lights)
            .filter(|light| group.member_ids.contains(&light.id))
            .cloned()
            .collect();
        let members = self.lan_first(members);
        let results = self.drive_members(&members, patch).await;
        let no_power = |result: &std::result::Result<LightState, String>| {
            result.as_ref().is_err_and(|error| error == "Sem energia")
        };
        // A bulb without power is not a failure while another member answers (#85).
        let some_alive = !results.iter().all(no_power);
        let failed: Vec<String> = members
            .iter()
            .zip(&results)
            .filter(|(_, result)| !result.as_ref().is_ok_and(|state| state.online))
            .filter(|(_, result)| !(some_alive && no_power(result)))
            .map(|(member, _)| member.name.clone())
            .collect();
        let updated = {
            let mut state = self.state();
            state.group_failures.insert(group.id.clone(), failed.clone());
            state.saved.clone().ok_or("Configure devices before sending commands")?
        };
        // The lights already changed; a target that could not be saved is not their failure (#87).
        if let Err(error) = self.persist(&updated) {
            (self.inner.log)(&format!("Setup save after group command failed: {error}"));
        }
        if failed.is_empty() {
            return Ok(());
        }
        let powerless: Vec<&str> = members
            .iter()
            .zip(&results)
            .filter(|(_, result)| result.as_ref().is_err_and(|error| error == "Sem energia"))
            .map(|(member, _)| member.name.as_str())
            .collect();
        Err(if powerless.is_empty() {
            format!("Falha em: {}", failed.join(", "))
        } else {
            format!("Sem energia: {}", powerless.join(", "))
        })
    }

    async fn command_ac(&self, lg: Arc<dyn Climate>, id: &str, kind: &str, patch: &AcPatch) -> AcOutcome {
        {
            // Any newer command supersedes a running background confirmation for this AC.
            let mut state = self.state();
            *state.confirm_generation.entry(id.to_string()).or_insert(0) += 1;
            state.pending_on.remove(id);
        }
        let powering_on = patch.on == Some(true);
        let deadline = powering_on.then(|| Instant::now() + POWER_ON_DEADLINE);
        let expired = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        let read = || {
            let lg = lg.clone();
            async move {
                let reading = lg.ac_state(id);
                match deadline {
                    Some(deadline) => tokio::time::timeout_at(deadline, reading).await.ok()?.ok(),
                    None => reading.await.ok(),
                }
            }
        };
        let sent = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, lg.set_ac(id, patch))
                .await
                .unwrap_or_else(|_| Err(timeout_error())),
            None => lg.set_ac(id, patch).await,
        };
        let mut state: Option<AcState> = None;
        let mut error: Option<&'static str> = None;
        let mut code = "other";
        match sent {
            Ok(()) => {
                if let Some(deadline) = deadline {
                    for _ in 0..3 {
                        if state.as_ref().is_some_and(|state| state.on) || expired() {
                            break;
                        }
                        tokio::time::sleep_until((Instant::now() + POWER_ON_POLL).min(deadline)).await;
                        state = read().await.or(state);
                    }
                    if !state.as_ref().is_some_and(|state| state.on) {
                        // LG often needs longer to report POWER_ON: keep the optimistic ON and go on confirming.
                        state = Some(AcState {
                            on: true,
                            online: true,
                            ..state.unwrap_or_else(AcState::offline)
                        });
                        // Mark it pending and note the generation now, before any newer command can run.
                        let generation = {
                            let mut state = self.state();
                            state.pending_on.insert(id.to_string(), Instant::now() + PENDING_ON);
                            state.confirm_generation.get(id).copied().unwrap_or(0)
                        };
                        let (controller, id) = (self.clone(), id.to_string());
                        tokio::spawn(async move { controller.confirm_power_on_later(id, generation).await });
                    }
                }
            }
            Err(failure) => {
                code = match failure.api_code() {
                    Some("2304") => "2304",
                    Some("2207") => "2207",
                    _ => "other",
                };
                if code == "2304" {
                    self.state().authoritative_off.insert(id.to_string(), Instant::now());
                    (self.inner.log)(&format!("LG control result=failed kind={kind} code=2304"));
                    let state = AcState {
                        on: false,
                        online: true,
                        ..AcState::offline()
                    };
                    return AcOutcome {
                        ok: false,
                        state,
                        error: Some(AC_IS_OFF.into()),
                    };
                }
                error = Some(AC_SILENT);
            }
        }
        if state.is_none() {
            state = read().await;
        }
        let mut state = state.unwrap_or_else(|| {
            error.get_or_insert(AC_SILENT);
            AcState::offline()
        });
        if powering_on && error.is_some() {
            state.on = false;
        }
        if powering_on && error.is_none() && state.on {
            self.state().authoritative_off.remove(id);
        }
        (self.inner.log)(&format!(
            "LG control result={} kind={kind} code={code}",
            if error.is_some() { "failed" } else { "ok" }
        ));
        AcOutcome {
            ok: error.is_none(),
            state,
            error: error.map(str::to_string),
        }
    }
}

/// Counts one running command of a group for as long as it lives, also when it is cut off.
struct GroupCommand {
    home: HomeController,
    group: String,
}

impl GroupCommand {
    fn start(home: &HomeController, group: &str) -> Self {
        *home.state().group_commands.entry(group.to_string()).or_insert(0) += 1;
        Self {
            home: home.clone(),
            group: group.to_string(),
        }
    }
}

impl Drop for GroupCommand {
    fn drop(&mut self) {
        if let Some(running) = self.home.state().group_commands.get_mut(&self.group) {
            *running = running.saturating_sub(1);
        }
    }
}

fn timeout_error() -> LgError {
    LgError::timeout()
}

/// Human-readable house inventory (names, rooms, groups, state) for support. Never keys or tokens.
fn inventory_text(rooms: &[Room], groups: &[LightGroup], singles: &[Light], saved: &SavedSetup) -> String {
    let devices: HashMap<&str, &crate::tuya::cloud::SmartLifeDevice> = saved
        .homes
        .iter()
        .flat_map(|home| home.devices.iter().map(|device| (device.id.as_str(), device)))
        .collect();
    let device_of = |light_id: &str| devices.get(light_id.split(':').next().unwrap_or(light_id)).copied();
    let path = |state: &LightState| {
        if state.via_cloud {
            "nuvem"
        } else if state.online {
            "wifi"
        } else {
            "offline"
        }
    };
    let power = |on: bool| if on { "ligada" } else { "desligada" };
    let label = |device: Option<&crate::tuya::cloud::SmartLifeDevice>| {
        let name = device.map_or("?", |device| device.name.as_str());
        let room = device.and_then(|device| device.room_name.as_deref()).unwrap_or("?");
        format!("smartlife=\"{name}\" sala-smartlife=\"{room}\"")
    };
    let mut lines = vec![
        format!("# Casa — inventário ({})", crate::lg::iso_time(unix_ms().max(0) as u64)),
        String::new(),
    ];
    for room in rooms {
        lines.push(format!("## {}", room.name));
        for light in &room.lights {
            let device = device_of(&light.id);
            let kind = match (&light.member_ids, device.map(|device| device.category.as_str())) {
                (Some(members), _) => format!("grupo de {}", members.len()),
                (None, Some("dj")) => "lâmpada".to_string(),
                _ => "interruptor".to_string(),
            };
            lines.push(format!(
                "- {} [{kind}] id={} {} {} via {}",
                light.name,
                light.id,
                label(device),
                power(light.state.on),
                path(&light.state)
            ));
            for member in light.member_ids.iter().flatten() {
                let single = singles.iter().find(|single| single.id == *member);
                lines.push(format!(
                    "    - membro {member} {} {} via {}",
                    label(device_of(member)),
                    power(single.is_some_and(|single| single.state.on)),
                    single.map_or("?", |single| path(&single.state))
                ));
            }
        }
        for ac in &room.acs {
            lines.push(format!(
                "- {} [ar] id={} {}",
                ac.name,
                ac.id,
                if ac.state.online {
                    "online via nuvem (LG ThinQ)"
                } else {
                    "offline"
                }
            ));
        }
        lines.push(String::new());
    }
    lines.push("## Grupos".to_string());
    lines.extend(
        groups
            .iter()
            .map(|group| format!("- {} ({}): {}", group.name, group.room_id, group.member_ids.join(", "))),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests;
