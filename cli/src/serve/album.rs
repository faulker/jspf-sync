//! `serve` routes for one album's page (see [`crate::albumpage`]).
//!
//! Under `/api/library/album/{id}`: `GET` reads it; `POST fetch` (`{"track"?}`),
//! `tags`, `refresh` and `delete` (`{"ids"}`, every song shown) act on the
//! album; `POST songs/{item}/tags|refresh|delete|redownload` on one song.
//! `POST /api/library/albums/files` (`{"ids"}`) lists several albums' songs and
//! `POST /api/library/albums/delete` (`{"albums": [{"id", "ids"}]}`) deletes
//! them.
//! `GET songs/{item}/tags` lists every tag of one song.
//! Quick changes answer when they're done; fetches and re-downloads run in
//! the background. Navidrome is rescanned after every change.

use super::albums::{rescan_navidrome, start_fetch, FetchReq, RUN_TIMEOUT};
use super::{merge, ApiError, App};
use crate::active::{self, Outcome};
use crate::beets::{Beets, IMPORT_LOCK};
use crate::download::{self, FetchResult};
use crate::ignored::Ignored;
use crate::incomplete::{self, Area, BusyGuard};
use crate::log::{album_source, SOURCE};
use crate::navidrome::Navidrome;
use crate::albumpage::{self, RowState, SongEdit};
use crate::albummerge;
use anyhow::{anyhow, bail, ensure, Context, Result};
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

/// Why the last background change of an album failed, by album id, until
/// another one starts.
static FAILED: Mutex<BTreeMap<u64, String>> = Mutex::new(BTreeMap::new());

/// Note (or clear) why an album's last background change failed.
fn note(id: u64, why: Option<String>) {
    let mut f = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    match why {
        Some(w) => f.insert(id, w),
        None => f.remove(&id),
    };
}

/// The routes in this module, merged into the main router.
pub fn routes() -> Router<Arc<App>> {
    let base = "/api/library/album/{id}";
    let song = format!("{base}/songs/{{item}}");
    Router::new()
        .route("/api/library/albums/files", post(files))
        .route("/api/library/albums/delete", post(delete_albums))
        .route(base, get(show))
        .route(&format!("{base}/fetch"), post(fetch))
        .route(&format!("{base}/tags"), post(album_tags))
        .route(&format!("{base}/refresh"), post(album_refresh))
        .route(&format!("{base}/delete"), post(album_delete))
        .route(&format!("{song}/tags"), get(show_tags).post(song_tags))
        .route(&format!("{song}/refresh"), post(song_refresh))
        .route(&format!("{song}/delete"), post(song_delete))
        .route(&format!("{song}/redownload"), post(redownload))
}

/// Read the album now.
async fn read(app: &App, id: u64) -> Result<albumpage::Detail> {
    let beets = app.beets_config().await?.beets();
    let nav = app.connection().map(Navidrome::new);
    let cache = incomplete::load(&app.incomplete_file())?;
    let mut d = albumpage::detail(&merge::ctx(app, &beets, &nav), &cache, id).await?;
    let ignored = Ignored::load(&app.ignored_file())?;
    for r in d.rows.iter_mut().filter(|r| r.state == RowState::Missing) {
        r.ignored = d
            .release_mbid
            .as_deref()
            .zip(r.recording.as_deref())
            .is_some_and(|(release, rec)| ignored.song(release, rec));
    }
    Ok(d)
}

/// `GET`: the album and its songs, existing and missing.
async fn show(
    State(app): State<Arc<App>>,
    Path(id): Path<u64>,
) -> Result<Json<Value>, ApiError> {
    let failed = FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    Ok(Json(json!({
        "album": read(&app, id).await?,
        "busy": incomplete::busy(),
        "failed": failed,
    })))
}

/// Body of `POST fetch`.
#[derive(Deserialize)]
pub(super) struct Fetch {
    #[serde(default)]
    pub(super) track: Option<String>,
}

