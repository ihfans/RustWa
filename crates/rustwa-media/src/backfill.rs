//! Encrypts files from before files were encrypted.

use std::collections::HashMap;
use std::sync::{Arc, MutexGuard, PoisonError};

use rustwa_core::Error;
use rustwa_storage::contents::{self, PURPOSE_MEDIA};
use rustwa_tenancy::{TenantContext, content_tx, db_err, tenant_tx};
use sha2::{Digest, Sha256};
use tracing::{error, warn};
use uuid::Uuid;

use crate::MediaService;
use crate::files::{FILE_NAME, OBJECT};
use crate::service::{MAX_FAILURES, off_thread, try_encryption_lock};
use crate::store::{Format, Key};

#[derive(sqlx::FromRow)]
struct Old {
    id: Uuid,
    file_name: Option<String>,
    size_bytes: i64,
    sha256: Vec<u8>,
    object_format: String,
}

impl MediaService {
    /// Encrypt the old files of a tenant and remove their plain objects. Returns how many files
    /// were finished, and how many failed. It can stop at any point and be repeated, also on
    /// several workers at once.
    ///
    /// A file that fails does not stop the others. After several in a row the storage is probably
    /// down; the next round goes on behind them, so that they never keep the others from it.
    pub async fn encrypt_old(&self, ctx: &TenantContext) -> Result<(usize, usize), Error> {
        let tenant_id = ctx.tenant_id();
        let (mut done, mut failed, mut in_a_row) = (0, 0, 0);
        let mut after = self.places().remove(&tenant_id).unwrap_or_default();
        while let Some(id) = self.next_plain(ctx, after).await? {
            after = id;
            match self.encrypt_file(ctx, id).await {
                Ok(finished) => {
                    in_a_row = 0;
                    done += usize::from(finished);
                }
                Err(e) => {
                    warn!(error = %e, %tenant_id, media_id = %id, "cannot encrypt a media file");
                    failed += 1;
                    in_a_row += 1;
                    if in_a_row == MAX_FAILURES {
                        self.places().insert(tenant_id, after);
                        break;
                    }
                }
            }
        }
        Ok((done, failed))
    }

    fn places(&self) -> MutexGuard<'_, HashMap<Uuid, Uuid>> {
        self.resume.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The first old file after `after`.
    async fn next_plain(&self, ctx: &TenantContext, after: Uuid) -> Result<Option<Uuid>, Error> {
        let mut tx = tenant_tx(&self.pool, ctx).await?;
        let id = sqlx::query_scalar(
            "SELECT id FROM media_files
             WHERE tenant_id = $1 AND id > $2 AND status = 'READY'
               AND (file_name IS NOT NULL OR object_format <> 'ENCRYPTED')
             ORDER BY id LIMIT 1",
        )
        .bind(ctx.tenant_id())
        .bind(after)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await?;
        Ok(id)
    }

    /// Whether the file is encrypted now. `false` when it needs nothing, or cannot be encrypted.
    async fn encrypt_file(&self, ctx: &TenantContext, id: Uuid) -> Result<bool, Error> {
        let tenant_id = ctx.tenant_id();
        let mut keys = self.keys();
        let mut tx = content_tx(&self.pool, ctx, &mut keys, PURPOSE_MEDIA).await?;
        // Not a lock on the row: messages that use the file would wait for the object storage.
        if !try_encryption_lock(&mut tx, id).await? {
            return Ok(false);
        }
        // Again, because another worker may have finished it before the lock was free.
        let row: Option<Old> = sqlx::query_as(
            "SELECT id, file_name, size_bytes, sha256, object_format FROM media_files
             WHERE tenant_id = $1 AND id = $2 AND status = 'READY'",
        )
        .bind(tenant_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            return Ok(false);
        };
        let key = |encrypted| Key {
            tenant_id,
            media_id: row.id,
            encrypted,
        };
        let mut format = Format::parse(&row.object_format)?;
        if format == Format::Plain || row.file_name.is_some() {
            let name = match &row.file_name {
                Some(name) => Some(
                    keys.seal(&mut tx, tenant_id, &FILE_NAME, id, name.as_bytes())
                        .await?,
                ),
                None => None,
            };
            let mut hash = row.sha256;
            let mut stored = false;
            if format == Format::Plain {
                let size = usize::try_from(row.size_bytes).map_err(Error::internal)?;
                if let Some(data) = self.store.get(key(false), size).await? {
                    if Sha256::digest(&data).as_slice() != hash {
                        error!(%tenant_id, media_id = %id,
                            "a media file is damaged and stays unencrypted; delete it");
                        return Ok(false);
                    }
                    let data_key = keys.active(&mut tx, tenant_id, PURPOSE_MEDIA).await?;
                    let sealed: Arc<[u8]> = off_thread(move || {
                        contents::seal_with(&data_key, tenant_id, &OBJECT, id, &data)
                            .map(Into::into)
                    })
                    .await?;
                    hash = Sha256::digest(&sealed).to_vec();
                    self.store.put(key(true), sealed).await?;
                    stored = true;
                }
                // Without an object the file was lost before, and reading it keeps saying so.
                format = Format::Replaced;
            }
            let updated = sqlx::query(
                "UPDATE media_files
                 SET file_name = NULL,
                     encrypted_file_name = COALESCE($3, encrypted_file_name),
                     sha256 = $4, object_format = $5
                 WHERE tenant_id = $1 AND id = $2 AND status = 'READY'",
            )
            .bind(tenant_id)
            .bind(id)
            .bind(name)
            .bind(hash)
            .bind(format.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            if updated.rows_affected() == 0 {
                // Deleted meanwhile, and perhaps housekeeping was here before the new object.
                if stored {
                    self.store.delete(key(true)).await?;
                }
                return Ok(false);
            }
        }
        tx.commit().await?;

        if format == Format::Replaced {
            self.store.delete(key(false)).await?;
            let mut tx = tenant_tx(&self.pool, ctx).await?;
            sqlx::query(
                "UPDATE media_files SET object_format = 'ENCRYPTED'
                 WHERE tenant_id = $1 AND id = $2 AND object_format = 'REPLACED'",
            )
            .bind(tenant_id)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            tx.commit().await?;
        }
        Ok(true)
    }
}
