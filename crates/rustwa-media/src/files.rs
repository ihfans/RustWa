//! Rows of `media_files`.

use rustwa_core::{Error, ErrorCode};
use rustwa_provider::{MediaKind, Redacted};
use rustwa_storage::contents::{self, ContentField, ContentKeys, PURPOSE_MEDIA};
use rustwa_tenancy::{TenantTx, db_err};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::conflict;
use crate::store::Format;

pub(crate) const FILE_NAME: ContentField = ContentField {
    purpose: PURPOSE_MEDIA,
    table: "media_files",
    column: "encrypted_file_name",
};
/// The object of a file. Not a column, but bound to the row in the same way.
pub(crate) const OBJECT: ContentField = ContentField {
    purpose: PURPOSE_MEDIA,
    table: "media_files",
    column: "object",
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Upload,
    /// Received from a contact.
    Inbound,
}

impl Origin {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::Inbound => "inbound",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaFile {
    pub id: Uuid,
    pub kind: MediaKind,
    pub mime_type: String,
    pub size_bytes: i64,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub file_name: Option<Redacted<String>>,
    /// There is a name, but it cannot be decrypted.
    pub name_unreadable: bool,
    pub stored: Stored,
    /// The contents can be read. `false` once the file was deleted.
    pub available: bool,
    pub created_at: OffsetDateTime,
}

/// How the object of a file is stored. Only for this crate.
#[derive(Debug, Clone)]
pub struct Stored {
    pub(crate) sha256: Vec<u8>,
    pub(crate) format: Format,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            sha256: Vec::new(),
            format: Format::Encrypted,
        }
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    kind: String,
    mime_type: String,
    size_bytes: i64,
    width: Option<i32>,
    height: Option<i32>,
    file_name: Option<String>,
    encrypted_file_name: Option<Vec<u8>>,
    sha256: Vec<u8>,
    object_format: String,
    status: String,
    created_at: OffsetDateTime,
}

impl Row {
    async fn open(self, tx: &mut TenantTx, keys: &mut ContentKeys<'_>) -> Result<MediaFile, Error> {
        let row = self;
        let (file_name, name_unreadable) = match row.encrypted_file_name {
            Some(sealed) => {
                let tenant_id = tx.tenant_id();
                let name = keys.open(tx, tenant_id, &FILE_NAME, row.id, &sealed).await;
                contents::readable(name.and_then(|name| {
                    let name = std::str::from_utf8(&name);
                    let name = name.map_err(|_| contents::damaged(&FILE_NAME, row.id))?;
                    Ok(Some(name.to_owned()))
                }))?
            }
            None => (row.file_name, false),
        };
        Ok(MediaFile {
            id: row.id,
            kind: MediaKind::from_name(&row.kind)
                .ok_or_else(|| Error::internal("unknown media kind in database"))?,
            mime_type: row.mime_type,
            size_bytes: row.size_bytes,
            width: row.width,
            height: row.height,
            file_name: file_name.map(Redacted::new),
            name_unreadable,
            stored: Stored {
                sha256: row.sha256,
                format: Format::parse(&row.object_format)?,
            },
            available: row.status == "READY",
            created_at: row.created_at,
        })
    }
}

const COLUMNS: &str =
    "id, kind, mime_type, size_bytes, width, height, file_name, encrypted_file_name,
     sha256, object_format, status, created_at";

/// Those of the given files that exist, also deleted ones, in no particular order.
pub async fn get_many(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    ids: &[Uuid],
) -> Result<Vec<MediaFile>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let tenant_id = tx.tenant_id();
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM media_files
         WHERE tenant_id = $1 AND id = ANY($2) AND status <> 'PENDING'"
    )))
    .bind(tenant_id)
    .bind(ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    let mut files = Vec::with_capacity(rows.len());
    for row in rows {
        files.push(row.open(tx, keys).await?);
    }
    Ok(files)
}

pub async fn get(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    id: Uuid,
) -> Result<MediaFile, Error> {
    let found = get_many(tx, keys, &[id]).await?.pop();
    Ok(found.ok_or(ErrorCode::NotFound)?)
}

/// A file that can be read. It stays that way until the transaction ends, so a message can be
/// attached to it. `None` when it is missing or deleted.
pub async fn attach(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    id: Uuid,
) -> Result<Option<MediaFile>, Error> {
    let tenant_id = tx.tenant_id();
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM media_files
         WHERE tenant_id = $1 AND id = $2 AND status = 'READY' FOR SHARE"
    )))
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    match row {
        Some(row) => Ok(Some(row.open(tx, keys).await?)),
        None => Ok(None),
    }
}

/// Some messages do not use these files any more. Housekeeping looks at them again soon, and
/// deletes those that no other message uses.
///
/// It skips files that somebody has locked, instead of waiting while it holds locks itself: whoever
/// queues several files locks them in any order. Housekeeping finds the skipped ones later.
pub async fn review(tx: &mut TenantTx, ids: &[Uuid]) -> Result<(), Error> {
    if ids.is_empty() {
        return Ok(());
    }
    let tenant_id = tx.tenant_id();
    sqlx::query(
        "UPDATE media_files SET kept_at = NULL
         WHERE tenant_id = $1 AND id IN (
             SELECT id FROM media_files WHERE tenant_id = $1 AND id = ANY($2)
             FOR UPDATE SKIP LOCKED)",
    )
    .bind(tenant_id)
    .bind(ids)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Delete a file. Messages keep saying what it was, without its name. The object is removed soon
/// after.
pub async fn delete(tx: &mut TenantTx, id: Uuid) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM media_files
         WHERE tenant_id = $1 AND id = $2 AND status = 'READY' FOR UPDATE",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    .ok_or(ErrorCode::NotFound)?;
    // A statement of its own: it has to see the message that the lock may have waited for.
    let in_use: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM messages
                        WHERE tenant_id = $1 AND media_id = $2
                          AND status IN ('QUEUED', 'PROCESSING'))",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    if in_use {
        return Err(conflict("in_use"));
    }
    sqlx::query(
        "UPDATE media_files SET status = 'DELETING', file_name = NULL, encrypted_file_name = NULL,
                                updated_at = now()
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}
