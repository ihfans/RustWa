//! Creating, changing, finding, and deleting contacts.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rustwa_core::{Error, ErrorCode, IdPrefix, PrefixedId, new_uuid};
use rustwa_storage::contents::{self, ContentField, ContentKeys, PURPOSE_CONTACTS};
use rustwa_tenancy::{Page, TenantTx, db_err};
use serde_json::{Map, Value, json};
use sqlx::types::Json;
use sqlx::{Postgres, QueryBuilder};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::data::{Changes, Data, Status};
use crate::fields::{self, Definition};
use crate::identity::{Identity, IdentityType};
use crate::search::{self, Search};
use crate::tags::{self, Tag};
use crate::{invalid, settings};

const NOTES: ContentField = ContentField {
    purpose: PURPOSE_CONTACTS,
    table: "contacts",
    column: "encrypted_notes",
};

/// Where a contact came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Entered by a person.
    Manual,
    /// Sent with an API key.
    Api,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Api => "api",
        }
    }
}

/// Free text about a contact.
#[derive(Clone, PartialEq, Eq)]
pub enum Notes {
    None,
    Text(String),
    /// The instance has no master key.
    Unsupported,
    /// Damaged, or its key was destroyed.
    Unreadable,
}

#[derive(Clone)]
pub struct Contact {
    pub id: Uuid,
    pub phone: Option<String>,
    pub email: Option<String>,
    /// Without the phone number and the email address.
    pub identities: Vec<Identity>,
    pub name: Option<String>,
    pub nickname: Option<String>,
    pub company: Option<String>,
    pub job_title: Option<String>,
    pub country: Option<String>,
    pub city: Option<String>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub timezone_guessed: bool,
    pub birthday: Option<Date>,
    pub notes: Notes,
    pub source: String,
    pub status: Status,
    pub consent_status: String,
    pub consent_updated_at: Option<OffsetDateTime>,
    /// By key.
    pub custom_fields: Map<String, Value>,
    /// By name.
    pub tags: Vec<Tag>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    phone_e164: Option<String>,
    email: Option<String>,
    name: Option<String>,
    nickname: Option<String>,
    company: Option<String>,
    job_title: Option<String>,
    country: Option<String>,
    city: Option<String>,
    locale: Option<String>,
    timezone: Option<String>,
    timezone_guessed: bool,
    birthday: Option<Date>,
    encrypted_notes: Option<Vec<u8>>,
    source: String,
    status: String,
    consent_status: String,
    consent_updated_at: Option<OffsetDateTime>,
    custom_fields: Json<Map<String, Value>>,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

const COLUMNS: &str = "c.id, c.phone_e164, c.email, c.name, c.nickname, c.company, c.job_title,
    c.country, c.city, c.locale, c.timezone, c.timezone_guessed, c.birthday, c.encrypted_notes,
    c.source, c.status, c.consent_status, c.consent_updated_at, c.custom_fields, c.created_at,
    c.updated_at";

fn parse_status(raw: &str) -> Result<Status, Error> {
    raw.parse()
        .map_err(|()| Error::internal("unknown contact status in database"))
}

/// A contact whose row is held until the transaction ends.
pub struct Locked {
    id: Uuid,
    data: Data,
    has_notes: bool,
}

impl Locked {
    pub fn id(&self) -> Uuid {
        self.id
    }
}

pub async fn lock(tx: &mut TenantTx, id: Uuid) -> Result<Locked, Error> {
    let row = fetch(tx, id, "FOR UPDATE OF c").await?;
    let identities = identities_of(tx, &[id]).await?.remove(&id);
    Ok(Locked {
        id,
        has_notes: row.encrypted_notes.is_some(),
        data: Data {
            phone: row.phone_e164,
            email: row.email,
            identities: identities.unwrap_or_default().into_iter().collect(),
            name: row.name,
            nickname: row.nickname,
            company: row.company,
            job_title: row.job_title,
            country: row.country,
            city: row.city,
            locale: row.locale,
            timezone: row.timezone,
            timezone_guessed: row.timezone_guessed,
            birthday: row.birthday,
            status: parse_status(&row.status)?,
            custom_fields: row.custom_fields.0,
        },
    })
}

async fn fetch(tx: &mut TenantTx, id: Uuid, locking: &str) -> Result<Row, Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM contacts c
         WHERE c.tenant_id = $1 AND c.id = $2 AND c.deleted_at IS NULL {locking}"
    )))
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?
    .ok_or_else(|| ErrorCode::NotFound.into())
}

