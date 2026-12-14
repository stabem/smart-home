//! Owner-editable discovery defaults. Port of `src/main/house-defaults.ts`. They match device
//! *names*, never ids or secrets.

use unicode_normalization::UnicodeNormalization;

pub const HOUSE_ROOMS: [&str; 6] = [
    "Sala de estar",
    "Mesa de jantar",
    "Office",
    "Quarto",
    "Lavanderia",
    "Banheiro suíte",
];
const ROOM_ALIASES: [(&str, &str); 2] = [("lavandeira", "Lavanderia"), ("banheiro suite", "Banheiro suíte")];

/// Lower case, no accents, no surrounding spaces.
pub fn normalized(value: &str) -> String {
    let stripped: String = value.nfd().filter(|c| !('\u{0300}'..='\u{036f}').contains(c)).collect();
    stripped.to_lowercase().trim().to_string()
}

/// The house's spelling of a room name, or the name as given.
pub fn room_name(value: &str) -> String {
    let trimmed = value.trim();
    let key = normalized(trimmed);
    if let Some((_, canonical)) = ROOM_ALIASES.iter().find(|(alias, _)| *alias == key) {
        return canonical.to_string();
    }
    HOUSE_ROOMS
        .iter()
        .find(|room| normalized(room) == key)
        .map_or_else(|| trimmed.to_string(), |room| room.to_string())
}

/// True when `name` appears in `words` as whole words (not inside a longer run of letters).
fn contains_words(words: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let letter = |c: char| c.is_ascii_lowercase();
    words.match_indices(name).any(|(at, found)| {
        let before = words[..at].chars().next_back();
        let after = words[at + found.len()..].chars().next();
        !before.is_some_and(letter) && !after.is_some_and(letter)
    })
}

/// The first of `rooms` named inside `device_name`; a bare "sala" means the living room.
pub fn matching_room<S: AsRef<str>>(device_name: &str, rooms: &[S]) -> Option<String> {
    let words = normalized(device_name);
    rooms
        .iter()
        .map(AsRef::as_ref)
        .find(|room| contains_words(&words, &normalized(room)))
        .map(str::to_string)
        .or_else(|| contains_words(&words, "sala").then(|| "Sala de estar".to_string()))
}

/// [`matching_room`] against the house's own rooms.
pub fn matching_house_room(device_name: &str) -> Option<String> {
    matching_room(device_name, &HOUSE_ROOMS)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GangDefault {
    pub name: Option<&'static str>,
    pub room: Option<&'static str>,
}

const fn gang(name: &'static str, room: Option<&'static str>) -> Option<GangDefault> {
    Some(GangDefault { name: Some(name), room })
}

/// Name and room of one gang of the wall switches the owner has, by the switch's Smart Life name.
pub fn gang_default(device_name: &str, dp: u32, category: &str) -> Option<GangDefault> {
    let name = normalized(device_name);
    if category == "dj" {
        return (name == "corredor").then_some(GangDefault {
            name: None,
            room: Some("Entrada"),
        });
    }
    match (name.as_str(), dp) {
        ("cozinha", 1) => gang("Luz da entrada", Some("Entrada")),
        ("cozinha", 2) => gang("Cozinha", Some("Cozinha")),
        ("cozinha", 3) => gang("Lustre da sala de jantar", Some("Mesa de jantar")),
        ("sala de estar", 1) => gang("LED teto", None),
        ("sala de estar", 2) => gang("LED sala de jantar", Some("Mesa de jantar")),
        ("sala de estar", 3) => gang("Lustre", None),
        ("sala de estar", 4) => gang("Cortineiro da sala", None),
        ("office", 1) => gang("Cortineiro do Office", None),
        ("office", 2) => gang("Cortineiro do Quarto", Some("Quarto")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizing_drops_accents_case_and_outer_spaces() {
        assert_eq!(normalized("  Banheiro Suíte "), "banheiro suite");
        assert_eq!(normalized("MÉDIA-ALTA"), "media-alta");
        assert_eq!(normalized("ção"), "cao");
    }

    #[test]
    fn room_names_take_the_house_spelling() {
        assert_eq!(room_name(" lavandeira "), "Lavanderia");
        assert_eq!(room_name("Banheiro Suite"), "Banheiro suíte");
        assert_eq!(room_name("OFFICE"), "Office");
        assert_eq!(room_name(" Varanda "), "Varanda");
    }

    #[test]
    fn a_device_name_is_matched_to_a_room_by_whole_words() {
        assert_eq!(
            matching_house_room("Ar Sala de estar").as_deref(),
            Some("Sala de estar")
        );
        assert_eq!(matching_house_room("Ar Office").as_deref(), Some("Office"));
        assert_eq!(matching_house_room("Office_3").as_deref(), Some("Office"));
        assert_eq!(matching_house_room("Luz da sala").as_deref(), Some("Sala de estar"));
        assert_eq!(
            matching_house_room("Banheiro Suite LED").as_deref(),
            Some("Banheiro suíte")
        );
        assert_eq!(matching_house_room("Backoffice"), None);
        assert_eq!(matching_house_room("Salada"), None);
        assert_eq!(matching_house_room("Bedroom AC"), None);
        assert_eq!(
            matching_room("Luz Varanda", &["Varanda".to_string()]).as_deref(),
            Some("Varanda")
        );
        assert_eq!(matching_room("x", &[String::new()]), None);
    }

    #[test]
    fn switch_gangs_get_the_owners_names_and_rooms() {
        assert_eq!(
            gang_default("Cozinha", 1, "kg"),
            Some(GangDefault {
                name: Some("Luz da entrada"),
                room: Some("Entrada")
            })
        );
        assert_eq!(gang_default("cozinha", 3, "kg").unwrap().room, Some("Mesa de jantar"));
        assert_eq!(
            gang_default("Sala de Estar", 4, "kg"),
            Some(GangDefault {
                name: Some("Cortineiro da sala"),
                room: None
            })
        );
        assert_eq!(gang_default("Office", 2, "kg").unwrap().room, Some("Quarto"));
        assert_eq!(gang_default("Office", 3, "kg"), None);
        assert_eq!(
            gang_default("Corredor", 1, "dj"),
            Some(GangDefault {
                name: None,
                room: Some("Entrada")
            })
        );
        assert_eq!(gang_default("Cozinha", 1, "dj"), None);
        assert_eq!(gang_default("Quarto", 1, "kg"), None);
    }
}
