//! Removes what tenants no longer keep: first the contents of messages, later the messages.
//!
//! Messages that are still to be sent are never touched. Rows are locked with `SKIP LOCKED` and a
//! batch waits for nobody who may wait for it, so several workers can do this at once: what one
//! skips is left for the next round.

use std::time::Duration;

use rustwa_core::Error;
use rustwa_storage::PgPool;
use rustwa_tenancy::retention::{self, Retention};
use rustwa_tenancy::{PlatformAccess, TenantContext, TenantTx, db_err, platform_tx, tenant_tx};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

const INTERVAL: Duration = Duration::from_secs(3600);
/// Rows of each kind per transaction.
const BATCH: i64 = 200;
/// Between batches, so that a large backlog does not keep the database busy.
const PAUSE: Duration = Duration::from_millis(50);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Removed {
    /// Messages that lost their contents.
    pub contents: usize,
    /// Conversations that lost the name of the contact.
    pub names: usize,
    pub messages: usize,
    pub conversations: usize,
    /// Rows of files that were deleted before. Housekeeping removes the files themselves.
    pub files: usize,
}

impl Removed {
    fn add(&mut self, other: Self) {
        self.contents += other.contents;
        self.names += other.names;
        self.messages += other.messages;
        self.conversations += other.conversations;
        self.files += other.files;
    }
}

/// Purge now and every hour, until `shutdown`.
pub async fn run(pool: PgPool, shutdown: CancellationToken) {
    let work = async {
        loop {
            match purge(&pool).await {
                Ok(removed) if removed == Removed::default() => {}
                Ok(removed) => info!(?removed, "old messages removed"),
                Err(e) => warn!(error = %e, "cannot remove old messages"),
            }
            sleep(INTERVAL).await;
        }
    };
    tokio::select! {
        () = shutdown.cancelled() => {}
        () = work => {}
    }
}

/// One round over all tenants. A tenant that fails does not stop the others.
pub async fn purge(pool: &PgPool) -> Result<Removed, Error> {
    let mut tx = platform_tx(pool, PlatformAccess::MessageRetention).await?;
    let tenants = retention::due(&mut tx).await?;
    tx.commit().await?;
    let mut removed = Removed::default();
    for ctx in tenants {
        match purge_tenant(pool, &ctx).await {
            Ok(of_tenant) => removed.add(of_tenant),
            Err(e) => warn!(error = %e, tenant_id = %ctx.tenant_id(),
                "cannot remove old messages of a tenant"),
        }
    }
    Ok(removed)
}

async fn purge_tenant(pool: &PgPool, ctx: &TenantContext) -> Result<Removed, Error> {
    let mut total = Removed::default();
    loop {
        let mut tx = tenant_tx(pool, ctx).await?;
        // Every time, because somebody may just have decided to keep more.
        let keep = retention::get(&mut tx).await?;
        if keep.deletion_starts_at.is_some() {
            return Ok(total);
        }
        let batch = Removed {
            contents: contents(&mut tx, keep).await?,
            names: names(&mut tx, keep).await?,
            messages: messages(&mut tx, keep).await?,
            conversations: conversations(&mut tx, keep).await?,
            files: files(&mut tx, keep).await?,
        };
        tx.commit().await?;
        if batch == Removed::default() {
            return Ok(total);
        }
        total.add(batch);
        sleep(PAUSE).await;
    }
}

async fn contents(tx: &mut TenantTx, keep: Retention) -> Result<usize, Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, media_id FROM messages
         WHERE tenant_id = $1 AND contents_removed_at IS NULL
           AND created_at < now() - make_interval(days => $2)
           AND status NOT IN ('QUEUED', 'PROCESSING')
         ORDER BY created_at LIMIT $3 FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant_id)
    .bind(keep.contents_days)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    if rows.is_empty() {
        return Ok(0);
    }
    let ids: Vec<Uuid> = rows.iter().map(|(id, _)| *id).collect();
    sqlx::query(
        "UPDATE messages
         SET payload = NULL, encrypted_payload = NULL, sender_name = NULL,
             encrypted_sender_name = NULL, media_id = NULL, contents_removed_at = now()
         WHERE tenant_id = $1 AND id = ANY($2)",
    )
    .bind(tenant_id)
    .bind(&ids)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    let media: Vec<Uuid> = rows.into_iter().filter_map(|(_, media)| media).collect();
    rustwa_media::files::review(tx, &media).await?;
    Ok(ids.len())
}

