//! The light service against scripted cloud, LAN and scanner. Ported from the "typed light
//! service" block of `src/main/tuya/tuya.test.ts`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::super::cloud::SmartLifeSession;
use super::*;

const KEY: &str = "abcdefghijklmnop";
const IP: &str = "192.168.1.20";

/// A queue of answers; the last one repeats.
struct Script<T: Clone>(Mutex<VecDeque<T>>);

impl<T: Clone> Script<T> {
    fn new(items: Vec<T>) -> Self {
        Self(Mutex::new(items.into()))
    }

    fn next(&self) -> T {
        let mut items = self.0.lock().unwrap();
        if items.len() > 1 {
            items.pop_front().unwrap()
        } else {
            items.front().cloned().expect("script must not be empty")
        }
    }

    fn set(&self, items: Vec<T>) {
        *self.0.lock().unwrap() = items.into();
    }
}

struct FakeCloud {
    homes: Vec<SmartLifeHome>,
    status: Script<Result<Status>>,
    online: Mutex<Option<bool>>,
    send: Script<Result<()>>,
    sent: Mutex<Vec<(String, Vec<Command>)>>,
    status_calls: AtomicUsize,
    invalidated: AtomicUsize,
    rate_limited: bool,
}

fn unavailable<T>() -> Result<T> {
    Err(CloudError::message("status unavailable"))
}

impl FakeCloud {
    fn new(homes: Vec<SmartLifeHome>) -> Self {
        Self {
            homes,
            status: Script::new(vec![unavailable()]),
            online: Mutex::new(None),
            send: Script::new(vec![Ok(())]),
            sent: Mutex::default(),
            status_calls: AtomicUsize::new(0),
            invalidated: AtomicUsize::new(0),
            rate_limited: false,
        }
    }

    fn with_status(self, answers: Vec<Value>) -> Self {
        self.status.set(
            answers
                .into_iter()
                .map(|value| Ok(value.as_object().unwrap().clone()))
                .collect(),
        );
        self
    }

    fn sent(&self) -> Vec<Value> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, commands)| {
                commands
                    .iter()
                    .map(|c| json!({"code": c.code, "value": c.value}))
                    .collect()
            })
            .collect()
    }
}

impl CloudApi for FakeCloud {
    fn list_homes<'a>(&'a self, _: &'a SharedSession) -> BoxFuture<'a, Result<Vec<SmartLifeHome>>> {
        Box::pin(async move { Ok(self.homes.clone()) })
    }

    fn register_homes(&self, _: &[SmartLifeHome]) {}

    fn device_status<'a>(&'a self, _: &'a SharedSession, _: &'a str) -> BoxFuture<'a, Result<Status>> {
        Box::pin(async move {
            self.status_calls.fetch_add(1, Ordering::SeqCst);
            self.status.next()
        })
    }

    fn device_online(&self, _: &str) -> Option<bool> {
        *self.online.lock().unwrap()
    }

    fn send_commands<'a>(
        &'a self,
        _: &'a SharedSession,
        id: &'a str,
        commands: &'a [Command],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push((id.to_string(), commands.to_vec()));
            self.send.next()
        })
    }

    fn invalidate_status(&self, _: &str) {
        self.invalidated.fetch_add(1, Ordering::SeqCst);
    }

    fn is_rate_limited(&self) -> bool {
        self.rate_limited
    }

    fn refresh_if_needed<'a>(&'a self, _: &'a SharedSession) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

type LanAnswer = std::result::Result<Dps, LanError>;

struct FakeLan {
    answers: Script<LanAnswer>,
    calls: Mutex<Vec<(LanDevice, Option<Dps>)>>,
    active: AtomicUsize,
    peak: AtomicUsize,
    delay: Duration,
}

fn dps(value: Value) -> Dps {
    value.as_object().unwrap().clone()
}

impl FakeLan {
    fn new(answers: Vec<LanAnswer>) -> Self {
        Self {
            answers: Script::new(answers),
            calls: Mutex::default(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            delay: Duration::ZERO,
        }
    }

    fn replying(values: Vec<Value>) -> Self {
        Self::new(values.into_iter().map(|value| Ok(dps(value))).collect())
    }

    fn versions(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(device, _)| device.version.as_str())
            .collect()
    }

    fn written(&self, call: usize) -> Value {
        Value::Object(
            self.calls.lock().unwrap()[call]
                .1
                .clone()
                .expect("that call was a read"),
        )
    }

    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl LanApi for FakeLan {
    fn request<'a>(&'a self, device: &'a LanDevice, dps: Option<&'a Dps>) -> BoxFuture<'a, LanAnswer> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((device.clone(), dps.cloned()));
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.answers.next()
        })
    }
}

#[derive(Default)]
struct FakeScanner {
    found: HashMap<String, LanAddress>,
    candidates: Vec<String>,
    probes: AtomicUsize,
}

impl FakeScanner {
    fn announcing(id: &str, version: Version) -> Self {
        let address = LanAddress {
            id: id.into(),
            ip: IP.into(),
            version: Some(version),
        };
        Self {
            found: HashMap::from([(id.to_string(), address)]),
            ..Default::default()
        }
    }
}

impl Scanner for FakeScanner {
    fn scan(&self) -> BoxFuture<'_, HashMap<String, LanAddress>> {
        Box::pin(async move { self.found.clone() })
    }

    fn probe(&self, _: Instant) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            self.probes.fetch_add(1, Ordering::SeqCst);
            self.candidates.clone()
        })
    }
}

fn session() -> SharedSession {
    Arc::new(Mutex::new(SmartLifeSession {
        endpoint: "https://example.invalid".into(),
        access_token: "fake-access-token".into(),
        refresh_token: "fake-refresh-token".into(),
        expires_at: i64::MAX,
        uid: "u".into(),
        terminal_id: "t".into(),
    }))
}

