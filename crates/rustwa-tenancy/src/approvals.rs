//! Platform actions that take effect only after a second person approved them.
//!
//! # Adding an action
//!
//! 1. Describe it with [`ApprovalAction`]: a stable name, who may request it, who may approve it,
//!    a typed payload, and what to do after the approval.
//! 2. Register it: add `.with(YourAction)` in `rustwa_api::approval_actions()`. An action that is
//!    not registered cannot be requested.
//! 3. In the handler that used to do the thing directly, call [`ApprovalRegistry::request`]
//!    instead, write the audit entry with `routes::admin::approvals::requested`, commit, and
//!    answer with the request. Listing, approving, rejecting and withdrawing need nothing more.
//!
//! ```
//! use rustwa_core::Error;
//! use rustwa_tenancy::approvals::{Approval, ApprovalAction, ApprovalRegistry};
//! use rustwa_tenancy::{Permission, PlatformTx, db_err};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! struct Rename {
//!     tenant_id: uuid::Uuid,
//!     name: String,
//! }
//!
//! struct RenameTenant;
//!
//! impl ApprovalAction for RenameTenant {
//!     const NAME: &'static str = "tenant.rename";
//!     const REQUEST: Permission = Permission::PlatformTenantManage;
//!     const APPROVE: Permission = Permission::PlatformTenantManage;
//!     type Payload = Rename;
//!
//!     async fn execute(
//!         &self,
//!         tx: &mut PlatformTx,
//!         _approval: &Approval,
//!         payload: Rename,
//!     ) -> Result<(), Error> {
//!         sqlx::query("UPDATE tenants SET name = $2 WHERE id = $1")
//!             .bind(payload.tenant_id)
//!             .bind(payload.name)
//!             .execute(&mut **tx)
//!             .await
//!             .map_err(db_err)?;
//!         Ok(())
//!     }
//! }
//!
//! ApprovalRegistry::new().with(RenameTenant);
//! ```
//!
//! # What holds
//!
//! - Nobody decides about their own request, and a request is decided once. The database refuses
//!   both as well.
//! - Requester and approver must hold the rights of the action at the moment of the approval.
//! - The stored payload cannot change, is shown in full, and is exactly what is executed.
//! - The decision, the execution and the audit entry share one transaction. When the execution
//!   fails the request stays open.
//!
//! Requests of a tenant (`tenant_id` set) have a place in the table but are not used yet; the
//! functions here see requests about the whole instance only.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use rustwa_core::{Error, ErrorCode, IdPrefix, PrefixedId, new_uuid};
use rustwa_storage::audit::{self, ActorType, NewAuditEntry};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::access_grants::Elevation;
use crate::{
    Page, Permission, PlatformAccess, PlatformActor, PlatformTx, db_err, is_unique_violation,
    platform_tx,
};

/// The database allows at most this long.
pub const MAX_LIFETIME: Duration = Duration::days(7);
const MAX_PAYLOAD_BYTES: usize = 8000;

/// Something that needs two people. See the [module documentation](self) for how to add one.
pub trait ApprovalAction: Send + Sync + 'static {
    /// Stable name such as `tenant.rename`. Stored, shown, and part of the public API.
    const NAME: &'static str;
    /// Who may request it. Checked again when it is approved.
    const REQUEST: Permission;
    /// Who may approve or reject it, in addition to what the route asks for.
    const APPROVE: Permission;
    /// How long a request can be approved, at most [`MAX_LIFETIME`].
    const LIFETIME: Duration = Duration::hours(24);

    /// Everything the approver has to know, and nothing secret: it is stored, shown and logged as
    /// it is. Serializes to a JSON object. Put the intended state into it ("off"), not a change
    /// relative to the current one ("toggle"), because time passes before it is executed.
    type Payload: Serialize + DeserializeOwned + Send + Sync;

    /// Do it, inside the transaction that records the approval. Check here whatever may have
    /// changed since the request; an error undoes the approval as well and leaves the request
    /// open. Do nothing that the transaction cannot undo.
    ///
    /// Who did it is in `approval`: the requester, and the approver in `decided_by`. The platform
    /// audit entry of the approval is written by the caller afterwards, so an entry here belongs
    /// to a tenant.
    fn execute(
        &self,
        tx: &mut PlatformTx,
        approval: &Approval,
        payload: Self::Payload,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

type ExecuteFuture<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;

trait ErasedAction: Send + Sync {
    fn execute<'a>(&'a self, tx: &'a mut PlatformTx, approval: &'a Approval) -> ExecuteFuture<'a>;
}

