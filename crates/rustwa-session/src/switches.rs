//! Kill switches of the providers, stored in `feature_flags`.
//!
//! A provider is off for a session when its global switch or the one of the tenant is off. Without
//! a row a switch is on. [`set`] changes one; [`DatabaseSwitch`] answers for connects and sends.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use rustwa_core::{Error, ErrorCode, IdPrefix, PrefixedId, new_uuid};
use rustwa_provider::{ProviderSwitch, ProviderType, SessionRef, SwitchState};
use rustwa_storage::PgPool;
use rustwa_storage::audit::{self, NewAuditEntry};
use rustwa_tenancy::{Page, PlatformAccess, PlatformTx, db_err, platform_tx};
use serde_json::json;
use time::OffsetDateTime;
use tokio::time::{Instant, timeout};
use tracing::warn;
use uuid::Uuid;

use crate::conflict;

/// Longest time until a change that was committed is known to every process. Older answers are
/// never given: a switch that cannot be read again by then is `Unreadable`.
pub const MAX_STALENESS: Duration = Duration::from_secs(3);
/// Age at which the switches are read again. All sessions of a process share one read.
const REFRESH_AFTER: Duration = Duration::from_secs(2);
/// Pause after a failed read, so that a broken database is not asked for every message.
const RETRY_AFTER: Duration = Duration::from_millis(500);

const KEY_PREFIX: &str = "provider.";

fn key(provider: ProviderType) -> String {
    format!("{KEY_PREFIX}{provider}")
}

/// A new position of one switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchChange {
    pub provider: ProviderType,
    /// `None` = the global switch, for all tenants.
    pub tenant_id: Option<Uuid>,
    pub enabled: bool,
    /// Recorded in the audit log.
    pub reason: String,
}

/// One switch. Without `updated_at` nobody has changed it yet.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Switch {
    pub id: Uuid,
    pub key: String,
    pub tenant_id: Option<Uuid>,
    pub tenant_name: Option<String>,
    pub enabled: bool,
    pub updated_by: Option<Uuid>,
    pub updated_at: Option<OffsetDateTime>,
}

impl Switch {
    /// Provider type as stored. This version may not know it.
    pub fn provider(&self) -> &str {
        self.key.strip_prefix(KEY_PREFIX).unwrap_or(&self.key)
    }
}