fn bulb(id: &str) -> SmartLifeDevice {
    SmartLifeDevice {
        id: id.into(),
        name: "Lamp".into(),
        category: "dj".into(),
        local_key: KEY.into(),
        home_id: "home".into(),
        ..Default::default()
    }
}

fn mapped(pairs: &[(&str, u32)]) -> Option<DpMap> {
    Some(pairs.iter().map(|(code, dp)| (code.to_string(), *dp)).collect())
}

fn home(device: SmartLifeDevice) -> Vec<SmartLifeHome> {
    vec![SmartLifeHome {
        id: "home".into(),
        name: "Casa".into(),
        devices: vec![device],
    }]
}

struct Rig {
    service: TuyaService,
    cloud: Arc<FakeCloud>,
    lan: Arc<FakeLan>,
    scanner: Arc<FakeScanner>,
    lines: Arc<Mutex<Vec<String>>>,
}

fn rig(cloud: FakeCloud, lan: FakeLan, scanner: FakeScanner) -> Rig {
    let (cloud, lan, scanner) = (Arc::new(cloud), Arc::new(lan), Arc::new(scanner));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    let log: Logger = Arc::new(move |line| sink.lock().unwrap().push(line.to_string()));
    Rig {
        service: TuyaService::new(cloud.clone(), lan.clone(), scanner.clone(), log),
        cloud,
        lan,
        scanner,
        lines,
    }
}

/// Discovery of the cloud's home, as most tests start.
async fn discovered(cloud: FakeCloud, lan: FakeLan, scanner: FakeScanner) -> Rig {
    let rig = rig(cloud, lan, scanner);
    rig.service.discover(session()).await.unwrap();
    rig
}

fn patch(value: Value) -> LightPatch {
    serde_json::from_value(value).unwrap()
}

fn shown(state: &LightState) -> Value {
    serde_json::to_value(state).unwrap()
}

fn no_power() -> Value {
    json!({"on": false, "online": false, "reason": "sem energia ou fora da rede"})
}

/// Lets a LAN retry started in the background finish.
async fn background() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

fn offline_error() -> CloudError {
    CloudError::message("Smart Life device request rejected code=2001 msg=device is offline")
}

#[tokio::test(start_paused = true)]
async fn a_cloud_offline_device_is_neither_probed_nor_commanded_and_never_shown_as_on() {
    let mut device = bulb("light-1");
    device.ip = Some(IP.into());
    device.online = Some(false);
    let cloud = FakeCloud::new(vec![]).with_status(vec![json!({"switch_led": true})]);
    *cloud.online.lock().unwrap() = Some(false);
    let rig = rig(
        cloud,
        FakeLan::replying(vec![json!({"1": true})]),
        FakeScanner::announcing("light-1", Version::V33),
    );
    rig.service.restore(home(device), Some(session())).await;
    assert_eq!(shown(&rig.service.get_state("light-1").await), no_power());
    assert_eq!(
        shown(
            &rig.service
                .set_light("light-1", &patch(json!({"on": true})))
                .await
                .unwrap()
        ),
        no_power()
    );
    assert_eq!(rig.lan.count(), 0);
    assert!(rig.cloud.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_saved_offline_device_stays_off_the_lan_until_the_cloud_confirms_it_online() {
    let mut device = bulb("light-1");
    device.ip = Some(IP.into());
    device.online = Some(false);
    let rig = rig(
        FakeCloud::new(vec![]),
        FakeLan::replying(vec![json!({"1": true})]),
        FakeScanner::default(),
    );
    rig.service.restore(home(device), Some(session())).await;
    assert_eq!(shown(&rig.service.get_state("light-1").await), no_power());
    assert_eq!(
        shown(
            &rig.service
                .set_light("light-1", &patch(json!({"on": true})))
                .await
                .unwrap()
        ),
        no_power()
    );
    assert_eq!(rig.lan.count(), 0);
    assert_eq!(rig.scanner.probes.load(Ordering::SeqCst), 0);
    assert!(rig.cloud.sent().is_empty());

    rig.cloud.status.set(vec![Ok(dps(json!({"switch_led": true})))]);
    *rig.cloud.online.lock().unwrap() = Some(true);
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": true, "online": true})
    );
    assert_eq!(rig.lan.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn cloud_code_2001_is_offline_and_the_bundle_is_not_retried() {
    let mut device = bulb("light-1");
    device.local_key = String::new();
    let cloud = FakeCloud::new(vec![]).with_status(vec![json!({"switch_led": true})]);
    cloud.send.set(vec![Err(offline_error())]);
    let rig = rig(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default());
    rig.service.restore(home(device), Some(session())).await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true, "brightness": 50})))
        .await
        .unwrap();
    assert_eq!(shown(&state), no_power());
    assert_eq!(rig.cloud.sent().len(), 1);
    assert_eq!(shown(&rig.service.get_state("light-1").await), no_power());
}

#[tokio::test(start_paused = true)]
async fn failed_lan_attempts_back_off_and_keep_the_version_that_answered() {
    let mut device = bulb("light-1");
    device.ip = Some(IP.into());
    let lan = FakeLan::new(vec![Ok(dps(json!({"1": true}))), Err(LanError::Offline)]);
    let rig = rig(
        FakeCloud::new(vec![]),
        lan,
        FakeScanner::announcing("light-1", Version::V33),
    );
    rig.service.restore(home(device), Some(session())).await;
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": true, "online": true})
    );
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": false, "online": false})
    );
    assert_eq!(rig.lan.versions(), ["3.3", "3.3"]);
    rig.service.get_state("light-1").await;
    assert_eq!(rig.lan.count(), 2, "no LAN attempt while backing off");
    tokio::time::advance(Duration::from_millis(5000)).await;
    rig.service.get_state("light-1").await;
    background().await;
    assert_eq!(rig.lan.versions(), ["3.3", "3.3", "3.3"]);
    // The second failure doubles the wait.
    tokio::time::advance(Duration::from_millis(5000)).await;
    rig.service.get_state("light-1").await;
    background().await;
    assert_eq!(rig.lan.count(), 3);
    tokio::time::advance(Duration::from_millis(5000)).await;
    rig.service.get_state("light-1").await;
    background().await;
    assert_eq!(rig.lan.count(), 4);
}