impl<A: ApprovalAction> ErasedAction for A {
    fn execute<'a>(&'a self, tx: &'a mut PlatformTx, approval: &'a Approval) -> ExecuteFuture<'a> {
        Box::pin(async move {
            // After an upgrade the type may read the stored payload differently from what the
            // approver saw, for example with a new field that has a default.
            let payload = serde_json::from_value::<A::Payload>(approval.payload.clone())
                .ok()
                .filter(|p| serde_json::to_value(p).is_ok_and(|v| v == approval.payload))
                .ok_or_else(|| conflict("payload_outdated"))?;
            ApprovalAction::execute(self, tx, approval, payload).await
        })
    }
}

#[derive(Clone)]
struct Registered {
    request: Permission,
    approve: Permission,
    action: Arc<dyn ErasedAction>,
}

/// The actions of this instance. Temporary platform rights are always among them.
#[derive(Clone)]
pub struct ApprovalRegistry {
    actions: BTreeMap<&'static str, Registered>,
}

impl Default for ApprovalRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self {
            actions: BTreeMap::new(),
        }
        .with(Elevation)
    }

    /// Add an action.
    ///
    /// # Panics
    /// At startup, when the name is taken or malformed, a permission belongs to tenants, or the
    /// lifetime is out of range.
    #[must_use]
    pub fn with<A: ApprovalAction>(mut self, action: A) -> Self {
        let name = A::NAME;
        let well_formed = name.len() <= 64
            && name.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            });
        assert!(well_formed, "{name:?} is not an action name");
        assert!(
            A::REQUEST.is_platform() && A::APPROVE.is_platform(),
            "{name}: needs platform permissions"
        );
        assert!(
            A::LIFETIME.is_positive() && A::LIFETIME <= MAX_LIFETIME,
            "{name}: lifetime out of range"
        );
        let registered = Registered {
            request: A::REQUEST,
            approve: A::APPROVE,
            action: Arc::new(action),
        };
        let previous = self.actions.insert(name, registered);
        assert!(previous.is_none(), "{name} is registered twice");
        self
    }

    /// Who may decide. Owners can still reject a request whose action is gone.
    fn approve_permission(&self, action: &str) -> Permission {
        self.actions
            .get(action)
            .map_or(Permission::PlatformAccessManage, |a| a.approve)
    }

    /// Whether `actor` could decide about `approval`, for showing the choice. Deciding checks it
    /// again.
    pub fn can_decide(&self, actor: &PlatformActor, approval: &Approval) -> bool {
        approval.status == Status::Pending.as_str()
            && approval.requested_by.id != actor.user_id()
            && actor
                .permissions()
                .contains(&self.approve_permission(&approval.action))
    }

    /// Ask for `A` to be done. `reason` is 1 to 500 characters, checked by the caller.
    pub async fn request<A: ApprovalAction>(
        &self,
        tx: &mut PlatformTx,
        actor: &PlatformActor,
        payload: &A::Payload,
        reason: &str,
    ) -> Result<Approval, Error> {
        if !self.actions.contains_key(A::NAME) {
            return Err(Error::internal(format!("{} is not registered", A::NAME)));
        }
        actor.require(tx, A::REQUEST).await?;
        let payload = serde_json::to_value(payload).map_err(Error::internal)?;
        if !payload.is_object() {
            return Err(Error::internal(
                "the payload of an action must be an object",
            ));
        }
        if payload.to_string().len() > MAX_PAYLOAD_BYTES {
            return Err(Error::validation(json!({ "payload": "too_long" })));
        }
        let id = new_uuid();
        sqlx::query(
            "INSERT INTO approvals (id, action, payload, reason, requested_by, expires_at)
             VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))",
        )
        .bind(id)
        .bind(A::NAME)
        .bind(payload)
        .bind(reason)
        .bind(actor.user_id())
        .bind(A::LIFETIME.as_seconds_f64())
        .execute(&mut **tx)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                conflict("already_requested")
            } else {
                db_err(e)
            }
        })?;
        fetch(tx, id).await
    }

    /// Approve a request and carry it out. Commit `tx` only after `Ok`.
    pub async fn approve(
        &self,
        tx: &mut PlatformTx,
        approver: &PlatformActor,
        kind: Kind,
        id: Uuid,
        reason: Option<&str>,
    ) -> Result<Approval, Error> {
        let open = self.lock_for_decision(tx, approver, kind, id).await?;
        let Some(registered) = self.actions.get(open.action.as_str()) else {
            return Err(conflict("unknown_action"));
        };
        // Whoever lost the right to ask does not get what they asked for.
        let requester = PlatformActor::load_locked(tx, open.requested_by.id).await?;
        if !requester.is_some_and(|r| r.permissions().contains(&registered.request)) {
            return Err(conflict("requester_not_allowed"));
        }
        decide(tx, id, Status::Approved, Some(approver), reason).await?;
        let approval = fetch(tx, id).await?;
        registered.action.execute(tx, &approval).await?;
        Ok(approval)
    }

    /// Turn a request down.
    pub async fn reject(
        &self,
        tx: &mut PlatformTx,
        approver: &PlatformActor,
        kind: Kind,
        id: Uuid,
        reason: &str,
    ) -> Result<Approval, Error> {
        self.lock_for_decision(tx, approver, kind, id).await?;
        decide(tx, id, Status::Rejected, Some(approver), Some(reason)).await?;
        fetch(tx, id).await
    }

    /// The request, locked until `tx` ends, if `approver` may decide about it now.
    async fn lock_for_decision(
        &self,
        tx: &mut PlatformTx,
        approver: &PlatformActor,
        kind: Kind,
        id: Uuid,
    ) -> Result<Approval, Error> {
        let approval = lock(tx, kind, id).await?;
        approver
            .require(tx, self.approve_permission(&approval.action))
            .await?;
        if approval.requested_by.id == approver.user_id() {
            return Err(ErrorCode::SelfApprovalForbidden.into());
        }
        require_open(&approval)?;
        Ok(approval)
    }

    /// Requests that `actor` made or may decide about, newest first.
    pub async fn list(
        &self,
        tx: &mut PlatformTx,
        actor: &PlatformActor,
        kind: Kind,
        status: Option<Status>,
        before: Option<Uuid>,
        limit: i64,
    ) -> Result<Page<Approval>, Error> {
        let permissions = actor.permissions();
        let decidable: Vec<&str> = self
            .actions
            .iter()
            .filter(|(_, a)| permissions.contains(&a.approve))
            .map(|(name, _)| *name)
            .collect();
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{SELECT} WHERE tenant_id IS NULL AND (action = $1) = $2
               AND (requester_id = $3 OR action = ANY ($4) OR $5)
               AND ($6::text IS NULL OR status = $6)
               AND ($7::uuid IS NULL OR id < $7)
             ORDER BY id DESC LIMIT $8"
        )))
        .bind(Elevation::NAME)
        .bind(kind == Kind::Access)
        .bind(actor.user_id())
        .bind(decidable)
        .bind(permissions.contains(&Permission::PlatformAccessManage))
        .bind(status.map(Status::as_str))
        .bind(before)
        .bind(limit + 1)
        .fetch_all(&mut **tx)
        .await
        .map_err(db_err)?;
        let rows = rows.into_iter().map(Approval::from).collect();
        Ok(Page::from_overfetch(rows, limit, |a: &Approval| a.id))
    }
}

