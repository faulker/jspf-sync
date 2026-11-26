//! Where a playlist comes from: a local `.jspf` file or a URL. ListenBrainz
//! web links (`https://listenbrainz.org/playlist/<id>`) are turned into API
//! URLs, and the ListenBrainz token is only ever sent to the ListenBrainz API.
//! The serve page can also take an uploaded file, picked as `upload:<name>`
//! and kept in the `uploads` folder next to the settings file.

use crate::jspf::{self, Playlist};
use crate::lbhttp;
use anyhow::{bail, Context, Result};
use jspf_sync_core::listenbrainz as lb;

/// True when `s` is an http(s) URL rather than a file path.
pub fn is_url(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("http://") || s.starts_with("https://")
}

/// Prefix of a picked source that names an uploaded JSPF file.
pub const UPLOAD_PREFIX: &str = "upload:";

/// Folder (inside the settings folder) that holds uploaded JSPF files.
pub const UPLOAD_DIR: &str = "uploads";

/// True when `s` names an uploaded file (`upload:<name>`).
pub fn is_upload(s: &str) -> bool {
    s.trim().starts_with(UPLOAD_PREFIX)
}

/// Turn an uploaded file's name into a safe stored name: only letters,
/// digits, `.`, `_` and `-` survive, it never starts with a dot, and it ends
/// in `.jspf`. Uploading the same name again replaces that file.
pub fn upload_name(file_name: &str) -> String {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = base
        .strip_suffix(".jspf")
        .or_else(|| base.strip_suffix(".json"))
        .unwrap_or(base);
    let clean: String = stem
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' | '.' => c,
            _ => '-',
        })
        .collect();
    let clean = clean.trim_start_matches('.').trim_matches('-');
    let stem = if clean.is_empty() { "playlist" } else { clean };
    format!("{stem}.jspf")
}

/// The file an `upload:<name>` source is stored in under `settings_dir`.
/// Rejects names that `upload_name` wouldn't produce, so a hand-edited
/// settings file can't point outside the uploads folder.
pub fn upload_path(settings_dir: &std::path::Path, source: &str) -> Result<std::path::PathBuf> {
    let name = source
        .trim()
        .strip_prefix(UPLOAD_PREFIX)
        .with_context(|| format!("{source} is not an uploaded playlist"))?;
    if upload_name(name) != name {
        bail!("{source} is not a valid uploaded playlist name");
    }
    Ok(settings_dir.join(UPLOAD_DIR).join(name))
}

/// GET a playlist URL and return its text. `lb_base` replaces the official
/// ListenBrainz API base (tests point it at a mock server).
pub async fn fetch_text(
    http: &reqwest::Client,
    url: &str,
    lb_token: Option<&str>,
    lb_base: &str,
) -> Result<String> {
    let api = lb::to_api_url(url);
    let mut req = http.get(api.replacen(lb::API_BASE, lb_base, 1));
    if let Some(t) = lb_token.filter(|_| lb::is_api_url(&api)) {
        req = req.header("Authorization", format!("Token {t}"));
    }
    let resp = lbhttp::send(req)
        .await
        .with_context(|| format!("fetching {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("fetching {url}: HTTP {status}");
    }
    resp.text().await.with_context(|| format!("reading {url}"))
}

/// Load a playlist from a file path or URL.
pub async fn load(arg: &str, lb_token: Option<&str>) -> Result<Playlist> {
    if !is_url(arg) {
        return jspf::load(std::path::Path::new(arg));
    }
    let text = fetch_text(&lbhttp::client(), arg, lb_token, lb::API_BASE).await?;
    jspf::parse(&text).with_context(|| format!("parsing the playlist at {arg}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_urls_from_paths() {
        assert!(is_url("https://listenbrainz.org/playlist/x"));
        assert!(is_url(" http://host/a.jspf"));
        assert!(!is_url("playlist.jspf"));
        assert!(!is_url("./https/a.jspf"));
        assert!(!is_url("upload:a.jspf"));
        assert!(is_upload("upload:a.jspf"));
    }

    #[test]
    fn upload_names_are_safe() {
        assert_eq!(upload_name("Road Trip.jspf"), "Road-Trip.jspf");
        assert_eq!(upload_name("mix.json"), "mix.jspf");
        assert_eq!(upload_name("../../etc/passwd"), "passwd.jspf");
        assert_eq!(upload_name("C:\\x\\a b.jspf"), "a-b.jspf");
        assert_eq!(upload_name("..jspf"), "playlist.jspf");
        assert_eq!(upload_name(""), "playlist.jspf");
    }

    #[test]
    fn upload_paths_stay_in_the_uploads_folder() {
        let dir = std::path::Path::new("/s");
        assert_eq!(
            upload_path(dir, "upload:mix.jspf").unwrap(),
            std::path::Path::new("/s/uploads/mix.jspf")
        );
        assert!(upload_path(dir, "upload:../x.jspf").is_err());
        assert!(upload_path(dir, "upload:a/b.jspf").is_err());
        assert!(upload_path(dir, "https://x/a.jspf").is_err());
    }
}
