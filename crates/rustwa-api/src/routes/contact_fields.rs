//! Fields that the active tenant adds to its contacts.

use axum::extract::{Path, State};
use http::{HeaderMap, Method, StatusCode};
use rustwa_auth::with_meta;
use rustwa_contacts::fields::{self, Definition, FieldChanges, FieldType, NewField};
use rustwa_core::IdPrefix;
use rustwa_storage::audit;
use rustwa_tenancy::{Permission, TenantTx, tenant_tx};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::access::{Access, ApiRoutes, TenantAuth, display_id};
use crate::confirm;
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta, invalid_field, parse_id};
use crate::routes::auth::Empty;
use crate::routes::contacts::present;
use crate::{ApiError, ApiResponse, AppState};

pub fn routes(state: &AppState) -> ApiRoutes {
    let read = Access::Tenant(Permission::ContactRead);
    let manage = Access::Tenant(Permission::ContactManage);
    ApiRoutes::new(state.clone())
        .route(Method::GET, "/v1/contact-fields", read, list)
        .route(Method::POST, "/v1/contact-fields", manage, create)
        .route(Method::GET, "/v1/contact-fields/{id}", read, get)
        .route(Method::PATCH, "/v1/contact-fields/{id}", manage, update)
        .route(
            Method::DELETE,
            "/v1/contact-fields/{id}",
            manage.with_step_up(),
            remove,
        )
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ContactField {
    #[schema(example = "fld_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    /// Name in `custom_fields`.
    #[schema(example = "member_level")]
    pub key: String,
    #[schema(example = "Member level")]
    pub label: String,
    /// `text`, `number`, `date`, `choice`, or `boolean`
    #[serde(rename = "type")]
    #[schema(example = "choice")]
    pub kind: String,
    /// What a `choice` can be. Empty for other types.
    pub options: Vec<String>,
    pub required: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl From<Definition> for ContactField {
    fn from(f: Definition) -> Self {
        Self {
            id: display_id(IdPrefix::ContactField, f.id),
            key: f.key,
            label: f.label,
            kind: f.kind.as_str().to_owned(),
            options: f.options,
            required: f.required,
            created_at: f.created_at,
            updated_at: f.updated_at,
        }
    }
}

async fn record(
    tx: &mut TenantTx,
    auth: &TenantAuth,
    meta: &Meta,
    action: &str,
    field: &Definition,
) -> Result<(), ApiError> {
    let id = display_id(IdPrefix::ContactField, field.id);
    let entry = auth
        .audit(meta, action)
        .resource("contact_field", Some(&id));
    let entry = with_meta(entry, "key", json!(field.key));
    let entry = with_meta(entry, "required", json!(field.required));
    audit::insert(&mut **tx, &entry).await?;
    Ok(())
}

/// Contact fields, oldest first. All of them: a workspace has up to 50.
#[utoipa::path(
    get, path = "/v1/contact-fields", tag = "contacts", security(("session" = []), ("api_key" = [])),
    responses(
        (status = 200, description = "Contact fields", body = ApiResponse<Vec<ContactField>>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: TenantAuth,
) -> Result<ApiResponse<Vec<ContactField>>, ApiError> {
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let all = fields::list(&mut tx).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(
        all.into_iter().map(ContactField::from).collect(),
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateContactFieldRequest {
    /// Lower case letters, digits and `_`, beginning with a letter, up to 50 characters. Cannot be
    /// changed later.
    #[schema(example = "member_level")]
    pub key: String,
    /// Up to 100 characters.
    #[schema(example = "Member level")]
    pub label: String,
    /// `text` (up to 1000 characters), `number` (up to 10^15 with 6 decimals), `date`
    /// (`YYYY-MM-DD`), `choice`, or `boolean`. Cannot be changed later.
    #[serde(rename = "type")]
    #[schema(example = "choice")]
    pub kind: String,
    /// For `choice` only: 1 to 100 different options of up to 100 characters.
    #[serde(default)]
    #[schema(example = json!(["Gold", "Silver"]))]
    pub options: Vec<String>,
    /// New contacts need a value, and it cannot be removed. Contacts that exist stay as they are.
    #[serde(default)]
    pub required: bool,
}

/// Add a field to all contacts. The custom fields of one contact together hold up to 16 KiB.
///
/// Values are searchable data and not encrypted in the database. Private remarks belong in `notes`.
#[utoipa::path(
    post, path = "/v1/contact-fields", tag = "contacts", security(("session" = []), ("api_key" = [])),
    request_body = CreateContactFieldRequest,
    responses(
        (status = 201, description = "Created", body = ApiResponse<ContactField>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `details.reason` is `key_taken`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope),
        (status = 429, description = "QUOTA_EXCEEDED: `max_contact_fields`", body = ErrorEnvelope)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    ApiJson(body): ApiJson<CreateContactFieldRequest>,
) -> Result<ApiResponse<ContactField>, ApiError> {
    let kind: FieldType = body.kind.parse().map_err(|()| invalid_field("type"))?;
    let new = NewField {
        key: body.key,
        label: body.label,
        kind,
        options: body.options,
        required: body.required,
    };
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let field = fields::create(&mut tx, &new).await?;
    record(&mut tx, &auth, &meta, "contact_field.created", &field).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(ContactField::from(field)).with_status(StatusCode::CREATED))
}

/// One contact field.
#[utoipa::path(
    get, path = "/v1/contact-fields/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Contact field ID (`fld_...`)")),
    responses(
        (status = 200, description = "Contact field", body = ApiResponse<ContactField>),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope)
    )
)]
pub async fn get(
    State(state): State<AppState>,
    auth: TenantAuth,
    Path(id): Path<String>,
) -> Result<ApiResponse<ContactField>, ApiError> {
    let id = parse_id(IdPrefix::ContactField, &id)?;
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let field = fields::get(&mut tx, id).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(field.into()))
}

