//! Feature flags of the instance. So far these are the kill switches of the providers.

use axum::extract::{Query, State};
use http::Method;
use rustwa_core::{Error, IdPrefix};
use rustwa_provider::ProviderType;
use rustwa_session::switches::{self, Switch, SwitchChange};
use rustwa_storage::audit::ActorType;
use rustwa_tenancy::{Permission, PlatformAccess, platform_tx};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use super::parse_reason;
use crate::access::{Access, ApiRoutes, PlatformAuth, display_id};
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta, Paging, invalid_field, paged, parse_id};
use crate::{ApiError, ApiResponse, AppState};

pub fn routes(state: &AppState) -> ApiRoutes {
    ApiRoutes::new(state.clone())
        .route(
            Method::GET,
            "/admin/v1/feature-flags",
            Access::Platform(Permission::PlatformTenantRead),
            list,
        )
        .route(
            Method::POST,
            "/admin/v1/kill-switch",
            Access::Platform(Permission::PlatformKillswitch).with_step_up(),
            set,
        )
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FeatureFlag {
    #[schema(example = "provider.web_unofficial")]
    pub key: String,
    /// `cloud_official` | `web_unofficial` | `sandbox`
    pub provider: String,
    /// `global` | `tenant`
    pub scope: &'static str,
    /// `null` for the scope `global`.
    pub tenant_id: Option<String>,
    pub tenant_name: Option<String>,
    /// A provider works for a tenant only while both the global switch and that of the tenant are
    /// on.
    pub enabled: bool,
    /// User who changed it last, as long as the account exists.
    pub updated_by: Option<String>,
    /// `null` when it was never changed.
    #[serde(with = "time::serde::rfc3339::option")]
    pub updated_at: Option<OffsetDateTime>,
}

impl From<Switch> for FeatureFlag {
    fn from(s: Switch) -> Self {
        Self {
            provider: s.provider().to_owned(),
            scope: if s.tenant_id.is_some() {
                "tenant"
            } else {
                "global"
            },
            key: s.key,
            tenant_id: s.tenant_id.map(|id| display_id(IdPrefix::Tenant, id)),
            tenant_name: s.tenant_name,
            enabled: s.enabled,
            updated_by: s.updated_by.map(|id| display_id(IdPrefix::User, id)),
            updated_at: s.updated_at,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct FlagFilter {
    scope: Option<String>,
}

/// Kill switches of the providers. The scopes `global` and a tenant ID list every provider of this
/// instance on one page, also when its switch was never changed. The scope `tenant` lists the
/// switches of all tenants that were ever changed, newest first.
#[utoipa::path(
    get, path = "/admin/v1/feature-flags", tag = "admin", security(("session" = [])),
    params(
        ("scope" = Option<String>, Query, description = "`global` (default), `tenant`, or a tenant ID (`ten_...`)"),
        ("limit" = Option<i64>, Query, description = "1 to 100, default 50. Only for the scope `tenant`"),
        ("cursor" = Option<String>, Query, description = "`next_cursor` of the previous page. Only for the scope `tenant`")
    ),
    responses(
        (status = 200, description = "Switches", body = ApiResponse<Vec<FeatureFlag>>),
        (status = 403, description = "FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND: no such tenant", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    PlatformAuth(actor): PlatformAuth,
    paging: Paging,
    Query(filter): Query<FlagFilter>,
) -> Result<ApiResponse<Vec<FeatureFlag>>, ApiError> {
    let tenant = match filter.scope.as_deref() {
        None | Some("" | "global") => None,
        Some("tenant") => {
            let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
            let page = switches::of_tenants(&mut tx, paging.cursor, paging.limit).await?;
            tx.commit().await?;
            return Ok(paged(page, FeatureFlag::from));
        }
        Some(id) => Some(parse_id(IdPrefix::Tenant, id).map_err(|_| invalid_field("scope"))?),
    };
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
    let items = switches::of_scope(&mut tx, tenant, state.providers().types()).await?;
    tx.commit().await?;
    let page = rustwa_tenancy::Page { items, next: None };
    Ok(paged(page, FeatureFlag::from))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct KillSwitchRequest {
    /// `cloud_official` | `web_unofficial` | `sandbox`
    #[serde(default)]
    #[schema(required)]
    pub provider: String,
    /// `global` | `tenant`
    #[serde(default)]
    #[schema(required)]
    pub scope: String,
    /// Required for the scope `tenant`, refused for `global`.
    #[schema(example = "ten_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub tenant_id: Option<String>,
    /// `false` switches the provider off.
    #[schema(required, value_type = bool)]
    pub enabled: Option<bool>,
    /// Recorded in the audit log. 1 to 500 characters on a single line.
    #[serde(default)]
    #[schema(required)]
    pub reason: String,
}

fn parse_change(body: &KillSwitchRequest) -> Result<SwitchChange, ApiError> {
    let mut problems = Map::new();
    let mut problem = |field: &str, missing: bool| {
        let code = if missing { "required" } else { "invalid" };
        problems.insert(field.to_owned(), Value::from(code));
    };
    let provider: Option<ProviderType> = body.provider.parse().ok();
    if provider.is_none() {
        problem("provider", body.provider.is_empty());
    }
    let raw_tenant = body.tenant_id.as_deref();
    let mut tenant_id: Option<Uuid> = None;
    match body.scope.as_str() {
        // Somebody who names a tenant does not mean all of them.
        "global" if raw_tenant.is_some() => problem("tenant_id", false),
        "global" => {}
        "tenant" => {
            tenant_id = raw_tenant.and_then(|id| parse_id(IdPrefix::Tenant, id).ok());
            if tenant_id.is_none() {
                problem("tenant_id", raw_tenant.is_none_or(str::is_empty));
            }
        }
        other => problem("scope", other.is_empty()),
    }
    if body.enabled.is_none() {
        problem("enabled", true);
    }
    match (provider, body.enabled) {
        (Some(provider), Some(enabled)) if problems.is_empty() => Ok(SwitchChange {
            provider,
            tenant_id,
            enabled,
            reason: parse_reason(&body.reason)?.to_owned(),
        }),
        _ => Err(Error::validation(problems.into()).into()),
    }
}

/// Switch a provider off or on, for everybody or for one tenant. Within a few seconds no process
/// sends through a provider that is off any more, and its open connections are closed without
/// unlinking the phones. Sessions and waiting messages are kept and go on once it is on again.
#[utoipa::path(
    post, path = "/admin/v1/kill-switch", tag = "admin", security(("session" = [])),
    request_body = KillSwitchRequest,
    responses(
        (status = 200, description = "Changed", body = ApiResponse<FeatureFlag>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND: no such tenant", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `already_on` or `already_off`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn set(
    State(state): State<AppState>,
    PlatformAuth(actor): PlatformAuth,
    Meta(meta): Meta,
    ApiJson(body): ApiJson<KillSwitchRequest>,
) -> Result<ApiResponse<FeatureFlag>, ApiError> {
    let change = parse_change(&body)?;
    let mut tx = platform_tx(state.pool(), PlatformAccess::PlatformRole(&actor)).await?;
    actor
        .require(&mut tx, Permission::PlatformKillswitch)
        .await?;
    let actor_id = display_id(IdPrefix::User, actor.user_id());
    // The action is filled in by `set`.
    let entry = meta.audit(ActorType::PlatformUser, Some(actor_id), "provider.switch");
    let switch = switches::set(&mut tx, &change, actor.user_id(), &entry).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(switch.into()))
}
