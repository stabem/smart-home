//! The home controller against scripted store, login, lights and air conditioners. Ported from
//! `src/main/home.test.ts`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::*;
use crate::model::NO_POWER;
use crate::tuya::cloud::{Channel, SmartLifeDevice};

#[derive(Default)]
struct MemoryStore {
    value: Mutex<Option<Value>>,
    saves: AtomicUsize,
}

impl SetupStorage for MemoryStore {
    fn load(&self) -> Result<Option<Value>> {
        Ok(self.value.lock().unwrap().clone())
    }

    fn save(&self, setup: &Value) -> Result<()> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        *self.value.lock().unwrap() = Some(setup.clone());
        Ok(())
    }
}

fn session() -> SmartLifeSession {
    SmartLifeSession {
        endpoint: "https://example.invalid".into(),
        access_token: "fake-access".into(),
        refresh_token: "fake-refresh".into(),
        expires_at: 9_999_999_999_999,
        uid: "fake".into(),
        terminal_id: "fake".into(),
    }
}

#[derive(Default)]
struct FakeLogin {
    started: Mutex<Vec<String>>,
    polled: Mutex<Vec<(String, String)>>,
    waiting: Mutex<bool>,
}

impl Login for FakeLogin {
    fn start_login<'a>(
        &'a self,
        user_code: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(String, String), CloudError>> {
        Box::pin(async move {
            self.started.lock().unwrap().push(user_code.to_string());
            Ok(("fake-qr".to_string(), "tuyaSmart--qrLogin?token=fake-qr".to_string()))
        })
    }

    fn poll_login<'a>(
        &'a self,
        token: &'a str,
        user_code: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<SmartLifeSession>, CloudError>> {
        Box::pin(async move {
            self.polled
                .lock()
                .unwrap()
                .push((token.to_string(), user_code.to_string()));
            Ok((!*self.waiting.lock().unwrap()).then(session))
        })
    }
}

type SetAnswer = std::result::Result<LightState, CloudError>;

/// Lights that remember what they were told, unless a scripted answer says otherwise.
#[derive(Default)]
struct FakeLights {
    discovered: Mutex<Vec<SmartLifeHome>>,
    restored: Mutex<Vec<(usize, bool)>>,
    states: Mutex<HashMap<String, LightState>>,
    scripted: Mutex<HashMap<String, VecDeque<SetAnswer>>>,
    sets: Mutex<Vec<(String, LightPatch)>>,
    lan: Mutex<HashSet<String>>,
    read_delay: Mutex<Duration>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl FakeLights {
    fn script(&self, id: &str, answers: Vec<SetAnswer>) {
        self.scripted.lock().unwrap().insert(id.to_string(), answers.into());
    }

    fn show(&self, id: &str, state: LightState) {
        self.states.lock().unwrap().insert(id.to_string(), state);
    }

    fn sets(&self) -> Vec<(String, LightPatch)> {
        self.sets.lock().unwrap().clone()
    }

    fn set_ids(&self) -> Vec<String> {
        self.sets().into_iter().map(|(id, _)| id).collect()
    }
}

impl Lights for FakeLights {
    fn discover(&self, _: SharedSession) -> BoxFuture<'_, std::result::Result<Vec<SmartLifeHome>, CloudError>> {
        Box::pin(async move { Ok(self.discovered.lock().unwrap().clone()) })
    }

    fn restore(&self, homes: Vec<SmartLifeHome>, session: Option<SharedSession>) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.restored.lock().unwrap().push((homes.len(), session.is_some()));
        })
    }

    fn get_state<'a>(&'a self, id: &'a str) -> BoxFuture<'a, LightState> {
        Box::pin(async move {
            let delay = *self.read_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.states
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .unwrap_or_else(|| LightState::lit(false))
        })
    }

    fn set_light<'a>(&'a self, id: &'a str, patch: &'a LightPatch) -> BoxFuture<'a, SetAnswer> {
        Box::pin(async move {
            self.sets.lock().unwrap().push((id.to_string(), patch.clone()));
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(10)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if let Some(answer) = self.scripted.lock().unwrap().get_mut(id).and_then(VecDeque::pop_front) {
                return answer;
            }
            let mut states = self.states.lock().unwrap();
            let state = states.entry(id.to_string()).or_insert_with(|| LightState::lit(false));
            state.on = patch.on.unwrap_or(state.on);
            state.brightness = patch.brightness.or(state.brightness);
            state.color = patch.color.clone().or(state.color.take());
            state.temperature = patch.temperature.or(state.temperature);
            Ok(state.clone())
        })
    }

    fn has_lan(&self, id: &str) -> bool {
        self.lan.lock().unwrap().contains(id)
    }
}

type AcRead = std::result::Result<AcState, LgError>;

struct FakeClimate {
    listed: Vec<AirConditioner>,
    /// Scripted reads; the last one repeats.
    reads: Mutex<VecDeque<AcRead>>,
    read_delay: Mutex<Duration>,
    set_result: Mutex<std::result::Result<(), LgError>>,
    sets: Mutex<Vec<(String, AcPatch)>>,
    read_count: AtomicUsize,
}

fn ac_reading(on: bool) -> AcState {
    AcState {
        on,
        online: true,
        target_temperature: 23.0,
        ..AcState::default()
    }
}

fn lg_api_error(code: &str) -> LgError {
    let mut error = LgError::timeout();
    error.timed_out = false;
    error.status = Some(400);
    error.set_message(format!("LG API request failed (400): {code}: Not allowed"));
    error
}

impl FakeClimate {
    fn new() -> Self {
        let ac = |id: &str, name: &str| AirConditioner {
            id: id.into(),
            name: name.into(),
            state: ac_reading(false),
        };
        Self {
            listed: vec![
                ac("ac-1", "Ar Sala de estar"),
                ac("ac-2", "Ar Office"),
                ac("ac-3", "Ar Quarto"),
            ],
            reads: Mutex::new(vec![Ok(ac_reading(false))].into()),
            read_delay: Mutex::new(Duration::ZERO),
            set_result: Mutex::new(Ok(())),
            sets: Mutex::default(),
            read_count: AtomicUsize::new(0),
        }
    }

    fn reads(&self, answers: Vec<AcRead>) {
        *self.reads.lock().unwrap() = answers.into();
    }
}