#[tokio::test(start_paused = true)]
async fn after_a_lan_failure_nobody_waits_for_the_lan_and_it_is_found_again_in_the_background() {
    let mut device = bulb("light-1");
    device.ip = Some(IP.into());
    let cloud = FakeCloud::new(vec![]).with_status(vec![json!({"switch_led": true})]);
    *cloud.online.lock().unwrap() = Some(true);
    let mut lan = FakeLan::new(vec![Err(LanError::Offline)]);
    lan.delay = Duration::from_millis(1500);
    let rig = rig(cloud, lan, FakeScanner::announcing("light-1", Version::V35));
    rig.service.restore(home(device), Some(session())).await;
    rig.service.get_state("light-1").await;
    assert_eq!(rig.lan.count(), 3, "the first read tries every version");

    // The back-off is over, so the LAN may be tried again, but not at the caller's expense.
    tokio::time::advance(Duration::from_secs(6)).await;
    let reads = rig.cloud.status_calls.load(Ordering::SeqCst);
    let started = Instant::now();
    let on = patch(json!({"on": true}));
    let state = rig.service.set_light("light-1", &on).await.unwrap();
    assert!(state.on && state.via_cloud);
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(rig.lan.count(), 3);
    assert_eq!(
        rig.cloud.status_calls.load(Ordering::SeqCst),
        reads + 1,
        "only the confirming read"
    );

    rig.lan.answers.set(vec![Ok(dps(json!({"20": true})))]);
    assert!(rig.service.get_state("light-1").await.via_cloud);
    assert_eq!(started.elapsed(), Duration::ZERO);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(rig.lan.count(), 4);
    assert!(!rig.service.get_state("light-1").await.via_cloud, "back on the LAN");
}

#[tokio::test(start_paused = true)]
async fn only_one_lan_request_per_device_is_in_flight() {
    let mut device = bulb("light-1");
    device.ip = Some(IP.into());
    let mut lan = FakeLan::replying(vec![json!({"1": true})]);
    lan.delay = Duration::from_millis(50);
    let rig = rig(
        FakeCloud::new(vec![]),
        lan,
        FakeScanner::announcing("light-1", Version::V33),
    );
    rig.service.restore(home(device), None).await;
    let (first, second) = tokio::join!(rig.service.get_state("light-1"), rig.service.get_state("light-1"));
    assert_eq!(shown(&first), json!({"on": true, "online": true}));
    assert_eq!(shown(&second), json!({"on": true, "online": true}));
    assert_eq!(rig.lan.count(), 2);
    assert_eq!(rig.lan.peak.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn power_off_is_sent_alone_and_a_rejected_bundle_is_retried_one_command_at_a_time() {
    let mut device = bulb("light-1");
    device.local_key = String::new();
    let cloud = FakeCloud::new(vec![]).with_status(vec![json!({"switch_led": false, "bright_value_v2": 505})]);
    cloud
        .send
        .set(vec![Err(CloudError::message("bundle rejected")), Ok(())]);
    let rig = rig(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default());
    rig.service.restore(home(device), Some(session())).await;
    // The cloud took the commands but its status still trails after the retry.
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true, "brightness": 50})))
        .await
        .unwrap();
    assert_eq!(
        shown(&state),
        json!({"on": true, "brightness": 50, "online": true, "viaCloud": true, "unconfirmed": true})
    );
    assert!(rig.cloud.status_calls.load(Ordering::SeqCst) >= 2);
    assert_eq!(rig.cloud.invalidated.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig.cloud.sent(),
        [
            json!([{"code": "switch_led", "value": true}, {"code": "bright_value_v2", "value": 505}]),
            json!([{"code": "switch_led", "value": true}]),
            json!([{"code": "bright_value_v2", "value": 505}]),
        ]
    );
    assert!(rig
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("step=cloud-confirm result=lag")));

    rig.cloud.sent.lock().unwrap().clear();
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": false, "brightness": 20})))
        .await
        .unwrap();
    assert!(!state.on && state.online);
    assert_eq!(rig.cloud.sent()[0], json!([{"code": "switch_led", "value": false}]));
}

#[tokio::test(start_paused = true)]
async fn the_last_known_state_is_shown_as_stale_while_rate_limited() {
    let mut device = bulb("light");
    device.local_key = String::new();
    let mut cloud = FakeCloud::new(vec![]);
    cloud.rate_limited = true;
    cloud
        .status
        .set(vec![Ok(dps(json!({"switch_led": true}))), Err(CloudError::RateLimited)]);
    let rig = rig(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default());
    rig.service.restore(home(device), Some(session())).await;
    assert_eq!(
        shown(&rig.service.get_state("light").await),
        json!({"on": true, "online": true, "viaCloud": true})
    );
    assert_eq!(
        shown(&rig.service.get_state("light").await),
        json!({"on": true, "online": true, "viaCloud": true, "stale": true})
    );
}

