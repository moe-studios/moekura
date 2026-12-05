//! Admin setup and background polling for searches on other boorus.

use std::time::Duration;

use axum::Router;
use axum::extract::{Form, Path};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum_extra::extract::CookieJar;
use minijinja::context;
use moekura_core::jobs::PollRemoteImport;
use moekura_core::permissions::Permission;
use moekura_core::remote::{self, Credentials, Kind};
use moekura_db::remote_imports::State;
use moekura_db::remote_searches::{self, NewSearch, Search};
use moekura_db::users::{self, UserStatus};
use serde::Deserialize;

use crate::AppState;
use crate::auth::CurrentUser;
use crate::error::AppError;
use crate::flash::{self, Flash};
use crate::pages::Page;
use crate::remote_import::{Options, Remote, advance, import_one, last_id, tally};

const PATH: &str = "/admin/remote-imports";
const REQUEST_DELAY: Duration = Duration::from_secs(1);
const FAILURE_DELAY: Duration = Duration::from_secs(300);
// Give other imports a turn and leave a checkpoint during long backfills.
const POSTS_PER_JOB: usize = 20;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(PATH, get(index).post(create))
        .route("/admin/remote-imports/{id}/{action}", post(action))
}

#[derive(Deserialize)]
#[serde(default)]
struct SearchForm {
    site: String,
    kind: String,
    query: String,
    interval_minutes: i32,
    mode: String,
    backfill: Option<String>,
    login: String,
    api_key: String,
    notes: Option<String>,
    pools: Option<String>,
}

impl Default for SearchForm {
    fn default() -> Self {
        Self {
            site: String::new(),
            kind: String::new(),
            query: String::new(),
            interval_minutes: 15,
            mode: "watch".into(),
            backfill: None,
            login: String::new(),
            api_key: String::new(),
            notes: None,
            pools: None,
        }
    }
}

impl SearchForm {
    fn options(&self, allow_private: bool) -> Result<(Options, Option<i32>), String> {
        let base = url::Url::parse(self.site.trim())
            .map_err(|_| "Enter the remote board's base URL.".to_owned())?;
        crate::fetch::check_url(&base, allow_private)?;
        if base.query().is_some() || base.fragment().is_some() {
            return Err("Enter the board's base URL and put its tags in the search field.".into());
        }
        let kind = if self.kind.is_empty() {
            base.host_str()
                .and_then(Kind::guess)
                .ok_or("Choose the API type for this board.")?
        } else {
            Kind::parse(&self.kind).ok_or("Choose a supported API type.")?
        };
        let interval = match self.mode.as_str() {
            "once" => None,
            "watch" if (1..=10080).contains(&self.interval_minutes) => Some(self.interval_minutes),
            "watch" => return Err("Enter a check interval between 1 and 10,080 minutes.".into()),
            _ => return Err("Choose a recurring search or a one-time import.".into()),
        };
        if self.query.trim().len() > 2000 {
            return Err("The search is too long.".into());
        }
        let notes = self.notes.is_some();
        let pools = self.pools.is_some();
        if (notes || pools) && !kind.has_notes_and_pools() {
            return Err("Notes and pools are supported for Danbooru-style boards.".into());
        }
        let credentials = Credentials {
            login: self.login.trim().to_owned(),
            api_key: self.api_key.trim().to_owned(),
        };
        if credentials.login.is_empty() != credentials.api_key.is_empty() {
            return Err("Enter both the remote login and API key, or leave both blank.".into());
        }
        Ok((
            Options {
                kind,
                base: base.as_str().trim_end_matches('/').to_owned(),
                tags: self.query.trim().to_owned(),
                credentials,
                delay: REQUEST_DELAY,
                limit: None,
                notes,
                pools,
                restart: false,
                retry_failed: false,
                allow_private,
            },
            interval,
        ))
    }
}