pub async fn get(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    id: Uuid,
) -> Result<Contact, Error> {
    let row = fetch(tx, id, "").await?;
    let definitions = fields::list(tx).await?;
    let mut contacts = complete(tx, keys, vec![row], &definitions).await?;
    contacts.pop().ok_or_else(|| ErrorCode::NotFound.into())
}

/// Conditions that all have to be met.
#[derive(Default)]
pub struct Filter<'a> {
    pub status: Option<Status>,
    pub tag_id: Option<Uuid>,
    /// Beginnings of words of the name, of the phone number, or of the email address.
    pub query: Option<&'a str>,
}

/// Newest first.
pub async fn list(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    filter: &Filter<'_>,
    limit: i64,
    before: Option<Uuid>,
) -> Result<Page<Contact>, Error> {
    let Some(mut sql) = list_query(tx, "SELECT", filter, limit, before).await? else {
        return Ok(Page {
            items: Vec::new(),
            next: None,
        });
    };
    // Planned for the values at hand: a plan for any word would not know a rare one.
    let rows: Vec<Row> = sql
        .build_query_as()
        .persistent(false)
        .fetch_all(&mut **tx)
        .await
        .map_err(db_err)?;
    let page = Page::from_overfetch(rows, limit, |r| r.id);
    let definitions = fields::list(tx).await?;
    Ok(Page {
        items: complete(tx, keys, page.items, &definitions).await?,
        next: page.next,
    })
}

/// `None` when nothing can match.
async fn list_query(
    tx: &mut TenantTx,
    select: &'static str,
    filter: &Filter<'_>,
    limit: i64,
    before: Option<Uuid>,
) -> Result<Option<QueryBuilder<Postgres>>, Error> {
    let tenant_id = tx.tenant_id();
    let mut sql = QueryBuilder::new(format!("{select} {COLUMNS} FROM contacts c WHERE "));
    sql.push("c.tenant_id = ").push_bind(tenant_id);
    sql.push(" AND c.deleted_at IS NULL");
    if let Some(before) = before {
        sql.push(" AND c.id < ").push_bind(before);
    }
    if let Some(status) = filter.status {
        sql.push(" AND c.status = ").push_bind(status.as_str());
    }
    if let Some(tag_id) = filter.tag_id {
        sql.push(" AND c.id IN (SELECT t.contact_id FROM contact_tags t WHERE t.tenant_id = ");
        sql.push_bind(tenant_id);
        sql.push(" AND t.tag_id = ").push_bind(tag_id);
        sql.push(")");
    }
    if let Some(query) = filter.query {
        if query.chars().count() > search::MAX_QUERY_CHARS {
            return Err(invalid("q", "too_long"));
        }
        if query.contains('\0') {
            return Err(invalid("q", "invalid"));
        }
        let country = settings::get(tx).await?.default_country;
        match Search::parse(query, country.as_deref()) {
            Some(search) => search.push(&mut sql, tenant_id),
            None if query.trim().is_empty() => {}
            None => return Ok(None),
        }
    }
    sql.push(" ORDER BY c.id DESC LIMIT ").push_bind(limit + 1);
    Ok(Some(sql))
}