#[tokio::test(start_paused = true)]
async fn a_rate_limit_while_commanding_is_reported_to_the_caller() {
    let mut device = bulb("light");
    device.local_key = String::new();
    let cloud = FakeCloud::new(vec![]);
    cloud.send.set(vec![Err(CloudError::RateLimited)]);
    let rig = rig(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default());
    rig.service.restore(home(device), Some(session())).await;
    assert_eq!(
        rig.service.set_light("light", &patch(json!({"on": true}))).await,
        Err(CloudError::RateLimited)
    );
}

#[tokio::test(start_paused = true)]
async fn failures_are_logged_with_device_context_and_without_keys_or_tokens() {
    let mut device = bulb("light-1");
    device.ip = Some(IP.into());
    device.version = Some("3.5".into());
    let cloud = FakeCloud::new(vec![]);
    cloud
        .status
        .set(vec![Err(CloudError::message("cloud unavailable fake-access-token"))]);
    cloud
        .send
        .set(vec![Err(CloudError::message("cloud control unavailable"))]);
    let lan = FakeLan::new(vec![Err(LanError::Protocol(
        super::super::protocol::ProtocolError::InvalidSignature,
    ))]);
    let rig = rig(cloud, lan, FakeScanner::announcing("light-1", Version::V35));
    rig.service.restore(home(device), Some(session())).await;
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": false, "online": false})
    );
    assert_eq!(
        shown(
            &rig.service
                .set_light("light-1", &patch(json!({"on": true})))
                .await
                .unwrap()
        ),
        json!({"on": false, "online": false})
    );
    let lines = rig.lines.lock().unwrap().join("\n");
    assert!(
        lines.contains("Tuya id=light-1 ip=192.168.1.20 v=3.5 err=Invalid Tuya signature"),
        "{lines}"
    );
    assert!(lines.contains("cloud unavailable [redacted]"));
    assert!(lines.contains("cloud control unavailable"));
    assert!(!lines.contains(KEY) && !lines.contains("fake-access-token"));

    rig.service
        .log_failure("x", None, &format!("bad key {KEY}\nsecond line"));
    assert_eq!(
        rig.lines.lock().unwrap().last().unwrap(),
        "Tuya id=x ip=unknown v=unknown err=bad key [redacted] second line"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cloud_switch_is_not_claimed_changed_when_status_cannot_confirm_it() {
    let mut device = bulb("light-1");
    device.local_key = String::new();
    let rig = discovered(
        FakeCloud::new(home(device)),
        FakeLan::replying(vec![json!({})]),
        FakeScanner::default(),
    )
    .await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true})))
        .await
        .unwrap();
    assert_eq!(shown(&state), json!({"on": false, "online": false}));
    assert_eq!(rig.cloud.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_cloud_command_is_confirmed_by_the_second_status_read_when_the_first_trails() {
    let mut device = bulb("light-1");
    device.local_key = String::new();
    // Read 1 is the reachability check before the command, read 2 the stale status, read 3 the fresh one.
    let cloud = FakeCloud::new(home(device)).with_status(vec![
        json!({"switch_led": false}),
        json!({"switch_led": false}),
        json!({"switch_led": true}),
    ]);
    let rig = discovered(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    let started = Instant::now();
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true})))
        .await
        .unwrap();
    assert_eq!(shown(&state), json!({"on": true, "online": true, "viaCloud": true}));
    assert_eq!(rig.cloud.status_calls.load(Ordering::SeqCst), 3);
    assert_eq!(rig.cloud.invalidated.load(Ordering::SeqCst), 1);
    assert_eq!(started.elapsed(), Duration::from_millis(800));
}

