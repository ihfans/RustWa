//! Contacts of a tenant: who they are, how they are recognised, and how they are found.
//!
//! - [`contacts`] creates, changes, lists, and deletes them.
//! - [`fields`] are the fields a tenant adds, [`tags`] its labels.
//! - [`phone`] turns numbers into E.164, with the default country from [`settings`].
//!
//! Everything that is searched or filtered is readable in the database; notes are encrypted. See
//! `docs/adr/0010-contact-data-encryption.md`. Types that hold personal data have no `Debug`, so
//! that they cannot end up in a log, and errors name fields, never values.
//!
//! Lock order: the contact, its identities in their sort order, tags. The audit entry comes last.

pub mod contacts;
mod data;
pub mod fields;
pub mod geo;
mod identity;
pub mod phone;
mod search;
pub mod settings;
pub mod tags;

pub use data::{Changes, Status};
pub use identity::{Identity, IdentityType};

use rustwa_core::{Error, ErrorCode};
use rustwa_tenancy::{TenantTx, db_err};
use serde_json::json;

fn invalid(field: &str, reason: &str) -> Error {
    Error::validation(json!({ field: reason }))
}

/// Trimmed text on one line, `None` when there is nothing left.
fn line(raw: &str, max_chars: usize) -> Result<Option<String>, &'static str> {
    let text = raw.trim();
    if text.chars().any(char::is_control) {
        return Err("invalid");
    }
    bounded(text, max_chars)
}

/// Like [`line`], but line breaks and tabs are fine.
fn paragraph(raw: &str, max_chars: usize) -> Result<Option<String>, &'static str> {
    let text = raw.trim();
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err("invalid");
    }
    bounded(text, max_chars)
}

fn bounded(text: &str, max_chars: usize) -> Result<Option<String>, &'static str> {
    if text.chars().count() > max_chars {
        return Err("too_long");
    }
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

/// Fail with `QUOTA_EXCEEDED` when a tenant has `limit` rows in `table`. Serializes additions until
/// the transaction ends.
async fn enforce_limit(
    tx: &mut TenantTx,
    table: &'static str,
    quota: &'static str,
    limit: i64,
) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("rustwa:{quota}:{tenant_id}"))
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    let existing: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {table} WHERE tenant_id = $1"
    )))
    .bind(tenant_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    if existing >= limit {
        return Err(Error::new(ErrorCode::QuotaExceeded)
            .with_details(json!({ "quota": quota, "limit": limit })));
    }
    Ok(())
}
