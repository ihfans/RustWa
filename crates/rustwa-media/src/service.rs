use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustwa_core::{Error, ErrorCode, new_uuid};
use rustwa_crypto::{CIPHERTEXT_OVERHEAD, KeyManagementProvider, MacKey};
use rustwa_provider::{MediaKind, Redacted};
use rustwa_storage::PgPool;
use rustwa_storage::contents::{self, ContentKeys, PURPOSE_MEDIA};
use rustwa_tenancy::quota::{self, Quota};
use rustwa_tenancy::{PlatformAccess, TenantContext, content_tx, db_err, platform_tx, tenant_tx};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use crate::files::{FILE_NAME, MediaFile, OBJECT, Origin};
use crate::inspect::{self, Refusal};
use crate::store::{Format, Key, Store};
use crate::{LinkKey, Scanner, files};

const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(60);
/// Rows handled per round.
pub(crate) const BATCH: i64 = 200;
/// Objects in a row that cannot be deleted or encrypted before a round ends.
pub(crate) const MAX_FAILURES: u32 = 3;

/// A file on its way in.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub data: Redacted<Arc<[u8]>>,
    pub origin: Origin,
    /// What the sender says it is. An upload must be honest; a contact need not be.
    pub declared_type: Option<String>,
    pub file_name: Option<Redacted<String>>,
    /// Keep this kind when the contents allow it: a sticker is an image to everybody else.
    pub kind: Option<MediaKind>,
}

/// Why a file was not stored.
#[derive(Debug)]
pub enum Rejected {
    Empty,
    TooLarge,
    UnsupportedType,
    /// The contents are something else than the sender says.
    TypeMismatch,
    TooManyPixels,
    Malware,
    QuotaExceeded(Error),
    /// Not the fault of the file.
    Unavailable(Error),
}

impl Rejected {
    /// Stable name, safe to show.
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Empty | Self::UnsupportedType | Self::TypeMismatch | Self::TooManyPixels => {
                "unsupported_type"
            }
            Self::TooLarge => "too_large",
            Self::Malware => "malware",
            Self::QuotaExceeded(_) => "quota_exceeded",
            Self::Unavailable(_) => "not_stored",
        }
    }
}

impl From<Rejected> for Error {
    fn from(rejected: Rejected) -> Self {
        let unsupported = |reason| {
            Error::new(ErrorCode::UnsupportedMediaType).with_details(json!({ "reason": reason }))
        };
        let invalid = |reason| Error::validation(json!({ "file": reason }));
        match rejected {
            Rejected::Empty => invalid("empty"),
            Rejected::TooManyPixels => invalid("too_many_pixels"),
            Rejected::Malware => invalid("malware"),
            Rejected::TooLarge => ErrorCode::PayloadTooLarge.into(),
            Rejected::UnsupportedType => unsupported("unsupported_type"),
            Rejected::TypeMismatch => unsupported("type_mismatch"),
            Rejected::QuotaExceeded(err) => err,
            Rejected::Unavailable(err) => err,
        }
    }
}

impl From<Error> for Rejected {
    fn from(err: Error) -> Self {
        if err.code() == ErrorCode::QuotaExceeded {
            Self::QuotaExceeded(err)
        } else {
            Self::Unavailable(err)
        }
    }
}

/// Say that it may work later. The cause goes to the log here, because the answer hides it.
fn out_of_service(what: &str, err: &Error) -> Rejected {
    warn!(error = %err, "{what} is not available");
    Rejected::Unavailable(ErrorCode::ServiceUnavailable.into())
}

/// Encrypting or decrypting a large file takes long enough to hold up other tasks.
pub(crate) async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(Error::internal)?
}

/// Whoever encrypts an old file holds this until its row says so. `false` when somebody else does.
pub(crate) async fn try_encryption_lock(
    conn: &mut sqlx::PgConnection,
    media_id: Uuid,
) -> Result<bool, Error> {
    sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('rustwa:media_encryption:' || $1, 0))",
    )
    .bind(media_id.to_string())
    .fetch_one(conn)
    .await
    .map_err(db_err)
}

