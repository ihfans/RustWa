//! Requests that carry an `Idempotency-Key` take effect once.
//!
//! The key is stored in the transaction of the request. A second request with the same key waits
//! for the first one: when that succeeds it gets the same answer, when it fails it runs itself.
//! Failed requests are not remembered.
//!
//! The answer contains the messages, and a short message could be guessed from the hash of its
//! request, so both are encrypted.

use rustwa_core::{Error, new_uuid};
use rustwa_storage::PgPool;
use rustwa_storage::contents::ContentKeys;
use rustwa_tenancy::{PlatformAccess, TenantTx, db_err, platform_tx};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{REQUEST_HASH, RESPONSE, conflict, invalid, open_json};

const LIFETIME_HOURS: i32 = 24;

/// Outcome of [`begin`].
#[derive(Debug)]
pub enum Begin {
    /// Do the work, then call [`complete`] in the same transaction.
    New(Claim),
    /// It was done before; this was the answer.
    Replay(Value),
}

/// A key that this transaction holds.
#[derive(Debug)]
pub struct Claim {
    id: Uuid,
    request: [u8; 32],
}

/// Hash of what is asked. `operation` keeps requests to different endpoints apart.
pub fn fingerprint(operation: &str, request: &impl Serialize) -> Result<[u8; 32], Error> {
    let bytes = serde_json::to_vec(&(operation, request)).map_err(Error::internal)?;
    Ok(Sha256::digest(bytes).into())
}

/// Claim `key` for the tenant of `tx`. Do this before anything else in the transaction, so that
/// waiting for a request with the same key blocks nobody.
pub async fn begin(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    key: &str,
    request: &[u8; 32],
) -> Result<Begin, Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        request_hash: Option<Vec<u8>>,
        encrypted_request_hash: Option<Vec<u8>>,
        response: Option<Value>,
        encrypted_response: Option<Vec<u8>>,
    }
    if !(1..=255).contains(&key.len()) || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid("idempotency_key"));
    }
    let tenant_id = tx.tenant_id();
    // Nobody sees the row before `complete` has filled it in the same transaction.
    let claimed: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO idempotency_keys AS k (id, tenant_id, key, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(hours => $4))
         ON CONFLICT (tenant_id, key) DO UPDATE
         SET id = EXCLUDED.id, request_hash = NULL, encrypted_request_hash = NULL,
             response = NULL, encrypted_response = NULL, created_at = now(),
             expires_at = EXCLUDED.expires_at
         WHERE k.expires_at <= now()
         RETURNING id",
    )
    .bind(new_uuid())
    .bind(tenant_id)
    .bind(key)
    .bind(LIFETIME_HOURS)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    if let Some(id) = claimed {
        return Ok(Begin::New(Claim {
            id,
            request: *request,
        }));
    }
    // Removed as expired just now, or stored without an answer, which `complete` prevents.
    let unavailable = || conflict("idempotency_key_unavailable");
    let row: Row = sqlx::query_as(
        "SELECT id, request_hash, encrypted_request_hash, response, encrypted_response
         FROM idempotency_keys WHERE tenant_id = $1 AND key = $2",
    )
    .bind(tenant_id)
    .bind(key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    .ok_or_else(unavailable)?;
    let hash = match row.encrypted_request_hash {
        Some(sealed) => {
            let hash = keys
                .open(tx, tenant_id, &REQUEST_HASH, row.id, &sealed)
                .await?;
            Some(hash.to_vec())
        }
        None => row.request_hash,
    };
    if hash.ok_or_else(unavailable)? != request {
        return Err(conflict("idempotency_key_reused"));
    }
    let (sealed, plain) = (row.encrypted_response, row.response);
    let response = open_json(tx, keys, &RESPONSE, row.id, sealed, plain).await?;
    Ok(Begin::Replay(response.ok_or_else(unavailable)?))
}

/// Remember the answer.
pub async fn complete(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    claim: &Claim,
    response: &Value,
) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    let hash = keys
        .seal(tx, tenant_id, &REQUEST_HASH, claim.id, &claim.request)
        .await?;
    let response = serde_json::to_vec(response).map_err(Error::internal)?;
    let response = keys
        .seal(tx, tenant_id, &RESPONSE, claim.id, &response)
        .await?;
    sqlx::query(
        "UPDATE idempotency_keys SET encrypted_request_hash = $3, encrypted_response = $4
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id)
    .bind(claim.id)
    .bind(hash)
    .bind(response)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Delete keys that expired, across tenants.
pub async fn purge(pool: &PgPool) -> Result<u64, Error> {
    let mut tx = platform_tx(pool, PlatformAccess::MessageHousekeeping).await?;
    let done = sqlx::query(
        "DELETE FROM idempotency_keys WHERE id IN (
             SELECT id FROM idempotency_keys WHERE expires_at <= now()
             ORDER BY expires_at LIMIT 5000 FOR UPDATE SKIP LOCKED)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    tx.commit().await?;
    Ok(done.rows_affected())
}
