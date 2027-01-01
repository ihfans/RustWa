//! Fields that a tenant adds to its contacts.
//!
//! Values are stored under the ID of the definition. What happens to them:
//!
//! - Key and type never change. A different type is a different field.
//! - Removing an option of a choice keeps the values that use it, until somebody changes them.
//! - Making a field required does not touch contacts without it. From then on a new contact needs
//!   a value, and an existing value can be replaced but not removed.
//! - Deleting a definition hides its values at once. They leave a contact when its custom fields
//!   change next, and a new field with the same key starts empty.

use std::str::FromStr;

use rustwa_core::{Error, ErrorCode, new_uuid};
use rustwa_tenancy::{TenantTx, db_err, is_unique_violation};
use serde_json::{Map, Number, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{data, enforce_limit, invalid, line, paragraph};

pub const MAX_PER_TENANT: i64 = 50;
pub const MAX_OPTIONS: usize = 100;
const MAX_KEY_CHARS: usize = 50;
const MAX_LABEL_CHARS: usize = 100;
const MAX_OPTION_CHARS: usize = 100;
pub const MAX_TEXT_CHARS: usize = 1000;
/// All custom fields of a contact as JSON.
pub const MAX_TOTAL_BYTES: usize = 16 * 1024;
const MAX_NUMBER: f64 = 1e15;
const MAX_DECIMALS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    Text,
    Number,
    Date,
    Choice,
    Boolean,
}

impl FieldType {
    pub const ALL: [Self; 5] = [
        Self::Text,
        Self::Number,
        Self::Date,
        Self::Choice,
        Self::Boolean,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Date => "date",
            Self::Choice => "choice",
            Self::Boolean => "boolean",
        }
    }
}

impl FromStr for FieldType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        Self::ALL.into_iter().find(|t| t.as_str() == s).ok_or(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub id: Uuid,
    pub key: String,
    pub label: String,
    pub kind: FieldType,
    /// Choices, empty for other types.
    pub options: Vec<String>,
    pub required: bool,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    key: String,
    label: String,
    r#type: String,
    options: Vec<String>,
    required: bool,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

impl TryFrom<Row> for Definition {
    type Error = Error;

    fn try_from(row: Row) -> Result<Self, Error> {
        Ok(Self {
            id: row.id,
            key: row.key,
            label: row.label,
            kind: row
                .r#type
                .parse()
                .map_err(|()| Error::internal("unknown contact field type in database"))?,
            options: row.options,
            required: row.required,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

const COLUMNS: &str = "id, key, label, type, options, required, created_at, updated_at";

#[derive(Debug, Clone)]
pub struct NewField {
    pub key: String,
    pub label: String,
    pub kind: FieldType,
    pub options: Vec<String>,
    pub required: bool,
}

/// Fields to change; `None` keeps the current value.
#[derive(Debug, Clone, Default)]
pub struct FieldChanges {
    pub label: Option<String>,
    pub options: Option<Vec<String>>,
    pub required: Option<bool>,
}

fn check_label(raw: &str) -> Result<String, Error> {
    line(raw, MAX_LABEL_CHARS)
        .and_then(|l| l.ok_or("required"))
        .map_err(|reason| invalid("label", reason))
}

fn check_options(kind: FieldType, raw: &[String]) -> Result<Vec<String>, Error> {
    let bad = |reason| invalid("options", reason);
    if kind != FieldType::Choice {
        return if raw.is_empty() {
            Ok(Vec::new())
        } else {
            Err(bad("only_for_choice"))
        };
    }
    if raw.is_empty() {
        return Err(bad("required"));
    }
    if raw.len() > MAX_OPTIONS {
        return Err(bad("too_many"));
    }
    let mut options = Vec::with_capacity(raw.len());
    for option in raw {
        let option = line(option, MAX_OPTION_CHARS)
            .and_then(|o| o.ok_or("invalid"))
            .map_err(bad)?;
        if options.contains(&option) {
            return Err(bad("duplicate"));
        }
        options.push(option);
    }
    Ok(options)
}

/// Every field, oldest first. There are never more than [`MAX_PER_TENANT`].
pub async fn list(tx: &mut TenantTx) -> Result<Vec<Definition>, Error> {
    let tenant_id = tx.tenant_id();
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM contact_field_definitions WHERE tenant_id = $1 ORDER BY id"
    )))
    .bind(tenant_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    rows.into_iter().map(Definition::try_from).collect()
}

pub async fn get(tx: &mut TenantTx, id: Uuid) -> Result<Definition, Error> {
    fetch(tx, id, "").await
}

/// [`get`], and hold the row until the transaction ends.
pub async fn lock(tx: &mut TenantTx, id: Uuid) -> Result<Definition, Error> {
    fetch(tx, id, "FOR UPDATE").await
}

async fn fetch(tx: &mut TenantTx, id: Uuid, locking: &str) -> Result<Definition, Error> {
    let tenant_id = tx.tenant_id();
    let row: Option<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM contact_field_definitions WHERE tenant_id = $1 AND id = $2 {locking}"
    )))
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    row.ok_or(ErrorCode::NotFound)?.try_into()
}

