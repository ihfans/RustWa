//! Requests that a second person decides about.

use axum::extract::{Path, Query, State};
use http::Method;
use rustwa_auth::with_meta;
use rustwa_core::IdPrefix;
use rustwa_storage::audit::{self, ActorType, NewAuditEntry};
use rustwa_tenancy::approvals::{self, ApprovalRegistry, Kind, Status};
use rustwa_tenancy::{Permission, PlatformAccess, PlatformActor, PlatformTx, platform_tx};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use super::parse_reason;
use crate::access::{Access, ApiRoutes, PlatformAuth, display_id};
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta, Paging, invalid_field, paged, parse_id};
use crate::{ApiError, ApiResponse, AppState};

pub fn routes(state: &AppState) -> ApiRoutes {
    let own = Access::Platform(Permission::PlatformApprovalRequest);
    let decide = Access::Platform(Permission::PlatformApprovalDecide).with_step_up();
    ApiRoutes::new(state.clone())
        .route(Method::GET, "/admin/v1/approvals", own, list)
        .route(
            Method::POST,
            "/admin/v1/approvals/{id}/approve",
            decide,
            approve,
        )
        .route(
            Method::POST,
            "/admin/v1/approvals/{id}/reject",
            decide,
            reject,
        )
        .route(
            Method::POST,
            "/admin/v1/approvals/{id}/cancel",
            own.with_step_up(),
            cancel,
        )
}

/// A member of the platform staff.
#[derive(Debug, Serialize, ToSchema)]
pub struct StaffMember {
    #[schema(example = "usr_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    pub name: String,
    pub email: String,
}