#[tokio::test(start_paused = true)]
async fn the_cloud_wan_address_is_ignored_and_a_verified_probe_candidate_is_used() {
    let mut device = bulb("light-1");
    device.ip = Some("203.0.113.10".into());
    let scanner = FakeScanner {
        candidates: vec!["192.168.15.9".into()],
        ..Default::default()
    };
    let rig = rig(
        FakeCloud::new(home(device)),
        FakeLan::replying(vec![json!({"1": true})]),
        scanner,
    );
    let changed = Arc::new(AtomicUsize::new(0));
    let counter = changed.clone();
    rig.service.on_addresses_changed(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let homes = rig.service.discover(session()).await.unwrap();
    assert_eq!(homes[0].devices[0].ip.as_deref(), Some("192.168.15.9"));
    assert_eq!(homes[0].devices[0].version.as_deref(), Some("3.3"));
    assert!(rig
        .lan
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|(device, _)| device.ip == "192.168.15.9"));
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": true, "online": true})
    );
    assert!(rig.service.has_lan("light-1"));
    assert_eq!(changed.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn smart_life_status_and_commands_are_used_when_the_lan_is_absent() {
    let mut device = bulb("switch");
    device.category = "kg".into();
    device.ip = Some("198.51.100.23".into());
    let cloud = FakeCloud::new(home(device)).with_status(vec![json!({"switch_1": true})]);
    let rig = rig(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default());
    let homes = rig.service.discover(session()).await.unwrap();
    assert_eq!(homes[0].devices[0].ip, None);
    let expected = json!({"on": true, "online": true, "viaCloud": true});
    assert_eq!(shown(&rig.service.get_state("switch").await), expected);
    assert_eq!(
        shown(
            &rig.service
                .set_light("switch", &patch(json!({"on": true})))
                .await
                .unwrap()
        ),
        expected
    );
    assert_eq!(rig.cloud.sent(), [json!([{"code": "switch_1", "value": true}])]);
    assert_eq!(rig.lan.count(), 0);
    assert!(!rig.service.has_lan("switch"));
}

#[tokio::test(start_paused = true)]
async fn a_failed_3_5_lan_set_falls_back_to_smart_life() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[("switch_led", 20)]);
    let cloud = FakeCloud::new(home(device)).with_status(vec![json!({"switch_led": true})]);
    let rig = discovered(
        cloud,
        FakeLan::new(vec![Err(LanError::Offline)]),
        FakeScanner::announcing("light-1", Version::V35),
    )
    .await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true})))
        .await
        .unwrap();
    assert_eq!(shown(&state), json!({"on": true, "online": true, "viaCloud": true}));
    assert_eq!(rig.cloud.sent(), [json!([{"code": "switch_led", "value": true}])]);
    assert_eq!(rig.lan.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_reset_3_5_connection_is_renegotiated_before_any_cloud_fallback() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[("switch_led", 20)]);
    let lan = FakeLan::new(vec![
        Err(LanError::Reset),
        Ok(dps(json!({}))),
        Ok(dps(json!({"20": true}))),
    ]);
    let rig = discovered(
        FakeCloud::new(home(device)),
        lan,
        FakeScanner::announcing("light-1", Version::V35),
    )
    .await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true})))
        .await
        .unwrap();
    assert_eq!(shown(&state), json!({"on": true, "online": true}));
    assert_eq!(rig.lan.versions(), ["3.5", "3.5", "3.5"]);
    assert!(rig.cloud.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_saved_wan_address_is_removed_and_the_corrected_setup_is_handed_back() {
    let mut device = bulb("switch");
    device.category = "kg".into();
    device.ip = Some("192.0.2.44".into());
    let rig = rig(
        FakeCloud::new(vec![]),
        FakeLan::replying(vec![json!({})]),
        FakeScanner::default(),
    );
    let saved = Arc::new(Mutex::new(Vec::new()));
    let sink = saved.clone();
    rig.service
        .on_addresses_changed(move |homes| sink.lock().unwrap().push(homes.to_vec()));
    rig.service.restore(home(device), None).await;
    assert_eq!(rig.service.homes()[0].devices[0].ip, None);
    assert_eq!(saved.lock().unwrap().last().unwrap()[0].devices[0].ip, None);
}

#[tokio::test(start_paused = true)]
async fn an_announced_light_that_never_answers_is_offline_after_all_three_versions() {
    let rig = rig(
        FakeCloud::new(home(bulb("light-1"))),
        FakeLan::new(vec![Err(LanError::Offline)]),
        FakeScanner::announcing("light-1", Version::V33),
    );
    let homes = rig.service.discover(session()).await.unwrap();
    assert_eq!(homes[0].devices[0].ip.as_deref(), Some(IP));
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": false, "online": false})
    );
    assert_eq!(rig.lan.versions(), ["3.3", "3.4", "3.5"]);
}

#[tokio::test(start_paused = true)]
async fn light_data_points_are_written_and_the_resulting_state_is_read() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[("switch_led", 1), ("bright_value", 3)]);
    let lan = FakeLan::replying(vec![json!({}), json!({"1": true, "3": 140})]);
    let rig = discovered(
        FakeCloud::new(home(device)),
        lan,
        FakeScanner::announcing("light-1", Version::V33),
    )
    .await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true, "brightness": 50})))
        .await
        .unwrap();
    assert_eq!(shown(&state), json!({"on": true, "online": true, "brightness": 50}));
    assert_eq!(rig.lan.written(0), json!({"1": true, "3": 140}));
}

#[tokio::test(start_paused = true)]
async fn a_mapped_v2_bulb_uses_v2_data_points_scaling_and_16_bit_hsv() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[
        ("switch_led", 20),
        ("work_mode", 21),
        ("bright_value_v2", 22),
        ("temp_value_v2", 23),
        ("colour_data_v2", 24),
    ]);
    let lan = FakeLan::replying(vec![
        json!({}),
        json!({"20": true, "22": 505, "23": 500, "24": "000003e803e8"}),
    ]);
    let rig = discovered(
        FakeCloud::new(home(device)),
        lan,
        FakeScanner::announcing("light-1", Version::V35),
    )
    .await;
    let wanted = json!({"on": true, "brightness": 50, "temperature": 50, "color": "#ff0000"});
    let state = rig.service.set_light("light-1", &patch(wanted)).await.unwrap();
    assert_eq!(
        shown(&state),
        json!({"on": true, "online": true, "brightness": 50, "temperature": 50, "color": "#ff0000"})
    );
    assert_eq!(
        rig.lan.written(0),
        json!({"20": true, "21": "colour", "23": 500, "24": "000003e801f4"})
    );
}

#[tokio::test(start_paused = true)]
async fn quantized_colour_and_one_step_rounding_still_confirm() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[
        ("switch_led", 20),
        ("bright_value_v2", 22),
        ("temp_value_v2", 23),
        ("colour_data_v2", 24),
    ]);
    let lan = FakeLan::replying(vec![
        json!({}),
        json!({"20": true, "22": 505, "23": 504, "24": "00ef03e80161"}),
    ]);
    let rig = discovered(
        FakeCloud::new(home(device)),
        lan,
        FakeScanner::announcing("light-1", Version::V35),
    )
    .await;
    let wanted = json!({"on": true, "brightness": 51, "temperature": 51, "color": "#00015a"});
    let state = rig.service.set_light("light-1", &patch(wanted)).await.unwrap();
    assert_eq!(
        shown(&state),
        json!({"on": true, "online": true, "brightness": 50, "temperature": 50, "color": "#0004ff"})
    );
    assert_eq!(
        rig.lan.written(0),
        json!({"20": true, "21": "colour", "23": 510, "24": "00ef03e801fe"})
    );
    assert!(rig.cloud.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_legacy_bulb_uses_8_bit_rgb_colour_and_0_to_255_temperature() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[
        ("switch_led", 1),
        ("work_mode", 2),
        ("temp_value", 4),
        ("colour_data", 5),
    ]);
    let lan = FakeLan::replying(vec![json!({}), json!({"1": true, "4": 128, "5": "ff00000000ffff"})]);
    let rig = discovered(
        FakeCloud::new(home(device)),
        lan,
        FakeScanner::announcing("light-1", Version::V33),
    )
    .await;
    let state = rig
        .service
        .set_light(
            "light-1",
            &patch(json!({"on": true, "temperature": 50, "color": "#ff0000"})),
        )
        .await
        .unwrap();
    assert_eq!(
        (state.on, state.temperature, state.color.as_deref()),
        (true, Some(50), Some("#ff0000"))
    );
    assert_eq!(
        rig.lan.written(0),
        json!({"1": true, "2": "colour", "4": 128, "5": "ff00000000ffff"})
    );
}

