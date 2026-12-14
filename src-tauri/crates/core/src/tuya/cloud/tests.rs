//! Behaviour of the cloud client against scripted HTTP answers. Ported from the "Smart Life QR
//! flow" block of `src/main/tuya/tuya.test.ts`.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::http::BoxFuture;

thread_local! {
    /// Wall clock of the test; each test runs on its own thread.
    static NOW: Cell<i64> = const { Cell::new(1_000_000) };
}

fn now() -> i64 {
    NOW.with(Cell::get)
}

fn advance(ms: i64) {
    NOW.with(|clock| clock.set(clock.get() + ms));
}

fn entropy() -> Entropy {
    Entropy {
        now_ms: now,
        request_id: || "rid-1".to_string(),
        nonce: || *b"ABCDEFGHJKMN",
    }
}

#[derive(Clone, Debug)]
struct Seen {
    method: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

impl Seen {
    fn path(&self) -> &str {
        let rest = &self.url["https://".len()..];
        let path = &rest[rest.find('/').unwrap()..];
        path.split('?').next().unwrap()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map_or("", |(_, value)| value)
    }
}

type Answer = BoxFuture<'static, std::result::Result<HttpResponse, String>>;

struct FakeHttp {
    seen: Arc<Mutex<Vec<Seen>>>,
    respond: Box<dyn Fn(&Seen) -> Answer + Send + Sync>,
}

impl Http for FakeHttp {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, std::result::Result<HttpResponse, String>> {
        let seen = Seen {
            method: request.method,
            url: request.url,
            headers: request.headers,
            body: request.body,
        };
        self.seen.lock().unwrap().push(seen.clone());
        (self.respond)(&seen)
    }
}

fn ok(result: Value) -> Answer {
    Box::pin(async move {
        Ok(HttpResponse {
            status: 200,
            body: json!({"success": true, "result": result}).to_string(),
        })
    })
}

fn raw(body: Value) -> Answer {
    Box::pin(async move {
        Ok(HttpResponse {
            status: 200,
            body: body.to_string(),
        })
    })
}

/// A cloud whose queue never waits (paused test time) and whose answers come from `respond`.
fn fake_cloud(respond: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> (SmartLifeCloud, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let http = FakeHttp {
        seen: seen.clone(),
        respond: Box::new(respond),
    };
    (
        SmartLifeCloud::with(Box::new(http), Arc::new(RequestQueue::with_random(|| 0.0)), entropy()),
        seen,
    )
}

fn session() -> SharedSession {
    Arc::new(Mutex::new(SmartLifeSession {
        endpoint: "https://example.invalid".into(),
        access_token: "fake".into(),
        refresh_token: "fake".into(),
        expires_at: now() + 3_600_000,
        uid: "u".into(),
        terminal_id: "t".into(),
    }))
}

fn device(id: &str, category: &str) -> SmartLifeDevice {
    SmartLifeDevice {
        id: id.into(),
        name: id.into(),
        category: category.into(),
        home_id: "home".into(),
        ..Default::default()
    }
}

fn home(devices: Vec<SmartLifeDevice>) -> Vec<SmartLifeHome> {
    vec![SmartLifeHome {
        id: "home".into(),
        name: "Casa".into(),
        devices,
    }]
}

fn status(value: Value) -> Status {
    value.as_object().unwrap().clone()
}

fn switches(on: bool) -> Value {
    json!([{"id": "sw", "status": (1..=4).map(|dp| json!({"code": format!("switch_{dp}"), "value": on})).collect::<Vec<_>>()}])
}

fn command(code: &str) -> Vec<Command> {
    vec![Command {
        code: code.into(),
        value: json!(true),
    }]
}

#[tokio::test(start_paused = true)]
async fn reads_status_for_two_devices_in_one_home_request_and_caches_it() {
    let (cloud, seen) = fake_cloud(|_| {
        ok(json!([
            {"id": "one", "status": [{"code": "switch_led", "value": true}]},
            {"id": "two", "status": [{"code": "switch_1", "value": false}]}
        ]))
    });
    let session = session();
    cloud.register_homes(&home(vec![device("one", "dj"), device("two", "kg")]));
    let (one, two) = tokio::join!(
        cloud.device_status(&session, "one"),
        cloud.device_status(&session, "two")
    );
    assert_eq!(one.unwrap(), status(json!({"switch_led": true})));
    assert_eq!(two.unwrap(), status(json!({"switch_1": false})));
    assert_eq!(
        cloud.device_status(&session, "one").await.unwrap(),
        status(json!({"switch_led": true}))
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path(), "/v1.0/m/life/ha/home/devices");
    assert!(seen[0].url.contains("?encdata="));
}

/// The first status request is held open and answers with `old`; later ones answer `fresh`.
fn held_status(old: Value, fresh: Value) -> (SmartLifeCloud, Arc<Notify>, Arc<AtomicUsize>) {
    let (gate, calls) = (Arc::new(Notify::new()), Arc::new(AtomicUsize::new(0)));
    let (held, count) = (gate.clone(), calls.clone());
    let (cloud, _) = fake_cloud(move |request| {
        if request.path().ends_with("/commands") {
            return ok(json!(true));
        }
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            let (held, old) = (held.clone(), old.clone());
            return Box::pin(async move {
                held.notified().await;
                ok(old).await
            });
        }
        ok(fresh.clone())
    });
    cloud.register_homes(&home(vec![device("sw", "kg")]));
    (cloud, gate, calls)
}

#[tokio::test(start_paused = true)]
async fn never_confirms_a_command_from_a_status_batch_that_started_before_it() {
    let (cloud, gate, calls) = held_status(switches(false), switches(true));
    let session = session();
    let early = tokio::spawn({
        let (cloud, session) = (cloud.clone(), session.clone());
        async move { cloud.device_status(&session, "sw").await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    for dp in 1..=4 {
        cloud
            .send_commands(&session, "sw", &command(&format!("switch_{dp}")))
            .await
            .unwrap();
    }
    let confirmations: Vec<_> = (0..4)
        .map(|_| {
            let (cloud, session) = (cloud.clone(), session.clone());
            tokio::spawn(async move { cloud.device_status(&session, "sw").await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(5)).await;
    gate.notify_one(); // the old batch answers after the commands, with old data
    assert_eq!(early.await.unwrap().unwrap()["switch_1"], false);
    for confirmation in confirmations {
        let confirmed = confirmation.await.unwrap().unwrap();
        assert!((1..=4).all(|dp| confirmed[&format!("switch_{dp}")] == true));
    }
    assert!(calls.load(Ordering::SeqCst) >= 2);
}

#[tokio::test(start_paused = true)]
async fn fails_when_the_fresh_batch_omits_the_device_instead_of_reusing_the_old_entry() {
    let (cloud, gate, _) = held_status(
        json!([{"id": "sw", "status": [{"code": "switch_1", "value": true}]}]),
        json!([]),
    );
    let session = session();
    let early = tokio::spawn({
        let (cloud, session) = (cloud.clone(), session.clone());
        async move { cloud.device_status(&session, "sw").await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    cloud.send_commands(&session, "sw", &command("switch_1")).await.unwrap();
    let confirmation = tokio::spawn({
        let (cloud, session) = (cloud.clone(), session.clone());
        async move { cloud.device_status(&session, "sw").await }
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    gate.notify_one();
    assert_eq!(early.await.unwrap().unwrap()["switch_1"], true);
    assert!(confirmation
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("missing device"));
}

#[tokio::test(start_paused = true)]
async fn does_not_return_an_expired_entry_when_the_new_batch_omits_the_device() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let (cloud, _) = fake_cloud(move |request| {
        if request.path().ends_with("/commands") {
            return ok(json!(true));
        }
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            ok(json!([{"id": "sw", "status": [{"code": "switch_1", "value": true}]}]))
        } else {
            ok(json!([]))
        }
    });
    let session = session();
    cloud.register_homes(&home(vec![device("sw", "kg")]));
    cloud.send_commands(&session, "sw", &command("switch_1")).await.unwrap();
    advance(1000);
    assert_eq!(
        cloud.device_status(&session, "sw").await.unwrap(),
        status(json!({"switch_1": true}))
    );
    advance(11_000); // the entry expires
    assert!(cloud
        .device_status(&session, "sw")
        .await
        .unwrap_err()
        .to_string()
        .contains("missing device"));
}

#[tokio::test(start_paused = true)]
async fn confirms_from_a_fresh_batch_in_the_same_millisecond_as_the_command() {
    let (cloud, _) = fake_cloud(|request| {
        if request.path().ends_with("/commands") {
            ok(json!(true))
        } else {
            ok(json!([{"id": "sw", "status": [{"code": "switch_1", "value": true}]}]))
        }
    });
    let session = session();
    cloud.register_homes(&home(vec![device("sw", "kg")]));
    cloud.send_commands(&session, "sw", &command("switch_1")).await.unwrap();
    assert_eq!(
        cloud.device_status(&session, "sw").await.unwrap(),
        status(json!({"switch_1": true}))
    );
}

#[tokio::test(start_paused = true)]
async fn invalidate_status_forces_a_new_request() {
    let (cloud, seen) = fake_cloud(|_| ok(json!([{"id": "sw", "status": [{"code": "switch_1", "value": true}]}])));
    let session = session();
    cloud.register_homes(&home(vec![device("sw", "kg")]));
    cloud.device_status(&session, "sw").await.unwrap();
    cloud.device_status(&session, "sw").await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    cloud.invalidate_status("sw");
    cloud.device_status(&session, "sw").await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn takes_online_from_the_home_list_even_when_the_switch_status_says_on() {
    let (cloud, _) =
        fake_cloud(|_| ok(json!([{"id": "one", "online": false, "status": [{"code": "switch_led", "value": true}]}])));
    let session = session();
    cloud.register_homes(&home(vec![device("one", "dj")]));
    assert_eq!(cloud.device_online("one"), None);
    assert_eq!(
        cloud.device_status(&session, "one").await.unwrap(),
        status(json!({"switch_led": true}))
    );
    assert_eq!(cloud.device_online("one"), Some(false));
}

#[tokio::test(start_paused = true)]
async fn a_device_of_an_unknown_home_is_an_error_without_a_request() {
    let (cloud, seen) = fake_cloud(|_| ok(json!([])));
    let error = cloud.device_status(&session(), "ghost").await.unwrap_err();
    assert_eq!(error.to_string(), "Smart Life home for device missing");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_qps_limit_answer_becomes_a_shared_cooldown() {
    let (cloud, seen) =
        fake_cloud(|_| raw(json!({"success": false, "code": -9999999, "msg": "API_QPS_LIMIT_OR_DEGRADE"})));
    let session = session();
    cloud.register_homes(&home(vec![device("one", "kg")]));
    assert_eq!(
        cloud.send_commands(&session, "one", &command("switch_1")).await,
        Err(CloudError::RateLimited)
    );
    assert!(cloud.is_rate_limited());
    // While cooling down, a status read fails at once instead of adding to the load.
    assert_eq!(cloud.device_status(&session, "one").await, Err(CloudError::RateLimited));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn code_2001_is_surfaced_and_marks_the_device_offline() {
    let (cloud, _) = fake_cloud(|_| raw(json!({"success": false, "code": 2001, "msg": "function not supported"})));
    let error = cloud
        .send_commands(&session(), "bulb", &command("switch_led"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("code=2001 msg=function not supported"));
    assert!(error.is_device_offline());
    assert_eq!(cloud.device_online("bulb"), Some(false));
    assert!(!CloudError::message("rejected code=20011 msg=x").is_device_offline());
    assert!(CloudError::message("rejected code=2001").is_device_offline());
}

#[tokio::test(start_paused = true)]
async fn an_http_error_and_a_dead_network_are_plain_failures() {
    let (cloud, _) = fake_cloud(|_| {
        Box::pin(async {
            Ok(HttpResponse {
                status: 502,
                body: "{}".into(),
            })
        })
    });
    let error = cloud
        .send_commands(&session(), "bulb", &command("switch_led"))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Smart Life device request failed HTTP 502");
    let (cloud, _) = fake_cloud(|_| Box::pin(async { Err("connect ECONNREFUSED fake-secret-url".to_string()) }));
    let error = cloud
        .send_commands(&session(), "bulb", &command("switch_led"))
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("fake-secret-url"));
    assert!(!cloud.is_rate_limited());
}

#[tokio::test(start_paused = true)]
async fn uses_cloud_channel_names_and_a_numbered_fallback_instead_of_canal_n() {
    let (cloud, _) = fake_cloud(|request| match request.path() {
        "/v1.0/m/life/users/homes" => ok(json!([{"ownerId": "home", "name": "Casa"}])),
        "/v1.0/m/life/ha/home/devices" => ok(json!([{
            "id": "switch", "name": "Interruptor Office", "category": "kg", "local_key": "fixture-key",
            "status": [{"code": "switch_1", "name": "Luz do Office"}, {"code": "switch_2"}, {"code": "switch_3", "name": "Canal 3"}]
        }])),
        _ => ok(json!({})),
    });
    let homes = cloud.list_homes(&session()).await.unwrap();
    let names: Vec<(u32, &str)> = homes[0].devices[0]
        .channels
        .as_ref()
        .unwrap()
        .iter()
        .map(|c| (c.dp, c.name.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            (1, "Luz do Office"),
            (2, "Interruptor Office 2"),
            (3, "Interruptor Office 3")
        ]
    );
    assert_eq!(homes[0].devices[0].home_id, "home");
    assert_eq!(homes[0].devices[0].dp_map, None);
}

#[tokio::test(start_paused = true)]
async fn keeps_the_code_to_data_point_map_found_in_the_specification() {
    let (cloud, seen) = fake_cloud(|request| {
        let path = request.path();
        if path.ends_with("/users/homes") {
            ok(json!([{"ownerId": 4242, "name": "Casa"}]))
        } else if path.ends_with("/home/devices") {
            ok(json!([{"id": "bulb", "name": "Lamp", "category": "dj", "local_key": "fixture-key", "online": true}]))
        } else if path.ends_with("/room") {
            ok(json!({"roomId": 77, "name": "Office"}))
        } else if path.ends_with("/specifications") {
            ok(
                json!({"functions": [{"code": "switch_led", "dp_id": 20}, {"code": "bright_value_v2", "dp_id": 22}],
                "status": [{"code": "colour_data_v2", "dp_id": 24}]}),
            )
        } else {
            ok(json!({}))
        }
    });
    let session = session();
    let homes = cloud.list_homes(&session).await.unwrap();
    let bulb = &homes[0].devices[0];
    assert_eq!(homes[0].id, "4242");
    let expected: BTreeMap<String, u32> = [("switch_led", 20), ("bright_value_v2", 22), ("colour_data_v2", 24)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    assert_eq!(bulb.dp_map, Some(expected));
    assert_eq!(
        bulb.cloud_codes,
        Some(vec!["switch_led".to_string(), "bright_value_v2".to_string()])
    );
    assert_eq!(
        (bulb.room_id.as_deref(), bulb.room_name.as_deref()),
        (Some("77"), Some("Office"))
    );
    assert_eq!(bulb.online, Some(true));
    let paths: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.path().to_string())
        .collect();
    assert_eq!(
        paths
            .iter()
            .filter(|path| path.ends_with("/specifications"))
            .collect::<Vec<_>>(),
        ["/v1.1/m/life/bulb/specifications"]
    );
    // Discovery registered the home: a status read now works without another listing.
    assert_eq!(cloud.device_online("bulb"), Some(true));
}

#[tokio::test(start_paused = true)]
async fn falls_back_to_the_local_status_strategy_when_the_specification_has_no_dp_id() {
    let (cloud, _) = fake_cloud(|request| {
        let path = request.path();
        if path.ends_with("/users/homes") {
            ok(json!([{"ownerId": "home", "name": "Casa"}]))
        } else if path.ends_with("/home/devices") {
            ok(json!([{"id": "bulb", "name": "Lamp", "category": "dj", "local_key": "fixture-key"}]))
        } else if path.ends_with("/specifications") {
            ok(json!({"functions": [{"code": "switch_led"}], "status": []}))
        } else if path.ends_with("/devices/bulb/status") {
            ok(json!({"dpStatusRelationDTOS": [
                {"statusCode": "switch_led", "dpId": 20, "supportLocal": true},
                {"statusCode": "bright_value_v2", "dpId": 22, "supportLocal": true},
                {"statusCode": "cloud_only", "dpId": 30, "supportLocal": false}]}))
        } else {
            ok(json!({}))
        }
    });
    let homes = cloud.list_homes(&session()).await.unwrap();
    let expected: BTreeMap<String, u32> = [("switch_led", 20), ("bright_value_v2", 22)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    assert_eq!(homes[0].devices[0].dp_map, Some(expected));
}

#[tokio::test(start_paused = true)]
async fn requests_a_qr_token_and_polls_until_it_is_scanned() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let (cloud, seen) = fake_cloud(move |_| match count.fetch_add(1, Ordering::SeqCst) {
        0 => ok(json!({"qrcode": "qr token/1"})),
        1 => raw(json!({"success": false, "code": "WAIT"})),
        _ => raw(
            json!({"success": true, "t": 5000, "result": {"endpoint": "https://eu.example.invalid", "access_token": "a",
            "refresh_token": "r", "expire_time": 7200, "uid": "u", "terminal_id": "t"}}),
        ),
    });
    let (token, uri) = cloud.start_login("test-user-code").await.unwrap();
    assert_eq!(
        (token.as_str(), uri.as_str()),
        ("qr token/1", "tuyaSmart--qrLogin?token=qr%20token%2F1")
    );
    assert_eq!(cloud.poll_login(&token, "test-user-code").await.unwrap(), None);
    let session = cloud.poll_login(&token, "test-user-code").await.unwrap().unwrap();
    assert_eq!(session.expires_at, 5000 + 7_200_000);
    assert_eq!(session.endpoint, "https://eu.example.invalid");
    assert!(cloud.start_login("").await.is_err());
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(
        seen[0].url,
        "https://apigw.iotbing.com/v1.0/m/life/home-assistant/qrcode/tokens?clientid=HA_3y9q4ak7g4ephrvke&usercode=test-user-code&schema=haauthorize"
    );
    assert_eq!(seen[1].method, "GET");
    assert!(seen[1].url.contains("/qrcode/tokens/qr%20token%2F1?clientid="));
}

#[tokio::test(start_paused = true)]
async fn a_login_endpoint_that_is_not_https_is_refused() {
    let (cloud, _) = fake_cloud(|_| {
        raw(
            json!({"success": true, "t": 1, "result": {"endpoint": "http://plain.example.invalid", "access_token": "a",
            "refresh_token": "r", "expire_time": 1, "uid": "u", "terminal_id": "t"}}),
        )
    });
    assert_eq!(
        cloud.poll_login("token", "code").await.unwrap_err().to_string(),
        "Invalid Smart Life endpoint"
    );
}

#[tokio::test(start_paused = true)]
async fn refreshes_an_expired_session_then_posts_an_encrypted_command() {
    let (cloud, seen) = fake_cloud(|request| {
        if request.path().starts_with("/v1.0/m/token/") {
            ok(json!({"accessToken": "new-token", "refreshToken": "new-refresh", "expireTime": 3600}))
        } else {
            ok(Value::Null)
        }
    });
    let changed = Arc::new(AtomicUsize::new(0));
    let counter = changed.clone();
    cloud.on_session_changed(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let expired = session();
    {
        let mut session = expired.lock().unwrap();
        session.access_token = "old-token".into();
        session.refresh_token = "old-refresh".into();
        session.expires_at = 0;
    }
    cloud
        .send_commands(&expired, "switch", &command("switch_1"))
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path(), "/v1.0/m/token/old-refresh");
    assert_eq!(seen[0].header("X-token"), "old-token");
    assert_eq!(seen[1].path(), "/v1.1/m/thing/switch/commands");
    assert_eq!(seen[1].method, "POST");
    assert_eq!(seen[1].header("X-token"), "new-token");
    assert!(!seen[1].body.as_ref().unwrap().contains("switch_1"));
    assert_eq!(changed.load(Ordering::SeqCst), 1);
    assert_eq!(expired.lock().unwrap().expires_at, now() + 3_600_000);
}

#[tokio::test(start_paused = true)]
async fn refreshes_shortly_before_expiry_and_only_once() {
    let (cloud, seen) =
        fake_cloud(|_| ok(json!({"accessToken": "new-token", "refreshToken": "new-refresh", "expireTime": 3600})));
    let due = session();
    due.lock().unwrap().expires_at = now() + 4 * 60_000;
    let (first, second) = tokio::join!(cloud.refresh_if_needed(&due), cloud.refresh_if_needed(&due));
    first.unwrap();
    second.unwrap();
    cloud.refresh_if_needed(&due).await.unwrap();
    assert_eq!(due.lock().unwrap().access_token, "new-token");
    assert_eq!(due.lock().unwrap().refresh_token, "new-refresh");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_refused_refresh_token_is_asked_once_until_a_new_login_replaces_it() {
    let (cloud, seen) = fake_cloud(|request| {
        if request.path().ends_with("/old-refresh") {
            raw(json!({"success": false, "code": 1010, "msg": "token is expired"}))
        } else {
            ok(json!({"accessToken": "new-token", "refreshToken": "newer-refresh", "expireTime": 3600}))
        }
    });
    let expired = session();
    expired.lock().unwrap().refresh_token = "old-refresh".into();
    expired.lock().unwrap().expires_at = 0;
    cloud.register_homes(&home(vec![device("one", "dj")]));
    let first = cloud.refresh_if_needed(&expired).await.unwrap_err();
    assert!(first.to_string().contains("code=1010"));
    for _ in 0..3 {
        assert_eq!(
            cloud.refresh_if_needed(&expired).await.unwrap_err().to_string(),
            SESSION_EXPIRED
        );
        assert_eq!(
            cloud.device_status(&expired, "one").await.unwrap_err().to_string(),
            SESSION_EXPIRED
        );
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the refused token must not be sent again"
    );

    // A new QR login brings another refresh token: it is tried.
    expired.lock().unwrap().refresh_token = "fresh-refresh".into();
    cloud.refresh_if_needed(&expired).await.unwrap();
    assert_eq!(expired.lock().unwrap().access_token, "new-token");
}

#[tokio::test(start_paused = true)]
async fn a_network_failure_during_refresh_is_retried_later() {
    let (cloud, seen) = fake_cloud(|_| Box::pin(async { Err("network".to_string()) }));
    let expired = session();
    expired.lock().unwrap().expires_at = 0;
    assert!(cloud.refresh_if_needed(&expired).await.is_err());
    assert!(cloud.refresh_if_needed(&expired).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_answer_without_a_future_expiry_is_refused() {
    let (cloud, _) = fake_cloud(|_| ok(json!({"accessToken": "a", "refreshToken": "r", "expireTime": 0})));
    let due = session();
    due.lock().unwrap().expires_at = 0;
    assert_eq!(
        cloud.refresh_if_needed(&due).await.unwrap_err().to_string(),
        "Invalid Smart Life token expiry"
    );
    assert_eq!(due.lock().unwrap().access_token, "fake");
}

#[tokio::test(start_paused = true)]
async fn the_command_post_matches_the_sharing_sdk_bytes_and_signature() {
    let (cloud, seen) = fake_cloud(|_| ok(Value::Null));
    let current = session();
    current.lock().unwrap().access_token = "fixture-token".into();
    current.lock().unwrap().refresh_token = "fixture-refresh".into();
    cloud
        .send_commands(
            &current,
            "bulb",
            &[Command {
                code: "switch_led".into(),
                value: json!(true),
            }],
        )
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    let request = &seen[0];
    assert_eq!(request.url, "https://example.invalid/v1.1/m/thing/bulb/commands");
    assert_eq!(request.method, "POST");
    assert_eq!(request.header("Content-Type"), "application/json");
    let body: Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
    assert_eq!(body.as_object().unwrap().keys().collect::<Vec<_>>(), ["encdata"]);
    let sealed = body["encdata"].as_str().unwrap();

    let keys = crypto::request_keys(request.header("X-requestId"), "fixture-refresh");
    let plain = crypto::decrypt(sealed, &keys.secret).unwrap();
    assert_eq!(
        plain.to_string(),
        r#"{"commands":[{"code":"switch_led","value":true}]}"#
    );
    // The same request id, token and nonce in Node give these exact bytes (see crypto tests).
    assert_eq!(
        sealed,
        crypto::encrypt(
            r#"{"commands":[{"code":"switch_led","value":true}]}"#,
            &keys.secret,
            b"ABCDEFGHJKMN"
        )
        .unwrap()
    );
    let signed = ["X-appKey", "X-requestId", "X-time", "X-token"]
        .map(|name| format!("{name}={}", request.header(name)))
        .join("||")
        + sealed;
    assert_eq!(request.header("X-sign"), crypto::sign(&keys.hash_key, &signed));
    assert_eq!(request.header("X-appKey"), "HA_3y9q4ak7g4ephrvke");
    assert_eq!(request.header("X-time"), now().to_string());
    assert_eq!(request.header("X-sid"), "");
}

#[tokio::test(start_paused = true)]
async fn an_encrypted_answer_is_opened_with_the_request_secret() {
    let (cloud, _) = fake_cloud(|_| {
        let keys = crypto::request_keys("rid-1", "fake");
        let sealed = crypto::encrypt(r#"[{"ownerId":"home","name":"Casa"}]"#, &keys.secret, b"ABCDEFGHJKMN").unwrap();
        raw(json!({"success": true, "result": sealed}))
    });
    // The device list comes back in the same sealed form, which is not a list of devices.
    let error = cloud.list_homes(&session()).await.unwrap_err();
    assert_eq!(error.to_string(), "Invalid Smart Life response");
}

#[test]
fn the_saved_session_and_devices_read_and_write_the_electron_json() {
    let saved = json!({"endpoint": "https://example.invalid", "accessToken": "a", "refreshToken": "r",
        "expiresAt": 1797206903000.0, "uid": "u", "terminalId": "t"});
    let session: SmartLifeSession = serde_json::from_value(saved).unwrap();
    assert_eq!(session.expires_at, 1_797_206_903_000);
    assert_eq!(
        serde_json::to_value(&session).unwrap()["expiresAt"],
        json!(1_797_206_903_000i64)
    );

    let device = json!({"id": "d", "name": "Luz", "category": "dj", "localKey": "fake-local-key", "homeId": "h",
        "roomName": "Office", "channels": [{"dp": 1, "name": "Luz"}], "dpMap": {"switch_led": 20}, "cloudCodes": ["switch_led"]});
    let parsed: SmartLifeDevice = serde_json::from_value(device.clone()).unwrap();
    assert_eq!(parsed.dp_map.as_ref().unwrap()["switch_led"], 20);
    assert_eq!(serde_json::to_value(&parsed).unwrap(), device);
}
