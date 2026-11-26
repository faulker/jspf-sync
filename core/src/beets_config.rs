//! The beets config that jspf-sync owns. The raw YAML is the source of truth;
//! `BeetsForm` is a view over the handful of keys a settings form edits, and
//! `apply_form` rewrites only those keys. Everything else survives, though
//! YAML comments do not (the file is re-serialized).

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};

/// Starting config written when none exists. `directory` is the music
/// library root, `library` is beets' own sqlite database (kept out of the
/// music folder so Navidrome does not scan it). `quiet_fallback: skip` is
/// load-bearing: jspf-sync detects "no close match" through beets' skip log.
/// beets 2.x only loads the MusicBrainz source when it is listed in `plugins`.
/// `replace` folds look-alike characters in folder and file names (see
/// [`LOOKALIKE_REPLACE`]) and must repeat [`BEETS_DEFAULT_REPLACE`], because
/// setting `replace` drops beets' built-in list.
pub const DEFAULT_CONFIG: &str = r#"# beets config managed by jspf-sync. Edit freely, but keep
# import.quiet_fallback: skip and the musicbrainz plugin.
directory: ~/Music
library: ~/.config/jspf-sync/beets-library.db

# Fold look-alike dashes, quotes and spaces in folder names so "alt\u2010J"
# and "alt-J" share one folder. The last eight are beets' own defaults.
replace:
  "[\u2010-\u2015\u2212\uFE58\uFE63\uFF0D]": "-"
  "[\u2018-\u201B\u2032\uFF07]": "'"
  "[\u201C-\u201F\u2033\uFF02]": "_"
  "[\u00A0\u2000-\u200A\u202F\u205F\u3000]": " "
  "[\u200B-\u200D\u2060\uFEFF]": ""
  "\u2026": "..."
  '[\\/]': _
  '^\.': _
  '[\x00-\x1f]': _
  '[<>:"\?\*\|]': _
  '\.$': _
  '\s+$': ''
  '^\s+': ''
  '^-': _

import:
  move: true
  copy: false
  write: true
  quiet_fallback: skip
  timid: false
  duplicate_action: skip

paths:
  default: $albumartist/$album%aunique{}/$track $title
  singleton: $artist/Singles/$title
  comp: Compilations/$album%aunique{}/$track $title

plugins:
  - musicbrainz
"#;

/// beets `replace` rules (regex, replacement) that fold look-alike dashes,
/// quotes, spaces and zero-width characters in paths. MusicBrainz tags use
/// U+2010 and U+2019 where older files used ASCII, which otherwise splits one
/// artist into two folders. Curly double quotes become `_`, same as beets
/// does for a plain `"`.
pub const LOOKALIKE_REPLACE: [(&str, &str); 6] = [
    ("[\u{2010}-\u{2015}\u{2212}\u{FE58}\u{FE63}\u{FF0D}]", "-"),
    ("[\u{2018}-\u{201B}\u{2032}\u{FF07}]", "'"),
    ("[\u{201C}-\u{201F}\u{2033}\u{FF02}]", "_"),
    ("[\u{00A0}\u{2000}-\u{200A}\u{202F}\u{205F}\u{3000}]", " "),
    ("[\u{200B}-\u{200D}\u{2060}\u{FEFF}]", ""),
    ("\u{2026}", "..."),
];

/// beets' built-in `replace` list, which a config's own `replace` overrides.
pub const BEETS_DEFAULT_REPLACE: [(&str, &str); 8] = [
    (r"[\\/]", "_"),
    (r"^\.", "_"),
    (r"[\x00-\x1f]", "_"),
    (r#"[<>:"\?\*\|]"#, "_"),
    (r"\.$", "_"),
    (r"\s+$", ""),
    (r"^\s+", ""),
    (r"^-", "_"),
];

/// Allowed `import.duplicate_action` values. `ask` is excluded because
/// imports run with `-q` and cannot prompt.
pub const DUPLICATE_ACTIONS: [&str; 4] = ["skip", "keep", "remove", "merge"];

/// How beets places the imported files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transfer {
    Move,
    Copy,
}

/// The editable subset of the beets config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeetsForm {
    pub directory: String,
    pub library: String,
    pub path_default: String,
    pub path_singleton: String,
    pub transfer: Transfer,
    pub duplicate_action: String,
    pub plugins: Vec<String>,
}

/// Parse YAML text into a value.
fn parse(yaml: &str) -> Result<Value> {
    serde_yaml_ng::from_str(yaml).context("beets config is not valid YAML")
}

/// Look up a nested key such as `["import", "move"]`.
fn get<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(v, |cur, k| cur.get(*k))
}

/// Read a nested string key, empty when absent.
fn get_str(v: &Value, path: &[&str]) -> String {
    get(v, path)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Set a nested key, creating intermediate mappings as needed.
fn set(v: &mut Value, path: &[&str], val: Value) -> Result<()> {
    let (last, parents) = path.split_last().ok_or_else(|| anyhow!("empty key path"))?;
    let mut cur = v;
    for k in parents {
        let map = cur
            .as_mapping_mut()
            .ok_or_else(|| anyhow!("`{k}` parent is not a mapping"))?;
        cur = map
            .entry(Value::from(*k))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if cur.is_null() {
            *cur = Value::Mapping(Mapping::new());
        }
    }
    let map = cur
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("`{}` is not a mapping", parents.join(".")))?;
    map.insert(Value::from(*last), val);
    Ok(())
}

