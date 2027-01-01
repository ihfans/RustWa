//! Contacts of the active tenant, and the settings they share.

use std::collections::BTreeSet;

use axum::extract::{Path, Query, State};
use http::{HeaderMap, Method, StatusCode};
use rustwa_auth::with_meta;
use rustwa_contacts::contacts::{self, Filter, Notes, Source};
use rustwa_contacts::{Changes, Identity, IdentityType, Status, settings};
use rustwa_core::{Error, ErrorCode, IdPrefix};
use rustwa_storage::audit;
use rustwa_storage::contents::{ContentKeys, PURPOSE_CONTACTS};
use rustwa_tenancy::{Permission, TenantTx, content_tx, tenant_tx};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::access::{Access, ApiRoutes, TenantAuth, display_id};
use crate::confirm;
use crate::error::ErrorEnvelope;
use crate::extract::{ApiJson, Meta, Paging, invalid_field, paged, parse_id};
use crate::routes::auth::Empty;
use crate::routes::tags::TagRef;
use crate::{ApiError, ApiResponse, AppState};

const SETTINGS: &str = "/v1/contact-settings";

pub fn routes(state: &AppState) -> ApiRoutes {
    let read = Access::Tenant(Permission::ContactRead);
    let write = Access::Tenant(Permission::ContactWrite);
    let delete = Access::Tenant(Permission::ContactDelete).with_step_up();
    let manage = Access::Tenant(Permission::ContactManage);
    ApiRoutes::new(state.clone())
        .route(Method::GET, "/v1/contacts", read, list)
        .route(Method::POST, "/v1/contacts", write, create)
        .route(Method::GET, "/v1/contacts/{id}", read, get)
        .route(Method::PATCH, "/v1/contacts/{id}", write, update)
        .route(Method::DELETE, "/v1/contacts/{id}", delete, remove)
        .route(Method::POST, "/v1/contacts/{id}/tags", write, add_tags)
        .route(
            Method::DELETE,
            "/v1/contacts/{id}/tags/{tag_id}",
            write,
            remove_tag,
        )
        .route(Method::GET, SETTINGS, read, get_settings)
        .route(Method::PATCH, SETTINGS, manage, update_settings)
}

