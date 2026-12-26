//! Single-use tokens with which an API key confirms a destructive action.
//!
//! They prevent accidents, such as a script that deletes the wrong thing. They do not stop
//! somebody who stole the key: whoever holds it can do both steps.

use rustwa_core::Error;
use rustwa_core::token::{DEFAULT_TOKEN_BYTES, generate_token, hash_token};
use uuid::Uuid;

use crate::{TenantTx, db_err};

pub const LIFETIME_SECONDS: i32 = 300;
const PREFIX: &str = "cfm_";

/// What is confirmed, and by which key. A token is good for exactly this.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    pub api_key_id: Uuid,
    /// Stable name, e.g. `session.delete`.
    pub action: &'a str,
    pub resource_id: Uuid,
}

/// Create a token. An earlier one for the same subject stops working.
pub async fn issue(tx: &mut TenantTx, subject: Subject<'_>) -> Result<String, Error> {
    let tenant_id = tx.tenant_id();
    // What the key never came back for.
    sqlx::query(
        "DELETE FROM action_confirmations
         WHERE tenant_id = $1 AND api_key_id = $2 AND expires_at <= now()",
    )
    .bind(tenant_id)
    .bind(subject.api_key_id)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    let token = generate_token(PREFIX, DEFAULT_TOKEN_BYTES);
    sqlx::query(
        "INSERT INTO action_confirmations
            (tenant_id, api_key_id, action, resource_id, token_hash, expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))
         ON CONFLICT (tenant_id, api_key_id, action, resource_id) DO UPDATE
         SET token_hash = EXCLUDED.token_hash, expires_at = EXCLUDED.expires_at",
    )
    .bind(tenant_id)
    .bind(subject.api_key_id)
    .bind(subject.action)
    .bind(subject.resource_id)
    .bind(hash_token(&token).as_slice())
    .bind(f64::from(LIFETIME_SECONDS))
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(token)
}

/// Use up a token. `false` when it is unknown, expired, used, or for something else. Do this in
/// the transaction of the action, so that the token survives when the action fails.
pub async fn consume(tx: &mut TenantTx, subject: Subject<'_>, token: &str) -> Result<bool, Error> {
    let tenant_id = tx.tenant_id();
    let done = sqlx::query(
        "DELETE FROM action_confirmations
         WHERE tenant_id = $1 AND api_key_id = $2 AND action = $3 AND resource_id = $4
           AND token_hash = $5 AND expires_at > now()",
    )
    .bind(tenant_id)
    .bind(subject.api_key_id)
    .bind(subject.action)
    .bind(subject.resource_id)
    .bind(hash_token(token).as_slice())
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(done.rows_affected() == 1)
}
