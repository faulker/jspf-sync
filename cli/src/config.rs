//! Server connection settings, read from environment variables (or a `.env` file).
//! Servers have deliberately no defaults: a missing value is an error with
//! instructions. Download tuning (formats, bitrate, beets paths) has defaults.

use crate::beets::Beets;
use anyhow::{bail, Context, Result};
use jspf_sync_core::slskd_api::FormatPrefs;
use std::path::{Path, PathBuf};

/// Credentials and base URL for one server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub url: String,
    pub user: String,
    pub pass: String,
}

/// Everything the tool needs to reach Navidrome, slskd and beets.
#[derive(Debug, Clone)]
pub struct Config {
    pub navidrome: ServerConfig,
    /// slskd and beets settings; `None` for dry runs, which download nothing.
    pub download: Option<DownloadConfig>,
    /// ListenBrainz user token (`LISTENBRAINZ_TOKEN`), needed only for two-way
    /// sync. No default.
    pub listenbrainz_token: Option<String>,
}

/// Where the local `beet` binary, its config and the review folder are.
#[derive(Debug, Clone, PartialEq)]
pub struct BeetsConfig {
    /// `BEET_BIN`, default `beet` (looked up on PATH).
    pub bin: PathBuf,
    /// `BEETS_CONFIG`, default `beets.yaml` beside the settings file.
    pub config: PathBuf,
    /// `REVIEW_DIR`, default `review/` beside the settings file.
    pub review_dir: PathBuf,
}

/// How missing tracks are downloaded (slskd) and imported (beets).
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadConfig {
    pub slskd_url: String,
    pub slskd_api_key: String,
    /// slskd's downloads folder as seen from this machine. `None` means ask
    /// slskd at sync time (see `slskd::default_downloads_dir`).
    pub downloads_dir: Option<PathBuf>,
    pub prefs: FormatPrefs,
    /// Tracks (or albums) fetched at the same time.
    pub max_parallel: usize,
    pub beets: BeetsConfig,
}

/// Default for `MAX_PARALLEL`.
pub const DEFAULT_MAX_PARALLEL: usize = 3;

/// A trimmed, non-empty value for `key`.
fn read_opt(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// `value` as a path, resolved against `base_dir` when relative.
fn resolve(base_dir: &Path, value: &str) -> PathBuf {
    let p = PathBuf::from(value);
    if p.is_absolute() || base_dir.as_os_str().is_empty() {
        p
    } else {
        base_dir.join(p)
    }
}

impl BeetsConfig {
    /// Read `BEET_BIN`, `BEETS_CONFIG` and `REVIEW_DIR`; relative paths are
    /// resolved against `base_dir` (the settings file's folder).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>, base_dir: &Path) -> Self {
        Self {
            bin: PathBuf::from(read_opt(&get, "BEET_BIN").unwrap_or_else(|| "beet".into())),
            config: resolve(
                base_dir,
                &read_opt(&get, "BEETS_CONFIG").unwrap_or_else(|| "beets.yaml".into()),
            ),
            review_dir: resolve(
                base_dir,
                &read_opt(&get, "REVIEW_DIR").unwrap_or_else(|| "review".into()),
            ),
        }
    }

    /// A beets runner for these settings.
    pub fn beets(&self) -> Beets {
        Beets::with_bin(&self.bin, &self.config)
    }
}