async fn identities_of(
    tx: &mut TenantTx,
    contacts: &[Uuid],
) -> Result<HashMap<Uuid, Vec<Identity>>, Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<(Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT contact_id, type, value, provider FROM contact_identities
         WHERE tenant_id = $1 AND contact_id = ANY($2) AND type NOT IN ('phone_e164', 'email')
         ORDER BY contact_id, type, value, provider",
    )
    .bind(tenant_id)
    .bind(contacts)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    let mut all: HashMap<Uuid, Vec<Identity>> = HashMap::new();
    for (contact_id, kind, value, provider) in rows {
        let kind: IdentityType = kind
            .parse()
            .map_err(|()| Error::internal("unknown identity type in database"))?;
        all.entry(contact_id).or_default().push(Identity {
            kind,
            value,
            provider,
        });
    }
    Ok(all)
}

async fn tags_of(tx: &mut TenantTx, contacts: &[Uuid]) -> Result<HashMap<Uuid, Vec<Tag>>, Error> {
    #[derive(sqlx::FromRow)]
    struct TagRow {
        contact_id: Uuid,
        #[sqlx(flatten)]
        tag: Tag,
    }
    let tenant_id = tx.tenant_id();
    let rows: Vec<TagRow> = sqlx::query_as(
        "SELECT a.contact_id, t.id, t.name, t.color, t.created_at, t.updated_at
         FROM contact_tags a JOIN tags t ON t.tenant_id = a.tenant_id AND t.id = a.tag_id
         WHERE a.tenant_id = $1 AND a.contact_id = ANY($2)
         ORDER BY a.contact_id, lower(t.name), t.id",
    )
    .bind(tenant_id)
    .bind(contacts)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    let mut all: HashMap<Uuid, Vec<Tag>> = HashMap::new();
    for row in rows {
        all.entry(row.contact_id).or_default().push(row.tag);
    }
    Ok(all)
}

/// Add what is in other tables, and decrypt.
async fn complete(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    rows: Vec<Row>,
    definitions: &[Definition],
) -> Result<Vec<Contact>, Error> {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let mut identities = identities_of(tx, &ids).await?;
    let mut tags = tags_of(tx, &ids).await?;
    let mut contacts = Vec::with_capacity(rows.len());
    for row in rows {
        contacts.push(Contact {
            notes: open_notes(tx, keys, row.id, row.encrypted_notes).await?,
            id: row.id,
            phone: row.phone_e164,
            email: row.email,
            identities: identities.remove(&row.id).unwrap_or_default(),
            name: row.name,
            nickname: row.nickname,
            company: row.company,
            job_title: row.job_title,
            country: row.country,
            city: row.city,
            locale: row.locale,
            timezone: row.timezone,
            timezone_guessed: row.timezone_guessed,
            birthday: row.birthday,
            source: row.source,
            status: parse_status(&row.status)?,
            consent_status: row.consent_status,
            consent_updated_at: row.consent_updated_at,
            custom_fields: fields::by_key(&row.custom_fields.0, definitions),
            tags: tags.remove(&row.id).unwrap_or_default(),
            created_at: row.created_at,
            updated_at: row.updated_at,
        });
    }
    Ok(contacts)
}

/// Notes that cannot be read do not stand in the way of the rest of the contact.
async fn open_notes(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    id: Uuid,
    sealed: Option<Vec<u8>>,
) -> Result<Notes, Error> {
    let Some(sealed) = sealed else {
        return Ok(Notes::None);
    };
    let tenant_id = tx.tenant_id();
    let text = match keys.open(tx, tenant_id, &NOTES, id, &sealed).await {
        Err(e) if e.code() == ErrorCode::CapabilityNotSupported => return Ok(Notes::Unsupported),
        Err(e) => Err(e),
        Ok(bytes) => std::str::from_utf8(&bytes)
            .map(|text| Some(text.to_owned()))
            .map_err(|_| contents::damaged(&NOTES, id)),
    };
    let (text, _) = contents::readable(text)?;
    Ok(text.map_or(Notes::Unreadable, Notes::Text))
}

