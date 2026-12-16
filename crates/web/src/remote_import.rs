//! Importing posts from other boorus through their APIs, for the web admin
//! and `moekura admin import-remote`. Each file goes through the same checks and
//! steps as an upload; see [`moekura_core::remote`] for the sites.

use std::time::Duration;

use futures_util::future::join_all;
use moekura_core::notes::NoteBox;
use moekura_core::pools::{Category, PoolName};
use moekura_core::remote::{self, Credentials, Cursor, Kind, RemotePost};
use moekura_db::remote_imports::{self, State};
use moekura_db::users::User;
use moekura_db::{media, notes, pools};

use crate::AppState;
use crate::auth::CurrentUser;
use crate::fetch::Fetcher;
use crate::upload::{TempUpload, TempWriter, UploadError, UploadFields, ingest};

/// What to import, and how.
#[derive(Debug, Clone)]
pub struct Options {
    pub kind: Kind,
    /// The site's base URL, like `https://danbooru.donmai.us`.
    pub base: String,
    pub tags: String,
    pub credentials: Credentials,
    /// Pause before API requests.
    pub delay: Duration,
    pub download_delay: Duration,
    pub download_concurrency: u8,
    /// Stop after importing this many posts.
    pub limit: Option<u32>,
    pub notes: bool,
    pub pools: bool,
    /// Start from the oldest posts again, rather than where the last run
    /// stopped.
    pub restart: bool,
    /// Instead of searching, try again the posts from the site that
    /// couldn't be imported before.
    pub retry_failed: bool,
    /// Allow the site to be on a private network (another Moekura on the
    /// LAN).
    pub allow_private: bool,
}

/// What happened to one post, for the progress report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Imported {
        remote: i64,
        post: i64,
    },
    Duplicate {
        remote: i64,
        post: i64,
    },
    /// The site doesn't show the file (hidden, or needs a login).
    NoFile {
        remote: i64,
    },
    Failed {
        remote: i64,
        reason: String,
    },
}

/// The most a page of posts, or a post's notes or pools, may be.
const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;

const TIMEOUT: &str = "Danbooru timed out running the search.";

pub(crate) enum Scan {
    Posts(Vec<RemotePost>),
    /// A non-final interval with no matches. Save its inclusive end.
    Continue(i64),
}

/// Talks to the other site.
pub(crate) struct Remote<'a> {
    options: &'a Options,
    client: reqwest::Client,
    fetcher: Fetcher,
    download_gate: tokio::sync::Mutex<()>,
}

impl<'a> Remote<'a> {
    pub(crate) fn new(options: &'a Options) -> Self {
        Remote {
            options,
            client: moekura_net::client(
                Duration::from_secs(60),
                options.allow_private,
                crate::fetch::redirect_policy_with(options.allow_private, |first, next| {
                    first.origin() == next.origin()
                        || !first.query_pairs().any(|(key, _)| key == "api_key")
                }),
            ),
            download_gate: tokio::sync::Mutex::new(()),
            fetcher: Fetcher::new(Duration::from_secs(300), options.allow_private),
        }
    }

    /// Reads one of the site's API pages. Like file downloads, it and
    /// every redirect must be on the public internet (unless
    /// `allow_private`).
    async fn get(&self, url: &str) -> Result<String, String> {
        self.query(url).await?.ok_or_else(|| TIMEOUT.to_owned())
    }