impl Climate for FakeClimate {
    fn list_acs(&self) -> BoxFuture<'_, std::result::Result<Vec<AirConditioner>, LgError>> {
        Box::pin(async move { Ok(self.listed.clone()) })
    }

    fn ac_state<'a>(&'a self, _: &'a str) -> BoxFuture<'a, AcRead> {
        Box::pin(async move {
            self.read_count.fetch_add(1, Ordering::SeqCst);
            let delay = *self.read_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut reads = self.reads.lock().unwrap();
            if reads.len() > 1 {
                reads.pop_front().unwrap()
            } else {
                reads.front().cloned().unwrap()
            }
        })
    }

    fn set_ac<'a>(&'a self, id: &'a str, patch: &'a AcPatch) -> BoxFuture<'a, std::result::Result<(), LgError>> {
        Box::pin(async move {
            self.sets.lock().unwrap().push((id.to_string(), patch.clone()));
            self.set_result.lock().unwrap().clone()
        })
    }
}

struct Harness {
    home: HomeController,
    store: Arc<MemoryStore>,
    login: Arc<FakeLogin>,
    lights: Arc<FakeLights>,
    lg: Arc<FakeClimate>,
    lines: Arc<Mutex<Vec<String>>>,
    inventory: Arc<Mutex<Vec<String>>>,
    lg_built_with: Arc<Mutex<Vec<(String, String)>>>,
}

impl Harness {
    fn saved(&self) -> Value {
        self.store.value.lock().unwrap().clone().expect("nothing was saved")
    }

    fn log(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

fn device(id: &str, name: &str, category: &str, room: Option<(&str, &str)>) -> SmartLifeDevice {
    SmartLifeDevice {
        id: id.into(),
        name: name.into(),
        category: category.into(),
        local_key: format!("fake-key-{id}"),
        home_id: "home".into(),
        room_id: room.map(|(id, _)| id.to_string()),
        room_name: room.map(|(_, name)| name.to_string()),
        ..Default::default()
    }
}

fn homes(devices: Vec<SmartLifeDevice>) -> Vec<SmartLifeHome> {
    vec![SmartLifeHome {
        id: "home".into(),
        name: "Casa".into(),
        devices,
    }]
}

/// Sala de estar bulb plus an Office switch.
fn basic_homes() -> Vec<SmartLifeHome> {
    homes(vec![
        device("light-1", "Luz", "dj", Some(("r1", "Sala de estar"))),
        device("light-2", "Luz office", "kg", Some(("r2", "Office"))),
    ])
}

/// Four bulbs named Office_1 … Office_4 in the Office.
fn track_homes() -> Vec<SmartLifeHome> {
    homes(
        (1..=4)
            .map(|n| {
                device(
                    &format!("bulb-{n}"),
                    &format!("Office_{n}"),
                    "dj",
                    Some(("office", "Office")),
                )
            })
            .collect(),
    )
}

fn setup(homes: Vec<SmartLifeHome>) -> SavedSetup {
    SavedSetup {
        homes,
        ..SavedSetup::default()
    }
}

fn harness_with(initial: Option<SavedSetup>, environment: Environment) -> Harness {
    let store = Arc::new(MemoryStore::default());
    *store.value.lock().unwrap() = initial.map(|setup| serde_json::to_value(setup).unwrap());
    let (login, lights, lg) = (
        Arc::new(FakeLogin::default()),
        Arc::new(FakeLights::default()),
        Arc::new(FakeClimate::new()),
    );
    *lights.discovered.lock().unwrap() = basic_homes();
    let (lines, inventory, lg_built_with) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (line_sink, inventory_sink, built) = (lines.clone(), inventory.clone(), lg_built_with.clone());
    let climate = lg.clone();
    let factory: ClimateFactory = Box::new(move |pat, country| {
        built.lock().unwrap().push((pat.to_string(), country.to_string()));
        Some(climate.clone() as Arc<dyn Climate>)
    });
    let home = HomeController::new(
        store.clone(),
        login.clone(),
        lights.clone(),
        factory,
        environment,
        Arc::new(move |line| line_sink.lock().unwrap().push(line.to_string())),
        Box::new(move |text| inventory_sink.lock().unwrap().push(text)),
    )
    .unwrap();
    Harness {
        home,
        store,
        login,
        lights,
        lg,
        lines,
        inventory,
        lg_built_with,
    }
}

fn env() -> Environment {
    Environment {
        lg_pat: Some("fake-lg-pat".into()),
        lg_country: None,
        smart_life_user_code: Some("env-user-code".into()),
    }
}

fn harness(initial: Option<SavedSetup>) -> Harness {
    harness_with(initial, env())
}

fn light<'a>(rooms: &'a [Room], id: &str) -> &'a Light {
    rooms
        .iter()
        .flat_map(|room| &room.lights)
        .find(|light| light.id == id)
        .unwrap_or_else(|| panic!("no light {id}"))
}

fn room<'a>(rooms: &'a [Room], name: &str) -> &'a Room {
    rooms
        .iter()
        .find(|room| room.name == name)
        .unwrap_or_else(|| panic!("no room {name}"))
}

const TRACK: &str = "group:home:office:Office";

#[tokio::test(start_paused = true)]
async fn suggests_one_office_track_and_fans_a_command_out_to_all_four_members() {
    let h = harness(Some(setup(track_homes())));
    let rooms = h.home.rooms().await.unwrap();
    assert_eq!(rooms[0].lights.len(), 1);
    let track = &rooms[0].lights[0];
    assert_eq!((track.id.as_str(), track.name.as_str()), (TRACK, "Trilho do Office"));
    assert_eq!(
        track.member_ids.as_ref().unwrap(),
        &["bulb-1", "bulb-2", "bulb-3", "bulb-4"]
    );
    assert_eq!(
        h.home
            .command(&json!({"kind": "light.brightness", "deviceId": TRACK, "brightness": 62}))
            .await
            .unwrap(),
        None
    );
    let sets = h.lights.sets();
    assert_eq!(sets.len(), 4);
    assert!(sets.iter().all(|(_, patch)| patch
        == &LightPatch {
            brightness: Some(62),
            ..Default::default()
        }));
    assert_eq!(*h.lights.restored.lock().unwrap(), [(1, false)]);
}