pub struct MediaService {
    pub(crate) pool: PgPool,
    pub(crate) store: Store,
    kms: Option<Arc<dyn KeyManagementProvider>>,
    scanner: Option<Scanner>,
    max_bytes: usize,
    link_key: Option<LinkKey>,
    /// Where encrypting the old files of a tenant goes on after it had to stop.
    pub(crate) resume: Mutex<HashMap<Uuid, Uuid>>,
}

impl MediaService {
    /// Files are always encrypted. Without `kms` none can be stored or read.
    pub fn new(
        pool: PgPool,
        store: Store,
        scanner: Option<Scanner>,
        max_bytes: usize,
        kms: Option<Arc<dyn KeyManagementProvider>>,
    ) -> Self {
        Self {
            pool,
            store,
            kms,
            scanner,
            max_bytes,
            link_key: None,
            resume: Mutex::default(),
        }
    }

    /// Without a key there are no links.
    #[must_use]
    pub fn with_link_key(mut self, key: MacKey) -> Self {
        self.link_key = Some(LinkKey::new(key));
        self
    }

    pub fn link_key(&self) -> Option<&LinkKey> {
        self.link_key.as_ref()
    }

    pub(crate) fn keys(&self) -> ContentKeys<'_> {
        ContentKeys::new(self.kms.as_deref())
    }

    pub(crate) fn has_master_key(&self) -> bool {
        self.kms.is_some()
    }

    /// Largest file that is accepted.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Check a file and store it. If the caller drops this future, housekeeping removes what is
    /// left.
    pub async fn save(&self, ctx: &TenantContext, file: Incoming) -> Result<MediaFile, Rejected> {
        let data = file.data.into_inner();
        if data.is_empty() {
            return Err(Rejected::Empty);
        }
        if data.len() > self.max_bytes {
            return Err(Rejected::TooLarge);
        }
        let mut found = inspect::detect(&data).map_err(|refusal| match refusal {
            Refusal::UnsupportedType => Rejected::UnsupportedType,
            Refusal::TooManyPixels => Rejected::TooManyPixels,
        })?;
        match inspect::reconcile(found, file.declared_type.as_deref()) {
            Some(better) => found = better,
            None if file.origin == Origin::Upload => return Err(Rejected::TypeMismatch),
            None => {}
        }
        match file.kind {
            Some(MediaKind::Sticker) if found.mime_type == "image/webp" => {
                found.kind = MediaKind::Sticker;
            }
            Some(MediaKind::Document) => found.kind = MediaKind::Document,
            _ => {}
        }
        if let Some(scanner) = &self.scanner {
            let clean = scanner
                .is_clean(&data)
                .await
                .map_err(|e| out_of_service("malware scanner", &e))?;
            if !clean {
                warn!(tenant_id = %ctx.tenant_id(), origin = file.origin.as_str(),
                    "malware found in a media file; refused");
                return Err(Rejected::Malware);
            }
        }

        let size = i64::try_from(data.len()).map_err(|_| Rejected::TooLarge)?;
        let name = file
            .file_name
            .and_then(|n| inspect::clean_name(&n, found.mime_type));
        let key = Key {
            tenant_id: ctx.tenant_id(),
            media_id: new_uuid(),
            encrypted: true,
        };
        let mut keys = self.keys();
        let mut tx = content_tx(&self.pool, ctx, &mut keys, PURPOSE_MEDIA).await?;
        let (tenant_id, id) = (key.tenant_id, key.media_id);
        let name = match name {
            Some(name) => Some(
                keys.seal(&mut tx, tenant_id, &FILE_NAME, id, name.as_bytes())
                    .await?,
            ),
            None => None,
        };
        let data_key = keys.active(&mut tx, tenant_id, PURPOSE_MEDIA).await?;
        tx.commit().await?;
        let sealed: Arc<[u8]> = off_thread(move || {
            contents::seal_with(&data_key, tenant_id, &OBJECT, id, &data).map(Into::into)
        })
        .await?;
        let side = |f: fn((u32, u32)) -> u32| found.size.and_then(|s| i32::try_from(f(s)).ok());
        let mut tx = tenant_tx(&self.pool, ctx).await?;
        quota::enforce_amount(&mut tx, ctx, Quota::MaxMediaBytes, size).await?;
        sqlx::query(
            "INSERT INTO media_files (id, tenant_id, origin, kind, mime_type, size_bytes, width,
                                      height, encrypted_file_name, sha256, object_format)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(key.media_id)
        .bind(key.tenant_id)
        .bind(file.origin.as_str())
        .bind(found.kind.as_str())
        .bind(found.mime_type)
        .bind(size)
        .bind(side(|s| s.0))
        .bind(side(|s| s.1))
        .bind(name)
        .bind(Sha256::digest(&sealed).as_slice())
        .bind(Format::Encrypted.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await?;

        let stored = self.store.put(key, sealed).await;
        let status = if stored.is_ok() { "READY" } else { "DELETING" };
        let mut tx = tenant_tx(&self.pool, ctx).await?;
        let updated = sqlx::query(
            "UPDATE media_files
             SET status = $3, updated_at = now(),
                 encrypted_file_name = CASE WHEN $3 = 'READY' THEN encrypted_file_name END
             WHERE tenant_id = $1 AND id = $2 AND status = 'PENDING'",
        )
        .bind(key.tenant_id)
        .bind(key.media_id)
        .bind(status)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if let Err(e) = stored {
            tx.commit().await?;
            return Err(out_of_service("media storage", &e));
        }
        if updated.rows_affected() != 1 {
            return Err(Error::internal("media file vanished while it was written").into());
        }
        let file = files::get(&mut tx, &mut keys, key.media_id).await?;
        tx.commit().await?;
        Ok(file)
    }

    /// Contents of a file, checked against what was stored. `None` when they are gone.
    pub async fn read(
        &self,
        ctx: &TenantContext,
        file: &MediaFile,
    ) -> Result<Option<Vec<u8>>, Error> {
        if !file.available {
            return Ok(None);
        }
        if file.stored.format != Format::Plain && !self.has_master_key() {
            return Err(contents::missing_master_key());
        }
        let size = usize::try_from(file.size_bytes).map_err(Error::internal)?;
        let tenant_id = ctx.tenant_id();
        let key = |encrypted| Key {
            tenant_id,
            media_id: file.id,
            encrypted,
        };
        if file.stored.format == Format::Plain
            && let Some(data) = self.store.get(key(false), size).await?
        {
            if Sha256::digest(&data).as_slice() != file.stored.sha256 {
                return Err(contents::damaged(&OBJECT, file.id));
            }
            return Ok(Some(data));
        }
        // A plain file that is not there was encrypted since `file` was read.
        let limit = size + CIPHERTEXT_OVERHEAD;
        let Some(sealed) = self.store.get(key(true), limit).await? else {
            return Ok(None);
        };
        let mut tx = tenant_tx(&self.pool, ctx).await?;
        let data_key = self
            .keys()
            .key_for(&mut tx, &OBJECT, file.id, &sealed)
            .await?;
        tx.commit().await?;
        let id = file.id;
        let mut data =
            off_thread(move || contents::open_with(&data_key, tenant_id, &OBJECT, id, &sealed))
                .await?;
        Ok(Some(std::mem::take(&mut *data)))
    }

    /// Remove files that nobody uses, until `shutdown`. Several workers may do this.
    pub async fn housekeeping(self: Arc<Self>, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = sleep(HOUSEKEEPING_INTERVAL) => {}
            }
            match self.tidy().await {
                Ok(0) => {}
                Ok(removed) => info!(removed, "media files removed"),
                Err(e) => warn!(error = %e, "cannot tidy media files"),
            }
        }
    }

    async fn not_being_encrypted(&self, media_id: Uuid) -> Result<bool, Error> {
        let mut tx = platform_tx(&self.pool, PlatformAccess::MediaHousekeeping).await?;
        let free = try_encryption_lock(&mut tx, media_id).await?;
        tx.commit().await?;
        Ok(free)
    }

    async fn delete_objects(
        &self,
        tenant_id: Uuid,
        media_id: Uuid,
        format: Format,
    ) -> Result<(), Error> {
        // Unless it says that only one object exists, both may.
        let both: &[bool] = match format {
            Format::Encrypted => &[true],
            Format::Plain | Format::Replaced => &[false, true],
        };
        for &encrypted in both {
            let key = Key {
                tenant_id,
                media_id,
                encrypted,
            };
            self.store.delete(key).await?;
        }
        Ok(())
    }

    /// One round of housekeeping. Returns how many objects were removed.
    pub async fn tidy(&self) -> Result<usize, Error> {
        let mut tx = platform_tx(&self.pool, PlatformAccess::MediaHousekeeping).await?;
        // Writing takes seconds. After an hour nobody is doing it any more.
        sqlx::query(
            "UPDATE media_files SET status = 'DELETING', file_name = NULL,
                                    encrypted_file_name = NULL, updated_at = now()
             WHERE status = 'PENDING' AND created_at < now() - interval '1 hour'",
        )
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let mut old: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media_files
             WHERE status = 'READY' AND kept_at IS NULL AND created_at < now() - interval '1 day'
             ORDER BY created_at LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        // Messages lose their contents and are deleted, so files that were in use are looked at
        // again. Most of them earlier than this, see `files::review`.
        let kept: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM media_files
             WHERE status = 'READY' AND kept_at < now() - interval '7 days'
             ORDER BY kept_at LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        old.extend(kept);
        if !old.is_empty() {
            // After the lock, so that it sees every message that was attached before.
            sqlx::query(
                "UPDATE media_files f
                 SET status = CASE WHEN u.used THEN 'READY' ELSE 'DELETING' END,
                     file_name = CASE WHEN u.used THEN file_name END,
                     encrypted_file_name = CASE WHEN u.used THEN encrypted_file_name END,
                     kept_at = CASE WHEN u.used THEN now() END, updated_at = now()
                 FROM (SELECT i.id, EXISTS (SELECT 1 FROM messages m
                                            WHERE m.tenant_id = i.tenant_id AND m.media_id = i.id)
                              AS used
                       FROM media_files i WHERE i.id = ANY($1)) u
                 WHERE f.id = u.id",
            )
            .bind(&old)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await?;

        let mut tx = platform_tx(&self.pool, PlatformAccess::MediaHousekeeping).await?;
        let gone: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT tenant_id, id, object_format FROM media_files WHERE status = 'DELETING'
             ORDER BY updated_at LIMIT $1",
        )
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await?;
        let mut removed = Vec::new();
        let mut failed = Vec::new();
        let mut failure = None;
        let mut in_a_row = 0;
        for (tenant_id, media_id, format) in gone {
            let format = Format::parse(&format)?;
            // A worker that is encrypting the file would write an object that nobody knows. It
            // starts with no file that is being deleted, so seeing the lock free once is enough.
            if format != Format::Encrypted && !self.not_being_encrypted(media_id).await? {
                failed.push(media_id);
                continue;
            }
            match self.delete_objects(tenant_id, media_id, format).await {
                Ok(()) => {
                    in_a_row = 0;
                    removed.push(media_id);
                }
                Err(e) => {
                    failure = Some(e);
                    failed.push(media_id);
                    in_a_row += 1;
                    // Most likely the storage is down, and the others would fail as well.
                    if in_a_row == MAX_FAILURES {
                        break;
                    }
                }
            }
        }
        if !removed.is_empty() || !failed.is_empty() {
            let mut tx = platform_tx(&self.pool, PlatformAccess::MediaHousekeeping).await?;
            // One that failed goes to the end of the queue, so that it does not stop the others.
            sqlx::query(
                "UPDATE media_files
                 SET status = CASE WHEN id = ANY($1) THEN 'DELETED' ELSE status END,
                     updated_at = now()
                 WHERE (id = ANY($1) OR id = ANY($2)) AND status = 'DELETING'",
            )
            .bind(&removed)
            .bind(&failed)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            tx.commit().await?;
        }
        failure.map_or(Ok(removed.len()), Err)
    }
}