/// Withdraw an own request. `NOT_FOUND` for one of somebody else.
pub async fn cancel(
    tx: &mut PlatformTx,
    requester: &PlatformActor,
    kind: Kind,
    id: Uuid,
) -> Result<Approval, Error> {
    let approval = lock(tx, kind, id).await?;
    requester
        .require(tx, Permission::PlatformApprovalRequest)
        .await?;
    if approval.requested_by.id != requester.user_id() {
        return Err(ErrorCode::NotFound.into());
    }
    require_open(&approval)?;
    decide(tx, id, Status::Cancelled, None, None).await?;
    fetch(tx, id).await
}

/// Close requests that nobody decided about in time, with an audit entry each. They cannot be
/// approved any more even before this ran. Returns how many were closed.
pub async fn expire_due(pool: &PgPool) -> Result<usize, Error> {
    let mut tx = platform_tx(pool, PlatformAccess::ApprovalExpiry).await?;
    let closed: Vec<(Uuid, String)> = sqlx::query_as(
        "UPDATE approvals SET status = 'expired', decided_at = clock_timestamp()
         WHERE id IN (SELECT id FROM approvals
                      WHERE status = 'pending' AND expires_at <= clock_timestamp()
                        AND tenant_id IS NULL
                      ORDER BY id LIMIT 100 FOR UPDATE SKIP LOCKED)
         RETURNING id, action",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    for (id, action) in &closed {
        let kind = Kind::of(action);
        let mut entry = NewAuditEntry::new(ActorType::System, kind.audit_action("expired"))
            .resource(kind.resource_type(), Some(&kind.display_id(*id)));
        entry.metadata = json!({ "action": action });
        audit::insert(&mut *tx, &entry).await.map_err(Error::from)?;
    }
    tx.commit().await?;
    Ok(closed.len())
}

