//! Second request that an API key needs for a destructive action. People confirm their identity
//! instead, see [`Access::with_step_up`](crate::access::Access::with_step_up).

use http::{HeaderMap, HeaderName};
use rustwa_core::{Error, ErrorCode};
use rustwa_tenancy::TenantTx;
use rustwa_tenancy::confirmations::{self, LIFETIME_SECONDS, Subject};
use serde_json::json;
use uuid::Uuid;

use crate::ApiError;
use crate::access::TenantAuth;

pub(crate) const CONFIRMATION: HeaderName = HeaderName::from_static("x-rustwa-confirmation");

/// Let the action go on in the returned transaction when the caller is a person or sent a valid
/// token. Otherwise `CONFIRMATION_REQUIRED` with a new token.
///
/// `action` is a stable name such as `session.delete`; clients see it. Check before that the action is possible at all. Nothing may have been written to `tx` yet: it
/// is committed together with the new token.
pub(crate) async fn require(
    mut tx: TenantTx,
    auth: &TenantAuth,
    headers: &HeaderMap,
    action: &'static str,
    resource_id: Uuid,
) -> Result<TenantTx, ApiError> {
    let Some(api_key_id) = auth.api_key_id() else {
        return Ok(tx);
    };
    let subject = Subject {
        api_key_id,
        action,
        resource_id,
    };
    let sent = headers.get(CONFIRMATION);
    if let Some(token) = sent.and_then(|v| v.to_str().ok())
        && confirmations::consume(&mut tx, subject, token).await?
    {
        return Ok(tx);
    }
    let token = confirmations::issue(&mut tx, subject).await?;
    tx.commit().await?;
    let reason = if sent.is_some() { "invalid" } else { "missing" };
    Err(Error::new(ErrorCode::ConfirmationRequired)
        .with_details(json!({
            "reason": reason,
            "action": subject.action,
            "confirmation_token": token,
            "expires_in_seconds": LIFETIME_SECONDS,
        }))
        .into())
}
