//! Lights driven together (a track of bulbs shown as one). Port of `src/main/light-groups.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::model::{Light, LightGroup, LightState, Room, NO_POWER};

/// `Name_3` → `Name`.
fn numbered_base(name: &str) -> Option<&str> {
    let (base, number) = name.trim().rsplit_once('_')?;
    let base = base.trim();
    (!base.is_empty() && !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(base)
}

/// One group per room for bulbs named `Something_1`, `Something_2`, …
pub fn suggest_light_groups(rooms: &[Room]) -> Vec<LightGroup> {
    let mut groups = Vec::new();
    for room in rooms {
        let mut by_base: Vec<(&str, Vec<&Light>)> = Vec::new();
        for light in room.lights.iter().filter(|light| !light.switch_only) {
            let Some(base) = numbered_base(&light.name) else {
                continue;
            };
            match by_base.iter_mut().find(|(known, _)| *known == base) {
                Some((_, lights)) => lights.push(light),
                None => by_base.push((base, vec![light])),
            }
        }
        for (base, lights) in by_base.into_iter().filter(|(_, lights)| lights.len() > 1) {
            let name = if base.to_lowercase() == room.name.to_lowercase() {
                format!("Trilho do {}", room.name)
            } else {
                format!("{base} (trilho)")
            };
            groups.push(LightGroup {
                id: format!("group:{}:{base}", room.id),
                room_id: room.id.clone(),
                name,
                member_ids: lights.iter().map(|light| light.id.clone()).collect(),
            });
        }
    }
    groups
}

/// Checks groups sent by the renderer: known room, `group:` id, a name, at least two members,
/// every member a bulb of that room and in one group only.
pub fn validate_light_groups(value: &Value, rooms: &[Room]) -> Result<Vec<LightGroup>, &'static str> {
    const BAD_GROUP: &str = "Invalid light group";
    const BAD_MEMBER: &str = "Invalid light group member";
    let items = value.as_array().ok_or("Invalid light groups")?;
    let (mut used, mut ids) = (HashSet::new(), HashSet::new());
    let mut groups = Vec::new();
    for item in items {
        let text = |key: &str| item.get(key).and_then(Value::as_str);
        let room = text("roomId")
            .and_then(|id| rooms.iter().find(|room| room.id == id))
            .ok_or(BAD_GROUP)?;
        let id = text("id")
            .filter(|id| id.starts_with("group:") && !ids.contains(*id))
            .ok_or(BAD_GROUP)?;
        let name = text("name")
            .filter(|name| !name.trim().is_empty() && name.chars().count() <= 80)
            .ok_or(BAD_GROUP)?;
        let members = item
            .get("memberIds")
            .and_then(Value::as_array)
            .filter(|members| members.len() >= 2)
            .ok_or(BAD_GROUP)?;
        ids.insert(id.to_string());
        let mut member_ids = Vec::new();
        for member in members {
            let member = member.as_str().ok_or(BAD_MEMBER)?;
            let bulb = room.lights.iter().any(|light| light.id == member && !light.switch_only);
            if !bulb || !used.insert(member.to_string()) {
                return Err(BAD_MEMBER);
            }
            member_ids.push(member.to_string());
        }
        groups.push(LightGroup {
            id: id.to_string(),
            room_id: room.id.clone(),
            name: name.trim().to_string(),
            member_ids,
        });
    }
    Ok(groups)
}

