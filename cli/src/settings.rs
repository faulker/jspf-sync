//! Settings editing for `jspf-sync serve`: which settings the setup wizard and
//! settings page may change, how they're shown to the page (secrets never leave
//! the server), and how an edit is validated and merged into the saved
//! settings (`jspf-sync.json`). No I/O here.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

/// Settings that can't be missing.
const REQUIRED: [&str; 2] = ["slskd_url", "slskd_api_key"];

/// Settings whose values are never sent to the page, only whether they're set.
pub const SECRETS: [&str; 2] = ["slskd_api_key", "listenbrainz_token"];

/// How a setting is typed and checked.
enum Kind {
    Text,
    /// An http(s) URL; a trailing slash is dropped.
    Url,
    /// Kept exactly as typed (no trimming).
    Password,
    Bool(bool),
    Int {
        default: i64,
        min: i64,
        max: i64,
    },
    /// Text with a default the page shows when the setting is unset.
    TextDefault(&'static str),
}

/// Every setting the wizard and settings page edit. `playlist_urls` is left to
/// the playlist picker. Relative paths resolve against the settings file's folder (see `config::DownloadConfig`).
const FIELDS: [(&str, Kind); 19] = [
    ("slskd_url", Kind::Url),
    ("slskd_api_key", Kind::Password),
    ("slskd_downloads_dir", Kind::Text),
    ("formats", Kind::TextDefault("flac,mp3")),
    (
        "min_bitrate",
        Kind::Int {
            default: 320,
            min: 0,
            max: 10_000,
        },
    ),
    (
        "max_parallel",
        Kind::Int {
            default: 3,
            min: 1,
            max: 20,
        },
    ),
    ("beet_bin", Kind::TextDefault("beet")),
    ("beets_config", Kind::TextDefault("beets.yaml")),
    ("review_dir", Kind::TextDefault("review")),
    ("album_edition", Kind::TextDefault("auto")),
    ("listenbrainz_user", Kind::Text),
    ("listenbrainz_token", Kind::Password),
    ("listenbrainz_watch_mine", Kind::Bool(true)),
    ("listenbrainz_watch_created_for", Kind::Bool(false)),
    (
        "give_up_hours",
        Kind::Int {
            default: 24,
            min: 1,
            max: 100_000,
        },
    ),
    // Off: syncs only run when someone presses a button.
    ("schedule_enabled", Kind::Bool(true)),
    (
        "sync_every_minutes",
        Kind::Int {
            default: 60,
            min: 5,
            max: 10_080,
        },
    ),
    (
        "listenbrainz_cache_minutes",
        Kind::Int {
            default: 30,
            min: 0,
            max: 10_080,
        },
    ),
    // How many of a playlist's recent sync attempts its page lists (the runner keeps `runner::HISTORY_CAP`).
    (
        "sync_attempts_shown",
        Kind::Int {
            default: 3,
            min: 1,
            max: 20,
        },
    ),
];

/// True when `config` holds a non-empty value for `key`.
fn is_set(config: &Map<String, Value>, key: &str) -> bool {
    match config.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

/// Required settings that are missing from `config`.
pub fn missing_required(config: &Map<String, Value>) -> Vec<&'static str> {
    REQUIRED
        .iter()
        .copied()
        .filter(|k| !is_set(config, k))
        .collect()
}

/// An integer setting, or its default when unset or invalid.
pub fn int_setting(config: &Map<String, Value>, key: &str) -> i64 {
    let default = FIELDS.iter().find_map(|(k, kind)| match kind {
        Kind::Int { default, .. } if *k == key => Some(*default),
        _ => None,
    });
    config
        .get(key)
        .and_then(Value::as_i64)
        .or(default)
        .unwrap_or(0)
}

/// A boolean setting, or its default when unset.
pub fn bool_setting(config: &Map<String, Value>, key: &str) -> bool {
    let default = FIELDS.iter().find_map(|(k, kind)| match kind {
        Kind::Bool(d) if *k == key => Some(*d),
        _ => None,
    });
    config
        .get(key)
        .and_then(Value::as_bool)
        .or(default)
        .unwrap_or(false)
}

/// A trimmed, non-empty text setting.
pub fn text_setting(config: &Map<String, Value>, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// What the page sees: every non-secret value (with defaults filled in), and for secrets only whether they're set.
pub fn public_view(config: &Map<String, Value>) -> Value {
    let mut values = Map::new();
    let mut secrets_set = Map::new();
    for (key, kind) in &FIELDS {
        if SECRETS.contains(key) {
            secrets_set.insert((*key).into(), Value::Bool(is_set(config, key)));
            continue;
        }
        let current = config.get(*key).filter(|v| !v.is_null()).cloned();
        let value = match kind {
            Kind::Bool(d) => current
                .and_then(|v| v.as_bool())
                .map_or(json!(d), Value::Bool),
            Kind::Int { default, .. } => current
                .and_then(|v| v.as_i64())
                .map_or(json!(default), |n| json!(n)),
            Kind::TextDefault(d) => current.filter(|_| is_set(config, key)).unwrap_or(json!(d)),
            _ => current.unwrap_or(json!("")),
        };
        values.insert((*key).into(), value);
    }
    json!({ "values": values, "secrets_set": secrets_set, "missing": missing_required(config) })
}

/// Check a `beet_bin` coming from the page: `beet` (looked up on PATH) or a
/// full path to a file named `beet`. The page may have no login, so it must not
/// be able to make the server run any other program.
pub fn check_beet_bin(s: &str) -> Result<()> {
    let p = std::path::Path::new(s);
    let named_beet = p.file_name().and_then(|n| n.to_str()) == Some("beet");
    if s == "beet" || (p.is_absolute() && named_beet && !s.contains("/../")) {
        return Ok(());
    }
    bail!("beet command must be `beet` or a full path ending in /beet, e.g. /usr/local/bin/beet")
}

/// Check a `beets_config` coming from the page: a relative `.yaml`/`.yml`
/// path inside the settings folder. This keeps the page from reading or
/// overwriting files elsewhere. Paths set in `.env` or the environment
/// aren't checked.
pub fn check_beets_config(s: &str) -> Result<()> {
    use std::path::Component;
    let p = std::path::Path::new(s);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "yaml" | "yml") {
        bail!("beets config file must end in .yaml or .yml");
    }
    if s.starts_with('~')
        || !p
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        bail!("beets config file must be a relative path inside the settings folder (e.g. beets.yaml); set BEETS_CONFIG in .env for a path elsewhere");
    }
    Ok(())
}

