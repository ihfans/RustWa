//! Encryption of message contents and media files. See `docs/adr/0009-content-encryption-retention.md`.
//!
//! Contents are always encrypted. Without a master key nothing is written and nothing encrypted
//! is read: both fail with a clear error, and plaintext is never a fallback.

use std::collections::HashMap;

use rustwa_core::{Error, ErrorCode};
use rustwa_crypto::{CryptoError, DataKey, FieldContext, KeyManagementProvider, key_id_of};
use sqlx::PgConnection;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::encryption_keys::{self, EncryptionKeyError};

/// DEK purpose for what the database holds of a message.
pub const PURPOSE_MESSAGES: &str = "messages";
/// DEK purpose for media files and their names.
pub const PURPOSE_MEDIA: &str = "media";
/// DEK purpose for notes about contacts.
pub const PURPOSE_CONTACTS: &str = "contacts";

/// Where contents live. Together with the tenant and the row it is bound into the ciphertext.
#[derive(Debug, Clone, Copy)]
pub struct ContentField {
    pub purpose: &'static str,
    pub table: &'static str,
    pub column: &'static str,
}

impl ContentField {
    fn context(&self, tenant_id: Uuid, id: Uuid) -> FieldContext<'static> {
        FieldContext {
            tenant_id: Some(tenant_id),
            table: self.table,
            column: self.column,
            record_id: id,
        }
    }
}

/// Stored contents that this ciphertext, key, or place makes impossible to read. Trying again
/// does not help.
#[derive(Debug, thiserror::Error)]
#[error("stored contents in {table}.{column} of {id} cannot be read: {cause}")]
pub struct Unreadable {
    table: &'static str,
    column: &'static str,
    id: Uuid,
    cause: String,
}

/// Whether `err` says that the contents themselves are at fault, not the database or the
/// configuration.
pub fn is_unreadable(err: &Error) -> bool {
    std::error::Error::source(err).is_some_and(|s| s.is::<Unreadable>())
}

/// What everything that needs a data key answers on an instance without a master key.
pub fn missing_master_key() -> Error {
    Error::new(ErrorCode::CapabilityNotSupported)
        .with_details(serde_json::json!({ "reason": "master_key_missing" }))
}

/// For contents that are not what was written there.
pub fn damaged(field: &ContentField, id: Uuid) -> Error {
    unreadable(field, id, &"damaged")
}

/// `None` with `true` when these contents themselves cannot be read, so that whoever reads several
/// rows can go on with the others. The log gets IDs only. Every other error stays one.
pub fn readable<T>(read: Result<Option<T>, Error>) -> Result<(Option<T>, bool), Error> {
    match read {
        Ok(contents) => Ok((contents, false)),
        Err(e) if is_unreadable(&e) => {
            tracing::warn!(error = %e, "stored contents cannot be read");
            Ok((None, true))
        }
        Err(e) => Err(e),
    }
}

/// The data keys of one tenant during one operation. Each is fetched and unwrapped once, however
/// many rows there are. Do not keep it longer: destroyed keys must stop working.
pub struct ContentKeys<'a> {
    kms: Option<&'a dyn KeyManagementProvider>,
    keys: HashMap<Uuid, DataKey>,
    active: HashMap<(Uuid, &'static str), Uuid>,
}

impl<'a> ContentKeys<'a> {
    pub fn new(kms: Option<&'a dyn KeyManagementProvider>) -> Self {
        Self {
            kms,
            keys: HashMap::new(),
            active: HashMap::new(),
        }
    }

