//! How a source playlist is written into a Navidrome playlist: which Navidrome
//! playlist it targets, and which sync mode decides the new track list.
//!
//! All ids here are Navidrome song ids. `source` means the source playlist's
//! tracks that are in the library, in source order. A `Baseline` is what both
//! sides looked like after the last sync, which is how one-off edits on either
//! side are told apart from tracks that were always there.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Setting holding per-URL options, a JSON object keyed by URL.
pub const OPTIONS_KEY: &str = "playlist_options";

/// How the Navidrome playlist follows the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// Navidrome matches the source exactly.
    #[default]
    OneWay,
    /// Add tracks new in the source; never remove anything.
    AddOnly,
    /// Remove tracks that left the source; never add anything.
    RemoveOnly,
    /// Changes on either side flow to the other. Navidrome edits are written
    /// back to the source, which only works for a ListenBrainz playlist the
    /// token's user can edit.
    TwoWay,
}

impl SyncMode {
    /// Every mode, in the order offered to users.
    pub const ALL: [SyncMode; 4] = [
        SyncMode::OneWay,
        SyncMode::AddOnly,
        SyncMode::RemoveOnly,
        SyncMode::TwoWay,
    ];

    /// Short name used in settings and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            SyncMode::OneWay => "one_way",
            SyncMode::AddOnly => "add_only",
            SyncMode::RemoveOnly => "remove_only",
            SyncMode::TwoWay => "two_way",
        }
    }

    /// One-line description for prompts.
    pub fn describe(self) -> &'static str {
        match self {
            SyncMode::OneWay => "One-way: make the Navidrome playlist match the source exactly",
            SyncMode::AddOnly => {
                "Just add: add tracks that are new in the source, never remove any"
            }
            SyncMode::RemoveOnly => {
                "Just remove: remove tracks that left the source, never add any"
            }
            SyncMode::TwoWay => {
                "Two-way: also write Navidrome edits back to the ListenBrainz playlist"
            }
        }
    }

    /// Parse `one_way`, `one-way`, `add-only` etc.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

/// Which Navidrome playlist a source writes to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    /// The owner's playlist with the source's name, created if missing.
    #[default]
    ByName,
    /// A specific existing playlist.
    Existing { id: String },
    /// A new playlist with this name, even if one with the name exists.
    New { name: String },
}

/// Per-source choice of target and mode.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlaylistOption {
    #[serde(default)]
    pub target: Target,
    #[serde(default)]
    pub mode: SyncMode,
    /// Download missing tracks as whole albums (beets album import) instead of
    /// one file at a time.
    #[serde(default, skip_serializing_if = "is_false")]
    pub album: bool,
}

/// Serde helper so `album: false` isn't written out.
fn is_false(b: &bool) -> bool {
    !*b
}

/// Read the per-URL options setting. It may be a JSON object or JSON text.
/// Keys are normalized with `normalize` (e.g. ListenBrainz web-to-API
/// conversion). Invalid entries are skipped.
pub fn parse_options(
    raw: &Value,
    normalize: impl Fn(&str) -> String,
) -> HashMap<String, PlaylistOption> {
    let parsed;
    let obj = match raw {
        Value::Object(m) => m,
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => {
                parsed = m;
                &parsed
            }
            _ => return HashMap::new(),
        },
        _ => return HashMap::new(),
    };
    obj.iter()
        .filter_map(|(k, v)| Some((normalize(k), serde_json::from_value(v.clone()).ok()?)))
        .collect()
}

/// Both sides after the last sync.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Baseline {
    /// The Navidrome playlist as written.
    pub playlist: Vec<String>,
    /// The source's library tracks, including edits written back to it.
    pub source: Vec<String>,
}

/// What a sync should do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    /// The new Navidrome playlist.
    pub playlist: Vec<String>,
    /// Two-way only: songs added in Navidrome, to add to the source.
    pub push_add: Vec<String>,
    /// Two-way only: songs removed in Navidrome, to remove from the source.
    pub push_remove: Vec<String>,
}

fn set(ids: &[String]) -> HashSet<&str> {
    ids.iter().map(String::as_str).collect()
}

/// `a` without anything in `b`, keeping `a`'s order.
fn minus(a: &[String], b: &HashSet<&str>) -> Vec<String> {
    a.iter()
        .filter(|id| !b.contains(id.as_str()))
        .cloned()
        .collect()
}

