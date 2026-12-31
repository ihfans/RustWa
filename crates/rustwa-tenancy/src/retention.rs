//! How long a tenant keeps messages.

use std::ops::RangeInclusive;

use rustwa_core::Error;
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Permission, PlatformTx, TenantContext, TenantTx, db_err, members};

pub const DEFAULT_CONTENTS_DAYS: i32 = 90;
pub const DEFAULT_METADATA_DAYS: i32 = 730;
/// At least a day, because the answers for idempotency keys hold contents that long.
pub const DAYS: RangeInclusive<i32> = 1..=3650;

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Retention {
    /// Contents of messages, names of contacts, and files.
    pub contents_days: i32,
    /// The messages themselves: numbers, status, and times. Never shorter than the contents.
    pub metadata_days: i32,
    /// Nothing is removed before this. `None` once it has passed, and for tenants that never had
    /// to wait.
    pub deletion_starts_at: Option<OffsetDateTime>,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            contents_days: DEFAULT_CONTENTS_DAYS,
            metadata_days: DEFAULT_METADATA_DAYS,
            deletion_starts_at: None,
        }
    }
}

/// Fields to change; `None` keeps the current value.
#[derive(Debug, Clone, Copy, Default)]
pub struct RetentionChanges {
    pub contents_days: Option<i32>,
    pub metadata_days: Option<i32>,
}

pub async fn get(tx: &mut TenantTx) -> Result<Retention, Error> {
    let tenant_id = tx.tenant_id();
    let row = sqlx::query_as(
        "SELECT contents_days, metadata_days,
                CASE WHEN deletion_starts_at > now() THEN deletion_starts_at END
                    AS deletion_starts_at
         FROM retention_settings WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(row.unwrap_or_default())
}

/// Apply `changes`. Returns the settings before and after.
pub async fn update(
    tx: &mut TenantTx,
    actor: Uuid,
    changes: &RetentionChanges,
) -> Result<(Retention, Retention), Error> {
    members::require(tx, actor, Permission::SecurityManage).await?;
    for (field, days) in [
        ("contents_days", changes.contents_days),
        ("metadata_days", changes.metadata_days),
    ] {
        if days.is_some_and(|d| !DAYS.contains(&d)) {
            return Err(Error::validation(json!({ field: "invalid" })));
        }
    }
    let tenant_id = tx.tenant_id();
    sqlx::query(
        "INSERT INTO retention_settings (tenant_id, contents_days, metadata_days)
         VALUES ($1, $2, $3) ON CONFLICT (tenant_id) DO NOTHING",
    )
    .bind(tenant_id)
    .bind(DEFAULT_CONTENTS_DAYS)
    .bind(DEFAULT_METADATA_DAYS)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    sqlx::query("SELECT 1 FROM retention_settings WHERE tenant_id = $1 FOR UPDATE")
        .bind(tenant_id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    let before = get(tx).await?;
    let after = Retention {
        contents_days: changes.contents_days.unwrap_or(before.contents_days),
        metadata_days: changes.metadata_days.unwrap_or(before.metadata_days),
        deletion_starts_at: before.deletion_starts_at,
    };
    if after.contents_days > after.metadata_days {
        return Err(Error::validation(
            json!({ "contents_days": "longer_than_metadata" }),
        ));
    }
    sqlx::query(
        "UPDATE retention_settings
         SET contents_days = $2, metadata_days = $3, updated_at = now() WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .bind(after.contents_days)
    .bind(after.metadata_days)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok((before, after))
}

/// Tenants that have something older than they keep, for the worker that removes it.
pub async fn due(tx: &mut PlatformTx) -> Result<Vec<TenantContext>, Error> {
    let tenants: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t.id FROM tenants t LEFT JOIN retention_settings s ON s.tenant_id = t.id
         CROSS JOIN LATERAL (
             SELECT now() - make_interval(days => COALESCE(s.contents_days, $1)) AS contents,
                    now() - make_interval(days => COALESCE(s.metadata_days, $2)) AS metadata
         ) before
         WHERE (s.deletion_starts_at IS NULL OR s.deletion_starts_at <= now()) AND (
               EXISTS (SELECT 1 FROM messages m WHERE m.tenant_id = t.id
                         AND m.contents_removed_at IS NULL AND m.created_at < before.contents
                         AND m.status NOT IN ('QUEUED', 'PROCESSING'))
            OR EXISTS (SELECT 1 FROM conversations c WHERE c.tenant_id = t.id
                         AND (c.display_name IS NOT NULL OR c.encrypted_display_name IS NOT NULL)
                         AND COALESCE(c.display_name_at, c.created_at) < before.contents)
            OR EXISTS (SELECT 1 FROM messages m WHERE m.tenant_id = t.id
                         AND m.created_at < before.metadata
                         AND m.status NOT IN ('QUEUED', 'PROCESSING'))
            OR EXISTS (SELECT 1 FROM conversations c WHERE c.tenant_id = t.id
                         AND c.last_message_at < before.metadata
                         AND NOT EXISTS (SELECT 1 FROM messages m
                                         WHERE m.tenant_id = c.tenant_id
                                           AND m.conversation_id = c.id))
            OR EXISTS (SELECT 1 FROM media_files f WHERE f.tenant_id = t.id
                         AND f.status = 'DELETED' AND f.created_at < before.metadata
                         AND NOT EXISTS (SELECT 1 FROM messages m
                                         WHERE m.tenant_id = f.tenant_id AND m.media_id = f.id)))
         ORDER BY t.id",
    )
    .bind(DEFAULT_CONTENTS_DAYS)
    .bind(DEFAULT_METADATA_DAYS)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(tenants.into_iter().map(TenantContext::trusted).collect())
}
