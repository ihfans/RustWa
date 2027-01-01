//! Temporary `platform_admin` rights: asking for them, deciding about them, ending them.

use axum::extract::{Path, Query, State};
use http::{Method, StatusCode};
use rustwa_auth::with_meta;
use rustwa_core::IdPrefix;
use rustwa_storage::audit::{self, ActorType};
use rustwa_tenancy::access_grants::{self, GrantStatus};
use rustwa_tenancy::approvals::{self, Kind, Status};
use rustwa_tenancy::{Permission, PlatformAccess, platform_tx};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::approvals::{
    Approval, ApproveRequest, Decision, RejectRequest, StaffMember, StatusFilter, decide,
    parse_optional_reason, requested,
};
use super::parse_reason;
use crate::access::{Access, ApiRoutes, PlatformAuth, display_id};
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta, Paging, paged, parse_id};
use crate::{ApiError, ApiResponse, AppState};

pub fn routes(state: &AppState) -> ApiRoutes {
    let own = Access::Platform(Permission::PlatformApprovalRequest);
    let manage = Access::Platform(Permission::PlatformAccessManage).with_step_up();
    ApiRoutes::new(state.clone())
        .route(Method::GET, "/admin/v1/access-requests", own, list)
        .route(
            Method::POST,
            "/admin/v1/access-requests",
            own.with_step_up(),
            create,
        )
        .route(
            Method::POST,
            "/admin/v1/access-requests/{id}/approve",
            manage,
            approve,
        )
        .route(
            Method::POST,
            "/admin/v1/access-requests/{id}/reject",
            manage,
            reject,
        )
        .route(
            Method::POST,
            "/admin/v1/access-requests/{id}/cancel",
            own.with_step_up(),
            cancel,
        )
        .route(Method::GET, "/admin/v1/access-grants", own, list_grants)
        // Holders end their own grants here too, so the handler tells owners apart.
        .route(
            Method::POST,
            "/admin/v1/access-grants/{id}/revoke",
            own.with_step_up(),
            revoke,
        )
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessGrant {
    #[schema(example = "agr_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    /// The approved request (`arq_...`).
    pub request_id: String,
    pub user: StaffMember,
    /// `platform_admin`
    pub role: String,
    pub reason: String,
    /// `active` | `revoked` | `expired`
    pub status: String,
    pub granted_by: Option<StaffMember>,
    #[serde(with = "time::serde::rfc3339")]
    pub starts_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
    /// `null` for a revoked grant that ended together with a platform role or the account.
    pub revoked_by: Option<StaffMember>,
    pub revoke_reason: Option<String>,
}

impl From<access_grants::AccessGrant> for AccessGrant {
    fn from(g: access_grants::AccessGrant) -> Self {
        Self {
            id: display_id(IdPrefix::AccessGrant, g.id),
            request_id: Kind::Access.display_id(g.approval_id),
            user: g.user.into(),
            role: g.role,
            reason: g.reason,
            status: g.status,
            granted_by: g.granted_by.map(StaffMember::from),
            starts_at: g.starts_at,
            expires_at: g.expires_at,
            revoked_at: g.revoked_at,
            revoked_by: g.revoked_by.map(StaffMember::from),
            revoke_reason: g.revoke_reason,
        }
    }
}

/// Requests for temporary rights, newest first: all of them for platform owners, your own
/// otherwise.
#[utoipa::path(
    get, path = "/admin/v1/access-requests", tag = "admin", security(("session" = [])),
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
            Kind::Access,
            status,
            paging.cursor,
            paging.limit,
        )
        .await?;
    tx.commit().await?;
    Ok(paged(page, |a| Approval::new(registry, &actor, a)))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct AccessRequest {
    /// How long the rights are needed, counted from the approval. 15 to 240.
    #[schema(minimum = 15, maximum = 240, example = 60)]
    pub duration_minutes: i32,
    /// Shown to the approver and recorded in the audit log. 1 to 500 characters on a single line.
    pub reason: String,
}