/// `POST fetch`: download the missing songs (or one, by recording id). The
/// album doesn't have to be in the last scan.
pub(super) async fn fetch(
    State(app): State<Arc<App>>,
    Path(id): Path<u64>,
    Json(req): Json<Fetch>,
) -> Result<Json<Value>, ApiError> {
    if let Some(b) = incomplete::busy() {
        return Err(anyhow!("already busy: {b}").into());
    }
    let found = read(&app, id)
        .await?
        .incomplete()
        .context("nothing that can be downloaded is missing from this album")?;
    incomplete::update(&app.incomplete_file(), |c| {
        incomplete::store_scanned(c, id, Some(found))
    })?;
    note(id, None);
    let req = FetchReq {
        ids: vec![id],
        all: false,
        track: req.track,
    };
    start_fetch(app, req).await
}

/// Hold the library, run `change`, answer, then rescan Navidrome. Runs as its
/// own task, so closing the browser can't stop it half way.
async fn run_change<F, Fut>(
    app: Arc<App>,
    id: u64,
    what: &str,
    change: F,
) -> Result<Json<Value>, ApiError>
where
    F: FnOnce(Arc<App>, Beets) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Value>> + Send,
{
    incomplete::no_unfinished_merge(&app.runner.state_file)?;
    let beets = app.beets_config().await?.beets();
    let name = beets
        .album_name(id)
        .await?
        .with_context(|| format!("beets has no album {id}"))?;
    let held = merge::claim(&format!("{what} {name}"))?;
    note(id, None);
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(SOURCE.scope(album_source(&name), async move {
        let _held = held;
        let result = {
            let _one_at_a_time = IMPORT_LOCK.lock().await;
            change(app.clone(), beets).await
        };
        if let Err(e) = &result {
            logw!("{name}: {e:#}");
        }
        // Even a failed change may have moved something.
        let _ = tx.send(result);
        rescan_navidrome(&app).await;
    }));
    Ok(Json(rx.await.context("the change stopped early")??))
}

/// `POST tags`: edit the album's details.
async fn album_tags(
    State(app): State<Arc<App>>,
    Path(id): Path<u64>,
    Json(edit): Json<BTreeMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    run_change(app, id, "editing", move |_, beets| async move {
        albumpage::edit_album(&beets, id, &edit).await?;
        Ok(json!({ "saved": true }))
    })
    .await
}

/// `GET songs/{item}/tags`: every tag of one song, in beets and in its file.
async fn show_tags(
    State(app): State<Arc<App>>,
    Path((id, item)): Path<(u64, u64)>,
) -> Result<Json<albumpage::SongTags>, ApiError> {
    let beets = app.beets_config().await?.beets();
    Ok(Json(albumpage::song_tags(&beets, id, item).await?))
}

/// `POST songs/{item}/tags`: edit one song's tags.
async fn song_tags(
    State(app): State<Arc<App>>,
    Path((id, item)): Path<(u64, u64)>,
    Json(edit): Json<SongEdit>,
) -> Result<Json<Value>, ApiError> {
    run_change(app, id, "editing", move |_, beets| async move {
        albumpage::edit_song(&beets, id, item, &edit).await?;
        Ok(json!({ "saved": true }))
    })
    .await
}

/// `POST refresh`: read the album's files again.
async fn album_refresh(
    State(app): State<Arc<App>>,
    Path(id): Path<u64>,
) -> Result<Json<Value>, ApiError> {
    run_change(app, id, "refreshing", move |_, beets| async move {
        albumpage::refresh(&beets, id, None).await?;
        Ok(json!({ "refreshed": true }))
    })
    .await
}

/// `POST songs/{item}/refresh`: read one song's file again.
async fn song_refresh(
    State(app): State<Arc<App>>,
    Path((id, item)): Path<(u64, u64)>,
) -> Result<Json<Value>, ApiError> {
    run_change(app, id, "refreshing", move |_, beets| async move {
        albumpage::refresh(&beets, id, Some(item)).await?;
        Ok(json!({ "refreshed": true }))
    })
    .await
}