    /// None means only a confirmed Danbooru query timeout, not an arbitrary 500.
    async fn query(&self, url: &str) -> Result<Option<String>, String> {
        tokio::time::sleep(self.options.delay).await;
        let parsed = url::Url::parse(url).map_err(|e| format!("Invalid API URL: {e}"))?;
        crate::fetch::check_url(&parsed, self.options.allow_private)?;
        let response = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|e| format!("couldn't reach the remote API: {}", e.without_url()))?;
        let status = response.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::INTERNAL_SERVER_ERROR
                && self.options.kind == Kind::Danbooru
                && let Ok(bytes) = crate::fetch::read_body(response, 64 * 1024).await
                && let Ok(error) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && error["error"] == "ActiveRecord::QueryCanceled"
            {
                return Ok(None);
            }
            return Err(format!("The remote API answered {status}"));
        }
        let body = crate::fetch::read_body(response, MAX_PAGE_BYTES)
            .await
            .map_err(|e| format!("Couldn't read the remote API response: {e}"))?;
        Ok(Some(String::from_utf8_lossy(&body).into_owned()))
    }

    pub(crate) async fn latest_id(&self) -> Result<i64, String> {
        let options = self.options;
        let url = remote::latest_url(options.kind, &options.base, &options.credentials);
        Ok(
            remote::parse_page(options.kind, &options.base, &self.get(&url).await?)?
                .iter()
                .map(|post| post.id)
                .max()
                .unwrap_or(0),
        )
    }

    /// Consume one bounded interval per job. Never advance past a failed
    /// request or assume that a short page exhausts the interval.
    async fn window(&self, after: i64) -> Result<Scan, String> {
        let options = self.options;
        let newest = self.latest_id().await?;
        if newest <= after {
            return Ok(Scan::Posts(Vec::new()));
        }
        let first = after + 1;
        let mut end = newest.min(after.saturating_add(500_000));
        loop {
            let tags = format!("{} id:{first}..{end}", options.tags);
            let url = remote::oldest_url(
                options.kind,
                &options.base,
                &tags,
                Cursor::Start,
                &options.credentials,
            );
            let Some(body) = self.query(&url).await? else {
                if first == end {
                    return Err(TIMEOUT.into());
                }
                end = first + (end - first) / 2;
                continue;
            };
            let posts = remote::parse_page(options.kind, &options.base, &body)?;
            if posts.iter().any(|p| !(first..=end).contains(&p.id))
                || posts.windows(2).any(|p| p[0].id >= p[1].id)
            {
                return Err("Danbooru didn't return the requested ascending ID range.".into());
            }
            if posts.is_empty() && end < newest {
                return Ok(Scan::Continue(end));
            }
            return Ok(Scan::Posts(posts));
        }
    }

    pub(crate) async fn oldest_page(&self, cursor: Cursor) -> Result<Scan, String> {
        let options = self.options;
        if let Cursor::After(after) = cursor
            && options.kind == Kind::Danbooru
            && remote::can_window(&options.tags)
            && url::Url::parse(&options.base)
                .ok()
                .and_then(|base| base.host_str().and_then(Kind::guess))
                == Some(Kind::Danbooru)
        {
            return self.window(after).await;
        }
        let url = remote::oldest_url(
            options.kind,
            &options.base,
            &options.tags,
            cursor,
            &options.credentials,
        );
        let mut posts = remote::parse_page(options.kind, &options.base, &self.get(&url).await?)?;
        if let Cursor::After(id) = cursor
            && posts.iter().any(|post| post.id <= id)
        {
            return Err("The remote API didn't honor the requested post ID range.".into());
        }
        if !options.kind.pages_by_id() && posts.windows(2).any(|pair| pair[0].id > pair[1].id) {
            return Err("The remote API didn't return posts in ascending ID order.".into());
        }
        posts.sort_unstable_by_key(|post| post.id);
        posts.dedup_by_key(|post| post.id);
        Ok(Scan::Posts(posts))
    }
}

/// Move within a page or advance to the next one. For ID pagination the
/// last processed ID is enough, even if the page changed in the meantime.
pub(crate) fn advance(cursor: Cursor, id: i64, page_done: bool) -> Cursor {
    match cursor {
        Cursor::AscendingPage(_, page) => Cursor::AscendingPage(id, page + u32::from(page_done)),
        _ => Cursor::After(id),
    }
}

pub(crate) fn last_id(cursor: Cursor) -> i64 {
    match cursor {
        Cursor::After(id) | Cursor::AscendingPage(id, _) => id,
        _ => 0,
    }
}