pub async fn create(tx: &mut TenantTx, new: &NewField) -> Result<Definition, Error> {
    let key = new.key.as_str();
    let well_formed = key.len() <= MAX_KEY_CHARS
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !well_formed {
        return Err(invalid("key", "invalid"));
    }
    let label = check_label(&new.label)?;
    let options = check_options(new.kind, &new.options)?;
    enforce_limit(
        tx,
        "contact_field_definitions",
        "max_contact_fields",
        MAX_PER_TENANT,
    )
    .await?;
    let tenant_id = tx.tenant_id();
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "INSERT INTO contact_field_definitions (id, tenant_id, key, label, type, options, required)
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {COLUMNS}"
    )))
    .bind(new_uuid())
    .bind(tenant_id)
    .bind(key)
    .bind(label)
    .bind(new.kind.as_str())
    .bind(options)
    .bind(new.required)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| {
        if is_unique_violation(&e) {
            Error::new(ErrorCode::Conflict).with_details(json!({ "reason": "key_taken" }))
        } else {
            db_err(e)
        }
    })?;
    row.try_into()
}

/// Apply `changes` to a field from [`lock`].
pub async fn update(
    tx: &mut TenantTx,
    before: &Definition,
    changes: &FieldChanges,
) -> Result<Definition, Error> {
    let label = match &changes.label {
        Some(raw) => check_label(raw)?,
        None => before.label.clone(),
    };
    let options = match &changes.options {
        Some(raw) => check_options(before.kind, raw)?,
        None => before.options.clone(),
    };
    let tenant_id = tx.tenant_id();
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE contact_field_definitions
         SET label = $3, options = $4, required = $5, updated_at = now()
         WHERE tenant_id = $1 AND id = $2 RETURNING {COLUMNS}"
    )))
    .bind(tenant_id)
    .bind(before.id)
    .bind(label)
    .bind(options)
    .bind(changes.required.unwrap_or(before.required))
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    row.try_into()
}

/// Delete a field from [`lock`]. Its values are no longer shown anywhere.
pub async fn delete(tx: &mut TenantTx, id: Uuid) -> Result<(), Error> {
    let tenant_id = tx.tenant_id();
    sqlx::query("DELETE FROM contact_field_definitions WHERE tenant_id = $1 AND id = $2")
        .bind(tenant_id)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Where the value of a field is in `contacts.custom_fields`.
fn slot(id: Uuid) -> String {
    id.simple().to_string()
}

/// The stored values of fields that exist, by key.
pub(crate) fn by_key(stored: &Map<String, Value>, fields: &[Definition]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|f| Some((f.key.clone(), stored.get(&slot(f.id))?.clone())))
        .collect()
}

/// The form in which a value is stored, `None` when it is empty.
fn check(field: &Definition, value: &Value) -> Result<Option<Value>, &'static str> {
    Ok(match (field.kind, value) {
        (_, Value::Null) => None,
        (FieldType::Text, Value::String(s)) => paragraph(s, MAX_TEXT_CHARS)?.map(Value::String),
        (FieldType::Number, Value::Number(n)) => Some(Value::Number(check_number(n)?)),
        (FieldType::Date, Value::String(s)) => {
            data::parse_date(s).ok_or("invalid")?;
            Some(Value::String(s.trim().to_owned()))
        }
        (FieldType::Choice, Value::String(s)) => {
            let option = field.options.iter().find(|o| *o == s.trim());
            Some(Value::String(option.ok_or("not_an_option")?.clone()))
        }
        (FieldType::Boolean, Value::Bool(b)) => Some(Value::Bool(*b)),
        _ => return Err("invalid"),
    })
}

/// PostgreSQL writes numbers out in full, so the size and the decimals are limited.
fn check_number(n: &Number) -> Result<Number, &'static str> {
    let value = n.as_f64().ok_or("invalid")?;
    let decimals = value
        .to_string()
        .split_once('.')
        .map_or(0, |(_, decimals)| decimals.len());
    if value.abs() > MAX_NUMBER || decimals > MAX_DECIMALS {
        return Err("out_of_range");
    }
    Ok(n.clone())
}

