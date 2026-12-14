//! The optional `.env` file next to the app. Only three keys are read; a saved setup takes
//! precedence over all of them.

use std::path::Path;

use crate::home::Environment;

/// Reads `KEY=value` lines. Comments, blank lines, a UTF-8 byte-order mark, `export ` prefixes
/// and matching quotes around a value are accepted.
pub fn parse(text: &str) -> Environment {
    let mut environment = Environment::default();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let quoted = ['"', '\'']
            .into_iter()
            .find_map(|quote| value.strip_prefix(quote).and_then(|rest| rest.strip_suffix(quote)));
        let value = quoted.unwrap_or(value).to_string();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "LG_PAT" => environment.lg_pat = Some(value),
            "LG_COUNTRY" => environment.lg_country = Some(value),
            "USER_CODE_SMARTLIFE" => environment.smart_life_user_code = Some(value),
            _ => {}
        }
    }
    environment
}

/// The first `.env` found in `folders`, or an empty environment.
pub fn load(folders: &[&Path]) -> Environment {
    folders
        .iter()
        .find_map(|folder| std::fs::read_to_string(folder.join(".env")).ok())
        .map_or_else(Environment::default, |text| parse(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_three_keys_and_ignores_the_rest() {
        let text = "\u{feff}# LG ThinQ Connect personal access token\nLG_PAT=fake-pat\nLG_COUNTRY = \"BR\"\nexport USER_CODE_SMARTLIFE='fake-code'\nOTHER=x\nnot a line\n";
        let environment = parse(text);
        assert_eq!(environment.lg_pat.as_deref(), Some("fake-pat"));
        assert_eq!(environment.lg_country.as_deref(), Some("BR"));
        assert_eq!(environment.smart_life_user_code.as_deref(), Some("fake-code"));
    }

    #[test]
    fn an_empty_value_counts_as_absent() {
        let environment = parse("LG_PAT=\nLG_COUNTRY=BR\n");
        assert_eq!(
            (environment.lg_pat, environment.lg_country.as_deref()),
            (None, Some("BR"))
        );
    }

    #[test]
    fn the_first_folder_with_a_file_wins_and_none_is_fine() {
        let root = tempfile::tempdir().unwrap();
        let (first, second) = (root.path().join("a"), root.path().join("b"));
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join(".env"), "LG_PAT=from-second\n").unwrap();
        assert_eq!(load(&[&first, &second]).lg_pat.as_deref(), Some("from-second"));
        assert!(load(&[&first]).lg_pat.is_none());
    }
}
