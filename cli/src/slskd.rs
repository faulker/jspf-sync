//! Client for the slskd REST API (`/api/v0/`), authenticated with an API key
//! in the `X-API-Key` header. Request and response shapes live in
//! `jspf_sync_core::slskd_api`.

use anyhow::{bail, Context, Result};
use jspf_sync_core::slskd_api::{
    Application, EnqueueFile, File, Response, SearchRequest, SearchState, Transfer, UserTransfers,
};
use reqwest::{RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use std::time::{Duration, Instant};

/// How long slskd itself collects search responses, in milliseconds.
const SEARCH_TIMEOUT_MS: u64 = 15_000;

/// How many times a search start is sent while slskd answers 429.
const SEARCH_ATTEMPTS: u32 = 6;

/// First wait after a 429 on a search start; it doubles each retry.
const SEARCH_RETRY_WAIT: Duration = Duration::from_millis(500);

/// An slskd instance.
pub struct Slskd {
    base: url::Url,
    api_key: String,
    http: reqwest::Client,
    /// slskd answers 429 to a search start while another is still being
    /// accepted, so parallel jobs take turns starting theirs.
    search_lock: tokio::sync::Mutex<()>,
}

/// Generate a random version 4 UUID string for a new search id.
fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

impl Slskd {
    /// Create a client for slskd at `base` (e.g. `http://localhost:5030`).
    /// No request is made until the first call.
    pub fn new(base: &str, api_key: &str) -> Result<Self> {
        let base = url::Url::parse(base).with_context(|| format!("bad SLSKD_URL {base}"))?;
        Ok(Self {
            base,
            api_key: api_key.to_string(),
            http: reqwest::Client::new(),
            search_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Build `<base>/api/v0/<segments...>`, percent-encoding each segment.
    fn url(&self, segments: &[&str]) -> Result<url::Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("SLSKD_URL {} can't be a base URL", self.base))?
            .pop_if_empty()
            .extend(["api", "v0"])
            .extend(segments);
        Ok(url)
    }

    /// Send a request with the API key, without checking the status.
    async fn send_raw(&self, req: RequestBuilder, what: &str) -> Result<reqwest::Response> {
        req.header("X-API-Key", &self.api_key)
            .send()
            .await
            .with_context(|| format!("slskd {what}: request failed"))
    }

    /// Send a request with the API key and require a 2xx status.
    async fn send(&self, req: RequestBuilder, what: &str) -> Result<reqwest::Response> {
        let resp = self.send_raw(req, what).await?;
        self.check_status(resp, what).await
    }

    /// Fail on non-2xx with the status and the start of the body. 401 and 403
    /// get hints about the key and its role.
    async fn check_status(&self, resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            bail!("slskd {what}: unauthorized (HTTP 401), check SLSKD_API_KEY");
        }
        if status == StatusCode::FORBIDDEN {
            bail!(
                "slskd {what}: forbidden (HTTP 403). The API key's role must be readwrite or administrator \
                 (role: readwrite under web.authentication.api_keys in slskd.yml; the default is readonly)"
            );
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(200).collect();
            bail!("slskd {what}: HTTP {status}: {snippet}");
        }
        Ok(resp)
    }

    /// GET a path and parse the JSON body.
    async fn get_json<T: DeserializeOwned>(&self, segments: &[&str], what: &str) -> Result<T> {
        let resp = self.send(self.http.get(self.url(segments)?), what).await?;
        resp.json()
            .await
            .with_context(|| format!("slskd {what}: unexpected response"))
    }

    /// Check slskd is reachable, the key works, and it is connected and
    /// logged in to the Soulseek network.
    pub async fn check(&self) -> Result<()> {
        let app: Application = self.get_json(&["application"], "status").await?;
        if !app.server.is_connected {
            bail!("slskd is running but not connected to the Soulseek server; check its Soulseek settings and network");
        }
        if !app.server.is_logged_in {
            bail!("slskd is connected but not logged in to Soulseek; check the Soulseek username and password in slskd");
        }
        Ok(())
    }

    /// slskd's own downloads folder (`directories.downloads` from
    /// `GET options`). This is the path slskd sees, which may differ from
    /// this machine's view when slskd runs in Docker.
    pub async fn downloads_dir(&self) -> Result<Option<String>> {
        let options: serde_json::Value = self.get_json(&["options"], "options").await?;
        Ok(options
            .pointer("/directories/downloads")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string))
    }

    /// Start a search and return its id. Starts are serialized, and a 429
    /// (slskd busy with another search start) is retried with backoff.
    pub async fn search(&self, text: &str) -> Result<String> {
        let body = SearchRequest {
            id: uuid_v4(),
            search_text: text.to_string(),
            search_timeout: SEARCH_TIMEOUT_MS,
            filter_responses: true,
            minimum_peer_upload_speed: 0,
        };
        let url = self.url(&["searches"])?;
        let _turn = self.search_lock.lock().await;
        let mut wait = SEARCH_RETRY_WAIT;
        let mut attempt = 1;
        let resp = loop {
            let resp = self
                .send_raw(self.http.post(url.clone()).json(&body), "search")
                .await?;
            if resp.status() != StatusCode::TOO_MANY_REQUESTS || attempt >= SEARCH_ATTEMPTS {
                break self.check_status(resp, "search").await?;
            }
            tokio::time::sleep(wait).await;
            wait *= 2;
            attempt += 1;
        };
        let state: SearchState = resp
            .json()
            .await
            .context("slskd search: unexpected response")?;
        Ok(if state.id.is_empty() {
            body.id
        } else {
            state.id
        })
    }

    /// How a search is going.
    pub async fn search_state(&self, id: &str) -> Result<SearchState> {
        self.get_json(&["searches", id], "search status").await
    }

    /// Poll a search every `poll` until slskd marks it complete or `deadline`
    /// passes. Reaching the deadline is not an error: whatever responses
    /// arrived so far are still usable.
    pub async fn wait_search(&self, id: &str, deadline: Instant, poll: Duration) -> Result<()> {
        loop {
            let state = self.search_state(id).await?;
            if state.is_complete || Instant::now() >= deadline {
                return Ok(());
            }
            tokio::time::sleep(poll).await;
        }
    }

    /// The responses collected for a search.
    pub async fn responses(&self, id: &str) -> Result<Vec<Response>> {
        self.get_json(&["searches", id, "responses"], "search responses")
            .await
    }

    /// Delete a search. Best effort: failures are ignored since the search
    /// only clutters slskd's list.
    pub async fn delete_search(&self, id: &str) {
        if let Ok(url) = self.url(&["searches", id]) {
            let _ = self.send(self.http.delete(url), "delete search").await;
        }
    }

    /// Queue files from one peer for download.
    pub async fn enqueue(&self, username: &str, files: &[File]) -> Result<()> {
        let body: Vec<EnqueueFile> = files
            .iter()
            .map(|f| EnqueueFile {
                filename: f.filename.clone(),
                size: f.size,
            })
            .collect();
        let url = self.url(&["transfers", "downloads", username])?;
        self.send(
            self.http.post(url).json(&body),
            &format!("enqueue from {username}"),
        )
        .await?;
        Ok(())
    }

    /// Cancel a download, and with `remove` also drop its record. Best effort:
    /// failures are ignored, since the transfer may already be gone.
    pub async fn cancel_transfer(&self, username: &str, id: &str, remove: bool) {
        if let Ok(mut url) = self.url(&["transfers", "downloads", username, id]) {
            url.query_pairs_mut()
                .append_pair("remove", if remove { "true" } else { "false" });
            let _ = self
                .send(
                    self.http.delete(url),
                    &format!("cancel transfer from {username}"),
                )
                .await;
        }
    }

    /// Every download from one peer, flattened across directories. A peer
    /// with no transfers (HTTP 404) gives an empty list.
    pub async fn transfers(&self, username: &str) -> Result<Vec<Transfer>> {
        let url = self.url(&["transfers", "downloads", username])?;
        let what = format!("transfers from {username}");
        let resp = self.send_raw(self.http.get(url), &what).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        let resp = self.check_status(resp, &what).await?;
        let user: UserTransfers = resp
            .json()
            .await
            .with_context(|| format!("slskd {what}: unexpected response"))?;
        Ok(user.directories.into_iter().flat_map(|d| d.files).collect())
    }
}

