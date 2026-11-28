//! End-to-end tests for `serve` (setup wizard, settings editor, playlist
//! picker): the real router on a local port, with Navidrome, slskd and
//! ListenBrainz mocked and a fake `beet` script.

use jspf_sync::config::ServerConfig;
use jspf_sync::runner::Runner;
use jspf_sync::serve::{allowed_hosts, resolve_bind, router, App, TOKEN_HEADER};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use wiremock::matchers::{method, header, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "test-token";
/// Gives every test app its own directory.
static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
/// The album scan/fetch "busy" slot is one per process, and these tests share a
/// process, so tests that scan or fetch hold this to avoid "already busy" races.
static BUSY_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// GET a picker API path with the token, as the page does.
async fn api_get(url: String) -> reqwest::Response {
    reqwest::Client::new()
        .get(url)
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap()
}

/// A Subsonic `ok` response with `body` merged in.
fn ok(body: Value) -> ResponseTemplate {
    let mut inner = json!({"status": "ok", "version": "1.16.1"});
    inner
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    ResponseTemplate::new(200).set_body_json(json!({"subsonic-response": inner}))
}

/// A Navidrome that accepts logins and lists `playlists` (Subsonic JSON).
async fn navidrome_with(playlists: Value) -> MockServer {
    let ms = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok(json!({})))
        .mount(&ms)
        .await;
    Mock::given(path("/rest/getPlaylists"))
        .respond_with(ok(json!({"playlists": {"playlist": playlists}})))
        .mount(&ms)
        .await;
    ms
}

/// Serve the picker with `settings` saved in a fresh settings file; returns
/// the base URL and the settings file's path.
async fn start(nav: &MockServer, lb: &MockServer, settings: Value) -> (String, PathBuf) {
    let conn = ServerConfig {
        url: nav.uri(),
        user: "rob".into(),
        pass: "pw".into(),
    };
    start_with(Some(conn), lb, settings, None).await
}

