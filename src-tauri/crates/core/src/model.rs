//! Types shared with the renderer. Field names and shapes follow `src/shared/types.ts`.

use serde::{Deserialize, Serialize};

fn is_false(value: &bool) -> bool {
    !*value
}

/// Reason shown when a light does not answer on the LAN and the cloud calls it offline.
pub const NO_POWER: &str = "sem energia ou fora da rede";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LightState {
    pub on: bool,
    /// 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<i64>,
    /// `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// 0 (warm) – 100 (cold).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<i64>,
    pub online: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub via_cloud: bool,
    /// Last known state, shown while the cloud is rate limited.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
    /// The cloud accepted the last command but its status had not caught up yet.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unconfirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl LightState {
    /// Nothing is known about the light.
    pub fn unknown() -> Self {
        Self::default()
    }

    /// The cloud says the device has no power or left the network.
    pub fn no_power() -> Self {
        Self {
            reason: Some(NO_POWER.into()),
            ..Self::default()
        }
    }

    pub fn lit(on: bool) -> Self {
        Self {
            on,
            online: true,
            ..Self::default()
        }
    }
}

/// What to change on a light. Absent fields are left alone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LightPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcState {
    pub on: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_temperature: Option<f64>,
    pub target_temperature: f64,
    /// Display name: Resfriar, Seco, Ventilar, Auto, Aquecer or "Outro modo".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_save: Option<bool>,
    pub online: bool,
    /// ISO 8601, UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl AcState {
    /// Shown for an air conditioner that could not be read.
    pub fn offline() -> Self {
        Self {
            target_temperature: 23.0,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirConditioner {
    pub id: String,
    pub name: String,
    pub state: AcState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Light {
    pub id: String,
    pub name: String,
    /// A switch gang: on and off only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub switch_only: bool,
    /// Present on a group: the lights it drives together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_ids: Option<Vec<String>>,
    /// Names of the members the last group command did not reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_failure: Option<Vec<String>>,
    pub state: LightState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LightGroup {
    pub id: String,
    pub room_id: String,
    pub name: String,
    pub member_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub lights: Vec<Light>,
    pub acs: Vec<AirConditioner>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupStatus {
    pub configured: bool,
    pub lg_token_configured: bool,
    pub tuya_keys_configured: bool,
    pub smart_life_user_code_configured: bool,
    pub smart_life_connected: bool,
    pub sync_guard: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_offline_air_conditioner_serializes_like_the_typescript_default() {
        assert_eq!(
            serde_json::to_value(AcState::offline()).unwrap(),
            json!({"on": false, "targetTemperature": 23.0, "online": false})
        );
    }

    #[test]
    fn light_state_serializes_like_the_typescript_objects() {
        assert_eq!(
            serde_json::to_value(LightState::unknown()).unwrap(),
            json!({"on": false, "online": false})
        );
        assert_eq!(
            serde_json::to_value(LightState::no_power()).unwrap(),
            json!({"on": false, "online": false, "reason": "sem energia ou fora da rede"})
        );
        let state = LightState {
            brightness: Some(50),
            via_cloud: true,
            unconfirmed: true,
            ..LightState::lit(true)
        };
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            json!({"on": true, "online": true, "brightness": 50, "viaCloud": true, "unconfirmed": true})
        );
    }
}