/// Remove a nested key if it's there, dropping a parent mapping it leaves empty.
fn remove(v: &mut Value, path: &[&str]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = &mut *v;
    for k in parents {
        match cur.get_mut(*k) {
            Some(next) => cur = next,
            None => return,
        }
    }
    if let Some(map) = cur.as_mapping_mut() {
        map.remove(*last);
    }
    // Only a top-level parent (e.g. `paths`) is tidied away; that's all the form needs.
    if let [top] = parents {
        if get(v, &[top])
            .and_then(Value::as_mapping)
            .is_some_and(Mapping::is_empty)
        {
            if let Some(map) = v.as_mapping_mut() {
                map.remove(*top);
            }
        }
    }
}

/// Plugin names from a sequence or beets' space separated string form.
fn plugin_names(v: &Value) -> Vec<String> {
    match v.get("plugins") {
        Some(Value::Sequence(s)) => s
            .iter()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
        _ => vec![],
    }
}

/// A YAML 1.1 style boolean (`yes`/`on`/`true`), which beets accepts.
fn truthy(x: Option<&Value>) -> bool {
    match x {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => {
            matches!(s.to_ascii_lowercase().as_str(), "yes" | "on" | "true" | "y")
        }
        _ => false,
    }
}

/// True when the config lists the `convert` plugin with `convert.auto` on
/// and `convert.quiet` off, i.e. beets should print `convert:` lines on
/// import. Accepts YAML 1.1 booleans (`yes`/`on`) since beets does.
pub fn expects_auto_convert(yaml: &str) -> bool {
    let Ok(v) = parse(yaml) else { return false };
    plugin_names(&v).iter().any(|p| p == "convert")
        && truthy(v.get("convert").and_then(|c| c.get("auto")))
        && !truthy(v.get("convert").and_then(|c| c.get("quiet")))
}

