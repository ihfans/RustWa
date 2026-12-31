//! Encrypts contents from before contents were encrypted, in batches, while everything runs.
//!
//! It works on whatever is still plaintext, so it can stop at any point and go on later, also on
//! several workers at once.

use std::sync::Arc;
use std::time::Duration;

use rustwa_core::Error;
use rustwa_crypto::KeyManagementProvider;
use rustwa_media::MediaService;
use rustwa_storage::PgPool;
use rustwa_storage::contents::{ContentField, ContentKeys, PURPOSE_MESSAGES};
use rustwa_tenancy::{PlatformAccess, TenantContext, TenantTx, content_tx, db_err, platform_tx};
use serde_json::Value;
use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::{Connection, Postgres};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{DISPLAY_NAME, PAYLOAD, REQUEST_HASH, RESPONSE, SENDER_NAME};

/// Rows per transaction.
const BATCH: i64 = 100;
const RETRY: Duration = Duration::from_secs(60);
/// An older version that still runs during an upgrade can leave a few more.
const RECHECK: Duration = Duration::from_secs(3600);

/// Encrypt old contents until `shutdown`.
pub async fn run(
    pool: PgPool,
    kms: Arc<dyn KeyManagementProvider>,
    media: Arc<MediaService>,
    shutdown: CancellationToken,
) {
    let mut retry = RETRY;
    loop {
        let round = tokio::select! {
            () = shutdown.cancelled() => return,
            round = encrypt_old(&pool, &*kms, &media) => round,
        };
        let pause = match round {
            Ok(Progress { done: 0, failed: 0 }) => RECHECK,
            Ok(progress) => {
                info!(
                    encrypted = progress.done,
                    failed = progress.failed,
                    "older contents encrypted"
                );
                // What fails for good is tried less and less often.
                retry = if progress.done > 0 {
                    RETRY
                } else {
                    (retry * 2).min(RECHECK)
                };
                retry
            }
            Err(e) => {
                warn!(error = %e, "cannot encrypt older contents; trying again");
                RETRY
            }
        };
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = sleep(pause) => {}
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Rows and files.
    pub done: usize,
    /// Rows and files that could not be encrypted, and tenants that failed as a whole.
    pub failed: usize,
}

/// One round over all tenants. A tenant that fails does not stop the others.
pub async fn encrypt_old(
    pool: &PgPool,
    kms: &dyn KeyManagementProvider,
    media: &MediaService,
) -> Result<Progress, Error> {
    let mut tx = platform_tx(pool, PlatformAccess::ContentEncryption).await?;
    let tenants = TenantContext::for_plaintext_contents(&mut tx).await?;
    tx.commit().await?;
    let mut progress = Progress::default();
    for ctx in tenants {
        let rows = encrypt_rows(pool, kms, &ctx).await;
        let files = media.encrypt_old(&ctx).await;
        for result in [rows, files] {
            match result {
                Ok((done, failed)) => {
                    progress.done += done;
                    progress.failed += failed;
                }
                Err(e) => {
                    progress.failed += 1;
                    warn!(error = %e, tenant_id = %ctx.tenant_id(),
                        "cannot encrypt older contents of a tenant");
                }
            }
        }
    }
    Ok(progress)
}

/// What was encrypted in one table, and where to go on.
#[derive(Default)]
struct Table {
    after: Uuid,
    finished: bool,
    done: usize,
    failed: usize,
}

impl Table {
    /// Note the rows that a batch looked at. `ids` are in order.
    fn batch(&mut self, ids: impl DoubleEndedIterator<Item = Uuid>) {
        match ids.last() {
            Some(last) => self.after = last,
            None => self.finished = true,
        }
    }

    /// Store the encrypted form of a row. One that the database refuses keeps its plaintext and
    /// does not stop the others.
    async fn store(
        &mut self,
        tx: &mut TenantTx,
        id: Uuid,
        update: Query<'_, Postgres, PgArguments>,
    ) -> Result<(), Error> {
        let mut savepoint = tx.begin().await.map_err(db_err)?;
        match update.execute(&mut *savepoint).await {
            Ok(_) => {
                savepoint.commit().await.map_err(db_err)?;
                self.done += 1;
            }
            Err(sqlx::Error::Database(e)) if e.is_check_violation() => {
                savepoint.rollback().await.map_err(db_err)?;
                // The message of the database could quote the row.
                error!(%id, constraint = e.constraint(), "an older row cannot be encrypted");
                self.failed += 1;
            }
            Err(e) => return Err(db_err(e)),
        }
        Ok(())
    }
}

async fn encrypt_rows(
    pool: &PgPool,
    kms: &dyn KeyManagementProvider,
    ctx: &TenantContext,
) -> Result<(usize, usize), Error> {
    let mut tables: [Table; 3] = Default::default();
    while tables.iter().any(|t| !t.finished) {
        let mut keys = ContentKeys::new(Some(kms));
        let mut tx = content_tx(pool, ctx, &mut keys, PURPOSE_MESSAGES).await?;
        let [of_messages, of_conversations, of_keys] = &mut tables;
        messages(&mut tx, &mut keys, of_messages).await?;
        conversations(&mut tx, &mut keys, of_conversations).await?;
        idempotency_keys(&mut tx, &mut keys, of_keys).await?;
        tx.commit().await?;
    }
    let sum = |f: fn(&Table) -> usize| tables.iter().map(f).sum();
    Ok((sum(|t| t.done), sum(|t| t.failed)))
}

async fn seal(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    field: &ContentField,
    id: Uuid,
    plain: Option<impl AsRef<[u8]>>,
) -> Result<Option<Vec<u8>>, Error> {
    let tenant_id = tx.tenant_id();
    match plain {
        Some(plain) => Ok(Some(
            keys.seal(tx, tenant_id, field, id, plain.as_ref()).await?,
        )),
        None => Ok(None),
    }
}

fn to_bytes(json: Option<Value>) -> Result<Option<Vec<u8>>, Error> {
    json.map(|v| serde_json::to_vec(&v).map_err(Error::internal))
        .transpose()
}

async fn messages(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    table: &mut Table,
) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<(Uuid, Option<Value>, Option<String>)> = sqlx::query_as(
        "SELECT id, payload, sender_name FROM messages
         WHERE tenant_id = $1 AND (payload IS NOT NULL OR sender_name IS NOT NULL) AND id > $3
         ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant_id)
    .bind(BATCH)
    .bind(table.after)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    table.batch(rows.iter().map(|row| row.0));
    for (id, payload, name) in rows {
        let payload = seal(tx, keys, &PAYLOAD, id, to_bytes(payload)?).await?;
        let name = seal(tx, keys, &SENDER_NAME, id, name).await?;
        let update = sqlx::query(
            "UPDATE messages
             SET payload = NULL, encrypted_payload = COALESCE($3, encrypted_payload),
                 sender_name = NULL, encrypted_sender_name = COALESCE($4, encrypted_sender_name)
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id)
        .bind(id)
        .bind(payload)
        .bind(name);
        table.store(tx, id, update).await?;
    }
    Ok(())
}