/// Requests for temporary rights have routes of their own. To the routes of the other kind they
/// do not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Action,
    Access,
}

impl Kind {
    pub fn of(action: &str) -> Self {
        if action == Elevation::NAME {
            Kind::Access
        } else {
            Kind::Action
        }
    }

    pub const fn id_prefix(self) -> IdPrefix {
        match self {
            Kind::Action => IdPrefix::Approval,
            Kind::Access => IdPrefix::AccessRequest,
        }
    }

    pub fn display_id(self, id: Uuid) -> String {
        PrefixedId::from_uuid(self.id_prefix(), id).to_string()
    }

    /// In the audit log.
    pub const fn resource_type(self) -> &'static str {
        match self {
            Kind::Action => "approval",
            Kind::Access => "access_request",
        }
    }

    /// Name of a transition in the audit log, such as `approval.rejected`.
    pub fn audit_action(self, transition: &str) -> String {
        format!("{}.{transition}", self.resource_type())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Approved,
    Rejected,
    Cancelled,
    Expired,
}

impl Status {
    pub const ALL: &'static [Status] = &[
        Status::Pending,
        Status::Approved,
        Status::Rejected,
        Status::Cancelled,
        Status::Expired,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Approved => "approved",
            Status::Rejected => "rejected",
            Status::Cancelled => "cancelled",
            Status::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|v| v.as_str() == s)
    }
}

/// An account as shown to platform staff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: Uuid,
    pub name: String,
    pub email: String,
}

impl Person {
    /// From columns of a `LEFT JOIN`.
    pub(crate) fn joined(
        id: Option<Uuid>,
        name: Option<String>,
        email: Option<String>,
    ) -> Option<Self> {
        Some(Self {
            id: id?,
            name: name?,
            email: email?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Approval {
    pub id: Uuid,
    pub action: String,
    pub payload: Value,
    /// Why it was requested.
    pub reason: String,
    pub requested_by: Person,
    /// See [`Status`]. `expired` as soon as the time is over.
    pub status: String,
    /// Who approved or rejected it.
    pub decided_by: Option<Person>,
    pub decision_reason: Option<String>,
    pub decided_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    action: String,
    payload: Value,
    reason: String,
    status: String,
    decision_reason: Option<String>,
    decided_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    requester_id: Uuid,
    requester_name: String,
    requester_email: String,
    decider_id: Option<Uuid>,
    decider_name: Option<String>,
    decider_email: Option<String>,
}

impl From<Row> for Approval {
    fn from(r: Row) -> Self {
        Self {
            id: r.id,
            action: r.action,
            payload: r.payload,
            reason: r.reason,
            requested_by: Person {
                id: r.requester_id,
                name: r.requester_name,
                email: r.requester_email,
            },
            status: r.status,
            decided_by: Person::joined(r.decider_id, r.decider_name, r.decider_email),
            decision_reason: r.decision_reason,
            decided_at: r.decided_at,
            created_at: r.created_at,
            expires_at: r.expires_at,
        }
    }
}

/// Filters go after it. The status is the one that is shown, with overdue requests expired.
const SELECT: &str = "SELECT * FROM (
        SELECT a.id, a.action, a.payload, a.reason, a.decision_reason, a.decided_at,
               a.created_at, a.expires_at, a.tenant_id,
               CASE WHEN a.status = 'pending' AND a.expires_at <= clock_timestamp()
                    THEN 'expired' ELSE a.status END AS status,
               r.id AS requester_id, r.name AS requester_name, r.email AS requester_email,
               d.id AS decider_id, d.name AS decider_name, d.email AS decider_email
        FROM approvals a
        JOIN users r ON r.id = a.requested_by
        LEFT JOIN users d ON d.id = coalesce(a.approved_by, a.rejected_by)) x";

async fn fetch(tx: &mut PlatformTx, id: Uuid) -> Result<Approval, Error> {
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE id = $1 AND tenant_id IS NULL"
    )))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    row.map(Approval::from)
        .ok_or_else(|| ErrorCode::NotFound.into())
}