impl From<approvals::Person> for StaffMember {
    fn from(p: approvals::Person) -> Self {
        Self {
            id: display_id(IdPrefix::User, p.id),
            name: p.name,
            email: p.email,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Approval {
    #[schema(example = "apr_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    /// What is going to happen. Stable name.
    pub action: String,
    /// With what. Exactly this is executed after the approval.
    #[schema(value_type = Object)]
    pub payload: Value,
    /// Why, in the words of the requester.
    pub reason: String,
    /// `pending` | `approved` | `rejected` | `cancelled` | `expired`
    pub status: String,
    pub requested_by: StaffMember,
    /// Who approved or rejected it.
    pub decided_by: Option<StaffMember>,
    pub decision_reason: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub decided_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// An open request ends here.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// Whether you may approve or reject it.
    pub can_decide: bool,
    /// Whether it is your own open request, which you can withdraw.
    pub can_cancel: bool,
}

impl Approval {
    pub(super) fn new(
        registry: &ApprovalRegistry,
        actor: &PlatformActor,
        a: approvals::Approval,
    ) -> Self {
        Self {
            can_decide: registry.can_decide(actor, &a),
            can_cancel: a.status == Status::Pending.as_str()
                && a.requested_by.id == actor.user_id(),
            id: Kind::of(&a.action).display_id(a.id),
            action: a.action,
            payload: a.payload,
            reason: a.reason,
            status: a.status,
            requested_by: a.requested_by.into(),
            decided_by: a.decided_by.map(StaffMember::from),
            decision_reason: a.decision_reason,
            decided_at: a.decided_at,
            created_at: a.created_at,
            expires_at: a.expires_at,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct StatusFilter {
    status: Option<String>,
}

impl StatusFilter {
    /// The value, read by `parse`. Empty means no filter.
    pub(super) fn parse<T>(&self, parse: fn(&str) -> Option<T>) -> Result<Option<T>, ApiError> {
        match self.status.as_deref() {
            None | Some("") => Ok(None),
            Some(raw) => parse(raw).map(Some).ok_or_else(|| invalid_field("status")),
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ApproveRequest {
    /// Optional note. At most 500 characters on a single line.
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RejectRequest {
    /// Shown to the requester. 1 to 500 characters on a single line.
    pub reason: String,
}

/// An optional reason; blank counts as none.
pub(super) fn parse_optional_reason(raw: Option<&str>) -> Result<Option<&str>, ApiError> {
    raw.filter(|r| !r.trim().is_empty())
        .map(parse_reason)
        .transpose()
}

/// Requests that you made or may decide about, newest first. Requests for temporary rights are
/// in `/admin/v1/access-requests`.
#[utoipa::path(
    get, path = "/admin/v1/approvals", tag = "admin", security(("session" = [])),
    params(
        ("status" = Option<String>, Query, description = "`pending`, `approved`, `rejected`, `cancelled` or `expired`"),
        ("limit" = Option<i64>, Query, description = "1 to 100, default 50"),
        ("cursor" = Option<String>, Query, description = "`next_cursor` of the previous page")
    ),
    responses(
        (status = 200, description = "Requests", body = ApiResponse<Vec<Approval>>),
        (status = 403, description = "FORBIDDEN", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    PlatformAuth(actor): PlatformAuth,
    paging: Paging,
    Query(filter): Query<StatusFilter>,
) -> Result<ApiResponse<Vec<Approval>>, ApiError> {
    let registry = state.approvals();
    let status = filter.parse(Status::parse)?;
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
    let page = registry
        .list(
            &mut tx,
            &actor,
            Kind::Action,
            status,
            paging.cursor,
            paging.limit,
        )
        .await?;
    tx.commit().await?;
    Ok(paged(page, |a| Approval::new(registry, &actor, a)))
}

/// Approve a request of somebody else. The action is carried out at once; if that fails, the
/// request stays open.
#[utoipa::path(
    post, path = "/admin/v1/approvals/{id}/approve", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Request ID (`apr_...`)")),
    request_body = ApproveRequest,
    responses(
        (status = 200, description = "Approved and carried out", body = ApiResponse<Approval>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN / SELF_APPROVAL_FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 409, description = "APPROVAL_CLOSED: already decided, withdrawn or expired / CONFLICT: the requester lost the right to ask, or the action no longer fits", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn approve(
    State(state): State<AppState>,
    auth: PlatformAuth,
    meta: Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<ApproveRequest>,
) -> Result<ApiResponse<Approval>, ApiError> {
    let id = parse_id(Kind::Action.id_prefix(), &id)?;
    let reason = parse_optional_reason(body.reason.as_deref())?;
    decide(
        &state,
        &auth,
        &meta,
        Kind::Action,
        id,
        Decision::Approve(reason),
    )
    .await
}

/// Turn down a request of somebody else.
#[utoipa::path(
    post, path = "/admin/v1/approvals/{id}/reject", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Request ID (`apr_...`)")),
    request_body = RejectRequest,
    responses(
        (status = 200, description = "Rejected", body = ApiResponse<Approval>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN / SELF_APPROVAL_FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 409, description = "APPROVAL_CLOSED", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn reject(
    State(state): State<AppState>,
    auth: PlatformAuth,
    meta: Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<RejectRequest>,
) -> Result<ApiResponse<Approval>, ApiError> {
    let id = parse_id(Kind::Action.id_prefix(), &id)?;
    let reason = parse_reason(&body.reason)?;
    decide(
        &state,
        &auth,
        &meta,
        Kind::Action,
        id,
        Decision::Reject(reason),
    )
    .await
}

/// Withdraw your own open request.
#[utoipa::path(
    post, path = "/admin/v1/approvals/{id}/cancel", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Request ID (`apr_...`)")),
    responses(
        (status = 200, description = "Withdrawn", body = ApiResponse<Approval>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND: also for a request of somebody else", body = ErrorEnvelope),
        (status = 409, description = "APPROVAL_CLOSED", body = ErrorEnvelope)
    )
)]
pub async fn cancel(
    State(state): State<AppState>,
    auth: PlatformAuth,
    meta: Meta,
    Path(id): Path<String>,
) -> Result<ApiResponse<Approval>, ApiError> {
    let id = parse_id(Kind::Action.id_prefix(), &id)?;
    decide(&state, &auth, &meta, Kind::Action, id, Decision::Cancel).await
}

#[derive(Clone, Copy)]
pub(super) enum Decision<'a> {
    Approve(Option<&'a str>),
    Reject(&'a str),
    Cancel,
}

/// End a request in one transaction with its audit entry, and with its action if approved.
pub(super) async fn decide(
    state: &AppState,
    PlatformAuth(actor): &PlatformAuth,
    meta: &Meta,
    kind: Kind,
    id: Uuid,
    decision: Decision<'_>,
) -> Result<ApiResponse<Approval>, ApiError> {
    let registry = state.approvals();
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(actor)).await?;
    let approval = match decision {
        Decision::Approve(reason) => registry.approve(&mut tx, actor, kind, id, reason).await?,
        Decision::Reject(reason) => registry.reject(&mut tx, actor, kind, id, reason).await?,
        Decision::Cancel => approvals::cancel(&mut tx, actor, kind, id).await?,
    };
    // Named after the status: approved, rejected, or cancelled.
    let mut entry = audit_entry(meta, actor, &approval, &approval.status);
    entry.reason.clone_from(&approval.decision_reason);
    audit::insert(&mut *tx, &entry).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(Approval::new(registry, actor, approval)))
}

/// Record a new request in the audit log. Call it last before the commit, in the transaction that
/// made the request.
pub(crate) async fn requested(
    tx: &mut PlatformTx,
    meta: &Meta,
    actor: &PlatformActor,
    approval: &approvals::Approval,
) -> Result<(), ApiError> {
    let mut entry = audit_entry(meta, actor, approval, "requested");
    entry.reason = Some(approval.reason.clone());
    audit::insert(&mut **tx, &entry).await?;
    Ok(())
}

fn audit_entry(
    Meta(meta): &Meta,
    actor: &PlatformActor,
    approval: &approvals::Approval,
    transition: &str,
) -> NewAuditEntry {
    let kind = Kind::of(&approval.action);
    let entry = meta
        .audit(
            ActorType::PlatformUser,
            Some(display_id(IdPrefix::User, actor.user_id())),
            &kind.audit_action(transition),
        )
        .resource(kind.resource_type(), Some(&kind.display_id(approval.id)));
    let entry = with_meta(entry, "action", approval.action.as_str().into());
    let entry = with_meta(entry, "payload", approval.payload.clone());
    let requester = display_id(IdPrefix::User, approval.requested_by.id);
    with_meta(entry, "requested_by", requester.into())
}