/// Serve with an explicit (possibly missing) Navidrome connection and `.env` path.
async fn start_with(
    conn: Option<ServerConfig>,
    lb: &MockServer,
    settings: Value,
    env_file: Option<PathBuf>,
) -> (String, PathBuf) {
    let dir = temp_dir(&format!("app{}", NEXT_DIR.fetch_add(1, Ordering::Relaxed)));
    let settings_file = dir.join("jspf-sync.json");
    std::fs::write(&settings_file, settings.to_string()).unwrap();
    let runner = Runner::new(None, dir.join("state.json")).unwrap();
    let app = App {
        navidrome: RwLock::new(conn),
        settings_file: settings_file.clone(),
        runner: Arc::new(runner),
        lb_base: lb.uri(),
        mb_base: lb.uri(),
        http: reqwest::Client::new(),
        lb_cache: jspf_sync::lbcache::Cache::new(None),
        token: TOKEN.into(),
        allowed_hosts: allowed_hosts("127.0.0.1:0".parse().unwrap(), &[]),
        env_file,
        sessions: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    (format!("http://{addr}"), settings_file)
}

/// Send a JSON body to a picker API path with the token.
async fn api_send(method: reqwest::Method, url: String, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .request(method, url)
        .header(TOKEN_HEADER, TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// The settings file's current contents.
fn saved(file: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

fn listing(items: &[(&str, &str)]) -> ResponseTemplate {
    let playlists: Vec<Value> = items
        .iter()
        .map(|(id, title)| {
            json!({"playlist": {
                "identifier": format!("https://listenbrainz.org/playlist/{id}"),
                "title": title, "date": "2026-11-10T00:00:00+00:00"
            }})
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({"playlists": playlists}))
}

#[tokio::test]
async fn lists_listenbrainz_playlists_and_marks_configured_ones() {
    let nav = navidrome_with(json!([
        {"id": "p1", "name": "zz", "owner": "rob", "songCount": 3},
        {"id": "p5", "name": "Smart", "owner": "rob", "songCount": 4, "readonly": true},
        {"id": "p2", "name": "Road trip", "owner": "rob", "songCount": 12}
    ]))
    .await;
    let lb = MockServer::start().await;
    Mock::given(path("/1/user/rob/playlists/createdfor"))
        .and(query_param("count", "100"))
        .and(header("Authorization", "Token tok"))
        .respond_with(listing(&[("w1", "Weekly Jams")]))
        .mount(&lb)
        .await;
    Mock::given(path("/1/user/rob/playlists"))
        .and(header("Authorization", "Token tok"))
        .respond_with(listing(&[("m1", "Road trip"), ("m2", "Gym")]))
        .mount(&lb)
        .await;

    let (base, _) = start(
        &nav,
        &lb,
        json!({
            "listenbrainz_user": "rob",
            "listenbrainz_token": "tok",
            "playlist_urls": ["https://listenbrainz.org/playlist/m1", "https://example.com/x.jspf"],
            "playlist_options": {"https://listenbrainz.org/playlist/m1": {"target": {"kind": "existing", "id": "p2"}, "mode": "add_only"}}
        }),
    )
    .await;
    let v: Value = api_get(format!("{base}/api/playlists"))
        .await
        .json()
        .await
        .unwrap();

    assert_eq!(v["lb_user"], "rob");
    assert_eq!(v["owner"], "rob");
    assert_eq!(v["warnings"], json!([]));
    assert_eq!(v["lb_token_set"], true);
    assert_eq!(v["watch_created_for"], false);
    assert_eq!(
        v["navidrome_playlists"],
        json!([{"id": "p2", "name": "Road trip", "song_count": 12}, {"id": "p1", "name": "zz", "song_count": 3}])
    );
    assert_eq!(
        v["choices"][1]["option"],
        json!({"target": {"kind": "existing", "id": "p2"}, "mode": "add_only"})
    );
    assert_eq!(v["choices"][1]["two_way_possible"], true);
    assert_eq!(v["choices"][0]["two_way_possible"], false);
    let picked: Vec<(String, String, bool)> = v["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["title"].as_str().unwrap().into(),
                c["group"].as_str().unwrap().into(),
                c["selected"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        picked,
        vec![
            ("Weekly Jams".into(), "made_for_you".into(), false),
            ("Road trip".into(), "mine".into(), true),
            ("Gym".into(), "mine".into(), false),
            ("https://example.com/x.jspf".into(), "other".into(), true),
        ]
    );

    let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
    assert!(page.contains("Pick playlists to sync"));
    // Downloads: the running list, then the history's filters and clear buttons, then the history.
    let at = |id: &str| page.find(&format!("id=\"{id}\"")).unwrap_or_else(|| panic!("no #{id}"));
    let order = ["dlList", "dlFilter", "dlOutcome", "dlKind", "dlDays", "dlClear", "dlHistory"].map(at);
    assert!(order.is_sorted(), "{order:?}");
    assert!(!page.contains("dlChips"));
    assert!(page.contains("activeDl.map(dlActiveRow)"));
    // The animated card the Incomplete albums tab shows while a scan runs.
    assert!(page.contains(r#"<div id="incWorking"></div>"#));
    assert!(page.contains("prefers-reduced-motion"));
    // Missing tracks live on each playlist's page now; there's no Missing tab.
    assert!(!page.contains(r#"data-view="missing""#));
    assert!(!page.contains(r#"id="view-missing""#));
    assert!(page.contains(r#"<section id="plTracks" hidden>"#));
    assert!(page.contains(r#"id="plChips""#));
    assert!(page.contains("function missPill(key, linkable = false)"));
    // All playlists can be narrowed to "All in library" or playlists that still have tracks out.
    assert!(page.contains(r#"<select id="plShow" aria-label="Show playlists">"#));
    assert!(page.contains(r#"<option value="in_library">All in library</option>"#));
    assert!(page.contains(r#"<option value="incomplete">Not fully downloaded</option>"#));
    assert!(page.contains("function playlistLibStatus(key)"));
    assert!(page.contains("function playlistStatusMatch(key)"));
    assert!(page.contains(r#"p.tracks.some(t => t.reason !== "ignored") ? "incomplete" : "in_library""#));
    // Count pills link to the playlist page with that pill's reasons as the track filter.
    assert!(page.contains(r#"href: `#playlist/${encodeURIComponent(key)}?show=${reasons.join(",")}`"#));
    assert!(page.contains(r#"["missing", "missing", ["not_found", "timed_out"],"#));
    assert!(page.contains(r#"split("?show=")"#));
    assert!(page.contains(r#"plReason.split(",").includes(t.status)"#));
    // Playlist rows split their counts into missing, unmatched and possible-match pills.
    assert!(page.contains(r#"el("span", { className: "pills" }"#));
    assert!(page.contains("possible match"));
    // Needs-review rows show their review-folder files; unmatched rows without beets details say how to get them.
    assert!(page.contains("function reviewFiles(item)"));
    assert!(page.contains(": review ? reviewFiles(review)"));
    // The file name and path sit in a full-width panel below the title and buttons, not in the title column.
    assert!(page.contains("el(\"span\", { className: \"what\" }, t.title, meta, note),\n      acts,\n      beetsInfo,"));
    assert!(page.contains(r#"detailRow("File name""#));
    // "Path" is the folder only; the file name has its own line.
    assert!(page.contains(r#"detailRow("Path", el("code", { textContent: path.slice(0, cut) }))"#));
    // The row already links the playlist's MusicBrainz recording, so the panel doesn't repeat beets' match.
    assert!(!page.contains("beets' match"));
    assert!(page.contains("Retry looks it up in beets again."));
    // Count badges are fully rounded pills, not square button-like badges.
    assert!(page.contains(".pill.count { font-variant-numeric: tabular-nums; border-radius: 999px;"));
    // Track actions are link-style buttons with icons.
    assert!(page.contains("function linkBtn("));
    assert!(page.contains(r#"linkBtn("retry", "Retry", unmatched"#));
    assert!(page.contains(r#"if (pending) markBusy(b, "#));
    // Possible matches: pick one song (radio list), then colored "This is it" / "No match" buttons side by side.
    assert!(page.contains(r#"role: "radiogroup""#));
    assert!(page.contains(r#"className: "maybe-acts""#));
    assert!(
        page.contains(".miss .maybe .maybe-acts button.yes { color: var(--success); border-color:")
    );
    assert!(page.contains(r#"icon("check"), "This is it""#));
    assert!(page.contains("No match, download it"));
    assert!(!page.contains("None match, download it"));
    // Custom tooltips replace the slow native ones; reason help says what to do.
    assert!(page.contains("function setupTooltips()"));
    assert!(page.contains(".tip[hidden] { display: none; }"));
    // Tips stay up through background redraws and the log box's own scrolling, in the card colors.
    assert!(page.contains("new MutationObserver(() => {"));
    assert!(page.contains("e.target.contains?.(current)"));
    assert!(page.contains(
        "background: var(--card); color: var(--card-foreground); border: 1px solid var(--border);"
    ));
    assert!(page.contains("Navidrome's search can't find it under the playlist's artist and title"));
    assert!(page.contains("What to do:"));
    // How many sync attempts a playlist page lists comes from the settings.
    assert!(page.contains(r#"key: "sync_attempts_shown""#));
    assert!(page.contains("d.attempts_shown"));
    assert!(!page.contains("Yes, that's it"));
    assert!(!page.contains("No, download it"));
    // Review rows in use (MBID input open, error shown) hold off the background redraw,
    // and a failed import stays on screen in a box with its own Dismiss button.
    assert!(page.contains("if (reviewHeld.size) return;"));
    assert!(page.contains(r#"button("Dismiss""#));
    assert!(page.contains(".miss .errbox[hidden] { display: none; }"));
    assert!(page.contains(&format!("const TOKEN = \"{TOKEN}\"")));
}

#[tokio::test]
async fn listenbrainz_failure_is_a_warning_not_an_error() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    Mock::given(path("/1/user/rob/playlists/createdfor"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&lb)
        .await;
    Mock::given(path("/1/user/rob/playlists"))
        .respond_with(listing(&[("m1", "Road trip")]))
        .mount(&lb)
        .await;

    let (base, _) = start(&nav, &lb, json!({"listenbrainz_user": "rob"})).await;
    let resp = api_get(format!("{base}/api/playlists")).await;
    assert!(resp.status().is_success());
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["choices"].as_array().unwrap().len(), 1);
    assert!(v["warnings"][0].as_str().unwrap().contains("createdfor"));
}

#[tokio::test]
async fn saving_rewrites_only_playlist_urls() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, file) = start(
        &nav,
        &lb,
        json!({"slskd_url": "http://s", "playlist_urls": ["https://old.example/a"]}),
    )
    .await;
    let resp = reqwest::Client::new()
        .post(format!("{base}/api/selection"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&json!({"urls": [
            "https://listenbrainz.org/playlist/w1",
            "https://api.listenbrainz.org/1/playlist/w1",
            "https://example.com/x.jspf"
        ]}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["saved"], 2);
    assert_eq!(
        saved(&file),
        json!({
            "slskd_url": "http://s",
            "playlist_urls": ["https://listenbrainz.org/playlist/w1", "https://example.com/x.jspf"]
        })
    );
}

#[tokio::test]
async fn rejects_missing_token_and_foreign_host() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, _) = start(&nav, &lb, json!({})).await;
    let client = reqwest::Client::new();

    // No token: a cross-site page can't read it, so it can't call the API.
    let resp = client
        .get(format!("{base}/api/playlists"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    let resp = client
        .post(format!("{base}/api/selection"))
        .header(TOKEN_HEADER, "wrong")
        .json(&json!({"urls": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);

    // DNS rebinding: right address, attacker's host name. Even the page is refused.
    let resp = client
        .get(&base)
        .header("Host", "evil.example:8765")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);

    // "localhost" is fine for a loopback bind.
    let port = base.rsplit(':').next().unwrap();
    let resp = client
        .get(&base)
        .header("Host", format!("localhost:{port}"))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // A request sent from another site's page, even with the token, is refused.
    let from = |origin: &str| {
        client
            .post(format!("{base}/api/runs/dismiss"))
            .header(TOKEN_HEADER, TOKEN)
            .header("Origin", origin.to_string())
            .send()
    };
    assert_eq!(from("https://evil.example").await.unwrap().status(), 403);
    assert_eq!(from("null").await.unwrap().status(), 403);
    assert!(
        from(&base).await.unwrap().status().is_success(),
        "the page's own origin is fine"
    );
}

#[tokio::test]
async fn beets_paths_from_the_page_cannot_escape_or_run_other_programs() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, _) = start(&nav, &lb, json!({})).await;
    let q = |query: &str| api_get(format!("{base}/api/beets?{query}"));
    for bad in [
        "beets_config=/etc/passwd.yaml",
        "beets_config=../outside.yaml",
        "beets_config=beets.txt",
        "beets_config=~/x.yaml",
    ] {
        let resp = q(bad).await;
        assert!(!resp.status().is_success(), "{bad} should be refused");
    }
    let resp = api_send(
        reqwest::Method::POST,
        format!("{base}/api/check/beets"),
        json!({"beet_bin": "/bin/sh"}),
    )
    .await;
    let err: Value = resp.json().await.unwrap();
    assert!(
        err["error"].as_str().unwrap().contains("beet command"),
        "{err}"
    );
    let resp = api_send(
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        json!({"beet_bin": "rm"}),
    )
    .await;
    assert!(!resp.status().is_success());
    let resp = api_send(
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        json!({"beets_config": "/tmp/x.yaml"}),
    )
    .await;
    assert!(!resp.status().is_success());
    // A relative config inside the settings folder is fine.
    assert!(q("beets_config=sub/beets.yml").await.status().is_success());
}

#[test]
fn allowed_hosts_per_bind() {
    let h = |s: &str| allowed_hosts(s.parse().unwrap(), &[]);
    assert!(h("127.0.0.1:8765").contains(&"localhost".to_string()));
    assert_eq!(h("192.168.1.5:8765"), vec!["192.168.1.5"]);
    assert_eq!(h("[::1]:8765")[0], "[::1]");
    // Bound to everything: still a fixed list, never "any host".
    let all = allowed_hosts(
        "0.0.0.0:8765".parse().unwrap(),
        &["NAS.local".into(), " ".into()],
    );
    assert!(all.contains(&"localhost".to_string()) && all.contains(&"127.0.0.1".to_string()));
    assert!(all.contains(&"nas.local".to_string()), "{all:?}");
    assert!(!all.iter().any(|h| h.is_empty() || h == "evil.example"));
    let extra = allowed_hosts("192.168.1.5:8765".parse().unwrap(), &["music.home".into()]);
    assert_eq!(extra, vec!["192.168.1.5", "music.home"]);
}

#[test]
fn resolve_bind_takes_ips_and_interfaces() {
    assert_eq!(
        resolve_bind("192.168.1.5", 9000).unwrap(),
        "192.168.1.5:9000".parse().unwrap()
    );
    assert_eq!(
        resolve_bind("::", 8765).unwrap(),
        "[::]:8765".parse().unwrap()
    );
    assert_eq!(
        resolve_bind("[::1]", 1).unwrap(),
        "[::1]:1".parse().unwrap()
    );
    let lo = if cfg!(target_os = "linux") {
        "lo"
    } else {
        "lo0"
    };
    assert_eq!(
        resolve_bind(lo, 8765).unwrap(),
        "127.0.0.1:8765".parse().unwrap()
    );
    assert!(resolve_bind("no-such-iface0", 8765).is_err());
}

#[tokio::test]
async fn setup_starts_without_a_connection_and_saves_it_to_env() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let env = std::env::temp_dir().join(format!("jspf-sync-test-{}.env", std::process::id()));
    std::fs::write(&env, "SLSKD_URL=http://s\nNAVIDROME_URL=old\n").unwrap();
    let (base, _) = start_with(None, &lb, json!({}), Some(env.clone())).await;

    let st: Value = api_get(format!("{base}/api/status"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        (st["connected"].clone(), st["connection"].clone()),
        (json!(false), Value::Null)
    );
    // Settings live in the local file, so they load without a connection.
    assert!(api_get(format!("{base}/api/settings"))
        .await
        .status()
        .is_success());
    assert_eq!(api_get(format!("{base}/api/playlists")).await.status(), 200);

    let put = |body: Value| api_send(reqwest::Method::PUT, format!("{base}/api/connection"), body);
    assert_eq!(
        put(json!({"url": "nav.local", "user": "admin", "pass": "pw"}))
            .await
            .status(),
        502
    );
    let rejecting = MockServer::start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {"status": "failed", "error": {"code": 40, "message": "Wrong username or password"}}
        })))
        .mount(&rejecting)
        .await;
    assert!(
        put(json!({"url": rejecting.uri(), "user": "admin", "pass": "wrong"}))
            .await
            .status()
            .is_server_error()
    );
    let resp =
        put(json!({"url": format!("{}/", nav.uri()), "user": " admin ", "pass": "pw"})).await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());

    let saved = std::fs::read_to_string(&env).unwrap();
    std::fs::remove_file(&env).unwrap();
    assert_eq!(
        saved,
        format!(
            "SLSKD_URL=http://s\nNAVIDROME_URL={}\nNAVIDROME_USER=admin\nNAVIDROME_PASS=pw\n",
            nav.uri()
        )
    );
    let st: Value = api_get(format!("{base}/api/status"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(st["connected"], true);
    assert_eq!(st["missing"], json!(["slskd_url", "slskd_api_key"]));
    // An empty password keeps the saved one, but only for the same server and user.
    assert!(put(json!({"url": nav.uri(), "user": "admin", "pass": ""}))
        .await
        .status()
        .is_success());
    let other = MockServer::start().await;
    let resp = put(json!({"url": other.uri(), "user": "admin", "pass": ""})).await;
    assert!(resp
        .text()
        .await
        .unwrap()
        .contains("enter the Navidrome password"));
    assert!(other.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn settings_hide_secrets_and_saving_keeps_them_and_the_playlists() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, file) = start(
        &nav,
        &lb,
        json!({
            "slskd_url": "http://s", "slskd_api_key": "secret", "slskd_downloads_dir": "/dl",
            "listenbrainz_token": "tok", "playlist_urls": ["https://x"]
        }),
    )
    .await;

    let v: Value = api_get(format!("{base}/api/settings"))
        .await
        .json()
        .await
        .unwrap();
    assert!(!v.to_string().contains("\"secret\"") && !v.to_string().contains("\"tok\""));
    assert_eq!(
        v["secrets_set"],
        json!({"slskd_api_key": true, "listenbrainz_token": true})
    );
    let st: Value = api_get(format!("{base}/api/status"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        (st["connected"].clone(), st["missing"].clone()),
        (json!(true), json!([]))
    );

    let resp = api_send(
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        json!({"max_parallel": 5, "slskd_api_key": "", "listenbrainz_token": null}),
    )
    .await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    assert_eq!(
        saved(&file),
        json!({
            "slskd_url": "http://s", "slskd_api_key": "secret", "slskd_downloads_dir": "/dl",
            "playlist_urls": ["https://x"], "max_parallel": 5
        })
    );

    let resp = api_send(
        reqwest::Method::PUT,
        format!("{base}/api/settings"),
        json!({"slskd_url": "ftp://x"}),
    )
    .await;
    assert!(resp.text().await.unwrap().contains("http://"));
}

#[tokio::test]
async fn listenbrainz_check_reports_token_owner_and_unknown_users() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    Mock::given(path("/1/validate-token"))
        .and(header("Authorization", "Token good"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"valid": true, "user_name": "rob"})),
        )
        .mount(&lb)
        .await;
    Mock::given(path("/1/validate-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"valid": false})))
        .mount(&lb)
        .await;
    Mock::given(path("/1/user/rob/playlists"))
        .respond_with(listing(&[]))
        .mount(&lb)
        .await;
    Mock::given(path("/1/user/ghost/playlists"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&lb)
        .await;
    let (base, _) = start(&nav, &lb, json!({})).await;
    let check = |user: &str, secret: &str| {
        api_send(
            reqwest::Method::POST,
            format!("{base}/api/check/listenbrainz"),
            json!({"user": user, "secret": secret}),
        )
    };

    let v: Value = check("rob", "good").await.json().await.unwrap();
    assert_eq!(
        v["message"],
        "Found ListenBrainz user rob. Token is valid for rob."
    );
    let msg = check("", "bad").await.text().await.unwrap();
    assert!(msg.contains("isn't valid"), "{msg}");
    let msg = check("ghost", "").await.text().await.unwrap();
    assert!(msg.contains("no user named ghost"), "{msg}");
}

#[tokio::test]
async fn saving_a_selection_stores_sync_options() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, file) = start(&nav, &lb, json!({"playlist_urls": []})).await;
    let lb_url = "https://listenbrainz.org/playlist/m1";
    let post = |body: Value| api_send(reqwest::Method::POST, format!("{base}/api/selection"), body);

    // Two-way isn't possible for a plain JSPF URL.
    let resp = post(json!({"urls": ["https://example.com/x.jspf"], "options": {
        "https://example.com/x.jspf": {"target": {"kind": "by_name"}, "mode": "two_way"}
    }}))
    .await;
    assert!(resp
        .text()
        .await
        .unwrap()
        .contains("only works for ListenBrainz"));

    let resp = post(json!({"urls": [lb_url, "https://example.com/x.jspf"], "options": {
        lb_url: {"target": {"kind": "existing", "id": "p2"}, "mode": "two_way"},
        "https://example.com/x.jspf": {"target": {"kind": "new", "name": "Copy"}, "mode": "one_way"},
        "https://example.com/unselected.jspf": {"target": {"kind": "by_name"}, "mode": "add_only"}
    }}))
    .await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    assert_eq!(
        saved(&file),
        json!({
            "playlist_urls": [lb_url, "https://example.com/x.jspf"],
            "playlist_options": {
                lb_url: {"target": {"kind": "existing", "id": "p2"}, "mode": "two_way"},
                "https://example.com/x.jspf": {"target": {"kind": "new", "name": "Copy"}, "mode": "one_way"}
            }
        })
    );
}

/// A fresh temp dir for one standalone test.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("jspf-serve-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Fake `beet`: prints a version, and rejects the config passed to
/// `beet config` when it contains "beets-says-no".
const FAKE_BEET: &str = r#"#!/bin/sh
cfg=""; prev=""
for a in "$@"; do
  [ "$prev" = "-c" ] && cfg="$a"
  prev="$a"
done
case " $* " in
  *" version "*) echo "beets version 2.11.0"; echo "plugins: musicbrainz"; exit 0 ;;
  *" config "*) grep -q beets-says-no "$cfg" && { echo "beets: configuration error" >&2; exit 1; }; exit 0 ;;
esac
exit 3
"#;

/// Serve standalone with settings in `dir` (holding `settings`) and return its base URL.
async fn start_local(dir: &Path, settings: Value) -> String {
    let settings_file = dir.join("jspf-sync.json");
    std::fs::write(&settings_file, settings.to_string()).unwrap();
    let runner = Runner::new(None, dir.join("state.json")).unwrap();
    let lb = MockServer::start().await;
    let app = App {
        navidrome: RwLock::new(None),
        settings_file,
        runner: Arc::new(runner),
        lb_base: lb.uri(),
        mb_base: lb.uri(),
        http: reqwest::Client::new(),
        lb_cache: jspf_sync::lbcache::Cache::new(None),
        token: TOKEN.into(),
        allowed_hosts: allowed_hosts("127.0.0.1:0".parse().unwrap(), &[]),
        env_file: None,
        sessions: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn slskd_check_reports_ok_and_bad_keys() {
    let sk = MockServer::start().await;
    Mock::given(path("/api/v0/application"))
        .and(header("X-API-Key", "good"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"server": {"isConnected": true, "isLoggedIn": true}})),
        )
        .mount(&sk)
        .await;
    Mock::given(path("/api/v0/application"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&sk)
        .await;
    let dir = temp_dir("slskd");
    let downloads = dir.join("slskd-downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    Mock::given(path("/api/v0/options"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"directories": {"downloads": downloads}})),
        )
        .mount(&sk)
        .await;
    let base = start_local(
        &dir,
        json!({"slskd_url": sk.uri(), "slskd_api_key": "good"}),
    )
    .await;
    let check = |url: String, key: &str| {
        api_send(
            reqwest::Method::POST,
            format!("{base}/api/check/slskd"),
            json!({"url": url, "secret": key}),
        )
    };

    let v: Value = check(sk.uri(), "good").await.json().await.unwrap();
    assert_eq!(v["ok"], true, "{v}");
    // The folder slskd reports comes first in the picker when it exists here.
    assert_eq!(
        v["folders"][0]["path"],
        downloads.display().to_string(),
        "{v}"
    );
    assert_eq!(v["folders"][0]["exists"], true, "{v}");
    let v: Value = check(format!("{}/", sk.uri()), "")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        v["ok"], true,
        "the saved key is reused for the saved URL: {v}"
    );
    let resp = check(sk.uri(), "wrong").await;
    assert_eq!(resp.status(), 502);
    assert!(resp.text().await.unwrap().contains("check SLSKD_API_KEY"));
    // The saved key never goes to another server.
    let other = MockServer::start().await;
    let msg = check(other.uri(), "").await.text().await.unwrap();
    assert!(msg.contains("enter the slskd API key"), "{msg}");
    assert!(other.received_requests().await.unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Write the default beets config at `path` with the library db kept beside it,
/// so tests never create folders under the real ~/.config.
fn local_beets_config(path: &Path) {
    jspf_sync::beets::ensure_config(path).unwrap();
    let yaml = std::fs::read_to_string(path).unwrap();
    let yaml = yaml.replace(
        "library: ~/.config/jspf-sync/beets-library.db",
        "library: db/library.db",
    );
    assert!(
        yaml.contains("library: db/library.db"),
        "default config changed; update the test"
    );
    std::fs::write(path, yaml).unwrap();
}

#[tokio::test]
async fn beets_config_is_edited_by_form_or_yaml_and_validated() {
    let dir = temp_dir("beets");
    let bin = dir.join("beet");
    std::fs::write(&bin, FAKE_BEET).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    local_beets_config(&dir.join("conf").join("beets.yaml"));
    let base = start_local(
        &dir,
        json!({"beet_bin": bin, "beets_config": "conf/beets.yaml"}),
    )
    .await;
    let cfg_path = dir.join("conf").join("beets.yaml");
    let put = |body: Value| api_send(reqwest::Method::PUT, format!("{base}/api/beets"), body);

    let v: Value = api_get(format!("{base}/api/beets"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(v["path"], cfg_path.display().to_string());
    assert!(cfg_path.exists(), "default config written on first read");
    assert!(v["yaml"].as_str().unwrap().contains("directory"));
    let mut form = v["form"].clone();
    assert!(form.is_object(), "{v}");

    form["directory"] = json!("/music/library");
    let resp = put(json!({"form": form})).await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    let yaml = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(yaml.contains("/music/library"), "{yaml}");

    // Our own checks reject a bad form before beets sees it.
    let mut bad = form.clone();
    bad["duplicate_action"] = json!("explode");
    let resp = put(json!({"form": bad})).await;
    assert_eq!(resp.status(), 422);
    assert!(resp.json::<Value>().await.unwrap()["error"]
        .as_str()
        .is_some());

    // Raw YAML: beets' own check failing leaves the file untouched.
    let rejected = format!("{yaml}\n# beets-says-no\n");
    let resp = put(json!({"yaml": rejected})).await;
    assert_eq!(resp.status(), 422);
    assert!(resp.text().await.unwrap().contains("configuration error"));
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), yaml);
    assert!(!dir.join("conf").join("beets.yaml.tmp").exists());
    assert_eq!(
        put(json!({"yaml": "directory: [unclosed"})).await.status(),
        422
    );

    let edited = format!("{yaml}\n# edited by hand\n");
    let v: Value = put(json!({"yaml": edited})).await.json().await.unwrap();
    assert_eq!(
        (v["saved"].clone(), v["warning"].clone()),
        (json!(true), Value::Null),
        "{v}"
    );
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), edited);

    let v: Value = api_send(
        reqwest::Method::POST,
        format!("{base}/api/check/beets"),
        json!({}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(v["version"], "beets version 2.11.0", "{v}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn existing_beets_config_is_checked_then_copied_in() {
    let dir = temp_dir("beets-import");
    let bin = dir.join("beet");
    std::fs::write(&bin, FAKE_BEET).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    local_beets_config(&dir.join("beets.yaml"));
    let base = start_local(&dir, json!({"beet_bin": bin})).await;
    let check = |body: Value| {
        api_send(
            reqwest::Method::POST,
            format!("{base}/api/beets/check-import"),
            body,
        )
    };

    // By path: relative paths are made absolute against the file's folder.
    let mine = dir.join("mine");
    std::fs::create_dir_all(&mine).unwrap();
    let original = "directory: music\nimport:\n  quiet_fallback: asis\nplugins: [musicbrainz]\n";
    std::fs::write(mine.join("config.yaml"), original).unwrap();
    let r: Value = check(json!({"path": mine.join("config.yaml")}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r["yaml"], original, "{r}");
    let issues = r["issues"].as_array().unwrap();
    assert!(
        issues
            .iter()
            .any(|i| i["level"] == "error" && i["fixable"] == true),
        "{r}"
    );
    let fixed = r["fixed"].as_str().unwrap();
    assert!(
        fixed.contains("quiet_fallback: skip")
            && fixed.contains(&mine.join("music").display().to_string()),
        "{fixed}"
    );
    assert_eq!(
        std::fs::read_to_string(mine.join("config.yaml")).unwrap(),
        original,
        "the original is never changed"
    );

    // The fixed copy saves over ours, keeping a backup.
    let before = std::fs::read_to_string(dir.join("beets.yaml")).unwrap();
    let v: Value = api_send(
        reqwest::Method::PUT,
        format!("{base}/api/beets"),
        json!({"yaml": fixed}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(v["saved"], true, "{v}");
    assert_eq!(
        v["backup"],
        dir.join("beets.yaml.bak").display().to_string(),
        "{v}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("beets.yaml.bak")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("beets.yaml")).unwrap(),
        fixed
    );

    // The fixed text needs no more fixes (only the unfixable "no library" note
    // remains); beets' own rejection blocks a file.
    let r: Value = check(json!({"yaml": fixed})).await.json().await.unwrap();
    assert_eq!(r["fixed"], Value::Null, "{r}");
    let issues = r["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 1, "{r}");
    assert!(
        issues[0]["level"] == "warning"
            && issues[0]["message"]
                .as_str()
                .unwrap()
                .starts_with("library isn't set"),
        "{r}"
    );
    let r: Value = check(json!({"yaml": format!("{fixed}# beets-says-no\n")}))
        .await
        .json()
        .await
        .unwrap();
    assert!(
        r["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["level"] == "error" && i["fixable"] == false),
        "{r}"
    );

    // Bad requests are 422s with a message.
    let other = dir.join("docker-compose.yaml");
    std::fs::write(&other, "services: {}\n").unwrap();
    for body in [
        json!({}),
        json!({"path": "relative.yaml"}),
        json!({"path": dir.join("jspf-sync.json")}),
        json!({"path": other}),
    ] {
        let resp = check(body.clone()).await;
        assert_eq!(resp.status(), 422, "{body}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn beets_config_saves_with_a_warning_when_beet_is_missing() {
    let dir = temp_dir("nobeet");
    local_beets_config(&dir.join("beets.yaml"));
    let base = start_local(&dir, json!({"beet_bin": dir.join("no-such-beet")})).await;
    let v: Value = api_get(format!("{base}/api/beets"))
        .await
        .json()
        .await
        .unwrap();
    let yaml = format!("{}\n# tweak\n", v["yaml"].as_str().unwrap());
    let v: Value = api_send(
        reqwest::Method::PUT,
        format!("{base}/api/beets"),
        json!({"yaml": yaml}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(v["saved"], true, "{v}");
    assert!(v["warning"].as_str().unwrap().contains("not found"), "{v}");
    assert_eq!(
        std::fs::read_to_string(dir.join("beets.yaml")).unwrap(),
        yaml
    );
    let resp = api_send(
        reqwest::Method::POST,
        format!("{base}/api/check/beets"),
        json!({}),
    )
    .await;
    assert!(resp.text().await.unwrap().contains("not found"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn listenbrainz_listings_are_cached_until_they_expire() {
    let nav = navidrome_with(json!([])).await;
    for (minutes, expected_calls) in [(30, 2), (0, 4)] {
        let lb = MockServer::start().await;
        Mock::given(path("/1/user/rob/playlists/createdfor"))
            .respond_with(listing(&[("w1", "Weekly")]))
            .mount(&lb)
            .await;
        Mock::given(path("/1/user/rob/playlists"))
            .respond_with(listing(&[("m1", "Gym")]))
            .mount(&lb)
            .await;
        let (base, _) = start(
            &nav,
            &lb,
            json!({"listenbrainz_user": "rob", "listenbrainz_cache_minutes": minutes}),
        )
        .await;
        for _ in 0..2 {
            let v: Value = api_get(format!("{base}/api/playlists"))
                .await
                .json()
                .await
                .unwrap();
            assert_eq!(v["choices"].as_array().unwrap().len(), 2);
        }
        let calls = lb.received_requests().await.unwrap().len();
        assert_eq!(calls, expected_calls, "cache minutes {minutes}");
    }
}

#[tokio::test]
async fn playlist_page_shows_tracks_links_and_its_own_logs() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let mbid = "8f3471b5-7e6a-48da-86a9-c1c07a0f47ae";
    Mock::given(path("/1/playlist/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"playlist": {
            "title": "Road trip",
            "track": [
                {"title": "Alpha", "creator": "Ann", "identifier": [format!("https://musicbrainz.org/recording/{mbid}")]},
                {"title": "Beta", "creator": "Bob"}
            ]
        }})))
        .mount(&lb)
        .await;
    let web = "https://listenbrainz.org/playlist/m1";
    let api = "https://api.listenbrainz.org/1/playlist/m1";
    let (base, _) = start(&nav, &lb, json!({"playlist_urls": [web]})).await;

    jspf_sync::log::SOURCE
        .scope(api.into(), async {
            jspf_sync::logi!("page test line for m1")
        })
        .await;
    jspf_sync::logw!("page test line elsewhere");

    let url = |u: &str| url::form_urlencoded::byte_serialize(u.as_bytes()).collect::<String>();
    let v: Value = api_get(format!("{base}/api/playlist?url={}", url(web)))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(v["title"], "Road trip", "{v}");
    assert_eq!(v["listenbrainz_url"], web);
    assert_eq!(v["tracks"].as_array().unwrap().len(), 2);
    assert_eq!(v["tracks"][0]["mbid"], mbid);
    assert_eq!(v["tracks"][1]["status"], "unknown", "not synced yet");
    assert_eq!(v["attempts_shown"], 3, "sync attempts shown defaults to 3");
    let msgs: Vec<&str> = v["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["msg"].as_str().unwrap())
        .collect();
    assert!(msgs.contains(&"page test line for m1"), "{msgs:?}");
    assert!(!msgs.contains(&"page test line elsewhere"));

    let unknown = api_get(format!(
        "{base}/api/playlist?url={}",
        url("https://x/other.jspf")
    ))
    .await;
    assert!(!unknown.status().is_success());

    let logs: Value = api_get(format!("{base}/api/logs?level=warn&q=PAGE%20TEST"))
        .await
        .json()
        .await
        .unwrap();
    let msgs: Vec<&str> = logs["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["msg"].as_str().unwrap())
        .collect();
    assert_eq!(msgs, ["page test line elsewhere"]);
    let since = logs["last_id"].as_u64().unwrap();
    let after: Value = api_get(format!("{base}/api/logs?since={since}&q=page%20test"))
        .await
        .json()
        .await
        .unwrap();
    assert!(after["entries"].as_array().unwrap().is_empty());
    assert!(!api_get(format!("{base}/api/logs?level=loud"))
        .await
        .status()
        .is_success());
    // "page test line for m1" is tagged with its playlist, so it counts as a playlist line.
    let playlist_only: Value = api_get(format!("{base}/api/logs?kind=playlist&q=page%20test"))
        .await
        .json()
        .await
        .unwrap();
    assert!(playlist_only["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["msg"] == "page test line for m1"));
    let albums_only: Value = api_get(format!("{base}/api/logs?kind=album&q=page%20test"))
        .await
        .json()
        .await
        .unwrap();
    assert!(albums_only["entries"].as_array().unwrap().is_empty());
    assert!(!api_get(format!("{base}/api/logs?kind=song"))
        .await
        .status()
        .is_success());

    let dismissed = reqwest::Client::new()
        .post(format!("{base}/api/runs/dismiss"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .unwrap();
    assert!(dismissed.status().is_success());
}

#[tokio::test]
async fn answering_a_possible_match_saves_it() {
    use jspf_sync::decisions::{self, Candidate, Decisions};
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let url = "https://example.com/mix.jspf";
    let (base, file) = start(&nav, &lb, json!({"playlist_urls": [url]})).await;
    let path = decisions::path_for(&file.with_file_name("state.json"));
    let cand = |id: &str| Candidate {
        id: id.into(),
        artist: None,
        title: "T".into(),
        album: None,
        duration: None,
    };
    Decisions::update(&path, |d| {
        d.ask("k1", "A - T".into(), vec![cand("s1"), cand("s2")], 1);
        d.ask("k2", "B - U".into(), vec![cand("s3")], 1);
    })
    .unwrap();
    let post = |body: Value| api_send(reqwest::Method::POST, format!("{base}/api/match"), body);

    let resp =
        post(json!({"url": url, "position": 1, "key": "k1", "answer": "same", "song_id": "nope"}))
            .await;
    assert!(resp
        .text()
        .await
        .unwrap()
        .contains("one of the offered songs"));
    let resp =
        post(json!({"url": url, "position": 1, "key": "k1", "answer": "same", "song_id": "s2"}))
            .await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    let resp = post(json!({"url": url, "position": 2, "key": "k2", "answer": "download"})).await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    let resp = post(json!({"url": url, "position": 2, "key": "k2", "answer": "download"})).await;
    assert!(resp.text().await.unwrap().contains("already answered"));
    let resp = post(json!({"url": "https://example.com/other.jspf", "position": 1, "key": "k1", "answer": "download"})).await;
    assert!(resp.text().await.unwrap().contains("isn't a picked"));

    let saved = Decisions::load(&path).unwrap();
    assert_eq!(saved.get("k1").unwrap().same.as_deref(), Some("s2"));
    assert!(saved.get("k1").unwrap().asked.is_none());
    assert_eq!(saved.get("k2").unwrap().different, vec!["s3".to_string()]);
}

#[tokio::test]
async fn songs_are_searched_linked_and_unlinked_by_hand() {
    use jspf_sync::decisions::{self, Decisions};
    let nav = navidrome_with(json!([])).await;
    let song = json!({"id": "s9", "title": "Alpha", "artist": "A. Lennox", "album": "LP", "duration": 200});
    Mock::given(path("/rest/search3"))
        .respond_with(ok(json!({"searchResult3": {"song": [song.clone()]}})))
        .mount(&nav)
        .await;
    Mock::given(path("/rest/getSong"))
        .and(query_param("id", "s9"))
        .respond_with(ok(json!({"song": song})))
        .mount(&nav)
        .await;
    Mock::given(path("/rest/getSong"))
        .respond_with(ok(json!({})))
        .mount(&nav)
        .await;
    let lb = MockServer::start().await;
    let url = "https://example.com/mix.jspf";
    let (base, file) = start(&nav, &lb, json!({"playlist_urls": [url]})).await;
    let path = decisions::path_for(&file.with_file_name("state.json"));
    Decisions::update(&path, |d| d.set_ignored("k1", "A - Alpha".into(), true, 1)).unwrap();
    let post =
        |p: &str, body: Value| api_send(reqwest::Method::POST, format!("{base}{p}"), body);

    let found: Value = api_get(format!("{base}/api/songs/search?q=alpha"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(found["songs"][0]["id"], "s9");
    assert_eq!(found["songs"][0]["artist"], "A. Lennox");

    let resp = post("/api/link", json!({"url": url, "position": 1, "key": "k1", "song": "nope"})).await;
    assert!(resp.text().await.unwrap().contains("no song with id nope"));
    assert!(Decisions::load(&path).unwrap().get("k1").unwrap().same.is_none());
    let resp = post("/api/link", json!({"url": "https://example.com/other.jspf", "position": 1, "key": "k1", "song": "s9"})).await;
    assert!(resp.text().await.unwrap().contains("isn't a picked"));

    let resp = post(
        "/api/link",
        json!({"url": url, "position": 1, "key": "k1", "song": "http://nas/app/#/song/s9/show"}),
    )
    .await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    let saved = Decisions::load(&path).unwrap();
    assert_eq!(saved.get("k1").unwrap().same.as_deref(), Some("s9"));
    assert!(!saved.is_ignored("k1"), "linking clears the ignore mark");

    let resp = post("/api/unlink", json!({"url": url, "position": 1, "key": "k1"})).await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    assert!(Decisions::load(&path).unwrap().get("k1").unwrap().same.is_none());
}

#[tokio::test]
async fn a_track_retry_takes_an_optional_mode() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let url = "https://example.com/mix.jspf";
    let (base, _) = start(&nav, &lb, json!({"playlist_urls": [url]})).await;
    let post = |body: Value| api_send(reqwest::Method::POST, format!("{base}/api/sync"), body);
    for mode in ["locate", "download"] {
        let resp = post(json!({"url": url, "position": 1, "mode": mode})).await;
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    }
    let resp = post(json!({"url": url, "position": 1, "mode": "nuke"})).await;
    assert!(resp.text().await.unwrap().contains("mode must be"));
}

#[tokio::test]
async fn ignoring_a_track_saves_and_clears_the_mark() {
    use jspf_sync::decisions::{self, Decisions};
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, file) = start(&nav, &lb, json!({"playlist_urls": []})).await;
    let path = decisions::path_for(&file.with_file_name("state.json"));
    let post = |body: Value| api_send(reqwest::Method::POST, format!("{base}/api/ignore"), body);

    let resp = post(json!({"key": "k1", "label": "A - T", "ignored": true})).await;
    assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
    assert!(Decisions::load(&path).unwrap().is_ignored("k1"));
    let resp = post(json!({"key": "k1", "label": "A - T", "ignored": false})).await;
    assert!(resp.status().is_success());
    assert!(!Decisions::load(&path).unwrap().is_ignored("k1"));
    let resp = post(json!({"key": " ", "label": "A - T", "ignored": true})).await;
    assert!(resp.text().await.unwrap().contains("key is required"));
}

#[tokio::test]
async fn saving_queues_only_new_picks_and_check_reports_without_syncing() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    Mock::given(path("/x.jspf"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"playlist": {"title": "Mix", "track": []}})),
        )
        .mount(&lb)
        .await;
    let (base, _file) = start(&nav, &lb, json!({"playlist_urls": []})).await;
    let url = format!("{}/x.jspf", lb.uri());
    let post =
        |path: &str, body: Value| api_send(reqwest::Method::POST, format!("{base}{path}"), body);

    let first: Value = post("/api/selection", json!({"urls": [url]}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(first["queued"], 1, "{first}");
    let again: Value = post("/api/selection", json!({"urls": [url]}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        again["queued"], 0,
        "unchanged picks don't sync again: {again}"
    );
    let unpicked: Value = post("/api/selection", json!({"urls": []}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(unpicked["queued"], 0, "{unpicked}");

    post("/api/selection", json!({"urls": [url]})).await;
    let resp = post("/api/check", json!({})).await;
    assert!(resp.status().is_success());
    let report: Value = resp.json().await.unwrap();
    assert_eq!(report["new"][0]["url"], url.as_str(), "{report}");
    assert_eq!(report["changed"], json!([]));
}

#[tokio::test]
async fn album_routes_need_the_token_and_list_empty_state() {
    let _busy = BUSY_SLOT.lock().await;
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, _) = start(&nav, &lb, json!({})).await;
    for p in ["/api/incomplete", "/api/albums"] {
        let resp = reqwest::Client::new()
            .get(format!("{base}{p}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "{p}");
    }
    let v: Value = api_get(format!("{base}/api/incomplete"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(v["cache"]["scanned_at"], Value::Null);
    assert_eq!(v["cache"]["albums"], json!([]));
    let v: Value = api_get(format!("{base}/api/albums"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(v["jobs"], json!([]));

    let resp = api_send(
        reqwest::Method::POST,
        format!("{base}/api/albums/nope/done"),
        json!({}),
    )
    .await;
    assert!(!resp.status().is_success());
    let resp = api_send(
        reqwest::Method::POST,
        format!("{base}/api/incomplete/fetch"),
        json!({"ids": [7]}),
    )
    .await;
    assert!(!resp.status().is_success());
    let err: Value = resp.json().await.unwrap();
    assert!(
        err["error"]
            .as_str()
            .unwrap()
            .contains("isn't in the last scan"),
        "{err}"
    );
}

#[tokio::test]
async fn one_track_fetch_checks_the_album_and_track() {
    let _busy = BUSY_SLOT.lock().await;
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, settings_file) = start(&nav, &lb, json!({})).await;
    let album = |id: u64| {
        json!({
            "album_id": id, "release_mbid": format!("rel{id}"), "release_group_mbid": null,
            "albumartist": "A", "album": format!("Album {id}"), "year": 2000,
            "missing": [{"disc": 1, "track": 2, "title": "b", "artist": "A", "recording_mbid": format!("rec-{id}-2"), "length_secs": 100}],
        })
    };
    let cache = json!({"scanned_at": 1, "albums": [album(1), album(2)]});
    std::fs::write(
        settings_file.with_file_name(jspf_sync::incomplete::FILE_NAME),
        cache.to_string(),
    )
    .unwrap();
    let fetch = |body: Value| {
        api_send(
            reqwest::Method::POST,
            format!("{base}/api/incomplete/fetch"),
            body,
        )
    };
    let error = |resp: reqwest::Response| async move {
        assert!(!resp.status().is_success());
        resp.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let e = error(fetch(json!({"ids": [1, 2], "track": "rec-1-2"})).await).await;
    assert!(e.contains("exactly one album"), "{e}");
    let e = error(fetch(json!({"ids": [1], "track": "rec-9-9"})).await).await;
    assert!(e.contains("isn't missing a track"), "{e}");
}

#[tokio::test]
async fn yaml_editor_check_reviews_in_place_without_saving() {
    let dir = temp_dir("beets-check");
    let bin = dir.join("beet");
    std::fs::write(&bin, FAKE_BEET).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    local_beets_config(&dir.join("beets.yaml"));
    let saved = std::fs::read_to_string(dir.join("beets.yaml")).unwrap();
    let base = start_local(&dir, json!({"beet_bin": bin})).await;
    let check = |yaml: String| {
        api_send(
            reqwest::Method::POST,
            format!("{base}/api/beets/check"),
            json!({ "yaml": yaml }),
        )
    };

    // The relative `library: db/library.db` is fine in place.
    let r: Value = check(saved.clone()).await.json().await.unwrap();
    assert_eq!(r["issues"], json!([]), "{r}");
    assert_eq!(r["fixed"], Value::Null, "{r}");

    // Missing look-alike rules and a bad quiet_fallback come back fixed.
    let edited = saved
        .split("\nreplace:")
        .next()
        .unwrap()
        .to_string()
        + "\nimport:\n  move: true\n  quiet_fallback: asis\n  duplicate_action: skip\nplugins: [musicbrainz]\n";
    let r: Value = check(edited).await.json().await.unwrap();
    let issues = r["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 2, "{r}");
    let fixed = r["fixed"].as_str().unwrap();
    assert!(
        fixed.contains("quiet_fallback: skip") && fixed.contains("replace:"),
        "{fixed}"
    );

    // beets rejecting the file is an unfixable error; nothing was saved.
    let r: Value = check(format!("{saved}# beets-says-no\n"))
        .await
        .json()
        .await
        .unwrap();
    assert!(
        r["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["level"] == "error" && i["fixable"] == false),
        "{r}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("beets.yaml")).unwrap(),
        saved
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An uploaded JSPF file is stored, can be picked like a URL, and its tracks
/// show on the playlist page. Bad files and path tricks are refused.
#[tokio::test]
async fn uploaded_jspf_files_are_picked_like_urls() {
    let nav = navidrome_with(json!([])).await;
    let lb = MockServer::start().await;
    let (base, settings) = start(&nav, &lb, json!({})).await;
    let jspf = json!({"playlist": {"title": "Desk mix", "track": [
        {"title": "Alpha", "creator": "Ann"}, {"title": "Beta", "creator": "Bob"}
    ]}})
    .to_string();
    let upload = |name: &str, text: &str| {
        api_send(
            reqwest::Method::POST,
            format!("{base}/api/upload"),
            json!({"name": name, "text": text}),
        )
    };

    let r = upload("../Desk mix.jspf", &jspf).await;
    assert!(r.status().is_success());
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["url"], "upload:Desk-mix.jspf");
    assert_eq!(v["title"], "Desk mix");
    assert_eq!(v["tracks"], 2);
    assert_eq!(v["replaced"], false);
    let dir = settings.parent().unwrap();
    assert!(dir.join("uploads/Desk-mix.jspf").is_file());

    let again: Value = upload("Desk mix.jspf", &jspf).await.json().await.unwrap();
    assert_eq!(again["replaced"], true);

    let r = upload("bad.jspf", "not json").await;
    assert!(!r.status().is_success());

    let r = api_send(
        reqwest::Method::POST,
        format!("{base}/api/selection"),
        json!({"urls": ["upload:Desk-mix.jspf"]}),
    )
    .await;
    assert!(r.status().is_success());
    assert_eq!(
        saved(&settings)["playlist_urls"],
        json!(["upload:Desk-mix.jspf"])
    );

    let r = api_send(
        reqwest::Method::POST,
        format!("{base}/api/selection"),
        json!({"urls": ["upload:../x.jspf"]}),
    )
    .await;
    assert!(!r.status().is_success());

    let v: Value = api_get(format!("{base}/api/playlist?url=upload%3ADesk-mix.jspf"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(v["title"], "Desk mix", "{v}");
    assert_eq!(v["tracks"].as_array().unwrap().len(), 2);

    let v: Value = api_get(format!("{base}/api/playlists"))
        .await
        .json()
        .await
        .unwrap();
    let c = &v["choices"][0];
    assert_eq!(c["url"], "upload:Desk-mix.jspf");
    assert_eq!(c["title"], "Desk-mix.jspf (uploaded)");
}

/// Fake `beet` with two albums, where album 1 lacks one track.
const ALBUMS_BEET: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/calls"
case " $* " in
  *" missing "*) printf '1\trel\t\tArtist\tLP\t2001\t1\t2\trec\tArtist\tTwo\t1:40\n' ;;
  *" ls -a -f \$albumartist - \$album id:9 "*) ;;
  *" ls -a -f \$albumartist - \$album "*) echo "Artist - LP" ;;
  *" ls -a "*) printf '1\trel\t2001\tArtist\tLP\n2\t\t0\tArtist\tEP\n' ;;
  *" ls "*) printf '1\n1\n2\n' ;;
esac
exit 0
"#;

#[tokio::test]
async fn lists_library_albums_scans_one_and_guards_merges() {
    let _busy = BUSY_SLOT.lock().await;
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("library-albums");
    let bin = dir.join("beet");
    std::fs::write(&bin, ALBUMS_BEET).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("beets.yaml"), "library: l.db\nplugins: [musicbrainz]\n").unwrap();
    let base = start_local(&dir, json!({"beet_bin": bin, "beets_config": dir.join("beets.yaml")})).await;

    let v: Value = api_get(format!("{base}/api/library/albums")).await.json().await.unwrap();
    assert_eq!(v["albums"][0]["tracks"], 2);
    assert_eq!(v["albums"][1]["release_mbid"], Value::Null);

    let scan = |body: Value| api_send(reqwest::Method::POST, format!("{base}/api/incomplete/scan"), body);
    assert!(!scan(json!({"id": 9})).await.status().is_success(), "no such album");
    assert!(!scan(json!({"id": "x"})).await.status().is_success());
    assert!(scan(json!({"id": 1})).await.status().is_success());
    let mut cached = Value::Null;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cached = api_get(format!("{base}/api/incomplete")).await.json().await.unwrap();
        if cached["busy"].is_null() && cached["cache"]["albums"][0]["album_id"] == 1 {
            break;
        }
    }
    assert_eq!(cached["cache"]["albums"][0]["missing"][0]["title"], "Two");
    assert_eq!(cached["cache"]["scanned_at"], Value::Null);
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    assert!(calls.lines().any(|l| l.contains(" missing ") && l.ends_with(" id:1")), "{calls}");

    // Merges: too few albums, or choices that don't match, change nothing.
    let post = |p: &str, body: Value| api_send(reqwest::Method::POST, format!("{base}{p}"), body);
    assert!(!post("/api/albums/merge/plan", json!({"ids": [1]})).await.status().is_success());
    let bad = json!({"ids": [1, 2], "base": 7, "items": [], "fingerprint": "x", "delete": 0});
    assert!(!post("/api/albums/merge", bad).await.status().is_success());
    assert!(!post("/api/albums/merge/resume", json!({})).await.status().is_success());
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    for cmd in [" modify ", " remove ", " move "] {
        assert!(!calls.contains(cmd), "{calls}");
    }
    assert!(!dir.join(".jspf-sync-merge.json").exists());
    let _ = std::fs::remove_dir_all(dir);
}

/// Sign in to `base` and return the response.
async fn sign_in(base: &str, password: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{base}/api/login"))
        .json(&json!({"user": "rob", "password": password}))
        .send()
        .await
        .unwrap()
}

/// The `name=value` part of a response's session cookie.
fn cookie_of(r: &reqwest::Response) -> String {
    let c = r.headers()["set-cookie"].to_str().unwrap();
    assert!(c.contains("HttpOnly") && c.contains("SameSite=Strict"), "{c}");
    c.split(';').next().unwrap().to_string()
}

/// Call the API with the page token and a session cookie.
async fn with_cookie(method: reqwest::Method, url: String, cookie: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .request(method, url)
        .header(TOKEN_HEADER, TOKEN)
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn login_guards_the_page_and_api_once_turned_on() {
    let dir = temp_dir("login");
    let base = start_local(&dir, json!({})).await;
    let file = dir.join("jspf-sync.json");
    // Off by default: the page and API work as before.
    let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
    assert!(page.contains(TOKEN));
    let settings = format!("{base}/api/login/settings");
    let put = |c: String, body: Value| with_cookie(reqwest::Method::PUT, settings.clone(), Box::leak(c.into_boxed_str()), body);
    // The settings page can't set the login keys itself.
    let sneaky = api_send(reqwest::Method::PUT, format!("{base}/api/settings"), json!({"login_enabled": false})).await;
    assert!(!sneaky.status().is_success());
    assert!(!put(String::new(), json!({"enabled": true, "user": "rob", "password": "short"})).await.status().is_success());

    let on = put(String::new(), json!({"enabled": true, "user": "rob", "password": "first password"})).await;
    assert!(on.status().is_success());
    let mine = cookie_of(&on);
    assert!(saved(&file)["login_hash"].as_str().unwrap().starts_with("$argon2id$"));

    // Signed out: no token in the page, no API even with the token.
    let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
    assert!(page.contains("Sign in") && !page.contains(TOKEN));
    assert_eq!(api_get(format!("{base}/api/status")).await.status(), 401);
    assert_eq!(reqwest::get(format!("{base}/favicon.svg")).await.unwrap().status(), 200);
    let no_token = reqwest::Client::new().get(format!("{base}/api/status")).header("cookie", &mine).send().await.unwrap();
    assert_eq!(no_token.status(), 403);

    let get = |path: &'static str, c: String| {
        let url = format!("{base}{path}");
        async move { with_cookie(reqwest::Method::GET, url, &c, json!(null)).await }
    };
    assert_eq!(get("/api/status", mine.clone()).await.status(), 200);
    let shown = get("/api/settings", mine.clone()).await.text().await.unwrap();
    assert!(!shown.contains("argon2"));
    let shown = get("/api/login/settings", mine.clone()).await.text().await.unwrap();
    assert!(shown.contains("rob") && !shown.contains("argon2"));

    // Signing in and out.
    assert_eq!(sign_in(&base, "wrong password").await.status(), 401);
    let other = cookie_of(&sign_in(&base, "first password").await);
    assert!(get("/", other.clone()).await.text().await.unwrap().contains(TOKEN));
    with_cookie(reqwest::Method::POST, format!("{base}/api/logout"), &other, json!(null)).await;
    assert_eq!(get("/api/status", other).await.status(), 401);

    // A change needs the current password and ends other sessions.
    let body = |current: &str| json!({"enabled": true, "user": "rob", "password": "second password", "current": current});
    assert!(!put(mine.clone(), body("nope nope")).await.status().is_success());
    let changed = cookie_of(&put(mine.clone(), body("first password")).await);
    assert_eq!(get("/api/status", mine).await.status(), 401);
    assert_eq!(get("/api/status", changed.clone()).await.status(), 200);
    assert_eq!(sign_in(&base, "first password").await.status(), 401);
    assert!(put(changed, json!({"enabled": false, "current": "second password"})).await.status().is_success());
    assert_eq!(api_get(format!("{base}/api/status")).await.status(), 200);
    assert!(saved(&file).get("login_hash").is_none());

    // Unreadable settings keep the page shut.
    std::fs::write(&file, "{").unwrap();
    assert_eq!(reqwest::get(&base).await.unwrap().status(), 500);
}

#[tokio::test]
async fn logo_and_activity_are_served() {
    let base = start_local(&temp_dir("logo"), json!({})).await;
    for path in ["favicon.svg", "logo.svg"] {
        let r = reqwest::get(format!("{base}/{path}")).await.unwrap();
        assert_eq!(r.headers()["content-type"], "image/svg+xml");
        assert!(r.text().await.unwrap().starts_with("<svg"));
    }
    let a: Value = api_get(format!("{base}/api/activity")).await.json().await.unwrap();
    assert_eq!(a["playlists"], Value::Null);
    assert_eq!(a["downloads"], Value::Null);
    assert_eq!(a["add"], Value::Null);
    let d: Value = api_get(format!("{base}/api/downloads")).await.json().await.unwrap();
    assert!(d["active"].is_array(), "{d}");
    let h: Value = api_get(format!("{base}/api/downloads/history?outcome=failed&kind=album&days=7&text=x")).await.json().await.unwrap();
    assert!(h["history"].is_array() && h["counts"].is_object(), "{h}");
    let bad = api_get(format!("{base}/api/downloads/history?outcome=nope")).await;
    assert!(!bad.status().is_success());
}

#[tokio::test]
async fn manual_only_picks_wait_for_a_button() {
    let dir = temp_dir("manual");
    for (scheduled, queued) in [(false, 0), (true, 1)] {
        let base = start_local(&dir, json!({"schedule_enabled": scheduled})).await;
        let r = api_send(reqwest::Method::POST, format!("{base}/api/selection"), json!({"urls": ["https://x.test/a.jspf"]})).await;
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["queued"], queued, "{v}");
    }
}

/// A 200 with `body` as it is.
fn plain(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

#[tokio::test]
async fn soulseek_search_lists_folders_and_rejects_bad_ids() {
    let id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let sk = MockServer::start().await;
    Mock::given(path("/api/v0/application"))
        .respond_with(plain(json!({"server": {"isConnected": true, "isLoggedIn": true}})))
        .mount(&sk)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v0/searches"))
        .respond_with(plain(json!({"id": id})))
        .mount(&sk)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/v0/searches/{id}")))
        .respond_with(plain(json!({"id": id, "isComplete": true, "responseCount": 1, "fileCount": 2})))
        .mount(&sk)
        .await;
    Mock::given(path(format!("/api/v0/searches/{id}/responses")))
        .respond_with(plain(json!([{"username": "u", "hasFreeUploadSlot": true, "files": [
            {"filename": "a\\Album\\01 One.flac", "size": 5}, {"filename": "a\\Album\\c.jpg", "size": 1}
        ]}])))
        .mount(&sk)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/api/v0/searches/{id}")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&sk)
        .await;
    let dir = temp_dir("soulseek");
    local_beets_config(&dir.join("beets.yaml"));
    let base = start_local(
        &dir,
        json!({"slskd_url": sk.uri(), "slskd_api_key": "k", "beets_config": "beets.yaml"}),
    )
    .await;
    let post = |p: &str, b: Value| api_send(reqwest::Method::POST, format!("{base}{p}"), b);
    let resp = post("/api/soulseek/search", json!({"text": "x"})).await;
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["id"], id, "{v}");
    let v: Value = api_get(format!("{base}/api/soulseek/search/{id}")).await.json().await.unwrap();
    assert_eq!(v["complete"], true, "{v}");
    assert_eq!(v["folders"][0]["files"][0]["name"], "01 One.flac", "{v}");
    assert_eq!(v["folders"][0]["files"][0]["preferred"], true, "{v}");
    assert_eq!(v["folders"][0]["files"].as_array().unwrap().len(), 1);
    assert!(!api_get(format!("{base}/api/soulseek/search/options")).await.status().is_success());
    assert!(!post("/api/soulseek/search", json!({"text": " "})).await.status().is_success());
    let none = json!({"mb": "x", "release": "r", "username": "u", "files": []});
    assert!(!post("/api/soulseek/add", none).await.status().is_success());
    let del = api_send(reqwest::Method::DELETE, format!("{base}/api/soulseek/search/{id}"), json!({})).await;
    assert!(del.status().is_success());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn soulseek_link_pairs_files_with_tracks() {
    let rel = "aaaaaaaa-0000-0000-0000-000000000001";
    let mb = MockServer::start().await;
    Mock::given(path(format!("/release/{rel}")))
        .respond_with(plain(json!({"id": rel, "title": "Album", "artist-credit": [{"name": "A"}],
            "media": [{"tracks": [
                {"title": "One", "recording": {"id": "rec-1"}}, {"title": "Two", "recording": {"id": "rec-2"}}
            ]}]})))
        .mount(&mb)
        .await;
    let nav = navidrome_with(json!([])).await;
    let dir = temp_dir("soulseek-link");
    local_beets_config(&dir.join("beets.yaml"));
    let (base, _) = start(&nav, &mb, json!({"beets_config": dir.join("beets.yaml")})).await;
    let v: Value = api_send(
        reqwest::Method::POST,
        format!("{base}/api/soulseek/link"),
        json!({"mb": format!("https://musicbrainz.org/release/{rel}"), "files": [
            {"filename": "x\\02 Two.flac", "size": 1}, {"filename": "x\\hidden.flac", "size": 1}
        ]}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(v["pairs"], json!(["rec-2", null]), "{v}");
    assert_eq!(v["release"]["tracks"].as_array().unwrap().len(), 2);
    assert_eq!(v["song"], false);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn past_downloads_are_retried_and_cleared() {
    let dir = temp_dir("dlhistory");
    let url = "https://x.test/a.jspf";
    let settings_file = dir.join("jspf-sync.json");
    std::fs::write(&settings_file, json!({}).to_string()).unwrap();
    let cache = jspf_sync::lbcache::Cache::new(None);
    let text = json!({"playlist": {"title": "P", "track": [
        {"title": "One", "creator": "A"}, {"title": "Two", "creator": "A"}
    ]}});
    let remote = MockServer::start().await;
    Mock::given(path("/a.jspf")).respond_with(plain(text)).mount(&remote).await;
    let source = format!("{}/a.jspf", remote.uri());
    std::fs::write(&settings_file, json!({"playlist_urls": [source]}).to_string()).unwrap();
    let runner = Arc::new(Runner::new(None, dir.join("state.json")).unwrap());
    let app = App {
        navidrome: RwLock::new(None),
        settings_file,
        runner: runner.clone(),
        lb_base: remote.uri(),
        mb_base: remote.uri(),
        http: reqwest::Client::new(),
        lb_cache: cache,
        token: TOKEN.into(),
        allowed_hosts: allowed_hosts("127.0.0.1:0".parse().unwrap(), &[]),
        env_file: None,
        sessions: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(app)).await.unwrap() });

    let entry = |id: u64, source: &str, outcome: &str| {
        let v = json!({"id": id, "label": "A - Two", "source": source, "release": null, "recordings": [], "started_at": 1,
            "phase": "searching", "peer": null, "files": [], "finished_at": id, "outcome": outcome, "detail": "not found on Soulseek"});
        format!("{v}\n")
    };
    let file = dir.join("history.jsonl");
    let lines = [entry(1, &source, "failed"), entry(2, &source, "imported"), entry(3, url, "failed"), entry(4, "album:X", "failed"), entry(5, &source, "review")];
    std::fs::write(&file, lines.concat()).unwrap();
    jspf_sync::history::init(&file).unwrap();

    let h: Value = api_get(format!("{base}/api/downloads/history?outcome=failed")).await.json().await.unwrap();
    assert_eq!(h["history"][2]["failure"], "not_found", "{h}");
    assert_eq!(h["history"][2]["retryable"], true);
    assert_eq!(h["history"][0]["retryable"], false);
    assert_eq!(h["kept"], json!({"imported": 1, "review": 1, "failed": 3}));

    let post = |p: String, body: Value| api_send(reqwest::Method::POST, format!("{base}/api/downloads/{p}"), body);
    for id in [2, 3, 4, 99] {
        assert!(!post(format!("{id}/retry"), json!({})).await.status().is_success(), "{id}");
    }
    let r = post("1/retry".into(), json!({})).await;
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    assert_eq!(runner.take_forced().tracks[&source], std::collections::BTreeSet::from([2]));

    for bad in [json!({}), json!({"outcome": "nope"}), json!({"outcome": "failed", "all": true})] {
        assert!(!post("history/clear".into(), bad).await.status().is_success());
    }
    let v: Value = post("history/clear".into(), json!({"outcome": "failed"})).await.json().await.unwrap();
    assert_eq!(v["cleared"], 3);
    let v: Value = post("history/clear".into(), json!({"all": true})).await.json().await.unwrap();
    assert_eq!(v["cleared"], 2);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
}
