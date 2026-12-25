//! Paths of the fields in a document.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use super::InvalidPath;
use crate::firestore::limits::MAX_FIELD_PATH_BYTES;
use crate::value::Value;

/// Stands for the path of the document where a query names a field.
const DOCUMENT_ID: &str = "__name__";

/// A field that a query compares or sorts by: `age`, `address.city`, or
/// `` `a.b` `` for one with a dot in its name. `__name__` stands for the path
/// of the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryFieldPath {
    names: Vec<String>,
    /// How Firestore spells it.
    text: String,
}

impl QueryFieldPath {
    /// The path as Firestore spells it, which is not always how the script
    /// did: `a-b` is `` `a-b` ``.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_document_id(&self) -> bool {
        self.text == DOCUMENT_ID
    }

    /// The value of the field in a document. A document does not know its own
    /// path, so there is none for `__name__`.
    pub(crate) fn lookup<'a>(&self, fields: &'a BTreeMap<String, Value>) -> Option<&'a Value> {
        value_at(fields, &self.names)
    }
}

impl fmt::Display for QueryFieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl FromStr for QueryFieldPath {
    type Err = InvalidPath;

    /// Only a name with a dot or a backtick has to be in backticks. A name like
    /// `a-b` may be, although Firestore asks for them there too.
    fn from_str(text: &str) -> Result<Self, InvalidPath> {
        let invalid = |reason| InvalidPath(format!("invalid field path: {text} ({reason})"));
        if text.is_empty() {
            return Err(invalid("empty field path"));
        }
        let mut names = Vec::new();
        let mut next = Some(text);
        while let Some(rest) = next {
            let (name, after) = if let Some(quoted) = rest.strip_prefix('`') {
                unquote(quoted).ok_or_else(|| invalid("unterminated quoted field segment"))?
            } else {
                let (name, after) = rest.split_at(rest.find('.').unwrap_or(rest.len()));
                if name.contains('`') {
                    return Err(invalid("backtick must delimit a complete segment"));
                }
                (name.to_string(), after)
            };
            if name.is_empty() {
                return Err(invalid("empty field segment"));
            }
            names.push(name);
            next = after.strip_prefix('.');
            if next.is_none() && !after.is_empty() {
                return Err(invalid(
                    "quoted segment must be followed by '.' or end of path",
                ));
            }
        }
        if text != DOCUMENT_ID && names.iter().any(|name| name == DOCUMENT_ID) {
            return Err(invalid(
                "__name__ is a document-name pseudo-field and cannot be nested",
            ));
        }
        let quoted: Vec<_> = names.iter().map(|name| quote_field_name(name)).collect();
        let text = quoted.join(".");
        if text.len() >= MAX_FIELD_PATH_BYTES {
            return Err(InvalidPath(format!(
                "property path is longer than {MAX_FIELD_PATH_BYTES} bytes."
            )));
        }
        Ok(Self { names, text })
    }
}

/// Read a name up to its closing backtick, and return what comes after it.
fn unquote(text: &str) -> Option<(String, &str)> {
    let mut name = String::new();
    let mut chars = text.chars();
    loop {
        match chars.next()? {
            '`' => return Some((name, chars.as_str())),
            '\\' => name.push(chars.next()?),
            char => name.push(char),
        }
    }
}

/// The value at the end of a path, if the fields before it are Maps.
fn value_at<'a>(fields: &'a BTreeMap<String, Value>, names: &[String]) -> Option<&'a Value> {
    let (name, rest) = names.split_first()?;
    match (fields.get(name)?, rest) {
        (value, []) => Some(value),
        (Value::Map(inner), rest) => value_at(inner, rest),
        _ => None,
    }
}

/// Whether Firestore needs no backticks around the name.
pub(crate) fn is_simple_field_name(name: &str) -> bool {
    let is_word = |char: char| char.is_ascii_alphanumeric() || char == '_';
    let starts_with_digit = name.starts_with(|char: char| char.is_ascii_digit());
    !name.is_empty() && !starts_with_digit && name.chars().all(is_word)
}

/// How Firestore spells the name in a field path.
pub(crate) fn quote_field_name(name: &str) -> String {
    match is_simple_field_name(name) {
        true => name.to_string(),
        false => format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_spelled_like_firestore_does() {
        for (text, names, spelled) in [
            ("age", &["age"][..], "age"),
            ("_a1.b", &["_a1", "b"], "_a1.b"),
            ("`a`.`b.c`", &["a", "b.c"], "a.`b.c`"),
            ("a-b.1.é", &["a-b", "1", "é"], "`a-b`.`1`.`é`"),
            (r"`a\`b\\c\d`", &[r"a`b\cd"], r"`a\`b\\cd`"),
            (r"a\b", &[r"a\b"], r"`a\\b`"),
            ("__name__", &["__name__"], "__name__"),
        ] {
            let path: QueryFieldPath = text.parse().unwrap();
            assert_eq!(path.names, names);
            assert_eq!(path.as_str(), spelled);
            assert_eq!(path.is_document_id(), text == "__name__");
            assert_eq!(spelled.parse(), Ok(path));
        }
    }

    #[test]
    fn a_refusal_says_what_is_wrong() {
        for (text, reason) in [
            ("", "empty field path"),
            (".a", "empty field segment"),
            ("a.", "empty field segment"),
            ("a..b", "empty field segment"),
            ("``", "empty field segment"),
            ("`a", "unterminated quoted field segment"),
            (r"`a\`", "unterminated quoted field segment"),
            ("a`b`", "backtick must delimit a complete segment"),
            (
                "`a`b",
                "quoted segment must be followed by '.' or end of path",
            ),
            (
                "a.__name__",
                "__name__ is a document-name pseudo-field and cannot be nested",
            ),
            (
                "`__name__`",
                "__name__ is a document-name pseudo-field and cannot be nested",
            ),
        ] {
            let error = text.parse::<QueryFieldPath>().unwrap_err();
            let expected = format!("invalid field path: {text} ({reason})");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn a_path_is_shorter_than_1500_bytes_with_its_backticks() {
        assert!("x".repeat(1499).parse::<QueryFieldPath>().is_ok());
        assert!("-".repeat(1497).parse::<QueryFieldPath>().is_ok());
        for text in ["x".repeat(1500), "-".repeat(1498)] {
            let error = text.parse::<QueryFieldPath>().unwrap_err();
            let expected = "property path is longer than 1500 bytes.";
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn a_nested_field_is_looked_up_in_maps_only() {
        let map = |name: &str, value| BTreeMap::from([(name.to_string(), value)]);
        let inner = map("b.c", Value::Int(1));
        let fields = map("a", Value::from(inner.clone()));
        for (path, expected) in [
            ("a", Some(Value::from(inner))),
            ("a.`b.c`", Some(Value::Int(1))),
            ("a.b.c", None),
            ("a.`b.c`.d", None),
            ("b", None),
            ("__name__", None),
        ] {
            let path: QueryFieldPath = path.parse().unwrap();
            assert_eq!(path.lookup(&fields), expected.as_ref(), "{path}");
        }
    }
}