/// Delete songs of one album, then bring the incomplete list and the ignored
/// albums up to date. Returns whether the album is gone.
async fn delete_songs(
    app: &App,
    beets: &Beets,
    id: u64,
    ids: &BTreeSet<u64>,
    whole: bool,
) -> Result<bool> {
    let release = beets
        .rows(true, &["mb_albumid"], &format!("id:{id}"))
        .await?
        .first()
        .and_then(|r| albummerge::opt(r, "mb_albumid"));
    let gone = albumpage::delete(beets, id, ids, whole).await?;
    let file = app.incomplete_file();
    let listed = async {
        if !gone {
            return incomplete::rescan_album(beets, &file, id).await.map(drop);
        }
        incomplete::update(&file, |c| c.albums.retain(|a| a.album_id != id))?;
        if let Some(r) = release {
            // Another album can be of the same release.
            let others = beets
                .rows(true, &["id"], &format!("mb_albumid:{r}"))
                .await?;
            if others.is_empty() {
                Ignored::update(&app.ignored_file(), |i| i.forget(&r))?;
            }
        }
        anyhow::Ok(())
    };
    if let Err(e) = listed.await {
        logw!("Updating the incomplete list failed: {e:#}");
    }
    Ok(gone)
}

/// Body of `POST /api/library/albums/files`.
#[derive(Deserialize)]
struct FilesReq {
    ids: BTreeSet<u64>,
}

/// `POST /api/library/albums/files`: the albums' songs, to confirm a delete.
async fn files(
    State(app): State<Arc<App>>,
    Json(req): Json<FilesReq>,
) -> Result<Json<Value>, ApiError> {
    let beets = app.beets_config().await?.beets();
    let mut out = Vec::new();
    for id in req.ids {
        let name = beets
            .album_name(id)
            .await?
            .with_context(|| format!("beets has no album {id}; reload the page"))?;
        let items = albumpage::items(&beets, id).await?;
        out.push(json!({ "id": id, "name": name, "items": items }));
    }
    Ok(Json(json!({ "albums": out })))
}

/// One album of `POST /api/library/albums/delete`: every song the page showed.
#[derive(Deserialize)]
struct DeleteAlbum {
    id: u64,
    ids: BTreeSet<u64>,
}

/// Body of `POST /api/library/albums/delete`.
#[derive(Deserialize)]
struct DeleteAlbums {
    albums: Vec<DeleteAlbum>,
}

/// `POST /api/library/albums/delete`: permanently delete albums and their
/// files, one after another. One that fails doesn't stop the rest. Runs as
/// its own task, so closing the browser can't stop it half way.
async fn delete_albums(
    State(app): State<Arc<App>>,
    Json(req): Json<DeleteAlbums>,
) -> Result<Json<Value>, ApiError> {
    if req.albums.is_empty() {
        return Err(anyhow!("pick at least one album").into());
    }
    incomplete::no_unfinished_merge(&app.runner.state_file)?;
    let beets = app.beets_config().await?.beets();
    let held = merge::claim("deleting albums")?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(SOURCE.scope(album_source("Deleting albums"), async move {
        let mut results = Vec::new();
        {
            let _one_at_a_time = IMPORT_LOCK.lock().await;
            let all = req.albums.len();
            for (n, a) in req.albums.iter().enumerate() {
                let name = match beets.album_name(a.id).await {
                    Ok(Some(name)) => name,
                    _ => format!("album {}", a.id),
                };
                incomplete::set_busy(&format!("deleting {} of {all}: {name}", n + 1));
                let error = match delete_songs(&app, &beets, a.id, &a.ids, true).await {
                    Ok(_) => {
                        logi!("Deleted {name}");
                        None
                    }
                    Err(e) => {
                        logw!("Deleting {name} failed: {e:#}");
                        Some(format!("{e:#}"))
                    }
                };
                results.push(json!({ "id": a.id, "name": name, "error": error }));
            }
        }
        drop(held);
        let _ = tx.send(results);
        rescan_navidrome(&app).await;
    }));
    let results = rx.await.context("the delete stopped early")?;
    Ok(Json(json!({ "results": results })))
}

