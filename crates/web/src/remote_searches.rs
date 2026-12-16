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
use moekura_db::remote_searches::{self, NewSearch};
use moekura_db::users::{self, User, UserStatus};
use serde::Deserialize;

use crate::AppState;
use crate::auth::CurrentUser;
use crate::error::AppError;
use crate::flash::{self, Flash};
use crate::pages::Page;
use crate::remote_import::{
    Options, Remote, Scan, advance, download_batch, import_one, last_id, tally,
};

const PATH: &str = "/admin/remote-imports";
const FAILURE_DELAY: Duration = Duration::from_secs(300);
// Give other imports a turn and leave a checkpoint during long backfills.
const POSTS_PER_JOB: usize = 20;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route(PATH, get(index).post(create))
        .route("/admin/remote-imports/{id}/downloads", post(downloads))
        .route("/admin/remote-imports/{id}/{action}", post(action))
}

#[derive(Deserialize)]
#[serde(default)]
struct SearchForm {
    site: String,
    kind: String,
    query: String,
    uploader: String,
    api_delay_ms: i32,
    download_delay_ms: i32,
    download_concurrency: i32,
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
            uploader: String::new(),
            api_delay_ms: 1000,
            download_delay_ms: 1000,
            download_concurrency: 1,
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
    fn valid_downloads(&self) -> bool {
        (0..=60000).contains(&self.api_delay_ms)
            && (0..=60000).contains(&self.download_delay_ms)
            && (1..=16).contains(&self.download_concurrency)
    }

    fn options(&self, allow_private: bool) -> Result<(Options, Option<i32>), String> {
        if !self.valid_downloads() {
            return Err(
                "Enter delays from 0 to 60,000 ms and 1 to 16 simultaneous downloads.".into(),
            );
        }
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
                delay: Duration::from_millis(self.api_delay_ms as u64),
                download_delay: Duration::from_millis(self.download_delay_ms as u64),
                download_concurrency: self.download_concurrency as u8,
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
                api_delay_ms => search.api_delay_ms, download_delay_ms => search.download_delay_ms,
                download_concurrency => search.download_concurrency,
                enabled => search.enabled, finished => search.finished,
                imported => search.imported, duplicates => search.duplicates, failed => search.failed,
                last_check => search.last_checked_at.map(date),
                next_check => search.next_check_at.map(date), error => search.last_error,
            }).collect::<Vec<_>>(),
            kinds => Kind::ALL.map(Kind::as_str), can_create => page.current.can(Permission::Upload),
            can_choose_uploader => page.current.can(Permission::ManageUsers),
            form => context! {
                site => form.site, kind => form.kind, query => form.query, mode => form.mode,
                api_delay_ms => form.api_delay_ms, download_delay_ms => form.download_delay_ms,
                download_concurrency => form.download_concurrency,
                uploader => form.uploader,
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
    let actor = page.current.require_session()?;
    let state = page.state();
    let (options, interval) =
        match form.options(state.config.remote_imports.allow_private_addresses) {
            Ok(options) => options,
            Err(error) => return render(&page, &form, Some(error)).await,
        };
    let uploader_id = match form.uploader.trim() {
        "" => actor.id,
        name => {
            page.current.require(Permission::ManageUsers)?;
            let Some(user) = users::by_name(state.db.primary(), name).await? else {
                return render(
                    &page,
                    &form,
                    Some("No local account has that username.".into()),
                )
                .await;
            };
            if actor.id != user.id
                && !crate::ranks::outranks(&state.site.get(), &page.current, &user)
            {
                return render(
                    &page,
                    &form,
                    Some("Choose your own account or an account ranked below you.".into()),
                )
                .await;
            }
            let id = user.id;
            if upload_user(state, user).await?.is_none() {
                return render(
                    &page,
                    &form,
                    Some("Choose an active account with permission to upload.".into()),
                )
                .await;
            }
            id
        }
    };
    let after = if interval.is_some() && form.backfill.is_none() {
        // Establish the starting ID at setup, even for a search with no matches.
        match tokio::time::timeout(
            Duration::from_secs(10) + options.delay,
            Remote::new(&options).latest_id(),
        )
        .await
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
            uploader_id,
            include_notes: options.notes,
            include_pools: options.pools,
            api_delay_ms: form.api_delay_ms,
            download_delay_ms: form.download_delay_ms,
            download_concurrency: form.download_concurrency,
            interval_minutes: interval,
            cursor: remote::start_after(options.kind, &options.tags, after),
        },
    )
    .await?;
    Ok(saved(jar))
}

