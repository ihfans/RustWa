//! Phone numbers. The only module that knows the `rlibphonenumber` crate.

use rlibphonenumber::{PHONE_NUMBER_UTIL, PhoneNumberFormat, Region};

use crate::geo;

const MAX_CHARS: usize = 40;

#[derive(Clone, PartialEq, Eq)]
pub struct Phone {
    /// E.164, such as `+6281234567890`.
    pub e164: String,
    /// Country of the number. `None` when several share its range.
    pub country: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneError {
    /// Not a number that exists in its country.
    Invalid,
    /// Written without a country code, and there is no default country.
    CountryRequired,
}

impl PhoneError {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::CountryRequired => "country_required",
        }
    }
}

/// Invisible marks that come along when a number is copied from a contact list.
const fn is_mark(c: char) -> bool {
    matches!(
        c,
        '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'
    )
}

/// Normalise a number the way people write it. One without `+` belongs to `default_country`.
///
/// Only the spelling is changed. A number that is not valid in its country is refused and never
/// repaired.
pub fn normalize(raw: &str, default_country: Option<&str>) -> Result<Phone, PhoneError> {
    let text: String = raw
        .chars()
        .filter(|c| !is_mark(*c))
        .map(|c| if c == '\u{a0}' { ' ' } else { c })
        .collect();
    let text = text.trim();
    let international = text.starts_with('+');
    let digits = text.strip_prefix('+').unwrap_or(text);
    // Anything else, such as letters or an extension, would be dropped or interpreted.
    if digits.chars().count() > MAX_CHARS
        || !digits
            .chars()
            .all(|c| c.is_ascii_digit() || " -.()/".contains(c))
        || !digits.contains(|c: char| c.is_ascii_digit())
    {
        return Err(PhoneError::Invalid);
    }
    let region: Option<Region> = if international {
        None
    } else {
        let code = default_country.ok_or(PhoneError::CountryRequired)?;
        Some(region(code).ok_or(PhoneError::CountryRequired)?)
    };
    let number = PHONE_NUMBER_UTIL
        .parse(text, region)
        .map_err(|_| PhoneError::Invalid)?;
    if !number.is_valid() || number.extension.is_some() {
        return Err(PhoneError::Invalid);
    }
    let e164 = number.format_as(PhoneNumberFormat::E164).into_owned();
    // What is stored has to mean the same number when it is read again.
    if PHONE_NUMBER_UTIL
        .parse(&e164, None)
        .is_ok_and(|n| n.is_valid())
        && (8..=16).contains(&e164.len())
    {
        Ok(Phone {
            country: number
                .get_region_code()
                .and_then(|r| geo::country(&r.to_string())),
            e164,
        })
    } else {
        Err(PhoneError::Invalid)
    }
}

/// The region behind a country code in upper case, if its numbers are known.
fn region(country: &str) -> Option<Region> {
    // The crate takes lower case too.
    if !country.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let region = country.parse().ok()?;
    PHONE_NUMBER_UTIL
        .get_country_code_for_region(region)
        .map(|_| region)
}

/// Country of a stored number.
pub(crate) fn country_of(e164: &str) -> Option<&'static str> {
    normalize(e164, None).ok()?.country
}

/// Whether numbers of this country can be read.
pub fn is_supported(country: &str) -> bool {
    region(country).is_some()
}

/// What may be dialled before a number inside some country.
const TRUNK_PREFIXES: [&str; 4] = ["06", "0", "1", "8"];

/// Whether `prefix` is dialled before numbers inside this country and is no part of them, as the
/// zero in Italy is. The crate does not tell, but it reads such a number as the same one.
fn is_dialled_with(region: Region, prefix: &str) -> bool {
    PHONE_NUMBER_UTIL
        .get_example_number(region)
        .is_ok_and(|example| {
            let dialled = format!("{prefix}{}", example.get_national_significant_number());
            PHONE_NUMBER_UTIL
                .parse(&dialled, Some(region))
                .is_ok_and(|n| {
                    n.format_as(PhoneNumberFormat::E164)
                        == example.format_as(PhoneNumberFormat::E164)
                })
        })
}