#[tokio::test(start_paused = true)]
async fn starts_all_members_together_lan_first_and_retries_a_failed_member_once() {
    let h = harness(Some(setup(track_homes())));
    h.lights.lan.lock().unwrap().insert("bulb-3".into());
    h.lights
        .script("bulb-2", vec![Err(CloudError::message("first try failed"))]);
    h.home
        .command(&json!({"kind": "light.power", "deviceId": TRACK, "on": true}))
        .await
        .unwrap();
    let ids = h.lights.set_ids();
    assert_eq!(ids[0], "bulb-3", "the member with a LAN address is started first");
    assert_eq!(ids.len(), 5);
    assert_eq!(ids.iter().filter(|id| *id == "bulb-2").count(), 2);
    assert_eq!(h.lights.peak.load(Ordering::SeqCst), 4);
    assert!(h
        .log()
        .contains("Group member id=bulb-2 attempt=1 failed: first try failed"));
    assert_eq!(h.saved()["groupLastState"][TRACK], json!({"on": true}));
}

#[tokio::test(start_paused = true)]
async fn writes_an_inventory_without_keys_or_tokens() {
    let mut saved = setup(track_homes());
    saved.smart_life_session = Some(session());
    saved.lg_pat = Some("fake-lg-pat".into());
    saved.acs = vec![SavedAc {
        id: "ac-2".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    h.home.rooms().await.unwrap();
    let text = h.inventory.lock().unwrap().last().cloned().unwrap();
    assert!(text.starts_with("# Casa — inventário ("));
    assert!(text.contains("## Office"));
    assert!(text.contains("- Trilho do Office [grupo de 4] id=group:home:office:Office smartlife=\"?\" sala-smartlife=\"?\" desligada via wifi"));
    assert!(text.contains("    - membro bulb-1 smartlife=\"Office_1\" sala-smartlife=\"Office\" desligada via wifi"));
    assert!(text.contains("- Ar Office [ar] id=ac-2 online via nuvem (LG ThinQ)"));
    assert!(text.contains("## Grupos\n- Trilho do Office (home:office): bulb-1, bulb-2, bulb-3, bulb-4"));
    for secret in ["fake-key", "fake-access", "fake-refresh", "fake-lg-pat"] {
        assert!(!text.contains(secret), "{secret} leaked into the inventory");
    }
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_member_is_accepted_not_failed_and_not_treated_as_drift() {
    let h = harness(Some(setup(track_homes())));
    let lagging = LightState {
        via_cloud: true,
        unconfirmed: true,
        ..LightState::lit(true)
    };
    h.lights.script("bulb-4", vec![Ok(lagging.clone())]);
    h.home
        .command(&json!({"kind": "light.power", "deviceId": TRACK, "on": true}))
        .await
        .unwrap();
    assert_eq!(h.lights.sets().len(), 4);
    h.lights.show("bulb-4", lagging);
    let rooms = h.home.rooms().await.unwrap();
    assert_eq!(h.lights.sets().len(), 4, "an unconfirmed member is not re-sent");
    assert_eq!(light(&rooms, TRACK).partial_failure.as_deref(), Some(&[][..]));
    assert!(light(&rooms, TRACK).state.on);
}

#[tokio::test(start_paused = true)]
async fn quantized_read_backs_are_accepted_without_resending() {
    let h = harness(Some(setup(track_homes())));
    h.home
        .command(&json!({"kind": "light.brightness", "deviceId": TRACK, "brightness": 51}))
        .await
        .unwrap();
    for n in 1..=4 {
        h.lights.show(
            &format!("bulb-{n}"),
            LightState {
                brightness: Some(50),
                ..LightState::lit(true)
            },
        );
    }
    h.home.rooms().await.unwrap();
    assert_eq!(h.lights.sets().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn names_failed_members_and_reapplies_the_last_command_after_drift() {
    let h = harness(Some(setup(track_homes())));
    let failing = || {
        vec![
            Err(CloudError::message("no answer")),
            Err(CloudError::message("no answer")),
        ]
    };
    h.lights.script("bulb-2", failing());
    let error = h
        .home
        .command(&json!({"kind": "light.power", "deviceId": TRACK, "on": true}))
        .await
        .unwrap_err();
    assert_eq!(error, "Falha em: Office_2");
    assert_eq!(
        h.saved()["groupLastState"][TRACK],
        json!({"on": true}),
        "the wish is kept even when a member failed"
    );

    // bulb-2 never turned on: the next read finds it off and sends the command again.
    let before = h.lights.sets().len();
    let rooms = h.home.rooms().await.unwrap();
    let resent: Vec<String> = h.lights.set_ids().split_off(before);
    assert_eq!(resent, ["bulb-2"]);
    assert_eq!(light(&rooms, TRACK).partial_failure.as_deref(), Some(&[][..]));
    assert!(light(&rooms, TRACK).state.on);

    // With the sync guard off nothing is re-sent.
    h.home.set_sync_guard(false).unwrap();
    h.lights.show("bulb-3", LightState::lit(false));
    let before = h.lights.sets().len();
    h.home.rooms().await.unwrap();
    assert_eq!(h.lights.sets().len(), before);
    assert_eq!(h.saved()["syncGuard"], false);
    assert!(!h.home.status().sync_guard);
}

#[tokio::test(start_paused = true)]
async fn a_dead_member_does_not_stop_its_track_and_is_never_retried_or_synced() {
    let h = harness(Some(setup(track_homes())));
    h.lights.script("bulb-1", vec![Ok(LightState::no_power())]);
    h.home
        .command(&json!({"kind": "light.power", "deviceId": TRACK, "on": true}))
        .await
        .expect("the members that answer are enough");
    assert_eq!(
        h.lights.set_ids().iter().filter(|id| *id == "bulb-1").count(),
        1,
        "a member without power is not retried"
    );
    h.lights.show("bulb-1", LightState::no_power());
    let before = h.lights.sets().len();
    let rooms = h.home.rooms().await.unwrap();
    assert_eq!(h.lights.sets().len(), before);
    let track = light(&rooms, TRACK);
    assert!(track.state.on && track.state.online);
    assert_eq!(track.state.reason, None);
    assert_eq!(track.partial_failure.as_deref(), Some(&[][..]));
}

#[tokio::test(start_paused = true)]
async fn a_track_with_every_member_dead_is_shown_without_power() {
    let h = harness(Some(setup(track_homes())));
    for n in 1..=4 {
        h.lights.script(&format!("bulb-{n}"), vec![Ok(LightState::no_power())]);
        h.lights.show(&format!("bulb-{n}"), LightState::no_power());
    }
    let error = h
        .home
        .command(&json!({"kind": "light.power", "deviceId": TRACK, "on": true}))
        .await
        .unwrap_err();
    assert!(error.starts_with("Sem energia: Office_1"), "{error}");
    let rooms = h.home.rooms().await.unwrap();
    let track = light(&rooms, TRACK);
    assert!(!track.state.on && !track.state.online);
    assert_eq!(track.state.reason.as_deref(), Some(NO_POWER));
}

#[tokio::test(start_paused = true)]
async fn an_off_reply_is_not_a_successful_group_on_command() {
    let h = harness(Some(setup(track_homes())));
    let still_off = || vec![Ok(LightState::lit(false)), Ok(LightState::lit(false))];
    h.lights.script("bulb-3", still_off());
    let error = h
        .home
        .command(&json!({"kind": "light.power", "deviceId": TRACK, "on": true}))
        .await
        .unwrap_err();
    assert_eq!(error, "Falha em: Office_3");
}

#[tokio::test(start_paused = true)]
async fn edited_track_membership_is_saved_and_cross_room_members_are_refused() {
    let mut all = track_homes();
    all[0]
        .devices
        .push(device("lamp", "Abajur", "dj", Some(("r1", "Sala de estar"))));
    let h = harness(Some(setup(all)));
    let smaller = json!([{"id": TRACK, "roomId": "home:office", "name": "Trilho", "memberIds": ["bulb-1", "bulb-2"]}]);
    h.home.save_light_groups(&smaller).unwrap();
    assert_eq!(h.saved()["lightGroups"][0]["memberIds"], json!(["bulb-1", "bulb-2"]));
    let rooms = h.home.rooms().await.unwrap();
    assert_eq!(room(&rooms, "Office").lights.len(), 3);
    let crossing = json!([{"id": TRACK, "roomId": "home:office", "name": "Trilho", "memberIds": ["bulb-1", "lamp"]}]);
    assert_eq!(
        h.home.save_light_groups(&crossing).unwrap_err(),
        "Invalid light group member"
    );
    assert_eq!(h.saved()["lightGroups"][0]["memberIds"], json!(["bulb-1", "bulb-2"]));
}

#[tokio::test(start_paused = true)]
async fn light_names_and_rooms_are_saved_without_losing_other_setup_fields() {
    let mut saved = setup(basic_homes());
    saved.smart_life_session = Some(session());
    saved.lg_pat = Some("fake-lg-pat".into());
    saved.other.insert("futureField".into(), json!({"kept": true}));
    let h = harness(Some(saved));
    h.home
        .save_home_edits(
            &json!({"light-1": "home:r2"}),
            &json!({"light-1": "  Abajur  "}),
            &json!([]),
        )
        .unwrap();
    let stored = h.saved();
    assert_eq!(stored["lightRoomIds"], json!({"light-1": "home:r2"}));
    assert_eq!(stored["lightNames"], json!({"light-1": "Abajur"}));
    assert_eq!(stored["smartLifeSession"]["accessToken"], "fake-access");
    assert_eq!(
        (&stored["lgPat"], &stored["futureField"]),
        (&json!("fake-lg-pat"), &json!({"kept": true}))
    );
    let rooms = h.home.rooms().await.unwrap();
    assert_eq!(rooms.len(), 1);
    assert_eq!(light(&rooms, "light-1").name, "Abajur");
    assert_eq!(room(&rooms, "Office").lights.len(), 2);

    for (assignments, names, message) in [
        (json!({"light-1": "nowhere"}), json!({}), "Invalid room mapping"),
        (json!({"ghost": "home:r2"}), json!({}), "Invalid room mapping"),
        (json!({}), json!({"light-1": "   "}), "Invalid light name"),
        (json!({}), json!({"ghost": "Nome"}), "Invalid light name"),
        (json!([]), json!({}), "Invalid home edits"),
    ] {
        assert_eq!(
            h.home.save_home_edits(&assignments, &names, &json!([])).unwrap_err(),
            message
        );
    }
}

#[tokio::test(start_paused = true)]
async fn discovery_is_required_before_saving_and_keys_never_reach_the_renderer() {
    let h = harness(None);
    assert_eq!(h.home.rooms().await.unwrap(), []);
    assert_eq!(
        h.home.save(&json!({}), None).unwrap_err(),
        "Busque dispositivos antes de salvar"
    );
    assert_eq!(h.home.discover().await.unwrap_err(), "Leia o QR code primeiro");
    assert_eq!(h.home.group_setup().unwrap_err(), "Configure devices first");
    assert_eq!(
        h.home.begin_login(None).await.unwrap(),
        "tuyaSmart--qrLogin?token=fake-qr"
    );
    let rooms = h.home.discover().await.unwrap();
    let shown = serde_json::to_string(&rooms).unwrap();
    assert!(!shown.contains("fake-key") && !shown.contains("localKey"));
    assert_eq!(
        rooms.iter().map(|room| room.name.as_str()).collect::<Vec<_>>(),
        ["Sala de estar", "Office", "Quarto"]
    );
    assert!(!h.home.status().configured, "a draft is not a saved setup");
    h.home.save(&json!({}), None).unwrap();
    assert!(h.home.status().configured);
    assert_eq!(h.home.rooms().await.unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn known_commands_are_routed_and_an_offline_light_is_refused() {
    let mut saved = setup(basic_homes());
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Sala de estar".into(),
    }];
    let h = harness(Some(saved));
    h.home
        .command(&json!({"kind": "light.power", "deviceId": "light-1", "on": true}))
        .await
        .unwrap();
    assert_eq!(
        h.lights.sets(),
        [(
            "light-1".to_string(),
            LightPatch {
                on: Some(true),
                ..Default::default()
            }
        )]
    );
    h.lg.reads(vec![Ok(AcState {
        target_temperature: 21.0,
        ..ac_reading(true)
    })]);
    let outcome = h
        .home
        .command(&json!({"kind": "ac.temperature", "deviceId": "ac-1", "temperature": 21}))
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.ok && outcome.error.is_none());
    assert_eq!(outcome.state.target_temperature, 21.0);
    assert_eq!(
        h.lg.sets.lock().unwrap()[0],
        (
            "ac-1".to_string(),
            AcPatch {
                target_temperature: Some(21.0),
                ..Default::default()
            }
        )
    );
    assert!(h.log().contains("LG control result=ok kind=ac.temperature code=other"));

    h.lights.script("light-1", vec![Ok(LightState::unknown())]);
    assert_eq!(
        h.home
            .command(&json!({"kind": "light.power", "deviceId": "light-1", "on": false}))
            .await
            .unwrap_err(),
        "Device offline"
    );
    h.lights.script("light-1", vec![Ok(LightState::no_power())]);
    assert_eq!(
        h.home
            .command(&json!({"kind": "light.power", "deviceId": "light-1", "on": false}))
            .await
            .unwrap_err(),
        "Sem energia"
    );
    assert_eq!(
        h.home
            .command(&json!({"kind": "light.power", "deviceId": "ghost", "on": true}))
            .await
            .unwrap_err(),
        "Device not found"
    );
    assert_eq!(
        h.home
            .command(&json!({"kind": "ac.power", "deviceId": "light-1", "on": true}))
            .await
            .unwrap_err(),
        "Device not found"
    );
}

#[tokio::test(start_paused = true)]
async fn an_lg_error_code_is_logged_and_the_failed_command_is_reported() {
    let mut saved = setup(vec![]);
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    *h.lg.set_result.lock().unwrap() = Err(lg_api_error("2207"));
    let outcome = h
        .home
        .command(&json!({"kind": "ac.temperature", "deviceId": "ac-1", "temperature": 20}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (outcome.ok, outcome.error.as_deref()),
        (false, Some("Ar não respondeu. Tente novamente."))
    );
    assert!(h
        .log()
        .contains("LG control result=failed kind=ac.temperature code=2207"));
}

#[tokio::test(start_paused = true)]
async fn power_on_answers_at_one_deadline_when_a_state_read_never_settles() {
    let mut saved = setup(vec![]);
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    *h.lg.read_delay.lock().unwrap() = Duration::from_secs(3600);
    let started = Instant::now();
    let outcome = h
        .home
        .command(&json!({"kind": "ac.power", "deviceId": "ac-1", "on": true}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.elapsed(), POWER_ON_DEADLINE);
    // LG accepted the command; nothing says it failed, so the optimistic ON stands.
    assert!(outcome.ok && outcome.state.on && outcome.state.online);
}

#[tokio::test(start_paused = true)]
async fn a_slow_power_on_stays_on_and_is_confirmed_in_the_background() {
    let mut saved = setup(vec![]);
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    // LG keeps saying OFF for a while after accepting POWER_ON.
    let mut reads: Vec<AcRead> = (0..5).map(|_| Ok(ac_reading(false))).collect();
    reads.push(Ok(ac_reading(true)));
    h.lg.reads(reads);
    let outcome = h
        .home
        .command(&json!({"kind": "ac.power", "deviceId": "ac-1", "on": true}))
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.ok && outcome.state.on);
    // While the confirmation runs, a read that still says OFF does not flip the card back.
    let rooms = h.home.rooms().await.unwrap();
    assert!(rooms[0].acs[0].state.on, "pending ON must be shown as on");
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert!(h.log().contains("LG confirm result=on"), "{}", h.log());
    assert!(h.home.rooms().await.unwrap()[0].acs[0].state.on);
}

#[tokio::test(start_paused = true)]
async fn a_power_on_that_lg_never_confirms_ends_as_off() {
    let mut saved = setup(vec![]);
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    let outcome = h
        .home
        .command(&json!({"kind": "ac.power", "deviceId": "ac-1", "on": true}))
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.state.on);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(h.log().contains("LG confirm result=off"));
    assert!(!h.home.rooms().await.unwrap()[0].acs[0].state.on);
}

#[tokio::test(start_paused = true)]
async fn a_newer_command_supersedes_a_running_confirmation() {
    let mut saved = setup(vec![]);
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    h.home
        .command(&json!({"kind": "ac.power", "deviceId": "ac-1", "on": true}))
        .await
        .unwrap();
    let outcome = h
        .home
        .command(&json!({"kind": "ac.power", "deviceId": "ac-1", "on": false}))
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.ok && !outcome.state.on);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(
        !h.log().contains("LG confirm result="),
        "the superseded confirmation must stay silent: {}",
        h.log()
    );
    assert!(!h.home.rooms().await.unwrap()[0].acs[0].state.on);
}

#[tokio::test(start_paused = true)]
async fn lg_2304_is_a_plain_instruction_and_a_stale_on_read_stays_off() {
    let mut saved = setup(vec![]);
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    *h.lg.set_result.lock().unwrap() = Err(lg_api_error("2304"));
    *h.lg.read_delay.lock().unwrap() = Duration::from_secs(4);
    let started = Instant::now();
    let outcome = h
        .home
        .command(&json!({"kind": "ac.temperature", "deviceId": "ac-1", "temperature": 22}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO, "2304 answers before any state read");
    assert_eq!(
        (outcome.ok, outcome.error.as_deref()),
        (false, Some("O ar está desligado. Ligue primeiro."))
    );
    assert!(!outcome.state.on && outcome.state.online);
    assert!(h
        .log()
        .contains("LG control result=failed kind=ac.temperature code=2304"));

    // Right after that, LG's own read may still say ON: it is not believed.
    *h.lg.read_delay.lock().unwrap() = Duration::ZERO;
    h.lg.reads(vec![Ok(ac_reading(true))]);
    assert!(!h.home.rooms().await.unwrap()[0].acs[0].state.on);
    // Once the window has passed, an ON read is the truth again (turned on from the LG app).
    tokio::time::sleep(STALE_WINDOW).await;
    assert!(h.home.rooms().await.unwrap()[0].acs[0].state.on);
}

#[tokio::test(start_paused = true)]
async fn unmatched_air_conditioners_go_to_sem_comodo_and_the_chosen_room_is_saved() {
    let h = harness(None);
    let mut climate = FakeClimate::new();
    climate.listed.push(AirConditioner {
        id: "ac-x".into(),
        name: "Bedroom AC".into(),
        state: ac_reading(false),
    });
    climate.listed.push(AirConditioner {
        id: "ac-y".into(),
        name: "Spare".into(),
        state: ac_reading(false),
    });
    let climate = Arc::new(climate);
    let (store, login, lights) = (h.store.clone(), h.login.clone(), h.lights.clone());
    let factory: ClimateFactory = Box::new(move |_, _| Some(climate.clone() as Arc<dyn Climate>));
    let home = HomeController::new(
        store.clone(),
        login,
        lights,
        factory,
        env(),
        Arc::new(|_| {}),
        Box::new(|_| {}),
    )
    .unwrap();
    home.begin_login(None).await.unwrap();
    let rooms = home.discover().await.unwrap();
    let unmatched = room(&rooms, "Sem cômodo");
    assert_eq!(unmatched.id, "lg:Sem cômodo");
    assert_eq!(
        unmatched.acs.iter().map(|ac| ac.id.as_str()).collect::<Vec<_>>(),
        ["ac-x", "ac-y"]
    );
    assert_eq!(
        home.save(&json!({"ac-x": "nowhere"}), None).unwrap_err(),
        "Invalid room mapping"
    );
    home.save(&json!({"ac-x": "home:r2"}), None).unwrap();
    assert_eq!(
        store.value.lock().unwrap().as_ref().unwrap()["acRoomIds"],
        json!({"ac-x": "home:r2"})
    );
    let rooms = home.rooms().await.unwrap();
    assert_eq!(
        room(&rooms, "Office")
            .acs
            .iter()
            .map(|ac| ac.id.as_str())
            .collect::<Vec<_>>(),
        ["ac-2", "ac-x"]
    );
    assert_eq!(room(&rooms, "Sem cômodo").acs.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn switch_gangs_are_split_and_get_the_house_defaults() {
    let mut office = device("office-switch", "Office", "kg", Some(("office", "Office")));
    office.channels = Some(vec![
        Channel {
            dp: 1,
            name: "Canal 1".into(),
        },
        Channel {
            dp: 2,
            name: "Canal 2".into(),
        },
    ]);
    let mut kitchen = device("kitchen", "Cozinha", "kg", None);
    kitchen.channels = Some(
        (1..=3)
            .map(|dp| Channel {
                dp,
                name: format!("Cozinha {dp}"),
            })
            .collect(),
    );
    let hall = device("hall", "Corredor", "dj", None);
    let bedroom = device("bed", "Luz", "dj", Some(("quarto", "Quarto")));
    let mut all = track_homes();
    all[0].devices.extend([office, kitchen, hall, bedroom]);
    let h = harness(Some(setup(all)));

    // Loading pinned the defaults into the stored setup.
    let stored = h.saved();
    assert_eq!(stored["lightNames"]["office-switch"], "Cortineiro do Office");
    assert_eq!(stored["lightNames"]["office-switch::2"], "Cortineiro do Quarto");
    assert_eq!(stored["lightRoomIds"]["office-switch::2"], "home:quarto");
    assert_eq!(stored["lightRoomIds"]["kitchen"], "home:Entrada");
    assert_eq!(stored["lightRoomIds"]["kitchen::3"], "home:Mesa de jantar");
    assert_eq!(stored["lightRoomIds"]["hall"], "home:Entrada");
    assert_eq!(h.store.saves.load(Ordering::SeqCst), 1);

    let rooms = h.home.rooms().await.unwrap();
    let names = |name: &str| {
        room(&rooms, name)
            .lights
            .iter()
            .map(|light| light.name.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(names("Office"), ["Trilho do Office", "Cortineiro do Office"]);
    assert_eq!(names("Quarto"), ["Cortineiro do Quarto", "Luz"]);
    assert_eq!(names("Entrada"), ["Luz da entrada", "Corredor"]);
    assert_eq!(names("Cozinha"), ["Cozinha"]);
    assert_eq!(names("Mesa de jantar"), ["Lustre da sala de jantar"]);
    assert!(light(&rooms, "office-switch::2").switch_only);
    assert!(!light(&rooms, "hall").switch_only);

    // A room the owner picked later wins over the default and is what gets stored.
    let (all_rooms, groups) = h.home.group_setup().unwrap();
    assert!(all_rooms.iter().any(|room| room.id == "home:Cozinha"));
    h.home
        .save_home_edits(
            &json!({"office-switch::2": "home:office"}),
            &json!({}),
            &serde_json::to_value(groups).unwrap(),
        )
        .unwrap();
    assert_eq!(h.saved()["lightRoomIds"], json!({"office-switch::2": "home:office"}));
    let rooms = h.home.rooms().await.unwrap();
    assert_eq!(room(&rooms, "Office").lights.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn edited_names_and_rooms_survive_the_defaults() {
    let mut kitchen = device("kitchen", "Cozinha", "kg", None);
    kitchen.channels = Some(
        (1..=3)
            .map(|dp| Channel {
                dp,
                name: format!("Cozinha {dp}"),
            })
            .collect(),
    );
    let mut saved = setup(homes(vec![kitchen, device("x", "Luz", "dj", Some(("r9", "Varanda")))]));
    saved.light_names = Some(Names::from([("kitchen".to_string(), "Minha entrada".to_string())]));
    saved.light_room_ids = Some(Names::from([("kitchen::2".to_string(), "home:r9".to_string())]));
    let h = harness(Some(saved));
    let stored = h.saved();
    assert_eq!(stored["lightNames"]["kitchen"], "Minha entrada");
    assert_eq!(stored["lightNames"]["kitchen::2"], "Cozinha");
    assert_eq!(stored["lightRoomIds"]["kitchen::2"], "home:r9");
    assert_eq!(stored["lightRoomIds"]["kitchen"], "home:Entrada");
}

#[tokio::test(start_paused = true)]
async fn malformed_commands_are_refused_before_any_device_call() {
    let mut saved = setup(basic_homes());
    saved.acs = vec![SavedAc {
        id: "ac-1".into(),
        name: "Ar Office".into(),
    }];
    let h = harness(Some(saved));
    for bad in [
        json!(null),
        json!("light.power"),
        json!([]),
        json!({"kind": "light.power", "deviceId": "light-1"}),
        json!({"kind": "light.power", "deviceId": "light-1", "on": "true"}),
        json!({"kind": "light.power", "deviceId": "  ", "on": true}),
        json!({"kind": "light.power", "deviceId": 7, "on": true}),
        json!({"kind": "light.brightness", "deviceId": "light-1", "brightness": 0}),
        json!({"kind": "light.brightness", "deviceId": "light-1", "brightness": 101}),
        json!({"kind": "light.brightness", "deviceId": "light-1", "brightness": 50.5}),
        json!({"kind": "light.temperature", "deviceId": "light-1", "temperature": -1}),
        json!({"kind": "light.color", "deviceId": "light-1", "color": "red"}),
        json!({"kind": "light.color", "deviceId": "light-1", "color": "#12345"}),
        json!({"kind": "ac.temperature", "deviceId": "ac-1", "temperature": 15}),
        json!({"kind": "ac.temperature", "deviceId": "ac-1", "temperature": 31}),
        json!({"kind": "ac.mode", "deviceId": "ac-1", "mode": "Aquecer"}),
        json!({"kind": "ac.fan", "deviceId": "ac-1", "fan": "Turbo"}),
        json!({"kind": "ac.turbo", "deviceId": "ac-1", "on": 1}),
        json!({"kind": "launch.missiles", "deviceId": "ac-1"}),
    ] {
        assert_eq!(
            h.home.command(&bad).await.unwrap_err(),
            "Invalid device command",
            "{bad}"
        );
    }
    assert!(h.lights.sets().is_empty() && h.lg.sets.lock().unwrap().is_empty());
    assert_eq!(h.lg.read_count.load(Ordering::SeqCst), 0);
    for good in [
        json!({"kind": "light.color", "deviceId": "light-1", "color": "#FFaa00"}),
        json!({"kind": "light.temperature", "deviceId": "light-1", "temperature": 0}),
        json!({"kind": "ac.mode", "deviceId": "ac-1", "mode": "Seco"}),
        json!({"kind": "ac.fan", "deviceId": "ac-1", "fan": "Média"}),
        json!({"kind": "ac.turbo", "deviceId": "ac-1", "on": true}),
    ] {
        h.home.command(&good).await.unwrap();
    }
    let none = harness(None);
    let error = none
        .home
        .command(&json!({"kind": "light.power", "deviceId": "light-1", "on": true}))
        .await
        .unwrap_err();
    assert_eq!(error, "Configure devices before sending commands");
}

#[tokio::test(start_paused = true)]
async fn the_typed_user_code_or_the_environment_one_is_used_for_qr_and_polling() {
    let h = harness(None);
    h.home.begin_login(Some("  typed-code ")).await.unwrap();
    h.home.discover().await.unwrap();
    assert_eq!(*h.login.started.lock().unwrap(), ["typed-code"]);
    assert_eq!(
        *h.login.polled.lock().unwrap(),
        [("fake-qr".to_string(), "typed-code".to_string())]
    );

    let fallback = harness(None);
    fallback.home.begin_login(Some("   ")).await.unwrap();
    *fallback.login.waiting.lock().unwrap() = true;
    assert_eq!(
        fallback.home.discover().await.unwrap_err(),
        "Aguardando leitura do QR code no Smart Life"
    );
    *fallback.login.waiting.lock().unwrap() = false;
    fallback.home.discover().await.unwrap();
    assert_eq!(*fallback.login.started.lock().unwrap(), ["env-user-code"]);
    assert!(fallback
        .login
        .polled
        .lock()
        .unwrap()
        .iter()
        .all(|(_, code)| code == "env-user-code"));

    let none = harness_with(None, Environment::default());
    assert_eq!(
        none.home.begin_login(None).await.unwrap_err(),
        "Smart Life user code required"
    );
    assert_eq!(none.home.discover().await.unwrap_err(), "Token LG não configurado");
}

#[tokio::test(start_paused = true)]
async fn credentials_are_saved_after_discovery_and_never_returned_to_the_renderer() {
    let h = harness(None);
    h.home.begin_login(Some("typed-code")).await.unwrap();
    let rooms = h.home.discover().await.unwrap();
    h.home.save(&json!({}), None).unwrap();
    let stored = h.saved();
    assert_eq!(
        (&stored["lgPat"], &stored["lgCountry"]),
        (&json!("fake-lg-pat"), &json!("BR"))
    );
    assert_eq!(stored["smartLifeUserCode"], "typed-code");
    assert_eq!(stored["smartLifeSession"]["refreshToken"], "fake-refresh");
    assert_eq!(
        (&stored["syncGuard"], &stored["groupLastState"], &stored["lightGroups"]),
        (&json!(true), &json!({}), &json!([]))
    );
    let shown = format!(
        "{}{}",
        serde_json::to_string(&rooms).unwrap(),
        serde_json::to_string(&h.home.status()).unwrap()
    );
    for secret in ["fake-lg-pat", "typed-code", "fake-access", "fake-refresh", "fake-key"] {
        assert!(!shown.contains(secret), "{secret} reached the renderer");
    }
    assert_eq!(
        h.home.status(),
        SetupStatus {
            configured: true,
            lg_token_configured: true,
            tuya_keys_configured: true,
            smart_life_user_code_configured: true,
            smart_life_connected: true,
            sync_guard: true
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_missing_session_is_reconnected_without_changing_saved_assignments() {
    let mut saved = setup(basic_homes());
    saved.light_room_ids = Some(Names::from([("light-1".to_string(), "home:r2".to_string())]));
    saved.smart_life_user_code = Some("saved-code".into());
    let h = harness(Some(saved));
    assert!(!h.home.status().smart_life_connected);
    assert_eq!(
        h.home.reconnect_smart_life().await.unwrap_err(),
        "Leia o QR code primeiro"
    );
    h.home.begin_login(None).await.unwrap();
    h.home.reconnect_smart_life().await.unwrap();
    assert_eq!(*h.login.started.lock().unwrap(), ["saved-code"]);
    let stored = h.saved();
    assert_eq!(stored["smartLifeSession"]["accessToken"], "fake-access");
    assert_eq!(stored["lightRoomIds"], json!({"light-1": "home:r2"}));
    assert_eq!(stored["smartLifeUserCode"], "saved-code");
    assert!(h.home.status().smart_life_connected);
    // The lights were restarted with the new session.
    assert_eq!(h.lights.restored.lock().unwrap().last(), Some(&(1, true)));
}

#[tokio::test(start_paused = true)]
async fn a_refreshed_session_and_new_addresses_are_written_to_the_setup() {
    let mut saved = setup(basic_homes());
    saved.smart_life_session = Some(session());
    let h = harness(Some(saved));
    h.home.ready().await;
    let shared = h.home.state().session.clone().unwrap();
    shared.lock().unwrap().access_token = "refreshed-access".into();
    h.home.session_changed();
    assert_eq!(h.saved()["smartLifeSession"]["accessToken"], "refreshed-access");

    let mut found = basic_homes();
    found[0].devices[0].ip = Some("192.168.15.9".into());
    h.home.addresses_changed(&found);
    assert_eq!(h.saved()["homes"][0]["devices"][0]["ip"], "192.168.15.9");

    // During a discovery the service holds other homes: they are not written over the saved ones.
    h.home.begin_login(None).await.unwrap();
    h.home.discover().await.unwrap();
    let saves = h.store.saves.load(Ordering::SeqCst);
    h.home.addresses_changed(&homes(vec![]));
    assert_eq!(h.store.saves.load(Ordering::SeqCst), saves);
}

#[tokio::test(start_paused = true)]
async fn saved_credentials_start_the_app_without_an_environment_and_old_files_use_it() {
    let mut saved = setup(basic_homes());
    saved.lg_pat = Some("saved-pat".into());
    saved.lg_country = Some("PT".into());
    saved.smart_life_user_code = Some("saved-code".into());
    let h = harness_with(Some(saved), Environment::default());
    assert_eq!(
        *h.lg_built_with.lock().unwrap(),
        [("saved-pat".to_string(), "PT".to_string())]
    );
    assert!(h.home.status().lg_token_configured && h.home.status().smart_life_user_code_configured);

    let old = harness(Some(setup(basic_homes())));
    assert_eq!(
        *old.lg_built_with.lock().unwrap(),
        [("fake-lg-pat".to_string(), "BR".to_string())]
    );

    let bare = harness_with(Some(setup(basic_homes())), Environment::default());
    assert!(bare.lg_built_with.lock().unwrap().is_empty());
    assert!(!bare.home.status().lg_token_configured);
    let rooms = bare.home.rooms().await.unwrap();
    assert!(rooms.iter().all(|room| room.acs.is_empty()));
}

#[test]
fn a_setup_that_is_not_one_is_an_error_at_start() {
    let store = Arc::new(MemoryStore::default());
    *store.value.lock().unwrap() = Some(json!({"homes": "nope"}));
    let result = HomeController::new(
        store,
        Arc::new(FakeLogin::default()),
        Arc::new(FakeLights::default()),
        Box::new(|_, _| None),
        Environment::default(),
        Arc::new(|_| {}),
        Box::new(|_| {}),
    );
    assert_eq!(result.err().as_deref(), Some("Saved setup invalid"));
}

#[test]
fn the_electron_setup_json_round_trips_unchanged() {
    let stored = json!({
        "homes": [{"id": "h", "name": "Casa", "devices": [{"id": "d", "name": "Luz", "category": "dj", "localKey": "fake-local-key",
            "homeId": "h", "roomId": "r", "roomName": "Office", "ip": "192.168.1.2", "version": "3.4", "online": true,
            "channels": [{"dp": 1, "name": "Luz"}], "cloudCodes": ["switch_led"], "dpMap": {"switch_led": 20}}]}],
        "acs": [{"id": "ac", "name": "Ar"}],
        "acRoomIds": {"ac": "h:r"}, "lightRoomIds": {}, "lightNames": {"d": "Abajur"},
        "lightGroups": [{"id": "group:h:r:x", "roomId": "h:r", "name": "Trilho", "memberIds": ["a", "b"]}],
        "groupLastState": {"group:h:r:x": {"on": true, "brightness": 40}},
        "syncGuard": false, "lgPat": "fake-pat", "lgCountry": "BR", "smartLifeUserCode": "fake-code",
        "smartLifeSession": {"endpoint": "https://example.invalid", "accessToken": "a", "refreshToken": "r", "expiresAt": 1797206903000i64, "uid": "u", "terminalId": "t"}
    });
    let parsed: SavedSetup = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), stored);
}

#[test]
fn a_group_target_holds_a_colour_or_a_temperature_never_both() {
    let patch = |value| serde_json::from_value::<LightPatch>(value).unwrap();
    let mut target = GroupTarget::default();
    merge_target(
        &mut target,
        &patch(json!({"on": true, "temperature": 30, "brightness": 60})),
    );
    merge_target(&mut target, &patch(json!({"color": "#ff0000"})));
    assert_eq!(
        target_patch(&target),
        patch(json!({"on": true, "brightness": 60, "color": "#ff0000"}))
    );
    merge_target(&mut target, &patch(json!({"temperature": 30})));
    assert_eq!(
        target_patch(&target),
        patch(json!({"on": true, "brightness": 60, "temperature": 30}))
    );
    // Saved by an earlier version with both.
    target.color = Some("#ff0000".into());
    assert_eq!(target_patch(&target).temperature, None);
}

#[tokio::test(start_paused = true)]
async fn a_reading_under_way_never_brings_the_previous_colour_back() {
    let h = harness(Some(setup(track_homes())));
    let colour = |color: &str| json!({"kind": "light.color", "deviceId": TRACK, "color": color});
    h.home.command(&colour("#ff0000")).await.unwrap();
    *h.lights.read_delay.lock().unwrap() = Duration::from_millis(50);

    // The popup reads the rooms while the owner picks another colour.
    let before = h.lights.sets().len();
    let blue = colour("#0000ff");
    let (rooms, command) = tokio::join!(h.home.rooms(), h.home.command(&blue));
    rooms.unwrap();
    command.unwrap();
    let sent: Vec<Option<String>> = h
        .lights
        .sets()
        .split_off(before)
        .into_iter()
        .map(|(_, patch)| patch.color)
        .collect();
    assert_eq!(sent, vec![Some("#0000ff".to_string()); 4]);
    assert_eq!(h.saved()["groupLastState"][TRACK], json!({"color": "#0000ff"}));
}