/// Delete songs of one album as its own change.
async fn delete(
    app: Arc<App>,
    id: u64,
    ids: BTreeSet<u64>,
    whole: bool,
) -> Result<Json<Value>, ApiError> {
    run_change(app, id, "deleting from", move |app, beets| async move {
        let gone = delete_songs(&app, &beets, id, &ids, whole).await?;
        Ok(json!({ "album_gone": gone }))
    })
    .await
}

/// Body of `POST delete`: every song the page showed.
#[derive(Deserialize)]
struct Delete {
    ids: BTreeSet<u64>,
}

/// `POST delete`: permanently delete the album and its files.
async fn album_delete(
    State(app): State<Arc<App>>,
    Path(id): Path<u64>,
    Json(req): Json<Delete>,
) -> Result<Json<Value>, ApiError> {
    delete(app, id, req.ids, true).await
}

/// `POST songs/{item}/delete`: permanently delete one song and its file.
async fn song_delete(
    State(app): State<Arc<App>>,
    Path((id, item)): Path<(u64, u64)>,
) -> Result<Json<Value>, ApiError> {
    delete(app, id, BTreeSet::from([item]), false).await
}

/// `POST songs/{item}/redownload`: fetch the song again in the background
/// and replace its file.
pub(super) async fn redownload(
    State(app): State<Arc<App>>,
    Path((id, item)): Path<(u64, u64)>,
) -> Result<Json<Value>, ApiError> {
    incomplete::no_unfinished_merge(&app.runner.state_file)?;
    let dl = app.download_config().await?;
    let beets = dl.beets.beets();
    let song = albumpage::song(&beets, id, item).await?;
    let label = format!("{} - {}", song.artist, song.title);
    let busy = BusyGuard::claim(Area::Albums, &format!("re-downloading {label}"))?;
    note(id, None);
    let source = beets.album_name(id).await?.unwrap_or_default();
    tokio::spawn(SOURCE.scope(album_source(&source), async move {
        let _busy = busy;
        let wanted = albumpage::wanted(&song);
        let about = active::About {
            album: None,
            item: Some(item),
        };
        let entry = active::start_about(&label, None, std::slice::from_ref(&wanted), about);
        let result = async {
            let (slskd, opts) = crate::sync::connect_slskd(&dl, RUN_TIMEOUT).await?;
            let fetched = download::fetch_track(&slskd, &wanted, &opts.tracked(&entry)).await;
            let paths = match fetched {
                FetchResult::Downloaded { local_paths, .. } => local_paths,
                FetchResult::NoResults => bail!(active::NOT_FOUND),
                FetchResult::Failed(why) => bail!("download failed: {why}"),
            };
            let [file] = &paths[..] else {
                bail!("expected one downloaded file, got {}", paths.len());
            };
            // Remote names come from peers; never read outside the folder.
            let root = opts.downloads_dir.canonicalize()?;
            ensure!(
                file.canonicalize()?.starts_with(&root),
                "the download is outside {}",
                root.display()
            );
            entry.importing();
            let _library = albummerge::LIBRARY_LOCK.lock().await;
            let _one_at_a_time = IMPORT_LOCK.lock().await;
            albumpage::replace_file(&beets, &song, file).await?;
            if let Err(e) = download::remove_download(&paths, &opts.downloads_dir) {
                logw!("  [{label}] could not delete the download: {e:#}");
            }
            anyhow::Ok(())
        }
        .await;
        match &result {
            Ok(()) => entry.finish(Outcome::Imported, None),
            Err(e) => entry.finish(Outcome::Failed, Some(&format!("{e:#}"))),
        }
        drop(entry);
        match result {
            Ok(()) => {
                logi!("  [{label}] replaced with a new download");
                rescan_navidrome(&app).await;
            }
            Err(e) => {
                logw!("  [{label}] re-download failed: {e:#}");
                note(id, Some(format!("Re-downloading {label} failed: {e:#}")));
            }
        }
    }));
    Ok(Json(json!({ "started": true })))
}