/// True when convert, set up as [`expects_auto_convert`] says, would
/// actually convert a file with extension `ext` on import. A file already in
/// the target format (beets' default is mp3) is left alone, as is a lossy
/// file when `never_convert_lossy_files` is on. Only the extension is
/// checked, so a `max_bitrate` re-encode of a same-format file isn't predicted.
pub fn should_convert(yaml: &str, ext: &str) -> bool {
    if !expects_auto_convert(yaml) {
        return false;
    }
    let Ok(v) = parse(yaml) else { return false };
    let convert = v.get("convert");
    let ext = ext.to_ascii_lowercase();
    let format = convert
        .and_then(|c| c.get("format"))
        .and_then(Value::as_str)
        .unwrap_or("mp3")
        .to_ascii_lowercase();
    let target_ext = convert
        .and_then(|c| c.get("formats"))
        .and_then(|f| f.get(format.as_str()))
        .and_then(|f| f.get("extension"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| match format.as_str() {
            "aac" | "alac" => "m4a".to_string(),
            f => f.to_string(),
        });
    if ext == format || ext == target_ext {
        return false;
    }
    let never_lossy = truthy(convert.and_then(|c| c.get("never_convert_lossy_files")));
    let lossy = matches!(ext.as_str(), "mp3" | "ogg" | "opus" | "aac" | "wma" | "mpc");
    !(never_lossy && lossy)
}

/// Extract the form fields from a config.
pub fn read_form(yaml: &str) -> Result<BeetsForm> {
    let v = parse(yaml)?;
    if !v.is_mapping() {
        bail!("beets config must be a YAML mapping at the top level");
    }
    let flag = |k: &str| get(&v, &["import", k]).and_then(Value::as_bool);
    let transfer = match (flag("move"), flag("copy")) {
        (Some(true), _) => Transfer::Move,
        (_, Some(true)) => Transfer::Copy,
        _ => Transfer::Move,
    };
    let dup = get_str(&v, &["import", "duplicate_action"]);
    Ok(BeetsForm {
        directory: get_str(&v, &["directory"]),
        library: get_str(&v, &["library"]),
        path_default: get_str(&v, &["paths", "default"]),
        path_singleton: get_str(&v, &["paths", "singleton"]),
        transfer,
        duplicate_action: if dup.is_empty() { "skip".into() } else { dup },
        plugins: plugin_names(&v),
    })
}

/// Set only the form's keys in `yaml` and return the new YAML text.
pub fn apply_form(yaml: &str, form: &BeetsForm) -> Result<String> {
    if !DUPLICATE_ACTIONS.contains(&form.duplicate_action.as_str()) {
        bail!(
            "duplicate_action must be one of {} (got {:?}); `ask` cannot work because imports run quietly",
            DUPLICATE_ACTIONS.join(", "),
            form.duplicate_action
        );
    }
    if form.directory.trim().is_empty() {
        bail!("directory must not be empty");
    }
    let mut v = parse(yaml)?;
    if !v.is_mapping() {
        bail!("beets config must be a YAML mapping at the top level");
    }
    let s = |x: &str| Value::from(x.to_string());
    set(&mut v, &["directory"], s(&form.directory))?;
    // An empty optional field removes the key so beets uses its own default,
    // instead of an empty library path or path format.
    for (path, value) in [
        (&["library"][..], &form.library),
        (&["paths", "default"][..], &form.path_default),
        (&["paths", "singleton"][..], &form.path_singleton),
    ] {
        if value.trim().is_empty() {
            remove(&mut v, path);
        } else {
            set(&mut v, path, s(value))?;
        }
    }
    let is_move = form.transfer == Transfer::Move;
    set(&mut v, &["import", "move"], Value::Bool(is_move))?;
    set(&mut v, &["import", "copy"], Value::Bool(!is_move))?;
    set(
        &mut v,
        &["import", "duplicate_action"],
        s(&form.duplicate_action),
    )?;
    set(
        &mut v,
        &["plugins"],
        Value::Sequence(form.plugins.iter().map(|p| s(p)).collect()),
    )?;
    let out = serde_yaml_ng::to_string(&v).context("serializing beets config")?;
    validate_yaml(&out)?;
    Ok(out)
}

/// Whether the config turns on `per_disc_numbering` (track numbers restart on
/// each disc). An unreadable config counts as off, beets' default.
pub fn per_disc_numbering(yaml: &str) -> bool {
    parse(yaml).is_ok_and(|v| truthy(get(&v, &["per_disc_numbering"])))
}

/// The config used for release-pinned album fills (incomplete albums and
/// album jobs): `yaml` plus `import.duplicate_action: merge`, so files for a
/// release beets already has part of are merged into that album and the
/// whole album is matched again, and a zero `missing_tracks` weight with
/// `max_rec.missing_tracks: strong`. beets otherwise caps any album with
/// missing tracks at a medium recommendation, which quiet mode skips, so a
/// partial download could never be imported. That's only safe because the
/// import is pinned to one release with `-S`. `incremental: false` keeps
/// beets from skipping a download folder it has seen before.
pub fn fill_config(yaml: &str) -> Result<String> {
    let mut v = parse(yaml)?;
    if v.is_null() {
        v = Value::Mapping(Mapping::new());
    }
    set(
        &mut v,
        &["import", "duplicate_action"],
        Value::from("merge"),
    )?;
    set(&mut v, &["import", "incremental"], Value::from(false))?;
    set(
        &mut v,
        &["match", "distance_weights", "missing_tracks"],
        Value::from(0.0),
    )?;
    set(
        &mut v,
        &["match", "max_rec", "missing_tracks"],
        Value::from("strong"),
    )?;
    Ok(serde_yaml_ng::to_string(&v)?)
}

/// Config for importing against an id the user picked by hand: beets is
/// pinned to that one recording or release (`-S`), so its match is accepted
/// however far the files' own tags or length are from it. `strong_rec_thresh`
/// of 1.0 covers every distance, and the `max_rec` caps that could still
/// demote the match are lifted.
pub fn trusted_pin_config(yaml: &str) -> Result<String> {
    let mut v = parse(yaml)?;
    if v.is_null() {
        v = Value::Mapping(Mapping::new());
    }
    set(&mut v, &["match", "strong_rec_thresh"], Value::from(1.0))?;
    for key in ["missing_tracks", "unmatched_tracks"] {
        set(&mut v, &["match", "max_rec", key], Value::from("strong"))?;
    }
    Ok(serde_yaml_ng::to_string(&v)?)
}

/// Config for an album import forced to a release the user picked, after the
/// files were retagged to it: [`fill_config`] and any distance is accepted.
/// beets merges by album artist and title, so callers must first check it
/// doesn't hold another edition under that name, or the same track already:
/// beets would file the extra copy under a different title. The
/// `unmatched_tracks` cap is left as configured.
pub fn forced_pin_config(yaml: &str) -> Result<String> {
    let mut v = parse(&fill_config(yaml)?)?;
    set(&mut v, &["match", "strong_rec_thresh"], Value::from(1.0))?;
    Ok(serde_yaml_ng::to_string(&v)?)
}

/// Config for a download the user asked for although beets already has the
/// song: `yaml` plus `import.duplicate_action: replace`, so beets swaps its
/// copy for the new files (and drops a stale entry whose file is gone)
/// instead of skipping them as a duplicate. The old copy is only removed
/// once the new one imports.
pub fn replace_config(yaml: &str) -> Result<String> {
    let mut v = parse(yaml)?;
    if v.is_null() {
        v = Value::Mapping(Mapping::new());
    }
    set(
        &mut v,
        &["import", "duplicate_action"],
        Value::from("replace"),
    )?;
    Ok(serde_yaml_ng::to_string(&v)?)
}

/// Config for importing new folders a library scan found: `yaml` with
/// `import.duplicate_action: skip`, so nothing beets already has is deleted
/// (`remove` deletes every file of an album beets finds again), and no match
/// means the files are left alone.
pub fn scan_config(yaml: &str) -> Result<String> {
    let mut v = parse(yaml)?;
    if v.is_null() {
        v = Value::Mapping(Mapping::new());
    }
    for key in ["duplicate_action", "quiet_fallback"] {
        set(&mut v, &["import", key], Value::from("skip"))?;
    }
    Ok(serde_yaml_ng::to_string(&v)?)
}

/// Check the invariants jspf-sync depends on. A missing `quiet_fallback` is
/// fine because beets' default is already `skip`.
pub fn validate_yaml(yaml: &str) -> Result<()> {
    let v = parse(yaml)?;
    if !v.is_mapping() {
        bail!("beets config must be a YAML mapping at the top level");
    }
    if let Some(qf) = get(&v, &["import", "quiet_fallback"]) {
        if qf.as_str() != Some("skip") {
            bail!(
                "import.quiet_fallback must be `skip` (found {qf:?}); with `asis` beets would import unmatched files untagged and jspf-sync could not detect the no-match case"
            );
        }
    }
    if !plugin_names(&v).iter().any(|p| p == "musicbrainz") {
        bail!(
            "`plugins` must include `musicbrainz` (beets 2.x needs it listed to look up matches)"
        );
    }
    Ok(())
}

/// How serious a problem found in an existing config is. Errors block using
/// the config until fixed; warnings are recommendations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warning,
}