async fn render(
    page: &Page,
    form: &SearchForm,
    error: Option<String>,
) -> Result<Response, AppError> {
    let searches = remote_searches::list(page.state().db.primary()).await?;
    let date = |at| format!("{} {}", crate::dates::day(at), crate::dates::clock(at));
    Ok(page.render_with_status(
        if error.is_some() { StatusCode::UNPROCESSABLE_ENTITY } else { StatusCode::OK },
        "admin_remote_imports.html",
        context! {
            searches => searches.iter().map(|search| context! {
                id => search.id, site => search.site, query => search.query,
                uploader => search.uploader, interval => search.interval_minutes,
                enabled => search.enabled, finished => search.finished,
                imported => search.imported, duplicates => search.duplicates, failed => search.failed,
                last_check => search.last_checked_at.map(date),
                next_check => search.next_check_at.map(date), error => search.last_error,
            }).collect::<Vec<_>>(),
            kinds => Kind::ALL.map(Kind::as_str), can_create => page.current.can(Permission::Upload),
            form => context! {
                site => form.site, kind => form.kind, query => form.query, mode => form.mode,
                interval => form.interval_minutes, backfill => form.backfill.is_some(),
                login => form.login, notes => form.notes.is_some(), pools => form.pools.is_some(),
            },
            error,
        },
    ))
}

async fn index(page: Page) -> Result<Response, AppError> {
    page.current.require(Permission::ManageSettings)?;
    render(&page, &SearchForm::default(), None).await
}

async fn create(
    page: Page,
    jar: CookieJar,
    Form(form): Form<SearchForm>,
) -> Result<Response, AppError> {
    page.current.require(Permission::ManageSettings)?;
    page.current.require(Permission::Upload)?;
    let uploader = page.current.require_session()?;
    let state = page.state();
    let (options, interval) =
        match form.options(state.config.remote_imports.allow_private_addresses) {
            Ok(options) => options,
            Err(error) => return render(&page, &form, Some(error)).await,
        };
    let after = if interval.is_some() && form.backfill.is_none() {
        // Establish the starting ID at setup, even for a search with no matches.
        match tokio::time::timeout(Duration::from_secs(10), Remote::new(&options).latest_id()).await
        {
            Ok(Ok(id)) => id,
            Ok(Err(error)) => return render(&page, &form, Some(error)).await,
            Err(_) => {
                return render(
                    &page,
                    &form,
                    Some("The remote board took too long to respond.".into()),
                )
                .await;
            }
        }
    } else {
        0
    };
    remote_searches::create(
        state.db.primary(),
        &NewSearch {
            site: &options.base,
            kind: options.kind,
            query: &options.tags,
            credentials: &options.credentials,
            uploader_id: uploader.id,
            include_notes: options.notes,
            include_pools: options.pools,
            interval_minutes: interval,
            cursor: remote::start_after(options.kind, &options.tags, after),
        },
    )
    .await?;
    Ok(saved(jar))
}

async fn action(
    page: Page,
    jar: CookieJar,
    Path((id, action)): Path<(i64, String)>,
) -> Result<Response, AppError> {
    page.current.require(Permission::ManageSettings)?;
    page.current.require_session()?;
    let db = page.state().db.primary();
    match action.as_str() {
        "pause" => remote_searches::set_enabled(db, id, false).await?,
        "resume" => remote_searches::set_enabled(db, id, true).await?,
        "delete" => remote_searches::delete(db, id).await?,
        _ => return Err(AppError::NotFound),
    }
    Ok(saved(jar))
}

fn saved(jar: CookieJar) -> Response {
    (flash::set(jar, Flash::Saved), Redirect::to(PATH)).into_response()
}

async fn uploader(state: &AppState, search: &Search) -> Result<Option<CurrentUser>, sqlx::Error> {
    let db = state.db.primary();
    let Some(id) = search.uploader_id else {
        return Ok(None);
    };
    let Some(user) = users::by_id(db, id)
        .await?
        .filter(|user| user.status == UserStatus::Active)
    else {
        return Ok(None);
    };
    let ban = moekura_db::bans::for_user(db, id)
        .await?
        .into_iter()
        .find(|ban| ban.active)
        .map(|ban| moekura_db::bans::ActiveBan {
            reason: ban.reason,
            expires_at: ban.expires_at,
            restricts: ban.restricts,
        });
    let current = CurrentUser::for_user(user, ban, &state.site.get());
    Ok(current.can(Permission::Upload).then_some(current))
}