/// Waits for a decision that is being made, and then shows its result.
async fn lock(tx: &mut PlatformTx, kind: Kind, id: Uuid) -> Result<Approval, Error> {
    let action: Option<String> = sqlx::query_scalar(
        "SELECT action FROM approvals WHERE id = $1 AND tenant_id IS NULL FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    if action.is_none_or(|a| Kind::of(&a) != kind) {
        return Err(ErrorCode::NotFound.into());
    }
    fetch(tx, id).await
}

fn require_open(approval: &Approval) -> Result<(), Error> {
    if approval.status == Status::Pending.as_str() {
        return Ok(());
    }
    Err(Error::new(ErrorCode::ApprovalClosed).with_details(json!({ "status": approval.status })))
}

/// Record the end of a request that is locked and open.
async fn decide(
    tx: &mut PlatformTx,
    id: Uuid,
    status: Status,
    by: Option<&PlatformActor>,
    reason: Option<&str>,
) -> Result<(), Error> {
    let changed = sqlx::query(
        "UPDATE approvals
         SET status = $2, decided_at = clock_timestamp(), decision_reason = $4,
             approved_by = CASE WHEN $2 = 'approved' THEN $3 END,
             rejected_by = CASE WHEN $2 = 'rejected' THEN $3 END
         WHERE id = $1 AND status = 'pending' AND expires_at > clock_timestamp()",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(by.map(PlatformActor::user_id))
    .bind(reason)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    if changed == 1 {
        return Ok(());
    }
    // It was open a moment ago, so its time just ended.
    Err(Error::new(ErrorCode::ApprovalClosed)
        .with_details(json!({ "status": Status::Expired.as_str() })))
}

pub(crate) fn conflict(reason: &str) -> Error {
    Error::new(ErrorCode::Conflict).with_details(json!({ "reason": reason }))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Named<const N: usize>;

    macro_rules! action {
        ($n:literal, $name:literal, $permission:expr) => {
            impl ApprovalAction for Named<$n> {
                const NAME: &'static str = $name;
                const REQUEST: Permission = $permission;
                const APPROVE: Permission = Permission::PlatformTenantManage;
                type Payload = Value;
                async fn execute(
                    &self,
                    _: &mut PlatformTx,
                    _: &Approval,
                    _: Value,
                ) -> Result<(), Error> {
                    Ok(())
                }
            }
        };
    }
    action!(0, "tenant.rename", Permission::PlatformTenantManage);
    action!(1, "Tenant rename", Permission::PlatformTenantManage);
    action!(2, "tenant.other", Permission::UserManage);

    #[test]
    fn a_well_formed_action_is_accepted() {
        let registry = ApprovalRegistry::new().with(Named::<0>);
        assert_eq!(
            registry.approve_permission("tenant.rename"),
            Permission::PlatformTenantManage
        );
        assert_eq!(
            registry.approve_permission("gone"),
            Permission::PlatformAccessManage
        );
    }

    #[test]
    #[should_panic(expected = "registered twice")]
    fn names_are_unique() {
        let _ = ApprovalRegistry::new().with(Named::<0>).with(Named::<0>);
    }

    #[test]
    #[should_panic(expected = "not an action name")]
    fn names_are_well_formed() {
        let _ = ApprovalRegistry::new().with(Named::<1>);
    }

    #[test]
    #[should_panic(expected = "platform permissions")]
    fn tenant_permissions_are_refused() {
        let _ = ApprovalRegistry::new().with(Named::<2>);
    }

    #[test]
    fn statuses_round_trip() {
        for s in Status::ALL {
            assert_eq!(Status::parse(s.as_str()), Some(*s));
        }
        assert_eq!(Status::parse("open"), None);
    }
}