    fn kms(&self) -> Result<&'a dyn KeyManagementProvider, Error> {
        self.kms.ok_or_else(missing_master_key)
    }

    fn remember(&mut self, tenant_id: Uuid, purpose: &'static str, key: DataKey) -> DataKey {
        self.active.insert((tenant_id, purpose), key.id());
        self.keys.insert(key.id(), key.clone());
        key
    }

    /// Look up the active key. `false` when the tenant has none yet.
    pub async fn find_active(
        &mut self,
        conn: &mut PgConnection,
        tenant_id: Uuid,
        purpose: &'static str,
    ) -> Result<bool, Error> {
        let kms = self.kms()?;
        if self.active.contains_key(&(tenant_id, purpose)) {
            return Ok(true);
        }
        let found = encryption_keys::get_active(conn, kms, Some(tenant_id), purpose).await?;
        Ok(found
            .map(|key| self.remember(tenant_id, purpose, key))
            .is_some())
    }

    /// The key for new contents, created when there is none. Creating takes a lock until the
    /// transaction ends, so do it before other locks.
    pub async fn active(
        &mut self,
        conn: &mut PgConnection,
        tenant_id: Uuid,
        purpose: &'static str,
    ) -> Result<DataKey, Error> {
        let kms = self.kms()?;
        let known = self.active.get(&(tenant_id, purpose));
        if let Some(key) = known.and_then(|id| self.keys.get(id)) {
            return Ok(key.clone());
        }
        let key =
            encryption_keys::get_or_create_active(conn, kms, Some(tenant_id), purpose).await?;
        Ok(self.remember(tenant_id, purpose, key))
    }

    pub async fn seal(
        &mut self,
        conn: &mut PgConnection,
        tenant_id: Uuid,
        field: &ContentField,
        id: Uuid,
        plain: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let key = self.active(conn, tenant_id, field.purpose).await?;
        key.encrypt(&field.context(tenant_id, id), plain)
            .map_err(Error::internal)
    }

    /// The key that opens `sealed`, for whoever decrypts elsewhere with [`open_with`].
    pub async fn key_for(
        &mut self,
        conn: &mut PgConnection,
        field: &ContentField,
        id: Uuid,
        sealed: &[u8],
    ) -> Result<DataKey, Error> {
        let kms = self.kms()?;
        let key_id = key_id_of(sealed).map_err(|e| unreadable(field, id, &e))?;
        if let Some(key) = self.keys.get(&key_id) {
            return Ok(key.clone());
        }
        let key = encryption_keys::load(conn, kms, key_id)
            .await
            .map_err(|e| match e {
                EncryptionKeyError::UnknownKey(_)
                | EncryptionKeyError::Destroyed(_)
                | EncryptionKeyError::Key {
                    source: CryptoError::Decrypt | CryptoError::Malformed,
                    ..
                } => unreadable(field, id, &e),
                other => other.into(),
            })?;
        self.keys.insert(key_id, key.clone());
        Ok(key)
    }

    pub async fn open(
        &mut self,
        conn: &mut PgConnection,
        tenant_id: Uuid,
        field: &ContentField,
        id: Uuid,
        sealed: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, Error> {
        let key = self.key_for(conn, field, id, sealed).await?;
        open_with(&key, tenant_id, field, id, sealed)
    }
}

/// Encrypt with a key from [`ContentKeys::active`].
pub fn seal_with(
    key: &DataKey,
    tenant_id: Uuid,
    field: &ContentField,
    id: Uuid,
    plain: &[u8],
) -> Result<Vec<u8>, Error> {
    key.encrypt(&field.context(tenant_id, id), plain)
        .map_err(Error::internal)
}

/// Decrypt with a key from [`ContentKeys::key_for`].
pub fn open_with(
    key: &DataKey,
    tenant_id: Uuid,
    field: &ContentField,
    id: Uuid,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, Error> {
    key.decrypt(&field.context(tenant_id, id), sealed)
        .map_err(|e| unreadable(field, id, &e))
}

fn unreadable(field: &ContentField, id: Uuid, cause: &dyn std::fmt::Display) -> Error {
    Error::internal(Unreadable {
        table: field.table,
        column: field.column,
        id,
        cause: cause.to_string(),
    })
}