/// How a contact is recognised, besides its phone number and email address.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContactIdentity {
    /// `wa_id`, `bsuid` (business-scoped user ID), `username`, or `external` (ID in your own
    /// system)
    #[serde(rename = "type")]
    #[schema(example = "external")]
    pub kind: String,
    /// Up to 255 characters. Usernames are stored in lower case and without `@`.
    #[schema(example = "customer-1001")]
    pub value: String,
    /// Only for `external`: the system the ID is from. The same ID of two systems is not the same
    /// contact.
    #[schema(example = "shop")]
    pub provider: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Contact {
    #[schema(example = "con_01JFZ8Y3W1N4V9Q2K7T5M6R0AB")]
    pub id: String,
    /// E.164.
    #[schema(example = "+6281234567890")]
    pub phone_number: Option<String>,
    pub email: Option<String>,
    pub identities: Vec<ContactIdentity>,
    pub name: Option<String>,
    pub nickname: Option<String>,
    pub company: Option<String>,
    pub job_title: Option<String>,
    /// ISO 3166-1 alpha-2, as entered. It is not derived from the phone number.
    #[schema(example = "ID")]
    pub country: Option<String>,
    pub city: Option<String>,
    #[schema(example = "id")]
    pub locale: Option<String>,
    /// IANA name.
    #[schema(example = "Asia/Jakarta")]
    pub timezone: Option<String>,
    /// The time zone was derived from `country`, or else from the country of the phone number. It
    /// follows when those change, until somebody sets a time zone.
    pub timezone_guessed: bool,
    #[schema(example = "1990-04-30")]
    pub birthday: Option<String>,
    /// Free text. `null` without notes and when `notes_error` is set.
    pub notes: Option<String>,
    /// There are notes that cannot be shown: `CAPABILITY_NOT_SUPPORTED` when this instance has no
    /// master key, `CONTENTS_UNREADABLE` when they are damaged or their key was destroyed.
    pub notes_error: Option<String>,
    /// `manual` or `api`
    pub source: String,
    /// `active`, `blocked`, or `invalid`
    pub status: String,
    /// `unknown`, `opted_in`, or `opted_out`. Read-only here: consent needs evidence, so it cannot
    /// be set by creating or changing a contact.
    #[schema(example = "unknown")]
    pub consent_status: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub consent_updated_at: Option<OffsetDateTime>,
    /// Values by `key` of the contact field. Fields without a value are left out.
    #[schema(value_type = Object, example = json!({"member_level": "Gold"}))]
    pub custom_fields: Map<String, Value>,
    pub tags: Vec<TagRef>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl From<contacts::Contact> for Contact {
    fn from(c: contacts::Contact) -> Self {
        let (notes, notes_error) = match c.notes {
            Notes::None => (None, None),
            Notes::Text(text) => (Some(text), None),
            Notes::Unsupported => (None, Some(ErrorCode::CapabilityNotSupported.as_str())),
            Notes::Unreadable => (None, Some("CONTENTS_UNREADABLE")),
        };
        Self {
            id: display_id(IdPrefix::Contact, c.id),
            phone_number: c.phone,
            email: c.email,
            identities: c
                .identities
                .into_iter()
                .map(|i| ContactIdentity {
                    kind: i.kind.as_str().to_owned(),
                    value: i.value,
                    provider: i.provider,
                })
                .collect(),
            name: c.name,
            nickname: c.nickname,
            company: c.company,
            job_title: c.job_title,
            country: c.country,
            city: c.city,
            locale: c.locale,
            timezone: c.timezone,
            timezone_guessed: c.timezone_guessed,
            // ISO 8601, for the years that are accepted.
            birthday: c.birthday.map(|d| d.to_string()),
            notes,
            notes_error: notes_error.map(str::to_owned),
            source: c.source,
            status: c.status.as_str().to_owned(),
            consent_status: c.consent_status,
            consent_updated_at: c.consent_updated_at,
            custom_fields: c.custom_fields,
            tags: c.tags.into_iter().map(TagRef::from).collect(),
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

fn identities(raw: Vec<ContactIdentity>) -> Result<Vec<Identity>, ApiError> {
    raw.into_iter()
        .map(|i| {
            let kind: IdentityType = i
                .kind
                .parse()
                .map_err(|()| Error::validation(json!({ "identities": "type_invalid" })))?;
            Ok(Identity {
                kind,
                value: i.value,
                provider: i.provider,
            })
        })
        .collect()
}

fn parse_status(raw: &str) -> Result<Status, ApiError> {
    raw.parse().map_err(|()| invalid_field("status"))
}

fn parse_tags(raw: &[String]) -> Result<BTreeSet<Uuid>, ApiError> {
    raw.iter().map(|id| parse_id(IdPrefix::Tag, id)).collect()
}

/// Answers of these routes show the whole contact, also what the caller did not send.
fn may_read(auth: &TenantAuth) -> Result<(), ApiError> {
    if auth.permissions.contains(&Permission::ContactRead) {
        return Ok(());
    }
    Err(Error::new(ErrorCode::Forbidden)
        .with_details(json!({ "required": Permission::ContactRead.as_str() }))
        .into())
}

/// Transaction in which the notes of `changes` can be encrypted.
async fn begin(
    state: &AppState,
    auth: &TenantAuth,
    keys: &mut ContentKeys<'_>,
    changes: &Changes,
) -> Result<TenantTx, ApiError> {
    Ok(if changes.writes_notes() {
        content_tx(state.pool(), &auth.ctx, keys, PURPOSE_CONTACTS).await?
    } else {
        tenant_tx(state.pool(), &auth.ctx).await?
    })
}

/// Audit entries say which fields changed, never what they hold.
async fn record(
    tx: &mut TenantTx,
    auth: &TenantAuth,
    meta: &Meta,
    action: &str,
    id: Uuid,
    detail: Option<(&str, Value)>,
) -> Result<(), ApiError> {
    let mut entry = auth
        .audit(meta, action)
        .resource("contact", Some(&display_id(IdPrefix::Contact, id)));
    if let Some((key, value)) = detail {
        entry = with_meta(entry, key, value);
    }
    audit::insert(&mut **tx, &entry).await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct ContactQuery {
    status: Option<String>,
    tag_id: Option<String>,
    q: Option<String>,
}

/// Contacts, newest first.
///
/// `q` finds contacts by how words begin: each word of `q` has to be the beginning of a word of the
/// name or nickname, of the username, of the email address or its domain, or of the phone number. A
/// number can be written with its country code or as it is dialled in the default country, so
/// `0812` finds `+62812...`. Text in the middle of a word is not found.
#[utoipa::path(
    get, path = "/v1/contacts", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(
        ("limit" = Option<i64>, Query, description = "1 to 100, default 50"),
        ("cursor" = Option<String>, Query, description = "`next_cursor` of the previous page"),
        ("status" = Option<String>, Query, description = "`active`, `blocked`, or `invalid`"),
        ("tag_id" = Option<String>, Query, description = "Only contacts with this tag (`tag_...`)"),
        ("q" = Option<String>, Query, description = "Up to 100 characters, of which the first 5 words count")
    ),
    responses(
        (status = 200, description = "Contacts", body = ApiResponse<Vec<Contact>>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    auth: TenantAuth,
    paging: Paging,
    Query(query): Query<ContactQuery>,
) -> Result<ApiResponse<Vec<Contact>>, ApiError> {
    let given = |v: Option<String>| v.filter(|s| !s.is_empty());
    let filter = Filter {
        status: given(query.status).map(|s| parse_status(&s)).transpose()?,
        tag_id: given(query.tag_id)
            .map(|id| parse_id(IdPrefix::Tag, &id))
            .transpose()?,
        query: query.q.as_deref(),
    };
    let mut keys = state.content_keys();
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let page = contacts::list(&mut tx, &mut keys, &filter, paging.limit, paging.cursor).await?;
    tx.commit().await?;
    Ok(paged(page, Contact::from))
}

/// Nothing here has a `Debug`: requests hold personal data.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateContactRequest {
    /// With `+` and country code, or as it is dialled in the default country of
    /// `/v1/contact-settings`. Stored as E.164. A number that is not valid there is refused.
    #[schema(example = "0812-3456-7890")]
    pub phone_number: Option<String>,
    /// Unique among the contacts of the workspace, like the phone number.
    pub email: Option<String>,
    /// Up to 20.
    #[serde(default)]
    pub identities: Vec<ContactIdentity>,
    /// Up to 200 characters.
    pub name: Option<String>,
    /// Up to 100 characters.
    pub nickname: Option<String>,
    /// Up to 200 characters.
    pub company: Option<String>,
    /// Up to 100 characters.
    pub job_title: Option<String>,
    /// ISO 3166-1 alpha-2.
    pub country: Option<String>,
    /// Up to 100 characters.
    pub city: Option<String>,
    /// Language tag such as `id` or `pt-BR`.
    pub locale: Option<String>,
    /// IANA name. Without it, the time zone is derived from `country`, or else from the country of
    /// the phone number, if clocks are the same in all of that country. If not, the time zone of
    /// the workspace is used when it is one of that country. Otherwise it stays empty.
    pub timezone: Option<String>,
    /// `YYYY-MM-DD`
    pub birthday: Option<String>,
    /// Up to 5000 characters, stored encrypted. Needs a master key on this instance.
    pub notes: Option<String>,
    /// `active` (default), `blocked`, or `invalid`. For filtering: it does not stop messages to
    /// the contact by itself.
    pub status: Option<String>,
    /// Values by `key` of the contact field. Required fields need one.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub custom_fields: Map<String, Value>,
    /// Up to 50 tags (`tag_...`).
    #[serde(default)]
    pub tag_ids: Vec<String>,
}

/// Create a contact.
///
/// It needs a phone number, an email address, or at least one of `identities`. None of them may
/// belong to another contact. Consent starts as `unknown` and cannot be given here.
#[utoipa::path(
    post, path = "/v1/contacts", tag = "contacts", security(("session" = []), ("api_key" = [])),
    request_body = CreateContactRequest,
    responses(
        (status = 201, description = "Created", body = ApiResponse<Contact>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `details.reason` is `contact_exists`, `details.contact_id` that contact, and `details.identity` what both have: `phone_e164`, `email`, `wa_id`, `bsuid`, `username` or `external`", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR: `details` names each field with a reason such as `invalid`, `too_long` or `required`; `details.phone_number` is `country_required` for a number without country code when there is no default country. CAPABILITY_NOT_SUPPORTED: notes need a master key", body = ErrorEnvelope)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    ApiJson(body): ApiJson<CreateContactRequest>,
) -> Result<ApiResponse<Contact>, ApiError> {
    let tag_ids = parse_tags(&body.tag_ids)?;
    let changes = Changes {
        phone: Some(body.phone_number),
        email: Some(body.email),
        identities: Some(identities(body.identities)?),
        name: Some(body.name),
        nickname: Some(body.nickname),
        company: Some(body.company),
        job_title: Some(body.job_title),
        country: Some(body.country),
        city: Some(body.city),
        locale: Some(body.locale),
        timezone: Some(body.timezone),
        birthday: Some(body.birthday),
        notes: Some(body.notes),
        status: body.status.as_deref().map(parse_status).transpose()?,
        custom_fields: Some(body.custom_fields),
    };
    let source = match auth.api_key_id() {
        Some(_) => Source::Api,
        None => Source::Manual,
    };
    let mut keys = state.content_keys();
    let mut tx = begin(&state, &auth, &mut keys, &changes).await?;
    let contact = contacts::create(&mut tx, &mut keys, &changes, &tag_ids, source).await?;
    let detail = Some(("source", json!(source.as_str())));
    record(&mut tx, &auth, &meta, "contact.created", contact.id, detail).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(Contact::from(contact)).with_status(StatusCode::CREATED))
}

/// One contact.
#[utoipa::path(
    get, path = "/v1/contacts/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Contact ID (`con_...`)")),
    responses(
        (status = 200, description = "Contact", body = ApiResponse<Contact>),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope)
    )
)]
pub async fn get(
    State(state): State<AppState>,
    auth: TenantAuth,
    Path(id): Path<String>,
) -> Result<ApiResponse<Contact>, ApiError> {
    let id = parse_id(IdPrefix::Contact, &id)?;
    let mut keys = state.content_keys();
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let contact = contacts::get(&mut tx, &mut keys, id).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(contact.into()))
}