async fn conversations(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    table: &mut Table,
) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<(Uuid, Option<String>)> = sqlx::query_as(
        "SELECT id, display_name FROM conversations
         WHERE tenant_id = $1 AND display_name IS NOT NULL AND id > $3
         ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant_id)
    .bind(BATCH)
    .bind(table.after)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    table.batch(rows.iter().map(|row| row.0));
    for (id, name) in rows {
        let name = seal(tx, keys, &DISPLAY_NAME, id, name).await?;
        let update = sqlx::query(
            "UPDATE conversations SET display_name = NULL, encrypted_display_name = $3
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id)
        .bind(id)
        .bind(name);
        table.store(tx, id, update).await?;
    }
    Ok(())
}

async fn idempotency_keys(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    table: &mut Table,
) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<(Uuid, Option<Vec<u8>>, Option<Value>)> = sqlx::query_as(
        "SELECT id, request_hash, response FROM idempotency_keys
         WHERE tenant_id = $1 AND (request_hash IS NOT NULL OR response IS NOT NULL) AND id > $3
         ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED",
    )
    .bind(tenant_id)
    .bind(BATCH)
    .bind(table.after)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    table.batch(rows.iter().map(|row| row.0));
    for (id, hash, response) in rows {
        let hash = seal(tx, keys, &REQUEST_HASH, id, hash).await?;
        let response = seal(tx, keys, &RESPONSE, id, to_bytes(response)?).await?;
        let update = sqlx::query(
            "UPDATE idempotency_keys
             SET request_hash = NULL,
                 encrypted_request_hash = COALESCE($3, encrypted_request_hash),
                 response = NULL, encrypted_response = COALESCE($4, encrypted_response)
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id)
        .bind(id)
        .bind(hash)
        .bind(response);
        table.store(tx, id, update).await?;
    }
    Ok(())
}
