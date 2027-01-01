//! Temporary `platform_admin` rights for platform staff.
//!
//! A grant comes from a request that a platform owner approved (see [`crate::approvals`]) and
//! counts in [`PlatformActor`], which every request loads from the database. So it works and ends
//! at once in all sessions of its holder. It ends by itself, when it is revoked, and for good when
//! its holder loses a platform role or the account is disabled.
//!
//! `platform_admin` holds neither `platform.access.manage` nor any other way to more access, so a
//! grant cannot be used to get another one.

use std::ops::RangeInclusive;

use rustwa_core::{Error, ErrorCode, new_uuid};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::approvals::{Approval, ApprovalAction, ApprovalRegistry, Person, conflict};
use crate::{Page, Permission, PlatformActor, PlatformRole, PlatformTx, db_err};

/// The database allows at most the upper end.
pub const DURATION_MINUTES: RangeInclusive<i32> = 15..=240;
/// The only role that can be held temporarily.
pub const ROLE: PlatformRole = PlatformRole::Admin;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElevationPayload {
    pub role: String,
    /// Counted from the approval.
    pub duration_minutes: i32,
}

/// The action behind a request for temporary rights.
pub struct Elevation;

impl ApprovalAction for Elevation {
    // Also in the migrations.
    const NAME: &'static str = "platform.access.elevate";
    const REQUEST: Permission = Permission::PlatformApprovalRequest;
    const APPROVE: Permission = Permission::PlatformAccessManage;
    type Payload = ElevationPayload;

    async fn execute(
        &self,
        tx: &mut PlatformTx,
        approval: &Approval,
        payload: ElevationPayload,
    ) -> Result<(), Error> {
        if payload.role != ROLE.as_str() || !DURATION_MINUTES.contains(&payload.duration_minutes) {
            return Err(conflict("payload_outdated"));
        }
        let user_id = approval.requested_by.id;
        require_not_elevated(tx, user_id).await?;
        sqlx::query(
            "INSERT INTO access_grants
                (id, approval_id, user_id, role, reason, granted_by, starts_at, expires_at)
             SELECT $1, $2, $3, $4, $5, $6, t, t + make_interval(mins => $7)
             FROM (SELECT clock_timestamp() AS t) x",
        )
        .bind(new_uuid())
        .bind(approval.id)
        .bind(user_id)
        .bind(ROLE.as_str())
        .bind(&approval.reason)
        .bind(approval.decided_by.as_ref().map(|p| p.id))
        .bind(payload.duration_minutes)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

/// `CONFLICT` for somebody who has these rights already. That also keeps grants from being
/// strung together into longer ones: the next can be requested after the last has ended.
async fn require_not_elevated(tx: &mut PlatformTx, user_id: Uuid) -> Result<(), Error> {
    let (permanent, temporary): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM platform_memberships
                        WHERE user_id = $1 AND role IN ('platform_owner', 'platform_admin')),
                EXISTS (SELECT 1 FROM access_grants
                        WHERE user_id = $1 AND revoked_at IS NULL
                          AND expires_at > clock_timestamp())",
    )
    .bind(user_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    if permanent {
        return Err(conflict("already_has_role"));
    }
    if temporary {
        return Err(conflict("already_elevated"));
    }
    Ok(())
}

/// Ask for temporary rights. Run [`crate::approvals::expire_due`] before: an old request that is
/// still open stands in the way of a new one.
pub async fn request(
    registry: &ApprovalRegistry,
    tx: &mut PlatformTx,
    actor: &PlatformActor,
    duration_minutes: i32,
    reason: &str,
) -> Result<Approval, Error> {
    if !DURATION_MINUTES.contains(&duration_minutes) {
        return Err(Error::validation(
            json!({ "duration_minutes": "out_of_range" }),
        ));
    }
    require_not_elevated(tx, actor.user_id()).await?;
    let payload = ElevationPayload {
        role: ROLE.as_str().to_owned(),
        duration_minutes,
    };
    registry
        .request::<Elevation>(tx, actor, &payload, reason)
        .await
}

#[derive(Debug, Clone)]
pub struct AccessGrant {
    pub id: Uuid,
    /// The approved request.
    pub approval_id: Uuid,
    pub user: Person,
    pub role: String,
    pub reason: String,
    pub granted_by: Option<Person>,
    /// `active`, `revoked`, or `expired`.
    pub status: String,
    pub starts_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub revoked_at: Option<OffsetDateTime>,
    /// `None` with a `revoked_at`: ended together with a platform role or the account.
    pub revoked_by: Option<Person>,
    pub revoke_reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    approval_id: Uuid,
    role: String,
    reason: String,
    status: String,
    starts_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    revoked_at: Option<OffsetDateTime>,
    revoke_reason: Option<String>,
    user_id: Uuid,
    user_name: String,
    user_email: String,
    granter_id: Option<Uuid>,
    granter_name: Option<String>,
    granter_email: Option<String>,
    revoker_id: Option<Uuid>,
    revoker_name: Option<String>,
    revoker_email: Option<String>,
}

impl From<Row> for AccessGrant {
    fn from(r: Row) -> Self {
        Self {
            id: r.id,
            approval_id: r.approval_id,
            user: Person {
                id: r.user_id,
                name: r.user_name,
                email: r.user_email,
            },
            role: r.role,
            reason: r.reason,
            granted_by: Person::joined(r.granter_id, r.granter_name, r.granter_email),
            status: r.status,
            starts_at: r.starts_at,
            expires_at: r.expires_at,
            revoked_at: r.revoked_at,
            revoked_by: Person::joined(r.revoker_id, r.revoker_name, r.revoker_email),
            revoke_reason: r.revoke_reason,
        }
    }
}

const SELECT: &str = "SELECT * FROM (
        SELECT g.id, g.approval_id, g.role, g.reason, g.starts_at, g.expires_at, g.revoked_at,
               g.revoke_reason,
               CASE WHEN g.revoked_at IS NOT NULL THEN 'revoked'
                    WHEN g.expires_at <= clock_timestamp() THEN 'expired'
                    ELSE 'active' END AS status,
               u.id AS user_id, u.name AS user_name, u.email AS user_email,
               b.id AS granter_id, b.name AS granter_name, b.email AS granter_email,
               r.id AS revoker_id, r.name AS revoker_name, r.email AS revoker_email
        FROM access_grants g
        JOIN users u ON u.id = g.user_id
        LEFT JOIN users b ON b.id = g.granted_by
        LEFT JOIN users r ON r.id = g.revoked_by) x";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantStatus {
    Active,
    Revoked,
    Expired,
}