/// Tells an explicit `null` (remove the value) from a missing field (keep it). For a type that has
/// no `null` it refuses one.
pub(crate) fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

/// Only the fields that are present change. `null` removes a value, except for `identities`,
/// `status` and `custom_fields`, which cannot be `null`. Limits are those for creating a contact.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateContactRequest {
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub phone_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub email: Option<Option<String>>,
    /// Replaces all identities other than the phone number and the email address.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Vec<ContactIdentity>, required = false)]
    pub identities: Option<Vec<ContactIdentity>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub nickname: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub company: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub job_title: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub country: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub city: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub locale: Option<Option<String>>,
    /// `null` goes back to the time zone that is derived from the country.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub timezone: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub birthday: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = String, required = false)]
    pub status: Option<String>,
    /// Only the keys that are present change, `null` removes the value of one. The value of a
    /// required field can be replaced but not removed.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Object, required = false)]
    pub custom_fields: Option<Map<String, Value>>,
}

/// Change a contact. Needs `contact.read` as well, because the answer shows all of it.
///
/// Consent cannot be changed here. Tags have their own requests.
#[utoipa::path(
    patch, path = "/v1/contacts/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Contact ID (`con_...`)")),
    request_body = UpdateContactRequest,
    responses(
        (status = 200, description = "Contact", body = ApiResponse<Contact>),
        (status = 403, description = "FORBIDDEN: `details.required` names a missing permission", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 409, description = "CONFLICT: `contact_exists`, as for creating a contact", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR: `details.identities` is `required` when nothing would be left to recognise the contact by. CAPABILITY_NOT_SUPPORTED: notes need a master key", body = ErrorEnvelope)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateContactRequest>,
) -> Result<ApiResponse<Contact>, ApiError> {
    may_read(&auth)?;
    let id = parse_id(IdPrefix::Contact, &id)?;
    let changes = Changes {
        phone: body.phone_number,
        email: body.email,
        identities: body.identities.map(identities).transpose()?,
        name: body.name,
        nickname: body.nickname,
        company: body.company,
        job_title: body.job_title,
        country: body.country,
        city: body.city,
        locale: body.locale,
        timezone: body.timezone,
        birthday: body.birthday,
        notes: body.notes,
        status: body.status.as_deref().map(parse_status).transpose()?,
        custom_fields: body.custom_fields,
    };
    let mut keys = state.content_keys();
    let mut tx = begin(&state, &auth, &mut keys, &changes).await?;
    let locked = contacts::lock(&mut tx, id).await?;
    let (contact, changed) = contacts::update(&mut tx, &mut keys, &locked, &changes).await?;
    if !changed.is_empty() {
        let detail = Some(("fields", json!(changed)));
        record(&mut tx, &auth, &meta, "contact.updated", id, detail).await?;
    }
    tx.commit().await?;
    Ok(ApiResponse::ok(contact.into()))
}

/// Delete a contact. People need a recent confirmation of their identity. An API key has to ask
/// twice, as for `DELETE /v1/sessions/{id}`.
///
/// The contact disappears from every answer, and another one can have its phone number and other
/// identities at once. The server keeps the record itself, hidden; it is not erased yet.
#[utoipa::path(
    delete, path = "/v1/contacts/{id}", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(
        ("id" = String, Path, description = "Contact ID (`con_...`)"),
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
    let id = parse_id(IdPrefix::Contact, &id)?;
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    contacts::lock(&mut tx, id).await?;
    let mut tx = confirm::require(tx, &auth, &headers, "contact.delete", id).await?;
    contacts::delete(&mut tx, id).await?;
    record(&mut tx, &auth, &meta, "contact.deleted", id, None).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(Empty {}))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddTagsRequest {
    /// `tag_...`. A contact has up to 50 tags.
    pub tag_ids: Vec<String>,
}

/// Add tags to a contact. Tags it has already stay. Needs `contact.read` as well.
#[utoipa::path(
    post, path = "/v1/contacts/{id}/tags", tag = "contacts", security(("session" = []), ("api_key" = [])),
    params(("id" = String, Path, description = "Contact ID (`con_...`)")),
    request_body = AddTagsRequest,
    responses(
        (status = 200, description = "Contact", body = ApiResponse<Contact>),
        (status = 403, description = "FORBIDDEN: `details.required` names a missing permission", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR: `details.tag_ids` is `required`, `unknown` or `too_many`. Nothing was added", body = ErrorEnvelope)
    )
)]
pub async fn add_tags(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<AddTagsRequest>,
) -> Result<ApiResponse<Contact>, ApiError> {
    may_read(&auth)?;
    let id = parse_id(IdPrefix::Contact, &id)?;
    let tag_ids = parse_tags(&body.tag_ids)?;
    if tag_ids.is_empty() {
        return Err(Error::validation(json!({ "tag_ids": "required" })).into());
    }
    let mut keys = state.content_keys();
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let locked = contacts::lock(&mut tx, id).await?;
    let added = contacts::add_tags(&mut tx, &locked, &tag_ids).await?;
    let contact = contacts::get(&mut tx, &mut keys, id).await?;
    if added > 0 {
        let ids: Vec<String> = tag_ids
            .iter()
            .map(|id| display_id(IdPrefix::Tag, *id))
            .collect();
        let detail = Some(("tag_ids", json!(ids)));
        record(&mut tx, &auth, &meta, "contact.tags_added", id, detail).await?;
    }
    tx.commit().await?;
    Ok(ApiResponse::ok(contact.into()))
}