/// Runs an import, calling `report` for each post, and returns the
/// counts so far. Progress is saved after every page, so a stopped
/// import carries on from there next time.
pub async fn run(
    state: &AppState,
    uploader: &User,
    options: &Options,
    mut report: impl FnMut(&Outcome),
) -> Result<State, String> {
    let db = state.db.primary();
    let site = options.base.trim_end_matches('/').to_owned();
    if options.retry_failed {
        return retry_failed(state, uploader, options, &site, report).await;
    }
    let saved = remote_imports::state(db, &site, &options.tags)
        .await
        .map_err(|e| e.to_string())?;
    let mut progress = match saved {
        Some(saved) if !options.restart => saved,
        _ => State::default(),
    };
    if progress.finished && !options.restart {
        return Ok(progress);
    }
    let remote = Remote::new(options);
    let current = CurrentUser::for_user(uploader.clone(), None, &state.site.get());
    let mut cursor = progress
        .cursor
        .filter(|cursor| cursor.oldest_first())
        .unwrap_or_else(|| remote::start_after(options.kind, &options.tags, 0));
    let mut imported_now = 0;
    loop {
        let posts = match remote.oldest_page(cursor).await? {
            Scan::Continue(end) => {
                cursor = Cursor::After(end);
                progress.cursor = Some(cursor);
                remote_imports::save(db, &site, &options.tags, &progress)
                    .await
                    .map_err(|e| e.to_string())?;
                continue;
            }
            Scan::Posts(posts) => posts,
        };
        let mut latest = last_id(cursor);
        let mut remaining = &posts[posts.partition_point(|post| post.id <= latest)..];
        while !remaining.is_empty() {
            let size = batch_size(options, imported_now).min(remaining.len());
            if size == 0 {
                break;
            }
            let (batch, rest) = remaining.split_at(size);
            for (post, file) in batch
                .iter()
                .zip(download_batch(state, &remote, &site, batch).await)
            {
                let outcome = import_one(state, &remote, &current, &site, post, file).await;
                if tally(db, &site, &options.tags, &outcome, &mut progress).await? {
                    imported_now += 1;
                }
                latest = post.id;
                report(&outcome);
            }
            remaining = rest;
        }
        let page_done = remaining.is_empty();
        progress.finished = posts.is_empty();
        let stop = options.limit.is_some_and(|limit| imported_now >= limit);
        if !progress.finished {
            cursor = advance(cursor, latest, page_done);
        }
        progress.cursor = Some(cursor);
        remote_imports::save(db, &site, &options.tags, &progress)
            .await
            .map_err(|e| e.to_string())?;
        if stop || progress.finished {
            return Ok(progress);
        }
    }
}

/// Tries again the posts from `site` that couldn't be imported before,
/// looking each up by ID. Search progress is left alone.
async fn retry_failed(
    state: &AppState,
    uploader: &User,
    options: &Options,
    site: &str,
    mut report: impl FnMut(&Outcome),
) -> Result<State, String> {
    let db = state.db.primary();
    let mut failures = remote_imports::failures(db, Some(site))
        .await
        .map_err(|e| e.to_string())?;
    failures.reverse();
    let remote = Remote::new(options);
    let current = CurrentUser::for_user(uploader.clone(), None, &state.site.get());
    let mut progress = State {
        finished: true,
        ..State::default()
    };
    let mut imported_now = 0;
    let mut failures = failures.as_slice();
    while !failures.is_empty() {
        let size = batch_size(options, imported_now).min(failures.len());
        if size == 0 {
            progress.finished = false;
            break;
        }
        let (batch, rest) = failures.split_at(size);
        // Look up IDs serially so retries respect the same API delay.
        let mut found = Vec::with_capacity(size);
        for failure in batch {
            let id = failure.remote_id;
            let url = remote::page_url(
                options.kind,
                site,
                &format!("id:{id}"),
                Cursor::Start,
                &options.credentials,
            );
            found.push(
                remote
                    .get(&url)
                    .await
                    .and_then(|body| remote::parse_page(options.kind, site, &body))
                    .and_then(|posts| {
                        posts
                            .into_iter()
                            .find(|post| post.id == id)
                            .ok_or_else(|| "the site no longer has it".to_owned())
                    }),
            );
        }
        let downloads = join_all(found.into_iter().map(async |result| {
            let post = result?;
            let file = download(state, &remote, site, &post).await;
            Ok((post, file))
        }))
        .await;
        for (failure, result) in batch.iter().zip(downloads) {
            let outcome = match result {
                Ok((post, file)) => import_one(state, &remote, &current, site, &post, file).await,
                Err(reason) => Outcome::Failed {
                    remote: failure.remote_id,
                    reason,
                },
            };
            if tally(db, site, &failure.query, &outcome, &mut progress).await? {
                imported_now += 1;
            }
            report(&outcome);
        }
        failures = rest;
    }
    Ok(progress)
}