#[tokio::test(start_paused = true)]
async fn v2_is_inferred_from_data_point_20_when_discovery_gave_no_specification() {
    let lan = FakeLan::replying(vec![
        json!({"20": false, "22": 10}),
        json!({}),
        json!({"20": true, "22": 505}),
    ]);
    let rig = discovered(
        FakeCloud::new(home(bulb("light-1"))),
        lan,
        FakeScanner::announcing("light-1", Version::V33),
    )
    .await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true, "brightness": 50})))
        .await
        .unwrap();
    assert_eq!((state.on, state.brightness), (true, Some(50)));
    assert_eq!(rig.lan.written(1), json!({"20": true, "22": 505}));
}

#[tokio::test(start_paused = true)]
async fn the_cloud_is_tried_at_once_when_the_lan_reply_does_not_show_the_change() {
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[("switch_led", 20)]);
    let cloud = FakeCloud::new(home(device)).with_status(vec![json!({"switch_led": true})]);
    let lan = FakeLan::replying(vec![json!({}), json!({"20": false})]);
    let rig = discovered(cloud, lan, FakeScanner::announcing("light-1", Version::V35)).await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"on": true})))
        .await
        .unwrap();
    assert!(state.on && state.via_cloud);
    assert_eq!(rig.cloud.sent().len(), 1);
    assert!(rig
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("step=lan-set") && line.contains("not confirmed")));
}

#[tokio::test(start_paused = true)]
async fn the_cloud_fallback_scales_v2_colour_and_brightness() {
    let mut device = bulb("light-1");
    device.cloud_codes = Some(
        ["switch_led", "bright_value_v2", "work_mode", "colour_data_v2"]
            .map(String::from)
            .to_vec(),
    );
    device.dp_map = mapped(&[("switch_led", 20), ("bright_value_v2", 22), ("colour_data_v2", 24)]);
    let cloud = FakeCloud::new(home(device)).with_status(vec![
        json!({"switch_led": true, "bright_value_v2": 505, "colour_data_v2": "{\"h\":0,\"s\":1000,\"v\":1000}"}),
    ]);
    let rig = discovered(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    let state = rig
        .service
        .set_light(
            "light-1",
            &patch(json!({"on": true, "brightness": 50, "color": "#ff0000"})),
        )
        .await
        .unwrap();
    assert_eq!(
        shown(&state),
        json!({"on": true, "online": true, "brightness": 50, "color": "#ff0000", "viaCloud": true})
    );
    assert_eq!(
        rig.cloud.sent(),
        [json!([
            {"code": "switch_led", "value": true},
            {"code": "work_mode", "value": "colour"}, {"code": "colour_data_v2", "value": "{\"h\":0,\"s\":1000,\"v\":500}"}
        ])]
    );
}

#[tokio::test(start_paused = true)]
async fn a_function_the_device_does_not_list_is_not_sent() {
    let mut device = bulb("light-1");
    device.local_key = String::new();
    device.cloud_codes = Some(vec!["switch_led".to_string()]);
    let cloud = FakeCloud::new(home(device)).with_status(vec![json!({"switch_led": true})]);
    let rig = discovered(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"brightness": 50})))
        .await
        .unwrap();
    assert_eq!(shown(&state), json!({"on": false, "online": false}));
    assert!(rig.cloud.sent().is_empty());
    assert!(rig
        .lines
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("Smart Life function unavailable: bright_value_v2/bright_value")));
}

#[tokio::test(start_paused = true)]
async fn protocol_versions_are_retried_and_each_gang_uses_its_own_data_point() {
    let mut device = bulb("switch");
    device.name = "Office".into();
    device.category = "kg".into();
    device.channels = Some(vec![
        Channel {
            dp: 1,
            name: "Office".into(),
        },
        Channel {
            dp: 2,
            name: "Cortineiro".into(),
        },
    ]);
    let lan = FakeLan::new(vec![
        Err(LanError::Offline),
        Ok(dps(json!({"1": false, "2": true, "3": false}))),
    ]);
    let rig = rig(
        FakeCloud::new(home(device)),
        lan,
        FakeScanner::announcing("switch", Version::V33),
    );
    let homes = rig.service.discover(session()).await.unwrap();
    let names: Vec<(u32, &str)> = homes[0].devices[0]
        .channels
        .as_ref()
        .unwrap()
        .iter()
        .map(|c| (c.dp, c.name.as_str()))
        .collect();
    assert_eq!(names, [(1, "Office"), (2, "Cortineiro"), (3, "Office 3")]);
    assert_eq!(homes[0].devices[0].version.as_deref(), Some("3.3"));
    assert_eq!(&rig.lan.versions()[..2], ["3.3", "3.4"]);
    assert!(rig
        .lines
        .lock()
        .unwrap()
        .contains(&format!("Tuya id=switch ip={IP} v=3.3 err=Tuya device offline")));
    assert_eq!(
        shown(&rig.service.get_state("switch::2").await),
        json!({"on": true, "online": true})
    );

    rig.lan.answers.set(vec![Ok(dps(json!({"1": false, "2": false})))]);
    rig.service
        .set_light("switch::2", &patch(json!({"on": false})))
        .await
        .unwrap();
    let calls = rig.lan.count();
    assert_eq!(rig.lan.written(calls - 2), json!({"2": false}));
    assert_eq!(rig.lan.versions().last(), Some(&"3.4"));
}