/// Take a tag off a contact. Needs `contact.read` as well.
#[utoipa::path(
    delete, path = "/v1/contacts/{id}/tags/{tag_id}", tag = "contacts",
    security(("session" = []), ("api_key" = [])),
    params(
        ("id" = String, Path, description = "Contact ID (`con_...`)"),
        ("tag_id" = String, Path, description = "Tag ID (`tag_...`)")
    ),
    responses(
        (status = 200, description = "Contact", body = ApiResponse<Contact>),
        (status = 403, description = "FORBIDDEN: `details.required` names a missing permission", body = ErrorEnvelope),
        (status = 404, description = "NOT_FOUND: no such contact, or it does not have the tag", body = ErrorEnvelope)
    )
)]
pub async fn remove_tag(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    Path((id, tag_id)): Path<(String, String)>,
) -> Result<ApiResponse<Contact>, ApiError> {
    may_read(&auth)?;
    let id = parse_id(IdPrefix::Contact, &id)?;
    let tag_id = parse_id(IdPrefix::Tag, &tag_id)?;
    let mut keys = state.content_keys();
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let locked = contacts::lock(&mut tx, id).await?;
    if !contacts::remove_tag(&mut tx, &locked, tag_id).await? {
        return Err(ErrorCode::NotFound.into());
    }
    let contact = contacts::get(&mut tx, &mut keys, id).await?;
    let detail = Some(("tag_id", json!(display_id(IdPrefix::Tag, tag_id))));
    record(&mut tx, &auth, &meta, "contact.tag_removed", id, detail).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(contact.into()))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ContactSettings {
    /// Country (ISO 3166-1 alpha-2) of phone numbers that are written without a country code.
    /// `null`: such numbers are refused.
    #[schema(example = "ID")]
    pub default_country: Option<String>,
    /// The country is that of the workspace, because none was chosen here.
    pub inherited: bool,
}

