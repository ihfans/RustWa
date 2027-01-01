//! Tags of the active tenant.

use axum::extract::{Path, State};
use http::{HeaderMap, Method, StatusCode};
use rustwa_contacts::tags::{self, TagChanges};
use rustwa_core::IdPrefix;
use rustwa_storage::audit;
use rustwa_tenancy::{Permission, TenantTx, tenant_tx};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::access::{Access, ApiRoutes, TenantAuth, display_id};
use crate::confirm;
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta, Paging, paged, parse_id};
use crate::routes::auth::Empty;
use crate::routes::contacts::present;
use crate::{ApiError, ApiResponse, AppState};

pub fn routes(state: &AppState) -> ApiRoutes {
    let read = Access::Tenant(Permission::ContactRead);
    let manage = Access::Tenant(Permission::TagManage);
    ApiRoutes::new(state.clone())
        .route(Method::GET, "/v1/tags", read, list)
        .route(Method::POST, "/v1/tags", manage, create)
        .route(Method::GET, "/v1/tags/{id}", read, get)
        .route(Method::PATCH, "/v1/tags/{id}", manage, update)
        .route(
            Method::DELETE,
            "/v1/tags/{id}",
            manage.with_step_up(),
            remove,
        )
}

/// A tag of a contact.
#[derive(Serialize, ToSchema)]
pub struct TagRef {
    #[schema(example = "tag_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    pub name: String,
    pub color: Option<String>,
}

impl From<tags::Tag> for TagRef {
    fn from(t: tags::Tag) -> Self {
        Self {
            id: display_id(IdPrefix::Tag, t.id),
            name: t.name,
            color: t.color,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Tag {
    #[schema(example = "tag_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    #[schema(example = "vip")]
    pub name: String,
    #[schema(example = "#0ea5e9")]
    pub color: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl From<tags::Tag> for Tag {
    fn from(t: tags::Tag) -> Self {
        Self {
            id: display_id(IdPrefix::Tag, t.id),
            name: t.name,
            color: t.color,
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

/// A tag may be named after a person, so its name stays out of the audit log.
async fn record(
    tx: &mut TenantTx,
    auth: &TenantAuth,
    meta: &Meta,
    action: &str,
    id: Uuid,
) -> Result<(), ApiError> {
    let entry = auth
        .audit(meta, action)
        .resource("tag", Some(&display_id(IdPrefix::Tag, id)));
    audit::insert(&mut **tx, &entry).await?;
    Ok(())
}

/// Tags, newest first.
#[utoipa::path(
    get, path = "/v1/tags", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(
        ("limit" = Option<i64>, Query, description = "1 to 100, default 50"),
        ("cursor" = Option<String>, Query, description = "`next_cursor` of the previous page")
    ),
    responses(
        (status = 200, description = "Tags", body = ApiResponse<Vec<Tag>>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: TenantAuth,
    paging: Paging,
) -> Result<ApiResponse<Vec<Tag>>, ApiError> {
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let page = tags::list(&mut tx, paging.limit, paging.cursor).await?;
    tx.commit().await?;
    Ok(paged(page, Tag::from))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTagRequest {
    /// 1 to 50 characters, unique without regard to case.
    #[schema(example = "vip")]
    pub name: String,
    /// `#rrggbb`
    #[schema(example = "#0ea5e9")]
    pub color: Option<String>,
}

/// Create a tag. A workspace has up to 1000.
#[utoipa::path(
    post, path = "/v1/tags", tag = "contacts", security(("session" = []), ("api_key" = [])),
    request_body = CreateTagRequest,
    responses(
        (status = 201, description = "Created", body = ApiResponse<Tag>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `details.reason` is `name_taken`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope),
        (status = 429, description = "QUOTA_EXCEEDED: `max_tags`", body = ErrorEnvelope)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    ApiJson(body): ApiJson<CreateTagRequest>,
) -> Result<ApiResponse<Tag>, ApiError> {
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let tag = tags::create(&mut tx, &body.name, body.color.as_deref()).await?;
    record(&mut tx, &auth, &meta, "tag.created", tag.id).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(Tag::from(tag)).with_status(StatusCode::CREATED))
}

/// One tag.
#[utoipa::path(
    get, path = "/v1/tags/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Tag ID (`tag_...`)")),
    responses(
        (status = 200, description = "Tag", body = ApiResponse<Tag>),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope)
    )
)]
pub async fn get(
    State(state): State<AppState>,
    auth: TenantAuth,
    Path(id): Path<String>,
) -> Result<ApiResponse<Tag>, ApiError> {
    let id = parse_id(IdPrefix::Tag, &id)?;
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let tag = tags::get(&mut tx, id).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(tag.into()))
}

/// Only the fields that are present change.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateTagRequest {
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = String, required = false)]
    pub name: Option<String>,
    /// `null` removes it.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub color: Option<Option<String>>,
}

/// Change a tag, for every contact that has it.
#[utoipa::path(
    patch, path = "/v1/tags/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Tag ID (`tag_...`)")),
    request_body = UpdateTagRequest,
    responses(
        (status = 200, description = "Tag", body = ApiResponse<Tag>),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `details.reason` is `name_taken`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateTagRequest>,
) -> Result<ApiResponse<Tag>, ApiError> {
    let id = parse_id(IdPrefix::Tag, &id)?;
    let changes = TagChanges {
        name: body.name,
        color: body.color,
    };
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let before = tags::lock(&mut tx, id).await?;
    let tag = tags::update(&mut tx, &before, &changes).await?;
    record(&mut tx, &auth, &meta, "tag.updated", id).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(tag.into()))
}

/// Delete a tag and take it off every contact. People need a recent confirmation of their identity.
/// An API key has to ask twice, as for `DELETE /v1/sessions/{id}`.
#[utoipa::path(
    delete, path = "/v1/tags/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(
        ("id" = String, Path, description = "Tag ID (`tag_...`)"),
        ("X-RustWa-Confirmation" = Option<String>, Header, description = "API keys only: `confirmation_token` of the first answer")
    ),
    responses(
        (status = 200, description = "Deleted", body = ApiResponse<Empty>),
        (status = 403, description = "STEP_UP_REQUIRED / FORBIDDEN", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 409, description = "CONFIRMATION_REQUIRED: `details` has `reason` (`missing` or `invalid`), `action`, `confirmation_token` and `expires_in_seconds`", body = ErrorEnvelope)
    )
)]
pub async fn remove(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<ApiResponse<Empty>, ApiError> {
    let id = parse_id(IdPrefix::Tag, &id)?;
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    tags::lock(&mut tx, id).await?;
    let mut tx = confirm::require(tx, &auth, &headers, "tag.delete", id).await?;
    tags::delete(&mut tx, id).await?;
    record(&mut tx, &auth, &meta, "tag.deleted", id).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(Empty {}))
}