/// One problem found in an existing config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub level: Level,
    pub message: String,
    /// Whether `Review::fixed` already contains the change.
    pub fixable: bool,
}

impl Issue {
    /// Shorthand constructor.
    pub fn new(level: Level, fixable: bool, message: impl Into<String>) -> Self {
        Self {
            level,
            message: message.into(),
            fixable,
        }
    }
}

/// Result of checking an existing beets config before copying it in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub issues: Vec<Issue>,
    /// The config with every fixable issue applied, when there is any. YAML
    /// comments are not kept.
    pub fixed: Option<String>,
}

/// Check an existing beets config (uploaded, or read from `origin_dir`)
/// against what jspf-sync needs, without running beets. The copy will live
/// next to jspf-sync's own `beets.yaml`, so relative paths would change
/// meaning; with a known `origin_dir` they are rewritten as absolute paths.
pub fn review_existing(yaml: &str, origin_dir: Option<&std::path::Path>) -> Review {
    review(yaml, origin_dir, false)
}

/// Check jspf-sync's own config where it already lives (the Settings page's
/// YAML editor). Same rules as [`review_existing`], except relative paths
/// are fine because the file isn't moving.
pub fn review_in_place(yaml: &str) -> Review {
    review(yaml, None, true)
}

/// Shared body of [`review_existing`] and [`review_in_place`]; `in_place`
/// skips the relative-path checks.
fn review(yaml: &str, origin_dir: Option<&std::path::Path>, in_place: bool) -> Review {
    let mut v = match parse(yaml) {
        Ok(v) if v.is_mapping() => v,
        Ok(_) => {
            return unfixable("the file must be a YAML mapping at the top level (key: value lines)")
        }
        Err(e) => return unfixable(&format!("{e:#}")),
    };
    let mut issues = Vec::new();
    let mut changed = false;
    let mut fix = |v: &mut Value, path: &[&str], val: Value| {
        changed = true;
        // Only fails when a parent key isn't a mapping, which parse already ruled out for these keys.
        let _ = set(v, path, val);
    };

    if get(&v, &["import", "quiet_fallback"])
        .and_then(Value::as_str)
        .is_some_and(|q| q != "skip")
    {
        issues.push(Issue::new(Level::Error, true,
            "import.quiet_fallback must be skip. With asis, beets imports unmatched files untagged and jspf-sync can't send them to the review folder."));
        fix(&mut v, &["import", "quiet_fallback"], Value::from("skip"));
    }
    let mut plugins = plugin_names(&v);
    if !plugins.iter().any(|p| p == "musicbrainz") {
        issues.push(Issue::new(
            Level::Error,
            true,
            "plugins must include musicbrainz. beets 2.x only looks up matches when it's listed.",
        ));
        plugins.push("musicbrainz".into());
        fix(
            &mut v,
            &["plugins"],
            Value::Sequence(plugins.into_iter().map(Value::from).collect()),
        );
    }
    match get(&v, &["import", "duplicate_action"]).and_then(Value::as_str) {
        Some("remove") => {
            issues.push(Issue::new(Level::Warning, true,
                "import.duplicate_action is remove, so when a download duplicates a song beets already has, beets deletes the song you had and keeps the download (e.g. a new FLAC replaces your MP3). The fix uses skip."));
            fix(&mut v, &["import", "duplicate_action"], Value::from("skip"));
        }
        Some(a) if DUPLICATE_ACTIONS.contains(&a) => {}
        found => {
            let what = found
                .map(|a| format!("is {a}"))
                .unwrap_or_else(|| "isn't set (beets defaults to ask)".into());
            issues.push(Issue::new(Level::Warning, true, format!(
                "import.duplicate_action {what}. jspf-sync runs beets without prompts, so set it to skip, keep, remove or merge. The fix uses skip.")));
            fix(&mut v, &["import", "duplicate_action"], Value::from("skip"));
        }
    }
    if get(&v, &["import", "move"]).and_then(Value::as_bool) != Some(true) {
        issues.push(Issue::new(Level::Warning, true,
            "import.move isn't on, so beets copies downloads and the originals pile up in slskd's downloads folder. The fix turns move on."));
        fix(&mut v, &["import", "move"], Value::Bool(true));
        fix(&mut v, &["import", "copy"], Value::Bool(false));
    }
    if get(&v, &["import", "incremental"]).and_then(Value::as_bool) == Some(true) {
        issues.push(Issue::new(Level::Warning, true,
            "import.incremental is on. beets would silently skip a folder it has seen before, so a re-download into the same folder never imports. The fix turns it off."));
        fix(&mut v, &["import", "incremental"], Value::Bool(false));
    }

    if let Some(merged) = with_lookalike_replace(&v) {
        issues.push(Issue::new(Level::Warning, true,
            "replace doesn't fold look-alike characters, so \"alt\u{2010}J\" and \"alt-J\" (or \u{2019} and ') end up in separate folders. The fix adds rules that turn them into plain dashes, quotes and spaces, keeping your own rules and beets' defaults."));
        fix(&mut v, &["replace"], merged);
    }
    for (key, missing) in [
        ("library", "beets will create library.db next to jspf-sync's beets.yaml, not in your usual beets library"),
        ("directory", "beets will put music in ~/Music"),
    ] {
        match get(&v, &[key]).and_then(Value::as_str).map(str::to_string) {
            None => issues.push(Issue::new(Level::Warning, false, format!("{key} isn't set, so {missing}."))),
            Some(p) if !in_place && is_relative(&p) => match origin_dir {
                Some(dir) => {
                    let abs = dir.join(&p).display().to_string();
                    issues.push(Issue::new(Level::Warning, true, format!(
                        "{key} is the relative path {p}. The copy lives elsewhere, so the fix makes it {abs}.")));
                    fix(&mut v, &[key], Value::from(abs));
                }
                None => issues.push(Issue::new(Level::Warning, false, format!(
                    "{key} is the relative path {p}, which will resolve next to jspf-sync's beets.yaml. Use an absolute path if you meant your usual location."))),
            },
            Some(_) => {}
        }
    }
    for key in ["include", "pluginpath"] {
        let entries: Vec<String> = match get(&v, &[key]) {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Sequence(s)) => s
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
            _ => continue,
        };
        if in_place || !entries.iter().any(|e| is_relative(e)) {
            continue;
        }
        match origin_dir {
            Some(dir) => {
                let abs: Vec<Value> = entries
                    .iter()
                    .map(|e| Value::from(if is_relative(e) { dir.join(e).display().to_string() } else { e.clone() }))
                    .collect();
                issues.push(Issue::new(Level::Warning, true, format!(
                    "{key} has relative paths. The copy lives elsewhere, so the fix makes them absolute.")));
                fix(&mut v, &[key], Value::Sequence(abs));
            }
            None => issues.push(Issue::new(Level::Warning, false, format!(
                "{key} has relative paths. Only this file is copied, so those paths will break. Use absolute paths, or load the file by path instead of uploading it."))),
        }
    }

    let fixed = if changed {
        serde_yaml_ng::to_string(&v).ok()
    } else {
        None
    };
    Review { issues, fixed }
}

