//! Playlist picker logic for `jspf-sync serve`: merge ListenBrainz listings
//! with the configured URLs into checkbox choices, and write a new selection
//! (URLs plus each one's sync option) back into the settings.
//! No I/O here.

use anyhow::{bail, Result};
use jspf_sync_core::listenbrainz::{self as lb, Listed};
use jspf_sync_core::playlist_sync::{self as ps, PlaylistOption, SyncMode, Target};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// Setting that holds the URLs to sync.
pub const URLS_KEY: &str = "playlist_urls";

/// Where a choice came from, used to group it in the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// ListenBrainz playlists generated for the user (Weekly Jams etc.).
    MadeForYou,
    /// Playlists the user created on ListenBrainz.
    Mine,
    /// Configured URLs that aren't in either listing.
    Other,
}

/// One checkbox in the picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    /// The URL saved into the settings when selected.
    pub url: String,
    pub title: String,
    pub group: Group,
    /// Last modified (or created) time from ListenBrainz; empty for other URLs.
    pub modified: String,
    pub selected: bool,
    /// Saved target and sync mode; `None` means the default (by name, one-way).
    pub option: Option<PlaylistOption>,
    /// True when two-way sync can work for this URL (a ListenBrainz playlist).
    pub two_way_possible: bool,
}

/// Comparison key for a URL: ListenBrainz web links and API links match.
fn url_key(url: &str) -> String {
    lb::to_api_url(url)
}

/// Read the configured URLs. Saved configs hold a JSON array; a string (JSON
/// array text or one URL per line) is accepted too.
pub fn configured_urls(config: &Map<String, Value>) -> Vec<String> {
    match config.get(URLS_KEY) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => jspf_sync_core::parse_list_setting(s),
        _ => Vec::new(),
    }
}

/// Read the saved per-URL sync options, keyed by URL comparison key.
pub fn configured_options(config: &Map<String, Value>) -> HashMap<String, PlaylistOption> {
    config
        .get(ps::OPTIONS_KEY)
        .map(|v| ps::parse_options(v, url_key))
        .unwrap_or_default()
}

/// Build the choices: made-for-you playlists, then the user's own, then any
/// configured URL not in a listing. Selected = already in the config.
/// Two-way is only offered for playlists the user owns (not made-for-you).
pub fn build_choices(
    made_for_you: &[Listed],
    mine: &[Listed],
    configured: &[String],
    options: &HashMap<String, PlaylistOption>,
) -> Vec<Choice> {
    let selected: HashSet<String> = configured.iter().map(|u| url_key(u)).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (group, list) in [(Group::MadeForYou, made_for_you), (Group::Mine, mine)] {
        for l in list {
            let key = lb::playlist_url(&l.mbid);
            if !seen.insert(key.clone()) {
                continue;
            }
            out.push(Choice {
                url: lb::web_url(&l.mbid),
                title: if l.title.is_empty() {
                    l.mbid.clone()
                } else {
                    l.title.clone()
                },
                group,
                modified: l.modified.clone(),
                selected: selected.contains(&key),
                option: options.get(&key).cloned(),
                two_way_possible: group == Group::Mine,
            });
        }
    }
    for url in configured {
        if seen.insert(url_key(url)) {
            out.push(Choice {
                url: url.clone(),
                title: url
                    .strip_prefix(crate::source::UPLOAD_PREFIX)
                    .map_or_else(|| url.clone(), |n| format!("{n} (uploaded)")),
                group: Group::Other,
                modified: String::new(),
                selected: true,
                option: options.get(&url_key(url)).cloned(),
                two_way_possible: lb::playlist_mbid(url).is_some(),
            });
        }
    }
    out
}

/// Check one sync option before it's saved.
fn check_option(url: &str, o: &PlaylistOption) -> Result<()> {
    match &o.target {
        Target::Existing { id } if id.trim().is_empty() => {
            bail!("{url}: pick the playlist to update")
        }
        Target::New { name } if name.trim().is_empty() => {
            bail!("{url}: enter a name for the new playlist")
        }
        _ => {}
    }
    if o.mode == SyncMode::TwoWay && lb::playlist_mbid(url).is_none() {
        bail!("{url}: two-way sync only works for ListenBrainz playlists");
    }
    Ok(())
}

