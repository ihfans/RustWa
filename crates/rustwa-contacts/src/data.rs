use std::collections::BTreeSet;
use std::str::FromStr;

use rustwa_core::Error;
use serde_json::{Map, Value};
use time::macros::format_description;
use time::{Date, OffsetDateTime};

use crate::fields::{self, Definition};
use crate::identity::{Identity, IdentityType};
use crate::settings::ContactSettings;
use crate::{geo, line, paragraph, phone};

pub(crate) const MAX_NOTES_CHARS: usize = 5000;
/// Next to the phone number and the email address.
const MAX_IDENTITIES: usize = 20;
const MAX_LOCALE_CHARS: usize = 35;
const FIRST_BIRTH_YEAR: i32 = 1900;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Active,
    Blocked,
    /// The number has no WhatsApp account.
    Invalid,
}

impl Status {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Blocked => "blocked",
            Self::Invalid => "invalid",
        }
    }
}

impl FromStr for Status {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        [Self::Active, Self::Blocked, Self::Invalid]
            .into_iter()
            .find(|v| v.as_str() == s)
            .ok_or(())
    }
}

/// `None` keeps the current value, `Some(None)` removes it. Empty text removes as well.
type Change = Option<Option<String>>;

/// What somebody wants to have in a contact, unchecked. For a new contact, what is `None` stays
/// empty.
#[derive(Clone, Default)]
pub struct Changes {
    pub phone: Change,
    pub email: Change,
    /// All identities except the phone number and the email address.
    pub identities: Option<Vec<Identity>>,
    pub name: Change,
    pub nickname: Change,
    pub company: Change,
    pub job_title: Change,
    pub country: Change,
    pub city: Change,
    pub locale: Change,
    /// Removing it goes back to the one that is assumed for the country.
    pub timezone: Change,
    pub birthday: Change,
    pub notes: Change,
    pub status: Option<Status>,
    /// By key. `null` removes a value, other fields keep theirs.
    pub custom_fields: Option<Map<String, Value>>,
}

impl Changes {
    /// Whether there are notes to encrypt, which needs a data key.
    pub fn writes_notes(&self) -> bool {
        matches!(&self.notes, Some(Some(text)) if !text.trim().is_empty())
    }

    /// Notes as they are going to be stored.
    pub(crate) fn checked_notes(&self) -> Result<Option<Option<String>>, Error> {
        match &self.notes {
            None => Ok(None),
            Some(None) => Ok(Some(None)),
            Some(Some(raw)) => paragraph(raw, MAX_NOTES_CHARS)
                .map(Some)
                .map_err(|reason| crate::invalid("notes", reason)),
        }
    }
}

/// Everything about a contact that is not encrypted, checked.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Data {
    pub phone: Option<String>,
    pub email: Option<String>,
    pub identities: BTreeSet<Identity>,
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
    pub status: Status,
    /// By ID of the definition.
    pub custom_fields: Map<String, Value>,
}

/// `YYYY-MM-DD`
pub(crate) fn parse_date(raw: &str) -> Option<Date> {
    Date::parse(raw.trim(), format_description!("[year]-[month]-[day]"))
        .ok()
        .filter(|d| (1..=9999).contains(&d.year()))
}

/// Trim and lowercase an address and check its rough shape.
fn check_email(raw: &str) -> Result<Option<String>, &'static str> {
    let Some(email) = line(raw, 254)? else {
        return Ok(None);
    };
    let email = email.to_lowercase();
    let (local, domain) = email.rsplit_once('@').ok_or("invalid")?;
    let ok = !local.is_empty()
        && !local.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && email.chars().count() <= 254
        && !email.contains(char::is_whitespace);
    if ok { Ok(Some(email)) } else { Err("invalid") }
}

/// Shape of a BCP 47 tag such as `id` or `pt-BR`.
fn check_locale(raw: &str) -> Result<Option<String>, &'static str> {
    let Some(locale) = line(raw, MAX_LOCALE_CHARS)? else {
        return Ok(None);
    };
    let locale = locale.replace('_', "-");
    let mut parts = locale.split('-');
    let ok = parts
        .next()
        .is_some_and(|l| (2..=3).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphabetic()))
        && parts
            .all(|p| (1..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()));
    if ok { Ok(Some(locale)) } else { Err("invalid") }
}

fn check_birthday(raw: &str) -> Result<Option<Date>, &'static str> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let date = parse_date(raw).ok_or("invalid")?;
    // Somewhere the next day has begun already.
    let latest = OffsetDateTime::now_utc().date().next_day();
    if date.year() < FIRST_BIRTH_YEAR || latest.is_some_and(|d| date > d) {
        return Err("invalid");
    }
    Ok(Some(date))
}

fn known(
    raw: &str,
    find: impl Fn(&str) -> Option<&'static str>,
) -> Result<Option<String>, &'static str> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    find(raw).map(|v| Some(v.to_owned())).ok_or("invalid")
}

struct Problems(Map<String, Value>);

