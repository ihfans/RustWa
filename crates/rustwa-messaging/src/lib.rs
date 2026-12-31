//! Messages, conversations, and the queue between the API and the session workers.
//!
//! The `messages` table is the queue. [`messages::enqueue`] stores a message for a session, and
//! only the worker that holds the lease of that session sends it, with the functions in [`queue`].
//!
//! A message is sent at most once per attempt, and an attempt is repeated on its own only when it
//! is certain that nothing was sent. Everything else becomes `UNKNOWN` and waits for a delivery
//! report or for a person.
//!
//! Contents are encrypted with the data key of the tenant, see [`rustwa_storage::contents`].
//! Functions that read or write them take a `ContentKeys`, made for one operation.
//!
//! Every function that writes expects the caller to hold the row lock of the session. That keeps
//! the events of a session in order and makes each change see the one before.

pub mod backfill;
mod content;
pub mod conversations;
pub mod idempotency;
pub mod messages;
pub mod queue;
pub mod retention;
pub mod view;

pub use content::{Button, Content, SendAs};
pub use queue::RetryPolicy;

use rustwa_core::{Error, ErrorCode, IdPrefix, PrefixedId};
use rustwa_events::EventType;
use rustwa_storage::contents::{self, ContentField, ContentKeys, PURPOSE_MESSAGES};
use rustwa_tenancy::TenantTx;
use serde_json::{Value, json};
use uuid::Uuid;

/// `LISTEN/NOTIFY` channel that wakes the sender of a session; the payload is the session ID.
pub const NOTIFY_CHANNEL: &str = "rustwa_outbox";

const fn field(table: &'static str, column: &'static str) -> ContentField {
    ContentField {
        purpose: PURPOSE_MESSAGES,
        table,
        column,
    }
}

const PAYLOAD: ContentField = field("messages", "encrypted_payload");
const SENDER_NAME: ContentField = field("messages", "encrypted_sender_name");
const DISPLAY_NAME: ContentField = field("conversations", "encrypted_display_name");
const REQUEST_HASH: ContentField = field("idempotency_keys", "encrypted_request_hash");
const RESPONSE: ContentField = field("idempotency_keys", "encrypted_response");

fn conflict(reason: &str) -> Error {
    Error::new(ErrorCode::Conflict).with_details(json!({ "reason": reason }))
}

/// Text from the database, encrypted or from before contents were encrypted.
async fn open_text(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    field: &ContentField,
    id: Uuid,
    sealed: Option<Vec<u8>>,
    plain: Option<String>,
) -> Result<Option<String>, Error> {
    let Some(sealed) = sealed else {
        return Ok(plain);
    };
    let tenant_id = tx.tenant_id();
    let bytes = keys.open(tx, tenant_id, field, id, &sealed).await?;
    let text = std::str::from_utf8(&bytes).map_err(|_| contents::damaged(field, id))?;
    Ok(Some(text.to_owned()))
}

/// Like [`open_text`], for JSON.
async fn open_json(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    field: &ContentField,
    id: Uuid,
    sealed: Option<Vec<u8>>,
    plain: Option<Value>,
) -> Result<Option<Value>, Error> {
    let Some(sealed) = sealed else {
        return Ok(plain);
    };
    let tenant_id = tx.tenant_id();
    let bytes = keys.open(tx, tenant_id, field, id, &sealed).await?;
    // The error of the parser could quote the contents.
    let value = serde_json::from_slice(&bytes).map_err(|_| contents::damaged(field, id))?;
    Ok(Some(value))
}

fn invalid(field: &str) -> Error {
    Error::validation(json!({ field: "invalid" }))
}

/// Why a message is not where it should be. Stable codes, safe to show.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fault<'a> {
    pub code: &'a str,
    pub reason: Option<&'a str>,
}

/// Record an event about a message. It carries IDs and codes only, so contents are stored, and
/// deleted, in one place.
pub(crate) async fn emit(
    tx: &mut TenantTx,
    session_id: Uuid,
    event: EventType,
    message_id: Uuid,
    conversation_id: Uuid,
    fault: Option<Fault<'_>>,
) -> Result<(), Error> {
    let mut payload = json!({
        "message_id": PrefixedId::from_uuid(IdPrefix::Message, message_id),
        "conversation_id": PrefixedId::from_uuid(IdPrefix::Conversation, conversation_id),
    });
    if let Some(fault) = fault {
        payload["error"] = json!({ "code": fault.code, "reason": fault.reason });
    }
    rustwa_events::insert_for_session(tx, session_id, event, &payload).await?;
    Ok(())
}
