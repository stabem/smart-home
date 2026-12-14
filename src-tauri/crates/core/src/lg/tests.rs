//! The LG client against scripted HTTP answers. Ported from `src/main/lg/client.test.ts`.

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::http::{BoxFuture, HttpResponse};

const SECRET: &str = "SENTINEL-LG-SECRET";

#[derive(Clone, Debug)]
struct Seen {
    method: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
}

impl Seen {
    fn path(&self) -> &str {
        &self.url["https://api-aic.lgthinq.com".len()..]
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(self.body.as_deref().unwrap()).unwrap()
    }
}

type Respond = Box<dyn Fn(&str) -> (u16, Value) + Send + Sync>;

struct FakeHttp {
    seen: Mutex<Vec<Seen>>,
    respond: Respond,
}

impl Http for FakeHttp {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, std::result::Result<HttpResponse, String>> {
        let seen = Seen {
            method: request.method,
            url: request.url,
            headers: request.headers,
            body: request.body,
        };
        let (status, body) = (self.respond)(seen.path());
        self.seen.lock().unwrap().push(seen);
        Box::pin(async move {
            Ok(HttpResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

struct Rig {
    client: LgClient,
    http: Arc<FakeHttp>,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    fn controls(&self) -> Vec<Value> {
        self.http
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.path().ends_with("/control"))
            .map(Seen::json)
            .collect()
    }

    fn paths(&self) -> Vec<String> {
        self.http
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|seen| seen.path().to_string())
            .collect()
    }

    fn log(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

fn rig_with(respond: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static) -> Rig {
    let http = Arc::new(FakeHttp {
        seen: Mutex::default(),
        respond: Box::new(respond),
    });
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    let log: Logger = Arc::new(move |line| sink.lock().unwrap().push(line.to_string()));
    Rig {
        client: LgClient::new("test-token", "BR", http.clone(), log).unwrap(),
        http,
        lines,
    }
}

/// Answers `{response: …}` for the listed paths and 404 for the rest.
fn rig(responses: &[(&str, Value)]) -> Rig {
    let table: HashMap<String, Value> = responses
        .iter()
        .map(|(path, value)| (path.to_string(), value.clone()))
        .collect();
    rig_with(move |path| match table.get(path) {
        Some(data) => (200, json!({ "response": data })),
        None => (404, json!({})),
    })
}

fn profile() -> Value {
    json!({"property": {
        "operation": {"airConOperationMode": {"mode": ["r", "w"], "value": {"w": ["POWER_ON", "POWER_OFF"]}}},
        "temperature": {"targetTemperatureC": {"mode": ["r", "w"], "value": {"w": {"min": 16, "max": 30, "step": 1}}}},
        "airConJobMode": {"currentJobMode": {"mode": ["r", "w"], "value": {"w": ["COOL", "AIR_DRY", "FAN", "AUTO", "JET"]}}},
        "airFlow": {"windStrength": {"mode": ["r", "w"], "value": {"w": ["AUTO", "LOW", "MID", "HIGH"]}}}
    }})
}

fn state(extra: Value) -> Value {
    let mut base = json!({"operation": {"airConOperationMode": "POWER_ON"}, "temperature": {"targetTemperatureC": 23}});
    base.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    base
}

fn patch(build: impl FnOnce(&mut AcPatch)) -> AcPatch {
    let mut patch = AcPatch::default();
    build(&mut patch);
    patch
}

#[tokio::test]
async fn logs_only_known_enums_when_lg_returns_something_else_in_mode_or_fan() {
    let rig = rig(&[
        (
            "/devices/ac-1/profile",
            json!({"property": {"airFlow": {"windStrength": {"mode": ["r"]}}}}),
        ),
        (
            "/devices/ac-1/state",
            state(json!({"airConJobMode": {"currentJobMode": SECRET}, "airFlow": {"windStrength": SECRET}})),
        ),
    ]);
    let read = rig.client.ac_state("ac-1").await.unwrap();
    assert_eq!(
        (read.mode.as_deref(), read.fan.as_deref()),
        (Some("Outro modo"), Some("Outra velocidade"))
    );
    assert_eq!(
        rig.log(),
        ["LG state id=ac-1 result=ok operation=POWER_ON mode=other fan=other"]
    );
}

#[tokio::test]
async fn a_failed_read_logs_a_fixed_reason_and_the_id_prefix_never_the_response() {
    let missing = rig(&[(
        "/devices/ac-1-long-identifier/state",
        json!({"temperature": {"targetTemperatureC": 23}, "note": SECRET}),
    )]);
    let error = missing.client.ac_state("ac-1-long-identifier").await.unwrap_err();
    assert!(error.to_string().contains("power state missing"));
    assert_eq!(
        missing.log(),
        ["LG state id=ac-1-lon result=failed reason=no-operation"]
    );

    let failing = rig_with(|_| (500, json!({"error": {"code": "1000", "message": SECRET}})));
    assert!(failing.client.ac_state("ac-2").await.is_err());
    assert_eq!(failing.log(), ["LG state id=ac-2 result=failed reason=http-500"]);

    let no_target = rig(&[(
        "/devices/ac-3/state",
        json!({"operation": {"airConOperationMode": "POWER_OFF"}}),
    )]);
    assert!(no_target.client.ac_state("ac-3").await.is_err());
    assert_eq!(no_target.log(), ["LG state id=ac-3 result=failed reason=no-target"]);
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_answers_times_out_after_four_seconds() {
    struct Silent;
    impl Http for Silent {
        fn send(&self, _: HttpRequest) -> BoxFuture<'_, std::result::Result<HttpResponse, String>> {
            Box::pin(std::future::pending())
        }
    }
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = lines.clone();
    let client = LgClient::new(
        "test-token",
        "BR",
        Arc::new(Silent),
        Arc::new(move |line| sink.lock().unwrap().push(line.to_string())),
    )
    .unwrap();
    let started = tokio::time::Instant::now();
    let error = client.ac_state("ac-1").await.unwrap_err();
    assert!(error.timed_out);
    assert_eq!(started.elapsed(), REQUEST_TIMEOUT);
    assert_eq!(
        *lines.lock().unwrap(),
        ["LG state id=ac-1 result=failed reason=timeout"]
    );
}

#[tokio::test]
async fn lists_only_air_conditioners_and_maps_their_state() {
    let rig = rig(&[
        ("/devices/ac-1/profile", profile()),
        (
            "/devices",
            json!([
                {"deviceId": "ac-1", "deviceInfo": {"alias": "Office", "deviceType": "DEVICE_AIR_CONDITIONER"}},
                {"deviceId": "washer", "deviceInfo": {"deviceType": "DEVICE_WASHER"}}
            ]),
        ),
        (
            "/devices/ac-1/state",
            json!({"operation": {"airConOperationMode": "POWER_ON"}, "temperature": {"currentTemperatureC": 27, "targetTemperatureC": 23},
                "airConJobMode": {"currentJobMode": "COOL"}, "airFlow": {"windStrength": "HIGH"}}),
        ),
    ]);
    let acs = rig.client.list_acs().await.unwrap();
    assert_eq!(acs.len(), 1);
    let ac = &acs[0];
    assert_eq!((ac.id.as_str(), ac.name.as_str()), ("ac-1", "Office"));
    assert_eq!(
        (ac.state.on, ac.state.current_temperature, ac.state.target_temperature),
        (true, Some(27.0), 23.0)
    );
    assert_eq!(
        (
            ac.state.mode.as_deref(),
            ac.state.fan.as_deref(),
            ac.state.turbo,
            ac.state.online
        ),
        (Some("Resfriar"), Some("Alta"), Some(false), true)
    );
    assert!(ac.state.updated_at.as_deref().unwrap().ends_with('Z'));
    let seen = rig.http.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].url, "https://api-aic.lgthinq.com/devices");
    assert_eq!(seen[0].header("authorization"), Some("Bearer test-token"));
    assert_eq!(
        (seen[0].header("x-country"), seen[0].header("x-service-phase")),
        (Some("BR"), Some("OP"))
    );
}

#[tokio::test]
async fn a_wind_strength_detail_profile_is_used_for_fan_state_and_control() {
    let rig = rig(&[
        (
            "/devices/ac-1/profile",
            json!({"property": {"airFlow": {"windStrengthDetail": {"mode": ["r", "w"], "value": {"w": ["NATURE", "LOW", "HIGH"]}}}}}),
        ),
        (
            "/devices/ac-1/state",
            json!({"operation": {"airConOperationMode": "POWER_ON"},
                "temperatureInUnits": [{"unit": "F", "targetTemperature": 73}, {"unit": "C", "currentTemperature": 27, "targetTemperature": 23}],
                "airFlow": {"windStrengthDetail": "HIGH"}}),
        ),
        ("/devices/ac-1/control", json!({})),
    ]);
    let read = rig.client.ac_state("ac-1").await.unwrap();
    assert_eq!(
        (read.current_temperature, read.target_temperature, read.fan.as_deref()),
        (Some(27.0), 23.0, Some("Alta"))
    );
    rig.client
        .set_ac("ac-1", &patch(|p| p.fan = Some("Auto".into())))
        .await
        .unwrap();
    assert_eq!(rig.controls(), [json!({"airFlow": {"windStrengthDetail": "NATURE"}})]);
}

#[tokio::test]
async fn wind_strength_detail_wins_when_the_profile_offers_both() {
    let rig = rig(&[
        (
            "/devices/ac-1/profile",
            json!({"property": {"airFlow": {
                "windStrength": {"mode": ["r", "w"], "value": {"w": ["LOW"]}},
                "windStrengthDetail": {"mode": ["r", "w"], "value": {"w": ["HIGH"]}}}}}),
        ),
        (
            "/devices/ac-1/state",
            state(json!({"airFlow": {"windStrength": "LOW", "windStrengthDetail": "HIGH"}})),
        ),
        ("/devices/ac-1/control", json!({})),
    ]);
    assert_eq!(rig.client.ac_state("ac-1").await.unwrap().fan.as_deref(), Some("Alta"));
    rig.client
        .set_ac("ac-1", &patch(|p| p.fan = Some("Alta".into())))
        .await
        .unwrap();
    assert_eq!(rig.controls(), [json!({"airFlow": {"windStrengthDetail": "HIGH"}})]);
}

#[tokio::test]
async fn every_lg_fan_and_mode_value_has_its_label() {
    for (raw, label) in [
        ("LOW", "Baixa"),
        ("LOW_MID", "Média-baixa"),
        ("MID", "Média"),
        ("MID_HIGH", "Média-alta"),
        ("HIGH", "Alta"),
        ("AUTO", "Auto"),
        ("POWER", "Turbo"),
    ] {
        let rig = rig(&[
            (
                "/devices/ac-1/profile",
                json!({"property": {"airFlow": {"windStrengthDetail": {"mode": ["r"]}}}}),
            ),
            (
                "/devices/ac-1/state",
                state(json!({"airFlow": {"windStrengthDetail": raw}})),
            ),
        ]);
        assert_eq!(
            rig.client.ac_state("ac-1").await.unwrap().fan.as_deref(),
            Some(label),
            "{raw}"
        );
    }
    for (raw, label) in [
        ("COOL", "Resfriar"),
        ("AIR_DRY", "Seco"),
        ("DRY", "Seco"),
        ("FAN", "Ventilar"),
        ("AUTO", "Auto"),
        ("AI", "Auto"),
        ("HEAT", "Aquecer"),
        ("JET", "Resfriar"),
    ] {
        let rig = rig(&[(
            "/devices/ac-1/state",
            state(json!({"airConJobMode": {"currentJobMode": raw}})),
        )]);
        let read = rig.client.ac_state("ac-1").await.unwrap();
        assert_eq!(read.mode.as_deref(), Some(label), "{raw}");
        assert_eq!(read.turbo, Some(raw == "JET"));
        assert_eq!(read.fan, None);
    }
}

#[tokio::test]
async fn an_unreachable_air_conditioner_stays_in_the_list_as_offline() {
    let rig = rig(&[(
        "/devices",
        json!([{"deviceId": "ac-1", "deviceInfo": {"modelName": "RAC", "deviceType": "DEVICE_AIR_CONDITIONER"}}]),
    )]);
    let acs = rig.client.list_acs().await.unwrap();
    assert_eq!(
        acs,
        [AirConditioner {
            id: "ac-1".into(),
            name: "RAC".into(),
            state: AcState::offline()
        }]
    );
}

#[tokio::test]
async fn the_profile_is_checked_before_separate_controls_are_sent() {
    let rig = rig(&[
        ("/devices/ac-1/profile", profile()),
        ("/devices/ac-1/control", json!({})),
    ]);
    let wanted = patch(|p| {
        p.on = Some(true);
        p.target_temperature = Some(24.0);
        p.fan = Some("Baixa".into());
    });
    rig.client.set_ac("ac-1", &wanted).await.unwrap();
    assert_eq!(
        rig.paths(),
        [
            "/devices/ac-1/profile",
            "/devices/ac-1/control",
            "/devices/ac-1/control",
            "/devices/ac-1/control"
        ]
    );
    assert_eq!(
        rig.controls(),
        [
            json!({"operation": {"airConOperationMode": "POWER_ON"}}),
            json!({"temperature": {"targetTemperature": 24, "unit": "C"}}),
            json!({"airFlow": {"windStrength": "LOW"}}),
        ]
    );
    let seen = rig.http.seen.lock().unwrap();
    let control = &seen[1];
    assert_eq!(
        (control.method, control.url.as_str()),
        ("POST", "https://api-aic.lgthinq.com/devices/ac-1/control")
    );
    assert_eq!(
        control.body.as_deref(),
        Some(r#"{"operation":{"airConOperationMode":"POWER_ON"}}"#)
    );
    let mut names: Vec<&str> = control.headers.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "authorization",
            "content-type",
            "x-api-key",
            "x-client-id",
            "x-conditional-control",
            "x-country",
            "x-message-id",
            "x-service-phase"
        ]
    );
    assert_eq!(
        control.header("x-api-key"),
        Some("v6GFvkweNo7DK7yD3ylIZ9w52aKBU0eJ7wLXkSR3")
    );
    assert_eq!(
        (control.header("x-conditional-control"), control.header("content-type")),
        (Some("true"), Some("application/json"))
    );
    assert!(control.header("x-client-id").unwrap().starts_with("smart-home-tray-"));
    let message_id = control.header("x-message-id").unwrap();
    assert!(
        message_id.len() == 22
            && message_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    );
    assert_ne!(seen[2].header("x-message-id"), Some(message_id));
    assert_eq!(seen[0].header("x-conditional-control"), None);
}

#[tokio::test]
async fn each_mode_fan_and_turbo_command_maps_to_a_profile_checked_value() {
    let rig = rig(&[
        ("/devices/ac-1/profile", profile()),
        ("/devices/ac-1/control", json!({})),
    ]);
    for mode in ["Resfriar", "Seco", "Ventilar", "Auto"] {
        rig.client
            .set_ac("ac-1", &patch(|p| p.mode = Some(mode.into())))
            .await
            .unwrap();
    }
    for fan in ["Auto", "Baixa", "Média", "Alta"] {
        rig.client
            .set_ac("ac-1", &patch(|p| p.fan = Some(fan.into())))
            .await
            .unwrap();
    }
    rig.client
        .set_ac("ac-1", &patch(|p| p.turbo = Some(true)))
        .await
        .unwrap();
    rig.client
        .set_ac("ac-1", &patch(|p| p.turbo = Some(false)))
        .await
        .unwrap();
    let mut expected: Vec<Value> = ["COOL", "AIR_DRY", "FAN", "AUTO"]
        .iter()
        .map(|value| json!({"airConJobMode": {"currentJobMode": value}}))
        .collect();
    expected.extend(
        ["AUTO", "LOW", "MID", "HIGH"]
            .iter()
            .map(|value| json!({"airFlow": {"windStrength": value}})),
    );
    expected.push(json!({"airConJobMode": {"currentJobMode": "JET"}}));
    expected.push(json!({"airConJobMode": {"currentJobMode": "COOL"}}));
    assert_eq!(rig.controls(), expected);
}

#[tokio::test]
async fn unsupported_or_malformed_requests_are_refused_before_any_control() {
    let rig = rig(&[
        ("/devices/ac-1/profile", profile()),
        ("/devices/ac-1/control", json!({})),
    ]);
    let cases: Vec<(AcPatch, &str)> = vec![
        (patch(|p| p.target_temperature = Some(31.0)), "unsupported by profile"),
        (patch(|p| p.target_temperature = Some(15.0)), "unsupported by profile"),
        (patch(|p| p.target_temperature = Some(22.5)), "unsupported by profile"),
        (
            patch(|p| p.target_temperature = Some(f64::NAN)),
            "LG AC patch value invalid",
        ),
        (
            patch(|p| p.target_temperature = Some(f64::INFINITY)),
            "LG AC patch value invalid",
        ),
        (AcPatch::default(), "LG AC patch empty"),
        (patch(|p| p.mode = Some("Aquecer".into())), "LG AC mode invalid"),
        (patch(|p| p.fan = Some("Furacão".into())), "LG AC fan invalid"),
        (
            patch(|p| p.power_save = Some(true)),
            "LG AC control unavailable: powerSave.powerSaveEnabled",
        ),
        (
            patch(|p| {
                p.mode = Some("Auto".into());
                p.turbo = Some(true);
            }),
            "LG AC mode and turbo cannot be set together",
        ),
        (
            patch(|p| {
                p.on = Some(true);
                p.target_temperature = Some(99.0);
            }),
            "unsupported by profile",
        ),
    ];
    for (wanted, message) in cases {
        let error = rig.client.set_ac("ac-1", &wanted).await.unwrap_err();
        assert!(error.to_string().contains(message), "{wanted:?}: {error}");
    }
    assert!(rig.controls().is_empty());
}

#[tokio::test]
async fn the_model_profile_decides_power_save_and_legacy_temperature_controls() {
    let legacy = json!({"property": {
        "temperature": {"targetTemperature": {"mode": ["r", "w"], "value": {"w": {"min": 16, "max": 30, "step": 1}}}},
        "powerSave": {"powerSaveEnabled": {"mode": ["r", "w"]}}
    }});
    let rig = rig(&[("/devices/ac-1/profile", legacy), ("/devices/ac-1/control", json!({}))]);
    let wanted = patch(|p| {
        p.target_temperature = Some(22.0);
        p.power_save = Some(true);
    });
    rig.client.set_ac("ac-1", &wanted).await.unwrap();
    assert_eq!(
        rig.controls(),
        [
            json!({"temperature": {"targetTemperature": 22, "unit": "C"}}),
            json!({"powerSave": {"powerSaveEnabled": true}})
        ]
    );
}

#[tokio::test]
async fn neither_the_token_nor_the_response_body_ends_up_in_an_error() {
    let rig = rig_with(|_| (401, json!({"error": {"message": "test-token"}, "body": SECRET})));
    let error = rig.client.list_acs().await.unwrap_err();
    assert_eq!(error.to_string(), "LG API request failed (401): [redacted]");
    assert_eq!(error.status, Some(401));
}

#[tokio::test]
async fn the_official_temperature_in_units_profile_works_and_lg_code_and_message_come_back() {
    let rig = rig_with(|path| {
        if path.ends_with("/profile") {
            let official = json!({"property": {"temperatureInUnits": [{"unit": "C", "targetTemperature": {"mode": ["r", "w"], "value": {"w": {"min": 16, "max": 30, "step": 1}}}}]}});
            (200, json!({ "response": official }))
        } else {
            (
                400,
                json!({"error": {"code": "2207", "message": "Invalid command test-token"}}),
            )
        }
    });
    let error = rig
        .client
        .set_ac("ac-1", &patch(|p| p.target_temperature = Some(18.0)))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "LG API request failed (400): 2207: Invalid command [redacted]"
    );
    assert_eq!(error.api_code(), Some("2207"));
    assert_eq!(
        rig.controls(),
        [json!({"temperature": {"targetTemperature": 18, "unit": "C"}})]
    );
}

#[tokio::test]
async fn the_writable_plain_target_temperature_wins_over_a_read_only_one_in_units() {
    let real = json!({"property": {
        "temperature": {"targetTemperature": {"type": "range", "mode": ["r", "w"], "value": {"r": {"min": 16, "max": 30, "step": 1}, "w": {"min": 16, "max": 30, "step": 1}}}},
        "temperatureInUnits": [{"unit": "C", "targetTemperature": {"type": "range", "mode": ["r"], "value": {"r": {"min": 16, "max": 30, "step": 1}}}}]
    }});
    let rig = rig_with(move |path| {
        if path.ends_with("/profile") {
            (200, json!({ "response": real }))
        } else {
            (200, json!({"response": {}}))
        }
    });
    rig.client
        .set_ac("ac-1", &patch(|p| p.target_temperature = Some(20.0)))
        .await
        .unwrap();
    assert_eq!(
        rig.controls(),
        [json!({"temperature": {"targetTemperature": 20, "unit": "C"}})]
    );
}

#[tokio::test]
async fn a_control_accepted_without_a_body_is_a_success_and_an_empty_read_is_not() {
    let rig = rig_with(|path| {
        if path.ends_with("/profile") {
            (200, json!({ "response": profile() }))
        } else {
            (200, json!({}))
        }
    });
    rig.client.set_ac("ac-1", &patch(|p| p.on = Some(false))).await.unwrap();
    assert_eq!(
        rig.client.list_acs().await.unwrap_err().to_string(),
        "LG API response missing"
    );
}

#[test]
fn the_api_host_follows_the_country_and_a_token_is_required() {
    let http: Arc<dyn Http> = Arc::new(FakeHttp {
        seen: Mutex::default(),
        respond: Box::new(|_| (200, json!({}))),
    });
    let log: Logger = Arc::new(|_| {});
    let host = |country: &str| LgClient::new("t", country, http.clone(), log.clone()).map(|client| client.base_url);
    assert_eq!(host("BR").unwrap(), "https://api-aic.lgthinq.com");
    assert_eq!(host("KR").unwrap(), "https://api-kic.lgthinq.com");
    assert_eq!(host("PT").unwrap(), "https://api-eic.lgthinq.com");
    assert_eq!(host("brazil").unwrap_err().to_string(), "Invalid LG_COUNTRY");
    assert_eq!(
        LgClient::new("", "BR", http.clone(), log.clone())
            .err()
            .unwrap()
            .to_string(),
        "LG_PAT is required"
    );
}

#[test]
fn timestamps_are_iso_8601_in_utc() {
    assert_eq!(iso_time(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso_time(951_782_400_000), "2000-02-29T00:00:00.000Z");
    assert_eq!(iso_time(1_797_206_903_123), "2026-12-14T00:08:23.123Z");
}