/// Counts `outcome` in `progress`, remembering a failure; true if the
/// post was imported.
pub(crate) async fn tally(
    db: &sqlx::PgPool,
    site: &str,
    query: &str,
    outcome: &Outcome,
    progress: &mut State,
) -> Result<bool, String> {
    let (remote, reason) = match outcome {
        Outcome::Imported { .. } => {
            progress.imported += 1;
            return Ok(true);
        }
        Outcome::Duplicate { .. } => {
            progress.duplicates += 1;
            return Ok(false);
        }
        Outcome::NoFile { remote } => (*remote, "the site doesn't show its file"),
        Outcome::Failed { remote, reason } => (*remote, reason.as_str()),
    };
    progress.failed += 1;
    remote_imports::record_failure(db, site, query, remote, reason)
        .await
        .map_err(|e| e.to_string())?;
    Ok(false)
}

// Never fetch beyond --limit, even if every file in the batch is new.
fn batch_size(options: &Options, imported: u32) -> usize {
    let left = options.limit.unwrap_or(u32::MAX).saturating_sub(imported);
    usize::from(options.download_concurrency.clamp(1, 16)).min(left as usize)
}

pub(crate) enum Download {
    File(TempUpload),
    Existing(i64),
    Skipped(Outcome),
}

// Only downloads overlap. Keep database writes, links and checkpoints in ID order.
pub(crate) async fn download_batch(
    state: &AppState,
    remote: &Remote<'_>,
    site: &str,
    posts: &[RemotePost],
) -> Vec<Download> {
    join_all(posts.iter().map(|post| download(state, remote, site, post))).await
}

async fn download(
    state: &AppState,
    remote: &Remote<'_>,
    site: &str,
    post: &RemotePost,
) -> Download {
    let id = post.id;
    let db = state.db.primary();
    let failed = |reason: String| Download::Skipped(Outcome::Failed { remote: id, reason });
    // Already here: from an earlier run, or uploaded some other way.
    match remote_imports::local_post(db, site, id).await {
        Ok(Some(local)) => {
            return Download::Skipped(Outcome::Duplicate {
                remote: id,
                post: local,
            });
        }
        Ok(None) => {}
        Err(e) => return failed(e.to_string()),
    }
    let md5: Option<[u8; 16]> = post
        .md5
        .as_deref()
        .and_then(|m| hex::decode(m).ok())
        .and_then(|b| b.try_into().ok());
    if let Some(md5) = md5 {
        match media::post_with_md5(db, &md5).await {
            Ok(Some(local)) => {
                return Download::Existing(local);
            }
            Ok(None) => {}
            Err(e) => return failed(e.to_string()),
        }
    }
    let Some(file_url) = &post.file_url else {
        return Download::Skipped(Outcome::NoFile { remote: id });
    };
    let Ok(url) = url::Url::parse(file_url) else {
        return failed(format!("bad file URL {file_url}"));
    };
    let writer = match TempWriter::create(&state.work_dir).await {
        Ok(writer) => writer,
        Err(e) => return failed(e.to_string()),
    };
    let limit = crate::upload::max_link_bytes(state);
    // Space starts across the whole batch, releasing the gate before transfer.
    if !remote.options.download_delay.is_zero() {
        let _guard = remote.download_gate.lock().await;
        tokio::time::sleep(remote.options.download_delay).await;
    }
    match remote.fetcher.fetch(&url, writer, limit).await {
        Ok(file) => Download::File(file),
        Err(e) => failed(e.to_string()),
    }
}

pub(crate) async fn import_one(
    state: &AppState,
    remote: &Remote<'_>,
    current: &CurrentUser,
    site: &str,
    post: &RemotePost,
    file: Download,
) -> Outcome {
    let id = post.id;
    let failed = |reason: String| Outcome::Failed { remote: id, reason };
    let file = match file {
        Download::Skipped(outcome) => return outcome,
        Download::Existing(local) => {
            record(state, current, site, post, local).await;
            return Outcome::Duplicate {
                remote: id,
                post: local,
            };
        }
        Download::File(file) => file,
    };
    let tags = match crate::import::usable_tags(state, &post.tags).await {
        Ok((tags, _invalid)) => tags,
        Err(e) => return failed(e.to_string()),
    };
    let fields = UploadFields {
        url: String::new(),
        rating: Some(post.rating),
        tags,
        source: post.source.clone(),
        ..UploadFields::default()
    };
    let local = match ingest(state, current, &file, &fields, false).await {
        Ok(local) => local,
        Err(UploadError::Duplicate(local)) => {
            record(state, current, site, post, local).await;
            return Outcome::Duplicate {
                remote: id,
                post: local,
            };
        }
        Err(e) => return failed(e.to_string()),
    };
    record(state, current, site, post, local).await;
    if remote.options.notes
        && post.has_notes
        && remote.options.kind.has_notes_and_pools()
        && let Err(e) = import_notes(state, remote, current, site, post.id, local).await
    {
        tracing::warn!(remote = id, error = e, "notes not imported");
    }
    if remote.options.pools
        && remote.options.kind.has_notes_and_pools()
        && let Err(e) = import_pools(state, remote, current, site, post.id).await
    {
        tracing::warn!(remote = id, error = e, "pools not imported");
    }
    Outcome::Imported {
        remote: id,
        post: local,
    }
}

