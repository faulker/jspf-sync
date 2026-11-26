//! Sending requests to the ListenBrainz API within its rate limit.
//!
//! ListenBrainz allows at most one call per second, reports its window in
//! `X-RateLimit-Remaining` / `X-RateLimit-Reset-In`, answers `429 Too Many
//! Requests` when a client goes over, and wants a descriptive User-Agent.
//! See <https://listenbrainz.readthedocs.io/en/latest/users/api/index.html#rate-limiting>.

use anyhow::{Context, Result};
use jspf_sync_core::listenbrainz as lb;
use reqwest::{RequestBuilder, Response, StatusCode};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// User-Agent sent with every request.
pub const USER_AGENT: &str = concat!("jspf-sync/", env!("CARGO_PKG_VERSION"));

/// Minimum gap between calls to the official API.
const MIN_GAP: Duration = Duration::from_secs(1);

/// How many times a request is sent before a 429 is returned as is.
const MAX_ATTEMPTS: u32 = 4;

/// Longest wait honoured from `X-RateLimit-Reset-In`.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// Wait used when a 429 comes without a usable `X-RateLimit-Reset-In`.
const DEFAULT_WAIT: Duration = Duration::from_secs(5);

/// Earliest moment the next call to the official API may go out. Shared by
/// every client in the process, since the limit is per caller.
static NEXT_ALLOWED: Mutex<Option<Instant>> = Mutex::new(None);

/// An HTTP client that identifies itself as jspf-sync.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .unwrap_or_default()
}

/// Seconds in `X-RateLimit-Reset-In`, if present and numeric.
fn reset_in(resp: &Response) -> Option<Duration> {
    let v = resp.headers().get("X-RateLimit-Reset-In")?.to_str().ok()?;
    v.trim()
        .parse::<f64>()
        .ok()
        .filter(|s| *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// How long to wait before retrying a 429.
fn retry_wait(resp: &Response) -> Duration {
    reset_in(resp).unwrap_or(DEFAULT_WAIT).min(MAX_WAIT)
}

/// Reserve the next slot for an official API call and sleep until it.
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

/// Push the next allowed call back when the window is used up.
fn note_window(resp: &Response) {
    let remaining = resp
        .headers()
        .get("X-RateLimit-Remaining")
        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
    if remaining == Some(0) {
        if let Some(d) = reset_in(resp) {
            let until = Instant::now() + d.min(MAX_WAIT);
            let mut next = NEXT_ALLOWED.lock().unwrap_or_else(|e| e.into_inner());
            *next = Some(next.map_or(until, |n| n.max(until)));
        }
    }
}

/// Send `req`, retrying on 429 after the wait the server asks for. Calls to
/// the official API are also spaced at least a second apart; other hosts
/// (mock servers in tests) are sent right away. Bodies must be cloneable
/// (JSON and empty bodies are).
pub async fn send(req: RequestBuilder) -> Result<Response> {
    let mut attempt = 1;
    loop {
        let this = req.try_clone().context("request body can't be retried")?;
        let official = this
            .try_clone()
            .and_then(|r| r.build().ok())
            .is_some_and(|r| lb::is_api_url(r.url().as_str()));
        if official {
            wait_turn().await;
        }
        let resp = this.send().await?;
        if official {
            note_window(&resp);
        }
        if resp.status() != StatusCode::TOO_MANY_REQUESTS || attempt >= MAX_ATTEMPTS {
            return Ok(resp);
        }
        let wait = retry_wait(&resp);
        eprintln!(
            "ListenBrainz rate limit hit; retrying in {:.0}s",
            wait.as_secs_f64().ceil()
        );
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn retries_after_429_then_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("X-RateLimit-Reset-In", "0"))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;
        let resp = send(client().get(server.uri())).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn gives_up_after_max_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("X-RateLimit-Reset-In", "0"))
            .mount(&server)
            .await;
        let resp = send(client().get(server.uri())).await.unwrap();
        assert_eq!(resp.status(), 429);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            MAX_ATTEMPTS as usize
        );
    }

    #[tokio::test]
    async fn sends_user_agent() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::header("user-agent", USER_AGENT))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        assert_eq!(
            send(client().get(server.uri())).await.unwrap().status(),
            200
        );
    }
}
