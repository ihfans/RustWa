//! How long the active tenant keeps messages.

use axum::extract::State;
use http::Method;
use rustwa_auth::with_meta;
use rustwa_core::IdPrefix;
use rustwa_storage::audit;
use rustwa_tenancy::retention::{self, RetentionChanges};
use rustwa_tenancy::{Permission, tenant_tx};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::access::{Access, ApiRoutes, CurrentSession, TenantAuth, display_id};
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta};
use crate::{ApiError, ApiResponse, AppState};

const PATH: &str = "/v1/retention/settings";

pub fn routes(state: &AppState) -> ApiRoutes {
    let rule = Access::SessionTenant(Permission::SecurityManage);
    ApiRoutes::new(state.clone())
        .route(Method::GET, PATH, rule, get)
        .route(Method::PATCH, PATH, rule.with_step_up(), update)
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RetentionSettings {
    /// Days that message contents, contact names and files are kept.
    #[schema(example = 90)]
    pub contents_days: i32,
    /// Days that messages are kept at all, with number, status and times.
    #[schema(example = 730)]
    pub metadata_days: i32,
    /// Nothing is removed before this time. Workspaces that existed before messages were removed
    /// at all get 30 days to choose their periods. `null` when it has passed.
    #[serde(with = "time::serde::rfc3339::option")]
    pub deletion_starts_at: Option<OffsetDateTime>,
}

impl From<retention::Retention> for RetentionSettings {
    fn from(r: retention::Retention) -> Self {
        Self {
            contents_days: r.contents_days,
            metadata_days: r.metadata_days,
            deletion_starts_at: r.deletion_starts_at,
        }
    }
}

/// Only the fields that are present change.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRetentionSettingsRequest {
    /// 1 to 3650, and not more than `metadata_days`.
    pub contents_days: Option<i32>,
    /// 1 to 3650.
    pub metadata_days: Option<i32>,
}

/// How long the active tenant keeps messages.
#[utoipa::path(
    get, path = "/v1/retention/settings", tag = "security", security(("session" = [])),
    responses(
        (status = 200, description = "Settings", body = ApiResponse<RetentionSettings>),
        (status = 403, description = "FORBIDDEN", body = ErrorEnvelope)
    )
)]
pub async fn get(
    State(state): State<AppState>,
    auth: TenantAuth,
) -> Result<ApiResponse<RetentionSettings>, ApiError> {
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let settings = retention::get(&mut tx).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(settings.into()))
}

/// Change how long messages are kept.
///
/// A shorter period removes everything older within about an hour, for good, but not before
/// `deletion_starts_at`. Messages that are
/// still to be sent are never touched. Backups keep what they hold until they expire themselves.
#[utoipa::path(
    patch, path = "/v1/retention/settings", tag = "security", security(("session" = [])),
    request_body = UpdateRetentionSettingsRequest,
    responses(
        (status = 200, description = "Updated", body = ApiResponse<RetentionSettings>),
        (status = 403, description = "FORBIDDEN / STEP_UP_REQUIRED", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR: `details.contents_days` is `longer_than_metadata` when contents would outlive their message", body = ErrorEnvelope)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    auth: TenantAuth,
    CurrentSession(session): CurrentSession,
    meta: Meta,
    ApiJson(body): ApiJson<UpdateRetentionSettingsRequest>,
) -> Result<ApiResponse<RetentionSettings>, ApiError> {
    let changes = RetentionChanges {
        contents_days: body.contents_days,
        metadata_days: body.metadata_days,
    };
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let (before, after) = retention::update(&mut tx, session.user_id, &changes).await?;
    if before != after {
        let tenant = display_id(IdPrefix::Tenant, auth.ctx.tenant_id());
        let mut entry = auth
            .audit(&meta, "retention.settings_changed")
            .resource("tenant", Some(&tenant));
        for (key, value) in [
            ("contents_days_before", before.contents_days),
            ("contents_days", after.contents_days),
            ("metadata_days_before", before.metadata_days),
            ("metadata_days", after.metadata_days),
        ] {
            entry = with_meta(entry, key, json!(value));
        }
        audit::insert(&mut *tx, &entry).await?;
    }
    tx.commit().await?;
    Ok(ApiResponse::ok(after.into()))
}