/// Change a switch and write the audit entries, all in the transaction of the caller. Fails with
/// `NOT_FOUND` for an unknown tenant and with `CONFLICT` when the switch is already there.
///
/// `updated_by` is the person who decided. `audit` says who acts and from where; action, resource,
/// reason, and scope are filled in here. Audit entries lock their log until the commit, so call
/// this last in the transaction, before other entries for the platform log.
///
/// Takes effect in all processes within [`MAX_STALENESS`] after the commit. Workers then close
/// connections that are open; see [`SupervisorConfig::switch_poll`](crate::SupervisorConfig).
pub async fn set(
    tx: &mut PlatformTx,
    change: &SwitchChange,
    updated_by: Uuid,
    audit: &NewAuditEntry,
) -> Result<Switch, Error> {
    if let Some(tenant) = change.tenant_id {
        require_tenant(tx, tenant).await?;
    }
    let changed = if change.enabled {
        sqlx::query(
            "UPDATE feature_flags SET value = 'true', updated_by = $3, updated_at = now()
             WHERE key = $1 AND tenant_id IS NOT DISTINCT FROM $2 AND value <> 'true'",
        )
        .bind(key(change.provider))
        .bind(change.tenant_id)
        .bind(updated_by)
    } else {
        sqlx::query(
            "INSERT INTO feature_flags AS f (id, key, scope, tenant_id, value, updated_by)
             VALUES ($4, $1, CASE WHEN $2::uuid IS NULL THEN 'global' ELSE 'tenant' END, $2,
                     'false', $3)
             ON CONFLICT (tenant_id, key) DO UPDATE
             SET value = EXCLUDED.value, updated_by = EXCLUDED.updated_by, updated_at = now()
             WHERE f.value <> EXCLUDED.value",
        )
        .bind(key(change.provider))
        .bind(change.tenant_id)
        .bind(updated_by)
        .bind(new_uuid())
    }
    .execute(&mut **tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    if changed == 0 {
        return Err(conflict(if change.enabled {
            "already_on"
        } else {
            "already_off"
        }));
    }
    let switch = find(tx, change.provider, change.tenant_id)
        .await?
        .ok_or_else(|| Error::internal("a switch vanished inside its own transaction"))?;

    let mut entry = audit
        .clone()
        .resource("provider", Some(change.provider.as_str()));
    entry.action = if change.enabled {
        "provider.switched_on"
    } else {
        "provider.switched_off"
    }
    .to_owned();
    entry.reason = Some(change.reason.clone());
    if let Some(metadata) = entry.metadata.as_object_mut() {
        let scope = match change.tenant_id {
            None => "global",
            Some(tenant) => {
                let id = PrefixedId::from_uuid(IdPrefix::Tenant, tenant).to_string();
                metadata.insert("tenant_id".into(), json!(id));
                "tenant"
            }
        };
        metadata.insert("scope".into(), json!(scope));
    }
    // The tenant sees what was decided about it in its own log. That one first: see `audit`.
    if change.tenant_id.is_some() {
        entry.tenant_id = change.tenant_id;
        audit::insert(&mut **tx, &entry).await?;
    }
    entry.tenant_id = None;
    audit::insert(&mut **tx, &entry).await?;
    Ok(switch)
}

async fn require_tenant(tx: &mut PlatformTx, id: Uuid) -> Result<String, Error> {
    sqlx::query_scalar("SELECT name FROM tenants WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| ErrorCode::NotFound.into())
}

async fn find(
    tx: &mut PlatformTx,
    provider: ProviderType,
    tenant_id: Option<Uuid>,
) -> Result<Option<Switch>, Error> {
    sqlx::query_as(
        "SELECT f.id, f.key, f.tenant_id, t.name AS tenant_name, f.value = 'true' AS enabled,
                f.updated_by, f.updated_at
         FROM feature_flags f LEFT JOIN tenants t ON t.id = f.tenant_id
         WHERE f.key = $1 AND f.tenant_id IS NOT DISTINCT FROM $2",
    )
    .bind(key(provider))
    .bind(tenant_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)
}

/// The switches of one scope: those of `installed` providers, changed or not, and of others that
/// were changed.
pub async fn of_scope(
    tx: &mut PlatformTx,
    tenant_id: Option<Uuid>,
    installed: impl Iterator<Item = ProviderType>,
) -> Result<Vec<Switch>, Error> {
    let tenant_name = match tenant_id {
        Some(id) => Some(require_tenant(tx, id).await?),
        None => None,
    };
    let installed: HashSet<ProviderType> = installed.collect();
    let mut switches = Vec::new();
    for &provider in ProviderType::ALL {
        match find(tx, provider, tenant_id).await? {
            Some(switch) => switches.push(switch),
            None if installed.contains(&provider) => switches.push(Switch {
                id: Uuid::nil(),
                key: key(provider),
                tenant_id,
                tenant_name: tenant_name.clone(),
                enabled: true,
                updated_by: None,
                updated_at: None,
            }),
            None => {}
        }
    }
    Ok(switches)
}

/// Switches of single tenants that were ever changed, newest first.
pub async fn of_tenants(
    tx: &mut PlatformTx,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Page<Switch>, Error> {
    let rows: Vec<Switch> = sqlx::query_as(
        "SELECT f.id, f.key, f.tenant_id, t.name AS tenant_name, f.value = 'true' AS enabled,
                f.updated_by, f.updated_at
         FROM feature_flags f JOIN tenants t ON t.id = f.tenant_id
         WHERE f.key LIKE 'provider.%' AND ($1::uuid IS NULL OR f.id < $1)
         ORDER BY f.id DESC LIMIT $2",
    )
    .bind(before)
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(Page::from_overfetch(rows, limit, |s| s.id))
}

/// Everything that is switched off.
#[derive(Debug, Default)]
struct Off {
    everywhere: HashSet<ProviderType>,
    tenants: HashSet<(Uuid, ProviderType)>,
}

impl Off {
    async fn load(pool: &PgPool) -> Result<Self, Error> {
        let mut tx = platform_tx(pool, PlatformAccess::ProviderSwitch).await?;
        let rows: Vec<(String, Option<Uuid>)> = sqlx::query_as(
            "SELECT key, tenant_id FROM feature_flags
             WHERE key LIKE 'provider.%' AND value <> 'true'",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await?;
        let mut off = Self::default();
        for (key, tenant_id) in rows {
            // A type that this version does not know cannot be used here anyway.
            let Some(provider) = key.strip_prefix(KEY_PREFIX).and_then(|p| p.parse().ok()) else {
                continue;
            };
            match tenant_id {
                None => off.everywhere.insert(provider),
                Some(tenant) => off.tenants.insert((tenant, provider)),
            };
        }
        Ok(off)
    }

    fn state(&self, provider: ProviderType, tenant_id: Uuid) -> SwitchState {
        if self.everywhere.contains(&provider) || self.tenants.contains(&(tenant_id, provider)) {
            SwitchState::Off
        } else {
            SwitchState::On
        }
    }
}

/// A read under way, `None` when it failed.
type Reading = Shared<BoxFuture<'static, Option<Arc<Off>>>>;

#[derive(Default)]
struct Cache {
    /// What was read, and when that read began.
    known: Option<(Instant, Arc<Off>)>,
    failed_at: Option<Instant>,
    reading: Option<(Instant, Reading)>,
}

struct Reader {
    pool: PgPool,
    cache: Mutex<Cache>,
}

enum Answer {
    Known(Arc<Off>),
    Wait(Reading),
    Failed,
}

/// The switches as stored in the database.
///
/// It is asked before every message, so the whole set, which is small, is kept in memory for up to
/// [`MAX_STALENESS`]. Reading is left to a task of its own: whoever asks may stop being polled at
/// any time, and must not hold up the others then.
#[derive(Clone)]
pub struct DatabaseSwitch {
    reader: Arc<Reader>,
}

impl DatabaseSwitch {
    pub fn new(pool: PgPool) -> Self {
        Self {
            reader: Arc::new(Reader {
                pool,
                cache: Mutex::default(),
            }),
        }
    }

    /// Needs a Tokio runtime.
    fn ask(&self) -> Answer {
        let now = Instant::now();
        let mut cache = self.reader.lock();
        if let Some((at, off)) = &cache.known
            && now - *at < REFRESH_AFTER
        {
            return Answer::Known(off.clone());
        }
        // An older one never finished. Joining it could also give an answer that is too old.
        if let Some((began, reading)) = &cache.reading
            && now - *began < MAX_STALENESS
        {
            return Answer::Wait(reading.clone());
        }
        if cache.failed_at.is_some_and(|at| now - at < RETRY_AFTER) {
            return Answer::Failed;
        }
        let task = tokio::spawn(self.reader.clone().read(now));
        let reading = task.map(|read| read.ok().flatten()).boxed().shared();
        cache.reading = Some((now, reading.clone()));
        Answer::Wait(reading)
    }
}

impl Reader {
    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        // Every critical section only assigns fields.
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn read(self: Arc<Self>, began: Instant) -> Option<Arc<Off>> {
        let read = match timeout(MAX_STALENESS, Off::load(&self.pool)).await {
            Ok(Ok(off)) => Some(Arc::new(off)),
            Ok(Err(e)) => {
                warn!(error = %e, "cannot read the provider switches; nothing is sent");
                None
            }
            Err(_) => {
                warn!("provider switches not read in time; nothing is sent");
                None
            }
        };
        let mut cache = self.lock();
        cache.reading = None;
        match &read {
            Some(off) => {
                cache.known = Some((began, off.clone()));
                cache.failed_at = None;
            }
            None => cache.failed_at = Some(Instant::now()),
        }
        read
    }
}

impl ProviderSwitch for DatabaseSwitch {
    fn state(
        &self,
        provider: ProviderType,
        session: SessionRef,
    ) -> rustwa_provider::BoxFuture<'_, SwitchState> {
        Box::pin(async move {
            let off = match self.ask() {
                Answer::Known(off) => Some(off),
                Answer::Wait(reading) => reading.await,
                Answer::Failed => None,
            };
            off.map_or(SwitchState::Unreadable, |off| {
                off.state(provider, session.tenant_id)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_switch_turns_a_provider_off() {
        use ProviderType::{CloudOfficial, Sandbox, WebUnofficial};
        let (a, b) = (new_uuid(), new_uuid());
        let off = Off {
            everywhere: HashSet::from([WebUnofficial]),
            tenants: HashSet::from([(a, Sandbox), (a, WebUnofficial)]),
        };
        for (provider, tenant, expected) in [
            (WebUnofficial, a, SwitchState::Off),
            (WebUnofficial, b, SwitchState::Off),
            (Sandbox, a, SwitchState::Off),
            (Sandbox, b, SwitchState::On),
            (CloudOfficial, a, SwitchState::On),
        ] {
            assert_eq!(off.state(provider, tenant), expected, "{provider}");
        }
    }
}
