use std::str::FromStr;

/// What a contact can be recognised by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IdentityType {
    PhoneE164,
    Email,
    /// ID that WhatsApp uses for a person.
    WaId,
    /// ID of a person that is specific to one business.
    Bsuid,
    /// WhatsApp username.
    Username,
    /// ID in another system.
    External,
}

impl IdentityType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PhoneE164 => "phone_e164",
            Self::Email => "email",
            Self::WaId => "wa_id",
            Self::Bsuid => "bsuid",
            Self::Username => "username",
            Self::External => "external",
        }
    }
}

impl FromStr for IdentityType {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        [
            Self::PhoneE164,
            Self::Email,
            Self::WaId,
            Self::Bsuid,
            Self::Username,
            Self::External,
        ]
        .into_iter()
        .find(|t| t.as_str() == s)
        .ok_or(())
    }
}

/// The order is the one in which identities are claimed, so that two transactions never wait for
/// each other.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub kind: IdentityType,
    pub value: String,
    /// Which system an external ID comes from.
    pub provider: Option<String>,
}

const MAX_VALUE_CHARS: usize = 255;
const MAX_PROVIDER_CHARS: usize = 64;

impl Identity {
    pub(crate) fn new(kind: IdentityType, value: impl Into<String>) -> Self {
        Self {
            kind,
            value: value.into(),
            provider: None,
        }
    }

    /// Check one that came in next to the phone number and the email address.
    pub(crate) fn normalize(&self) -> Result<Self, &'static str> {
        let value = crate::line(&self.value, MAX_VALUE_CHARS)?.ok_or("invalid")?;
        let spaces = value.contains(char::is_whitespace);
        let value = match self.kind {
            // These have their own fields, which check them.
            IdentityType::PhoneE164 | IdentityType::Email => return Err("type_invalid"),
            IdentityType::External => value,
            _ if spaces => return Err("invalid"),
            IdentityType::Username => {
                let name = value.strip_prefix('@').unwrap_or(&value).to_lowercase();
                if name.is_empty() || name.chars().count() > MAX_VALUE_CHARS {
                    return Err("invalid");
                }
                name
            }
            IdentityType::WaId | IdentityType::Bsuid => value,
        };
        let provider = match self.provider.as_deref() {
            None => None,
            Some(p) => crate::line(p, MAX_PROVIDER_CHARS).map_err(|_| "provider_invalid")?,
        };
        if provider.is_some() && self.kind != IdentityType::External {
            return Err("provider_invalid");
        }
        Ok(Self {
            kind: self.kind,
            value,
            provider,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identities_have_one_form() {
        let value = |kind, raw: &str| Identity::new(kind, raw).normalize().map(|i| i.value);
        assert_eq!(
            value(IdentityType::Username, " @Ani_99 ").unwrap(),
            "ani_99"
        );
        assert_eq!(value(IdentityType::External, "CRM 7").unwrap(), "CRM 7");
        assert_eq!(value(IdentityType::WaId, "62812 34"), Err("invalid"));
        assert_eq!(value(IdentityType::Username, "@"), Err("invalid"));
        assert_eq!(value(IdentityType::Bsuid, ""), Err("invalid"));
        assert_eq!(value(IdentityType::Email, "a@b.c"), Err("type_invalid"));
        let long = "x".repeat(256);
        assert_eq!(value(IdentityType::External, &long), Err("too_long"));
        let with = |kind| Identity {
            provider: Some("crm".into()),
            ..Identity::new(kind, "1")
        };
        assert!(with(IdentityType::External).normalize().is_ok());
        let refused = with(IdentityType::WaId).normalize();
        assert_eq!(refused.err(), Some("provider_invalid"));
    }
}