/// Work out the new playlist from the current Navidrome playlist (`current`),
/// the source's library tracks (`source`) and the last sync (`baseline`).
///
/// Without a baseline (the first sync of an existing playlist): just add adds
/// what's missing, just remove removes whatever isn't in the source, and
/// two-way merges both lists, writing Navidrome-only tracks to the source.
pub fn plan(
    mode: SyncMode,
    current: &[String],
    source: &[String],
    baseline: Option<&Baseline>,
) -> Plan {
    let empty = Baseline::default();
    let had_baseline = baseline.is_some();
    let base = baseline.unwrap_or(&empty);
    let in_current = set(current);
    let in_source = set(source);
    let in_base_source = set(&base.source);

    // Tracks that left the source since the last sync. Without a baseline,
    // everything not in the source counts.
    let left_source: HashSet<&str> = if had_baseline {
        base.source
            .iter()
            .map(String::as_str)
            .filter(|id| !in_source.contains(id))
            .collect()
    } else {
        current
            .iter()
            .map(String::as_str)
            .filter(|id| !in_source.contains(id))
            .collect()
    };
    // Tracks new in the source since the last sync.
    let new_in_source: Vec<String> = if had_baseline {
        minus(source, &in_base_source)
    } else {
        source.to_vec()
    };

    match mode {
        SyncMode::OneWay => Plan {
            playlist: source.to_vec(),
            ..Plan::default()
        },
        SyncMode::AddOnly => {
            let mut playlist = current.to_vec();
            playlist.extend(minus(&new_in_source, &in_current));
            Plan {
                playlist,
                ..Plan::default()
            }
        }
        SyncMode::RemoveOnly => Plan {
            playlist: minus(current, &left_source),
            ..Plan::default()
        },
        SyncMode::TwoWay => {
            let in_base_playlist = set(&base.playlist);
            let nav_removed: HashSet<&str> = base
                .playlist
                .iter()
                .map(String::as_str)
                .filter(|id| !in_current.contains(id))
                .collect();
            let src_removed: HashSet<&str> = if had_baseline {
                left_source
            } else {
                HashSet::new()
            };

            let mut playlist = minus(current, &src_removed);
            let kept = set(&playlist)
                .into_iter()
                .map(String::from)
                .collect::<HashSet<String>>();
            playlist.extend(
                new_in_source
                    .iter()
                    .filter(|id| !kept.contains(*id) && !nav_removed.contains(id.as_str()))
                    .cloned(),
            );
            let push_add = current
                .iter()
                .filter(|id| {
                    !in_base_playlist.contains(id.as_str()) && !in_source.contains(id.as_str())
                })
                .cloned()
                .collect();
            let push_remove = source
                .iter()
                .filter(|id| nav_removed.contains(id.as_str()))
                .cloned()
                .collect();
            Plan {
                playlist,
                push_add,
                push_remove,
            }
        }
    }
}