async fn seal_notes(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    id: Uuid,
    notes: Option<&str>,
) -> Result<Option<Vec<u8>>, Error> {
    let Some(notes) = notes else { return Ok(None) };
    let tenant_id = tx.tenant_id();
    keys.seal(tx, tenant_id, &NOTES, id, notes.as_bytes())
        .await
        .map(Some)
}

/// Another contact has this identity. Says which contact, but not the value.
fn exists(contact_id: Option<Uuid>, kind: IdentityType) -> Error {
    let contact_id = contact_id.map(|id| PrefixedId::from_uuid(IdPrefix::Contact, id));
    Error::new(ErrorCode::Conflict).with_details(json!({
        "reason": "contact_exists",
        "contact_id": contact_id,
        "identity": kind.as_str(),
    }))
}

/// Take an identity for a contact. Waits for another transaction that is taking or giving up the
/// same one.
async fn claim(tx: &mut TenantTx, contact_id: Uuid, identity: &Identity) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    for _ in 0..3 {
        let claimed = sqlx::query(
            "INSERT INTO contact_identities (id, tenant_id, contact_id, type, value, provider)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT ON CONSTRAINT contact_identities_key DO NOTHING",
        )
        .bind(new_uuid())
        .bind(tenant_id)
        .bind(contact_id)
        .bind(identity.kind.as_str())
        .bind(&identity.value)
        .bind(&identity.provider)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        if claimed.rows_affected() == 1 {
            return Ok(());
        }
        let holder: Option<Uuid> = sqlx::query_scalar(
            "SELECT contact_id FROM contact_identities
             WHERE tenant_id = $1 AND type = $2 AND value = $3
               AND provider IS NOT DISTINCT FROM $4",
        )
        .bind(tenant_id)
        .bind(identity.kind.as_str())
        .bind(&identity.value)
        .bind(&identity.provider)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
        if holder.is_some() {
            return Err(exists(holder, identity.kind));
        }
        // Given up in the meantime.
    }
    Err(exists(None, identity.kind))
}