/// The `replace` mapping with any missing [`LOOKALIKE_REPLACE`] rules added
/// in front of the existing ones (beets' defaults when there were none), or
/// `None` when every rule is already there. A non-mapping `replace` is
/// replaced outright.
fn with_lookalike_replace(v: &Value) -> Option<Value> {
    let existing = get(v, &["replace"]).and_then(Value::as_mapping);
    let has = |k: &str| existing.is_some_and(|m| m.contains_key(k));
    if LOOKALIKE_REPLACE.iter().all(|(k, _)| has(k)) {
        return None;
    }
    let mut out = Mapping::new();
    for (k, r) in LOOKALIKE_REPLACE {
        out.insert(Value::from(k), Value::from(r));
    }
    match existing {
        Some(m) => {
            for (k, r) in m {
                if !out.contains_key(k) {
                    out.insert(k.clone(), r.clone());
                }
            }
        }
        None => {
            for (k, r) in BEETS_DEFAULT_REPLACE {
                out.insert(Value::from(k), Value::from(r));
            }
        }
    }
    Some(Value::Mapping(out))
}

/// A review with one blocking error and nothing to fix.
fn unfixable(message: &str) -> Review {
    Review {
        issues: vec![Issue::new(Level::Error, false, message)],
        fixed: None,
    }
}