/// Replace the configured URLs with `urls` and their sync options with
/// `options` (keyed by URL). Options for unselected URLs are dropped, and
/// default options aren't stored. Every other setting is left untouched.
pub fn set_selection(
    config: &mut Map<String, Value>,
    urls: &[String],
    options: &HashMap<String, PlaylistOption>,
) -> Result<usize> {
    let by_key: HashMap<String, &PlaylistOption> =
        options.iter().map(|(u, o)| (url_key(u), o)).collect();
    let mut next = config.clone();
    let n = set_urls(&mut next, urls)?;
    let mut saved = Map::new();
    for url in configured_urls(&next) {
        let Some(o) = by_key.get(&url_key(&url)) else {
            continue;
        };
        if **o == PlaylistOption::default() {
            continue;
        }
        check_option(&url, o)?;
        saved.insert(url, serde_json::to_value(o)?);
    }
    if saved.is_empty() {
        next.remove(ps::OPTIONS_KEY);
    } else {
        next.insert(ps::OPTIONS_KEY.into(), Value::Object(saved));
    }
    *config = next;
    Ok(n)
}

/// Replace the configured URLs with `urls` (trimmed, deduplicated in order),
/// leaving every other setting untouched. Rejects anything that isn't http(s)
/// or an uploaded file (`upload:<name>`).
pub fn set_urls(config: &mut Map<String, Value>, urls: &[String]) -> Result<usize> {
    let mut seen = HashSet::new();
    let mut clean = Vec::new();
    for u in urls.iter().map(|u| u.trim()).filter(|u| !u.is_empty()) {
        if !(u.starts_with("https://") || u.starts_with("http://") || crate::source::is_upload(u)) {
            bail!("not an http(s) URL: {u}");
        }
        if crate::source::is_upload(u) {
            crate::source::upload_path(std::path::Path::new(""), u)?;
        }
        if seen.insert(url_key(u)) {
            clean.push(Value::String(u.to_string()));
        }
    }
    let n = clean.len();
    config.insert(URLS_KEY.into(), Value::Array(clean));
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(mbid: &str, title: &str) -> Listed {
        Listed {
            mbid: mbid.into(),
            title: title.into(),
            modified: "2026-11-01".into(),
        }
    }

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn reads_urls_from_array_or_string() {
        assert_eq!(
            configured_urls(&obj(json!({URLS_KEY: [" a ", "", "b"]}))),
            vec!["a", "b"]
        );
        assert_eq!(
            configured_urls(&obj(json!({URLS_KEY: "[\"a\"]"}))),
            vec!["a"]
        );
        assert_eq!(
            configured_urls(&obj(json!({URLS_KEY: "a\nb"}))),
            vec!["a", "b"]
        );
        assert!(configured_urls(&Map::new()).is_empty());
    }

    #[test]
    fn choices_mark_configured_and_keep_unknown_urls() {
        let configured = vec![
            // API form of a listed playlist still counts as selected.
            "https://api.listenbrainz.org/1/playlist/m1".to_string(),
            "https://example.com/x.jspf".to_string(),
        ];
        let c = build_choices(
            &[listed("w1", "Weekly Jams")],
            &[listed("m1", ""), listed("w1", "dup")],
            &configured,
            &HashMap::new(),
        );
        assert_eq!(c.len(), 3);
        assert_eq!(
            (c[0].group, c[0].selected, c[0].title.as_str()),
            (Group::MadeForYou, false, "Weekly Jams")
        );
        assert_eq!(c[0].url, "https://listenbrainz.org/playlist/w1");
        // Untitled playlists fall back to their id; duplicates across lists are dropped.
        assert_eq!(
            (c[1].group, c[1].selected, c[1].title.as_str()),
            (Group::Mine, true, "m1")
        );
        assert_eq!((c[2].group, c[2].selected), (Group::Other, true));
        assert_eq!(c[2].url, "https://example.com/x.jspf");
    }

    #[test]
    fn set_urls_dedupes_and_keeps_other_settings() {
        let mut cfg = obj(json!({"slskd_url": "http://sb", URLS_KEY: ["old"]}));
        let n = set_urls(
            &mut cfg,
            &[
                " https://listenbrainz.org/playlist/a ".into(),
                "https://api.listenbrainz.org/1/playlist/a".into(),
                "".into(),
                "https://example.com/b.jspf".into(),
            ],
        )
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(cfg["slskd_url"], "http://sb");
        assert_eq!(
            cfg[URLS_KEY],
            json!([
                "https://listenbrainz.org/playlist/a",
                "https://example.com/b.jspf"
            ])
        );
    }

    #[test]
    fn set_urls_rejects_non_http() {
        let mut cfg = Map::new();
        assert!(set_urls(&mut cfg, &["file:///etc/passwd".into()]).is_err());
        assert!(cfg.is_empty());
        assert!(set_urls(&mut cfg, &["upload:../x.jspf".into()]).is_err());
        assert_eq!(set_urls(&mut cfg, &["upload:mix.jspf".into()]).unwrap(), 1);
    }

    #[test]
    fn options_attach_to_choices_by_url_key() {
        let cfg = obj(json!({
            URLS_KEY: ["https://api.listenbrainz.org/1/playlist/m1"],
            "playlist_options": {"https://listenbrainz.org/playlist/m1": {"target": {"kind": "existing", "id": "p1"}, "mode": "two_way"}}
        }));
        let c = build_choices(
            &[listed("w1", "W")],
            &[listed("m1", "Mine")],
            &configured_urls(&cfg),
            &configured_options(&cfg),
        );
        assert_eq!(
            (c[0].option.is_none(), c[0].two_way_possible),
            (true, false)
        );
        let o = c[1].option.as_ref().unwrap();
        assert_eq!((o.mode, c[1].two_way_possible), (SyncMode::TwoWay, true));
    }

    #[test]
    fn selection_saves_options_for_selected_urls_only() {
        let mut cfg = obj(json!({"slskd_url": "http://sb"}));
        let lb_url = "https://listenbrainz.org/playlist/a".to_string();
        let opts = HashMap::from([
            (
                lb_url.clone(),
                PlaylistOption {
                    target: Target::Existing { id: "p1".into() },
                    mode: SyncMode::TwoWay,
                    album: false,
                },
            ),
            (
                "https://example.com/b.jspf".to_string(),
                PlaylistOption::default(),
            ),
            (
                "https://example.com/gone.jspf".to_string(),
                PlaylistOption {
                    mode: SyncMode::AddOnly,
                    ..Default::default()
                },
            ),
        ]);
        set_selection(
            &mut cfg,
            &[lb_url.clone(), "https://example.com/b.jspf".into()],
            &opts,
        )
        .unwrap();
        assert_eq!(
            cfg["playlist_options"],
            json!({lb_url.clone(): {"target": {"kind": "existing", "id": "p1"}, "mode": "two_way"}})
        );
        assert_eq!(cfg["slskd_url"], "http://sb");
        // No options left: the setting is removed.
        set_selection(&mut cfg, &[lb_url], &HashMap::new()).unwrap();
        assert!(!cfg.contains_key("playlist_options"));
    }

    #[test]
    fn selection_rejects_bad_options_without_changing_anything() {
        let mut cfg = obj(json!({URLS_KEY: ["https://old"]}));
        let before = cfg.clone();
        let url = "https://example.com/x.jspf".to_string();
        for bad in [
            PlaylistOption {
                mode: SyncMode::TwoWay,
                ..Default::default()
            },
            PlaylistOption {
                target: Target::New { name: " ".into() },
                ..Default::default()
            },
            PlaylistOption {
                target: Target::Existing { id: "".into() },
                ..Default::default()
            },
        ] {
            assert!(set_selection(
                &mut cfg,
                std::slice::from_ref(&url),
                &HashMap::from([(url.clone(), bad)])
            )
            .is_err());
            assert_eq!(cfg, before);
        }
    }
}
