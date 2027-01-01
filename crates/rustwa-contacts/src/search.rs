//! Finding contacts by how a word of their name, their number, or their address begins.
//!
//! The words are rows of `contact_search_terms`, compared with `>=` and `<` in the "C" collation:
//! those are leakproof, so that the index is used under row-level security.

use std::collections::BTreeSet;

use sqlx::{Postgres, QueryBuilder};

use crate::data::Data;
use crate::identity::IdentityType;
use crate::phone;

const MAX_TERM_CHARS: usize = 64;
const MAX_TERMS: usize = 60;
/// Words of a query after this many are not needed to find somebody.
const MAX_WORDS: usize = 5;
pub(crate) const MAX_QUERY_CHARS: usize = 100;
/// Fewer digits are looked up as a word only.
const MIN_PHONE_DIGITS: usize = 3;

fn fold(word: &str) -> String {
    word.to_lowercase().chars().take(MAX_TERM_CHARS).collect()
}

fn is_mark(c: char) -> bool {
    c.is_ascii_punctuation() || c.is_control()
}

/// Words of a text, and the parts of words such as `Al-Farisi`.
fn add_words(terms: &mut BTreeSet<String>, text: &str) {
    for word in text.split_whitespace().map(|w| w.trim_matches(is_mark)) {
        let parts = word.split(|c: char| c.is_ascii_punctuation());
        terms.extend(
            std::iter::once(word)
                .chain(parts)
                .filter(|w| !w.is_empty())
                .map(fold),
        );
    }
}

/// Everything a contact is found by.
pub(crate) fn terms(data: &Data) -> Vec<String> {
    let mut terms = BTreeSet::new();
    if let Some(phone) = &data.phone {
        terms.insert(phone.trim_start_matches('+').to_owned());
    }
    if let Some(email) = &data.email {
        terms.insert(fold(email));
        if let Some((_, domain)) = email.rsplit_once('@') {
            terms.insert(fold(domain));
        }
    }
    for identity in &data.identities {
        if identity.kind == IdentityType::Username {
            terms.insert(fold(&identity.value));
        }
    }
    for text in [&data.name, &data.nickname].into_iter().flatten() {
        add_words(&mut terms, text);
    }
    terms.into_iter().take(MAX_TERMS).collect()
}

/// A query: every word has to match, each in one of its spellings.
pub(crate) struct Search(Vec<Vec<String>>);

impl Search {
    /// `None` when there is nothing to look for in `query`.
    pub(crate) fn parse(query: &str, default_country: Option<&str>) -> Option<Self> {
        let is_number = |s: &str| {
            s.chars()
                .all(|c| c.is_ascii_digit() || "+ -.()/".contains(c))
        };
        let digits = |s: &str| -> String { s.chars().filter(char::is_ascii_digit).collect() };
        let spellings = |word: &str| {
            let mut all = Vec::new();
            let number = digits(word);
            if is_number(word) && number.len() >= MIN_PHONE_DIGITS {
                // After a plus comes the country code.
                let country = default_country.filter(|_| !word.trim_start().starts_with('+'));
                all = phone::beginnings(&number, country);
            }
            // The mark at the end of `ani@` tells that address from `anita@`.
            let plain = word
                .trim_start_matches(is_mark)
                .trim_end_matches(|c| c != '@' && is_mark(c));
            let plain = fold(plain);
            if !plain.is_empty() && !all.contains(&plain) {
                all.push(plain);
            }
            all
        };
        // A number may be written with spaces.
        let words: Vec<_> = if is_number(query) && digits(query).len() >= MIN_PHONE_DIGITS {
            vec![spellings(query)]
        } else {
            query.split_whitespace().map(spellings).collect()
        };
        let words: Vec<_> = words
            .into_iter()
            .filter(|w| !w.is_empty())
            .take(MAX_WORDS)
            .collect();
        (!words.is_empty()).then_some(Self(words))
    }

    /// Add `AND` conditions on `c.id`.
    pub(crate) fn push(&self, sql: &mut QueryBuilder<Postgres>, tenant_id: uuid::Uuid) {
        for spellings in &self.0 {
            sql.push(
                " AND c.id IN (SELECT s.contact_id FROM contact_search_terms s
                  WHERE s.tenant_id = ",
            );
            sql.push_bind(tenant_id);
            for (i, beginning) in spellings.iter().enumerate() {
                sql.push(if i == 0 {
                    " AND ((s.term >= "
                } else {
                    " OR (s.term >= "
                });
                sql.push_bind(beginning.clone());
                sql.push(" AND s.term < ");
                // No text sorts after the last code point.
                sql.push_bind(format!("{beginning}\u{10ffff}"));
                sql.push(")");
            }
            sql.push("))");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn terms_of_a_contact() {
        let data = Data {
            phone: Some("+6281234567890".into()),
            email: Some("ani@toko.example".into()),
            name: Some("Ani  Al-Farisi (VIP) D'Souza".into()),
            nickname: Some("ANI".into()),
            identities: [
                Identity::new(IdentityType::Username, "ani_99"),
                Identity::new(IdentityType::External, "crm-7"),
            ]
            .into(),
            ..Data::default()
        };
        let expected = [
            "6281234567890",
            "al",
            "al-farisi",
            "ani",
            "ani@toko.example",
            "ani_99",
            "d",
            "d'souza",
            "farisi",
            "souza",
            "toko.example",
            "vip",
        ];
        assert_eq!(terms(&data), expected);
        let long = Data {
            name: Some("é".repeat(200)),
            ..Data::default()
        };
        assert_eq!(terms(&long)[0].chars().count(), MAX_TERM_CHARS);
    }

    #[test]
    fn words_of_a_query() {
        let words = |q: &str| Search::parse(q, Some("ID")).map(|s| s.0);
        assert_eq!(words("Ani  FAR").unwrap(), [["ani"], ["far"]]);
        assert_eq!(
            words("0812 3456").unwrap(),
            [["08123456", "628123456", "0812 3456"]]
        );
        assert_eq!(words("+62 812").unwrap(), [["62812", "62 812"]]);
        assert_eq!(words("@ani, ani@").unwrap(), [["ani"], ["ani@"]]);
        assert_eq!(words("Toko 99").unwrap(), [["toko"], ["99"]]);
        assert_eq!(words("a b c d e f g").unwrap().len(), MAX_WORDS);
        for nothing in ["", "  ", "()", "- -", "@"] {
            assert!(words(nothing).is_none(), "{nothing}");
        }
    }
}