/// Ask for the rights of `platform_admin` for a while. A platform owner decides within 24 hours.
/// One request can be open at a time, and none can be made while a grant is active.
#[utoipa::path(
    post, path = "/admin/v1/access-requests", tag = "admin", security(("session" = [])),
    request_body = AccessRequest,
    responses(
        (status = 201, description = "Requested", body = ApiResponse<Approval>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `already_requested`, `already_elevated` or `already_has_role`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    PlatformAuth(actor): PlatformAuth,
    meta: Meta,
    ApiJson(body): ApiJson<AccessRequest>,
) -> Result<ApiResponse<Approval>, ApiError> {
    let reason = parse_reason(&body.reason)?;
    let registry = state.approvals();
    approvals::expire_due(state.pool()).await?;
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
    let approval =
        access_grants::request(registry, &mut tx, &actor, body.duration_minutes, reason).await?;
    requested(&mut tx, &meta, &actor, &approval).await?;
    tx.commit().await?;
    let data = Approval::new(registry, &actor, approval);
    Ok(ApiResponse::ok(data).with_status(StatusCode::CREATED))
}

/// Grant temporary rights to somebody else. They count from now on, in the sessions that the
/// person already has.
#[utoipa::path(
    post, path = "/admin/v1/access-requests/{id}/approve", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Request ID (`arq_...`)")),
    request_body = ApproveRequest,
    responses(
        (status = 200, description = "Granted", body = ApiResponse<Approval>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN / SELF_APPROVAL_FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 409, description = "APPROVAL_CLOSED: already decided, withdrawn or expired / CONFLICT: the requester is no longer platform staff, or has the rights already", body = ErrorEnvelope),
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
    let id = parse_id(Kind::Access.id_prefix(), &id)?;
    let reason = parse_optional_reason(body.reason.as_deref())?;
    decide(
        &state,
        &auth,
        &meta,
        Kind::Access,
        id,
        Decision::Approve(reason),
    )
    .await
}

/// Turn down a request for temporary rights.
#[utoipa::path(
    post, path = "/admin/v1/access-requests/{id}/reject", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Request ID (`arq_...`)")),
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
    let id = parse_id(Kind::Access.id_prefix(), &id)?;
    let reason = parse_reason(&body.reason)?;
    decide(
        &state,
        &auth,
        &meta,
        Kind::Access,
        id,
        Decision::Reject(reason),
    )
    .await
}

/// Withdraw your own open request.
#[utoipa::path(
    post, path = "/admin/v1/access-requests/{id}/cancel", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Request ID (`arq_...`)")),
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
    let id = parse_id(Kind::Access.id_prefix(), &id)?;
    decide(&state, &auth, &meta, Kind::Access, id, Decision::Cancel).await
}

/// Temporary rights that were granted, newest first: all of them for platform owners, your own
/// otherwise.
#[utoipa::path(
    get, path = "/admin/v1/access-grants", tag = "admin", security(("session" = [])),
    params(
        ("status" = Option<String>, Query, description = "`active`, `revoked` or `expired`"),
        ("limit" = Option<i64>, Query, description = "1 to 100, default 50"),
        ("cursor" = Option<String>, Query, description = "`next_cursor` of the previous page")
    ),
    responses(
        (status = 200, description = "Grants", body = ApiResponse<Vec<AccessGrant>>),
        (status = 403, description = "FORBIDDEN", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn list_grants(
    State(state): State<AppState>,
    PlatformAuth(actor): PlatformAuth,
    paging: Paging,
    Query(filter): Query<StatusFilter>,
) -> Result<ApiResponse<Vec<AccessGrant>>, ApiError> {
    let status = filter.parse(GrantStatus::parse)?;
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
    let page = access_grants::list(&mut tx, &actor, status, paging.cursor, paging.limit).await?;
    tx.commit().await?;
    Ok(paged(page, AccessGrant::from))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RevokeRequest {
    /// Optional note. At most 500 characters on a single line.
    pub reason: Option<String>,
}

/// End temporary rights now. Platform owners can end any, others their own.
#[utoipa::path(
    post, path = "/admin/v1/access-grants/{id}/revoke", tag = "admin", security(("session" = [])),
    params(("id" = String, Path, description = "Grant ID (`agr_...`)")),
    request_body = RevokeRequest,
    responses(
        (status = 200, description = "Revoked", body = ApiResponse<AccessGrant>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND: also for a grant of somebody else", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `already_ended`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn revoke(
    State(state): State<AppState>,
    PlatformAuth(actor): PlatformAuth,
    Meta(meta): Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<RevokeRequest>,
) -> Result<ApiResponse<AccessGrant>, ApiError> {
    let id = parse_id(IdPrefix::AccessGrant, &id)?;
    let reason = parse_optional_reason(body.reason.as_deref())?;
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
    let grant = AccessGrant::from(access_grants::revoke(&mut tx, &actor, id, reason).await?);
    let entry = meta
        .audit(
            ActorType::PlatformUser,
            Some(display_id(IdPrefix::User, actor.user_id())),
            "access_grant.revoked",
        )
        .resource("access_grant", Some(&grant.id));
    let entry = with_meta(entry, "user_id", grant.user.id.as_str().into());
    let mut entry = with_meta(entry, "access_request_id", grant.request_id.as_str().into());
    entry.reason = reason.map(str::to_owned);
    audit::insert(&mut *tx, &entry).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(grant))
}