impl Problems {
    fn set<T>(
        &mut self,
        field: &str,
        target: &mut Option<T>,
        change: &Change,
        check: impl FnOnce(&str) -> Result<Option<T>, &'static str>,
    ) {
        let Some(change) = change else { return };
        match change.as_deref().map_or(Ok(None), check) {
            Ok(value) => *target = value,
            Err(reason) => {
                self.0.insert(field.to_owned(), reason.into());
            }
        }
    }
}

impl Data {
    /// Check `changes` and apply them. `new` = for a contact that does not exist yet.
    pub(crate) fn apply(
        &mut self,
        changes: &Changes,
        settings: &ContactSettings,
        definitions: &[Definition],
        new: bool,
    ) -> Result<(), Error> {
        let mut problems = Problems(Map::new());
        let before = (self.phone.clone(), self.country.clone());
        let p = &mut problems;
        p.set("phone_number", &mut self.phone, &changes.phone, |raw| {
            if raw.trim().is_empty() {
                return Ok(None);
            }
            phone::normalize(raw, settings.default_country.as_deref())
                .map(|phone| Some(phone.e164))
                .map_err(phone::PhoneError::reason)
        });
        p.set("email", &mut self.email, &changes.email, check_email);
        p.set("name", &mut self.name, &changes.name, |s| line(s, 200));
        p.set("nickname", &mut self.nickname, &changes.nickname, |s| {
            line(s, 100)
        });
        p.set("company", &mut self.company, &changes.company, |s| {
            line(s, 200)
        });
        p.set("job_title", &mut self.job_title, &changes.job_title, |s| {
            line(s, 100)
        });
        p.set("city", &mut self.city, &changes.city, |s| line(s, 100));
        p.set("country", &mut self.country, &changes.country, |s| {
            known(s, geo::country)
        });
        p.set("locale", &mut self.locale, &changes.locale, check_locale);
        p.set("birthday", &mut self.birthday, &changes.birthday, |s| {
            check_birthday(s)
        });
        p.set("timezone", &mut self.timezone, &changes.timezone, |s| {
            known(s, geo::timezone)
        });
        if let Some(raw) = &changes.identities {
            self.set_identities(raw, p);
        }
        if let Some(status) = changes.status {
            self.status = status;
        }
        if new || changes.custom_fields.is_some() {
            let none = Map::new();
            let values = changes.custom_fields.as_ref().unwrap_or(&none);
            if let Err(e) = fields::merge(&mut self.custom_fields, definitions, values, new) {
                p.0.insert("custom_fields".into(), e);
            }
        }
        if problems.0.is_empty() && self.all_identities().is_empty() {
            problems.0.insert("identities".into(), "required".into());
        }
        if !problems.0.is_empty() {
            return Err(Error::validation(problems.0.into()));
        }

        if changes.timezone.is_some() && self.timezone.is_some() {
            self.timezone_guessed = false;
        } else if new
            || changes.timezone.is_some()
            || ((self.timezone.is_none() || self.timezone_guessed)
                && before != (self.phone.clone(), self.country.clone()))
        {
            self.timezone = self.guess_timezone(&settings.workspace_timezone);
            self.timezone_guessed = self.timezone.is_some();
        }
        Ok(())
    }

    /// From the country somebody entered, otherwise from that of the number.
    fn guess_timezone(&self, workspace: &str) -> Option<String> {
        let country = match &self.country {
            Some(country) => country.as_str(),
            None => phone::country_of(self.phone.as_deref()?)?,
        };
        geo::guess_timezone(country, workspace).map(str::to_owned)
    }

    fn set_identities(&mut self, raw: &[Identity], problems: &mut Problems) {
        if raw.len() > MAX_IDENTITIES {
            problems.0.insert("identities".into(), "too_many".into());
            return;
        }
        match raw.iter().map(Identity::normalize).collect() {
            Ok(identities) => self.identities = identities,
            Err(reason) => {
                problems.0.insert("identities".into(), reason.into());
            }
        }
    }

    /// Identities including the phone number and the email address, in the order in which they are
    /// claimed.
    pub(crate) fn all_identities(&self) -> BTreeSet<Identity> {
        let phone = self
            .phone
            .iter()
            .map(|p| Identity::new(IdentityType::PhoneE164, p));
        let email = self
            .email
            .iter()
            .map(|e| Identity::new(IdentityType::Email, e));
        self.identities
            .iter()
            .cloned()
            .chain(phone)
            .chain(email)
            .collect()
    }

    /// Names of the fields that differ, for the audit log.
    pub(crate) fn changed_from(&self, before: &Self) -> Vec<&'static str> {
        [
            ("phone_number", self.phone != before.phone),
            ("email", self.email != before.email),
            ("identities", self.identities != before.identities),
            ("name", self.name != before.name),
            ("nickname", self.nickname != before.nickname),
            ("company", self.company != before.company),
            ("job_title", self.job_title != before.job_title),
            ("country", self.country != before.country),
            ("city", self.city != before.city),
            ("locale", self.locale != before.locale),
            (
                "timezone",
                (&self.timezone, self.timezone_guessed)
                    != (&before.timezone, before.timezone_guessed),
            ),
            ("birthday", self.birthday != before.birthday),
            ("status", self.status != before.status),
            ("custom_fields", self.custom_fields != before.custom_fields),
        ]
        .into_iter()
        .filter_map(|(name, differs)| differs.then_some(name))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings() -> ContactSettings {
        ContactSettings {
            default_country: Some("ID".into()),
            inherited: false,
            workspace_timezone: "Asia/Jakarta".into(),
        }
    }