/// Merge an edit from the page into `config`, leaving settings it doesn't
/// mention (and unknown ones such as `playlist_urls`) untouched.
///
/// For secrets, an empty string keeps the saved value and `null` removes it.
/// For other settings, an empty string or `null` removes the setting. Fails
/// without changing `config` if anything is invalid or a required setting
/// would end up missing. Changing the slskd URL requires the API key again,
/// so a saved key never goes to a different server.
pub fn apply_update(config: &mut Map<String, Value>, update: &Map<String, Value>) -> Result<()> {
    let mut next = config.clone();
    for (key, raw) in update {
        let Some((_, kind)) = FIELDS.iter().find(|(k, _)| k == key) else {
            bail!("unknown setting: {key}");
        };
        let secret = SECRETS.contains(&key.as_str());
        if raw.is_null() {
            next.remove(key);
            continue;
        }
        let value = match kind {
            Kind::Bool(_) => match raw {
                Value::Bool(_) => Some(raw.clone()),
                _ => bail!("{key} must be true or false"),
            },
            Kind::Int { min, max, .. } => {
                let n = match raw {
                    Value::Number(n) => n.as_i64(),
                    Value::String(s) if s.trim().is_empty() => {
                        next.remove(key);
                        continue;
                    }
                    Value::String(s) => s.trim().parse().ok(),
                    _ => None,
                };
                match n {
                    Some(n) if (*min..=*max).contains(&n) => Some(json!(n)),
                    _ => bail!("{key} must be a whole number from {min} to {max}"),
                }
            }
            Kind::Password => {
                let Value::String(s) = raw else {
                    bail!("{key} must be text")
                };
                if s.is_empty() && secret {
                    continue; // keep the saved secret
                }
                (!s.is_empty()).then(|| Value::String(s.clone()))
            }
            Kind::Url => {
                let Value::String(s) = raw else {
                    bail!("{key} must be text")
                };
                let s = s.trim().trim_end_matches('/');
                if !s.is_empty() && !(s.starts_with("http://") || s.starts_with("https://")) {
                    bail!("{key} must start with http:// or https://");
                }
                (!s.is_empty()).then(|| Value::String(s.into()))
            }
            Kind::Text | Kind::TextDefault(_) => {
                let Value::String(s) = raw else {
                    bail!("{key} must be text")
                };
                let s = s.trim();
                if !s.is_empty() {
                    match key.as_str() {
                        "beet_bin" => check_beet_bin(s)?,
                        "beets_config" => check_beets_config(s)?,
                        "album_edition" if s != "auto" && s != "ask" => {
                            bail!("album_edition must be auto or ask")
                        }
                        _ => {}
                    }
                }
                (!s.is_empty()).then(|| Value::String(s.into()))
            }
        };
        match value {
            Some(v) => next.insert(key.clone(), v),
            None => next.remove(key),
        };
    }
    if let Some(formats) = text_setting(&next, "formats") {
        let ok = formats
            .split(',')
            .map(|f| f.trim().trim_start_matches('.'))
            .all(|f| f.chars().all(|c| c.is_ascii_alphanumeric()))
            && formats.split(',').any(|f| !f.trim().is_empty());
        if !ok {
            bail!("formats must be a comma separated list of file extensions, e.g. flac,mp3");
        }
    }
    let moved = is_set(config, "slskd_url") && next.get("slskd_url") != config.get("slskd_url");
    if moved
        && next.get("slskd_api_key") == config.get("slskd_api_key")
        && is_set(config, "slskd_api_key")
    {
        bail!("re-enter the slskd API key: the slskd URL changed");
    }
    let missing = missing_required(&next);
    if !missing.is_empty() {
        bail!("required settings missing: {}", missing.join(", "));
    }
    *config = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn full() -> Map<String, Value> {
        obj(json!({
            "slskd_url": "http://slskd", "slskd_api_key": "secret", "slskd_downloads_dir": "/dl",
            "playlist_urls": ["https://x"]
        }))
    }

    #[test]
    fn beets_paths_from_the_page_are_limited() {
        for ok in ["beet", "/usr/local/bin/beet", "/opt/homebrew/bin/beet"] {
            assert!(check_beet_bin(ok).is_ok(), "{ok}");
        }
        for bad in [
            "sh",
            "/bin/sh",
            "beet.sh",
            "bin/beet",
            "/x/../bin/beet",
            "/usr/bin/beets",
        ] {
            assert!(check_beet_bin(bad).is_err(), "{bad}");
        }
        for ok in ["beets.yaml", "./beets.yml", "conf/beets.YAML"] {
            assert!(check_beets_config(ok).is_ok(), "{ok}");
        }
        for bad in [
            "/etc/beets.yaml",
            "../beets.yaml",
            "a/../../b.yaml",
            "~/beets.yaml",
            "beets.txt",
            "beets",
        ] {
            assert!(check_beets_config(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn view_hides_secrets_and_fills_defaults() {
        let v = public_view(&full());
        assert_eq!(v["values"]["slskd_url"], "http://slskd");
        assert!(v["values"].get("slskd_api_key").is_none());
        assert_eq!(v["secrets_set"]["slskd_api_key"], true);
        assert_eq!(v["secrets_set"]["listenbrainz_token"], false);
        assert_eq!(v["values"]["listenbrainz_watch_mine"], true);
        assert_eq!(v["values"]["formats"], "flac,mp3");
        assert_eq!(v["values"]["min_bitrate"], 320);
        assert_eq!(v["values"]["max_parallel"], 3);
        assert_eq!(v["values"]["beets_config"], "beets.yaml");
        assert_eq!(v["missing"], json!([]));
        assert_eq!(
            public_view(&Map::new())["missing"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn empty_secret_keeps_saved_value_and_null_removes_it() {
        let mut cfg = full();
        cfg.insert("listenbrainz_token".into(), json!("tok"));
        apply_update(
            &mut cfg,
            &obj(json!({"slskd_api_key": "", "listenbrainz_token": null})),
        )
        .unwrap();
        assert_eq!(cfg["slskd_api_key"], "secret");
        assert!(!cfg.contains_key("listenbrainz_token"));
        apply_update(&mut cfg, &obj(json!({"slskd_api_key": " new "}))).unwrap();
        assert_eq!(cfg["slskd_api_key"], " new ");
    }

    #[test]
    fn update_normalizes_and_keeps_other_settings() {
        let mut cfg = full();
        apply_update(
            &mut cfg,
            &obj(json!({
                "slskd_url": " https://s.example/ ", "slskd_api_key": "k2", "review_dir": "", "give_up_hours": "48",
                "listenbrainz_watch_created_for": true, "sync_every_minutes": "", "formats": "mp3, ogg", "max_parallel": "5"
            })),
        )
        .unwrap();
        assert_eq!(cfg["slskd_url"], "https://s.example");
        assert!(!cfg.contains_key("review_dir"));
        assert!(!cfg.contains_key("sync_every_minutes"));
        assert_eq!(cfg["give_up_hours"], 48);
        assert_eq!(cfg["max_parallel"], 5);
        assert_eq!(cfg["formats"], "mp3, ogg");
        assert_eq!(cfg["listenbrainz_watch_created_for"], true);
        assert_eq!(cfg["playlist_urls"], json!(["https://x"]));
    }

    #[test]
    fn invalid_updates_change_nothing() {
        let mut cfg = full();
        let before = cfg.clone();
        for bad in [
            json!({"slskd_url": "slskd.local"}),
            json!({"max_parallel": 0}),
            json!({"max_parallel": 21}),
            json!({"formats": "flac;mp3"}),
            json!({"listenbrainz_watch_mine": "yes"}),
            json!({"playlist_urls": []}),
            json!({"owner_username": "me"}),
            json!({"album_edition": "sometimes"}),
        ] {
            assert!(apply_update(&mut cfg, &obj(bad.clone())).is_err(), "{bad}");
            assert_eq!(cfg, before);
        }
    }

    #[test]
    fn album_edition_is_auto_or_ask() {
        let mut cfg = full();
        assert_eq!(public_view(&cfg)["values"]["album_edition"], json!("auto"));
        apply_update(&mut cfg, &obj(json!({"album_edition": "ask"}))).unwrap();
        assert_eq!(text_setting(&cfg, "album_edition").as_deref(), Some("ask"));
    }

    #[test]
    fn downloads_folder_can_be_cleared() {
        // Empty means "use the first folder found", so clearing it is allowed.
        let mut cfg = full();
        apply_update(&mut cfg, &obj(json!({"slskd_downloads_dir": ""}))).unwrap();
        assert_eq!(text_setting(&cfg, "slskd_downloads_dir"), None);
        assert!(missing_required(&cfg).is_empty());
    }

    #[test]
    fn changing_the_slskd_url_needs_the_api_key_again() {
        let mut cfg = full();
        let err = apply_update(
            &mut cfg,
            &obj(json!({"slskd_url": "http://evil", "slskd_api_key": ""})),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("re-enter the slskd API key"),
            "{err}"
        );
        assert!(apply_update(&mut cfg, &obj(json!({"slskd_url": "http://evil"}))).is_err());
        assert_eq!(cfg["slskd_url"], "http://slskd");
        // The same URL (after normalizing) is not a change.
        apply_update(&mut cfg, &obj(json!({"slskd_url": "http://slskd/"}))).unwrap();
        apply_update(
            &mut cfg,
            &obj(json!({"slskd_url": "http://new", "slskd_api_key": "k2"})),
        )
        .unwrap();
        assert_eq!(
            (cfg["slskd_url"].as_str(), cfg["slskd_api_key"].as_str()),
            (Some("http://new"), Some("k2"))
        );
    }

    #[test]
    fn first_setup_needs_every_required_setting() {
        let mut cfg = Map::new();
        let err = apply_update(&mut cfg, &obj(json!({"slskd_url": "http://s"}))).unwrap_err();
        assert!(err.to_string().contains("slskd_api_key"));
        assert!(cfg.is_empty());
        let mut update = full();
        update.remove("playlist_urls");
        apply_update(&mut cfg, &update).unwrap();
        assert!(missing_required(&cfg).is_empty());
    }

    #[test]
    fn has_a_sync_interval() {
        let cfg = full();
        assert!(missing_required(&cfg).is_empty());
        assert_eq!(public_view(&cfg)["values"]["sync_every_minutes"], 60);
        assert_eq!(int_setting(&cfg, "sync_every_minutes"), 60);
        let mut cfg = cfg;
        apply_update(&mut cfg, &obj(json!({"sync_every_minutes": 15}))).unwrap();
        assert_eq!(int_setting(&cfg, "sync_every_minutes"), 15);
        assert!(apply_update(&mut cfg, &obj(json!({"sync_every_minutes": 1}))).is_err());
        // Sync attempts shown on a playlist page: 3 by default, 1 to 20.
        assert_eq!(int_setting(&cfg, "sync_attempts_shown"), 3);
        apply_update(&mut cfg, &obj(json!({"sync_attempts_shown": 10}))).unwrap();
        assert_eq!(int_setting(&cfg, "sync_attempts_shown"), 10);
        assert!(apply_update(&mut cfg, &obj(json!({"sync_attempts_shown": 0}))).is_err());
        assert!(apply_update(&mut cfg, &obj(json!({"sync_attempts_shown": 21}))).is_err());
        assert!(bool_setting(&cfg, "listenbrainz_watch_mine"));
        assert!(!bool_setting(&cfg, "listenbrainz_watch_created_for"));
        assert_eq!(
            text_setting(&cfg, "slskd_downloads_dir").as_deref(),
            Some("/dl")
        );
    }
}