/// The baseline after a sync: the playlist as written, and the source plus
/// whatever was successfully added to or removed from it.
pub fn next_baseline(
    written: &[String],
    source: &[String],
    added: &[String],
    removed: &[String],
) -> Baseline {
    let removed = set(removed);
    let mut src = minus(source, &removed);
    let have = set(&src)
        .into_iter()
        .map(String::from)
        .collect::<HashSet<String>>();
    src.extend(added.iter().filter(|id| !have.contains(*id)).cloned());
    Baseline {
        playlist: written.to_vec(),
        source: src,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ids(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn base(playlist: &str, source: &str) -> Baseline {
        Baseline {
            playlist: ids(playlist),
            source: ids(source),
        }
    }

    #[test]
    fn one_way_copies_the_source() {
        let p = plan(SyncMode::OneWay, &ids("a x"), &ids("a b"), None);
        assert_eq!(p.playlist, ids("a b"));
        assert!(p.push_add.is_empty() && p.push_remove.is_empty());
    }

    #[test]
    fn add_only_appends_new_source_tracks() {
        // First sync: anything missing is added, Navidrome extras stay.
        assert_eq!(
            plan(SyncMode::AddOnly, &ids("x a"), &ids("a b c"), None).playlist,
            ids("x a b c")
        );
        // Later: a track the user removed in Navidrome isn't re-added.
        let b = base("x a b", "a b");
        assert_eq!(
            plan(SyncMode::AddOnly, &ids("x a"), &ids("a b c"), Some(&b)).playlist,
            ids("x a c")
        );
    }

    #[test]
    fn remove_only_drops_tracks_that_left_the_source() {
        // First sync: whatever isn't in the source goes.
        assert_eq!(
            plan(SyncMode::RemoveOnly, &ids("x a b"), &ids("a c"), None).playlist,
            ids("a")
        );
        // Later: only tracks that left the source go; the user's own extra stays
        // and new source tracks aren't added.
        let b = base("x a b", "a b");
        assert_eq!(
            plan(SyncMode::RemoveOnly, &ids("x a b"), &ids("a c"), Some(&b)).playlist,
            ids("x a")
        );
    }

    #[test]
    fn two_way_first_sync_merges_and_pushes_navidrome_extras() {
        let p = plan(SyncMode::TwoWay, &ids("x a"), &ids("a b"), None);
        assert_eq!(p.playlist, ids("x a b"));
        assert_eq!(p.push_add, ids("x"));
        assert!(p.push_remove.is_empty());
    }

    #[test]
    fn two_way_moves_edits_both_ways() {
        // Last sync: both sides had a b c.
        let b = base("a b c", "a b c");
        // Navidrome: removed b, added y. Source: removed c, added d.
        let p = plan(SyncMode::TwoWay, &ids("a c y"), &ids("a b d"), Some(&b));
        assert_eq!(p.playlist, ids("a y d"));
        assert_eq!(p.push_add, ids("y"));
        assert_eq!(p.push_remove, ids("b"));
        // Nothing changed anywhere: nothing to do.
        let p = plan(SyncMode::TwoWay, &ids("a b c"), &ids("a b c"), Some(&b));
        assert_eq!(p.playlist, ids("a b c"));
        assert!(p.push_add.is_empty() && p.push_remove.is_empty());
    }

    #[test]
    fn baseline_counts_only_successful_pushes() {
        let b = next_baseline(&ids("a y d"), &ids("a b d"), &ids("y"), &ids("b"));
        assert_eq!(b, base("a y d", "a d y"));
        // A failed push leaves the source as fetched, so it isn't mistaken for
        // a source-side removal next time.
        let b = next_baseline(&ids("a y"), &ids("a"), &[], &[]);
        let p = plan(SyncMode::TwoWay, &ids("a y"), &ids("a"), Some(&b));
        assert_eq!(p.playlist, ids("a y"));
        assert!(p.push_add.is_empty());
    }

    #[test]
    fn modes_parse_and_round_trip() {
        assert_eq!(SyncMode::parse("Two-Way"), Some(SyncMode::TwoWay));
        assert_eq!(SyncMode::parse("add_only"), Some(SyncMode::AddOnly));
        assert_eq!(SyncMode::parse("sideways"), None);
        for m in SyncMode::ALL {
            assert_eq!(SyncMode::parse(m.as_str()), Some(m));
        }
    }

    #[test]
    fn options_parse_from_object_or_text_and_skip_junk() {
        let raw = json!({
            "https://listenbrainz.org/playlist/m1": {"target": {"kind": "existing", "id": "p1"}, "mode": "add_only"},
            "https://x/a.jspf": {"target": {"kind": "new", "name": "Road trip"}},
            "https://x/b.jspf": {},
            "https://x/bad": {"mode": "sideways"}
        });
        let up = |s: &str| s.to_uppercase();
        let o = parse_options(&raw, up);
        assert_eq!(o.len(), 3);
        assert_eq!(
            o["HTTPS://LISTENBRAINZ.ORG/PLAYLIST/M1"],
            PlaylistOption {
                target: Target::Existing { id: "p1".into() },
                mode: SyncMode::AddOnly,
                album: false
            }
        );
        assert_eq!(
            o["HTTPS://X/A.JSPF"].target,
            Target::New {
                name: "Road trip".into()
            }
        );
        assert_eq!(o["HTTPS://X/B.JSPF"], PlaylistOption::default());
        assert_eq!(
            parse_options(&Value::String(raw.to_string()), |s| s.into()).len(),
            3
        );
        assert!(parse_options(&json!("nope"), |s| s.into()).is_empty());
    }
}