/// Only the fields that are present change. None of them can be `null`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateContactFieldRequest {
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = String, required = false)]
    pub label: Option<String>,
    /// Replaces all options. Contacts keep a value that is no longer an option until somebody
    /// changes it.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Vec<String>, required = false)]
    pub options: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = bool, required = false)]
    pub required: Option<bool>,
}

/// Change a contact field. Its key and type are fixed: a different type is a different field.
#[utoipa::path(
    patch, path = "/v1/contact-fields/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Contact field ID (`fld_...`)")),
    request_body = UpdateContactFieldRequest,
    responses(
        (status = 200, description = "Contact field", body = ApiResponse<ContactField>),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateContactFieldRequest>,
) -> Result<ApiResponse<ContactField>, ApiError> {
    let id = parse_id(IdPrefix::ContactField, &id)?;
    let changes = FieldChanges {
        label: body.label,
        options: body.options,
        required: body.required,
    };
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let before = fields::lock(&mut tx, id).await?;
    let field = fields::update(&mut tx, &before, &changes).await?;
    record(&mut tx, &auth, &meta, "contact_field.updated", &field).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(field.into()))
}

/// Delete a contact field. People need a recent confirmation of their identity. An API key has to
/// ask twice, as for `DELETE /v1/sessions/{id}`.
///
/// Its values disappear from every contact at once and do not come back, not even with a new field
/// of the same key. In the database they stay with a contact until its custom fields change next.
#[utoipa::path(
    delete, path = "/v1/contact-fields/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(
        ("id" = String, Path, description = "Contact field ID (`fld_...`)"),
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
    let id = parse_id(IdPrefix::ContactField, &id)?;
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let field = fields::lock(&mut tx, id).await?;
    let mut tx = confirm::require(tx, &auth, &headers, "contact_field.delete", id).await?;
    fields::delete(&mut tx, id).await?;
    record(&mut tx, &auth, &meta, "contact_field.deleted", &field).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(Empty {}))
}