impl GrantStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            GrantStatus::Active => "active",
            GrantStatus::Revoked => "revoked",
            GrantStatus::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Active, Self::Revoked, Self::Expired]
            .into_iter()
            .find(|v| v.as_str() == s)
    }
}

/// Grants, newest first: all of them for owners, their own for everybody else.
pub async fn list(
    tx: &mut PlatformTx,
    actor: &PlatformActor,
    status: Option<GrantStatus>,
    before: Option<Uuid>,
    limit: i64,
) -> Result<Page<AccessGrant>, Error> {
    let all = actor
        .permissions()
        .contains(&Permission::PlatformAccessManage);
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{SELECT} WHERE ($1 OR user_id = $2) AND ($3::text IS NULL OR status = $3)
           AND ($4::uuid IS NULL OR id < $4)
         ORDER BY id DESC LIMIT $5"
    )))
    .bind(all)
    .bind(actor.user_id())
    .bind(status.map(GrantStatus::as_str))
    .bind(before)
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    let rows = rows.into_iter().map(AccessGrant::from).collect();
    Ok(Page::from_overfetch(rows, limit, |g: &AccessGrant| g.id))
}

async fn fetch(tx: &mut PlatformTx, id: Uuid) -> Result<AccessGrant, Error> {
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!("{SELECT} WHERE id = $1")))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
    row.map(AccessGrant::from)
        .ok_or_else(|| ErrorCode::NotFound.into())
}

/// End a grant now. Owners can end any, others only their own; a foreign one is `NOT_FOUND` for
/// them. An action that is being carried out under the grant finishes first.
pub async fn revoke(
    tx: &mut PlatformTx,
    actor: &PlatformActor,
    id: Uuid,
    reason: Option<&str>,
) -> Result<AccessGrant, Error> {
    // Not the temporary rights: those rows are about to be locked more strongly.
    let now = PlatformActor::load_permanent_locked(tx, actor.user_id())
        .await?
        .ok_or(ErrorCode::Forbidden)?;
    let owner = now
        .permissions()
        .contains(&Permission::PlatformAccessManage);
    let holder: Option<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM access_grants WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_err)?;
    if holder.is_none_or(|h| !owner && h != actor.user_id()) {
        return Err(ErrorCode::NotFound.into());
    }
    let ended = sqlx::query(
        "UPDATE access_grants
         SET revoked_at = clock_timestamp(), revoked_by = $2, revoke_reason = $3
         WHERE id = $1 AND revoked_at IS NULL AND expires_at > clock_timestamp()",
    )
    .bind(id)
    .bind(actor.user_id())
    .bind(reason)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?
    .rows_affected();
    if ended == 0 {
        return Err(conflict("already_ended"));
    }
    fetch(tx, id).await
}