async fn release(tx: &mut TenantTx, contact_id: Uuid, identity: &Identity) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query(
        "DELETE FROM contact_identities
         WHERE tenant_id = $1 AND contact_id = $2 AND type = $3 AND value = $4
           AND provider IS NOT DISTINCT FROM $5",
    )
    .bind(tenant_id)
    .bind(contact_id)
    .bind(identity.kind.as_str())
    .bind(&identity.value)
    .bind(&identity.provider)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn write_terms(tx: &mut TenantTx, id: Uuid, data: &Data) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query(
        "INSERT INTO contact_search_terms (tenant_id, contact_id, term)
         SELECT $1, $2, unnest($3::text[])",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(search::terms(data))
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn clear(tx: &mut TenantTx, statement: &'static str, id: Uuid) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query(statement)
        .bind(tenant_id)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

const DELETE_TERMS: &str =
    "DELETE FROM contact_search_terms WHERE tenant_id = $1 AND contact_id = $2";

/// Create a contact. Consent starts as `unknown`; recording it is a matter of its own.
/// `CONFLICT` with `contact_id` when another contact has one of the identities.
///
/// With notes, `tx` comes from `content_tx` for [`PURPOSE_CONTACTS`].
pub async fn create(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    new: &Changes,
    tag_ids: &BTreeSet<Uuid>,
    source: Source,
) -> Result<Contact, Error> {
    let notes = new.checked_notes()?.flatten();
    let settings = settings::get(tx).await?;
    let definitions = fields::list(tx).await?;
    let mut data = Data::default();
    data.apply(new, &settings, &definitions, true)?;
    let id = new_uuid();
    let notes = seal_notes(tx, keys, id, notes.as_deref()).await?;
    for identity in data.all_identities() {
        claim(tx, id, &identity).await?;
    }
    let tenant_id = tx.tenant_id();
    sqlx::query(
        "INSERT INTO contacts (id, tenant_id, phone_e164, email, name, nickname, company,
                               job_title, country, city, locale, timezone, timezone_guessed,
                               birthday, status, custom_fields, encrypted_notes, source)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(&data.phone)
    .bind(&data.email)
    .bind(&data.name)
    .bind(&data.nickname)
    .bind(&data.company)
    .bind(&data.job_title)
    .bind(&data.country)
    .bind(&data.city)
    .bind(&data.locale)
    .bind(&data.timezone)
    .bind(data.timezone_guessed)
    .bind(data.birthday)
    .bind(data.status.as_str())
    .bind(Json(&data.custom_fields))
    .bind(notes)
    .bind(source.as_str())
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    write_terms(tx, id, &data).await?;
    tags::assign(tx, id, tag_ids).await?;
    get(tx, keys, id).await
}

/// Apply `changes` to a contact from [`lock`]. Returns it with the names of the fields that
/// changed; notes count as changed whenever they are written.
///
/// With notes, `tx` comes from `content_tx` for [`PURPOSE_CONTACTS`].
pub async fn update(
    tx: &mut TenantTx,
    keys: &mut ContentKeys<'_>,
    contact: &Locked,
    changes: &Changes,
) -> Result<(Contact, Vec<&'static str>), Error> {
    let (id, before) = (contact.id, &contact.data);
    let notes = changes.checked_notes()?;
    let settings = settings::get(tx).await?;
    let definitions = fields::list(tx).await?;
    let mut data = before.clone();
    data.apply(changes, &settings, &definitions, false)?;
    let mut changed = data.changed_from(before);
    let writes_notes = match &notes {
        None => false,
        Some(None) => contact.has_notes,
        Some(Some(_)) => true,
    };
    if writes_notes {
        changed.push("notes");
    }
    if changed.is_empty() {
        return Ok((get(tx, keys, id).await?, changed));
    }
    let notes = seal_notes(tx, keys, id, notes.flatten().as_deref()).await?;

    // Taken and given up in one order, whatever that order means for this contact.
    let (old, new) = (before.all_identities(), data.all_identities());
    let steps: BTreeMap<&Identity, bool> = old
        .difference(&new)
        .map(|i| (i, false))
        .chain(new.difference(&old).map(|i| (i, true)))
        .collect();
    for (identity, wanted) in steps {
        if wanted {
            claim(tx, id, identity).await?;
        } else {
            release(tx, id, identity).await?;
        }
    }
    let tenant_id = tx.tenant_id();
    sqlx::query(
        "UPDATE contacts
         SET phone_e164 = $3, email = $4, name = $5, nickname = $6, company = $7, job_title = $8,
             country = $9, city = $10, locale = $11, timezone = $12, timezone_guessed = $13,
             birthday = $14, status = $15, custom_fields = $16,
             encrypted_notes = CASE WHEN $17 THEN $18 ELSE encrypted_notes END,
             updated_at = now()
         WHERE tenant_id = $1 AND id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(&data.phone)
    .bind(&data.email)
    .bind(&data.name)
    .bind(&data.nickname)
    .bind(&data.company)
    .bind(&data.job_title)
    .bind(&data.country)
    .bind(&data.city)
    .bind(&data.locale)
    .bind(&data.timezone)
    .bind(data.timezone_guessed)
    .bind(data.birthday)
    .bind(data.status.as_str())
    .bind(Json(&data.custom_fields))
    .bind(writes_notes)
    .bind(notes)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    if search::terms(&data) != search::terms(before) {
        clear(tx, DELETE_TERMS, id).await?;
        write_terms(tx, id, &data).await?;
    }
    Ok((get(tx, keys, id).await?, changed))
}

/// Delete a contact from [`lock`] for its tenant. Its identities can be used by another contact at
/// once, and it loses its tags. The row itself stays, with what is known about the person.
pub async fn delete(tx: &mut TenantTx, id: Uuid) -> Result<(), Error> {
    for statement in [
        "DELETE FROM contact_identities WHERE tenant_id = $1 AND contact_id = $2",
        DELETE_TERMS,
        "DELETE FROM contact_tags WHERE tenant_id = $1 AND contact_id = $2",
        "UPDATE contacts SET deleted_at = now(), updated_at = now()
         WHERE tenant_id = $1 AND id = $2",
    ] {
        clear(tx, statement, id).await?;
    }
    Ok(())
}

/// Add tags to a contact from [`lock`]. Returns how many it did not have yet.
pub async fn add_tags(
    tx: &mut TenantTx,
    contact: &Locked,
    tag_ids: &BTreeSet<Uuid>,
) -> Result<u64, Error> {
    tags::assign(tx, contact.id, tag_ids).await
}

/// Take a tag off a contact from [`lock`]. `false` when it did not have it.
pub async fn remove_tag(tx: &mut TenantTx, contact: &Locked, tag_id: Uuid) -> Result<bool, Error> {
    tags::unassign(tx, contact.id, tag_id).await
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use rustwa_storage::PgPool;
    use rustwa_storage::test_support::TestDb;
    use rustwa_tenancy::tenants::{self, NewTenant};
    use rustwa_tenancy::{PlatformAccess, TenantContext, platform_tx, tenant_tx};

    use super::*;

    async fn tenant(pool: &PgPool, name: &str) -> TenantContext {
        let new = NewTenant {
            name,
            country: Some("ID"),
            default_timezone: "Asia/Jakarta",
            default_locale: "id",
        };
        let mut tx = platform_tx(pool, PlatformAccess::Setup).await.unwrap();
        let ctx = tenants::create(&mut tx, &new).await.unwrap();
        tx.commit().await.unwrap();
        ctx
    }

    /// `count` contacts with the search terms that [`search::terms`] gives them. One in 20 has the
    /// tag, one in 50 is blocked.
    async fn generate(db: &TestDb, tenant_id: Uuid, tag_id: Uuid, count: i32) {
        let mut tx = db.pool().begin().await.unwrap();
        for sql in [
            "CREATE TEMP TABLE made ON COMMIT DROP AS
             SELECT (lpad(to_hex(1700000000000 + n), 12, '0') || '7' || '000' || '8' || '000'
                     || lpad(to_hex(n), 12, '0'))::uuid AS id, n,
                    '+62812' || lpad(n::text, 8, '0') AS phone,
                    (ARRAY['Ani','Budi','Citra','Dewi','Eko','Fajar','Gita','Hadi','Indah','Joko'])
                        [1 + n % 10] AS first,
                    'Keluarga' || (n % 5000) AS last
             FROM generate_series(1, $3::int) n WHERE $1::uuid IS NOT NULL AND $2::uuid IS NOT NULL",
            "INSERT INTO contacts (id, tenant_id, phone_e164, email, name, city, source, status,
                                   timezone)
             SELECT id, $1, phone, 'user' || n || '@mail' || n % 50 || '.example',
                    first || ' ' || last, 'Bandung', 'manual',
                    CASE WHEN n % 50 = 0 THEN 'blocked' ELSE 'active' END, 'Asia/Jakarta'
             FROM made WHERE $2::uuid IS NOT NULL AND $3::int IS NOT NULL",
            "INSERT INTO contact_identities (id, tenant_id, contact_id, type, value)
             SELECT gen_random_uuid(), $1, id, 'phone_e164', phone FROM made
             WHERE $2::uuid IS NOT NULL AND $3::int IS NOT NULL",
            "INSERT INTO contact_search_terms (tenant_id, contact_id, term)
             SELECT $1, id, unnest(ARRAY[lower(first), lower(last), substr(phone, 2),
                 'user' || n || '@mail' || n % 50 || '.example', 'mail' || n % 50 || '.example'])
             FROM made WHERE $2::uuid IS NOT NULL AND $3::int IS NOT NULL",
            "INSERT INTO contact_tags (tenant_id, contact_id, tag_id)
             SELECT $1, id, $2 FROM made WHERE n % 20 = 0 AND $3::int IS NOT NULL",
        ] {
            sqlx::query(sql)
                .bind(tenant_id)
                .bind(tag_id)
                .bind(count)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        for table in ["contacts", "contact_search_terms", "contact_tags"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("ANALYZE {table}")))
                .execute(db.pool())
                .await
                .unwrap();
        }
    }

    async fn plan(tx: &mut TenantTx, filter: &Filter<'_>) -> String {
        let explain = "EXPLAIN (ANALYZE, BUFFERS) SELECT";
        let mut sql = list_query(tx, explain, filter, 50, None)
            .await
            .unwrap()
            .unwrap();
        let lines: Vec<(String,)> = sql
            .build_query_as()
            .persistent(false)
            .fetch_all(&mut **tx)
            .await
            .unwrap();
        lines.into_iter().map(|(l,)| l + "\n").collect()
    }

    /// Under row-level security, as the application role. `RUSTWA_TEST_CONTACTS=100000` with
    /// `--nocapture` prints plans and times for a large tenant.
    #[tokio::test]
    async fn lists_and_searches_use_indexes() {
        let count: i32 = std::env::var("RUSTWA_TEST_CONTACTS")
            .ok()
            .map_or(2000, |n| n.parse().unwrap());
        let db = TestDb::new().await;
        let pool = db.app_pool().await;
        let ctx = tenant(&pool, "alpha").await;
        let mut tx = tenant_tx(&pool, &ctx).await.unwrap();
        let tag = tags::create(&mut tx, "vip", None).await.unwrap();
        tx.commit().await.unwrap();
        generate(&db, ctx.tenant_id(), tag.id, count).await;

        let query = |q| Filter {
            query: Some(q),
            ..Filter::default()
        };
        // With the number of matches, and whether the index on words is the best way to them. Words
        // that most contacts have are checked along the list instead.
        let status = |status| Filter {
            status: Some(status),
            ..Filter::default()
        };
        let cases = [
            ("first page", Filter::default(), count, false),
            ("status", status(Status::Blocked), count / 50, false),
            (
                "tag",
                Filter {
                    tag_id: Some(tag.id),
                    ..Filter::default()
                },
                count / 20,
                false,
            ),
            (
                "rare word",
                query("keluarga1999"),
                (count + 3001) / 5000,
                true,
            ),
            ("common word", query("ani"), count / 10, false),
            ("two words", query("budi keluarga1"), 50, false),
            ("two words, nobody", query("ani budi"), 0, false),
            (
                "tag, status, and word",
                Filter {
                    status: Some(Status::Blocked),
                    tag_id: Some(tag.id),
                    query: Some("ani"),
                },
                count / 100,
                false,
            ),
            ("whole number", query("0812 0000 0042"), 1, true),
            ("beginning of every number", query("0812"), count, false),
            ("address", query("user42@"), 1, true),
            ("nobody", query("zzz"), 0, true),
        ];
        for (name, filter, matches, by_word) in &cases {
            let mut tx = tenant_tx(&pool, &ctx).await.unwrap();
            let mut keys = ContentKeys::new(None);
            let mut best = f64::MAX;
            let mut found = 0;
            for _ in 0..5 {
                let start = Instant::now();
                let page = list(&mut tx, &mut keys, filter, 50, None).await.unwrap();
                best = best.min(start.elapsed().as_secs_f64() * 1000.0);
                found = page.items.len();
            }
            let expected = usize::try_from((*matches).min(50)).unwrap();
            assert_eq!(found, expected, "{name}");
            let shown = plan(&mut tx, filter).await;
            println!("== {name}: {found} rows, {best:.1} ms\n{shown}");
            // A small table is read as a whole, whatever its indexes are good for.
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            let shown = plan(&mut tx, filter).await;
            assert!(!shown.contains("Seq Scan"), "{name}:\n{shown}");
            let word_index = shown
                .lines()
                .any(|l| l.contains("Index Cond") && l.contains("term >="));
            assert!(word_index || !by_word, "{name}:\n{shown}");
        }
        pool.close().await;
        db.cleanup().await;
    }
}
