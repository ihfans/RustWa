//! Settings that all contacts of a tenant share.

use rustwa_core::Error;
use rustwa_tenancy::{TenantTx, db_err};

use crate::{geo, invalid, phone};

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ContactSettings {
    /// Country of numbers that are written without a country code.
    pub default_country: Option<String>,
    /// The country is the one of the workspace, because none was chosen for contacts.
    pub inherited: bool,
    /// Time zone of the workspace.
    pub workspace_timezone: String,
}

pub async fn get(tx: &mut TenantTx) -> Result<ContactSettings, Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query_as(
        "SELECT COALESCE(s.default_country, t.country) AS default_country,
                s.default_country IS NULL AS inherited,
                t.default_timezone AS workspace_timezone
         FROM tenants t LEFT JOIN contact_settings s ON s.tenant_id = t.id
         WHERE t.id = $1",
    )
    .bind(tenant_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)
}

/// Choose the default country, or go back to the one of the workspace with `None`. Returns the
/// settings before and after. Numbers that are stored already do not change.
pub async fn set_default_country(
    tx: &mut TenantTx,
    country: Option<&str>,
) -> Result<(ContactSettings, ContactSettings), Error> {
    let country = country
        .map(|raw| {
            geo::country(raw)
                .filter(|c| phone::is_supported(c))
                .ok_or_else(|| invalid("default_country", "invalid"))
        })
        .transpose()?;
    let before = get(tx).await?;
    let tenant_id = tx.tenant_id();
    let query = match country {
        Some(country) => sqlx::query(
            "INSERT INTO contact_settings (tenant_id, default_country) VALUES ($1, $2)
             ON CONFLICT (tenant_id) DO UPDATE
             SET default_country = EXCLUDED.default_country, updated_at = now()",
        )
        .bind(tenant_id)
        .bind(country),
        None => sqlx::query("DELETE FROM contact_settings WHERE tenant_id = $1").bind(tenant_id),
    };
    query.execute(&mut **tx).await.map_err(db_err)?;
    let after = get(tx).await?;
    Ok((before, after))
}
