//! Web-managed imports and the checkpoints for their background jobs.

use std::time::Duration;

use moekura_core::jobs::PollRemoteImport;
use moekura_core::remote::{Credentials, Cursor, Kind};
use sqlx::{PgExecutor, PgPool};
use time::OffsetDateTime;

use crate::jobs;
use crate::remote_imports::{State, cursor_text, parse_cursor};

pub struct NewSearch<'a> {
    pub site: &'a str,
    pub kind: Kind,
    pub query: &'a str,
    pub credentials: &'a Credentials,
    pub uploader_id: i64,
    pub include_notes: bool,
    pub include_pools: bool,
    pub api_delay_ms: i32,
    pub download_delay_ms: i32,
    pub download_concurrency: i32,
    pub interval_minutes: Option<i32>,
    pub cursor: Cursor,
}

pub async fn create(db: &PgPool, search: &NewSearch<'_>) -> sqlx::Result<i64> {
    let mut tx = db.begin().await?;
    let id = sqlx::query_scalar(
        "INSERT INTO remote_searches
            (site, kind, query, login, api_key, uploader_id, include_notes, include_pools,
             interval_minutes, cursor, api_delay_ms, download_delay_ms, download_concurrency)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING id",
    )
    .bind(search.site)
    .bind(search.kind.as_str())
    .bind(search.query)
    .bind(&search.credentials.login)
    .bind(&search.credentials.api_key)
    .bind(search.uploader_id)
    .bind(search.include_notes)
    .bind(search.include_pools)
    .bind(search.interval_minutes)
    .bind(cursor_text(search.cursor))
    .bind(search.api_delay_ms)
    .bind(search.download_delay_ms)
    .bind(search.download_concurrency)
    .fetch_one(&mut *tx)
    .await?;
    jobs::enqueue(&mut tx, &PollRemoteImport { id, generation: 0 }).await?;
    tx.commit().await?;
    Ok(id)
}

#[derive(sqlx::FromRow)]
pub struct Summary {
    pub id: i64,
    pub site: String,
    pub query: String,
    pub uploader: Option<String>,
    pub api_delay_ms: i32,
    pub download_delay_ms: i32,
    pub download_concurrency: i32,
    pub interval_minutes: Option<i32>,
    pub enabled: bool,
    pub finished: bool,
    pub imported: i64,
    pub duplicates: i64,
    pub failed: i64,
    pub last_checked_at: Option<OffsetDateTime>,
    pub next_check_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
}

pub async fn list(db: impl PgExecutor<'_>) -> sqlx::Result<Vec<Summary>> {
    sqlx::query_as(
        "SELECT r.id, r.site, r.query, u.name AS uploader, r.interval_minutes, r.enabled,
                r.finished, r.imported, r.duplicates, r.failed, r.last_checked_at,
                r.next_check_at, r.last_error, r.api_delay_ms, r.download_delay_ms, r.download_concurrency
         FROM remote_searches r LEFT JOIN users u ON u.id = r.uploader_id
         ORDER BY r.id DESC",
    )
    .fetch_all(db)
    .await
}

#[derive(sqlx::FromRow)]
pub struct Search {
    pub site: String,
    pub kind: String,
    pub query: String,
    pub login: String,
    pub api_key: String,
    pub uploader_id: Option<i64>,
    pub include_notes: bool,
    pub include_pools: bool,
    pub api_delay_ms: i32,
    pub download_delay_ms: i32,
    pub download_concurrency: i32,
    pub interval_minutes: Option<i32>,
    cursor: String,
}

impl Search {
    pub fn cursor(&self) -> Cursor {
        parse_cursor(&self.cursor)
    }
}

pub async fn for_job(
    db: impl PgExecutor<'_>,
    job: &PollRemoteImport,
) -> sqlx::Result<Option<Search>> {
    sqlx::query_as(
        "SELECT site, kind, query, login, api_key, uploader_id, include_notes, include_pools,
                interval_minutes, cursor, api_delay_ms, download_delay_ms, download_concurrency
         FROM remote_searches WHERE id = $1 AND generation = $2 AND enabled AND NOT finished",
    )
    .bind(job.id)
    .bind(job.generation)
    .fetch_optional(db)
    .await
}

/// Saves progress if this job still owns the search at the expected cursor.
pub async fn checkpoint(
    db: impl PgExecutor<'_>,
    job: &PollRemoteImport,
    previous: Cursor,
    cursor: Cursor,
    delta: &State,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE remote_searches SET cursor = $3, imported = imported + $4::integer,
                duplicates = duplicates + $5::integer, failed = failed + $6::integer
         WHERE id = $1 AND generation = $2 AND cursor = $7",
    )
    .bind(job.id)
    .bind(job.generation)
    .bind(cursor_text(cursor))
    .bind(delta.imported)
    .bind(delta.duplicates)
    .bind(delta.failed)
    .bind(cursor_text(previous))
    .execute(db)
    .await?
    .rows_affected()
        != 0)
}

/// Records the check and atomically schedules the next batch or poll. An
/// absent delay finishes the search. A replay of this job cannot schedule twice.
pub async fn reschedule(
    db: &PgPool,
    job: &PollRemoteImport,
    previous: Cursor,
    cursor: Cursor,
    delay: Option<Duration>,
    error: Option<&str>,
) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let generation = sqlx::query_scalar(
        "UPDATE remote_searches SET cursor = $3, generation = generation + 1,
                last_checked_at = now(), next_check_at = now() + make_interval(secs => $4),
                last_error = $5, finished = $4::double precision IS NULL
         WHERE id = $1 AND generation = $2 AND cursor = $6 RETURNING generation",
    )
    .bind(job.id)
    .bind(job.generation)
    .bind(cursor_text(cursor))
    .bind(delay.map(|delay| delay.as_secs_f64()))
    .bind(error)
    .bind(cursor_text(previous))
    .fetch_optional(&mut *tx)
    .await?;
    if let (Some(generation), Some(delay)) = (generation, delay) {
        jobs::enqueue_at(
            &mut tx,
            &PollRemoteImport {
                id: job.id,
                generation,
            },
            delay,
        )
        .await?;
    }
    tx.commit().await
}

pub async fn set_enabled(db: &PgPool, id: i64, enabled: bool) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let generation = sqlx::query_scalar(
        "UPDATE remote_searches SET enabled = $2, generation = generation + 1,
                next_check_at = CASE WHEN $2 THEN now() END
         WHERE id = $1 AND enabled <> $2 AND NOT finished RETURNING generation",
    )
    .bind(id)
    .bind(enabled)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(generation) = generation.filter(|_| enabled) {
        jobs::enqueue(&mut tx, &PollRemoteImport { id, generation }).await?;
    }
    tx.commit().await
}

pub async fn delete(db: impl PgExecutor<'_>, id: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM remote_searches WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Applies to the next batch without invalidating the current checkpoint.
pub async fn set_downloads(
    db: &PgPool,
    id: i64,
    api_delay_ms: i32,
    download_delay_ms: i32,
    download_concurrency: i32,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE remote_searches SET api_delay_ms = $2, download_delay_ms = $3,
        download_concurrency = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(api_delay_ms)
    .bind(download_delay_ms)
    .bind(download_concurrency)
    .execute(db)
    .await?;
    Ok(())
}
