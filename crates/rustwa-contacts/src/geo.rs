//! Countries and their time zones.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

struct Country {
    /// Zone to assume when clocks are the same everywhere in the country.
    guess: Option<&'static str>,
    zones: Vec<&'static str>,
}

struct Zones {
    countries: BTreeMap<&'static str, Country>,
    names: BTreeSet<&'static str>,
}

static ZONES: LazyLock<Zones> = LazyLock::new(|| {
    let mut zones = Zones {
        countries: BTreeMap::new(),
        names: BTreeSet::new(),
    };
    for line in include_str!("zones.txt").lines() {
        let mut words = line.split(' ');
        let (Some(code), Some(guess)) = (words.next(), words.next()) else {
            continue;
        };
        if code == "#" {
            continue;
        }
        let list: Vec<_> = words.collect();
        zones.names.extend(&list);
        if code != "*" {
            let guess = (guess != "-").then_some(guess);
            zones.countries.insert(code, Country { guess, zones: list });
        }
    }
    zones
});

/// ISO 3166-1 alpha-2 code in upper case, `None` when there is no such country.
pub fn country(raw: &str) -> Option<&'static str> {
    let code = raw.trim().to_ascii_uppercase();
    ZONES
        .countries
        .get_key_value(code.as_str())
        .map(|(k, _)| *k)
}

/// Name from the IANA time zone database, spelled as there.
pub fn timezone(raw: &str) -> Option<&'static str> {
    ZONES.names.get(raw.trim()).copied()
}

/// Time zone of somebody in `country`.
///
/// 1. When clocks are the same in the whole country: its zone.
/// 2. Otherwise the zone of the workspace, when that is one of the country. In Indonesia, a
///    business in Makassar mostly has customers there.
/// 3. Otherwise unknown.
pub fn guess_timezone(country: &str, workspace: &str) -> Option<&'static str> {
    let country = ZONES.countries.get(country)?;
    country
        .guess
        .or_else(|| country.zones.iter().find(|z| **z == workspace).copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_names() {
        assert_eq!(country(" id "), Some("ID"));
        for bad in ["", "XX", "IDN", "*", "#", "62"] {
            assert_eq!(country(bad), None, "{bad}");
        }
        for name in ["Asia/Jakarta", "UTC", "Asia/Calcutta", "Europe/Kiev"] {
            assert_eq!(timezone(name), Some(name));
        }
        for bad in ["", "-", "WIB", "asia/jakarta", "Asia/Bandung", "+07:00"] {
            assert_eq!(timezone(bad), None, "{bad}");
        }
        assert!(ZONES.countries.len() > 240);
    }

    #[test]
    fn a_zone_is_assumed_only_by_rule() {
        // One zone, or several with the same clocks.
        assert_eq!(guess_timezone("SG", "UTC"), Some("Asia/Singapore"));
        assert_eq!(guess_timezone("MY", "UTC"), Some("Asia/Kuala_Lumpur"));
        assert_eq!(guess_timezone("DE", "UTC"), Some("Europe/Berlin"));
        // Different clocks.
        assert_eq!(guess_timezone("ID", "UTC"), None);
        assert_eq!(guess_timezone("US", "Asia/Jakarta"), None);
        assert_eq!(guess_timezone("ID", "Asia/Makassar"), Some("Asia/Makassar"));
        assert_eq!(guess_timezone("XX", "UTC"), None);
    }
}