/// How numbers that begin with these digits look in E.164, without the `+`. `digits` may be the
/// beginning of a number with its country code, or of one as it is dialled in `country`.
pub(crate) fn beginnings(digits: &str, country: Option<&str>) -> Vec<String> {
    let mut all = vec![digits.to_owned()];
    if let Some(region) = country.and_then(region)
        && let Some(code) = PHONE_NUMBER_UTIL.get_country_code_for_region(region)
    {
        let national = TRUNK_PREFIXES
            .iter()
            .filter_map(|p| Some((p, digits.strip_prefix(p)?)))
            .find(|(prefix, _)| is_dialled_with(region, prefix))
            .map_or(digits, |(_, rest)| rest);
        all.push(format!("{code}{national}"));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e164(raw: &str, country: Option<&str>) -> Result<String, PhoneError> {
        normalize(raw, country).map(|p| p.e164)
    }

    #[test]
    fn numbers_as_people_write_them() {
        let id = Some("ID");
        for raw in [
            "0812-3456-7890",
            "0812 3456 7890",
            "(0812) 3456.7890",
            "81234567890",
            "6281234567890",
            "+62 812-3456-7890",
            "+62 (0) 812 3456 7890",
            "\u{202a}+62\u{a0}812\u{a0}3456\u{a0}7890\u{202c}",
        ] {
            assert_eq!(e164(raw, id).as_deref(), Ok("+6281234567890"), "{raw}");
        }
        assert_eq!(e164("(201) 555-0123", Some("US")).unwrap(), "+12015550123");
        // The default country does not matter for a number with its own.
        assert_eq!(e164("+1 201 555 0123", id).unwrap(), "+12015550123");
        assert_eq!(e164("+39 06 12345678", id).unwrap(), "+390612345678");
    }

    #[test]
    fn nothing_is_guessed() {
        let id = Some("ID");
        for raw in [
            "",
            "+",
            "abc",
            "0812",
            "+62812",
            "+6212345",
            "0812 3456 7890 1234",
            // Without the plus this is not a number in Indonesia.
            "12015550123",
            "0812-3456-7890 ext. 5",
            "0812-3456-7890#5",
            "0812-CALL-NOW",
            "0812+34567890",
            "++6281234567890",
            "tel:+6281234567890",
            "+999123456789",
            "０８１２３４５６７８９０",
            &"1".repeat(500),
        ] {
            assert_eq!(e164(raw, id), Err(PhoneError::Invalid), "{raw}");
        }
        assert_eq!(e164("081234567890", None), Err(PhoneError::CountryRequired));
        assert_eq!(
            e164("6281234567890", None),
            Err(PhoneError::CountryRequired)
        );
        assert_eq!(e164("hello", None), Err(PhoneError::Invalid));
    }

    #[test]
    fn countries() {
        for (raw, country) in [
            ("+6281234567890", Some("ID")),
            ("+12015550123", Some("US")),
            ("+14165550123", Some("CA")),
            ("+77011234567", Some("KZ")),
            // International freephone.
            ("+80012345678", None),
        ] {
            assert_eq!(country_of(raw), country, "{raw}");
        }
        assert!(is_supported("ID"));
        assert!(!is_supported("AQ") && !is_supported("id"));
    }

    #[test]
    fn beginnings_of_numbers() {
        assert_eq!(beginnings("0812", Some("ID")), ["0812", "62812"]);
        assert_eq!(beginnings("62812", Some("ID")), ["62812", "6262812"]);
        assert_eq!(beginnings("0812", None), ["0812"]);
        assert_eq!(beginnings("1201", Some("US")), ["1201", "1201"]);
        assert_eq!(beginnings("0630", Some("HU")), ["0630", "3630"]);
        assert_eq!(beginnings("8701", Some("KZ")), ["8701", "7701"]);
        // Part of the number.
        assert_eq!(beginnings("06", Some("IT")), ["06", "3906"]);
        assert_eq!(beginnings("81", Some("SG")), ["81", "6581"]);
    }
}