/// Replaces the members of each group by one light, placed where the first member was.
/// A group whose members are not all in its room is left alone.
pub fn apply_light_groups(rooms: &mut [Room], groups: &[LightGroup], failures: &HashMap<String, Vec<String>>) {
    for room in rooms.iter_mut() {
        for group in groups.iter().filter(|group| group.room_id == room.id) {
            let members: Vec<&Light> = group
                .member_ids
                .iter()
                .filter_map(|id| room.lights.iter().find(|light| light.id == *id))
                .collect();
            if members.len() != group.member_ids.len() || members.is_empty() {
                continue;
            }
            // One dead bulb does not take the rest of the group with it (#85).
            let powerless = members
                .iter()
                .all(|light| light.state.reason.as_deref() == Some(NO_POWER));
            let shown = members.iter().find(|light| light.state.online).unwrap_or(&members[0]);
            let mut state = LightState {
                on: !powerless && members.iter().any(|light| light.state.online && light.state.on),
                online: !powerless && members.iter().any(|light| light.state.online),
                via_cloud: members.iter().any(|light| light.state.via_cloud),
                stale: members.iter().any(|light| light.state.stale),
                ..shown.state.clone()
            };
            if powerless {
                state.reason = Some(NO_POWER.into());
            }
            let first = room
                .lights
                .iter()
                .position(|light| light.id == members[0].id)
                .unwrap_or(0);
            let index = room.lights[..first]
                .iter()
                .filter(|light| !group.member_ids.contains(&light.id))
                .count();
            room.lights.retain(|light| !group.member_ids.contains(&light.id));
            room.lights.insert(
                index,
                Light {
                    id: group.id.clone(),
                    name: group.name.clone(),
                    switch_only: false,
                    member_ids: Some(group.member_ids.clone()),
                    partial_failure: failures.get(&group.id).cloned(),
                    state,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn bulb(id: &str, name: &str, state: LightState) -> Light {
        Light {
            id: id.into(),
            name: name.into(),
            switch_only: false,
            member_ids: None,
            partial_failure: None,
            state,
        }
    }

    fn office() -> Vec<Room> {
        let mut lights = vec![Light {
            switch_only: true,
            ..bulb("switch", "Luz Office", LightState::lit(false))
        }];
        lights.extend((1..=4).map(|n| bulb(&format!("bulb-{n}"), &format!("Office_{n}"), LightState::lit(false))));
        lights.push(bulb("lamp", "Abajur", LightState::lit(true)));
        vec![Room {
            id: "room-7".into(),
            name: "Office".into(),
            lights,
            acs: vec![],
        }]
    }

    fn track() -> LightGroup {
        suggest_light_groups(&office()).remove(0)
    }

    #[test]
    fn suggests_one_track_for_numbered_bulbs_of_a_room() {
        let groups = suggest_light_groups(&office());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "group:room-7:Office");
        assert_eq!(groups[0].name, "Trilho do Office");
        assert_eq!(groups[0].member_ids, ["bulb-1", "bulb-2", "bulb-3", "bulb-4"]);
    }

    #[test]
    fn names_a_track_after_its_base_when_it_differs_from_the_room_and_ignores_singles_and_switches() {
        let mut rooms = office();
        rooms[0].lights = vec![
            bulb("a", "Spot_1", LightState::lit(false)),
            bulb("b", " Spot_2 ", LightState::lit(false)),
            bulb("c", "Solo_1", LightState::lit(false)),
            Light {
                switch_only: true,
                ..bulb("d", "Spot_3", LightState::lit(false))
            },
            bulb("e", "_4", LightState::lit(false)),
            bulb("f", "Spot_x", LightState::lit(false)),
        ];
        let groups = suggest_light_groups(&rooms);
        assert_eq!(groups.len(), 1);
        assert_eq!(
            (groups[0].name.as_str(), groups[0].member_ids.clone()),
            ("Spot (trilho)", vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn a_group_takes_the_place_of_its_first_member_and_sums_up_its_members() {
        let mut rooms = office();
        rooms[0].lights[2].state = LightState {
            brightness: Some(40),
            ..LightState::lit(true)
        };
        rooms[0].lights[3].state = LightState {
            via_cloud: true,
            ..LightState::lit(false)
        };
        apply_light_groups(
            &mut rooms,
            &[track()],
            &HashMap::from([("group:room-7:Office".to_string(), vec!["Office_4".to_string()])]),
        );
        let ids: Vec<&str> = rooms[0].lights.iter().map(|light| light.id.as_str()).collect();
        assert_eq!(ids, ["switch", "group:room-7:Office", "lamp"]);
        let group = &rooms[0].lights[1];
        assert_eq!(group.member_ids.as_ref().unwrap().len(), 4);
        assert_eq!(group.partial_failure.as_deref(), Some(&["Office_4".to_string()][..]));
        assert!(group.state.on && group.state.online && group.state.via_cloud && !group.state.stale);
        // The shown state is the first online member's, with the summed-up flags.
        assert_eq!(group.state.brightness, None);
    }

    #[test]
    fn one_member_without_power_leaves_the_rest_of_the_group_usable() {
        let mut rooms = office();
        rooms[0].lights[1].state = LightState::lit(true);
        rooms[0].lights[4].state = LightState::no_power();
        apply_light_groups(&mut rooms, &[track()], &HashMap::new());
        let state = &rooms[0].lights[1].state;
        assert!(state.on && state.online);
        assert_eq!(state.reason, None);
        assert_eq!(rooms[0].lights[1].partial_failure, None);
    }

    #[test]
    fn a_group_with_every_member_without_power_has_no_power() {
        let mut rooms = office();
        let track = track();
        for light in rooms[0]
            .lights
            .iter_mut()
            .filter(|light| track.member_ids.contains(&light.id))
        {
            light.state = LightState::no_power();
        }
        apply_light_groups(&mut rooms, &[track], &HashMap::new());
        let state = &rooms[0].lights[1].state;
        assert!(!state.on && !state.online);
        assert_eq!(state.reason.as_deref(), Some(NO_POWER));
    }

    #[test]
    fn a_group_with_a_member_elsewhere_is_left_alone() {
        let mut rooms = office();
        rooms[0].lights.remove(4);
        let before = rooms.clone();
        apply_light_groups(&mut rooms, &[track()], &HashMap::new());
        assert_eq!(rooms, before);
    }

    #[test]
    fn validation_accepts_a_well_formed_group_and_trims_its_name() {
        let groups = validate_light_groups(
            &json!([{"id": "group:x", "roomId": "room-7", "name": "  Trilho  ", "memberIds": ["bulb-1", "bulb-2"]}]),
            &office(),
        );
        assert_eq!(
            groups.unwrap(),
            [LightGroup {
                id: "group:x".into(),
                room_id: "room-7".into(),
                name: "Trilho".into(),
                member_ids: vec!["bulb-1".into(), "bulb-2".into()]
            }]
        );
        assert_eq!(validate_light_groups(&json!([]), &office()).unwrap(), []);
    }

    #[test]
    fn validation_refuses_everything_else() {
        let rooms = office();
        let group = |change: Value| {
            let mut base =
                json!({"id": "group:x", "roomId": "room-7", "name": "Trilho", "memberIds": ["bulb-1", "bulb-2"]});
            base.as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            base
        };
        assert_eq!(validate_light_groups(&json!({}), &rooms), Err("Invalid light groups"));
        for change in [
            json!({"roomId": "elsewhere"}),
            json!({"id": "x"}),
            json!({"id": 5}),
            json!({"name": "   "}),
            json!({"name": "n".repeat(81)}),
            json!({"memberIds": ["bulb-1"]}),
            json!({"memberIds": "bulb-1"}),
        ] {
            assert_eq!(
                validate_light_groups(&json!([group(change.clone())]), &rooms),
                Err("Invalid light group"),
                "{change}"
            );
        }
        assert_eq!(
            validate_light_groups(&json!(["text"]), &rooms),
            Err("Invalid light group")
        );
        for members in [
            json!(["bulb-1", "switch"]),
            json!(["bulb-1", "bulb-1"]),
            json!(["bulb-1", "ghost"]),
            json!(["bulb-1", 2]),
        ] {
            assert_eq!(
                validate_light_groups(&json!([group(json!({"memberIds": members}))]), &rooms),
                Err("Invalid light group member")
            );
        }
        let twice = json!([group(json!({})), group(json!({"memberIds": ["bulb-3", "bulb-4"]}))]);
        assert_eq!(
            validate_light_groups(&twice, &rooms),
            Err("Invalid light group"),
            "duplicate id"
        );
        let shared = json!([
            group(json!({})),
            group(json!({"id": "group:y", "memberIds": ["bulb-2", "bulb-3"]}))
        ]);
        assert_eq!(
            validate_light_groups(&shared, &rooms),
            Err("Invalid light group member")
        );
    }
}