#[tokio::test(start_paused = true)]
async fn a_switch_refuses_what_only_a_bulb_can_do() {
    let mut device = bulb("switch");
    device.category = "kg".into();
    device.local_key = String::new();
    let rig = discovered(
        FakeCloud::new(home(device)),
        FakeLan::replying(vec![json!({})]),
        FakeScanner::default(),
    )
    .await;
    for (wanted, message) in [
        (json!({"brightness": 50}), "Brightness unsupported by switch"),
        (json!({"temperature": 50}), "Temperature unsupported by switch"),
        (json!({"color": "#ff0000"}), "Color unsupported by switch"),
    ] {
        assert_eq!(
            rig.service
                .set_light("switch", &patch(wanted))
                .await
                .unwrap_err()
                .to_string(),
            message
        );
    }
    assert_eq!(
        shown(
            &rig.service
                .set_light("ghost", &patch(json!({"on": true})))
                .await
                .unwrap()
        ),
        json!({"on": false, "online": false})
    );
}

#[tokio::test(start_paused = true)]
async fn a_scan_of_slow_hosts_that_are_not_the_device_ends_within_the_budget() {
    let candidates: Vec<String> = (1..=254).map(|host| format!("192.168.15.{host}")).collect();
    let mut lan = FakeLan::new(vec![Err(LanError::Offline)]);
    lan.delay = Duration::from_millis(1500);
    let rig = rig(
        FakeCloud::new(home(bulb("light-1"))),
        lan,
        FakeScanner {
            candidates,
            ..Default::default()
        },
    );
    let started = Instant::now();
    rig.service.discover(session()).await.unwrap();
    assert!(started.elapsed() <= RESOLVE_BUDGET);
    assert!(rig.lan.count() < 20);
    assert_eq!(
        shown(&rig.service.get_state("light-1").await),
        json!({"on": false, "online": false})
    );
}

#[test]
fn colours_convert_both_ways_like_the_typescript() {
    assert_eq!(Hsv::parse("#ff0000").unwrap().dp(false), "000003e803e8");
    assert_eq!(Hsv::parse("#FF0000").unwrap().dp(true), "ff00000000ffff");
    assert_eq!(Hsv::parse("#00015a").unwrap().dp(false), "00ef03e80161");
    assert_eq!(Hsv::parse("#ffffff").unwrap().dp(false), "0000000003e8");
    assert_eq!(Hsv::parse("#000000").unwrap().dp(false), "000000000000");
    assert!(Hsv::parse("red").is_none());
    assert_eq!(decode_hsv("000003e803e8").as_deref(), Some("#ff0000"));
    assert_eq!(decode_hsv("00ef03e80161").as_deref(), Some("#00025a"));
    assert_eq!(decode_hsv("FF00000000ffff").as_deref(), Some("#ff0000"));
    assert_eq!(decode_hsv("007803e803e8").as_deref(), Some("#00ff00"));
    assert_eq!(decode_hsv("nonsense"), None);
}

#[test]
fn scaling_matches_each_data_point_range() {
    assert_eq!(
        (
            scale(50.0, "bright_value_v2", true),
            scale(505.0, "bright_value_v2", false)
        ),
        (505, 50)
    );
    assert_eq!(
        (scale(50.0, "bright_value", true), scale(140.0, "bright_value", false)),
        (140, 50)
    );
    assert_eq!(
        (scale(51.0, "temp_value_v2", true), scale(504.0, "temp_value_v2", false)),
        (510, 50)
    );
    assert_eq!(
        (scale(50.0, "temp_value", true), scale(128.0, "temp_value", false)),
        (128, 50)
    );
    assert_eq!(
        (
            scale(150.0, "bright_value_v2", true),
            scale(-5.0, "bright_value_v2", true)
        ),
        (1000, 10)
    );
}

#[test]
fn confirmation_needs_a_live_reading_that_shows_the_change() {
    let on = LightState::lit(true);
    assert!(confirms(&on, &patch(json!({"on": true}))));
    assert!(!confirms(&on, &patch(json!({"on": false}))));
    assert!(!confirms(
        &LightState {
            stale: true,
            ..on.clone()
        },
        &patch(json!({"on": true}))
    ));
    assert!(!confirms(
        &LightState {
            unconfirmed: true,
            ..on.clone()
        },
        &patch(json!({"on": true}))
    ));
    assert!(!confirms(&LightState::unknown(), &patch(json!({"on": false}))));
    let dimmed = LightState {
        brightness: Some(50),
        ..on.clone()
    };
    assert!(confirms(&dimmed, &patch(json!({"brightness": 51}))));
    assert!(!confirms(&dimmed, &patch(json!({"brightness": 52}))));
    assert!(!confirms(&on, &patch(json!({"brightness": 50}))));
    let coloured = LightState {
        color: Some("#00025A".into()),
        ..on
    };
    assert!(confirms(&coloured, &patch(json!({"color": "#00025a"}))));
    assert!(confirms(&coloured, &patch(json!({"color": "#00015a"}))));
    assert!(!confirms(&coloured, &patch(json!({"color": "#ff0000"}))));
}