/// The name came with a message, and goes when that one loses its contents.
async fn names(tx: &mut TenantTx, keep: Retention) -> Result<usize, Error> {
    execute(
        tx,
        "UPDATE conversations SET display_name = NULL, encrypted_display_name = NULL,
                                  display_name_at = NULL
         WHERE tenant_id = $1 AND id IN (
             SELECT id FROM conversations
             WHERE tenant_id = $1
               AND COALESCE(display_name_at, created_at) < now() - make_interval(days => $2)
               AND (display_name IS NOT NULL OR encrypted_display_name IS NOT NULL)
             ORDER BY COALESCE(display_name_at, created_at) LIMIT $3 FOR UPDATE SKIP LOCKED)",
        keep.contents_days,
    )
    .await
}

/// Whether a message that is still to be sent refers to `m`. The provider needs its ID for that.
const NEEDED: &str = "EXISTS (SELECT 1 FROM messages q WHERE q.tenant_id = m.tenant_id
        AND q.reply_to_message_id = m.id AND q.status IN ('QUEUED', 'PROCESSING'))
    OR EXISTS (SELECT 1 FROM messages q WHERE q.tenant_id = m.tenant_id
        AND q.reaction_to_message_id = m.id AND q.status IN ('QUEUED', 'PROCESSING'))";

async fn messages(tx: &mut TenantTx, keep: Retention) -> Result<usize, Error> {
    let tenant_id = tx.tenant_id();
    // Never one that still has contents: those have a file that has to be reviewed first.
    let old: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT id FROM messages m
         WHERE tenant_id = $1 AND created_at < now() - make_interval(days => $2)
           AND contents_removed_at IS NOT NULL AND NOT ({NEEDED})
         ORDER BY created_at LIMIT $3 FOR UPDATE SKIP LOCKED"
    )))
    .bind(tenant_id)
    .bind(keep.metadata_days)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    if old.is_empty() {
        return Ok(0);
    }
    // A statement of its own: it has to see a reply that was queued just before the lock. While
    // the lock is held none can be, see `messages::external_id`.
    let done = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM messages m WHERE tenant_id = $1 AND id = ANY($2) AND NOT ({NEEDED})"
    )))
    .bind(tenant_id)
    .bind(&old)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(usize::try_from(done.rows_affected()).unwrap_or(usize::MAX))
}

async fn conversations(tx: &mut TenantTx, keep: Retention) -> Result<usize, Error> {
    let tenant_id = tx.tenant_id();
    let old: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM conversations c
         WHERE tenant_id = $1 AND last_message_at < now() - make_interval(days => $2)
           AND NOT EXISTS (SELECT 1 FROM messages m
                           WHERE m.tenant_id = c.tenant_id AND m.conversation_id = c.id)
         ORDER BY last_message_at LIMIT $3 FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant_id)
    .bind(keep.metadata_days)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    if old.is_empty() {
        return Ok(0);
    }
    // A statement of its own: it has to see a message that was stored just before the lock. While
    // the lock is held none can be added.
    let done = sqlx::query(
        "DELETE FROM conversations c WHERE tenant_id = $1 AND id = ANY($2)
           AND NOT EXISTS (SELECT 1 FROM messages m
                           WHERE m.tenant_id = c.tenant_id AND m.conversation_id = c.id)",
    )
    .bind(tenant_id)
    .bind(&old)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(usize::try_from(done.rows_affected()).unwrap_or(usize::MAX))
}

async fn files(tx: &mut TenantTx, keep: Retention) -> Result<usize, Error> {
    execute(
        tx,
        "DELETE FROM media_files WHERE tenant_id = $1 AND id IN (
             SELECT id FROM media_files f
             WHERE tenant_id = $1 AND status = 'DELETED'
               AND created_at < now() - make_interval(days => $2)
               AND NOT EXISTS (SELECT 1 FROM messages m
                               WHERE m.tenant_id = f.tenant_id AND m.media_id = f.id)
             ORDER BY created_at LIMIT $3 FOR UPDATE SKIP LOCKED)",
        keep.metadata_days,
    )
    .await
}

async fn execute(tx: &mut TenantTx, sql: &'static str, days: i32) -> Result<usize, Error> {
    let tenant_id = tx.tenant_id();
    let done = sqlx::query(sql)
        .bind(tenant_id)
        .bind(days)
        .bind(BATCH)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(usize::try_from(done.rows_affected()).unwrap_or(usize::MAX))
}