impl DownloadConfig {
    /// Read the SLSKD_*, FORMATS, MIN_BITRATE, MAX_PARALLEL and beets
    /// settings. Fails listing every missing slskd setting, or naming an
    /// invalid number or format list.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>, base_dir: &Path) -> Result<Self> {
        let required = ["SLSKD_URL", "SLSKD_API_KEY"];
        let missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|k| read_opt(&get, k).is_none())
            .collect();
        if !missing.is_empty() {
            bail!(
                "missing required settings: {}\n\
                 Set them as environment variables, in a .env file, or on the `jspf-sync serve` page, e.g.\n  \
                 SLSKD_URL=http://localhost:5030\n  SLSKD_API_KEY=...",
                missing.join(", ")
            );
        }
        let formats: Vec<String> = read_opt(&get, "FORMATS")
            .unwrap_or_else(|| "flac,mp3".into())
            .split(',')
            .map(|f| f.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|f| !f.is_empty())
            .collect();
        if formats.is_empty()
            || formats
                .iter()
                .any(|f| !f.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            bail!("FORMATS must be a comma separated list of file extensions, e.g. flac,mp3");
        }
        let min_bitrate = match read_opt(&get, "MIN_BITRATE") {
            Some(v) => v.parse::<u32>().with_context(|| {
                format!("MIN_BITRATE must be a whole number of kbps, got {v:?}")
            })?,
            None => FormatPrefs::default().min_bitrate,
        };
        let max_parallel = match read_opt(&get, "MAX_PARALLEL") {
            Some(v) => match v.parse::<usize>() {
                Ok(n) if (1..=20).contains(&n) => n,
                _ => bail!("MAX_PARALLEL must be a whole number from 1 to 20, got {v:?}"),
            },
            None => DEFAULT_MAX_PARALLEL,
        };
        let need = |k: &str| read_opt(&get, k).unwrap_or_default();
        Ok(Self {
            slskd_url: need("SLSKD_URL").trim_end_matches('/').to_string(),
            slskd_api_key: need("SLSKD_API_KEY"),
            downloads_dir: read_opt(&get, "SLSKD_DOWNLOADS_DIR").map(|d| resolve(base_dir, &d)),
            prefs: FormatPrefs {
                formats,
                min_bitrate,
            },
            max_parallel,
            beets: BeetsConfig::from_lookup(&get, base_dir),
        })
    }
}

impl Config {
    /// Load config from the process environment. Pass `need_download = false`
    /// for dry runs, which never talk to slskd or beets. Relative paths
    /// resolve against `base_dir`.
    pub fn from_env(need_download: bool, base_dir: &Path) -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok(), need_download, base_dir)
    }

    /// Load config through an arbitrary key lookup (used by tests).
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
        need_download: bool,
        base_dir: &Path,
    ) -> Result<Self> {
        let missing: Vec<&str> = ["NAVIDROME_URL", "NAVIDROME_USER", "NAVIDROME_PASS"]
            .into_iter()
            .filter(|k| read_opt(&get, k).is_none())
            .collect();
        if !missing.is_empty() {
            bail!(
                "missing required settings: {}\n\
                 Set them as environment variables or in a .env file next to where you run jspf-sync, e.g.\n  \
                 NAVIDROME_URL=https://music.example.com\n  NAVIDROME_USER=...\n  NAVIDROME_PASS=...",
                missing.join(", ")
            );
        }
        let navidrome = ServerConfig {
            url: read_opt(&get, "NAVIDROME_URL")
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_string(),
            user: read_opt(&get, "NAVIDROME_USER").unwrap_or_default(),
            // Passwords are kept as typed.
            pass: get("NAVIDROME_PASS").unwrap_or_default(),
        };
        let download = if need_download {
            Some(DownloadConfig::from_lookup(&get, base_dir)?)
        } else {
            None
        };
        Ok(Self {
            navidrome,
            download,
            listenbrainz_token: read_opt(&get, "LISTENBRAINZ_TOKEN"),
        })
    }
}

impl ServerConfig {
    /// Navidrome settings for `serve`, which can start without them (the setup
    /// page asks). Returns `None` unless all three NAVIDROME_* values are set.
    pub fn navidrome_from_lookup(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let read = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        Some(Self {
            url: read("NAVIDROME_URL")?
                .trim()
                .trim_end_matches('/')
                .to_string(),
            user: read("NAVIDROME_USER")?,
            pass: read("NAVIDROME_PASS")?,
        })
    }
}

