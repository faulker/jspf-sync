//! The settings file (`jspf-sync.json`) that `jspf-sync serve` saves to. It
//! holds the keys in `settings.rs` and `picker.rs`, including the slskd API key and ListenBrainz token, so it's readable only by its
//! owner. The one-shot CLI falls back to it for slskd, beets and ListenBrainz.

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::path::Path;

/// Default file name, in the directory jspf-sync runs from.
pub const FILE_NAME: &str = "jspf-sync.json";

/// Environment variable names and the settings they fall back to.
const ENV_KEYS: [(&str, &str); 11] = [
    ("SLSKD_URL", "slskd_url"),
    ("SLSKD_API_KEY", "slskd_api_key"),
    ("SLSKD_DOWNLOADS_DIR", "slskd_downloads_dir"),
    ("FORMATS", "formats"),
    ("MIN_BITRATE", "min_bitrate"),
    ("BEET_BIN", "beet_bin"),
    ("BEETS_CONFIG", "beets_config"),
    ("REVIEW_DIR", "review_dir"),
    ("MAX_PARALLEL", "max_parallel"),
    ("LISTENBRAINZ_TOKEN", "listenbrainz_token"),
    ("ALBUM_EDITION", "album_edition"),
];

/// Keys older versions saved that nothing reads any more. They are dropped on
/// load, so the next save removes them from the file.
const OBSOLETE_KEYS: [&str; 8] = [
    "soulbeet_url",
    "soulbeet_user",
    "soulbeet_pass",
    "soulbeet_folder",
    "soulbeet_use_navidrome",
    "owner_username",
    "interval",
    "max_requests_per_tick",
];

/// Read the settings file, ignoring obsolete keys. A missing file is an empty
/// set of settings.
pub fn load(path: &Path) -> Result<Map<String, Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    match serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))? {
        Value::Object(mut m) => {
            for key in OBSOLETE_KEYS {
                m.remove(key);
            }
            Ok(m)
        }
        _ => bail!("{} must hold a JSON object", path.display()),
    }
}

/// Write the settings file (owner-only on Unix, since it holds passwords).
/// Writes a temporary file first so a crash never leaves half a file.
pub fn save(path: &Path, config: &Map<String, Value>) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(config)?;
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting permissions on {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path).with_context(|| format!("saving {}", path.display()))
}

/// The saved value for an environment variable the CLI reads, e.g.
/// `SLSKD_API_KEY` -> `slskd_api_key`. Booleans come back as "true"/"false"
/// and numbers as digits. `None` for other variables.
pub fn env_fallback(config: &Map<String, Value>, env_key: &str) -> Option<String> {
    let (_, key) = ENV_KEYS.iter().find(|(e, _)| *e == env_key)?;
    match config.get(*key)? {
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        v => v
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(String::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_file_is_empty_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("jspf-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        let _ = std::fs::remove_file(&path);
        assert!(load(&path).unwrap().is_empty());
        let cfg = json!({"slskd_url": "http://s", "playlist_urls": ["https://x"]})
            .as_object()
            .unwrap()
            .clone();
        save(&path, &cfg).unwrap();
        assert_eq!(load(&path).unwrap(), cfg);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::write(&path, "[1]").unwrap();
        assert!(load(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn obsolete_keys_are_ignored_and_dropped_on_save() {
        let dir = std::env::temp_dir().join(format!("jspf-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(
            &path,
            r#"{"soulbeet_url": "http://sb", "soulbeet_user": "u", "soulbeet_pass": "p", "soulbeet_folder": "f",
                "soulbeet_use_navidrome": true, "owner_username": "me", "interval": "@every 5m",
                "max_requests_per_tick": 5, "slskd_url": "http://s", "playlist_urls": ["https://x"]}"#,
        )
        .unwrap();
        let cfg = load(&path).unwrap();
        assert_eq!(
            cfg.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["playlist_urls", "slskd_url"]
        );
        save(&path, &cfg).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("soulbeet") && !text.contains("owner_username"),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn env_fallback_maps_cli_variables() {
        let cfg = json!({"slskd_api_key": "k", "slskd_url": " ", "listenbrainz_token": "t", "max_parallel": 4});
        let cfg = cfg.as_object().unwrap();
        assert_eq!(env_fallback(cfg, "SLSKD_API_KEY").as_deref(), Some("k"));
        assert_eq!(
            env_fallback(cfg, "LISTENBRAINZ_TOKEN").as_deref(),
            Some("t")
        );
        assert_eq!(env_fallback(cfg, "MAX_PARALLEL").as_deref(), Some("4"));
        assert_eq!(env_fallback(cfg, "SLSKD_URL"), None);
        assert_eq!(env_fallback(cfg, "NAVIDROME_PASS"), None);
    }
}