#[test]
fn light_ids_name_a_device_and_a_channel() {
    assert_eq!(channel("abc"), ("abc", 1));
    assert_eq!(channel("abc::2"), ("abc", 2));
    assert_eq!(channel("a::b::3"), ("a::b", 3));
    assert_eq!(channel("abc::x"), ("abc::x", 1));
    assert_eq!(
        (light_id("abc", 1), light_id("abc", 2)),
        ("abc".to_string(), "abc::2".to_string())
    );
}

/// A bulb the cloud shows in a colour, at 40 %.
fn coloured() -> FakeCloud {
    let device = SmartLifeDevice {
        local_key: String::new(),
        ..bulb("light-1")
    };
    FakeCloud::new(home(device)).with_status(vec![json!({
        "switch_led": true, "work_mode": "colour", "bright_value_v2": 1000,
        "colour_data_v2": "{\"h\":210,\"s\":600,\"v\":400}"
    })])
}

#[tokio::test(start_paused = true)]
async fn brightness_keeps_the_colour_and_a_colour_keeps_the_brightness() {
    let rig = discovered(coloured(), FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    let shown = rig.service.get_state("light-1").await;
    assert_eq!(
        shown.brightness,
        Some(40),
        "the colour's own brightness, not the white one"
    );
    assert_eq!(shown.color.as_deref(), Some("#66b3ff"));

    let change = |value| {
        let service = rig.service.clone();
        async move { service.set_light("light-1", &patch(value)).await.unwrap() }
    };
    // The status keeps trailing: each change builds on the one before it all the same.
    change(json!({"brightness": 80})).await;
    change(json!({"color": "#ff0000"})).await;
    change(json!({"temperature": 50})).await;
    let colour = |h: i64, s: i64, v: i64| {
        json!([
            {"code": "work_mode", "value": "colour"},
            {"code": "colour_data_v2", "value": format!(r#"{{"h":{h},"s":{s},"v":{v}}}"#)}
        ])
    };
    assert_eq!(
        rig.cloud.sent(),
        [
            colour(210, 600, 800),
            colour(0, 1000, 800),
            json!([
                {"code": "work_mode", "value": "white"},
                {"code": "bright_value_v2", "value": 802},
                {"code": "temp_value_v2", "value": 500}
            ])
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn brightness_keeps_the_colour_over_the_lan() {
    let before = json!({"20": true, "21": "colour", "22": 1000, "24": "00d202580190"});
    let after = json!({"20": true, "21": "colour", "22": 1000, "24": "00d202580320"});
    let rig = rig(
        FakeCloud::new(vec![]),
        FakeLan::replying(vec![before, after]),
        FakeScanner::announcing("light-1", Version::V33),
    );
    let mut device = bulb("light-1");
    device.dp_map = mapped(&[
        ("switch_led", 20),
        ("work_mode", 21),
        ("bright_value_v2", 22),
        ("colour_data_v2", 24),
    ]);
    rig.service.restore(home(device), None).await;
    assert_eq!(rig.service.get_state("light-1").await.brightness, Some(40));
    let state = rig
        .service
        .set_light("light-1", &patch(json!({"brightness": 80})))
        .await
        .unwrap();
    assert_eq!(rig.lan.written(1), json!({"21": "colour", "24": "00d202580320"}));
    assert_eq!((state.brightness, state.color.as_deref()), (Some(80), Some("#66b3ff")));
}

#[tokio::test(start_paused = true)]
async fn a_reading_overtaken_by_a_change_does_not_decide_the_colour() {
    let rig = discovered(coloured(), FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    rig.service.get_state("light-1").await;
    let seen = rig.service.changes("light-1");
    let wanted = patch(json!({"color": "#ff0000"}));
    let red = rig.service.plan_color("light-1", "light-1", &wanted).unwrap().unwrap();
    rig.service.note_color("light-1", Hsv::parse("#0000ff"), seen);
    let dimmed = rig
        .service
        .plan_color("light-1", "light-1", &patch(json!({"brightness": 20})))
        .unwrap();
    assert_eq!(dimmed, Some(red.at_brightness(20)));
}

#[tokio::test(start_paused = true)]
async fn an_offered_white_uses_the_white_light_and_the_brightness_stays_on_it() {
    let rig = discovered(coloured(), FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    rig.service.get_state("light-1").await;
    for step in [
        json!({"color": "#D8E9FF"}),
        json!({"brightness": 80}),
        json!({"color": "#ffbd75"}),
    ] {
        rig.service.set_light("light-1", &patch(step)).await.unwrap();
    }
    assert_eq!(
        rig.cloud.sent(),
        [
            json!([
                {"code": "work_mode", "value": "white"},
                {"code": "bright_value_v2", "value": 406},
                {"code": "temp_value_v2", "value": 1000}
            ]),
            json!([{"code": "bright_value_v2", "value": 802}]),
            json!([
                {"code": "work_mode", "value": "colour"},
                {"code": "colour_data_v2", "value": r#"{"h":31,"s":541,"v":800}"#}
            ]),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_bulb_on_its_white_light_shows_the_offered_white() {
    let white = json!({
        "switch_led": true, "work_mode": "white", "bright_value_v2": 1000, "temp_value_v2": 500,
        "colour_data_v2": "{\"h\":0,\"s\":1000,\"v\":1000}"
    });
    let device = SmartLifeDevice {
        local_key: String::new(),
        ..bulb("light-1")
    };
    let cloud = FakeCloud::new(home(device)).with_status(vec![white]);
    let rig = discovered(cloud, FakeLan::replying(vec![json!({})]), FakeScanner::default()).await;
    let state = rig.service.get_state("light-1").await;
    assert_eq!(state.color.as_deref(), Some("#ffffff"), "not the red it showed before");
    assert!(confirms(&state, &patch(json!({"color": "#ffffff", "brightness": 100}))));
    assert!(!confirms(&state, &patch(json!({"color": "#ff0000"}))));
}