impl From<settings::ContactSettings> for ContactSettings {
    fn from(s: settings::ContactSettings) -> Self {
        Self {
            default_country: s.default_country,
            inherited: s.inherited,
        }
    }
}

/// Settings that all contacts share.
#[utoipa::path(
    get, path = "/v1/contact-settings", tag = "contacts", security(("session" = []), ("api_key" = [])),
    responses(
        (status = 200, description = "Settings", body = ApiResponse<ContactSettings>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope)
    )
)]
pub async fn get_settings(
    State(state): State<AppState>,
    auth: TenantAuth,
) -> Result<ApiResponse<ContactSettings>, ApiError> {
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let settings = settings::get(&mut tx).await?;
    tx.commit().await?;
    Ok(ApiResponse::ok(settings.into()))
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateContactSettingsRequest {
    /// `null` goes back to the country of the workspace.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>, example = "ID")]
    pub default_country: Option<Option<String>>,
}

/// Change the settings. Contacts that exist keep their numbers.
#[utoipa::path(
    patch, path = "/v1/contact-settings", tag = "contacts", security(("session" = []), ("api_key" = [])),
    request_body = UpdateContactSettingsRequest,
    responses(
        (status = 200, description = "Settings", body = ApiResponse<ContactSettings>),
        (status = 403, description = "FORBIDDEN / TENANT_SUSPENDED", body = ErrorEnvelope),
        (status = 422, description = "VALIDATION_ERROR", body = ErrorEnvelope)
    )
)]
pub async fn update_settings(
    State(state): State<AppState>,
    auth: TenantAuth,
    meta: Meta,
    ApiJson(body): ApiJson<UpdateContactSettingsRequest>,
) -> Result<ApiResponse<ContactSettings>, ApiError> {
    let mut tx = tenant_tx(state.pool(), &auth.ctx).await?;
    let Some(country) = body.default_country else {
        let settings = settings::get(&mut tx).await?;
        tx.commit().await?;
        return Ok(ApiResponse::ok(settings.into()));
    };
    let (before, after) = settings::set_default_country(&mut tx, country.as_deref()).await?;
    if before != after {
        let tenant = display_id(IdPrefix::Tenant, auth.ctx.tenant_id());
        let mut entry = auth
            .audit(&meta, "contact_settings.changed")
            .resource("tenant", Some(&tenant));
        for (key, value) in [
            ("default_country_before", before.default_country),
            ("default_country", after.default_country.clone()),
        ] {
            entry = with_meta(entry, key, json!(value));
        }
        audit::insert(&mut *tx, &entry).await?;
    }
    tx.commit().await?;
    Ok(ApiResponse::ok(after.into()))
}