/// Apply changes by key to the stored values. Values of deleted fields are dropped. With
/// `complete` every required field needs a value, otherwise only those that change.
pub(crate) fn merge(
    stored: &mut Map<String, Value>,
    fields: &[Definition],
    changes: &Map<String, Value>,
    complete: bool,
) -> Result<(), Value> {
    let mut problems = Map::new();
    stored.retain(|key, _| fields.iter().any(|f| slot(f.id) == *key));
    for (key, value) in changes {
        let Some(field) = fields.iter().find(|f| f.key == *key) else {
            // The key comes from the client, so the answer does not grow with it.
            let shown: String = key.chars().take(MAX_KEY_CHARS).collect();
            problems.insert(shown, "unknown".into());
            continue;
        };
        match check(field, value) {
            Ok(Some(value)) => {
                stored.insert(slot(field.id), value);
            }
            Ok(None) if field.required => {
                problems.insert(key.clone(), "required".into());
            }
            Ok(None) => {
                stored.remove(&slot(field.id));
            }
            Err(reason) => {
                problems.insert(key.clone(), reason.into());
            }
        }
    }
    if complete {
        for field in fields.iter().filter(|f| f.required) {
            if !stored.contains_key(&slot(field.id)) && !problems.contains_key(&field.key) {
                problems.insert(field.key.clone(), "required".into());
            }
        }
    }
    if !problems.is_empty() {
        return Err(problems.into());
    }
    if serde_json::to_string(stored).map_or(usize::MAX, |s| s.len()) > MAX_TOTAL_BYTES {
        return Err("too_large".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, kind: FieldType) -> Definition {
        Definition {
            id: new_uuid(),
            key: key.into(),
            label: key.into(),
            kind,
            options: if kind == FieldType::Choice {
                vec!["Gold".into(), "Silver".into()]
            } else {
                Vec::new()
            },
            required: false,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn values_by_type() {
        use FieldType::*;
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        for (kind, value, expected) in [
            (Text, json!(" hi\nyou "), Ok(Some(json!("hi\nyou")))),
            (Text, json!("  "), Ok(None)),
            (Text, json!("a\0"), Err("invalid")),
            (Text, json!(long), Err("too_long")),
            (Text, json!(1), Err("invalid")),
            (Number, json!(12.5), Ok(Some(json!(12.5)))),
            (Number, json!(-3), Ok(Some(json!(-3)))),
            (Number, json!(1e300), Err("out_of_range")),
            (Number, json!(1e-300), Err("out_of_range")),
            (Number, json!("1"), Err("invalid")),
            (Date, json!("2028-02-29"), Ok(Some(json!("2028-02-29")))),
            (Date, json!("2027-02-29"), Err("invalid")),
            (Date, json!("29/02/2028"), Err("invalid")),
            (Choice, json!("Gold"), Ok(Some(json!("Gold")))),
            (Choice, json!("gold"), Err("not_an_option")),
            (Boolean, json!(false), Ok(Some(json!(false)))),
            (Boolean, json!("yes"), Err("invalid")),
            (Boolean, Value::Null, Ok(None)),
        ] {
            assert_eq!(check(&field("f", kind), &value), expected, "{value}");
        }
    }

    #[test]
    fn changes_are_merged() {
        let (mut a, b) = (field("a", FieldType::Text), field("b", FieldType::Number));
        let mut stored = Map::new();
        stored.insert("gone".into(), json!("left over"));
        let set = object(json!({"a": "x", "b": 2}));
        merge(&mut stored, &[a.clone(), b.clone()], &set, true).unwrap();
        let fields = [a.clone(), b.clone()];
        assert_eq!(by_key(&stored, &fields), set);
        assert_eq!(stored.len(), 2);

        let remove = object(json!({"a": null}));
        merge(&mut stored.clone(), &fields, &remove, false).unwrap();
        a.required = true;
        let fields = [a, b.clone()];
        let e = merge(&mut stored.clone(), &fields, &remove, false).unwrap_err();
        assert_eq!(e, json!({"a": "required"}));
        // Only a new contact has to be complete.
        let other = object(json!({"b": 3}));
        merge(&mut Map::new(), &fields, &other, false).unwrap();
        let e = merge(&mut Map::new(), &fields, &other, true).unwrap_err();
        assert_eq!(e, json!({"a": "required"}));
        let e = merge(&mut stored, &[b], &object(json!({"c": 1})), false).unwrap_err();
        assert_eq!(e, json!({"c": "unknown"}));
    }

    #[test]
    fn the_total_is_limited() {
        let fields: Vec<_> = (0..17)
            .map(|i| field(&format!("f{i}"), FieldType::Text))
            .collect();
        let values: Map<_, _> = fields
            .iter()
            .map(|f| (f.key.clone(), json!("x".repeat(MAX_TEXT_CHARS))))
            .collect();
        let e = merge(&mut Map::new(), &fields, &values, true).unwrap_err();
        assert_eq!(e, json!("too_large"));
    }

    #[test]
    fn options_belong_to_choices() {
        let options = |raw: &[&str]| -> Vec<String> { raw.iter().map(|s| (*s).into()).collect() };
        let choice = FieldType::Choice;
        assert_eq!(
            check_options(choice, &options(&[" A ", "B"])).unwrap(),
            ["A", "B"]
        );
        for bad in [&[][..], &["A", "A "], &[""], &["x"; 101]] {
            assert!(check_options(choice, &options(bad)).is_err());
        }
        assert!(check_options(FieldType::Text, &options(&["A"])).is_err());
    }
}