    fn set(value: &str) -> Change {
        Some(Some(value.into()))
    }

    fn apply(data: &mut Data, changes: Changes) -> Result<(), Value> {
        let new = *data == Data::default();
        data.apply(&changes, &settings(), &[], new)
            .map_err(|e| e.details().cloned().unwrap())
    }

    #[test]
    fn absent_keeps_and_null_removes() {
        let mut data = Data::default();
        let first = Changes {
            phone: set("0812 3456 7890"),
            name: set(" Ani "),
            city: set("Bandung"),
            ..Changes::default()
        };
        apply(&mut data, first).unwrap();
        let before = data.clone();
        let second = Changes {
            name: Some(None),
            city: set("  "),
            birthday: set("1990-04-30"),
            ..Changes::default()
        };
        apply(&mut data, second).unwrap();
        assert!(data.name.is_none() && data.city.is_none());
        assert_eq!(data.phone.as_deref(), Some("+6281234567890"));
        assert_eq!(data.changed_from(&before), ["name", "city", "birthday"]);
        assert!(data.changed_from(&data.clone()).is_empty());
    }

    #[test]
    fn the_time_zone_follows_the_country_until_somebody_sets_it() {
        let mut data = Data::default();
        let zone = |d: &Data| (d.timezone.clone(), d.timezone_guessed);
        let phone = |raw| Changes {
            phone: set(raw),
            ..Changes::default()
        };
        apply(&mut data, phone("081234567890")).unwrap();
        assert_eq!(zone(&data), (Some("Asia/Jakarta".into()), true));
        apply(&mut data, phone("+6581234567")).unwrap();
        assert_eq!(zone(&data), (Some("Asia/Singapore".into()), true));
        // Clocks differ there.
        apply(&mut data, phone("+12015550123")).unwrap();
        assert_eq!(zone(&data), (None, false));
        // Where somebody lives counts more than where the number is from.
        let country = Changes {
            country: set("my"),
            ..Changes::default()
        };
        apply(&mut data, country).unwrap();
        assert_eq!(zone(&data), (Some("Asia/Kuala_Lumpur".into()), true));
        let chosen = Changes {
            timezone: set("America/New_York"),
            ..Changes::default()
        };
        apply(&mut data, chosen).unwrap();
        apply(&mut data, phone("+6581234567")).unwrap();
        assert_eq!(zone(&data), (Some("America/New_York".into()), false));
        let back = Changes {
            timezone: Some(None),
            ..Changes::default()
        };
        apply(&mut data, back).unwrap();
        assert_eq!(zone(&data), (Some("Asia/Kuala_Lumpur".into()), true));
    }

    #[test]
    fn every_problem_is_named_without_its_value() {
        let changes = Changes {
            phone: set("0812"),
            email: set("nobody"),
            name: set("a\nb"),
            company: set(&"x".repeat(201)),
            country: set("XX"),
            locale: set("indonesian"),
            timezone: set("WIB"),
            birthday: set("1890-01-01"),
            identities: Some(vec![Identity::new(IdentityType::WaId, "a b")]),
            custom_fields: Some(json!({"level": 1}).as_object().unwrap().clone()),
            ..Changes::default()
        };
        let problems = apply(&mut Data::default(), changes).unwrap_err();
        assert_eq!(
            problems,
            json!({
                "phone_number": "invalid", "email": "invalid", "name": "invalid", "company": "too_long",
                "country": "invalid", "locale": "invalid", "timezone": "invalid",
                "birthday": "invalid", "identities": "invalid",
                "custom_fields": {"level": "unknown"},
            })
        );
    }

    #[test]
    fn somebody_has_to_be_recognisable() {
        let name = Changes {
            name: set("Ani"),
            ..Changes::default()
        };
        let required = json!({"identities": "required"});
        assert_eq!(
            apply(&mut Data::default(), name.clone()).unwrap_err(),
            required
        );
        let username = Changes {
            identities: Some(vec![Identity::new(IdentityType::Username, "@Ani")]),
            ..name
        };
        let mut data = Data::default();
        apply(&mut data, username).unwrap();
        let none = Changes {
            identities: Some(Vec::new()),
            ..Changes::default()
        };
        assert_eq!(apply(&mut data, none).unwrap_err(), required);
    }

    #[test]
    fn shapes() {
        assert_eq!(check_locale("pt_BR").unwrap().unwrap(), "pt-BR");
        assert!(check_locale("x").is_err() && check_locale("id-").is_err());
        assert_eq!(
            check_email(" Ani@Example.COM ").unwrap().unwrap(),
            "ani@example.com"
        );
        for bad in ["a@b", "@b.c", "a b@c.d", "a@b@c.d", "a@.c"] {
            assert!(check_email(bad).is_err(), "{bad}");
        }
        assert!(check_birthday("9999-01-01").is_err());
    }
}