/// True for paths beets would resolve against its config folder: not
/// absolute and not starting with `~`.
fn is_relative(p: &str) -> bool {
    !(p.starts_with('/') || p.starts_with('~') || p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_config_merges_and_ignores_missing_tracks() {
        let out = fill_config("plugins: [musicbrainz]\nimport:\n  move: true\n  duplicate_action: skip\nmatch:\n  strong_rec_thresh: 0.1\n").unwrap();
        let v = parse(&out).unwrap();
        assert_eq!(v["import"]["duplicate_action"], Value::from("merge"));
        assert_eq!(v["import"]["incremental"], Value::from(false));
        assert_eq!(v["import"]["move"], Value::from(true));
        assert_eq!(v["match"]["strong_rec_thresh"], Value::from(0.1));
        assert_eq!(
            v["match"]["distance_weights"]["missing_tracks"],
            Value::from(0.0)
        );
        assert_eq!(
            v["match"]["max_rec"]["missing_tracks"],
            Value::from("strong")
        );
        assert!(fill_config("").is_ok());
    }

    #[test]
    fn trusted_pin_config_accepts_any_distance_and_keeps_the_rest() {
        let out = trusted_pin_config("plugins: [musicbrainz]\nimport:\n  move: true\nmatch:\n  strong_rec_thresh: 0.25\n  max_rec:\n    missing_tracks: low\n").unwrap();
        let v = parse(&out).unwrap();
        assert_eq!(v["match"]["strong_rec_thresh"], Value::from(1.0));
        assert_eq!(
            v["match"]["max_rec"]["missing_tracks"],
            Value::from("strong")
        );
        assert_eq!(
            v["match"]["max_rec"]["unmatched_tracks"],
            Value::from("strong")
        );
        assert_eq!(v["import"]["move"], Value::from(true));
        assert!(trusted_pin_config("").is_ok());
    }

    #[test]
    fn forced_pin_config_merges_and_accepts_any_distance() {
        let v = parse(&forced_pin_config("import:\n  move: true\n").unwrap()).unwrap();
        assert_eq!(v["import"]["duplicate_action"], Value::from("merge"));
        assert_eq!(v["import"]["move"], Value::from(true));
        assert_eq!(v["match"]["strong_rec_thresh"], Value::from(1.0));
        assert_eq!(v["match"]["max_rec"]["missing_tracks"], Value::from("strong"));
        assert!(v["match"]["max_rec"].get("unmatched_tracks").is_none());
    }

    #[test]
    fn replace_config_replaces_duplicates_and_keeps_the_rest() {
        let out = replace_config("import:\n  move: true\n  duplicate_action: skip\n").unwrap();
        let v = parse(&out).unwrap();
        assert_eq!(v["import"]["duplicate_action"], Value::from("replace"));
        assert_eq!(v["import"]["move"], Value::from(true));
        assert!(replace_config("").is_ok());
    }

    #[test]
    fn our_default_config_needs_no_changes() {
        let r = review_existing(DEFAULT_CONFIG, None);
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        assert_eq!(r.fixed, None);
    }

    #[test]
    fn review_flags_and_fixes_what_jspf_sync_needs() {
        let yaml = "directory: music\nlibrary: ~/beets.db\nimport:\n  quiet_fallback: asis\n  incremental: true\nplugins: fetchart\n";
        let r = review_existing(yaml, Some(std::path::Path::new("/home/me/.config/beets")));
        let errors = r.issues.iter().filter(|i| i.level == Level::Error).count();
        assert_eq!(errors, 2, "{:?}", r.issues);
        assert!(r.issues.iter().all(|i| i.fixable), "{:?}", r.issues);
        let fixed = r.fixed.unwrap();
        validate_yaml(&fixed).unwrap();
        let v: Value = serde_yaml_ng::from_str(&fixed).unwrap();
        assert_eq!(v["import"]["quiet_fallback"], Value::from("skip"));
        assert_eq!(v["import"]["duplicate_action"], Value::from("skip"));
        assert_eq!(v["import"]["move"], Value::from(true));
        assert_eq!(v["import"]["incremental"], Value::from(false));
        assert_eq!(
            v["plugins"],
            serde_yaml_ng::from_str::<Value>("[fetchart, musicbrainz]").unwrap()
        );
        assert_eq!(v["directory"], Value::from("/home/me/.config/beets/music"));
        assert_eq!(
            v["library"],
            Value::from("~/beets.db"),
            "~ paths are left alone"
        );
        // A second review of the fixed file is clean.
        assert!(review_existing(&fixed, None).issues.is_empty());
    }

    /// `replace` keys of a config, in order.
    fn replace_keys(yaml: &str) -> Vec<String> {
        let v = parse(yaml).unwrap();
        v["replace"]
            .as_mapping()
            .unwrap()
            .keys()
            .map(|k| k.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn default_replace_decodes_to_real_lookalikes_and_keeps_beets_defaults() {
        let want: Vec<String> = LOOKALIKE_REPLACE
            .iter()
            .chain(BEETS_DEFAULT_REPLACE.iter())
            .map(|(k, _)| k.to_string())
            .collect();
        let keys = replace_keys(DEFAULT_CONFIG);
        assert_eq!(keys, want);
        assert!(
            keys[0].contains('\u{2010}'),
            "YAML escape decoded: {:?}",
            keys[0]
        );
        let v = parse(DEFAULT_CONFIG).unwrap();
        for (k, r) in LOOKALIKE_REPLACE.iter().chain(BEETS_DEFAULT_REPLACE.iter()) {
            assert_eq!(v["replace"][*k], Value::from(*r), "{k}");
        }
    }

    #[test]
    fn missing_replace_is_fixed_with_beets_defaults() {
        let yaml = DEFAULT_CONFIG
            .split("\nreplace:")
            .next()
            .unwrap()
            .to_string()
            + "\nimport:\n  move: true\n  duplicate_action: skip\nplugins: [musicbrainz]\n";
        let r = review_existing(&yaml, None);
        assert_eq!(r.issues.len(), 1, "{:?}", r.issues);
        assert!(r.issues[0].fixable && r.issues[0].message.contains("look-alike"));
        let fixed = r.fixed.unwrap();
        assert_eq!(replace_keys(&fixed).len(), 14);
        assert!(review_existing(&fixed, None).issues.is_empty());
    }

    #[test]
    fn custom_replace_rules_survive_the_fix() {
        let yaml = "directory: /m\nlibrary: /l.db\nimport:\n  move: true\n  duplicate_action: skip\nplugins: [musicbrainz]\nreplace:\n  '[\\\\/]': _\n  '&': and\n";
        let fixed = review_existing(yaml, None).fixed.unwrap();
        let keys = replace_keys(&fixed);
        assert_eq!(keys.len(), 8, "{keys:?}");
        assert_eq!(keys[0], LOOKALIKE_REPLACE[0].0, "look-alikes go first");
        assert_eq!(&keys[6..], &[r"[\\/]".to_string(), "&".to_string()]);
    }

    #[test]
    fn in_place_review_allows_relative_paths() {
        let yaml = format!("{DEFAULT_CONFIG}include: [secrets.yaml]\n")
            .replace("directory: ~/Music", "directory: music");
        let r = review_in_place(&yaml);
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        // The jspf-sync rules still apply.
        let r = review_in_place(&yaml.replace("quiet_fallback: skip", "quiet_fallback: asis"));
        assert_eq!(r.issues.len(), 1, "{:?}", r.issues);
        assert!(r.fixed.unwrap().contains("quiet_fallback: skip"));
    }

    #[test]
    fn uploads_cant_fix_relative_paths() {
        let yaml = format!("{DEFAULT_CONFIG}include: [secrets.yaml]\n")
            .replace("directory: ~/Music", "directory: music");
        let r = review_existing(&yaml, None);
        assert_eq!(r.issues.len(), 2, "{:?}", r.issues);
        assert!(r
            .issues
            .iter()
            .all(|i| i.level == Level::Warning && !i.fixable));
        assert_eq!(r.fixed, None);
    }

    #[test]
    fn unreadable_files_are_one_error() {
        for bad in ["a: [", "- a\n- b\n"] {
            let r = review_existing(bad, None);
            assert_eq!(r.issues.len(), 1);
            assert_eq!(
                (r.issues[0].level, r.issues[0].fixable),
                (Level::Error, false)
            );
            assert_eq!(r.fixed, None);
        }
    }

    #[test]
    fn default_parses_and_round_trips() {
        validate_yaml(DEFAULT_CONFIG).unwrap();
        let form = read_form(DEFAULT_CONFIG).unwrap();
        assert_eq!(form.directory, "~/Music");
        assert_eq!(form.transfer, Transfer::Move);
        assert_eq!(form.duplicate_action, "skip");
        assert_eq!(form.plugins, vec!["musicbrainz"]);
        assert_eq!(form.path_singleton, "$artist/Singles/$title");
        let out = apply_form(DEFAULT_CONFIG, &form).unwrap();
        assert_eq!(read_form(&out).unwrap(), form);
    }

    #[test]
    fn apply_changes_only_form_keys() {
        let yaml = format!("{DEFAULT_CONFIG}replaygain:\n  backend: ffmpeg\nimport_extra: 1\n");
        let mut form = read_form(&yaml).unwrap();
        form.transfer = Transfer::Copy;
        form.directory = "/srv/music".into();
        form.plugins.push("fetchart".into());
        let out = apply_form(&yaml, &form).unwrap();
        let v: Value = serde_yaml_ng::from_str(&out).unwrap();
        assert_eq!(v["replaygain"]["backend"], Value::from("ffmpeg"));
        assert_eq!(v["import_extra"], Value::from(1));
        assert_eq!(v["import"]["quiet_fallback"], Value::from("skip"));
        assert_eq!(v["import"]["write"], Value::from(true));
        assert_eq!(
            v["paths"]["comp"],
            Value::from("Compilations/$album%aunique{}/$track $title")
        );
        let back = read_form(&out).unwrap();
        assert_eq!(back.transfer, Transfer::Copy);
        assert_eq!(back.directory, "/srv/music");
        assert_eq!(back.plugins, vec!["musicbrainz", "fetchart"]);
    }

    #[test]
    fn validation_failures() {
        assert!(validate_yaml("- a\n- b\n")
            .unwrap_err()
            .to_string()
            .contains("mapping"));
        assert!(validate_yaml("a: [").is_err());
        let asis = DEFAULT_CONFIG.replace("quiet_fallback: skip", "quiet_fallback: asis");
        assert!(validate_yaml(&asis)
            .unwrap_err()
            .to_string()
            .contains("quiet_fallback"));
        let no_mb = DEFAULT_CONFIG.replace("  - musicbrainz", "  - fetchart");
        assert!(validate_yaml(&no_mb)
            .unwrap_err()
            .to_string()
            .contains("musicbrainz"));
        assert!(validate_yaml("plugins: []\n").is_err());
        // beets also accepts a space separated string
        validate_yaml("plugins: musicbrainz fetchart\n").unwrap();
    }

    #[test]
    fn apply_rejects_bad_form() {
        let mut form = read_form(DEFAULT_CONFIG).unwrap();
        form.duplicate_action = "ask".into();
        assert!(apply_form(DEFAULT_CONFIG, &form).is_err());
        form.duplicate_action = "keep".into();
        form.plugins.clear();
        assert!(apply_form(DEFAULT_CONFIG, &form).is_err());
    }

    #[test]
    fn empty_optional_fields_leave_beets_defaults() {
        // An imported config without `paths` must not gain empty path formats.
        let yaml = "directory: /m\nplugins: [musicbrainz]\n";
        let form = read_form(yaml).unwrap();
        assert_eq!(
            (form.library.as_str(), form.path_default.as_str()),
            ("", "")
        );
        let out = apply_form(yaml, &form).unwrap();
        let v: Value = serde_yaml_ng::from_str(&out).unwrap();
        assert!(
            v.get("library").is_none() && v.get("paths").is_none(),
            "{out}"
        );
        // Clearing one path keeps the other.
        let mut form = read_form(DEFAULT_CONFIG).unwrap();
        form.path_singleton.clear();
        let v: Value =
            serde_yaml_ng::from_str(&apply_form(DEFAULT_CONFIG, &form).unwrap()).unwrap();
        assert!(v["paths"].get("singleton").is_none());
        assert_eq!(
            v["paths"]["default"],
            Value::from("$albumartist/$album%aunique{}/$track $title")
        );
    }

    #[test]
    fn duplicate_remove_is_flagged_and_fixed_to_skip() {
        let review = review_existing(
            "plugins: [musicbrainz]\nimport:\n  move: true\n  duplicate_action: remove\n",
            None,
        );
        assert!(review
            .issues
            .iter()
            .any(|i| i.message.contains("duplicate_action is remove") && i.fixable));
        let fixed: Value = serde_yaml_ng::from_str(review.fixed.as_deref().unwrap()).unwrap();
        assert_eq!(fixed["import"]["duplicate_action"], Value::from("skip"));
    }

    #[test]
    fn apply_creates_missing_sections() {
        let form = BeetsForm {
            directory: "/m".into(),
            library: "/l.db".into(),
            path_default: "a".into(),
            path_singleton: "b".into(),
            transfer: Transfer::Move,
            duplicate_action: "merge".into(),
            plugins: vec!["musicbrainz".into()],
        };
        let out = apply_form("{}", &form).unwrap();
        assert_eq!(read_form(&out).unwrap(), form);
    }

    #[test]
    fn scan_config_never_removes_duplicates() {
        let out = scan_config("directory: /m\nimport: {move: yes, duplicate_action: remove}\n").unwrap();
        let form = read_form(&out).unwrap();
        assert_eq!(form.duplicate_action, "skip");
        assert_eq!((form.transfer, form.directory.as_str()), (Transfer::Move, "/m"));
        assert!(validate_yaml(&format!("plugins: [musicbrainz]\n{out}")).is_ok());
    }

    #[test]
    fn should_convert_skips_files_already_in_target_format() {
        let cfg = "plugins: [convert]\nconvert:\n  auto: yes\n  format: mp3\n  never_convert_lossy_files: yes\n";
        assert!(!should_convert(cfg, "mp3"));
        assert!(!should_convert(cfg, "MP3"));
        assert!(
            !should_convert(cfg, "ogg"),
            "lossy files are never converted with the flag on"
        );
        assert!(should_convert(cfg, "flac"));
        let default_fmt = "plugins: [convert]\nconvert: {auto: yes}\n";
        assert!(
            !should_convert(default_fmt, "mp3"),
            "beets' default format is mp3"
        );
        assert!(should_convert(default_fmt, "ogg"));
        let alac = "plugins: [convert]\nconvert:\n  auto: yes\n  format: alac\n";
        assert!(!should_convert(alac, "m4a"));
        assert!(!should_convert("plugins: [convert]\n", "flac"), "auto off");
    }

    #[test]
    fn expects_auto_convert_reads_plugin_and_flags() {
        assert!(expects_auto_convert(
            "plugins: [musicbrainz, convert]\nconvert:\n  auto: yes\n"
        ));
        assert!(expects_auto_convert(
            "plugins: musicbrainz convert\nconvert: {auto: true}\n"
        ));
        assert!(!expects_auto_convert(
            "plugins: [musicbrainz]\nconvert: {auto: yes}\n"
        ));
        assert!(!expects_auto_convert(
            "plugins: [convert]\nconvert: {auto: no}\n"
        ));
        assert!(!expects_auto_convert(
            "plugins: [convert]\nconvert: {auto: yes, quiet: yes}\n"
        ));
        assert!(!expects_auto_convert("plugins: [convert]\n"));
    }
}
