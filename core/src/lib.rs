//! Shared logic for jspf-sync: JSPF parsing, the slskd API shapes, beets
//! config editing and the playlist sync planner. Nothing here does I/O.

pub mod beets_config;
pub mod jspf;
pub mod listenbrainz;
pub mod musicbrainz;
pub mod playlist_sync;
pub mod slskd_api;
pub mod subsonic;

/// Parse a list-valued setting: a JSON array string, or plain text with one
/// entry per line.
/// Blank entries are dropped.
pub fn parse_list_setting(raw: &str) -> Vec<String> {
    let list: Vec<String> =
        serde_json::from_str(raw).unwrap_or_else(|_| raw.lines().map(str::to_string).collect());
    list.into_iter()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_list_setting;

    #[test]
    fn list_setting_accepts_json_or_lines() {
        assert_eq!(parse_list_setting(r#"["a", " b ", ""]"#), vec!["a", "b"]);
        assert_eq!(parse_list_setting("a\n\n b\n"), vec!["a", "b"]);
        assert!(parse_list_setting("").is_empty());
    }
}