/// Processes one batch of a saved search. The queue runs one import batch
/// at a time across workers, and stale jobs become no-ops after a pause.
pub async fn poll(state: &AppState, job: PollRemoteImport) -> Result<(), String> {
    let db = state.db.primary();
    let Some(search) = remote_searches::for_job(db, &job)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let kind = Kind::parse(&search.kind).ok_or("Unknown remote board type")?;
    let mut cursor = search.cursor();
    let mut saved = cursor;
    let current = uploader(state, &search).await.map_err(|e| e.to_string())?;
    let options = Options {
        kind,
        base: search.site,
        tags: search.query,
        credentials: Credentials {
            login: search.login,
            api_key: search.api_key,
        },
        notes: search.include_notes,
        pools: search.include_pools,
        delay: REQUEST_DELAY,
        limit: None,
        restart: false,
        retry_failed: false,
        allow_private: state.config.remote_imports.allow_private_addresses,
    };
    let remote = Remote::new(&options);
    let page = match current {
        Some(current) => remote
            .oldest_page(cursor)
            .await
            .map(|posts| (current, posts)),
        None => Err("The uploader's account no longer has permission to upload.".into()),
    };
    let (delay, error) = match page {
        Err(error) => (Some(FAILURE_DELAY), Some(error)),
        Ok((_, posts)) if posts.is_empty() => {
            cursor = remote::start_after(kind, &options.tags, last_id(cursor));
            (
                search
                    .interval_minutes
                    .map(|minutes| Duration::from_secs(minutes as u64 * 60)),
                None,
            )
        }
        Ok((current, posts)) => {
            let remaining = &posts[posts.partition_point(|post| post.id <= last_id(cursor))..];
            for post in remaining.iter().take(POSTS_PER_JOB) {
                let outcome = import_one(state, &remote, &current, &options.base, post).await;
                let mut delta = State::default();
                tally(db, &options.base, &options.tags, &outcome, &mut delta).await?;
                cursor = advance(cursor, post.id, false);
                if !remote_searches::checkpoint(db, &job, saved, cursor, &delta)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    return Ok(());
                }
                saved = cursor;
            }
            if remaining.len() <= POSTS_PER_JOB {
                cursor = advance(cursor, last_id(cursor), true);
            }
            (Some(Duration::ZERO), None)
        }
    };
    remote_searches::reschedule(db, &job, saved, cursor, delay, error.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use axum::Json;
    use axum::extract::Query;
    use moekura_core::jobs::Job;
    use moekura_core::permissions::SystemRole;
    use moekura_db::{jobs, remote_imports};
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::test_support::{TestApp, fixture, session_for, test_config, test_state_with};

    #[sqlx::test(migrator = "moekura_db::MIGRATOR")]
    async fn watches_new_posts_and_can_backfill_from_the_admin(pool: PgPool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        let newest = Arc::new(AtomicI64::new(2));
        let remote = Router::new()
            .route(
                "/posts.json",
                get({
                    let (site, newest) = (site.clone(), newest.clone());
                    move |Query(query): Query<HashMap<String, String>>| {
                        let last = newest.load(Ordering::SeqCst);
                        let site = site.clone();
                        async move {
                            let tags = &query["tags"];
                            let after = query
                                .get("page")
                                .and_then(|page| page.strip_prefix('a'))
                                .and_then(|id| id.parse().ok())
                                .unwrap_or(0);
                            let mut ids = ((after + 1)..=last)
                                .filter(|id| !tags.contains("cat") || id % 2 == 1)
                                .collect::<Vec<_>>();
                            if tags.is_empty() {
                                ids.reverse();
                                ids.truncate(1);
                            } else {
                                assert!(tags.contains("order:id_asc"));
                                ids.truncate(1); // Force a separate request for every matching post.
                            }
                            Json(ids.into_iter().map(|id| json!({
                        "id": id, "file_url": format!("{site}/files/{id}"), "rating": "g",
                        "tag_string_general": "cat",
                    })).collect::<Vec<_>>())
                        }
                    }
                }),
            )
            .route(
                "/files/{id}",
                get(|Path(id): Path<u32>| async move { fixture::png(20 + id * 4, 20) }),
            );
        tokio::spawn(async move { axum::serve(listener, remote).await.unwrap() });

        let mut config = test_config();
        config.remote_imports.allow_private_addresses = true;
        let state = test_state_with(&pool, config).await;
        let admin = session_for(&pool, "importer", SystemRole::Admin).await;
        let member = session_for(&pool, "reader", SystemRole::Member).await;
        let app = TestApp::new(state.clone(), routes());
        let form = format!(
            "site={site}&kind=danbooru&query=cat&mode=watch&interval_minutes=15&login=remote&api_key=secret"
        );
        let submit = |form: String| {
            let app = &app;
            let admin = &admin;
            async move { app.post_form(PATH, Some(admin), &[], &form).await }
        };
        assert_eq!(
            app.get(PATH, Some(&member)).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.post_form(PATH, Some(&member), &[], &form).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(submit(form.clone()).await.location.as_deref(), Some(PATH));

        let work = || async {
            let job = jobs::claim(
                &pool,
                "tester",
                Duration::from_secs(60),
                &[PollRemoteImport::KIND],
            )
            .await
            .unwrap();
            if let Some(job) = job {
                poll(&state, serde_json::from_value(job.payload).unwrap())
                    .await
                    .unwrap();
                jobs::complete(&pool, job.id, "tester").await.unwrap();
                true
            } else {
                false
            }
        };
        let local = |id| remote_imports::local_post(&pool, &site, id);
        newest.store(5, Ordering::SeqCst);
        assert!(work().await); // 3, then 5, then an empty page.
        assert!(work().await);
        assert!(work().await);
        assert!(!work().await);
        assert_eq!(local(1).await.unwrap(), None);
        assert!(local(3).await.unwrap().unwrap() < local(5).await.unwrap().unwrap());
        assert_eq!(local(4).await.unwrap(), None);

        let rows = remote_searches::list(&pool).await.unwrap();
        assert_eq!((rows[0].imported, rows[0].finished), (2, false));
        assert!(rows[0].next_check_at.unwrap() > rows[0].last_checked_at.unwrap());
        let id = rows[0].id;
        let page = app.get(PATH, Some(&admin)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(page.body.contains("2 imported"));
        assert!(!page.body.contains("value=\"secret\""));

        app.post(&format!("{PATH}/{id}/pause"), Some(&admin), &[])
            .await;
        assert!(!remote_searches::list(&pool).await.unwrap()[0].enabled);
        newest.store(7, Ordering::SeqCst);
        app.post(&format!("{PATH}/{id}/resume"), Some(&admin), &[])
            .await;
        assert!(work().await);
        assert!(local(7).await.unwrap().is_some());
        assert!(work().await);
        assert_eq!(remote_searches::list(&pool).await.unwrap()[0].imported, 3);

        assert_eq!(
            submit(format!("{form}&backfill=on"))
                .await
                .location
                .as_deref(),
            Some(PATH)
        );
        assert!(work().await);
        assert!(local(1).await.unwrap().is_some());
        while work().await {}
        let rows = remote_searches::list(&pool).await.unwrap();
        assert_eq!((rows[0].imported, rows[0].duplicates), (1, 3));

        assert_eq!(
            submit(form.replace("mode=watch", "mode=once"))
                .await
                .location
                .as_deref(),
            Some(PATH)
        );
        while work().await {}
        assert!(remote_searches::list(&pool).await.unwrap()[0].finished);
    }
}