/// Quote a value for a `.env` file so dotenv reads it back unchanged.
fn quote_env(v: &str) -> String {
    let plain = !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:@+,".contains(c));
    if plain {
        v.to_string()
    } else if !v.contains('\'') && !v.contains('\n') {
        format!("'{v}'")
    } else {
        let escaped = v
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('\n', "\\n");
        format!("\"{escaped}\"")
    }
}

/// Set `pairs` in `.env` text: replace the first line for each key (with or
/// without `export`), drop later duplicates, append keys that weren't there,
/// and keep every other line as is.
pub fn merge_env(existing: &str, pairs: &[(&str, &str)]) -> String {
    let mut done = vec![false; pairs.len()];
    let mut out = Vec::new();
    for line in existing.lines() {
        let body = line.trim_start();
        let body = body.strip_prefix("export ").unwrap_or(body);
        let key = body.split_once('=').map(|(k, _)| k.trim());
        match key.and_then(|k| pairs.iter().position(|(pk, _)| *pk == k)) {
            Some(i) if !done[i] => {
                done[i] = true;
                out.push(format!("{}={}", pairs[i].0, quote_env(pairs[i].1)));
            }
            Some(_) => {}
            None => out.push(line.to_string()),
        }
    }
    for (i, (k, v)) in pairs.iter().enumerate() {
        if !done[i] {
            out.push(format!("{k}={}", quote_env(v)));
        }
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// Write `pairs` into the `.env` file at `path`, creating it if needed. The
/// file holds passwords, so on Unix it's made readable by the owner only.
pub fn write_env_file(path: &Path, pairs: &[(&str, &str)]) -> Result<()> {
    let existing = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    std::fs::write(path, merge_env(&existing, pairs))
        .with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting permissions on {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn reports_every_missing_key() {
        let err = Config::from_lookup(
            lookup(&[("NAVIDROME_URL", "http://n")]),
            true,
            Path::new(""),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("NAVIDROME_USER"));
        assert!(!err.contains("NAVIDROME_URL,"));
        let nav = [
            ("NAVIDROME_URL", "http://n"),
            ("NAVIDROME_USER", "u"),
            ("NAVIDROME_PASS", "p"),
        ];
        let err = Config::from_lookup(lookup(&nav), true, Path::new(""))
            .unwrap_err()
            .to_string();
        assert!(err.contains("SLSKD_URL, SLSKD_API_KEY"), "{err}");
        assert!(
            !err.contains("SLSKD_DOWNLOADS_DIR,"),
            "the downloads folder is optional: {err}"
        );
    }

    #[test]
    fn unset_downloads_dir_means_ask_slskd() {
        let d = DownloadConfig::from_lookup(
            lookup(&[("SLSKD_URL", "http://s"), ("SLSKD_API_KEY", "k")]),
            Path::new("/cfg"),
        )
        .unwrap();
        assert_eq!(d.downloads_dir, None);
    }

    #[test]
    fn dry_run_does_not_need_slskd() {
        let cfg = Config::from_lookup(
            lookup(&[
                ("NAVIDROME_URL", "http://n/"),
                ("NAVIDROME_USER", "u"),
                ("NAVIDROME_PASS", "p"),
            ]),
            false,
            Path::new(""),
        )
        .unwrap();
        assert_eq!(cfg.navidrome.url, "http://n");
        assert!(cfg.listenbrainz_token.is_none() && cfg.download.is_none());
    }

    #[test]
    fn listenbrainz_token_is_optional_and_trimmed() {
        let base = [
            ("NAVIDROME_URL", "http://n"),
            ("NAVIDROME_USER", "u"),
            ("NAVIDROME_PASS", "p"),
        ];
        let mut pairs = base.to_vec();
        pairs.push(("LISTENBRAINZ_TOKEN", " tok "));
        let cfg = Config::from_lookup(lookup(&pairs), false, Path::new("")).unwrap();
        assert_eq!(cfg.listenbrainz_token.as_deref(), Some("tok"));
    }

    #[test]
    fn download_settings_have_defaults_and_resolve_paths() {
        let base = [
            ("SLSKD_URL", "http://s/"),
            ("SLSKD_API_KEY", "k"),
            ("SLSKD_DOWNLOADS_DIR", "dl"),
        ];
        let d = DownloadConfig::from_lookup(lookup(&base), Path::new("/cfg")).unwrap();
        assert_eq!(d.slskd_url, "http://s");
        assert_eq!(d.downloads_dir, Some(PathBuf::from("/cfg/dl")));
        assert_eq!(d.prefs, FormatPrefs::default());
        assert_eq!(d.max_parallel, 3);
        assert_eq!(
            d.beets,
            BeetsConfig {
                bin: "beet".into(),
                config: "/cfg/beets.yaml".into(),
                review_dir: "/cfg/review".into()
            }
        );

        let mut pairs = base.to_vec();
        pairs.extend([
            ("FORMATS", " MP3, .flac "),
            ("MIN_BITRATE", "256"),
            ("MAX_PARALLEL", "5"),
            ("REVIEW_DIR", "/r"),
        ]);
        let d = DownloadConfig::from_lookup(lookup(&pairs), Path::new("/cfg")).unwrap();
        assert_eq!(
            d.prefs,
            FormatPrefs {
                formats: vec!["mp3".into(), "flac".into()],
                min_bitrate: 256
            }
        );
        assert_eq!(
            (d.max_parallel, d.beets.review_dir),
            (5, PathBuf::from("/r"))
        );

        for bad in [
            ("MAX_PARALLEL", "0"),
            ("MIN_BITRATE", "high"),
            ("FORMATS", " , "),
        ] {
            let mut pairs = base.to_vec();
            pairs.push(bad);
            let err = DownloadConfig::from_lookup(lookup(&pairs), Path::new(""))
                .unwrap_err()
                .to_string();
            assert!(err.contains(bad.0), "{err}");
        }
    }

    #[test]
    fn serve_navidrome_is_optional() {
        assert!(
            ServerConfig::navidrome_from_lookup(lookup(&[("NAVIDROME_URL", "http://n")])).is_none()
        );
        let cfg = ServerConfig::navidrome_from_lookup(lookup(&[
            ("NAVIDROME_URL", " http://n/ "),
            ("NAVIDROME_USER", "u"),
            ("NAVIDROME_PASS", "p"),
        ]))
        .unwrap();
        assert_eq!(cfg.url, "http://n");
    }

    #[test]
    fn merge_env_replaces_keys_and_keeps_the_rest() {
        let before = "# servers\nexport NAVIDROME_URL=old\nSLSKD_URL=http://s\nNAVIDROME_URL=dup\n";
        let after = merge_env(
            before,
            &[("NAVIDROME_URL", "http://n"), ("NAVIDROME_PASS", "p")],
        );
        assert_eq!(
            after,
            "# servers\nNAVIDROME_URL=http://n\nSLSKD_URL=http://s\nNAVIDROME_PASS=p\n"
        );
    }

    #[test]
    fn merged_values_read_back_unchanged() {
        let tricky = [
            "plain",
            "with space",
            "it's $HOME \"q\" \\ end",
            "a'b\nc",
            "$X",
            "#hash",
            "",
        ];
        let pairs: Vec<(String, &str)> = tricky
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("K{i}"), *v))
            .collect();
        let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        let text = merge_env("", &borrowed);
        let read: HashMap<String, String> = dotenvy::from_read_iter(text.as_bytes())
            .map(Result::unwrap)
            .collect();
        for (k, v) in &pairs {
            assert_eq!(read.get(k).map(String::as_str), Some(*v), "{k} in:\n{text}");
        }
    }
}