/// Remembers the local post, linking parents and children.
async fn record(
    state: &AppState,
    current: &CurrentUser,
    site: &str,
    post: &RemotePost,
    local: i64,
) {
    let updater = current.user.as_ref().map(|u| u.id);
    if let Err(error) = remote_imports::record(
        state.db.primary(),
        site,
        post.id,
        local,
        post.parent_id,
        updater,
    )
    .await
    {
        tracing::warn!(%error, remote = post.id, "could not record an imported post");
    }
}

async fn import_notes(
    state: &AppState,
    remote: &Remote<'_>,
    current: &CurrentUser,
    site: &str,
    remote_id: i64,
    local: i64,
) -> Result<(), String> {
    let db = state.db.primary();
    let body = remote.get(&remote::notes_url(site, remote_id)).await?;
    let asset = media::for_post(db, local)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("no file")?;
    let creator = current.user.as_ref().map(|u| u.id);
    for note in remote::parse_notes(&body)? {
        let note_box = NoteBox {
            x: note.x,
            y: note.y,
            width: note.width,
            height: note.height,
        };
        let Ok(note_box) = note_box.fit(asset.width, asset.height) else {
            continue;
        };
        let Some(text) = moekura_core::notes::clean_body(&note.body) else {
            continue;
        };
        notes::create(db, local, note_box, &text, creator)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Puts the post in the site's pools that have it, by name, creating
/// them as needed, in the other site's order.
async fn import_pools(
    state: &AppState,
    remote: &Remote<'_>,
    current: &CurrentUser,
    site: &str,
    remote_id: i64,
) -> Result<(), String> {
    let db = state.db.primary();
    let body = remote.get(&remote::pools_url(site, remote_id)).await?;
    let updater = current.user.as_ref().map(|u| u.id);
    for pool in remote::parse_pools(&body)? {
        let Ok(name) = PoolName::parse(&pool.name) else {
            continue;
        };
        // The other site's posts that are here, in its order.
        let mut ordered = Vec::new();
        for id in &pool.post_ids {
            if let Some(local) = remote_imports::local_post(db, site, *id)
                .await
                .map_err(|e| e.to_string())?
            {
                ordered.push(local);
            }
        }
        let category = Category::parse(&pool.category)
            .unwrap_or_default()
            .as_str()
            .to_owned();
        match pools::by_name(db, name.as_str())
            .await
            .map_err(|e| e.to_string())?
        {
            Some(existing) => {
                let mut contents = pools::contents(db, existing.id)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or("the pool vanished")?;
                // Posts added here some other way stay, after.
                let others: Vec<i64> = contents
                    .post_ids
                    .iter()
                    .copied()
                    .filter(|id| !ordered.contains(id))
                    .collect();
                contents.post_ids = ordered.into_iter().chain(others).collect();
                pools::save(db, existing.id, &contents, updater, None)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            None => {
                let contents = pools::Contents {
                    name: name.as_str().to_owned(),
                    description: pool.description.clone(),
                    category,
                    is_deleted: false,
                    post_ids: ordered,
                };
                pools::create(db, &contents, updater)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::Router;
    use axum::extract::Query;
    use axum::routing::get;
    use moekura_core::permissions::SystemRole;
    use serde_json::{Value, json};
    use sqlx::PgPool;

    use super::*;
    use crate::test_support::{fixture, session_for, test_state};

    fn project_options() -> Options {
        Options {
            kind: Kind::Danbooru,
            base: "https://danbooru.donmai.us".into(),
            tags: "project_moon".into(),
            credentials: Credentials::default(),
            delay: Duration::from_secs(1),
            download_delay: Duration::from_secs(1),
            download_concurrency: 1,
            limit: None,
            notes: false,
            pools: false,
            restart: false,
            retry_failed: false,
            allow_private: false,
        }
    }

    #[tokio::test]
    async fn shrinks_timed_out_windows_and_checkpoints_only_scanned_ids() {
        use axum::http::StatusCode;
        use std::collections::HashMap;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut options = project_options();
        options.base = format!("http://{}", listener.local_addr().unwrap());
        options.allow_private = true;
        options.delay = Duration::ZERO;
        let app = Router::new().route(
            "/posts.json",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                assert!(!q.contains_key("page"));
                let body = match q["tags"].as_str() {
                    "" => json!([{"id": 600000}]),
                    "project_moon id:1..500000 order:id_asc" => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"error":"ActiveRecord::QueryCanceled"})),
                        );
                    }
                    "project_moon id:1..250000 order:id_asc" => json!([]),
                    "project_moon id:250001..600000 order:id_asc" => {
                        json!([{"id":250001}, {"id":400000}])
                    }
                    "project_moon id:400001..600000 order:id_asc" => json!([]),
                    "project_moon id:400002..600000 order:id_asc" => json!([{"id":600001}]),
                    _ => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"error":"unrelated"})),
                        );
                    }
                };
                (StatusCode::OK, axum::Json(body))
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let remote = Remote::new(&options);
        assert!(matches!(
            remote.window(0).await.unwrap(),
            Scan::Continue(250000)
        ));
        let Scan::Posts(posts) = remote.window(250000).await.unwrap() else {
            panic!()
        };
        assert_eq!(
            posts.iter().map(|p| p.id).collect::<Vec<_>>(),
            [250001, 400000]
        );
        assert!(matches!(remote.window(400000).await.unwrap(), Scan::Posts(p) if p.is_empty()));
        assert!(remote.window(400001).await.is_err());
        assert!(remote.window(500000).await.is_err());
    }

    /// A tiny Danbooru with two posts to a page. Post 3 has a note, and
    /// posts 2 and 3 are a family and a pool.
    async fn fake_danbooru() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let post = move |id: i64, parent: Option<i64>| {
            json!({
                "id": id,
                "file_url": format!("{base}/files/{id}.png"),
                "rating": "g",
                "tag_string_general": "cat",
                "tag_string_artist": "someone",
                "source": "",
                "parent_id": parent,
                "last_noted_at": if id == 3 { json!("2026-01-01T00:00:00Z") } else { json!(null) },
            })
        };
        // The resumed import must start both transfers before either completes.
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let app = Router::new()
            .route(
                "/posts.json",
                get(move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let post = post.clone();
                    async move {
                        let after: i64 = q.get("page").and_then(|p| p.strip_prefix('a'))
                            .and_then(|p| p.parse().ok()).unwrap_or(0);
                        let mut all = [post(1, None), post(2, None), post(3, Some(2))];
                        if q.get("tags").is_none_or(|tags| !tags.contains("order:id_asc")) {
                            all.reverse();
                        }
                        let page: Vec<Value> = all
                            .into_iter()
                            .filter(|p| p["id"].as_i64().unwrap() > after)
                            .take(2)
                            .collect();
                        axum::Json(page)
                    }
                }),
            )
            .route(
                "/files/{name}",
                get(move |axum::extract::Path(name): axum::extract::Path<String>| {
                    let barrier = barrier.clone();
                    async move {
                        if name != "1.png" {
                            tokio::time::timeout(Duration::from_secs(5), barrier.wait()).await.unwrap();
                        }
                        let width = 20 + name.trim_end_matches(".png").parse::<u32>().unwrap() * 4;
                        fixture::png(width, 20)
                    }
                }),
            )
            .route(
                "/notes.json",
                get(|| async {
                    axum::Json(json!([{ "x": 1, "y": 1, "width": 5, "height": 5, "body": "Hi", "is_active": true }]))
                }),
            )
            .route(
                "/pools.json",
                get(|| async {
                    axum::Json(json!([{ "name": "Cats", "description": "", "category": "series", "post_ids": [2, 3] }]))
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    #[sqlx::test(migrator = "moekura_db::MIGRATOR")]
    async fn imports_resumes_and_links(pool: PgPool) {
        let addr = fake_danbooru().await;
        let state = test_state(&pool).await;
        session_for(&pool, "importer", SystemRole::Admin).await;
        let uploader = moekura_db::users::by_name(&pool, "importer")
            .await
            .unwrap()
            .unwrap();
        let options = Options {
            kind: Kind::Danbooru,
            base: format!("http://{addr}/"),
            tags: "cat".into(),
            credentials: Credentials::default(),
            delay: Duration::ZERO,
            download_delay: Duration::ZERO,
            download_concurrency: 2,
            limit: Some(1),
            notes: true,
            pools: true,
            restart: false,
            retry_failed: false,
            allow_private: true,
        };
        let mut seen = Vec::new();
        let first = run(&state, &uploader, &options, |o| seen.push(o.clone()))
            .await
            .unwrap();
        assert_eq!((first.imported, first.finished), (1, false));
        assert!(matches!(seen[0], Outcome::Imported { remote: 1, .. }));

        let options = Options {
            limit: None,
            ..options
        };
        let done = run(&state, &uploader, &options, |o| seen.push(o.clone()))
            .await
            .unwrap();
        assert_eq!(
            (done.imported, done.duplicates, done.finished),
            (3, 0, true)
        );
        assert!(matches!(
            seen[1..],
            [
                Outcome::Imported { remote: 2, .. },
                Outcome::Imported { remote: 3, .. }
            ]
        ));

        let site = format!("http://{addr}");
        let local = |remote: i64| {
            let pool = pool.clone();
            let site = site.clone();
            async move {
                moekura_db::remote_imports::local_post(&pool, &site, remote)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let (three, two) = (local(3).await, local(2).await);
        let post = moekura_db::posts::by_id(&pool, three)
            .await
            .unwrap()
            .unwrap();
        assert!(local(1).await < two && two < three);
        assert_eq!(post.parent_id, Some(two));
        assert_eq!(post.source, format!("http://{addr}/posts/3"));
        let artist = moekura_db::tags::by_name(&pool, "someone")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(artist.category_id, 1);
        assert_eq!(
            moekura_db::notes::for_post(&pool, three, false)
                .await
                .unwrap()
                .len(),
            1
        );
        let cats = moekura_db::pools::by_name(&pool, "Cats")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            moekura_db::pools::post_ids(&pool, cats.id).await.unwrap(),
            [two, three]
        );

        // Finished: nothing to do, unless started over.
        let again = run(&state, &uploader, &options, |_| {}).await.unwrap();
        assert_eq!(again.imported, 3);
        let over = run(
            &state,
            &uploader,
            &Options {
                restart: true,
                ..options
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!((over.imported, over.duplicates), (0, 3));
    }

    #[sqlx::test(migrator = "moekura_db::MIGRATOR")]
    async fn remembers_and_retries_failures(pool: PgPool) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // Post 2's file is broken until `fixed`; post 1 is gone by then.
        let fixed = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let file_fixed = fixed.clone();
        let app = Router::new()
            .route(
                "/posts.json",
                get({
                    let fixed = fixed.clone();
                    move |Query(q): Query<std::collections::HashMap<String, String>>| {
                        let (base, fixed) = (base.clone(), fixed.load(Ordering::SeqCst));
                        async move {
                            let post = |id: i64| {
                                json!({
                                    "id": id,
                                    "file_url": format!("{base}/files/{id}.png"),
                                    "rating": "g",
                                    "tag_string_general": "cat",
                                    "source": "",
                                })
                            };
                            let all = if fixed {
                                vec![post(2)]
                            } else {
                                vec![post(2), post(1)]
                            };
                            let page: Vec<Value> =
                                match q.get("tags").and_then(|t| t.strip_prefix("id:")) {
                                    Some(id) => all
                                        .into_iter()
                                        .filter(|p| {
                                            p["id"].as_i64().is_some_and(|i| i.to_string() == id)
                                        })
                                        .collect(),
                                    None if q.contains_key("page") => vec![],
                                    None => all,
                                };
                            axum::Json(page)
                        }
                    }
                }),
            )
            .route(
                "/files/{name}",
                get(
                    move |axum::extract::Path(name): axum::extract::Path<String>| {
                        let fixed = file_fixed.clone();
                        async move {
                            if name == "2.png" && !fixed.load(Ordering::SeqCst) {
                                return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                            }
                            Ok(fixture::png(if name == "2.png" { 30 } else { 40 }, 20))
                        }
                    },
                ),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = test_state(&pool).await;
        session_for(&pool, "importer", SystemRole::Admin).await;
        let uploader = moekura_db::users::by_name(&pool, "importer")
            .await
            .unwrap()
            .unwrap();
        let options = Options {
            kind: Kind::Danbooru,
            base: format!("http://{addr}"),
            tags: "cat".into(),
            credentials: Credentials::default(),
            delay: Duration::ZERO,
            download_delay: Duration::ZERO,
            download_concurrency: 2,
            limit: None,
            notes: false,
            pools: false,
            restart: false,
            retry_failed: false,
            allow_private: true,
        };
        let site = format!("http://{addr}");
        let failed = || {
            let (pool, site) = (pool.clone(), site.clone());
            async move {
                moekura_db::remote_imports::failures(&pool, Some(&site))
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|f| (f.remote_id, f.query))
                    .collect::<Vec<_>>()
            }
        };

        let done = run(&state, &uploader, &options, |_| {}).await.unwrap();
        assert_eq!((done.imported, done.failed), (1, 1));
        assert_eq!(failed().await, [(2, "cat".to_owned())]);

        // Fixed: post 2 comes in, and the search's progress is untouched.
        fixed.store(true, Ordering::SeqCst);
        let retry = Options {
            tags: String::new(),
            retry_failed: true,
            ..options.clone()
        };
        let mut seen = Vec::new();
        let retried = run(&state, &uploader, &retry, |o| seen.push(o.clone()))
            .await
            .unwrap();
        assert_eq!((retried.imported, retried.failed), (1, 0));
        assert!(matches!(seen[..], [Outcome::Imported { remote: 2, .. }]));
        assert!(failed().await.is_empty());
        let saved = moekura_db::remote_imports::state(&pool, &site, "cat")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((saved.imported, saved.failed), (1, 1));

        // A post the site no longer has stays failed, with why.
        moekura_db::remote_imports::record_failure(&pool, &site, "cat", 1, "timed out")
            .await
            .unwrap();
        let mut seen = Vec::new();
        run(&state, &uploader, &retry, |o| seen.push(o.clone()))
            .await
            .unwrap();
        assert_eq!(
            seen,
            [Outcome::Failed {
                remote: 1,
                reason: "the site no longer has it".into()
            }]
        );
        assert_eq!(failed().await, [(1, "cat".to_owned())]);
    }

    #[sqlx::test(migrator = "moekura_db::MIGRATOR")]
    async fn checks_pages_like_downloads(pool: PgPool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/empty/posts.json", get(|| async { axum::Json(json!([])) }))
            // Redirects to a link downloads refuse (it has a password).
            .route(
                "/sneaky/posts.json",
                get(move || async move {
                    axum::response::Redirect::temporary(&format!(
                        "http://user:secret@{addr}/empty/posts.json"
                    ))
                }),
            )
            .route(
                "/huge/posts.json",
                get(|| async { vec![b' '; MAX_PAGE_BYTES + 1] }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = test_state(&pool).await;
        session_for(&pool, "importer", SystemRole::Admin).await;
        let uploader = moekura_db::users::by_name(&pool, "importer")
            .await
            .unwrap()
            .unwrap();
        let options = |path: &str, allow_private: bool| Options {
            kind: Kind::Danbooru,
            base: format!("http://{addr}/{path}"),
            tags: String::new(),
            credentials: Credentials::default(),
            delay: Duration::ZERO,
            download_delay: Duration::ZERO,
            download_concurrency: 2,
            limit: None,
            notes: false,
            pools: false,
            restart: true,
            retry_failed: false,
            allow_private,
        };

        let done = run(&state, &uploader, &options("empty", true), |_| {})
            .await
            .unwrap();
        assert!(done.finished);
        let err = run(&state, &uploader, &options("empty", false), |_| {})
            .await
            .unwrap_err();
        assert!(err.contains("public internet"), "{err}");
        let err = run(&state, &uploader, &options("sneaky", true), |_| {})
            .await
            .unwrap_err();
        assert!(err.contains("redirect"), "{err}");
        assert!(err.contains("couldn't reach"), "{err}");
        let err = run(&state, &uploader, &options("huge", true), |_| {})
            .await
            .unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }
}