async fn downloads(
    page: Page,
    jar: CookieJar,
    Path(id): Path<i64>,
    Form(form): Form<SearchForm>,
) -> Result<Response, AppError> {
    page.current.require(Permission::ManageSettings)?;
    page.current.require_session()?;
    if !form.valid_downloads() {
        return Ok(StatusCode::UNPROCESSABLE_ENTITY.into_response());
    }
    remote_searches::set_downloads(
        page.state().db.primary(),
        id,
        form.api_delay_ms,
        form.download_delay_ms,
        form.download_concurrency,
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

async fn upload_user(state: &AppState, user: User) -> Result<Option<CurrentUser>, sqlx::Error> {
    if user.status != UserStatus::Active {
        return Ok(None);
    }
    let ban = moekura_db::bans::for_user(state.db.primary(), user.id)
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
    let current = async {
        if let Some(id) = search.uploader_id
            && let Some(user) = users::by_id(db, id).await?
        {
            return upload_user(state, user).await;
        }
        Ok(None)
    }
    .await
    .map_err(|e| e.to_string())?;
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
        delay: Duration::from_millis(search.api_delay_ms as u64),
        download_delay: Duration::from_millis(search.download_delay_ms as u64),
        download_concurrency: search.download_concurrency as u8,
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
        Ok((_, Scan::Continue(end))) => {
            cursor = remote::Cursor::After(end);
            (Some(Duration::ZERO), None)
        }
        Ok((_, Scan::Posts(posts))) if posts.is_empty() => {
            cursor = remote::start_after(kind, &options.tags, last_id(cursor));
            (
                search
                    .interval_minutes
                    .map(|minutes| Duration::from_secs(minutes as u64 * 60)),
                None,
            )
        }
        Ok((current, Scan::Posts(posts))) => {
            let remaining = &posts[posts.partition_point(|post| post.id <= last_id(cursor))..];
            for batch in remaining[..remaining.len().min(POSTS_PER_JOB)]
                .chunks(options.download_concurrency.into())
            {
                let files = download_batch(state, &remote, &options.base, batch).await;
                for (post, file) in batch.iter().zip(files) {
                    let outcome =
                        import_one(state, &remote, &current, &options.base, post, file).await;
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
        session_for(&pool, "peer", SystemRole::Admin).await;
        session_for(&pool, "inactive", SystemRole::Member).await;
        let inactive = users::by_name(&pool, "inactive").await.unwrap().unwrap();
        users::set_status(&pool, inactive.id, UserStatus::Deactivated)
            .await
            .unwrap();
        let reader = users::by_name(&pool, "reader").await.unwrap().unwrap();
        let app = TestApp::new(state.clone(), routes());
        let form = format!(
            "site={site}&kind=danbooru&query=cat&mode=watch&interval_minutes=15&api_delay_ms=0&download_delay_ms=5&download_concurrency=3&login=remote&api_key=secret"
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
        for (name, error) in [
            ("missing", "No local account"),
            ("peer", "an account ranked below you"),
            ("inactive", "an active account with permission to upload"),
        ] {
            let response = submit(format!("{form}&uploader={name}")).await;
            assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(response.body.contains(error));
        }
        assert_eq!(
            submit(format!("{form}&uploader=Reader"))
                .await
                .location
                .as_deref(),
            Some(PATH)
        );

        let search = &remote_searches::list(&pool).await.unwrap()[0];
        assert_eq!(
            (
                search.api_delay_ms,
                search.download_delay_ms,
                search.download_concurrency
            ),
            (0, 5, 3)
        );
        let edit = format!("{PATH}/{}/downloads", search.id);
        for invalid in [
            "download_concurrency=0",
            "download_concurrency=17",
            "download_delay_ms=-1",
            "api_delay_ms=60001",
        ] {
            assert_eq!(
                app.post_form(&edit, Some(&admin), &[], invalid)
                    .await
                    .status,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        assert_eq!(
            app.post_form(
                &edit,
                Some(&admin),
                &[],
                "api_delay_ms=1&download_delay_ms=0&download_concurrency=4"
            )
            .await
            .location
            .as_deref(),
            Some(PATH)
        );
        let updated = &remote_searches::list(&pool).await.unwrap()[0];
        assert_eq!(
            (
                updated.api_delay_ms,
                updated.download_delay_ms,
                updated.download_concurrency
            ),
            (1, 0, 4)
        );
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
        let first = moekura_db::posts::by_id(&pool, local(3).await.unwrap().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.uploader_id, Some(reader.id));
        assert_eq!(local(4).await.unwrap(), None);

        let rows = remote_searches::list(&pool).await.unwrap();
        assert_eq!(rows[0].uploader.as_deref(), Some("reader"));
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
        assert_eq!(rows[0].uploader.as_deref(), Some("importer"));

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