/// A possible local path for slskd's downloads folder, for the setup picker
/// and for filling in an unset `SLSKD_DOWNLOADS_DIR`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FolderCandidate {
    pub path: std::path::PathBuf,
    /// Whether the folder exists on this machine.
    pub exists: bool,
    /// Where the suggestion came from, shown next to it in the picker.
    pub source: &'static str,
}

/// Downloads folder candidates, best first: the folder slskd reports (when it
/// exists here), slskd's default folder for a non-Docker install, then the
/// reported folder again when it doesn't exist here (slskd in Docker sees a
/// different path), so the user still sees what slskd says.
pub fn folder_candidates(
    reported: Option<&str>,
    home: Option<&std::path::Path>,
) -> Vec<FolderCandidate> {
    use std::path::PathBuf;
    let mut out: Vec<FolderCandidate> = Vec::new();
    let mut push = |path: PathBuf, source: &'static str, want_exists: bool| {
        let exists = path.is_dir();
        if exists == want_exists && !out.iter().any(|c| c.path == path) {
            out.push(FolderCandidate {
                path,
                exists,
                source,
            });
        }
    };
    if let Some(r) = reported {
        push(PathBuf::from(r), "reported by slskd", true);
    }
    if let Some(h) = home {
        push(
            h.join(".local/share/slskd/downloads"),
            "slskd's default folder",
            true,
        );
    }
    if let Some(r) = reported {
        push(
            PathBuf::from(r),
            "reported by slskd, not found on this machine",
            false,
        );
    }
    out
}

/// Ask slskd for its downloads folder and return the first candidate that
/// exists here. Used when `SLSKD_DOWNLOADS_DIR` is unset.
pub async fn default_downloads_dir(slskd: &Slskd) -> Result<std::path::PathBuf> {
    let reported = slskd.downloads_dir().await.unwrap_or_else(|e| {
        logi!("  couldn't read slskd's downloads folder ({e:#}); trying the default folder");
        None
    });
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let candidates = folder_candidates(reported.as_deref(), home.as_deref());
    match candidates.into_iter().find(|c| c.exists) {
        Some(c) => Ok(c.path),
        None => bail!(
            "SLSKD_DOWNLOADS_DIR isn't set and no slskd downloads folder was found on this machine{}. \
             Set it to slskd's downloads folder as this machine sees it",
            reported.map(|r| format!(" (slskd reports {r}, which doesn't exist here)")).unwrap_or_default()
        ),
    }
}
