//! Reading the MusicBrainz API within its rate limit, for album jobs.
//!
//! MusicBrainz allows about one call per second per client, answers `503`
//! when a client goes over, and wants a descriptive User-Agent. See
//! <https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting>.

use anyhow::{bail, Context, Result};
use jspf_sync_core::musicbrainz::{self as mb, Edition, Entity, Release};
use reqwest::StatusCode;
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Minimum gap between calls to musicbrainz.org.
const MIN_GAP: Duration = Duration::from_secs(1);

/// How many times a request is sent before a 503 is an error.
const MAX_ATTEMPTS: u32 = 4;

/// Earliest moment the next call to musicbrainz.org may go out.
static NEXT_ALLOWED: Mutex<Option<Instant>> = Mutex::new(None);

/// Reserve the next slot for a musicbrainz.org call and sleep until it.
async fn wait_turn() {
    let wait = {
        let mut next = NEXT_ALLOWED.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let at = next.map_or(now, |n| n.max(now));
        *next = Some(at + MIN_GAP);
        at - now
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
}

/// MusicBrainz answered 404: what was asked for doesn't exist (any more).
/// Callers can `downcast_ref` to tell it apart from a failed request.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    /// Name the URL that wasn't found.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MusicBrainz doesn't know {}", self.0)
    }
}

impl std::error::Error for NotFound {}

/// GET `url` as JSON. Calls to musicbrainz.org are spaced a second apart
/// (other hosts, i.e. mock servers in tests, go right away); a 503 is
/// retried after 2, 4 and 8 seconds.
pub async fn get_json(http: &reqwest::Client, url: &str) -> Result<Value> {
    let official = url.contains("musicbrainz.org/");
    let mut attempt = 1;
    loop {
        if official {
            wait_turn().await;
        }
        let resp = http
            .get(url)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("asking MusicBrainz ({url})"))?;
        let status = resp.status();
        if status == StatusCode::SERVICE_UNAVAILABLE && attempt < MAX_ATTEMPTS {
            let wait = Duration::from_secs(1 << attempt);
            logw!("MusicBrainz is busy; retrying in {}s", wait.as_secs());
            tokio::time::sleep(wait).await;
            attempt += 1;
            continue;
        }
        if status == StatusCode::NOT_FOUND {
            return Err(NotFound(url.to_string()).into());
        }
        if !status.is_success() {
            bail!("MusicBrainz answered {status} for {url}");
        }
        return resp.json().await.context("reading MusicBrainz's answer");
    }
}

/// A release with its tracklist.
pub async fn release(http: &reqwest::Client, base: &str, mbid: &str) -> Result<Release> {
    mb::parse_release(&get_json(http, &mb::release_url(base, mbid)).await?)
}

/// Every edition of a release group.
pub async fn editions(http: &reqwest::Client, base: &str, group: &str) -> Result<Vec<Edition>> {
    let eds = mb::parse_editions(&get_json(http, &mb::editions_url(base, group)).await?);
    if eds.is_empty() {
        bail!("MusicBrainz lists no releases for release group {group}");
    }
    Ok(eds)
}

/// The release group of the album a recording is on (see
/// [`mb::album_for_recording`]).
pub async fn recording_album(http: &reqwest::Client, base: &str, rec: &str) -> Result<String> {
    let v = get_json(http, &mb::recording_url(base, rec)).await?;
    mb::album_for_recording(&v)
        .with_context(|| format!("MusicBrainz lists no release for recording {rec}"))
}

/// The editions of `group` that have recording `rec`.
pub async fn song_editions(
    http: &reqwest::Client,
    base: &str,
    rec: &str,
    group: &str,
) -> Result<Vec<Edition>> {
    let v = get_json(http, &mb::recording_releases_url(base, rec)).await?;
    let eds = mb::editions_in_group(&v, group);
    if eds.is_empty() {
        bail!("MusicBrainz lists no release of {group} with recording {rec}");
    }
    Ok(eds)
}

/// What a pasted link or bare MusicBrainz id is. A bare id is looked up as a
/// release group, a release, then a recording.
pub async fn resolve(http: &reqwest::Client, base: &str, input: &str) -> Result<Entity> {
    let id = input.trim().to_lowercase();
    if !mb::is_mbid(&id) {
        return mb::parse_link(input);
    }
    let tries = [
        (mb::release_group_url(base, &id), Entity::ReleaseGroup(id.clone())),
        (mb::release_url(base, &id), Entity::Release(id.clone())),
        (mb::recording_url(base, &id), Entity::Recording(id.clone())),
    ];
    for (url, entity) in tries {
        match get_json(http, &url).await {
            Ok(_) => return Ok(entity),
            Err(e) if e.downcast_ref::<NotFound>().is_some() => {}
            Err(e) => return Err(e),
        }
    }
    bail!("MusicBrainz has no album, release or recording with id {id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn retries_503_then_reads_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": 1})))
            .mount(&server)
            .await;
        let v = get_json(&crate::lbhttp::client(), &server.uri())
            .await
            .unwrap();
        assert_eq!(v["ok"], 1);
    }

    #[tokio::test]
    async fn bare_ids_are_looked_up_and_links_are_not() {
        use wiremock::matchers::path;
        let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let server = MockServer::start().await;
        Mock::given(path(format!("/recording/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let http = crate::lbhttp::client();
        let got = resolve(&http, &server.uri(), &format!(" {} ", id.to_uppercase())).await;
        assert_eq!(got.unwrap(), Entity::Recording(id.into()));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        let link = format!("https://musicbrainz.org/release/{id}");
        let got = resolve(&http, &server.uri(), &link).await;
        assert_eq!(got.unwrap(), Entity::Release(id.into()));
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn not_found_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let e = get_json(&crate::lbhttp::client(), &server.uri())
            .await
            .unwrap_err();
        assert!(e.to_string().contains("doesn't know"));
    }
}
