//! Cache of fetched playlist and listing responses, so `serve` only calls
//! ListenBrainz again once an entry is older than the configured age (or a
//! manual sync asks for fresh data). Saved to a JSON file next to the
//! settings so restarts don't refetch everything.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// File name of the cache, in the settings folder.
pub const FILE_NAME: &str = "listenbrainz-cache.json";

/// One cached response body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// Unix seconds when it was fetched.
    pub fetched_at: u64,
    pub text: String,
}

/// URL to response cache, optionally saved to a file.
#[derive(Debug, Default)]
pub struct Cache {
    /// Where entries are saved; `None` keeps them in memory (tests).
    path: Option<PathBuf>,
    entries: Mutex<BTreeMap<String, Entry>>,
}

impl Cache {
    /// Load the cache from `path` (a missing or unreadable file starts empty,
    /// since a cache can always be rebuilt), or an in-memory cache for `None`.
    pub fn new(path: Option<PathBuf>) -> Self {
        let entries = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| match serde_json::from_str(&t) {
                Ok(e) => Some(e),
                Err(e) => {
                    eprintln!("warning: ignoring unreadable ListenBrainz cache: {e}");
                    None
                }
            })
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    /// The cached body for `url` if it is at most `max_age` seconds old at `now`.
    pub fn get(&self, url: &str, max_age: u64, now: u64) -> Option<String> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(url)
            .filter(|e| now.saturating_sub(e.fetched_at) < max_age)
            .map(|e| e.text.clone())
    }

    /// Store a fresh body for `url` and save the cache.
    pub fn put(&self, url: &str, text: &str, now: u64) -> Result<()> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(
            url.to_string(),
            Entry {
                fetched_at: now,
                text: text.to_string(),
            },
        );
        let Some(path) = &self.path else {
            return Ok(());
        };
        let json =
            serde_json::to_string(&*entries).context("serializing the ListenBrainz cache")?;
        std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_expire_after_max_age() {
        let c = Cache::new(None);
        c.put("u", "body", 1000).unwrap();
        assert_eq!(c.get("u", 60, 1059).as_deref(), Some("body"));
        assert_eq!(c.get("u", 60, 1060), None);
        assert_eq!(c.get("u", 0, 1000), None, "max age 0 never hits");
        assert_eq!(c.get("other", 60, 1000), None);
    }

    #[test]
    fn survives_a_reload_from_file() {
        let dir = std::env::temp_dir().join(format!("jspf-lbcache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        Cache::new(Some(path.clone())).put("u", "body", 5).unwrap();
        assert_eq!(
            Cache::new(Some(path.clone())).get("u", 10, 6).as_deref(),
            Some("body")
        );
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(
            Cache::new(Some(path)).get("u", 10, 6),
            None,
            "a broken file starts empty"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
