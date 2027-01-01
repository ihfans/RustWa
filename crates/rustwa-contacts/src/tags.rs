//! Labels for contacts.

use std::collections::BTreeSet;

use rustwa_core::{Error, ErrorCode, new_uuid};
use rustwa_tenancy::{Page, TenantTx, db_err, is_unique_violation};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{enforce_limit, invalid, line};

pub const MAX_PER_TENANT: i64 = 1000;
pub const MAX_PER_CONTACT: usize = 50;
const MAX_NAME_CHARS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Tag {
    pub id: Uuid,
    pub name: String,
    /// `#rrggbb`
    pub color: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

const COLUMNS: &str = "id, name, color, created_at, updated_at";

/// Fields to change; `None` keeps the current value.
#[derive(Debug, Clone, Default)]
pub struct TagChanges {
    pub name: Option<String>,
    pub color: Option<Option<String>>,
}

fn check_name(raw: &str) -> Result<String, Error> {
    line(raw, MAX_NAME_CHARS)
        .and_then(|n| n.ok_or("required"))
        .map_err(|reason| invalid("name", reason))
}

fn check_color(raw: &str) -> Result<String, Error> {
    let color = raw.trim().to_ascii_lowercase();
    let digits = color.strip_prefix('#').unwrap_or_default();
    if digits.len() == 6 && digits.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(color)
    } else {
        Err(invalid("color", "invalid"))
    }
}

fn name_taken(e: sqlx::Error) -> Error {
    if is_unique_violation(&e) {
        Error::new(ErrorCode::Conflict).with_details(json!({ "reason": "name_taken" }))
    } else {
        db_err(e)
    }
}

/// Newest first.
pub async fn list(tx: &mut TenantTx, limit: i64, before: Option<Uuid>) -> Result<Page<Tag>, Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<Tag> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tags
         WHERE tenant_id = $1 AND ($2::uuid IS NULL OR id < $2) ORDER BY id DESC LIMIT $3"
    )))
    .bind(tenant_id)
    .bind(before)
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(Page::from_overfetch(rows, limit, |t| t.id))
}

pub async fn get(tx: &mut TenantTx, id: Uuid) -> Result<Tag, Error> {
    fetch(tx, id, "").await
}

/// [`get`], and hold the row until the transaction ends.
pub async fn lock(tx: &mut TenantTx, id: Uuid) -> Result<Tag, Error> {
    fetch(tx, id, "FOR UPDATE").await
}

async fn fetch(tx: &mut TenantTx, id: Uuid, locking: &str) -> Result<Tag, Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM tags WHERE tenant_id = $1 AND id = $2 {locking}"
    )))
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    .ok_or_else(|| ErrorCode::NotFound.into())
}

pub async fn create(tx: &mut TenantTx, name: &str, color: Option<&str>) -> Result<Tag, Error> {
    let name = check_name(name)?;
    let color = color.map(check_color).transpose()?;
    enforce_limit(tx, "tags", "max_tags", MAX_PER_TENANT).await?;
    let tenant_id = tx.tenant_id();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO tags (id, tenant_id, name, color) VALUES ($1, $2, $3, $4) RETURNING {COLUMNS}"
    )))
    .bind(new_uuid())
    .bind(tenant_id)
    .bind(name)
    .bind(color)
    .fetch_one(&mut **tx)
    .await
    .map_err(name_taken)
}

/// Apply `changes` to a tag from [`lock`].
pub async fn update(tx: &mut TenantTx, before: &Tag, changes: &TagChanges) -> Result<Tag, Error> {
    let name = match &changes.name {
        Some(raw) => check_name(raw)?,
        None => before.name.clone(),
    };
    let color = match &changes.color {
        Some(raw) => raw.as_deref().map(check_color).transpose()?,
        None => before.color.clone(),
    };
    let tenant_id = tx.tenant_id();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE tags SET name = $3, color = $4, updated_at = now()
         WHERE tenant_id = $1 AND id = $2 RETURNING {COLUMNS}"
    )))
    .bind(tenant_id)
    .bind(before.id)
    .bind(name)
    .bind(color)
    .fetch_one(&mut **tx)
    .await
    .map_err(name_taken)
}

/// Delete a tag from [`lock`] and take it off every contact.
pub async fn delete(tx: &mut TenantTx, id: Uuid) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query("DELETE FROM tags WHERE tenant_id = $1 AND id = $2")
        .bind(tenant_id)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Add tags to a contact whose row is locked or new. Tags it has already are fine. Returns how many
/// were added.
pub(crate) async fn assign(
    tx: &mut TenantTx,
    contact_id: Uuid,
    tags: &BTreeSet<Uuid>,
) -> Result<u64, Error> {
    if tags.is_empty() {
        return Ok(0);
    }
    if tags.len() > MAX_PER_CONTACT {
        return Err(invalid("tag_ids", "too_many"));
    }
    let tenant_id = tx.tenant_id();
    let ids: Vec<Uuid> = tags.iter().copied().collect();
    // Held, so that none of them is deleted before this is done.
    let found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM tags WHERE tenant_id = $1 AND id = ANY($2) ORDER BY id FOR KEY SHARE",
    )
    .bind(tenant_id)
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    if found.len() < ids.len() {
        return Err(invalid("tag_ids", "unknown"));
    }
    let added = sqlx::query(
        "INSERT INTO contact_tags (tenant_id, contact_id, tag_id)
         SELECT $1, $2, unnest($3::uuid[]) ON CONFLICT DO NOTHING",
    )
    .bind(tenant_id)
    .bind(contact_id)
    .bind(&ids)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM contact_tags WHERE tenant_id = $1 AND contact_id = $2",
    )
    .bind(tenant_id)
    .bind(contact_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    if usize::try_from(total).unwrap_or(usize::MAX) > MAX_PER_CONTACT {
        return Err(invalid("tag_ids", "too_many"));
    }
    Ok(added)
}

/// Take a tag off a contact whose row is locked. `false` when it did not have it.
pub(crate) async fn unassign(
    tx: &mut TenantTx,
    contact_id: Uuid,
    tag_id: Uuid,
) -> Result<bool, Error> {
    let tenant_id = tx.tenant_id();
    let done = sqlx::query(
        "DELETE FROM contact_tags WHERE tenant_id = $1 AND contact_id = $2 AND tag_id = $3",
    )
    .bind(tenant_id)
    .bind(contact_id)
    .bind(tag_id)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(done.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_colors() {
        assert_eq!(check_name("  VIP ").unwrap(), "VIP");
        assert!(check_name(" ").is_err() && check_name(&"x".repeat(51)).is_err());
        assert_eq!(check_color("#FFaa00").unwrap(), "#ffaa00");
        for bad in ["", "red", "#fff", "ffaa00", "#ffaa0g", "#ffaa00ff"] {
            assert!(check_color(bad).is_err(), "{bad}");
        }
    }
}
